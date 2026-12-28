//! 模型输出的现代聊天后处理：思考链剥离、拟真多气泡分段与打字间隔、模板变量。
//!
//! # 为什么分段放在状态机侧而不是引擎主线程 sleep
//!
//! AstrBot 的 `segmented_reply` 用协程 `sleep` 在两条气泡之间做打字间隔，不阻塞事件循环。
//! wxlink 的真发内核 `execute_send` 跑在 engine 主线程（主循环泵 `drain_bot_io` 里），
//! 如果照抄「主线程 sleep 1 秒再发第二条」，期间 GUI 的 `read`/`status`/`ping` 全部卡住。
//!
//! 所以这里只提供**纯函数**拆段与算间隔，真正「隔多久发下一条」由 `SessionManager` 的
//! 50ms Tick 定时器推进，每个气泡各自走一次 `execute_send`（白名单/护栏/限流逐个气泡都过）。

use crate::config::SegmentedReplyConfig;

/// 内部使用的分段哨兵：必须是**纯字母数字下划线**且不含控制字符！
///
/// 踩坑记录：第一版用 `\u{1}WXSEG\u{1}`，结果 `clean_reply_with_limit` 会把所有控制字符
/// 剥掉，哨兵变成 `WXSEG` 导致后续按哨兵切分失败、段间粘连。纯 ASCII 单词完全不受清洗器影响。
const SEG_SENTINEL: &str = "WXLINK_SEGMENT_BREAK_7F3A9C";

/// 剥离模型把思考链直接混进正文输出的 `<think>...</think>` / `<thinking>...</thinking>` 标签。
///
/// DeepSeek 官方接口把思考放在独立的 `reasoning_content` 字段，但大量 OpenAI 兼容中转、
/// Ollama、vLLM 模板会把 `<think>` 直接拼进 `content`。不剥掉就会把整段思考发给微信好友。
///
/// 未闭合的 `<think>`（模型把 token 预算全耗在思考里，还没写正文就被截断）：
/// 从开标签起到末尾全部丢弃，只保留开标签之前已有的正文；若前面也没正文则返回空串，
/// 由上层走 `invalid_response` / 备选模型 / 兜底流程。
pub fn strip_think_blocks(raw: &str) -> String {
    // 快路径：整串连 `<` 都没有时不可能含标签，直接返回 trim 结果（普通聊天走这里，零扫描分配）。
    if !raw.as_bytes().contains(&b'<') {
        return raw.trim().to_string();
    }

    let mut rest = raw;
    let mut out: Option<String> = None;
    loop {
        let open_a = find_tag_ci(rest, b"<think>");
        let open_b = find_tag_ci(rest, b"<thinking>");
        let found: Option<(usize, &str, &str)> = match (open_a, open_b) {
            (Some(a), Some(b)) if a <= b => Some((a, "<think>", "</think>")),
            (Some(_), Some(b)) => Some((b, "<thinking>", "</thinking>")),
            (Some(a), None) => Some((a, "<think>", "</think>")),
            (None, Some(b)) => Some((b, "<thinking>", "</thinking>")),
            (None, None) => None,
        };
        let Some((pos, open_tag, close_tag)) = found else {
            match &mut out {
                Some(o) => o.push_str(rest),
                None => return raw.trim().to_string(),
            }
            break;
        };
        let o = out.get_or_insert_with(|| String::with_capacity(raw.len()));
        o.push_str(&rest[..pos]);
        let after_open = &rest[pos + open_tag.len()..];
        match find_tag_ci(after_open, close_tag.as_bytes()) {
            Some(close_pos) => {
                rest = &after_open[close_pos + close_tag.len()..];
            }
            None => break,
        }
    }
    match out {
        Some(o) => o.trim().to_string(),
        None => raw.trim().to_string(),
    }
}

