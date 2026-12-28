//! 纯解析与合并逻辑。单独成模块是为了不连接真实微信也能验证边界行为。

use crate::model::{MessageKind, ScreenRect, UiConversation, UiMessage};

/// 把 `ChatSessionCell.Name` 拆成标题、摘要、时间和免打扰标记。
///
/// Qt 用换行把几段信息塞进同一个可访问名称里。摘要本身可能换行或被省略号
/// 截断，因此这里只拿首行当标题、末个“消息免打扰”当标记，再根据时间形态
/// 决定倒数一行是不是时间；无法确认时宁可把它留在摘要里，不丢用户能看到的字。
pub(crate) fn parse_conversation(
    name: &str,
    automation_id: &str,
    selected: bool,
    bounds: ScreenRect,
) -> UiConversation {
    let mut lines: Vec<&str> = name
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let title = lines
        .first()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            automation_id
                .strip_prefix("session_item_")
                .unwrap_or("")
                .trim()
                .to_string()
        });
    let mut rest: &[&str] = lines.get(1..).unwrap_or(&[]);
    let mut muted = false;
    if rest.last().is_some_and(|line| line.trim() == "消息免打扰") {
        muted = true;
        rest = &rest[..rest.len() - 1];
    }
    let mut time = None;
    if rest.last().is_some_and(|line| looks_like_time(line.trim())) {
        time = Some(rest[rest.len() - 1].trim().to_string());
        rest = &rest[..rest.len() - 1];
    }
    let preview = rest.join("\n").trim_end().to_string();
    UiConversation {
        title,
        preview,
        time,
        muted,
        selected,
        automation_id: automation_id.to_string(),
        bounds,
    }
}

fn ascii_number(text: &str) -> Option<u32> {
    // str::parse 会接受前导 '+'；这里先卡纯 ASCII 数字，避免符号或全角字符混进时间/日期段。
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn looks_like_clock(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return false;
    }
    let hour_part = parts[0];
    if hour_part.is_empty() || hour_part.len() > 2 || parts[1].len() != 2 {
        return false;
    }
    let (Some(hour), Some(minute)) = (ascii_number(hour_part), ascii_number(parts[1])) else {
        return false;
    };
    if hour > 23 || minute > 59 {
        return false;
    }
    if parts.len() == 3 {
        if parts[2].len() != 2 {
            return false;
        }
        let Some(second) = ascii_number(parts[2]) else {
            return false;
        };
        if second > 59 {
            return false;
        }
    }
    true
}

