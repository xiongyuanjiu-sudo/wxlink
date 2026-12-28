    use super::*;
    use crate::config::SessionConfig;
    use crate::context_builder::BATCH_MARKER;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    const T_UNIX: i64 = 1_800_000_000;
    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

    fn unique_mood_path() -> PathBuf {
        let n = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "wxlink-session-test-{}-{n}.json",
            std::process::id()
        ))
    }

    fn skey(conv: &str) -> SessionKey {
        SessionKey::new("acc1", conv)
    }

    #[derive(Default)]
    struct FakeHistory {
        rows: Mutex<HashMap<String, Vec<MessageRow>>>,
        calls: Mutex<Vec<(String, String, usize)>>,
        fail_with: Mutex<Option<String>>,
        titles: Mutex<HashMap<String, String>>,
    }

    impl FakeHistory {
        fn set_rows(&self, conv: &str, rows: Vec<MessageRow>) {
            self.rows.lock().unwrap().insert(conv.to_string(), rows);
        }

        fn set_fail(&self, err: Option<&str>) {
            *self.fail_with.lock().unwrap() = err.map(str::to_string);
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn calls_snapshot(&self) -> Vec<(String, String, usize)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl HistorySource for FakeHistory {
        fn read_history(
            &self,
            account_id: &str,
            conversation_id: &str,
            limit: usize,
        ) -> Result<Vec<MessageRow>, String> {
            self.calls.lock().unwrap().push((
                account_id.to_string(),
                conversation_id.to_string(),
                limit,
            ));
            if let Some(e) = self.fail_with.lock().unwrap().clone() {
                return Err(e);
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(conversation_id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .take(limit)
                .collect())
        }

        fn conversation_title(
            &self,
            _account_id: &str,
            conversation_id: &str,
            _is_group: bool,
        ) -> Option<String> {
            self.titles.lock().unwrap().get(conversation_id).cloned()
        }
    }

    struct TestRig {
        manager: SessionManager,
        history: Arc<FakeHistory>,
        mood_path: PathBuf,
    }

    impl Drop for TestRig {
        fn drop(&mut self) {
            // MoodStore::save 使用 with_extension("json.tmp")，清理正式文件与临时文件避免残留。
            let _ = std::fs::remove_file(&self.mood_path);
            let _ = std::fs::remove_file(self.mood_path.with_extension("json.tmp"));
        }
    }

    fn mk_rig(config: BotConfig, running: bool, live: bool) -> TestRig {
        let history = Arc::new(FakeHistory::default());
        let mood_path = unique_mood_path();
        let mood_store = MoodStore::open(&mood_path);
        let manager = SessionManager::new(config, history.clone(), mood_store, running, live);
        TestRig {
            manager,
            history,
            mood_path,
        }
    }

    fn base_config() -> BotConfig {
        BotConfig {
            targets: vec!["*".to_string()],
            allow: vec!["*".to_string()],
            ..Default::default()
        }
    }

    fn llm_config(enabled: bool) -> LlmSettings {
        toml::from_str::<LlmSettings>(&format!(
            "enabled = {enabled}\n\
             base_url = \"http://127.0.0.1:9/v1\"\n\
             api_key = \"synthetic-test-key\"\n\
             model = \"synthetic-model\"\n\
             system_prompt = \"\"\n\
             max_tokens = 200\n\
             temperature = 0.7\n\
             timeout_secs = 20\n\
             context_tokens = 150000\n\
             context_recent = 8\n\
             max_reply_chars = 500\n"
        ))
        .expect("合成 LlmSettings TOML 必须合法")
    }

    fn watched(
        db: &str,
        table: &str,
        local_id: &str,
        text: &str,
        create_time: i64,
    ) -> WatchedMessage {
        WatchedMessage {
            db: db.to_string(),
            table: table.to_string(),
            local_id: local_id.to_string(),
            sender_id: "2".to_string(),
            is_self: false,
            local_type: 1,
            create_time,
            kind: "text".to_string(),
            text: text.to_string(),
            group_sender: None,
            sender_name: Some("阿哲".to_string()),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: Some("wxid_aze".to_string()),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    fn row(local_id: &str, is_self: bool, text: &str, create_time: i64) -> MessageRow {
        MessageRow {
            db: "message_0.db".to_string(),
            local_id: local_id.to_string(),
            sender_id: if is_self { "1".into() } else { "2".into() },
            sender_name: if is_self {
                "我".into()
            } else {
                "wxid_aze".into()
            },
            is_self,
            local_type: 1,
            create_time,
            body: text.to_string(),
            group_sender: None,
            kind: "text".to_string(),
            text: text.to_string(),
            error: None,
            sender_display: if is_self {
                "我".into()
            } else {
                "阿哲".into()
            },
            sender_wxid: if is_self {
                String::new()
            } else {
                "wxid_aze".to_string()
            },
            quote_text: None,
        }
    }

    fn incoming(
        key: &SessionKey,
        msg: WatchedMessage,
        is_group: bool,
        now: Instant,
        now_unix: i64,
    ) -> SessionEvent {
        SessionEvent::Incoming {
            item: InboundItem {
                session_key: key.clone(),
                msg,
                is_group,
            },
            now,
            now_unix,
        }
    }

    fn tick(now: Instant, now_unix: i64) -> SessionEvent {
        SessionEvent::Tick { now, now_unix }
    }

    fn llm_ok(text: &str) -> Result<CompletionResponse, SessionFailure> {
        Ok(CompletionResponse {
            text: text.to_string(),
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            elapsed_ms: 123,
            chunks: 2,
        })
    }

    fn call_llm_jobs(effects: &[Effect]) -> Vec<(u64, u64, LlmPurpose, CompletionRequest)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::CallLlm {
                    job_id,
                    epoch,
                    purpose,
                    request,
                    ..
                } => Some((*job_id, *epoch, purpose.clone(), request.clone())),
                _ => None,
            })
            .collect()
    }

    fn reply_calls(effects: &[Effect]) -> Vec<(u64, u64, CompletionRequest)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::CallLlm {
                    job_id,
                    epoch,
                    purpose: LlmPurpose::Reply,
                    request,
                    ..
                } => Some((*job_id, *epoch, request.clone())),
                _ => None,
            })
            .collect()
    }

    fn judge_calls(effects: &[Effect]) -> Vec<(u64, LlmPurpose)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::CallLlm {
                    job_id,
                    purpose: p @ LlmPurpose::MoodJudge { .. },
                    ..
                } => Some((*job_id, p.clone())),
                _ => None,
            })
            .collect()
    }

    #[allow(clippy::type_complexity)]
    fn deliveries(effects: &[Effect]) -> Vec<(u64, u64, String, String, String, CandidateMode)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::DeliverCandidate {
                    job_id,
                    epoch,
                    target,
                    text,
                    source_code,
                    mode,
                    ..
                } => Some((
                    *job_id,
                    *epoch,
                    target.clone(),
                    text.clone(),
                    source_code.clone(),
                    *mode,
                )),
                _ => None,
            })
            .collect()
    }

    fn decisions(effects: &[Effect]) -> Vec<&SessionDecision> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::EmitDecision(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    fn cancels(effects: &[Effect]) -> Vec<u64> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::CancelLlm { job_id } => Some(*job_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn followup_keeps_previous_bot_reply_and_reads_history_once() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, true);
        rig.history.set_rows(
            "wxid_aze",
            vec![
                row("1", false, "晚上吃啥", 1000),
                row("2", true, "上一轮bot回复A1", 1001),
            ],
        );
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        let e0 = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "3", "那刚才说的那家呢", 1002),
            false,
            t0,
            T_UNIX,
        ));
        assert!(e0.is_empty(), "合并窗口内 Incoming 不应立刻触发模型");

        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let calls = reply_calls(&e1);
        assert_eq!(calls.len(), 1, "窗口到期后必须恰好产生一次 CallLlm");
        let (job_id, _, req) = &calls[0];
        assert!(
            req.messages
                .iter()
                .any(|m| m.role == "assistant" && m.content.contains("上一轮bot回复A1")),
            "追问背景里必须保留上一轮 bot 回复（不能被弹掉）: {:?}",
            req.messages
        );
        let last = req.messages.last().expect("请求消息列表非空");
        assert_eq!(last.role, "user");
        assert!(last.content.contains(BATCH_MARKER));
        assert!(last.content.contains("那刚才说的那家呢"));
        assert!(
            req.messages[..req.messages.len() - 1]
                .iter()
                .all(|m| !m.content.contains("那刚才说的那家呢")),
            "本轮新消息 Q2 不能重复出现在背景历史里"
        );
        assert_eq!(rig.history.call_count(), 1, "flush 一次只应读取一次历史");

        let e2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: *job_id,
            result: llm_ok("那就去上次那家"),
            now: t0 + Duration::from_millis(2500),
            now_unix: T_UNIX + 3,
        });
        let d2 = deliveries(&e2);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].5, CandidateMode::Live);
        assert_eq!(d2[0].3, "那就去上次那家");

        let deliver_job = d2[0].0;
        let e3 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: deliver_job,
            result: Ok(DeliverReceipt {
                seq: Some(77),
                draft_id: None,
            }),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 4,
        });
        let ds = decisions(&e3);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].action, "replied");
        assert_eq!(ds[0].seq, Some(77));
        assert_eq!(ds[0].reply.as_deref(), Some("那就去上次那家"));
        assert_eq!(rig.manager.stats().sent, 1);
        assert_eq!(
            rig.history.call_count(),
            1,
            "投递回执与后续 judge 不应再读历史"
        );
    }

    #[test]
    fn burst_window_merges_into_single_llm_and_delivery() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        let a = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "在吗", 2000),
            false,
            t0,
            T_UNIX,
        ));
        let b = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "2", "问个事", 2001),
            false,
            t0 + Duration::from_millis(300),
            T_UNIX,
        ));
        let c = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "3", "明天几点集合", 2002),
            false,
            t0 + Duration::from_millis(600),
            T_UNIX,
        ));
        assert!(
            a.is_empty() && b.is_empty() && c.is_empty(),
            "连发合并期间不应产生中间效果"
        );

        // 最后一次入队把滑动窗口顺延到 t0+2100ms，Tick 在 t0+2s 之后（2.5s）触发。
        let t_effects = rig
            .manager
            .handle_event(tick(t0 + Duration::from_millis(2500), T_UNIX + 3));
        let calls = reply_calls(&t_effects);
        assert_eq!(calls.len(), 1, "三条连发只能合并成一次 LLM 调用");
        let (job_id, _, req) = &calls[0];
        let last = req.messages.last().expect("messages 非空");
        assert!(last.content.contains(BATCH_MARKER));
        for piece in ["在吗", "问个事", "明天几点集合"] {
            assert!(
                last.content.contains(piece),
                "本轮新消息块里应包含 {piece}: {}",
                last.content
            );
        }
        assert_eq!(rig.history.call_count(), 1);

        let r = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: *job_id,
            result: llm_ok("下午三点老地方见"),
            now: t0 + Duration::from_millis(2700),
            now_unix: T_UNIX + 3,
        });
        let ds = deliveries(&r);
        assert_eq!(ds.len(), 1, "一次模型回复只能产生一个 DeliverCandidate");
        assert_eq!(ds[0].3, "下午三点老地方见");
        assert_eq!(ds[0].4, "llm");
        assert_eq!(ds[0].5, CandidateMode::DryRun);

        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: ds[0].0,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        assert_eq!(
            fin.len(),
            1,
            "DryRun 回执只发一条 EmitDecision，不带心情 judge"
        );
        let d = &decisions(&fin)[0];
        assert_eq!(d.action, "dry_run");
        assert_eq!(d.source, "llm");
        let s = rig.manager.stats();
        assert_eq!(s.dry_runs, 1);
        assert_eq!(s.sent, 0);
        assert_eq!(s.skipped, 0);
        assert_eq!(s.received, 3);
    }

    #[test]
    fn config_update_cancels_inflight_and_drops_late_llm_result() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "在吗", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job_a = reply_calls(&e1)[0].0;

        let mut new_cfg = base_config();
        new_cfg.llm = Some(llm_config(true));
        new_cfg.fallback = Some("新兜底".into());
        let eu = rig
            .manager
            .handle_event(SessionEvent::ConfigUpdated { config: new_cfg });
        assert_eq!(cancels(&eu), vec![job_a], "热重载必须物理取消在飞回复任务");

        let late = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job_a,
            result: llm_ok("迟到的旧回复"),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        assert!(late.is_empty(), "热重载后旧 job 迟到结果必须静默丢弃");
        let unknown = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: 999_999,
            result: llm_ok("不存在任务的回执"),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        assert!(unknown.is_empty(), "未知 job_id 回执也必须静默忽略");

        let s = rig.manager.stats();
        assert_eq!(s.sent, 0);
        assert_eq!(s.drafted, 0);
        assert_eq!(s.dry_runs, 0);
        assert_eq!(s.skipped, 0);
    }

    #[test]
    fn stop_cancels_inflight_clears_pending_and_ignores_new_incoming() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "第一条", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job_a = reply_calls(&e1)[0].0;

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "2", "停前排队第二条", 1002),
            false,
            t0 + Duration::from_millis(2100),
            T_UNIX + 2,
        ));
        assert_eq!(rig.manager.stats().received, 2);

        let stop = rig.manager.handle_event(SessionEvent::SetRunning {
            running: false,
            live: Some(false),
        });
        assert_eq!(cancels(&stop), vec![job_a]);
        assert!(!rig.manager.is_running());

        let late = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job_a,
            result: llm_ok("停止后才返回的结果"),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        assert!(late.is_empty(), "停止后返回的旧回复不能投递");

        let while_stopped = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "3", "停止期间的消息", 1005),
            false,
            t0 + Duration::from_secs(4),
            T_UNIX + 4,
        ));
        assert!(while_stopped.is_empty());
        assert_eq!(rig.manager.stats().received, 2);

        rig.manager.handle_event(SessionEvent::SetRunning {
            running: true,
            live: None,
        });
        assert!(rig.manager.is_running());
        assert!(
            !rig.manager.live(),
            "SetRunning(true, live=None) 应保持原有 live=false"
        );
        let after = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(10), T_UNIX + 10));
        assert!(after.is_empty(), "重启后绝不能补发停止前排队的消息");
        let s = rig.manager.stats();
        assert_eq!(s.sent, 0);
        assert_eq!(s.dry_runs, 0);
        assert_eq!(s.skipped, 0);
    }

    #[test]
    fn duplicate_message_key_ignored_but_same_text_different_keys_kept() {
        let mut cfg = base_config();
        cfg.fallback = Some("收到".to_string());
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        let m1 = watched("message_0.db", "Msg_aze", "101", "我去", 3001);
        assert!(rig
            .manager
            .handle_event(incoming(&k, m1.clone(), false, t0, T_UNIX))
            .is_empty());
        let dup = rig.manager.handle_event(incoming(
            &k,
            m1,
            false,
            t0 + Duration::from_millis(100),
            T_UNIX,
        ));
        assert!(
            dup.is_empty(),
            "同一条消息重复投递应静默忽略且不产 skipped 噪音"
        );
        assert_eq!(
            rig.manager.stats().received,
            1,
            "重复消息 key 不应重复计 received"
        );

        assert!(rig
            .manager
            .handle_event(incoming(
                &k,
                watched("message_0.db", "Msg_aze", "102", "我去", 3002),
                false,
                t0 + Duration::from_millis(200),
                T_UNIX,
            ))
            .is_empty());
        assert_eq!(rig.manager.stats().received, 2);

        let fl = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let ds = deliveries(&fl);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].4, "fallback");
        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: ds[0].0,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_millis(2100),
            now_unix: T_UNIX + 2,
        });
        let d = &decisions(&fin)[0];
        assert_eq!(d.trigger_keys.len(), 2, "批次里必须恰好两条不同 key 的消息");
        assert!(d
            .trigger_keys
            .contains(&"message_0.db|Msg_aze|101".to_string()));
        assert!(d
            .trigger_keys
            .contains(&"message_0.db|Msg_aze|102".to_string()));
        assert_eq!(
            d.text, "我去\n我去",
            "第一条不能重复入批（三遍），不同 key 的同文第二条也不能被误删（一遍）"
        );
    }

    #[test]
    fn history_read_failure_skips_without_calling_llm() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.fallback = Some("兜底也不许用".to_string());
        let mut rig = mk_rig(cfg, true, true);
        rig.history.set_fail(Some("snapshot busy"));
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "在吗", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let effects = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        assert!(
            call_llm_jobs(&effects).is_empty(),
            "历史读取失败绝不能调用 LLM"
        );
        assert!(deliveries(&effects).is_empty(), "历史失败也不许走兜底误发");
        let ds = decisions(&effects);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].action, "skipped");
        let reason = ds[0].reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("历史读取失败"),
            "reason 要说明历史读取失败: {reason}"
        );
        assert!(
            reason.contains("snapshot busy"),
            "reason 要带原始错误: {reason}"
        );
        assert_eq!(rig.manager.stats().skipped, 1);
        assert_eq!(rig.manager.stats().sent, 0);
        assert!(rig.manager.last_context().is_none());
    }

    #[test]
    fn source_conversation_separate_from_group_target() {
        let mut cfg = base_config();
        cfg.group_target = Some("wxid_forward".to_string());
        cfg.allow = vec!["wxid_forward".to_string()];
        cfg.reply_in_group = false;
        cfg.llm = Some(llm_config(true));
        cfg.sessions.insert(
            "123@chatroom".to_string(),
            SessionConfig {
                reply_in_group: Some(true),
                system_prompt: Some("你是源群专属人设".to_string()),
                ..Default::default()
            },
        );
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("123@chatroom");

        let mut msg = watched(
            "message_0.db",
            "Msg_group123",
            "1",
            "群里有专属回复吗",
            1000,
        );
        msg.group_sender = Some("wxid_alice".into());
        msg.sender_wxid = Some("wxid_alice".into());
        assert!(rig
            .manager
            .handle_event(incoming(&k, msg, true, t0, T_UNIX))
            .is_empty());

        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let calls = reply_calls(&e1);
        assert_eq!(calls.len(), 1);
        let (job_id, _, req) = &calls[0];
        let hist_calls = rig.history.calls_snapshot();
        assert_eq!(hist_calls.len(), 1);
        assert_eq!(
            hist_calls[0].1, "123@chatroom",
            "历史必须读源会话 123@chatroom，而不是 group_target"
        );
        assert_eq!(hist_calls[0].0, "acc1");
        assert_eq!(hist_calls[0].2, HISTORY_WINDOW);
        assert!(
            req.messages[0].content.contains("你是源群专属人设"),
            "sessions 人设覆盖必须按源群 123@chatroom 生效: {}",
            req.messages[0].content
        );

        let e2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: *job_id,
            result: llm_ok("源群回复内容"),
            now: t0 + Duration::from_millis(2500),
            now_unix: T_UNIX + 3,
        });
        let d2 = deliveries(&e2);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].2, "wxid_forward", "投递目标必须是 group_target");

        let e3 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: d2[0].0,
            result: Ok(DeliverReceipt {
                seq: Some(5),
                draft_id: None,
            }),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        let ds = decisions(&e3);
        assert_eq!(ds[0].action, "replied");
        assert_eq!(ds[0].target.as_deref(), Some("wxid_forward"));
        let judges = judge_calls(&e3);
        assert_eq!(judges.len(), 1);
        match &judges[0].1 {
            LlmPurpose::MoodJudge { scope, .. } => {
                assert_eq!(
                    scope.key(),
                    "group:123@chatroom",
                    "记忆 scope 按源群 key 归属"
                );
            }
            LlmPurpose::Reply => panic!("judge_calls 返回的必须是 MoodJudge"),
        }

        let other_k = skey("456@chatroom");
        let mut other_msg = watched("message_0.db", "Msg_other", "1", "hi", 1001);
        other_msg.group_sender = Some("wxid_alice".into());
        let other_e = rig.manager.handle_event(incoming(
            &other_k,
            other_msg,
            true,
            t0 + Duration::from_secs(4),
            T_UNIX + 4,
        ));
        let od = decisions(&other_e);
        assert_eq!(od.len(), 1);
        assert_eq!(
            od[0].reason.as_deref(),
            Some("群聊未开启自动回复"),
            "未覆盖的群按源会话继承全局 reply_in_group"
        );

        let mut cfg2 = base_config();
        cfg2.group_target = Some("wxid_forward".to_string());
        cfg2.allow = vec!["123@chatroom".to_string()];
        cfg2.reply_in_group = true;
        cfg2.fallback = Some("x".to_string());
        let mut rig2 = mk_rig(cfg2, true, true);
        let mut gm = watched("message_0.db", "Msg_group123", "1", "hi", 1000);
        gm.group_sender = Some("wxid_alice".into());
        let e_allow =
            rig2.manager
                .handle_event(incoming(&skey("123@chatroom"), gm, true, t0, T_UNIX));
        let ad = decisions(&e_allow);
        assert_eq!(ad.len(), 1);
        assert_eq!(ad[0].action, "skipped");
        assert!(ad[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("wxid_forward 不在发送白名单里"));
    }

    #[test]
    fn rules_take_priority_over_llm_and_contains_length_gate() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.keywords.insert("ping".to_string(), "pong".to_string());
        cfg.contains
            .insert("天气".to_string(), "天气不错".to_string());
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "ping", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e_exact = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        assert!(reply_calls(&e_exact).is_empty(), "精确规则命中绝不能调 LLM");
        let d_exact = deliveries(&e_exact);
        assert_eq!(d_exact.len(), 1);
        assert_eq!(d_exact[0].4, "exact");
        assert_eq!(d_exact[0].3, "pong");
        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: d_exact[0].0,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_millis(2100),
            now_unix: T_UNIX + 2,
        });
        assert_eq!(decisions(&fin)[0].source, "exact");

        rig.manager.handle_event(incoming(
            &k,
            watched(
                "message_0.db",
                "Msg_aze",
                "2",
                "今天外面的天气看起来真的非常不错我们出去玩吧",
                1010,
            ),
            false,
            t0 + Duration::from_secs(3),
            T_UNIX + 3,
        ));
        let e_long = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(5), T_UNIX + 5));
        let long_calls = reply_calls(&e_long);
        assert_eq!(long_calls.len(), 1, "LLM 启用时长文本含关键词应走模型");
        assert!(deliveries(&e_long).is_empty());

        let long_deliver = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: long_calls[0].0,
            result: llm_ok("好吧"),
            now: t0 + Duration::from_millis(5300),
            now_unix: T_UNIX + 5,
        }))[0]
            .0;
        rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: long_deliver,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(6),
            now_unix: T_UNIX + 6,
        });

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "3", "今天天气好", 1020),
            false,
            t0 + Duration::from_secs(7),
            T_UNIX + 7,
        ));
        let e_short = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(9), T_UNIX + 9));
        assert!(reply_calls(&e_short).is_empty());
        let d_short = deliveries(&e_short);
        assert_eq!(d_short.len(), 1);
        assert_eq!(d_short[0].4, "contains");
        assert_eq!(d_short[0].3, "天气不错");
    }

    #[test]
    fn context_length_retry_then_fallback_carries_failure() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.fallback = Some("唔，我没跟上".to_string());
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "给我讲讲很长的事", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let first = reply_calls(&e1);
        assert_eq!(first.len(), 1);
        let job1 = first[0].0;

        let e2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job1,
            result: Err(SessionFailure::new("context_length", "context too long")),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        });
        assert!(
            decisions(&e2).is_empty() && deliveries(&e2).is_empty(),
            "context_length 紧预算重试期间不能给用户发中间失败事件"
        );
        let second = reply_calls(&e2);
        assert_eq!(second.len(), 1, "context_length 应自动紧预算重试一次");
        let job2 = second[0].0;
        assert_ne!(job1, job2, "重试必须使用新的 job_id 避免旧 CancelFlag 串号");

        let e3 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job2,
            result: Err(SessionFailure::new("timeout", "模型超时")),
            now: t0 + Duration::from_millis(2600),
            now_unix: T_UNIX + 3,
        });
        assert!(
            reply_calls(&e3).is_empty(),
            "重试过一次后无论何种失败都不再继续重试"
        );
        let d3 = deliveries(&e3);
        assert_eq!(d3.len(), 1);
        assert_eq!(d3[0].4, "fallback");
        assert_eq!(d3[0].3, "唔，我没跟上");

        let e4 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: d3[0].0,
            result: Ok(DeliverReceipt {
                seq: Some(9),
                draft_id: None,
            }),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        let ds = decisions(&e4);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].action, "replied");
        assert_eq!(ds[0].source, "fallback");
        assert_eq!(ds[0].reply.as_deref(), Some("唔，我没跟上"));
        let f = ds[0]
            .failure
            .as_ref()
            .expect("降级兜底回执必须携带原始模型失败原因");
        assert_eq!(f.kind, "timeout");
        assert!(f.message.contains("模型超时"));
        assert_eq!(rig.manager.stats().sent, 1);
    }

    #[test]
    fn llm_failure_without_fallback_skips_with_failure_and_no_retry_loop() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "hi", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job1 = reply_calls(&e1)[0].0;
        let e2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job1,
            result: Err(SessionFailure::new("timeout", "模型超时")),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        });
        assert_eq!(e2.len(), 1, "无兜底失败只发一条 skipped，不重试不投递");
        let d = &decisions(&e2)[0];
        assert_eq!(d.action, "skipped");
        assert_eq!(d.source, "none");
        assert!(d.reply.is_none());
        assert_eq!(
            d.failure.as_ref().map(|f| f.message.as_str()),
            Some("模型超时")
        );
        assert!(d.reason.as_deref().unwrap_or("").contains("模型调用失败"));
        assert!(
            d.reason.as_deref().unwrap_or("").contains("超时：模型超时"),
            "失败类别要翻成中文：{:?}",
            d.reason
        );
        assert_eq!(rig.manager.stats().skipped, 1);
        assert_eq!(rig.manager.stats().sent, 0);

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "2", "again", 1010),
            false,
            t0 + Duration::from_secs(10),
            T_UNIX + 10,
        ));
        let c1 = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(12), T_UNIX + 12)),
        )[0]
        .0;
        let r1 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c1,
            result: Err(SessionFailure::new("context_length", "too long 1")),
            now: t0 + Duration::from_secs(12),
            now_unix: T_UNIX + 12,
        });
        let c2 = reply_calls(&r1)[0].0;
        let r2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c2,
            result: Err(SessionFailure::new("context_length", "too long 2")),
            now: t0 + Duration::from_secs(13),
            now_unix: T_UNIX + 13,
        });
        assert!(
            reply_calls(&r2).is_empty(),
            "第二次 context_length 不得再次重试"
        );
        assert_eq!(decisions(&r2)[0].action, "skipped");
        assert_eq!(rig.manager.stats().skipped, 2);
    }

    #[test]
    fn mood_judged_only_after_live_send_and_approved_draft() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_aze");
        let scope = MemoryScope::private("acc1", "wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched(
                "message_0.db",
                "Msg_aze",
                "1",
                "我喜欢去爬山，叫我阿哲",
                1000,
            ),
            false,
            t0,
            T_UNIX,
        ));
        let c1 = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        let del = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c1,
            result: llm_ok("好呀，下次一起爬山"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }))[0]
            .0;
        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del,
            result: Ok(DeliverReceipt {
                seq: Some(11),
                draft_id: None,
            }),
            now: t0 + Duration::from_millis(2500),
            now_unix: T_UNIX + 3,
        });
        assert_eq!(
            fin.len(),
            2,
            "Live 成功回执应先 EmitDecision(replied) 再 CallLlm(judge)"
        );
        assert!(matches!(
            fin.first(),
            Some(Effect::EmitDecision(d)) if d.action == "replied"
        ));
        let judges = judge_calls(&fin);
        assert_eq!(judges.len(), 1, "Live 真发成功后必须恰好产生一次 MoodJudge");
        let judge_job = judges[0].0;
        let (facts_before, nick_before) = rig.manager.mood_store().facts_and_nickname(&scope);
        assert!(facts_before.is_empty() && nick_before.is_empty());

        let json = r#"{"moodDelta":5,"dims":{"happy":3},"reason":"对方分享爱好","confidence":90,"memory_fact":"对方喜欢爬山","nickname":"阿哲"}"#;
        let padded = format!(
            "{}{}{}",
            "前置说明".repeat(200),
            json,
            "后置说明".repeat(200)
        );
        assert!(padded.chars().count() > 1000);
        let j_out = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: judge_job,
            result: llm_ok(&padded),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 4,
        });
        assert!(j_out.is_empty(), "心情 judge 落账不向微信发 decision 事件");
        let (facts, nick) = rig.manager.mood_store().facts_and_nickname(&scope);
        assert!(
            facts.iter().any(|f| f.contains("对方喜欢爬山")),
            "judge 记忆必须落账: {facts:?}"
        );
        assert_eq!(nick, "阿哲", "judge 昵称必须落账");
        assert!(
            rig.mood_path.exists(),
            "judge 成功后账本应原子写入测试临时文件"
        );

        // B. DryRun 不 judge、账本不变。
        let mut cfg_dry = base_config();
        cfg_dry.llm = Some(llm_config(true));
        let mut rig_dry = mk_rig(cfg_dry, true, false);
        let kd = skey("wxid_dry");
        rig_dry.manager.handle_event(incoming(
            &kd,
            watched("message_0.db", "Msg_dry", "1", "测试 dry run", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let jd = reply_calls(
            &rig_dry
                .manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        let dd = deliveries(&rig_dry.manager.handle_event(SessionEvent::LlmFinished {
            job_id: jd,
            result: llm_ok("dry 回复"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }))[0]
            .0;
        let fd = rig_dry.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: dd,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        assert_eq!(fd.len(), 1);
        assert_eq!(decisions(&fd)[0].action, "dry_run");
        assert!(judge_calls(&fd).is_empty(), "DryRun 绝不能触发心情 judge");
        let scope_dry = MemoryScope::private("acc1", "wxid_dry");
        assert_eq!(
            rig_dry.manager.mood_store().facts_and_nickname(&scope_dry),
            (Vec::new(), String::new()),
            "DryRun 后记忆账本必须保持不变"
        );

        // C. Draft 优先于 live，不 judge；人工批准真发后 note_approved_reply_sent 触发 judge 并记回声。
        let mut cfg_draft = base_config();
        cfg_draft.llm = Some(llm_config(true));
        cfg_draft.draft_mode = true;
        cfg_draft.human_takeover_secs = 60;
        let mut rig_draft = mk_rig(cfg_draft, true, true);
        let kk = skey("wxid_draft");
        rig_draft.manager.handle_event(incoming(
            &kk,
            watched("message_0.db", "Msg_draft", "1", "草稿测试", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let jc = reply_calls(
            &rig_draft
                .manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        let dc = deliveries(&rig_draft.manager.handle_event(SessionEvent::LlmFinished {
            job_id: jc,
            result: llm_ok("候选草稿内容"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }));
        assert_eq!(dc[0].5, CandidateMode::Draft, "draft_mode 必须优先于 live");
        let fdraft = rig_draft
            .manager
            .handle_event(SessionEvent::DeliverFinished {
                job_id: dc[0].0,
                result: Ok(DeliverReceipt {
                    seq: None,
                    draft_id: Some(42),
                }),
                now: t0 + Duration::from_secs(3),
                now_unix: T_UNIX + 3,
            });
        assert_eq!(fdraft.len(), 1, "草稿入队回执不触发 judge");
        let dd_dec = decisions(&fdraft)[0];
        assert_eq!(dd_dec.action, "drafted");
        assert_eq!(dd_dec.draft_id, Some(42));
        assert_eq!(rig_draft.manager.stats().drafted, 1);
        assert_eq!(rig_draft.manager.stats().sent, 0);
        let scope_draft = MemoryScope::private("acc1", "wxid_draft");
        assert_eq!(
            rig_draft
                .manager
                .mood_store()
                .facts_and_nickname(&scope_draft),
            (Vec::new(), String::new())
        );

        let approved_at = t0 + Duration::from_secs(4);
        let approved_effects = rig_draft.manager.note_approved_reply_sent(
            "acc1",
            "wxid_draft",
            false,
            "阿哲",
            vec!["草稿测试".to_string()],
            "审批后的最终文本",
            approved_at,
            T_UNIX + 4,
        );
        let aj = judge_calls(&approved_effects);
        assert_eq!(aj.len(), 1, "草稿批准真发后必须产生 MoodJudge CallLlm");
        assert_eq!(
            rig_draft.manager.stats().sent,
            0,
            "审批发送不重复累加 bot sent"
        );
        let aout = rig_draft.manager.handle_event(SessionEvent::LlmFinished {
            job_id: aj[0].0,
            result: llm_ok(
                r#"{"moodDelta":1,"memory_fact":"审批后约定周末见面","nickname":"小哲"}"#,
            ),
            now: t0 + Duration::from_secs(5),
            now_unix: T_UNIX + 5,
        });
        assert!(aout.is_empty());
        let (afacts, anick) = rig_draft
            .manager
            .mood_store()
            .facts_and_nickname(&scope_draft);
        assert!(afacts.iter().any(|f| f.contains("审批后约定周末见面")));
        assert_eq!(anick, "小哲");

        let mut echo = watched("message_0.db", "Msg_draft", "90", "审批后的最终文本", 2000);
        echo.is_self = true;
        rig_draft.manager.handle_event(incoming(
            &kk,
            echo,
            false,
            approved_at + Duration::from_secs(1),
            T_UNIX + 5,
        ));
        assert!(
            rig_draft
                .manager
                .takeovers(approved_at + Duration::from_secs(1))
                .is_empty(),
            "已发送草稿的回声不能被误判为人工接管"
        );
    }

    #[test]
    fn mute_and_takeover_persist_across_stop_start_and_expire() {
        let mut cfg = base_config();
        cfg.fallback = Some("好".to_string());
        cfg.human_takeover_secs = 60;
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        assert!(rig.manager.set_muted(" wxid_aze ", true));
        assert_eq!(rig.manager.muted_targets(), vec!["wxid_aze".to_string()]);
        let e_muted = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "在吗", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let dm = decisions(&e_muted);
        assert_eq!(dm[0].action, "skipped");
        assert!(dm[0].reason.as_deref().unwrap_or("").contains("手动暂停"));

        rig.manager.handle_event(SessionEvent::SetRunning {
            running: false,
            live: None,
        });
        rig.manager.handle_event(SessionEvent::SetRunning {
            running: true,
            live: None,
        });
        assert_eq!(
            rig.manager.muted_targets(),
            vec!["wxid_aze".to_string()],
            "静音必须跨停启常驻保留"
        );
        assert!(!rig.manager.set_muted("wxid_aze", false));
        assert!(rig.manager.muted_targets().is_empty());

        let mut self_msg = watched("message_0.db", "Msg_aze", "2", "我自己手动回一句", 1001);
        self_msg.is_self = true;
        let e_self = rig
            .manager
            .handle_event(incoming(&k, self_msg, false, t0, T_UNIX));
        assert_eq!(
            decisions(&e_self)[0].reason.as_deref(),
            Some("自己发的消息（防死循环）")
        );
        assert_eq!(rig.manager.takeovers(t0).len(), 1);

        let during = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "3", "对方追问", 1002),
            false,
            t0 + Duration::from_secs(10),
            T_UNIX + 10,
        ));
        assert!(decisions(&during)[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("人工介入"));

        let skipped_before = rig.manager.stats().skipped;
        let after_exp = rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "4", "一小时后再问", 1100),
            false,
            t0 + Duration::from_secs(61),
            T_UNIX + 61,
        ));
        assert!(after_exp.is_empty(), "接管到期后消息应正常进入合并批次");
        assert_eq!(rig.manager.stats().skipped, skipped_before);
        let fl = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(63), T_UNIX + 63));
        assert_eq!(deliveries(&fl).len(), 1, "接管到期后正常回复");

        let mut self_msg2 = watched("message_0.db", "Msg_aze", "5", "再手动说一句", 1200);
        self_msg2.is_self = true;
        rig.manager.handle_event(incoming(
            &k,
            self_msg2,
            false,
            t0 + Duration::from_secs(70),
            T_UNIX + 70,
        ));
        assert_eq!(rig.manager.takeovers(t0 + Duration::from_secs(70)).len(), 1);
        assert!(rig.manager.clear_takeover("wxid_aze"));
        assert!(rig
            .manager
            .takeovers(t0 + Duration::from_secs(70))
            .is_empty());
    }

    #[test]
    fn bot_echo_does_not_trigger_takeover_and_group_cooldown_applies() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.reply_in_group = true;
        cfg.group_cooldown_secs = 30;
        cfg.human_takeover_secs = 60;
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("123@chatroom");

        let mut m1 = watched("message_0.db", "Msg_g", "1", "@我 问个问题", 1000);
        m1.group_sender = Some("wxid_alice".into());
        rig.manager.handle_event(incoming(&k, m1, true, t0, T_UNIX));
        let job = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        let del = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job,
            result: llm_ok("群里的回复"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }))[0]
            .0;
        rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del,
            result: Ok(DeliverReceipt {
                seq: Some(1),
                draft_id: None,
            }),
            now: t0 + Duration::from_millis(2500),
            now_unix: T_UNIX + 3,
        });

        let mut echo = watched("message_0.db", "Msg_g", "2", "群里的回复", 1003);
        echo.is_self = true;
        rig.manager.handle_event(incoming(
            &k,
            echo,
            true,
            t0 + Duration::from_millis(3500),
            T_UNIX + 4,
        ));
        assert!(
            rig.manager
                .takeovers(t0 + Duration::from_millis(3500))
                .is_empty(),
            "bot 自己刚发的消息回声不能触发人工接管"
        );

        let mut m2 = watched("message_0.db", "Msg_g", "3", "群里第二句话", 1004);
        m2.group_sender = Some("wxid_alice".into());
        let e_cd = rig.manager.handle_event(incoming(
            &k,
            m2,
            true,
            t0 + Duration::from_millis(4500),
            T_UNIX + 5,
        ));
        assert!(decisions(&e_cd)[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("群聊冷却中"));

        let mut m3 = watched("message_0.db", "Msg_g", "4", "冷却后再说", 1033);
        m3.group_sender = Some("wxid_alice".into());
        let skipped_before = rig.manager.stats().skipped;
        let e_ok = rig.manager.handle_event(incoming(
            &k,
            m3,
            true,
            t0 + Duration::from_millis(32_600),
            T_UNIX + 33,
        ));
        assert!(e_ok.is_empty());
        assert_eq!(
            rig.manager.stats().skipped,
            skipped_before,
            "冷却结束后不再跳过"
        );
    }

    #[test]
    fn inflight_model_serializes_session_and_flushes_queued_batch_after_delivery() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "第一问", 100),
            false,
            t0,
            T_UNIX,
        ));
        let c1 = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "2", "第二问补充", 101),
            false,
            t0 + Duration::from_millis(2100),
            T_UNIX + 2,
        ));
        let tick_during = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(5), T_UNIX + 5));
        assert!(
            tick_during.is_empty(),
            "第一批模型未完成时 Tick 绝不能并发发第二个 CallLlm"
        );

        let d1 = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c1,
            result: llm_ok("第一答"),
            now: t0 + Duration::from_millis(5100),
            now_unix: T_UNIX + 5,
        }))[0]
            .0;
        let still_busy = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(6), T_UNIX + 6));
        assert!(still_busy.is_empty(), "投递回执未回时仍保持会话内串行");

        let after_deliver = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: d1,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_millis(6100),
            now_unix: T_UNIX + 6,
        });
        let ds = decisions(&after_deliver);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].reply.as_deref(), Some("第一答"));
        let next_llm = reply_calls(&after_deliver);
        assert_eq!(
            next_llm.len(),
            1,
            "第一批投递完成后必须立即触发第二批 CallLlm"
        );
        let req2 = &next_llm[0].2;
        assert!(req2
            .messages
            .last()
            .is_some_and(|m| m.content.contains("第二问补充")));
        assert!(
            req2.messages.iter().all(|m| !m.content.contains("第一问")),
            "第二批不能把已回复的第一批当成新触发消息重复发送"
        );
        assert_eq!(rig.history.call_count(), 2);
    }

    #[test]
    fn queued_batch_flushes_immediately_after_silent_skip() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "第一问", 100),
            false,
            t0,
            T_UNIX,
        ));
        let c1 = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "2", "补充问题", 101),
            false,
            t0 + Duration::from_millis(2100),
            T_UNIX + 2,
        ));
        let out = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c1,
            result: Err(SessionFailure::new("timeout", "模型超时")),
            now: t0 + Duration::from_secs(5),
            now_unix: T_UNIX + 5,
        });
        let ds = decisions(&out);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].action, "skipped");
        let next = reply_calls(&out);
        assert_eq!(
            next.len(),
            1,
            "第一批沉默跳过后若已有新批次积压，必须立即接着处理新批次而不是卡住"
        );
        assert!(next[0]
            .2
            .messages
            .last()
            .is_some_and(|m| m.content.contains("补充问题")));
    }

    #[allow(clippy::type_complexity)]
    fn plan_fingerprint(
        p: &ContextPlan,
    ) -> (
        Vec<(String, String)>,
        String,
        String,
        Vec<String>,
        Vec<String>,
        ContextPlanStats,
    ) {
        (
            p.messages
                .iter()
                .map(|m| (m.role.clone(), m.content.clone()))
                .collect(),
            p.system_prompt.clone(),
            p.current_text.clone(),
            p.trigger_texts.clone(),
            p.included_keys.clone(),
            p.stats.clone(),
        )
    }

    #[test]
    fn build_preview_is_pure_and_reports_gate_codes() {
        let mut cfg = base_config();
        cfg.allow = vec!["wxid_allowed".to_string()];
        cfg.fallback = Some("兜底A".to_string());
        cfg.fallbacks = vec!["轮1".to_string(), "轮2".to_string()];
        cfg.keywords.insert("ping".to_string(), "pong".to_string());
        cfg.contains
            .insert("天气".to_string(), "天气好".to_string());
        cfg.reply_in_group = false;

        let rows = vec![row("1", false, "历史你好", T_UNIX - 10)];
        let first = build_preview(
            &cfg,
            "wxid_allowed",
            Some("wxid_aze"),
            Some("阿哲"),
            "ping",
            false,
            &rows,
            None,
            T_UNIX,
        );
        let fp = plan_fingerprint(&first.plan);
        assert!(first.gate.would_trigger);
        assert_eq!(first.gate.blocked_by, None);
        assert_eq!(first.rule_hit, Some(("pong".to_string(), "exact")));

        for i in 1..5 {
            let p = build_preview(
                &cfg,
                "wxid_allowed",
                Some("wxid_aze"),
                Some("阿哲"),
                "ping",
                false,
                &rows,
                None,
                T_UNIX,
            );
            assert_eq!(
                plan_fingerprint(&p.plan),
                fp,
                "连续第 {i} 次 build_preview 的 plan 必须与第一次完全一致（无副作用不轮换）"
            );
            assert_eq!(p.rule_hit, first.rule_hit);
            assert_eq!(p.gate, first.gate);
        }

        let not_allow = build_preview(
            &cfg,
            "wxid_not_allowed",
            None,
            None,
            "你好",
            false,
            &[],
            None,
            T_UNIX,
        );
        assert!(!not_allow.gate.would_trigger);
        assert_eq!(not_allow.gate.blocked_by.as_deref(), Some("allow"));

        let sandbox = build_preview(&cfg, "", None, None, "你好", false, &[], None, T_UNIX);
        assert!(sandbox.gate.would_trigger);
        assert_eq!(sandbox.gate.blocked_by, None);

        let grp = build_preview(
            &cfg,
            "123@chatroom",
            Some("wxid_aze"),
            Some("阿哲"),
            "hello",
            true,
            &[],
            None,
            T_UNIX,
        );
        assert!(!grp.gate.would_trigger);
        assert_eq!(grp.gate.blocked_by.as_deref(), Some("reply_in_group"));

        let no_hit = build_preview(
            &cfg,
            "wxid_allowed",
            None,
            None,
            "完全不相干的句子",
            false,
            &[],
            None,
            T_UNIX,
        );
        assert_eq!(no_hit.rule_hit, None);
    }

    #[test]
    fn mood_judge_generation_guard_drops_stale_after_reset() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_aze");
        let scope = MemoryScope::private("acc1", "wxid_aze");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_aze", "1", "我喜欢露营", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let c1 = reply_calls(
            &rig.manager
                .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2)),
        )[0]
        .0;
        let del = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: c1,
            result: llm_ok("露营不错"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }))[0]
            .0;
        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del,
            result: Ok(DeliverReceipt {
                seq: Some(1),
                draft_id: None,
            }),
            now: t0 + Duration::from_millis(2500),
            now_unix: T_UNIX + 3,
        });
        let judge_job = judge_calls(&fin)[0].0;
        let gen_at_spawn = match &judge_calls(&fin)[0].1 {
            LlmPurpose::MoodJudge { generation, .. } => *generation,
            LlmPurpose::Reply => panic!("应为 MoodJudge"),
        };
        assert_eq!(gen_at_spawn, rig.manager.mood_store().generation());

        rig.manager
            .mood_store_mut()
            .reset("wxid_aze")
            .expect("测试临时账本 reset 必须成功");
        assert_eq!(rig.manager.mood_store().generation(), gen_at_spawn + 1);

        let out = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: judge_job,
            result: llm_ok(
                r#"{"moodDelta":5,"memory_fact":"重置前的旧记忆不应复活","nickname":"旧昵称"}"#,
            ),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 4,
        });
        assert!(out.is_empty());
        assert_eq!(
            rig.manager.mood_store().facts_and_nickname(&scope),
            (Vec::new(), String::new()),
            "reset 前发出的旧 judge 结果回来后必须被代数保护丢弃，不能写回账本"
        );
    }

    #[test]
    fn missing_db_or_local_id_uses_non_empty_synthetic_key() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_aze");

        let mut m = watched("", "Msg_aze", "", "缺主键的快照消息", 1000);
        m.db = String::new();
        m.local_id = String::new();
        rig.manager.handle_event(incoming(&k, m, false, t0, T_UNIX));
        let fl = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let calls = reply_calls(&fl);
        assert_eq!(
            calls.len(),
            1,
            "缺 (db, local_id) 时合成非空 key 后仍应正常触发"
        );
        let del = deliveries(&rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: calls[0].0,
            result: llm_ok("收到啦"),
            now: t0 + Duration::from_millis(2300),
            now_unix: T_UNIX + 2,
        }))[0]
            .0;
        let fin = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        let d = decisions(&fin)[0];
        assert!(d.msg_key.as_deref().is_some_and(|s| !s.is_empty()));
        assert_eq!(d.trigger_keys.len(), 1);
    }

    fn reply_job_id_for(effects: &[Effect], key: &SessionKey) -> u64 {
        effects
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm {
                    session_key,
                    job_id,
                    purpose: LlmPurpose::Reply,
                    ..
                } if session_key == key => Some(*job_id),
                _ => None,
            })
            .expect("目标会话必须产生一笔 Reply CallLlm")
    }

    #[test]
    fn config_update_draft_mode_only_keeps_inflight_and_segment_plan() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.segmented_reply.enable = true;
        cfg.segmented_reply.split_words = vec!["||".to_string()];
        cfg.segmented_reply.interval_ms_min = 400;
        cfg.segmented_reply.interval_ms_max = 400;
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k_seg = skey("wxid_seg");
        let k_job = skey("wxid_job");

        rig.manager.handle_event(incoming(
            &k_seg,
            watched("message_0.db", "Msg_seg", "1", "来个分段回复", 1000),
            false,
            t0,
            T_UNIX,
        ));
        rig.manager.handle_event(incoming(
            &k_job,
            watched("message_0.db", "Msg_job", "2", "另一个会话的问题", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e_calls = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job_seg = reply_job_id_for(&e_calls, &k_seg);
        let job_inflight = reply_job_id_for(&e_calls, &k_job);

        // k_seg 完成模型回执进入多气泡链：第 1 个气泡投递并回执后，segment_plan 仍在等待推进第 2 段。
        let e_seg1 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job_seg,
            result: llm_ok("第一段话 || 第二段话 || 第三段话"),
            now: t0 + Duration::from_millis(2100),
            now_unix: T_UNIX + 2,
        });
        let d1 = deliveries(&e_seg1);
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].3, "第一段话");
        assert_eq!(d1[0].5, CandidateMode::Live);
        let ack1 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: d1[0].0,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_millis(2200),
            now_unix: T_UNIX + 2,
        });
        assert!(
            deliveries(&ack1).is_empty(),
            "第 2 段应等间隔定时器到点再发"
        );

        assert!(
            rig.manager
                .sessions
                .get(&k_seg)
                .and_then(|s| s.segment_plan.as_ref())
                .is_some(),
            "前置条件：存在进行中的 segment_plan"
        );
        assert_eq!(
            rig.manager
                .sessions
                .get(&k_job)
                .and_then(|s| s.active_reply_job),
            Some(job_inflight),
            "前置条件：存在在飞 active_reply_job"
        );
        let next_due = rig
            .manager
            .sessions
            .get(&k_seg)
            .and_then(|s| s.next_segment_due)
            .expect("第 1 段回执后必须已排定第 2 段发送时刻");

        // 只把 draft_mode 取反（其余配置逐字段不变）发 ConfigUpdated。
        let mut new_cfg = rig.manager.config().clone();
        new_cfg.draft_mode = !new_cfg.draft_mode;
        let upd = rig
            .manager
            .handle_event(SessionEvent::ConfigUpdated { config: new_cfg });
        assert!(
            cancels(&upd).is_empty(),
            "仅改 draft_mode 不得取消在飞 LLM，实际 effects: {upd:?}"
        );
        assert_eq!(
            rig.manager
                .sessions
                .get(&k_job)
                .and_then(|s| s.active_reply_job),
            Some(job_inflight),
            "在飞 reply job 槽位不能被清掉"
        );

        // 后续 on_tick 分段仍继续推进第 2 个气泡。
        let e_next_seg = rig
            .manager
            .handle_event(tick(next_due + Duration::from_millis(10), T_UNIX + 4));
        let d2 = deliveries(&e_next_seg);
        assert_eq!(
            d2.len(),
            1,
            "热更新后第 2 个气泡必须照常发出: {e_next_seg:?}"
        );
        assert_eq!(d2[0].3, "第二段话");

        // 在飞 job 随后回来的 LlmFinished 不被静默丢弃（按新 draft_mode=true 进入草稿投递）。
        let late = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job_inflight,
            result: llm_ok("保留下来的一份回复"),
            now: next_due + Duration::from_millis(50),
            now_unix: T_UNIX + 4,
        });
        let late_d = deliveries(&late);
        assert_eq!(
            late_d.len(),
            1,
            "未取消的 job 回执必须正常处理而不是静默丢弃: {late:?}"
        );
        assert_eq!(late_d[0].3, "保留下来的一份回复");
        assert_eq!(late_d[0].5, CandidateMode::Draft);
    }

    #[test]
    fn config_update_identical_config_keeps_rule_cache_and_inflight() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.keywords.insert("ping".into(), "pong".into());
        let mut rig = mk_rig(cfg, true, true);
        let t0 = Instant::now();
        let k = skey("wxid_same");

        rig.manager.handle_event(incoming(
            &k,
            watched("message_0.db", "Msg_same", "1", "普通聊天内容", 1000),
            false,
            t0,
            T_UNIX,
        ));
        let e1 = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job_id = reply_calls(&e1)[0].0;

        let before_rules = Arc::clone(&rig.manager.default_rules);
        let same_cfg = rig.manager.config().clone();
        let eu = rig
            .manager
            .handle_event(SessionEvent::ConfigUpdated { config: same_cfg });
        assert!(cancels(&eu).is_empty(), "相同配置不得产生 CancelLlm");
        assert!(
            Arc::ptr_eq(&rig.manager.default_rules, &before_rules),
            "规则输入未变时 default_rules 必须复用原 Arc 缓存"
        );

        // 纯运行/指令开关（admins / command_prefix）变化同样不应取消在飞或重建规则表。
        let mut cfg2 = rig.manager.config().clone();
        cfg2.admins = vec!["wxid_admin_new".into()];
        cfg2.command_prefix = "!".into();
        let eu2 = rig
            .manager
            .handle_event(SessionEvent::ConfigUpdated { config: cfg2 });
        assert!(
            cancels(&eu2).is_empty(),
            "admins/command_prefix 变化不得取消在飞"
        );
        assert!(Arc::ptr_eq(&rig.manager.default_rules, &before_rules));
        assert_eq!(
            rig.manager
                .sessions
                .get(&k)
                .and_then(|s| s.active_reply_job),
            Some(job_id)
        );
    }

    #[test]
    fn config_update_keywords_and_regex_invalidate_caches_and_take_effect() {
        let mut cfg = base_config();
        cfg.keywords.insert("ping".into(), "旧关键词".into());
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();

        // 先触发一次会话级规则懒缓存，确保后面验证 session_rules 也被正确失效。
        let k_sess = skey("wxid_sess_rule");
        let mut init_cfg = rig.manager.config().clone();
        init_cfg.sessions.insert(
            "wxid_sess_rule".to_string(),
            SessionConfig {
                keywords: [("s_ping".to_string(), "旧会话规则".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        rig.manager
            .handle_event(SessionEvent::ConfigUpdated { config: init_cfg });

        fn run_rule_and_ack(
            rig: &mut TestRig,
            t0: Instant,
            key: &SessionKey,
            text: &str,
            lid: &str,
            at_ms: u64,
        ) -> String {
            let at = t0 + Duration::from_millis(at_ms);
            rig.manager.handle_event(incoming(
                key,
                watched("message_0.db", "Msg_rule", lid, text, 1000 + at_ms as i64),
                false,
                at,
                T_UNIX + at_ms as i64 / 1000,
            ));
            let fl = rig.manager.handle_event(tick(
                at + Duration::from_millis(2000),
                T_UNIX + (at_ms + 2000) as i64 / 1000,
            ));
            let ds = deliveries(&fl);
            assert_eq!(ds.len(), 1, "规则回复应产生一笔投递: {fl:?}");
            let reply_text = ds[0].3.clone();
            rig.manager.handle_event(SessionEvent::DeliverFinished {
                job_id: ds[0].0,
                result: Ok(DeliverReceipt::default()),
                now: at + Duration::from_millis(2100),
                now_unix: T_UNIX + (at_ms + 2100) as i64 / 1000,
            });
            reply_text
        }

        assert_eq!(
            run_rule_and_ack(&mut rig, t0, &k_sess, "s_ping", "r0", 0),
            "旧会话规则"
        );
        assert!(rig.manager.session_rules.contains_key("wxid_sess_rule"));

        // 1) 改 keywords（全局与会话覆盖同时改）：default_rules 指针变化、session_rules 清空、新规则立即生效。
        let before_rules = Arc::clone(&rig.manager.default_rules);
        let mut kw_cfg = rig.manager.config().clone();
        kw_cfg.keywords.insert("ping".into(), "新关键词".into());
        kw_cfg
            .sessions
            .get_mut("wxid_sess_rule")
            .expect("会话覆盖存在")
            .keywords
            .insert("s_ping".into(), "新会话规则".into());
        rig.manager
            .handle_event(SessionEvent::ConfigUpdated { config: kw_cfg });
        assert!(
            !Arc::ptr_eq(&rig.manager.default_rules, &before_rules),
            "keywords 变化必须重建 default_rules"
        );
        assert!(
            rig.manager.session_rules.is_empty(),
            "规则覆盖变化必须清 session_rules"
        );

        let k_global = skey("wxid_global_rule");
        assert_eq!(
            run_rule_and_ack(&mut rig, t0, &k_global, "ping", "r1", 10_000),
            "新关键词"
        );
        assert_eq!(
            run_rule_and_ack(&mut rig, t0, &k_sess, "s_ping", "r2", 20_000),
            "新会话规则"
        );

        // 2) 仅改 regex：regex_rules 重编并立即命中，且不必重建 default_rules。
        let before_rules_re = Arc::clone(&rig.manager.default_rules);
        let mut re_cfg = rig.manager.config().clone();
        re_cfg
            .regex
            .insert("^re_[0-9]+$".into(), "正则新规则命中".into());
        rig.manager
            .handle_event(SessionEvent::ConfigUpdated { config: re_cfg });
        assert_eq!(
            run_rule_and_ack(&mut rig, t0, &k_global, "re_42", "r3", 30_000),
            "正则新规则命中"
        );
        assert!(
            Arc::ptr_eq(&rig.manager.default_rules, &before_rules_re),
            "仅 regex 变化只重编 regex_rules，不重建 RuleSet"
        );
    }

    #[test]
    fn pick_fallback_two_pass_matches_legacy_sequence() {
        // 旧实现参照：每次 trim 后收集新 Vec<String>，非空则推进下标取模，否则回退单条 fallback。
        fn legacy_clean(list: &[String]) -> Vec<String> {
            list.iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        }

        let raw = vec![
            "  甲  ".to_string(),
            "".to_string(),
            "乙".to_string(),
            "   ".to_string(),
            "甲".to_string(), // 重复项必须保留，不能去重
            "丙".to_string(),
            "乙".to_string(),
            "\t丁\n".to_string(),
        ];
        let cleaned = legacy_clean(&raw);
        let n = cleaned.len();
        assert!(n > 1);

        let mut cfg = base_config();
        cfg.fallback = Some("单条兜底".into());
        cfg.fallbacks = raw.clone();
        let mut rig = mk_rig(cfg, true, false);
        let key = skey("wxid_fb");

        let mut legacy_idx: usize = 0;
        for step in 0..(2 * n + 3) {
            let expected = cleaned.get(legacy_idx % n).cloned();
            legacy_idx += 1;
            let got = rig.manager.pick_fallback(&key, "wxid_fb");
            assert_eq!(
                got, expected,
                "第 {step} 次轮换结果必须与旧 clean_fallback_list 实现一致"
            );
            let cur_idx = rig
                .manager
                .sessions
                .get(&key)
                .map(|s| s.fallback_idx)
                .unwrap_or(0);
            assert_eq!(cur_idx, legacy_idx, "fallback_idx 递增时机必须逐次一致");
        }

        // 会话只写了 fallback 时不得沿用全局 fallbacks，且不推进轮换下标。
        let mut cfg_b = base_config();
        cfg_b.fallback = Some("全局单条".into());
        cfg_b.fallbacks = raw.clone();
        cfg_b.sessions.insert(
            "wxid_fb_sess".to_string(),
            SessionConfig {
                fallback: Some("会话单条".into()),
                fallbacks: None,
                ..Default::default()
            },
        );
        let mut rig_b = mk_rig(cfg_b, true, false);
        let key_b = skey("wxid_fb_sess");
        for _ in 0..5 {
            assert_eq!(
                rig_b.manager.pick_fallback(&key_b, "wxid_fb_sess"),
                Some("会话单条".to_string())
            );
            assert_eq!(
                rig_b
                    .manager
                    .sessions
                    .get(&key_b)
                    .map(|s| s.fallback_idx)
                    .unwrap_or(0),
                0
            );
        }

        // 会话 fallbacks 全为空白字符串时退回单条 fallback（保留原文不 trim 返回，与旧逻辑一致）。
        let mut cfg_c = base_config();
        cfg_c.sessions.insert(
            "wxid_fb_blank".to_string(),
            SessionConfig {
                fallback: Some("  空白后兜底  ".into()),
                fallbacks: Some(vec!["  ".into(), "".into()]),
                ..Default::default()
            },
        );
        let mut rig_c = mk_rig(cfg_c, true, false);
        let key_c = skey("wxid_fb_blank");
        assert_eq!(
            rig_c.manager.pick_fallback(&key_c, "wxid_fb_blank"),
            Some("  空白后兜底  ".to_string())
        );
        assert_eq!(
            rig_c
                .manager
                .sessions
                .get(&key_c)
                .map(|s| s.fallback_idx)
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn persona_name_for_borrowed_matches_legacy_override_chain() {
        let mut cfg = base_config();
        let mut llm = llm_config(true);
        llm.system_prompt = String::new();
        llm.max_reply_chars = 12;
        cfg.llm = Some(llm);
        cfg.personas.insert(
            "空预设".into(),
            crate::config::PersonaPreset {
                system_prompt: "  ".into(),
                persona_extra: String::new(),
            },
        );
        cfg.personas.insert(
            "实预设".into(),
            crate::config::PersonaPreset {
                system_prompt: "你是预设人设".into(),
                persona_extra: String::new(),
            },
        );
        cfg.persona = Some("空预设".into());
        cfg.sessions.insert(
            "wxid_pn".to_string(),
            SessionConfig {
                system_prompt: Some("会话级人设".into()),
                ..Default::default()
            },
        );
        let mut rig = mk_rig(cfg, true, true);

        let oracle = |m: &SessionManager, key: &SessionKey| -> String {
            match effective_llm_settings_for(&m.config, &key.conversation_id) {
                Some(base) => {
                    let choice = m
                        .sessions
                        .get(key)
                        .and_then(|s| s.persona_choice.as_deref());
                    let eff = apply_runtime_persona_choice(base, choice, &m.config);
                    if eff.system_prompt.trim().is_empty() {
                        crate::persona::NAME.to_string()
                    } else {
                        String::new()
                    }
                }
                None => String::new(),
            }
        };

        let check_all = |m: &mut SessionManager| {
            for (conv, choice, sess_prompt, def_persona) in [
                ("wxid_pn", None, Some("会话级人设"), Some("空预设")),
                (
                    "wxid_pn",
                    Some("空预设"),
                    Some("会话级人设"),
                    Some("空预设"),
                ),
                (
                    "wxid_pn",
                    Some("实预设"),
                    Some("会话级人设"),
                    Some("空预设"),
                ),
                ("wxid_pn", None, Some(""), Some("实预设")),
                ("wxid_pn", None, None, Some("实预设")),
                ("wxid_other", None, None, Some("实预设")),
                ("wxid_other", None, None, None),
            ] {
                m.config.persona = def_persona.map(str::to_string);
                if let Some(s) = m.config.sessions.get_mut(conv) {
                    s.system_prompt = sess_prompt.map(str::to_string);
                }
                m.sessions.entry(skey(conv)).or_default().persona_choice =
                    choice.map(str::to_string);
                let key = skey(conv);
                assert_eq!(
                    m.persona_name_for(&key),
                    oracle(m, &key),
                    "persona_name_for 必须与旧覆盖链结果一致 (conv={conv}, choice={choice:?})"
                );
            }
        };
        check_all(&mut rig.manager);

        // 顺便校验 resolve_reply_result 使用的 max_reply_chars 等于当前 config.llm.max_reply_chars。
        let k_job = skey("wxid_mr");
        rig.manager.handle_event(incoming(
            &k_job,
            watched("message_0.db", "Msg_mr", "m1", "问个长问题", 1000),
            false,
            Instant::now(),
            T_UNIX,
        ));
        let t0 = Instant::now();
        let fl = rig
            .manager
            .handle_event(tick(t0 + Duration::from_secs(2), T_UNIX + 2));
        let job_id = reply_job_id_for(&fl, &k_job);
        let raw_text = "这是一段长度明显超过十二个字上限的模型回复正文，用来验证热路径只取 max_reply_chars 标量后截断行为保持不变。";
        let out = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id,
            result: llm_ok(raw_text),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX + 3,
        });
        let ds = deliveries(&out);
        assert_eq!(ds.len(), 1);
        let (expected_display, _) =
            prepare_llm_segments(raw_text, 12, &rig.manager.config().segmented_reply);
        assert!(expected_display.chars().count() < raw_text.chars().count());
        assert_eq!(ds[0].3, expected_display);
    }

    #[test]
    fn seen_keys_throttled_prune_keeps_hard_cap_and_ttl_dedup() {
        let mut cfg = base_config();
        cfg.fallback = Some("收到".into());
        let mut rig = mk_rig(cfg, true, false);
        let t0 = Instant::now();
        let k = skey("wxid_dedup");

        // 1) 不跑 on_tick 触发 TTL 全表清理，去重查询自身的 TTL 判断仍必须正确放行/拦截。
        for (offset, expected_received) in [
            (Duration::from_secs(0), 1),
            (Duration::from_secs(60), 1), // TTL 内重复投递静默忽略
            (SEEN_KEYS_TTL + Duration::from_secs(1), 2), // 超过 TTL 应重新接收
        ] {
            rig.manager.handle_event(incoming(
                &k,
                watched("message_0.db", "Msg_dedup", "42", "同一条消息", 1000),
                false,
                t0 + offset,
                T_UNIX,
            ));
            assert_eq!(rig.manager.stats().received, expected_received);
        }

        // 2) 容量硬上限在纯 on_incoming 高频插入（全程不触发 5s TTL 周期清理）下也始终成立。
        let mut rig_cap = mk_rig(base_config(), true, false);
        let k_cap = skey("wxid_cap");
        for i in 0..(SEEN_KEYS_CAPACITY + 100) {
            let lid = format!("cap-{i}");
            rig_cap.manager.handle_event(incoming(
                &k_cap,
                watched("message_0.db", "Msg_cap", &lid, "压测", 2000),
                false,
                t0 + Duration::from_millis((i as u64) * 2),
                T_UNIX,
            ));
            let len = rig_cap
                .manager
                .sessions
                .get(&k_cap)
                .map(|s| s.seen_keys.len())
                .unwrap_or(0);
            assert!(
                len <= SEEN_KEYS_CAPACITY,
                "第 {i} 条插入后 seen_keys 长度 {len} 不得超过硬上限 {SEEN_KEYS_CAPACITY}"
            );
        }
        assert_eq!(
            rig_cap
                .manager
                .sessions
                .get(&k_cap)
                .map(|s| s.seen_keys.len())
                .unwrap_or(0),
            SEEN_KEYS_CAPACITY
        );
    }

    #[test]
    fn agent_react_loop_executes_tools_persists_memory_and_records_trace() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.agent.enabled = true;
        cfg.agent.max_steps = 4;
        cfg.agent.allow_memory_write = true;
        cfg.agent.allow_history_search = true;
        let mut rig = mk_rig(cfg, true, true);
        let key = skey("wxid_agent");
        rig.history.set_rows(
            "wxid_agent",
            vec![MessageRow {
                db: "message_0.db".into(),
                local_id: "h1".into(),
                sender_id: "2".into(),
                sender_name: "小明".into(),
                sender_display: "小明".into(),
                sender_wxid: "wxid_agent".into(),
                is_self: false,
                local_type: 1,
                create_time: T_UNIX - 3600,
                body: String::new(),
                group_sender: None,
                kind: "text".into(),
                text: "我最爱喝冰美式".into(),
                error: None,
                quote_text: None,
            }],
        );

        let t0 = Instant::now();
        rig.manager.handle_event(incoming(
            &key,
            watched("message_0.db", "Msg_a", "m1", "记住我周末爱爬山，现在几点，上次我说爱喝啥？", T_UNIX),
            false,
            t0,
            T_UNIX,
        ));
        let effs = rig.manager.handle_event(SessionEvent::Tick {
            now: t0 + Duration::from_millis(DEFAULT_BURST_WINDOW_MS + 100),
            now_unix: T_UNIX,
        });
        let (job1, req1) = effs
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm {
                    job_id,
                    purpose: LlmPurpose::Reply,
                    request,
                    ..
                } => Some((*job_id, request.clone())),
                _ => None,
            })
            .expect("应发起首轮带 tools 的 CallLlm");
        assert!(!req1.tools.is_empty(), "开启 agent 后首轮请求必须携带 tools");
        assert_eq!(req1.tool_choice.as_deref(), Some("auto"));

        // 模拟模型同时发出 3 个工具调用 + 1 个重复调用测试去重
        let calls = vec![
            wxlink_ai::llm::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: wxlink_ai::llm::ToolFunctionCall {
                    name: "get_current_time".into(),
                    arguments: "{}".into(),
                },
            },
            wxlink_ai::llm::ToolCall {
                id: "c2".into(),
                kind: "function".into(),
                function: wxlink_ai::llm::ToolFunctionCall {
                    name: "remember_fact".into(),
                    arguments: r#"{"fact":"对方周末喜欢去爬山"}"#.into(),
                },
            },
            wxlink_ai::llm::ToolCall {
                id: "c3".into(),
                kind: "function".into(),
                function: wxlink_ai::llm::ToolFunctionCall {
                    name: "search_chat_history".into(),
                    arguments: r#"{"query":"冰美式"}"#.into(),
                },
            },
            wxlink_ai::llm::ToolCall {
                id: "c4".into(),
                kind: "function".into(),
                function: wxlink_ai::llm::ToolFunctionCall {
                    name: "get_current_time".into(),
                    arguments: "{}".into(),
                },
            },
        ];
        let effs2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job1,
            result: Ok(CompletionResponse {
                text: String::new(),
                finish_reason: Some("tool_calls".into()),
                tool_calls: calls,
                usage: None,
                elapsed_ms: 100,
                chunks: 1,
            }),
            now: t0 + Duration::from_secs(2),
            now_unix: T_UNIX,
        });
        let (job2, req2) = effs2
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm {
                    job_id,
                    purpose: LlmPurpose::Reply,
                    request,
                    ..
                } => Some((*job_id, request.clone())),
                _ => None,
            })
            .expect("执行完工具后应继续发起下一轮 CallLlm");
        let tool_msgs: Vec<&ChatMessage> =
            req2.messages.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tool_msgs.len(), 4);
        assert!(tool_msgs[0].content.contains("unix="));
        assert!(tool_msgs[1].content.contains("已记入当前会话长期记忆"));
        assert!(tool_msgs[2].content.contains("冰美式"));
        assert!(tool_msgs[3].content.contains("重复调用"));

        // 长期记忆已真实落入 MoodStore（严格当前会话作用域）
        let scope = MemoryScope::private("acc1", "wxid_agent");
        let (facts, _) = rig.manager.mood_store.facts_and_nickname(&scope);
        assert!(facts.iter().any(|f| f.contains("周末喜欢去爬山")));

        // 第二轮模型汇总输出自然回复
        let effs3 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job2,
            result: Ok(CompletionResponse {
                text: "记住你周末爱爬山啦！刚才查了记录，你之前说最爱喝冰美式～".into(),
                finish_reason: Some("stop".into()),
                tool_calls: Vec::new(),
                usage: None,
                elapsed_ms: 120,
                chunks: 1,
            }),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX,
        });
        let del_job = effs3
            .iter()
            .find_map(|e| match e {
                Effect::DeliverCandidate { job_id, .. } => Some(*job_id),
                _ => None,
            })
            .expect("汇总回答后应进入投递");
        let effs4 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del_job,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(4),
            now_unix: T_UNIX,
        });
        let dec = effs4
            .iter()
            .find_map(|e| match e {
                Effect::EmitDecision(d) => Some(d),
                _ => None,
            })
            .expect("投递完成应发射 decision");
        assert_eq!(dec.agent_steps, Some(1));
        assert_eq!(
            dec.tools_used,
            vec!["get_current_time", "remember_fact", "search_chat_history"]
        );
    }

    #[test]
    fn agent_max_steps_forces_synthesis_without_tools() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.agent.enabled = true;
        cfg.agent.max_steps = 1;
        let mut rig = mk_rig(cfg, true, false);
        let key = skey("wxid_ag_cap");
        let t0 = Instant::now();
        rig.manager.handle_event(incoming(
            &key,
            watched("message_0.db", "Msg_a", "m1", "查时间", T_UNIX),
            false,
            t0,
            T_UNIX,
        ));
        let effs = rig.manager.handle_event(SessionEvent::Tick {
            now: t0 + Duration::from_millis(DEFAULT_BURST_WINDOW_MS + 100),
            now_unix: T_UNIX,
        });
        let job1 = effs
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm { job_id, .. } => Some(*job_id),
                _ => None,
            })
            .unwrap();
        let effs2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job1,
            result: Ok(CompletionResponse {
                text: String::new(),
                finish_reason: Some("tool_calls".into()),
                tool_calls: vec![wxlink_ai::llm::ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: wxlink_ai::llm::ToolFunctionCall {
                        name: "get_current_time".into(),
                        arguments: "{}".into(),
                    },
                }],
                usage: None,
                elapsed_ms: 50,
                chunks: 1,
            }),
            now: t0 + Duration::from_secs(2),
            now_unix: T_UNIX,
        });
        let req2 = effs2
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm { request, .. } => Some(request),
                _ => None,
            })
            .expect("步数用尽后必须再发起一次无 tools 收尾总结");
        assert!(req2.tools.is_empty(), "达到 max_steps 后必须剥离 tools");
        assert!(req2.tool_choice.is_none());
        assert!(req2
            .messages
            .last()
            .is_some_and(|m| m.content.contains("工具调用次数已达上限")));
    }

    #[test]
    fn agent_adjust_mood_updates_store_and_skips_redundant_mood_judge() {
        let mut cfg = base_config();
        cfg.llm = Some(llm_config(true));
        cfg.agent.enabled = true;
        cfg.agent.allow_mood_adjust = true;
        let mut rig = mk_rig(cfg, true, true);
        let key = skey("wxid_ag_mood");
        let scope = MemoryScope::private("acc1", "wxid_ag_mood");
        let before_mood = rig.manager.mood_store.get(&scope.key()).mood;

        let t0 = Instant::now();
        rig.manager.handle_event(incoming(
            &key,
            watched("message_0.db", "Msg_a", "m1", "你今天超厉害的！", T_UNIX),
            false,
            t0,
            T_UNIX,
        ));
        let effs = rig.manager.handle_event(SessionEvent::Tick {
            now: t0 + Duration::from_millis(DEFAULT_BURST_WINDOW_MS + 100),
            now_unix: T_UNIX,
        });
        let job1 = effs
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm { job_id, .. } => Some(*job_id),
                _ => None,
            })
            .unwrap();
        let effs2 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job1,
            result: Ok(CompletionResponse {
                text: String::new(),
                finish_reason: Some("tool_calls".into()),
                tool_calls: vec![wxlink_ai::llm::ToolCall {
                    id: "mc1".into(),
                    kind: "function".into(),
                    function: wxlink_ai::llm::ToolFunctionCall {
                        name: "adjust_mood".into(),
                        arguments: r#"{"mood_delta":6,"dims":{"happy":8},"reason":"被对方夸奖超厉害"}"#.into(),
                    },
                }],
                usage: None,
                elapsed_ms: 40,
                chunks: 1,
            }),
            now: t0 + Duration::from_secs(2),
            now_unix: T_UNIX,
        });
        let after_mood = rig.manager.mood_store.get(&scope.key()).mood;
        assert!(
            after_mood > before_mood,
            "adjust_mood 必须立即调高心情: {before_mood} -> {after_mood}"
        );
        let job2 = effs2
            .iter()
            .find_map(|e| match e {
                Effect::CallLlm { job_id, .. } => Some(*job_id),
                _ => None,
            })
            .unwrap();
        let effs3 = rig.manager.handle_event(SessionEvent::LlmFinished {
            job_id: job2,
            result: Ok(CompletionResponse {
                text: "嘿嘿谢谢夸奖呀～".into(),
                finish_reason: Some("stop".into()),
                tool_calls: Vec::new(),
                usage: None,
                elapsed_ms: 40,
                chunks: 1,
            }),
            now: t0 + Duration::from_secs(3),
            now_unix: T_UNIX,
        });
        let del_job = effs3
            .iter()
            .find_map(|e| match e {
                Effect::DeliverCandidate { job_id, .. } => Some(*job_id),
                _ => None,
            })
            .unwrap();
        let effs4 = rig.manager.handle_event(SessionEvent::DeliverFinished {
            job_id: del_job,
            result: Ok(DeliverReceipt::default()),
            now: t0 + Duration::from_secs(4),
            now_unix: T_UNIX,
        });
        assert!(
            !effs4
                .iter()
                .any(|e| matches!(e, Effect::CallLlm { purpose: LlmPurpose::MoodJudge { .. }, .. })),
            "本轮已调用 adjust_mood 时应跳过冗余后台 MoodJudge"
        );
    }