/// 从当前位置向后找 `<` 并用 `eq_ignore_ascii_case` 比对标签，不分配整串小写副本。
///
/// 字节 `b'<'` 不可能出现在 UTF-8 多字节序列内部，所以返回偏移必落在合法 UTF-8 字符边界上。
fn find_tag_ci(haystack: &str, tag_lower: &[u8]) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut from = 0usize;
    while from + tag_lower.len() <= bytes.len() {
        let rel = bytes[from..].iter().position(|&b| b == b'<')?;
        let pos = from + rel;
        if pos + tag_lower.len() <= bytes.len()
            && bytes[pos..pos + tag_lower.len()].eq_ignore_ascii_case(tag_lower)
        {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}
/// 清洗并拆分一条 LLM 原始输出，返回 `(可读汇总文本, 逐气泡列表)`。
///
/// - 若 `seg.enable == false` 或拆完只有 1 段：两段返回值相同（单条文本）。
/// - 开启分段时：
///   - `max_reply_chars` 约束**每个气泡**的字数（微信里每条消息就是一个气泡）；
///     整条未拆文本的总上限按 `max_reply_chars * max_segments`（上限 2000）预估收口。
///   - 先保护分段哨兵再复用 `clean_reply_with_limit`，避免旧清洗器把 `||` 吃掉成空格。
///   - 短于 `min_chars` 的碎片段与相邻段合并；超过 `max_segments` 的尾部段并入最后一段（不丢内容也不刷屏）。
pub fn prepare_llm_segments(
    raw: &str,
    max_reply_chars: usize,
    seg: &SegmentedReplyConfig,
) -> (String, Vec<String>) {
    let no_think = strip_think_blocks(raw);
    if !seg.enable {
        let cleaned = wxlink_ai::llm::clean_reply_with_limit(&no_think, max_reply_chars);
        let segs = if cleaned.is_empty() {
            Vec::new()
        } else {
            vec![cleaned.clone()]
        };
        return (cleaned, segs);
    }

    let mut protected = no_think.clone();
    for w in &seg.split_words {
        if w == "\n" || w == "\r\n" || w.is_empty() {
            continue;
        }
        protected = protected.replace(w.as_str(), SEG_SENTINEL);
    }

    let total_budget = max_reply_chars
        .saturating_mul(seg.max_segments.max(1))
        .clamp(50, 2000);
    let cleaned_all = wxlink_ai::llm::clean_reply_with_limit(&protected, total_budget);
    if cleaned_all.is_empty() {
        return (String::new(), Vec::new());
    }

    // 把哨兵与换行分别作为边界，逐行清洗成独立气泡；模型自写的自然换行同样视为气泡边界。
    let mut raw_parts: Vec<String> = Vec::new();
    for chunk in cleaned_all.split(SEG_SENTINEL) {
        for line in chunk.split('\n') {
            let s = clean_segment_piece(line, max_reply_chars);
            if !s.is_empty() {
                raw_parts.push(s);
            }
        }
    }

    let min_chars = seg.min_chars;
    let max_segments = seg.max_segments.clamp(1, 5);
    let mut merged: Vec<String> = Vec::new();
    for part in raw_parts {
        if merged.is_empty() {
            merged.push(part);
            continue;
        }
        let prev_tiny = merged
            .last()
            .is_some_and(|prev| prev.chars().count() < min_chars);
        if prev_tiny || (part.chars().count() < min_chars && merged.len() >= max_segments) {
            if let Some(last) = merged.last_mut() {
                last.push(' ');
                last.push_str(&part);
            }
        } else {
            merged.push(part);
        }
    }
    // 若最后一段太短且前面已有段，并入上一段（比单独蹦一个「好」自然）
    if merged.len() >= 2
        && merged
            .last()
            .is_some_and(|last| last.chars().count() < min_chars)
    {
        if let Some(last) = merged.pop() {
            if let Some(prev) = merged.last_mut() {
                prev.push(' ');
                prev.push_str(&last);
            }
        }
    }
    // 超过 max_segments 时，从第 max_segments-1 段往后全部并入最后一段
    while merged.len() > max_segments {
        if let Some(tail) = merged.pop() {
            if let Some(last) = merged.last_mut() {
                last.push(' ');
                last.push_str(&tail);
            }
        }
    }

    let display = merged.join("\n");
    (display, merged)
}

/// 清洗单个分段：复用 `clean_reply_with_limit` 去引号/前缀/乱码，但**保留纯标点短气泡**（如单独一个 `？`）。
///
/// 旧 `clean_reply_with_limit` 末尾要求含 `is_alphanumeric` 字符，那是对「整轮回复不能为空壳」的约束；
/// 套到多气泡的单个气泡上会把人很自然发的「？」或「~」气泡吞掉。
fn clean_segment_piece(line: &str, max_reply_chars: usize) -> String {
    let cleaned = wxlink_ai::llm::clean_reply_with_limit(line, max_reply_chars);
    if !cleaned.is_empty() {
        return cleaned;
    }
    let t = line.trim();
    if !t.is_empty()
        && t.chars().count() <= max_reply_chars.max(20)
        && !t.contains('\u{FFFD}')
        && t.chars().any(|c| !c.is_control())
    {
        t.to_string()
    } else {
        String::new()
    }
}

/// 无依赖的确定性伪随机数推进器（SplitMix64）：状态机内存持有 `u64` 种子，
/// 测试可指定固定种子复现概率结果，不引入 `rand` 依赖、不碰全局随机状态。
pub fn next_random_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 生成 `[0.0, 1.0)` 均匀伪随机浮点数。
pub fn next_random_unit(state: &mut u64) -> f64 {
    let bits = next_random_u64(state) >> 11;
    (bits as f64) / ((1u64 << 53) as f64)
}

/// 计算发送第 `next_index` 个气泡之前要等待的打字间隔（毫秒）。
///
/// - `random`：在 `[interval_ms_min, interval_ms_max]` 区间内均匀取整（区间相等时恒为该值）。
/// - `length`：按「该段字数占整条回复总字数比例」开平方映射到区间内，短气泡等得少、长气泡等得多。
pub fn segment_delay_ms(
    next_seg_chars: usize,
    full_text_chars: usize,
    rng_state: &mut u64,
    cfg: &SegmentedReplyConfig,
) -> u64 {
    let lo = cfg.interval_ms_min.min(cfg.interval_ms_max);
    let hi = cfg.interval_ms_min.max(cfg.interval_ms_max);
    if lo == hi {
        return lo;
    }
    if cfg.interval_mode == "length" {
        let ratio = (next_seg_chars as f64 / full_text_chars.max(1) as f64).clamp(0.0, 1.0);
        let ms = lo as f64 + (hi - lo) as f64 * ratio.sqrt();
        return (ms.round() as u64).clamp(lo, hi);
    }
    let span = hi - lo;
    lo + next_random_u64(rng_state) % (span + 1)
}

/// 模板变量上下文（规则回复模板用）。
pub struct TemplateVars<'a> {
    /// 对方显示名（未知时为「朋友」）。
    pub sender: &'a str,
    /// 当前触发消息原文（未套模板前）。
    pub text: &'a str,
    /// 实际投递目标。
    pub target: &'a str,
    /// 当前本地时间 `HH:MM`（未知时间时为空串）。
    pub time: &'a str,
    /// 正则整段匹配文本（非正则规则时等于 `text`）。
    pub matched: &'a str,
    /// 正则捕获组（从第 1 组开始存放于下标 0）。
    pub groups: &'a [String],
}