fn valid_month_day(month: &str, day: &str) -> bool {
    if !(1..=2).contains(&month.len()) || !(1..=2).contains(&day.len()) {
        return false;
    }
    let (Some(month), Some(day)) = (ascii_number(month), ascii_number(day)) else {
        return false;
    };
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn looks_like_date(text: &str) -> bool {
    if let Some(body) = text.strip_suffix('日') {
        let Some((year, md)) = body.split_once('年') else {
            return false;
        };
        let Some((month, day)) = md.split_once('月') else {
            return false;
        };
        return year.len() == 4 && valid_month_day(month, day);
    }
    for sep in ['-', '/'] {
        if text.contains(sep) {
            let parts: Vec<&str> = text.split(sep).collect();
            return match parts.as_slice() {
                [year, month, day] => year.len() == 4 && valid_month_day(month, day),
                [month, day] => valid_month_day(month, day),
                _ => false,
            };
        }
    }
    false
}

fn looks_like_time(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 16 {
        return false;
    }
    // 预览里网址、备注“1:2”、比例和“A: 好的”都含冒号；必须是完整数字时间或日期才拆出，避免吃掉用户正文。
    if looks_like_clock(text) || looks_like_date(text) {
        return true;
    }
    const WORDS: [&str; 11] = [
        "星期", "昨天", "今天", "前天", "上午", "下午", "晚上", "凌晨", "中午", "周一", "周二",
    ];
    WORDS.iter().any(|word| text.starts_with(word))
        || ((text.starts_with('周') || text.starts_with("星期")) && text.chars().count() <= 4)
}

pub(crate) fn message_kind(class_name: &str) -> MessageKind {
    match class_name {
        "mmui::ChatTextItemView" => MessageKind::Text,
        "mmui::ChatImageItemView" => MessageKind::Image,
        "mmui::ChatItemView" => MessageKind::Time,
        _ => MessageKind::Other,
    }
}

fn same_identity(left: &UiMessage, right: &UiMessage) -> bool {
    left.identity() == right.identity()
}

/// 把一帧“更早”的可见序列合并到已知序列前面。
///
/// 一次滚轮通常只上移几条，新帧的**后缀**会和已知序列的**前缀**重叠。不能简单
/// 按文本集合去重：连发两条“OK”是两条真实消息，集合会把它们压成一条。这里
/// 找最长重叠并用切片对齐，重复文本只要位置对得上就会保留下来。
///
/// 返回新增到前面的条数。0 表示这一帧没有带来更早的内容。
pub(crate) fn merge_older_frame(known: &mut Vec<UiMessage>, frame: &[UiMessage]) -> usize {
    if frame.is_empty() || known.is_empty() {
        if known.is_empty() && !frame.is_empty() {
            known.extend_from_slice(frame);
            return frame.len();
        }
        return 0;
    }
    let max_overlap = frame.len().min(known.len());
    for overlap in (1..=max_overlap).rev() {
        let frame_tail = &frame[frame.len() - overlap..];
        let known_head = &known[..overlap];
        if frame_tail
            .iter()
            .zip(known_head)
            .all(|(left, right)| same_identity(left, right))
        {
            let prefix_len = frame.len() - overlap;
            if prefix_len == 0 {
                return 0;
            }
            // 原地前插只移动旧 UiMessage 的字节（String 堆缓冲不重新分配、不深拷贝），
            // 只 clone 新增的 frame 前缀；drop 立即收尾 Splice 完成插入。
            drop(known.splice(0..0, frame[..prefix_len].iter().cloned()));
            return prefix_len;
        }
    }
    // 一屏大图可能让一次滚轮跨过整个视口，出现完全不重叠的帧。宁可保留
    // 可能重复的项，也不能丢掉中间的历史消息。
    let prefix_len = frame.len();
    drop(known.splice(0..0, frame.iter().cloned()));
    prefix_len
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(top: i32) -> ScreenRect {
        ScreenRect {
            left: 0,
            top,
            right: 100,
            bottom: top + 20,
        }
    }

    fn msg(kind: MessageKind, text: &str) -> UiMessage {
        UiMessage {
            kind,
            text: text.to_string(),
            class_name: match kind {
                MessageKind::Text => "mmui::ChatTextItemView",
                MessageKind::Image => "mmui::ChatImageItemView",
                MessageKind::Time => "mmui::ChatItemView",
                MessageKind::Other => "mmui::ChatOtherItemView",
            }
            .to_string(),
            bounds: rect(0),
        }
    }

    #[test]
    fn parses_quiet_session_with_multiline_preview() {
        let raw = "示例群\n[3条] 甲: 第一行\n第二行\n10:04\n消息免打扰\n";
        let c = parse_conversation(raw, "session_item_示例群", true, rect(10));
        assert_eq!(c.title, "示例群");
        assert_eq!(c.preview, "[3条] 甲: 第一行\n第二行");
        assert_eq!(c.time.as_deref(), Some("10:04"));
        assert!(c.muted);
        assert!(c.selected);
    }

    #[test]
    fn parses_weekday_without_muted_marker() {
        let c = parse_conversation(
            "文件传输助手\n[图片] \n星期二\n",
            "session_item_文件传输助手",
            false,
            rect(0),
        );
        assert_eq!(c.title, "文件传输助手");
        assert_eq!(c.preview, "[图片]");
        assert_eq!(c.time.as_deref(), Some("星期二"));
        assert!(!c.muted);
    }

    #[test]
    fn missing_time_keeps_preview_intact() {
        let c = parse_conversation(
            "联系人\n只有一句预览",
            "session_item_联系人",
            false,
            rect(0),
        );
        assert_eq!(c.preview, "只有一句预览");
        assert_eq!(c.time, None);
    }

    #[test]
    fn colon_preview_text_is_not_treated_as_time() {
        for line in [
            "https://a.co",
            "备注: 1:2",
            "比例1:2",
            "A: 好的",
            "25:70",
            "12:99",
        ] {
            let raw = format!("联系人\n{line}");
            let c = parse_conversation(&raw, "session_item_联系人", false, rect(0));
            assert_eq!(c.preview, line, "预览不应被误删：{line}");
            assert_eq!(c.time, None, "不应识别为时间：{line}");
        }
    }

    #[test]
    fn numeric_time_and_date_shapes_are_recognized() {
        for value in [
            "9:05",
            "23:59",
            "23:59:59",
            "0:00",
            "2026/12/27",
            "2026-12-27",
            "2026/1/2",
            "2026年1月2日",
            "12/27",
            "昨天",
            "星期三",
            "下午 3:05",
        ] {
            let raw = format!("联系人\n摘要正文\n{value}");
            let c = parse_conversation(&raw, "session_item_联系人", false, rect(0));
            assert_eq!(c.time.as_deref(), Some(value), "应识别为时间：{value}");
            assert_eq!(c.preview, "摘要正文");
        }
    }

    #[test]
    fn nb21_title_falls_back_to_automation_id_and_survives() {
        let c = parse_conversation(
            "\u{a0}\n[动画表情]\n00:50\n",
            "session_item_x",
            false,
            rect(0),
        );
        assert_eq!(c.title, "x");
        assert_eq!(c.preview, "[动画表情]");
        assert_eq!(c.time.as_deref(), Some("00:50"));
    }

    #[test]
    fn overlap_merge_deduplicates_shifted_window() {
        let a = msg(MessageKind::Time, "10:00");
        let b = msg(MessageKind::Text, "old");
        let c = msg(MessageKind::Text, "middle");
        let d = msg(MessageKind::Text, "new");
        let mut known = vec![c.clone(), d.clone()];
        let added = merge_older_frame(&mut known, &[a.clone(), b.clone(), c.clone(), d.clone()]);
        assert_eq!(added, 2);
        assert_eq!(known, vec![a, b, c, d]);
    }

    #[test]
    fn identical_consecutive_messages_are_not_collapsed() {
        let ok = msg(MessageKind::Text, "OK");
        let other = msg(MessageKind::Text, "tail");
        let mut known = vec![ok.clone(), ok.clone(), other.clone()];
        let frame = vec![ok.clone(), ok.clone(), ok.clone(), other.clone()];
        // 真正新增的是一条更早的 OK；帧尾 3 条与已知前 3 条对齐。
        assert_eq!(merge_older_frame(&mut known, &frame), 1);
        assert_eq!(known.len(), 4);
        assert!(known.iter().take(3).all(|m| m.text == "OK"));
    }

    #[test]
    fn identical_frame_adds_nothing() {
        let known_orig = vec![msg(MessageKind::Text, "a"), msg(MessageKind::Text, "b")];
        let mut known = known_orig.clone();
        assert_eq!(merge_older_frame(&mut known, &known_orig), 0);
        assert_eq!(known, known_orig);
    }

    #[test]
    fn disjoint_frame_is_prepended_not_dropped() {
        let mut known = vec![msg(MessageKind::Text, "new")];
        let frame = vec![msg(MessageKind::Text, "older")];
        assert_eq!(merge_older_frame(&mut known, &frame), 1);
        let texts: Vec<_> = known.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["older", "new"]);
    }
}
#[cfg(test)]
mod perf_tests {
    use super::*;
    use std::time::{Duration, Instant};

