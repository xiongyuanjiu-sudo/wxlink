    use super::*;

    fn make_item(
        lid: &str,
        time: i64,
        wxid: Option<&str>,
        name: &str,
        is_self: bool,
        text: &str,
    ) -> ContextItem {
        ContextItem::new(
            MessageKey::new("message_0.db", "Msg_abc", lid),
            Speaker::new(wxid.map(str::to_string), name),
            is_self,
            text,
            time,
        )
    }

    fn default_req<'a>(
        history: &'a [ContextItem],
        batch: &'a [ContextItem],
        cfg: &'a BuilderConfig,
    ) -> ContextRequest<'a> {
        ContextRequest {
            persona: "你是大肥鱼，说话简短自然。",
            is_group: true,
            group_title: "周末爬山群",
            peer_title: "老张",
            history,
            batch,
            state: None,
            cfg,
        }
    }

    fn count_occurrences(msgs: &[ChatMessage], needle: &str) -> usize {
        msgs.iter().map(|m| m.content.matches(needle).count()).sum()
    }

    fn sample_row(
        local_id: &str,
        local_type: i64,
        text: &str,
        is_self: bool,
    ) -> wxlink_message::MessageRow {
        wxlink_message::MessageRow {
            db: "message_1.db".to_string(),
            local_id: local_id.to_string(),
            sender_id: "7".to_string(),
            sender_name: "wxid_fallback".to_string(),
            is_self,
            local_type,
            create_time: 1_700_000_000,
            body: String::new(),
            group_sender: None,
            kind: "text".to_string(),
            text: text.to_string(),
            error: None,
            sender_display: "小明".to_string(),
            sender_wxid: "wxid_ming".to_string(),
            quote_text: None,
        }
    }

    #[test]
    fn followup_keeps_previous_bot_reply_and_excludes_only_batch_keys() {
        let q1 = make_item("1", 100, Some("wxid_a"), "阿明", false, "Q1 晚上吃啥");
        let a1 = make_item("2", 101, None, "我", true, "A1 吃火锅吧");
        let q2 = make_item("3", 102, Some("wxid_a"), "阿明", false, "Q2 那家店叫啥来着");
        let history = vec![q1.clone(), a1.clone()];
        let batch = vec![q2.clone()];
        let cfg = BuilderConfig {
            now_unix: None,
            ..Default::default()
        };

        let plan = build(&default_req(&history, &batch, &cfg));

        assert!(
            plan.messages
                .iter()
                .any(|m| m.role == "assistant" && m.content.contains("A1 吃火锅吧")),
            "上一轮 bot 回复必须保留在 assistant 背景里：{:?}",
            plan.messages
        );
        assert_eq!(
            count_occurrences(&plan.messages, "Q2 那家店叫啥来着"),
            1,
            "本批消息只能出现一次（不能既进背景又进本轮）"
        );
        assert_eq!(plan.stats.history_total, 2);
        assert_eq!(plan.included_keys.len(), 2);
        assert!(!plan.included_keys.contains(&q2.key.as_key_string()));
        assert_eq!(plan.current_text, "Q2 那家店叫啥来着");
        assert_eq!(plan.trigger_texts, vec!["Q2 那家店叫啥来着".to_string()]);
        assert_eq!(plan.messages[0].role, "system");
        assert_eq!(plan.system_prompt, plan.messages[0].content);
    }

    #[test]
    fn backlog_newer_messages_are_not_placed_before_current() {
        let m0 = make_item("0", 90, Some("wxid_a"), "阿明", false, "M0_BG_EARLIER");
        let m1_dup = make_item("1", 100, Some("wxid_a"), "阿明", false, "M1_DUP_IN_HISTORY");
        let m_same_sec_newer = make_item(
            "2",
            100,
            Some("wxid_b"),
            "小红",
            false,
            "M_SAME_SEC_LATER_LID",
        );
        let m2_future = make_item("3", 105, Some("wxid_a"), "阿明", false, "M2_FUTURE_105");
        let m3_future = make_item("4", 110, Some("wxid_b"), "小红", false, "M3_FUTURE_110");
        let history = vec![
            m3_future.clone(),
            m0.clone(),
            m2_future.clone(),
            m1_dup.clone(),
            m0.clone(), // 重复 key
            m_same_sec_newer.clone(),
        ];
        let batch = vec![make_item(
            "1",
            100,
            Some("wxid_a"),
            "阿明",
            false,
            "M1_CURRENT_TEXT",
        )];
        let cfg = BuilderConfig::default();

        let plan = build(&default_req(&history, &batch, &cfg));

        assert_eq!(plan.stats.history_total, 1, "只有 msg0 是合法背景");
        assert_eq!(plan.included_keys, vec![m0.key.as_key_string()]);
        assert_eq!(count_occurrences(&plan.messages, "M0_BG_EARLIER"), 1);
        assert_eq!(count_occurrences(&plan.messages, "M1_DUP_IN_HISTORY"), 0);
        assert_eq!(count_occurrences(&plan.messages, "M1_CURRENT_TEXT"), 1);
        assert_eq!(count_occurrences(&plan.messages, "M_SAME_SEC_LATER_LID"), 0);
        assert_eq!(count_occurrences(&plan.messages, "M2_FUTURE_105"), 0);
        assert_eq!(count_occurrences(&plan.messages, "M3_FUTURE_110"), 0);

        // 同秒但 local_id 更小的历史应保留（(100, 0) <= (100, 1)）。
        let m_earlier_lid = make_item("0b", 100, Some("wxid_b"), "小红", false, "SAME_SEC_OLDER");
        let mut m_earlier_lid = m_earlier_lid;
        m_earlier_lid.key.local_id = "0".to_string();
        let plan2 = build(&default_req(&[m_earlier_lid], &batch, &cfg));
        assert_eq!(count_occurrences(&plan2.messages, "SAME_SEC_OLDER"), 1);

        // batch 末尾时间未知（time <= 0）时退化为只按 key 剔除，不误杀有时刻的背景。
        let old_bg = make_item(
            "50",
            500,
            Some("wxid_a"),
            "阿明",
            false,
            "BG_WITH_KNOWN_TIME",
        );
        let unknown_time_batch =
            make_item("99", 0, Some("wxid_a"), "阿明", false, "BATCH_UNKNOWN_TIME");
        let plan3 = build(&default_req(&[old_bg], &[unknown_time_batch], &cfg));
        assert_eq!(count_occurrences(&plan3.messages, "BG_WITH_KNOWN_TIME"), 1);
        assert_eq!(count_occurrences(&plan3.messages, "BATCH_UNKNOWN_TIME"), 1);
    }

    #[test]
    fn same_person_mixed_wxid_and_nickname_does_not_split() {
        // 1) 同一 wxid 在历史和本轮同名 -> 不拆；再来一个不同 wxid 撞同昵称 -> 只有它俩编 #1/#2，
        //    且同一 wxid 在历史和本轮编号完全一致。
        let h_a1 = make_item("1", 100, Some("wxid_a"), "老张", false, "我是老张第一句");
        let h_b = make_item("2", 101, Some("wxid_b"), "老张", false, "我是另一个老张");
        let h_a2 = make_item("3", 102, Some("wxid_a"), "老张", false, "我是老张第二句");
        let batch = vec![make_item(
            "4",
            103,
            Some("wxid_a"),
            "老张",
            false,
            "老张连发本轮",
        )];
        let cfg = BuilderConfig::default();

        let plan = build(&default_req(&[h_a1, h_b, h_a2], &batch, &cfg));
        let bg_all: String = plan.messages[1..plan.messages.len() - 1]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let cur = &plan.messages.last().unwrap().content;

        assert!(bg_all.contains("老张#1：我是老张第一句"), "背景：{bg_all}");
        assert!(bg_all.contains("老张#2：我是另一个老张"), "背景：{bg_all}");
        assert!(bg_all.contains("老张#1：我是老张第二句"), "背景：{bg_all}");
        assert!(
            cur.contains("老张#1：老张连发本轮"),
            "本轮与背景同一 wxid 编号必须一致：{cur}"
        );
        assert!(
            cur.contains("- 当前说话人：老张#1"),
            "状态块当前说话人也用同一消歧标签：{cur}"
        );

        // 2) 没有 wxid 时不产生假消歧：不同昵称保持各自昵称，机器串回落 ANONYMOUS 且不加「对方：」前缀。
        let n1 = make_item("1", 100, None, "昵称甲", false, "话一");
        let n2 = make_item("2", 101, None, "昵称乙", false, "话二");
        let n3 = make_item("3", 102, None, "wxid_machine", false, "话三");
        let n4 = make_item("4", 103, None, "昵称甲", false, "话四");
        let b = vec![make_item("5", 104, None, "昵称乙", false, "本轮话")];
        let plan_none = build(&default_req(&[n1, n2, n3, n4], &b, &cfg));
        let joined: String = plan_none
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("昵称甲：话一"),
            "没有 wxid 的昵称不拆号：{joined}"
        );
        assert!(
            joined.contains("昵称甲：话四"),
            "同名同无 wxid 前后一致：{joined}"
        );
        assert!(
            joined.contains("昵称乙：话二"),
            "不同昵称不因都没 wxid 而合并：{joined}"
        );
        assert!(!joined.contains("昵称甲#"), "无 wxid 绝不编假号：{joined}");
        assert!(!joined.contains("wxid_machine"), "机器串不当人名展示");
        assert!(!joined.contains("对方："), "ANONYMOUS 在群里不加前缀");

        // 3) 同一个人在不同消息里昵称变了但 wxid 相同：各自显示各自昵称原文，绝不因为昵称不同而编不同假人号。
        let rename1 = make_item("1", 100, Some("wxid_same"), "旧昵称", false, "改名前");
        let rename2 = make_item("2", 101, Some("wxid_same"), "新昵称", false, "改名后");
        let plan_rn = build(&default_req(&[rename1, rename2], &batch[..0], &cfg));
        let rn_text: String = plan_rn
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rn_text.contains("旧昵称：改名前") || rn_text.contains("旧昵称"));
        assert!(!rn_text.contains("旧昵称#") && !rn_text.contains("新昵称#"));
    }

    #[test]
    fn system_is_stable_across_turns_and_keeps_rules_under_tiny_budget() {
        let cfg1 = BuilderConfig {
            now_unix: Some(1_700_000_000),
            ..Default::default()
        };
        let st1 = StateBlockInput {
            mood: "开心，想聊天".to_string(),
            memories: vec!["对方喜欢猫".to_string()],
            intimacy: "常聊熟人".to_string(),
            nickname: "猫奴".to_string(),
        };
        let h1 = vec![make_item(
            "1",
            1_699_999_000,
            Some("wxid_a"),
            "猫奴",
            false,
            "早",
        )];
        let b1 = vec![make_item(
            "2",
            1_700_000_000,
            Some("wxid_a"),
            "猫奴",
            false,
            "今天好累",
        )];
        let req1 = ContextRequest {
            persona: "你是大肥鱼。",
            is_group: true,
            group_title: "加班吐槽群",
            peer_title: "猫奴",
            history: &h1,
            batch: &b1,
            state: Some(&st1),
            cfg: &cfg1,
        };
        let p1 = build(&req1);

        let cfg2 = BuilderConfig {
            now_unix: Some(1_800_000_000),
            ..Default::default()
        };
        let st2 = StateBlockInput {
            mood: "有点烦，不想说话，这是一段完全不同的心情文本".to_string(),
            memories: vec!["对方搬家了".to_string(), "养了只狗".to_string()],
            intimacy: "铁瓷死党".to_string(),
            nickname: "另一个备注".to_string(),
        };
        let h2 = vec![make_item(
            "9",
            1_799_999_000,
            Some("wxid_z"),
            "陌生人",
            false,
            "别的历史",
        )];
        let b2 = vec![make_item(
            "10",
            1_800_000_000,
            Some("wxid_z"),
            "陌生人",
            false,
            "完全不同的本轮内容",
        )];
        let req2 = ContextRequest {
            persona: "你是大肥鱼。",
            is_group: false,
            group_title: "另一个群名",
            peer_title: "陌生人",
            history: &h2,
            batch: &b2,
            state: Some(&st2),
            cfg: &cfg2,
        };
        let p2 = build(&req2);

        assert_eq!(
            p1.messages[0].content, p2.messages[0].content,
            "system 必须跨轮字节级稳定"
        );
        assert!(p1.system_prompt.contains(FORMAT_RULES_MARKER));
        assert!(p1.system_prompt.contains(FOCUS_RULES_MARKER));
        assert!(!p1.system_prompt.contains("加班吐槽群"));
        assert!(!p1.system_prompt.contains("对方喜欢猫"));

        // 无 persona 时 system 也必须远小于 400 token（保证 hard=1000 的 allowance>=667 放得下的同时不截铁律）。
        let bare_sys = compose_stable_system("");
        let bare_cost = MSG_OVERHEAD + estimate_tokens(&bare_sys);
        assert!(bare_cost < 400, "裸 system token 过高：{bare_cost}");
        assert!(bare_sys.contains(FORMAT_RULES_MARKER) && bare_sys.contains(FOCUS_RULES_MARKER));

        // 极小硬预算 + 超大输出预留（reserve 被夹到 hard/3）+ 5000 字人设 + 巨长 batch + 引用 + 折叠提示。
        let huge_persona = "人设条款。".repeat(1_000); // 5000 字
        let long_quote = "引".repeat(200);
        let huge_batch: Vec<ContextItem> = (0..5)
            .map(|i| {
                let mut it = make_item(
                    &(100 + i).to_string(),
                    1_700_100_000 + i,
                    Some("wxid_b"),
                    "话痨",
                    false,
                    &"这是一段非常非常长的本轮消息，里面还有 emoji 😀🎉 和日志 INFO error stacktrace。".repeat(40),
                );
                it.quote = Some(long_quote.clone());
                it
            })
            .collect();
        let history: Vec<ContextItem> = (0..30)
            .map(|i| {
                let mut it = make_item(
                    &i.to_string(),
                    1_699_000_000 + i * 10_000,
                    Some("wxid_a"),
                    "甲",
                    i % 3 == 0,
                    &"历史长消息内容。".repeat(50),
                );
                it.quote = Some(long_quote.clone());
                it
            })
            .collect();
        let st_tiny = StateBlockInput {
            mood: "心情描述".repeat(100),
            memories: (0..20)
                .map(|i| format!("记忆第{i}条{}", "长".repeat(60)))
                .collect(),
            intimacy: "铁瓷死党".to_string(),
            nickname: "话痨本痨".to_string(),
        };
        let cfg_tiny = BuilderConfig {
            max_tokens: 1_000,
            max_output_tokens: 8_000,
            now_unix: Some(1_700_100_001),
            identity_name: "大肥鱼".to_string(),
            ..Default::default()
        };
        let req_tiny = ContextRequest {
            persona: &huge_persona,
            is_group: true,
            group_title: "测试群",
            peer_title: "话痨",
            history: &history,
            batch: &huge_batch,
            state: Some(&st_tiny),
            cfg: &cfg_tiny,
        };
        let pt = build(&req_tiny);
        assert!(
            pt.system_prompt.contains(FORMAT_RULES_MARKER),
            "极小预算也不能丢格式铁律"
        );
        assert!(
            pt.system_prompt.contains(FOCUS_RULES_MARKER),
            "极小预算也不能丢聚焦铁律"
        );
        assert!(
            pt.stats.persona_overflow,
            "5000 字人设配 1000 硬预算应触发 persona_overflow"
        );
        assert_eq!(pt.stats.budget, 1_000);
        assert_eq!(pt.stats.output_reserve, 333);
        assert!(
            pt.stats.tokens <= pt.stats.budget - pt.stats.output_reserve,
            "tokens={} 超出 allowance={}",
            pt.stats.tokens,
            pt.stats.budget - pt.stats.output_reserve
        );
        assert_eq!(pt.stats.tokens, total_tokens(&pt.messages));
        assert_eq!(pt.messages.last().unwrap().role, "user");
        assert!(pt.messages.last().unwrap().content.contains(BATCH_MARKER));
        assert_eq!(pt.trigger_texts.len(), huge_batch.len());
        assert!(
            pt.trigger_texts[0].chars().count() > 1_000,
            "规则匹配原文不被预算截短"
        );

        // 人设适中但本轮巨大时：人设仍保留，只压缩本轮正文。
        let mid_persona = "你是大肥鱼。".repeat(20);
        let req_mid = ContextRequest {
            persona: &mid_persona,
            cfg: &cfg_tiny,
            ..req_tiny
        };
        let pm = build(&req_mid);
        assert!(!pm.stats.persona_overflow);
        assert!(pm.system_prompt.starts_with(&mid_persona));
        assert!(pm.stats.tokens + pm.stats.output_reserve <= pm.stats.budget);
    }

    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % (n as u64)) as usize
        }
    }

    #[test]
    fn final_budget_invariant_with_quotes_gaps_and_fold_notices_property_sweep() {
        let mut rng = Lcg(0x5EED_1234_ABCD_9876);
        let names = ["阿伟", "小红", "张伟", "大壮", ANONYMOUS, "wxid_hidden"];
        let wxids = ["wxid_a", "wxid_b", "wxid_c", "wxid_d"];

        for case in 0..320usize {
            let max_tokens = 1_000 + rng.below(149_001);
            let max_output_tokens = (100 + rng.below(7_901)) as u32;
            let recent_full = rng.below(21);
            let max_message_chars = 10 + rng.below(500);
            let max_single_chars = 5 + rng.below(4_000);
            let identity_name = if rng.below(4) == 0 { "" } else { "大肥鱼" };
            let now_unix = if rng.below(2) == 0 {
                None
            } else {
                Some(1_700_000_000 + (case as i64) * 100_000)
            };
            let is_group = rng.below(2) == 0;
            let group_title = if rng.below(4) == 0 {
                ""
            } else {
                "随机测试群"
            };

            let cfg = BuilderConfig {
                max_tokens,
                max_output_tokens,
                recent_full,
                max_message_chars,
                max_single_chars,
                identity_name: identity_name.to_string(),
                now_unix,
            };

            let base_time = 1_699_000_000 + (case as i64) * 10_000;
            let batch_n = 1 + rng.below(5);
            let mut batch = Vec::new();
            for i in 0..batch_n {
                let kind = rng.below(4);
                let body = match kind {
                    0 => format!("第{i}条中文新消息😀✨ 小鲸鱼"),
                    1 => "INFO [worker-3] retrying request after timeout... "
                        .repeat(3 + rng.below(30)),
                    2 => "😀🎉🐳✨".repeat(10 + rng.below(60)),
                    _ => "短".to_string(),
                };
                let mut it = make_item(
                    &(1_000 + i as i64).to_string(),
                    base_time + i as i64 * rng.below(5) as i64,
                    if rng.below(5) == 0 {
                        None
                    } else {
                        Some(wxids[rng.below(4)])
                    },
                    names[rng.below(names.len())],
                    false,
                    &body,
                );
                it.mentioned_me = rng.below(4) == 0;
                if rng.below(2) == 0 {
                    it.quote = Some("引用摘要😀".repeat(rng.below(40)));
                }
                batch.push(it);
            }
            // 打乱时间制造部分同秒、确保调用方契约允许的时间正序不成立时也不 panic（排序在 history 做）。
            // 这里保持 batch 时间非递减以贴合契约：
            batch.sort_by_key(|b| (b.time, b.key.local_num()));

            let hist_n = rng.below(45);
            let mut history = Vec::new();
            for i in 0..hist_n {
                let mode = rng.below(10);
                let (lid, time) = if mode < 2 && !batch.is_empty() {
                    // 故意把本批 key 塞进 history
                    let b = &batch[rng.below(batch.len())];
                    (b.key.local_id.clone(), b.time)
                } else if mode < 5 {
                    // 未来消息（比 batch 晚）
                    (
                        format!("{}", 2_000 + i),
                        base_time + 5_000 + i as i64 * 3_600,
                    )
                } else {
                    // 更早或同秒历史，跨 0 到几天制造 gap cue
                    let dt = rng.below(400_000) as i64;
                    (format!("{}", 100 + i), base_time - dt)
                };
                let is_self = rng.below(3) == 0;
                let kind = rng.below(5);
                let body = match kind {
                    0 => {
                        if is_self {
                            "我：我：小鲸鱼来也，刚才说的\n我：补充一句".to_string()
                        } else {
                            "对方提到小鲸鱼，不动我：".to_string()
                        }
                    }
                    1 => "ERROR 2026-12-25 stack backtrace: 0xdeadbeef".repeat(5 + rng.below(120)),
                    2 => "😀🐳🎉".repeat(rng.below(80) + 1),
                    3 => "长".repeat(300 + rng.below(5_000)),
                    _ => format!("第{i}条普通聊天内容，{i}"),
                };
                let mut it = make_item(
                    &lid,
                    time,
                    if rng.below(4) == 0 {
                        None
                    } else {
                        Some(wxids[rng.below(4)])
                    },
                    names[rng.below(names.len())],
                    is_self,
                    &body,
                );
                if rng.below(2) == 0 {
                    // 引用长度 0..=200 字
                    let qlen = rng.below(201);
                    it.quote = Some(
                        "引文abc😀"
                            .repeat(qlen / 5 + 1)
                            .chars()
                            .take(qlen)
                            .collect(),
                    );
                }
                history.push(it);
                if rng.below(6) == 0 {
                    // 注入重复 key 测去重
                    history.push(history.last().unwrap().clone());
                }
            }

            let state_storage;
            let state_ref = if rng.below(3) == 0 {
                None
            } else {
                let facts: Vec<String> = (0..rng.below(16))
                    .map(|i| format!("事实{i}：{}", "细节🐳".repeat(1 + rng.below(40))))
                    .collect();
                state_storage = StateBlockInput {
                    mood: if rng.below(2) == 0 {
                        String::new()
                    } else {
                        "心情不错\n想摸鱼".to_string()
                    },
                    memories: facts,
                    intimacy: if rng.below(2) == 0 {
                        String::new()
                    } else {
                        "常聊熟人".to_string()
                    },
                    nickname: if rng.below(2) == 0 {
                        String::new()
                    } else {
                        "阿伟备注".to_string()
                    },
                };
                Some(&state_storage)
            };

            let persona = if rng.below(12) == 0 {
                "超长人设。".repeat(2_000)
            } else {
                "你是大肥鱼，性格随和。".to_string()
            };
            let req = ContextRequest {
                persona: &persona,
                is_group,
                group_title,
                peer_title: "阿伟",
                history: &history,
                batch: &batch,
                state: state_ref,
                cfg: &cfg,
            };
            let plan = build(&req);

            assert_eq!(plan.messages[0].role, "system", "case {case}");
            assert_eq!(plan.system_prompt, plan.messages[0].content, "case {case}");
            let first_non_sys = plan.messages.iter().find(|m| m.role != "system").unwrap();
            assert_eq!(
                first_non_sys.role, "user",
                "首条非 system 必须是 user, case {case}"
            );
            let last = plan.messages.last().unwrap();
            assert_eq!(last.role, "user", "最后一条必须是 user, case {case}");
            assert!(
                last.content.contains(BATCH_MARKER),
                "末尾 user 必含 BATCH_MARKER, case {case}"
            );

            assert_eq!(
                plan.stats.tokens,
                total_tokens(&plan.messages),
                "stats.tokens 必须等于真实拼装统计 case {case}"
            );
            assert!(
                plan.stats.tokens + plan.stats.output_reserve <= plan.stats.budget,
                "超硬预算 case {case}: tokens={} reserve={} budget={}",
                plan.stats.tokens,
                plan.stats.output_reserve,
                plan.stats.budget
            );
            assert!(
                plan.stats.tokens <= plan.stats.budget - plan.stats.output_reserve,
                "超 allowance case {case}"
            );

            let expected_triggers: Vec<String> = batch
                .iter()
                .map(|it| {
                    let raw = if it.is_self {
                        clean_self_text(&it.text, &cfg.identity_name)
                    } else {
                        it.text.clone()
                    };
                    raw.trim().to_string()
                })
                .collect();
            assert_eq!(
                plan.trigger_texts, expected_triggers,
                "trigger_texts 必须是未截断原文 case {case}"
            );
            assert_eq!(
                plan.current_text,
                expected_triggers.join("\n"),
                "case {case}"
            );

            let mut seen = HashSet::new();
            let batch_ks: HashSet<String> = batch.iter().map(|b| b.key.as_key_string()).collect();
            for k in &plan.included_keys {
                assert!(seen.insert(k), "included_keys 不能重复: {k}");
                assert!(!batch_ks.contains(k), "included_keys 不能包含本批 key: {k}");
            }
            assert_eq!(
                plan.included_keys.len(),
                plan.stats.history_full + plan.stats.history_compressed
            );
            assert_eq!(
                plan.stats.history_full + plan.stats.history_compressed + plan.stats.history_folded,
                plan.stats.history_total
            );
            assert!(plan.stats.history_total <= history.len());
            assert!(plan
                .messages
                .iter()
                .all(|m| m.role != "system" || std::ptr::eq(m, &plan.messages[0])));
        }
    }

    #[test]
    fn self_prefix_and_legacy_identity_guards_and_unclipped_rule_texts() {
        // 1) 纯函数清洗护栏单测
        assert_eq!(strip_self_prefix_local("我：我：xx"), "xx");
        assert_eq!(
            strip_self_prefix_local("我: 我: xx\n我：第二行"),
            "xx\n第二行"
        );
        assert_eq!(strip_self_prefix_local("他说我：你好"), "他说我：你好");
        assert_eq!(strip_self_prefix_local("  我：缩进也剥"), "缩进也剥");
        assert_eq!(
            scrub_legacy_identity_local("我是小鲸鱼呀", "大肥鱼"),
            "我是大肥鱼呀"
        );

        // 2) 只有 is_self 才替换旧名与剥前缀；identity_name 空时仍剥前缀但不换旧名
        let h_open = make_item("0", 5, Some("wxid_b"), "阿红", false, "开场白");
        let h_self = make_item(
            "1",
            10,
            None,
            "我",
            true,
            "我：我：我是小鲸鱼\n我：他说我：你好",
        );
        let h_peer = make_item("2", 11, Some("wxid_a"), "阿明", false, "小鲸鱼说我：你好");
        let b_self = make_item("3", 12, None, "我", true, "我：本轮自称小鲸鱼");
        let cfg = BuilderConfig {
            identity_name: "大肥鱼".to_string(),
            max_single_chars: 200,
            recent_full: 8,
            max_message_chars: 200,
            ..Default::default()
        };
        let plan = build(&default_req(&[h_open, h_self, h_peer], &[b_self], &cfg));
        let all: String = plan
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plan.messages.iter().any(|m| m.role == "assistant"));
        let assistant_text: String = plan
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            assistant_text.contains("我是大肥鱼"),
            "self 旧名要换成新名：{assistant_text}"
        );
        assert!(
            assistant_text.contains("他说我：你好"),
            "句中 我： 不动：{assistant_text}"
        );
        assert!(
            !assistant_text.contains("我：我："),
            "self 连续前缀要剥干净：{assistant_text}"
        );
        assert!(
            all.contains("小鲸鱼说我：你好"),
            "对方原话里的小鲸鱼和我：一字不动：{all}"
        );
        assert!(all.contains("本轮自称"), "batch 在末尾消息里");

        // 注意 batch 里 b_self 是 is_self：其 current_text / trigger_texts 是清洗后未截断原文；
        // 模型侧即使 batch_cap 被紧预算截短，trigger_texts 也保持完整。
        let long_text = "完整规则匹配用原文".repeat(100);
        let b_long = make_item("9", 99, Some("wxid_a"), "阿明", false, &long_text);
        let cfg_tight = BuilderConfig {
            identity_name: String::new(), // 关闭旧名替换
            max_tokens: 1_000,
            max_output_tokens: 500,
            max_single_chars: 15,
            ..Default::default()
        };
        let h_legacy_self = make_item("1", 10, None, "我", true, "我：小鲸鱼还在");
        let b_peer_legacy = make_item("2", 20, Some("wxid_a"), "阿明", false, "小鲸鱼还在吗");
        let h_bg_user = make_item("0", 5, Some("wxid_b"), "阿红", false, "背景user");
        let plan2 = build(&default_req(
            &[h_bg_user, h_legacy_self, b_peer_legacy.clone()],
            &[b_peer_legacy, b_long],
            &cfg_tight,
        ));
        let bg_str: String = plan2.messages[1..plan2.messages.len() - 1]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            bg_str.contains("小鲸鱼还在"),
            "identity_name 为空不替换旧名，但仍剥 我：：{bg_str}"
        );
        assert!(
            !bg_str.contains("我：小鲸鱼还在"),
            "identity_name 为空也仍剥 我：：{bg_str}"
        );

        let expected_cur = format!("小鲸鱼还在吗\n{long_text}");
        assert_eq!(plan2.current_text, expected_cur);
        assert_eq!(
            plan2.trigger_texts,
            vec!["小鲸鱼还在吗".to_string(), long_text.clone()]
        );
        assert_eq!(
            plan2.trigger_texts[1].chars().count(),
            long_text.chars().count()
        );
        let last_content = &plan2.messages.last().unwrap().content;
        assert!(
            !last_content.contains(&long_text),
            "模型侧本轮正文应按预算截短，不带全量长文"
        );

        // 非 self 对方正文即使写「我：」也不剥
        let peer_prefix = make_item(
            "5",
            50,
            Some("wxid_c"),
            "小红",
            false,
            "我：这是对方原话开头",
        );
        let plan3 = build(&default_req(&[peer_prefix], &[], &cfg_tight));
        assert!(plan3
            .messages
            .iter()
            .any(|m| m.content.contains("我：这是对方原话开头")));
    }

    #[test]
    fn media_cues_become_natural_hints_without_double_wrapping() {
        assert_eq!(
            sanitize_media_cue("[图片 12.3KB]").as_deref(),
            Some("（发了一张图片）")
        );
        assert_eq!(
            sanitize_media_cue("[语音 3s]").as_deref(),
            Some("（发了一段语音）")
        );
        assert_eq!(
            sanitize_media_cue("[视频号 abc]").as_deref(),
            Some("（分享了一个视频号内容）")
        );
        assert_eq!(
            sanitize_media_cue("（发了一张图片）").as_deref(),
            Some("（发了一张图片）")
        );
        assert_eq!(sanitize_media_cue("zstd 解压失败，123 字节"), None);
        assert_eq!(sanitize_media_cue("[图片 4096 字节]"), None);
        assert_eq!(
            sanitize_media_cue("[引用 张三] 原话内容").as_deref(),
            Some("（引用了张三的话）原话内容")
        );
        assert_eq!(sanitize_media_cue("[微笑]").as_deref(), Some("[微笑]"));

        let mut row_img = sample_row("1", 3, "[图片 12.3KB]", false);
        row_img.quote_text = Some("上一张图".to_string());
        let item_img = ContextItem::from_row(&row_img, "Msg_real", None).expect("图片提示可读");
        assert_eq!(item_img.text, "（发了一张图片）");
        assert_eq!(item_img.key.table, "Msg_real");
        assert_eq!(item_img.key.db, "message_1.db");

        // 已是自然提示的文本不再包一层
        let row_natural = sample_row("2", 3, "（发了一张图片）", false);
        let item_nat = ContextItem::from_row(&row_natural, "Msg_real", None).unwrap();
        assert_eq!(item_nat.text, "（发了一张图片）");
        assert!(!item_nat.text.contains("（（"));

        // 系统消息 / 空文本 / 乱码跳过
        assert!(ContextItem::from_row(
            &sample_row("3", 10000, "撤回了一条消息", false),
            "Msg",
            None
        )
        .is_none());
        assert!(ContextItem::from_row(&sample_row("4", 1, "   ", false), "Msg", None).is_none());
        assert!(ContextItem::from_row(
            &sample_row("5", 1, "\u{FFFD}/\u{FFFD} |E\u{FFFD}abc", false),
            "Msg",
            None
        )
        .is_none());

        // wxid 只取稳定原始 ID，绝不拿 sender_name 昵称冒充；display_name 机器串过滤
        let mut row_noid = sample_row("6", 1, "在吗", false);
        row_noid.sender_wxid = String::new();
        row_noid.sender_display = "wxid_opaque".to_string();
        row_noid.group_sender = None;
        let it_noid = ContextItem::from_message_row(&row_noid, None).unwrap();
        assert_eq!(it_noid.speaker.wxid, None, "没有稳定 ID 时 wxid 为 None");
        assert_eq!(it_noid.speaker.display_name, ANONYMOUS);
        assert!(it_noid.key.table.is_empty());

        let it_hint_id = ContextItem::from_row(&row_noid, "Msg_t", Some("wxid_hint123")).unwrap();
        assert_eq!(it_hint_id.speaker.wxid.as_deref(), Some("wxid_hint123"));
        assert_eq!(it_hint_id.speaker.display_name, ANONYMOUS);

        let it_hint_nick = ContextItem::from_row(&row_noid, "Msg_t", Some("朋友昵称")).unwrap();
        assert_eq!(it_hint_nick.speaker.wxid, None, "昵称提示绝不塞进 wxid");
        assert_eq!(it_hint_nick.speaker.display_name, "朋友昵称");

        // 系统铁律必须声明媒体提示看不到细节、不要编造
        let cfg = BuilderConfig::default();
        let plan = build(&default_req(
            &[item_img],
            &[make_item(
                "9",
                10,
                Some("wxid_ming"),
                "小明",
                false,
                "看到了吗",
            )],
            &cfg,
        ));
        assert!(plan.system_prompt.contains("不要编造"));
        assert!(plan.system_prompt.contains("（发了一张图片）"));
    }

    #[test]
    fn group_title_and_current_speaker_in_batch_state_block_not_system() {
        let h = vec![make_item(
            "1",
            100,
            Some("wxid_other"),
            "李四",
            false,
            "刚才聊到爬山",
        )];
        let mut b1 = make_item("2", 101, Some("wxid_wang"), "王五", false, "@大肥鱼 去不去");
        b1.mentioned_me = true;
        let b2 = make_item("3", 102, Some("wxid_wang"), "王五", false, "周六早上出发");
        let batch_one = [b1.clone(), b2.clone()];
        let single_b = [b2.clone()];
        let st = StateBlockInput {
            mood: "期待出门".to_string(),
            memories: vec!["王五爱爬山".to_string()],
            intimacy: "常聊熟人".to_string(),
            nickname: "老王".to_string(),
        };
        let cfg = BuilderConfig {
            now_unix: Some(1_700_000_200),
            identity_name: "大肥鱼".to_string(),
            ..Default::default()
        };
        let req = ContextRequest {
            persona: "你是大肥鱼。",
            is_group: true,
            group_title: "崇礼滑雪小分队",
            peer_title: "",
            history: &h,
            batch: &batch_one,
            state: Some(&st),
            cfg: &cfg,
        };
        let plan = build(&req);
        let sys = &plan.system_prompt;
        let cur = &plan.messages.last().unwrap().content;

        assert!(!sys.contains("崇礼滑雪小分队"), "群名不能进稳定 system");
        assert!(cur.contains("崇礼滑雪小分队"), "群名要在本轮状态块：{cur}");
        assert!(
            cur.contains("- 当前说话人：王五"),
            "当前说话人要带消歧后显示名：{cur}"
        );
        assert!(cur.contains("@ 了助手"), "mentioned_me 要给提示：{cur}");
        assert!(cur.contains(STATE_BLOCK_MARKER) && cur.contains(BATCH_MARKER));
        assert!(cur.contains("期待出门") && cur.contains("王五爱爬山"));
        assert!(cur.contains("王五：@大肥鱼 去不去") && cur.contains("王五：周六早上出发"));
        assert!(sys.contains("不要编造"));

        // 私聊对端名放本轮状态块，不进 system
        let req_priv2 = ContextRequest {
            is_group: false,
            group_title: "",
            peer_title: "私聊好友阿珍",
            history: &[],
            batch: &single_b,
            state: None,
            cfg: &cfg,
            persona: "你是大肥鱼。",
        };
        let pp = build(&req_priv2);
        assert!(pp
            .messages
            .last()
            .unwrap()
            .content
            .contains("私聊「私聊好友阿珍」"));
        assert!(!pp.system_prompt.contains("私聊好友阿珍"));
    }

    #[test]
    fn leading_assistant_dropped_anonymous_overflow_and_empty_batch() {
        // 首条非 system 是 user，且 history_total 在统计前已剔除开头 assistant
        let s0 = make_item("1", 10, None, "我", true, "开头 assistant 不该进背景");
        let s1 = make_item("2", 11, None, "我", true, "第二个开头 assistant");
        let u1 = make_item("3", 12, Some("wxid_a"), "甲", false, "第一条 user");
        let u2 = make_item("4", 13, Some("wxid_b"), "乙", false, "第二条 user");
        let u3 = make_item("5", 14, None, "我", true, "bot 回复保留在末尾");
        let b = vec![make_item("6", 15, Some("wxid_a"), "甲", false, "追问")];
        let cfg = BuilderConfig::default();
        let plan = build(&default_req(&[s0, s1, u1, u2, u3], &b, &cfg));

        assert_eq!(
            plan.stats.history_total, 3,
            "history_total 统计前剔除开头 2 条 assistant"
        );
        assert_eq!(plan.included_keys.len(), 3);
        let first_non_sys = plan.messages.iter().find(|m| m.role != "system").unwrap();
        assert_eq!(first_non_sys.role, "user");
        assert!(first_non_sys.content.contains("第一条 user"));
        assert!(
            first_non_sys.content.contains("第二条 user"),
            "连续 user 背景合并成一条且都带发言人前缀"
        );
        assert!(!first_non_sys.content.contains("开头 assistant"));
        assert!(plan
            .messages
            .iter()
            .any(|m| m.role == "assistant" && m.content.contains("bot 回复保留在末尾")));

        // 超 26 个匿名 wxid：标签不碰撞、不 panic、同一 wxid 前后一致
        let mut anon_hist = Vec::new();
        for i in 0..30 {
            anon_hist.push(make_item(
                &(100 + i).to_string(),
                100 + i,
                Some(&format!("wxid_anon_{i}")),
                "wxid_machine_label",
                false,
                &format!("匿名发言{i}"),
            ));
        }
        let anon_batch = [make_item(
            "1000",
            1_000,
            Some("wxid_a"),
            "甲",
            false,
            "匿名本轮",
        )];
        let p_anon = build(&default_req(&anon_hist, &anon_batch, &cfg));
        let bg_text: String = p_anon.messages[1..p_anon.messages.len() - 1]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for i in 0..30 {
            let label = group_friend_label(i as usize);
            assert!(
                bg_text.contains(&format!("{label}：匿名发言{i}")),
                "缺标签 {label}：{bg_text}"
            );
        }
        assert_ne!(group_friend_label(0), group_friend_label(26));
        assert_eq!(group_friend_label(27), "群友B2");

        // 空 batch 兜底不 panic，仍有合法 user 与 BATCH_MARKER
        let p_empty = build(&default_req(&[u1_unused()], &[], &cfg));
        assert_eq!(p_empty.messages[0].role, "system");
        let last = p_empty.messages.last().unwrap();
        assert_eq!(last.role, "user");
        assert!(last.content.contains(BATCH_MARKER));
        assert!(p_empty.trigger_texts.is_empty());
        assert_eq!(p_empty.current_text, "");
    }

    fn u1_unused() -> ContextItem {
        make_item("1", 10, Some("wxid_a"), "甲", false, "背景话")
    }

    #[test]
    fn conversions_displays_and_stat_helpers() {
        let st = crate::context::StateBlock {
            mood: "平稳".to_string(),
            memories: vec!["喜欢咖啡".to_string()],
            intimacy: "初识网友".to_string(),
            nickname: "小陈".to_string(),
        };
        let si = StateBlockInput::from(&st);
        assert_eq!(si.mood, "平稳");
        assert_eq!(si.memories, vec!["喜欢咖啡".to_string()]);
        assert!(!si.is_empty());
        assert!(StateBlockInput::default().is_empty());

        let k = MessageKey::new("db1", "Msg_x", "42");
        assert_eq!(k.as_key_string(), "db1|Msg_x|42");
        assert_eq!(k.to_string(), "db1|Msg_x|42");
        assert_eq!(AccountId::new("acc1").to_string(), "acc1");
        assert_eq!(
            ConversationId::new("room@chatroom").to_string(),
            "room@chatroom"
        );

        let mut tb = TurnBatch::new();
        assert!(tb.is_empty());
        tb.push(ContextItem::new(k, Speaker::new(None, "我"), true, "hi", 1));
        assert_eq!(tb.len(), 1);
        assert_eq!(tb.as_slice().len(), 1);

        let cfg = BuilderConfig::default();
        assert_eq!(cfg.max_tokens, 150_000);
        assert_eq!(
            cfg.max_output_tokens,
            wxlink_common::defaults::DEFAULT_LLM_MAX_TOKENS
        );
        assert_eq!(cfg.recent_full, 8);
        assert_eq!(cfg.max_message_chars, 320);
        assert_eq!(cfg.max_single_chars, 4_000);
        assert_eq!(cfg.now_unix, None);

        let s = ContextPlanStats {
            tokens: 250,
            budget: 1_000,
            history_folded: 2,
            ..Default::default()
        };
        assert_eq!(s.percent(), 25);
        assert!(s.compressed());
        let empty = ContextPlanStats::default();
        assert_eq!(empty.percent(), 0);
        assert!(!empty.compressed());

        // 时间标签确定性（显式 offset，不受测试机时区影响）
        assert_eq!(format_local_label(0, 0), "1970-01-01 周四 00:00");
        assert_eq!(time_gap_cue(100, 2_000), Some("[隔了31分钟]".to_string()));
        assert_eq!(time_gap_cue(100, 5_000), Some("[隔了1小时]".to_string()));
        assert_eq!(time_gap_cue(100, 200_000), Some("[隔了2天]".to_string()));
        assert_eq!(time_gap_cue(0, 200_000), None);
    }