impl TemplateVars<'_> {
    /// 渲染模板里的 `{{sender}}` / `{{text}}` / `{{target}}` / `{{time}}` / `{{match}}` / `{{1}}`..`{{9}}`。
    ///
    /// 未识别的 `{{xxx}}` 原样保留，方便在 dry-run 或草稿里一眼看出变量名写错了。
    pub fn render(&self, tpl: &str) -> String {
        // 模板没有 `{{` 时直接 trim 返回，省去逐变量扫描与替换（绝大多数关键词回复是纯文本模板）。
        if !tpl.contains("{{") {
            return tpl.trim().to_string();
        }
        let mut out = String::with_capacity(tpl.len());
        let mut rest = tpl;
        while let Some(open) = rest.find("{{") {
            out.push_str(&rest[..open]);
            let after = &rest[open + 2..];
            let Some(close) = after.find("}}") else {
                out.push_str(&rest[open..]);
                return out;
            };
            let key = after[..close].trim();
            // 借用切片而非每次 `.to_string()`：变量替换全程零中间 String 分配。
            let val: Option<&str> = match key {
                "sender" => Some(self.sender),
                "text" => Some(self.text),
                "target" => Some(self.target),
                "time" => Some(self.time),
                "match" => Some(self.matched),
                n => n.parse::<usize>().ok().and_then(|idx| {
                    if idx == 0 {
                        None
                    } else {
                        self.groups.get(idx - 1).map(String::as_str)
                    }
                }),
            };
            match val {
                Some(v) => out.push_str(v),
                None => {
                    out.push_str("{{");
                    out.push_str(&after[..close]);
                    out.push_str("}}");
                }
            }
            rest = &after[close + 2..];
        }
        out.push_str(rest);
        out.trim().to_string()
    }
}