    // 改造前的实现原样保留，作为随机对拍与滚动合并的等价基准。
    fn merge_older_frame_ref(known: &mut Vec<UiMessage>, frame: &[UiMessage]) -> usize {
        if frame.is_empty() || known.is_empty() {
            if known.is_empty() && !frame.is_empty() {
                known.extend_from_slice(frame);
                return frame.len();
            }
            return 0;
        }
        let max_overlap = frame.len().min(known.len());
        for overlap in (1..=max_overlap).rev() {
            let frame_tail = &frame[frame.len() - overlap..];
            let known_head = &known[..overlap];
            if frame_tail
                .iter()
                .zip(known_head)
                .all(|(left, right)| same_identity(left, right))
            {
                let prefix_len = frame.len() - overlap;
                if prefix_len == 0 {
                    return 0;
                }
                let mut merged = Vec::with_capacity(frame.len() + known.len() - overlap);
                merged.extend_from_slice(&frame[..prefix_len]);
                merged.extend_from_slice(known);
                *known = merged;
                return prefix_len;
            }
        }
        let prefix_len = frame.len();
        let mut merged = Vec::with_capacity(frame.len() + known.len());
        merged.extend_from_slice(frame);
        merged.extend_from_slice(known);
        *known = merged;
        prefix_len
    }

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % n.max(1) as u64) as usize
        }

        fn range(&mut self, lo: usize, hi: usize) -> usize {
            lo + self.below(hi.saturating_sub(lo))
        }
    }

    fn msg_with(kind: MessageKind, class_name: &str, text: &str, top: i32, left: i32) -> UiMessage {
        UiMessage {
            kind,
            text: text.to_string(),
            class_name: class_name.to_string(),
            bounds: ScreenRect {
                left,
                top,
                right: left + 120,
                bottom: top + 24,
            },
        }
    }

    fn rand_msg(rng: &mut Rng) -> UiMessage {
        let kinds = [
            MessageKind::Text,
            MessageKind::Image,
            MessageKind::Time,
            MessageKind::Other,
        ];
        let texts = [
            "",
            "OK",
            "OK",
            "好的",
            "连续文本",
            "正文🚀 emoji",
            "一段较长的中文消息正文，用来放大 String 堆深拷贝的真实字节开销。",
        ];
        let classes = [
            "mmui::ChatTextItemView",
            "mmui::ChatImageItemView",
            "mmui::ChatOtherItemView",
            "mmui::XTextView",
            "custom.class",
        ];
        let kind = kinds[rng.below(kinds.len())];
        let text = texts[rng.below(texts.len())];
        let class_name = classes[rng.below(classes.len())];
        // class_name、kind、text 独立采样，覆盖「同 text 不同 class_name」以及不同 bounds 组合。
        msg_with(
            kind,
            class_name,
            text,
            rng.range(0, 30) as i32,
            rng.range(0, 6) as i32,
        )
    }

    fn ok_msg() -> UiMessage {
        msg_with(MessageKind::Text, "mmui::ChatTextItemView", "OK", 0, 0)
    }

    #[test]
    fn merge_older_frame_matches_reference_50k_random_cases() {
        let mut rng = Rng(0x5049_5A4C_4F4C_3101);
        for case_idx in 0..50_000usize {
            let mut known = Vec::new();
            let mut frame = Vec::new();
            match case_idx % 6 {
                0 => {
                    // 完全独立随机帧与历史
                    let lk = rng.range(0, 40);
                    let lf = rng.range(0, 40);
                    for _ in 0..lk {
                        known.push(rand_msg(&mut rng));
                    }
                    for _ in 0..lf {
                        frame.push(rand_msg(&mut rng));
                    }
                }
                1 => {
                    // 构造确定重叠长度 ov（含 ov == lf 即 prefix_len == 0 的整帧后缀重叠）
                    let lk = rng.range(0, 50);
                    for _ in 0..lk {
                        known.push(rand_msg(&mut rng));
                    }
                    let lf = rng.range(0, 40);
                    let max_ov = lf.min(known.len());
                    let ov = rng.range(0, max_ov + 1);
                    let prefix_len = lf - ov;
                    for _ in 0..prefix_len {
                        frame.push(rand_msg(&mut rng));
                    }
                    frame.extend_from_slice(&known[..ov]);
                }
                2 => {
                    // 空帧 / 空 known / 双侧空
                    if case_idx % 2 == 0 {
                        for _ in 0..rng.range(0, 20) {
                            known.push(rand_msg(&mut rng));
                        }
                    } else {
                        for _ in 0..rng.range(0, 20) {
                            frame.push(rand_msg(&mut rng));
                        }
                    }
                }
                3 => {
                    // 连续同文 OK，靠位置对齐不能集合去重
                    for _ in 0..rng.range(0, 25) {
                        known.push(ok_msg());
                    }
                    for _ in 0..rng.range(0, 25) {
                        frame.push(ok_msg());
                    }
                }
                4 => {
                    // 同 text 不同 class_name / kind：identity 不同不能误判重叠
                    let lk = rng.range(1, 25);
                    for i in 0..lk {
                        let cls = if i % 2 == 0 {
                            "mmui::ChatTextItemView"
                        } else {
                            "mmui::ChatOtherItemView"
                        };
                        known.push(msg_with(MessageKind::Text, cls, "同文异类", 10, 0));
                    }
                    let lf = rng.range(1, 25);
                    for i in 0..lf {
                        let cls = if (i + 1) % 2 == 0 {
                            "mmui::ChatTextItemView"
                        } else {
                            "mmui::ChatOtherItemView"
                        };
                        frame.push(msg_with(MessageKind::Text, cls, "同文异类", 20, 5));
                    }
                }
                _ => {
                    // 相同 identity 但不同 bounds：重叠按 identity 判定，元素本体 bounds 各自保留
                    let base = rand_msg(&mut rng);
                    let lk = rng.range(1, 30);
                    for i in 0..lk {
                        let mut m = base.clone();
                        m.bounds.top = i as i32 * 10;
                        known.push(m);
                    }
                    let lf = rng.range(1, 30);
                    for i in 0..lf {
                        let mut m = base.clone();
                        m.bounds.top = 500 + i as i32 * 10;
                        frame.push(m);
                    }
                }
            }

            let mut k_new = known.clone();
            let mut k_ref = known.clone();
            let ret_new = merge_older_frame(&mut k_new, &frame);
            let ret_ref = merge_older_frame_ref(&mut k_ref, &frame);
            assert_eq!(ret_new, ret_ref, "case {case_idx} 返回新增条数不一致");
            assert_eq!(k_new, k_ref, "case {case_idx} 合并后序列不一致");
        }

        // 显式锁定三个关键返回契约：空 known、空 frame、prefix_len == 0。
        let mut empty_known: Vec<UiMessage> = Vec::new();
        let frame = vec![ok_msg(), ok_msg()];
        assert_eq!(merge_older_frame(&mut empty_known, &frame), 2);
        assert_eq!(empty_known, frame);
        let mut known = vec![ok_msg(), ok_msg()];
        assert_eq!(merge_older_frame(&mut known, &[]), 0);
        assert_eq!(merge_older_frame(&mut known, &frame), 0);
        assert_eq!(known, frame);
    }

    #[test]
    fn merge_older_frame_100_page_scroll_matches_reference_every_page() {
        let mut rng = Rng(0x1009_5EED_CAFE_BABE);
        // 30 组真实感滚动会话：随机步长含 0（原地不动）、小步重叠与跨视口大跳。
        for sim in 0..30usize {
            let pool: Vec<UiMessage> = (0..2_500).map(|_| rand_msg(&mut rng)).collect();
            let mut pos = 2_200usize;
            let mut k_new: Vec<UiMessage> = pool[pos..pos + 40].to_vec();
            let mut k_ref = k_new.clone();
            for page in 0..100usize {
                let steps = [0usize, 1, 2, 5, 12, 45, 80];
                let step = steps[rng.below(steps.len())];
                pos = pos.saturating_sub(step);
                let end = (pos + 40).min(pool.len());
                let start = pos.min(end);
                let frame = pool[start..end].to_vec();
                let ret_new = merge_older_frame(&mut k_new, &frame);
                let ret_ref = merge_older_frame_ref(&mut k_ref, &frame);
                assert_eq!(ret_new, ret_ref, "会话 {sim} 第 {page} 页返回值不一致");
                assert_eq!(k_new, k_ref, "会话 {sim} 第 {page} 页合并结果不一致");
            }
        }

        // 模拟 base=20、每页固定 +20 连续滚 100 页的确定性增长过程。
        let mut history = Vec::new();
        for id in 0..2_020usize {
            history.push(msg_with(
                MessageKind::Text,
                "mmui::ChatTextItemView",
                &format!("消息#{id}"),
                (id % 50) as i32,
                0,
            ));
        }
        let mut k_new = history[2_000..].to_vec();
        let mut k_ref = k_new.clone();
        for page in 1..=100usize {
            let start = 2_000usize.saturating_sub(page * 20);
            let frame = history[start..start + 40].to_vec();
            let ret_new = merge_older_frame(&mut k_new, &frame);
            let ret_ref = merge_older_frame_ref(&mut k_ref, &frame);
            assert_eq!(ret_new, ret_ref);
            assert_eq!(ret_new, 20);
            assert_eq!(k_new, k_ref);
        }
        assert_eq!(k_new.len(), 20 + 100 * 20);
    }

    #[test]
    fn merge_older_frame_bench_and_copy_bytes_report() {
        // base=20，每页 frame = 20 条唯一更早消息 + known 前 20 条，保证 overlap=20、prefix_len=20。
        let make_msg = |id: usize| {
            msg_with(
                MessageKind::Text,
                "mmui::ChatTextItemView",
                &format!("历史消息 #{id}，带正文内容用于测量 String 深拷贝开销"),
                (id % 40) as i32,
                0,
            )
        };
        let base: Vec<UiMessage> = (0..20).map(make_msg).collect();
        let mut sim_known = base.clone();
        let mut next_id = 20usize;
        let mut frames: Vec<Vec<UiMessage>> = Vec::with_capacity(100);
        for _ in 0..100 {
            let mut frame: Vec<UiMessage> = (next_id..next_id + 20).map(make_msg).collect();
            next_id += 20;
            let overlap_take = sim_known.len().min(20);
            frame.extend_from_slice(&sim_known[..overlap_take]);
            let added = merge_older_frame(&mut sim_known, &frame);
            assert_eq!(added, 20, "测试构造每页应恰好新增 20 条");
            frames.push(frame);
        }
        assert_eq!(sim_known.len(), 2_020);

        // 统计每 100 页序列的逻辑拷贝字节（纯正确性预检同时核对参考与新实现完全一致）。
        let mut k_stat = base.clone();
        let mut ref_string_bytes = 0usize;
        let mut new_string_bytes = 0usize;
        let mut ref_struct_bytes = 0usize;
        let mut new_struct_bytes_moved = 0usize;
        let mut ref_items_cloned = 0usize;
        let mut new_items_cloned = 0usize;
        let msg_size = core::mem::size_of::<UiMessage>();
        for page in &frames {
            let old_len = k_stat.len();
            let inserted = merge_older_frame_ref(&mut k_stat, page);
            assert_eq!(k_stat.len(), old_len + inserted);
            ref_items_cloned += k_stat.len();
            ref_struct_bytes += k_stat.len() * msg_size;
            ref_string_bytes += k_stat
                .iter()
                .map(|m| m.text.len() + m.class_name.len())
                .sum::<usize>();
            // splice 只对前 inserted 个新增元素做 cloned()；其余老元素的 String 堆缓冲原样不动。
            new_items_cloned += inserted;
            new_string_bytes += k_stat[..inserted]
                .iter()
                .map(|m| m.text.len() + m.class_name.len())
                .sum::<usize>();
            new_struct_bytes_moved += old_len * msg_size;
        }
        let mut k_verify_ref = base.clone();
        for page in &frames {
            merge_older_frame_ref(&mut k_verify_ref, page);
        }
        assert_eq!(k_stat, k_verify_ref);
        assert_eq!(k_stat.len(), 2_020);

        let run_old = || {
            let mut k = base.clone();
            let t = Instant::now();
            for page in &frames {
                merge_older_frame_ref(std::hint::black_box(&mut k), page);
            }
            let elapsed = t.elapsed();
            std::hint::black_box(&k);
            elapsed
        };
        let run_new = || {
            let mut k = base.clone();
            let t = Instant::now();
            for page in &frames {
                merge_older_frame(std::hint::black_box(&mut k), page);
            }
            let elapsed = t.elapsed();
            std::hint::black_box(&k);
            elapsed
        };

        for _ in 0..3 {
            let _ = run_old();
            let _ = run_new();
        }
        let mut old_times: Vec<Duration> = Vec::new();
        let mut new_times: Vec<Duration> = Vec::new();
        for _ in 0..9 {
            old_times.push(run_old());
            new_times.push(run_new());
        }
        old_times.sort();
        new_times.sort();
        let old_min = old_times[0];
        let new_min = new_times[0];
        let old_med = old_times[old_times.len() / 2];
        let new_med = new_times[new_times.len() / 2];
        let old_ms = old_med.as_secs_f64() * 1_000.0;
        let new_ms = new_med.as_secs_f64() * 1_000.0;
        let speedup = old_med.as_secs_f64() / new_med.as_secs_f64().max(1e-12);
        let old_min_ms = old_min.as_secs_f64() * 1_000.0;
        let new_min_ms = new_min.as_secs_f64() * 1_000.0;
        let ref_kb = ref_string_bytes as f64 / 1024.0;
        let new_kb = new_string_bytes as f64 / 1024.0;
        let moved_kb = new_struct_bytes_moved as f64 / 1024.0;
        let ref_struct_kb = ref_struct_bytes as f64 / 1024.0;
        let kept_ratio = new_string_bytes as f64 * 100.0 / ref_string_bytes.max(1) as f64;
        println!(
            "merge_older_frame (base=20, 每页+20, 100页至2020条): 旧中位 {old_ms:.3} ms (最小 {old_min_ms:.3} ms) vs 新中位 {new_ms:.3} ms (最小 {new_min_ms:.3} ms), 加速 {speedup:.2}x"
        );
        println!(
            "merge_older_frame 每100页拷贝量: 旧深拷贝 UiMessage {ref_items_cloned} 条 / String 载荷 {ref_kb:.1} KiB / Vec元素写入 {ref_struct_kb:.1} KiB；新仅clone前缀 {new_items_cloned} 条 / String 载荷 {new_kb:.1} KiB（旧路径的 {kept_ratio:.2}%），老 String 堆零拷贝，仅原地移动 Vec 元素 {moved_kb:.1} KiB"
        );
    }
}