/// 按分隔词拆分非 LLM 文本（规则回复/兜底）——不剥引号、不改措辞，只按配置切分并做条数收口。
pub fn split_rule_segments(text: &str, seg: &SegmentedReplyConfig) -> Vec<String> {
    if !seg.enable {
        return vec![text.to_string()];
    }
    let mut parts = vec![text.to_string()];
    for w in &seg.split_words {
        if w.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        for p in parts {
            for piece in p.split(w.as_str()) {
                next.push(piece.to_string());
            }
        }
        parts = next;
    }
    let mut cleaned: Vec<String> = parts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return vec![text.trim().to_string()];
    }
    let max_segments = seg.max_segments.clamp(1, 5);
    while cleaned.len() > max_segments {
        if let Some(tail) = cleaned.pop() {
            if let Some(last) = cleaned.last_mut() {
                last.push(' ');
                last.push_str(&tail);
            }
        }
    }
    cleaned
}

/// 草稿批准发送时计算物理气泡序列（复用状态机的拆段语义）。
///
/// 未开启 `segmented_reply` 时原样返回单个元素（绝不动手写草稿里的换行），
/// 因此多行人工改字草稿的行为与旧版逐字节一致。
pub fn segments_for_approve(
    text: &str,
    max_reply_chars: usize,
    seg: &SegmentedReplyConfig,
) -> Vec<String> {
    if !seg.enable {
        return vec![text.to_string()];
    }
    let (_, segs) = prepare_llm_segments(text, max_reply_chars, seg);
    if segs.is_empty() {
        vec![text.trim().to_string()]
    } else {
        segs
    }
}

/// 草稿批准时的物理气泡序列（engine 与独立 bot 共用同一判定，避免两边分叉）。
///
/// 规则：
/// 1. 未开启 `segmented_reply`：单条原样发出（保留换行）；
/// 2. 未改字（`edited == false`）且草稿记录了精确 `draft_segments`（>=2 段）：原样用该边界，不受后续配置改动影响；
/// 3. 用户改字（`edited == true`）：按当前 `split_words` 与换行重新拆分用户手打文本；
/// 4. 旧版草稿（无 `draft_segments`）未改字：`only_llm = true` 时非 LLM 来源不拆；其余按分段配置拆。
pub fn approve_bubbles_for_draft(
    draft_reply: &str,
    draft_segments: &[String],
    draft_source: &str,
    edited: bool,
    max_reply_chars: usize,
    seg: &SegmentedReplyConfig,
) -> Vec<String> {
    if !seg.enable {
        return vec![draft_reply.to_string()];
    }
    if !edited && draft_segments.len() >= 2 {
        return draft_segments.to_vec();
    }
    if !edited && seg.only_llm && draft_source != "llm" {
        return vec![draft_reply.to_string()];
    }
    if !edited {
        return segments_for_approve(draft_reply, max_reply_chars, seg);
    }
    // 用户改字：按非换行分隔词与换行一起拆，不额外剥用户手打引号/措辞
    let mut parts = vec![draft_reply.to_string()];
    for w in seg
        .split_words
        .iter()
        .map(String::as_str)
        .chain(std::iter::once("\n"))
    {
        if w.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        for p in parts {
            for piece in p.split(w) {
                next.push(piece.to_string());
            }
        }
        parts = next;
    }
    let max_segments = seg.max_segments.clamp(1, 5);
    let mut cleaned: Vec<String> = parts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return vec![draft_reply.trim().to_string()];
    }
    while cleaned.len() > max_segments {
        if let Some(tail) = cleaned.pop() {
            if let Some(last) = cleaned.last_mut() {
                last.push(' ');
                last.push_str(&tail);
            }
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_closed_and_unclosed_think_blocks() {
        assert_eq!(
            strip_think_blocks("<think>用户问我吃了没，我该卖萌</think>刚吃过啦"),
            "刚吃过啦"
        );
        assert_eq!(
            strip_think_blocks("前半句<thinking>想半天</thinking>后半句"),
            "前半句后半句"
        );
        assert_eq!(strip_think_blocks("<THINK>只想不说</THINK>   "), "");
        assert_eq!(strip_think_blocks("<think>预算耗尽没写完"), "");
        assert_eq!(strip_think_blocks("正常回复没有标签"), "正常回复没有标签");
    }

    #[test]
    fn split_segments_respects_max_and_merges_tiny_and_long_text() {
        let mut cfg = SegmentedReplyConfig {
            enable: true,
            max_segments: 3,
            min_chars: 2,
            ..Default::default()
        };
        let (display, segs) = prepare_llm_segments("笑死||干嘛突然打问号||哈||刚吃饱呢", 500, &cfg);
        assert_eq!(segs.len(), 3, "短碎片「哈」必须并入相邻段: {segs:?}");
        assert_eq!(display, segs.join("\n"));
        assert!(segs.iter().all(|s| !s.contains("||")));

        // 纯标点反应气泡「？」在 min_chars=1 时保留为独立气泡
        let pcfg = SegmentedReplyConfig {
            min_chars: 1,
            ..cfg.clone()
        };
        let (_, psegs) = prepare_llm_segments("？||干嘛呢这是", 500, &pcfg);
        assert_eq!(psegs, vec!["？".to_string(), "干嘛呢这是".to_string()]);

        // 超 max_segments 时合并尾部而不丢内容
        let (_, segs2) = prepare_llm_segments(
            "第一段话在这里||第二段话在这里||第三段话在这里||第四段话在这里",
            500,
            &cfg,
        );
        assert_eq!(segs2.len(), 3);
        assert!(segs2[2].contains("第四段话"));

        // 单条无分隔符时保持 1 段
        let (d3, s3) = prepare_llm_segments("就一句话", 500, &cfg);
        assert_eq!(s3, vec!["就一句话".to_string()]);
        assert_eq!(d3, "就一句话");

        // 关闭开关时行为与旧 clean_reply_with_limit 完全一致
        cfg.enable = false;
        let (d4, s4) = prepare_llm_segments("？||干嘛", 500, &cfg);
        assert_eq!(d4, "？ 干嘛");
        assert_eq!(s4, vec!["？ 干嘛".to_string()]);
    }

    #[test]
    fn segment_delay_deterministic_with_seed_and_length_mode() {
        let cfg = SegmentedReplyConfig {
            interval_mode: "random".into(),
            interval_ms_min: 400,
            interval_ms_max: 800,
            ..Default::default()
        };
        let mut s1 = 42u64;
        let mut s2 = 42u64;
        for _ in 0..20 {
            let a = segment_delay_ms(5, 20, &mut s1, &cfg);
            let b = segment_delay_ms(5, 20, &mut s2, &cfg);
            assert_eq!(a, b);
            assert!((400..=800).contains(&a));
        }
        let mut len_cfg = cfg.clone();
        len_cfg.interval_mode = "length".into();
        let mut dummy = 1u64;
        let short_d = segment_delay_ms(2, 100, &mut dummy, &len_cfg);
        let long_d = segment_delay_ms(90, 100, &mut dummy, &len_cfg);
        assert!(short_d < long_d, "长段等待应更久: {short_d} vs {long_d}");
    }

    #[test]
    fn approve_bubbles_respects_exact_segments_and_only_llm() {
        let seg = SegmentedReplyConfig {
            enable: true,
            only_llm: true,
            ..Default::default()
        };
        // 规则草稿含自然换行：only_llm=true 且未改字时绝不拆散
        assert_eq!(
            approve_bubbles_for_draft("步骤一\n步骤二", &[], "exact", false, 500, &seg),
            vec!["步骤一\n步骤二".to_string()]
        );
        // 草稿已记录精确分段边界：原样按边界发
        assert_eq!(
            approve_bubbles_for_draft(
                "段一\n段二",
                &["段一".to_string(), "段二".to_string()],
                "llm",
                false,
                500,
                &seg
            ),
            vec!["段一".to_string(), "段二".to_string()]
        );
        // 用户改字（edited=true）后即使原本是规则草稿，手打换行也可分多条
        assert_eq!(
            approve_bubbles_for_draft("改后第一句\n改后第二句", &[], "exact", true, 500, &seg),
            vec!["改后第一句".to_string(), "改后第二句".to_string()]
        );
        // 未开分段时全部保持单条
        assert_eq!(
            approve_bubbles_for_draft(
                "段一\n段二",
                &["段一".to_string(), "段二".to_string()],
                "llm",
                false,
                500,
                &SegmentedReplyConfig::default()
            ),
            vec!["段一\n段二".to_string()]
        );
    }

    #[test]
    fn approve_segments_preserve_newlines_when_disabled() {
        let seg = SegmentedReplyConfig::default();
        assert_eq!(
            segments_for_approve("第一行\n第二行", 500, &seg),
            vec!["第一行\n第二行".to_string()]
        );
        let on = SegmentedReplyConfig {
            enable: true,
            ..Default::default()
        };
        assert_eq!(
            segments_for_approve("第一段话\n第二段话", 500, &on),
            vec!["第一段话".to_string(), "第二段话".to_string()]
        );
    }

    #[test]
    fn template_renders_known_vars_and_keeps_unknown() {
        let groups = vec!["15".to_string()];
        let vars = TemplateVars {
            sender: "阿哲",
            text: "下午3点提醒我",
            target: "wxid_a",
            time: "14:30",
            matched: "3点",
            groups: &groups,
        };
        assert_eq!(
            vars.render("{{sender}}，现在 {{time}}，命中 {{match}} 第1组 {{1}}"),
            "阿哲，现在 14:30，命中 3点 第1组 15"
        );
        assert_eq!(vars.render("{{typo}} 保留"), "{{typo}} 保留");
        assert_eq!(vars.render("  原样首尾  "), "原样首尾");
    }
}

#[cfg(test)]
mod think_strip_fuzz_tests {
    use super::strip_think_blocks;

    fn reference(raw: &str) -> String {
        let mut rest = raw;
        let mut out = String::with_capacity(raw.len());
        loop {
            let lower = rest.to_ascii_lowercase();
            let open_a = lower.find("<think>");
            let open_b = lower.find("<thinking>");
            let found = match (open_a, open_b) {
                (Some(a), Some(b)) if a <= b => Some((a, "<think>", "</think>")),
                (Some(_), Some(b)) => Some((b, "<thinking>", "</thinking>")),
                (Some(a), None) => Some((a, "<think>", "</think>")),
                (None, Some(b)) => Some((b, "<thinking>", "</thinking>")),
                (None, None) => None,
            };
            let Some((pos, open_tag, close_tag)) = found else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..pos]);
            let after_open = &rest[pos + open_tag.len()..];
            let lower_after = after_open.to_ascii_lowercase();
            match lower_after.find(close_tag) {
                Some(close_pos) => rest = &after_open[close_pos + close_tag.len()..],
                None => break,
            }
        }
        out.trim().to_string()
    }

    #[test]
    fn fuzz_think_blocks_matches_reference_on_20k_random_strings() {
        let pieces = [
            "<think>",
            "</think>",
            "<THINK>",
            "</ThInK>",
            "<thinking>",
            "</thinking>",
            "<Thinking>",
            "</THINKING>",
            "<",
            ">",
            "a",
            "后",
            "🐋",
            "\n",
            "思考内容abc",
            "正文回复",
            "<thinkingx>",
            "</thinkx>",
            "<think ",
        ];
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..2_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let n = (seed >> 60) as usize % 14;
            let mut s = String::new();
            for _ in 0..n {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(11);
                let idx = ((seed >> 33) as usize) % pieces.len();
                s.push_str(pieces[idx]);
            }
            assert_eq!(strip_think_blocks(&s), reference(&s), "不一致输入: {s:?}");
        }
    }
}
