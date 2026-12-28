    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    use serde_json::Map;
    use wxlink_ai::model::{CompletionResponse, TokenUsage};
    use wxlink_assistant::draft::{DraftStatus, ORPHAN_CLAIM_WARNING};
    use wxlink_assistant::mood_store::MoodStore;
    use wxlink_assistant::session::{
        DeliveryInfo, HistorySource, InboundItem, SessionEvent, SessionKey,
    };
    use wxlink_assistant::LlmSettings;
    use wxlink_bot::supervisor::{channel_reply_port, FnModelExecutor, ModelExecutor, ReplyPort};
    use wxlink_bot::supervisor::{BotSupervisor, CandidateMode};
    use wxlink_message::WatchedMessage;

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "wxlink-standalone-host-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wait_until(mut cond: impl FnMut() -> bool, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= deadline {
                return cond();
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    struct TestHistory;

    impl HistorySource for TestHistory {
        fn read_history(
            &self,
            _account_id: &str,
            _conversation_id: &str,
            _limit: usize,
        ) -> Result<Vec<MessageRow>, String> {
            Ok(Vec::new())
        }

        fn conversation_title(
            &self,
            _account_id: &str,
            _conversation_id: &str,
            _is_group: bool,
        ) -> Option<String> {
            Some("测试会话".to_string())
        }
    }

    fn completion_resp(text: &str) -> CompletionResponse {
        CompletionResponse {
            text: text.to_string(),
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage::default()),
            elapsed_ms: 1,
            chunks: 1,
        }
    }

    fn llm_cfg(target: &str) -> BotConfig {
        BotConfig {
            targets: vec![target.to_string()],
            allow: vec![target.to_string()],
            draft_mode: true,
            llm: Some(LlmSettings {
                enabled: true,
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "fake-test-key".to_string(),
                model: "fake-model".to_string(),
                system_prompt: "测试人设".to_string(),
                max_tokens: 128,
                temperature: 0.2,
                timeout_secs: 5,
                context_tokens: 4000,
                context_recent: 8,
                legacy_history_turns: None,
                persona_extra: String::new(),
                max_reply_chars: 500,
                top_p: None,
                presence_penalty: None,
                fallback_models: Vec::new(),
                price_input: None,
                price_cache_hit: None,
                price_output: None,
                billing_mode: None,
                quota: Default::default(),
            }),
            ..Default::default()
        }
    }

    fn write_cfg_file(dir: &TestDir, allow: &[&str], draft_mode: bool) -> PathBuf {
        let allow_str = allow
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            "targets = [\"wxid_a\"]\nallow = [{allow_str}]\ndraft_mode = {draft_mode}\n[keywords]\nping = \"pong\"\n"
        );
        let p = dir.join("bot-config.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn start_supervisor(
        cfg: BotConfig,
        mood_path: &Path,
        executor: Arc<dyn ModelExecutor>,
        port: Arc<dyn ReplyPort>,
        running: bool,
        live: bool,
    ) -> BotSupervisor {
        BotSupervisor::start(
            cfg,
            Arc::new(TestHistory),
            MoodStore::open(mood_path),
            executor,
            port,
            Arc::new(|_| {}),
            running,
            live,
        )
        .expect("测试监督器启动成功")
    }

    fn null_reply_port() -> Arc<dyn ReplyPort> {
        Arc::new(|_req: DeliverRequest| Ok(DeliverReceipt::default()))
    }

    fn noop_executor() -> Arc<dyn ModelExecutor> {
        Arc::new(FnModelExecutor::new(|_req, _cancel| {
            Ok(completion_resp("未预期的模型调用"))
        }))
    }

    /// 测试统一构造入口：默认物理发送返回「未预期」、历史读取返回空，绝不触碰真实微信。
    fn test_host(
        drafts: DraftStore,
        bot_handle: BotSupervisorHandle,
        cfg: BotConfig,
        cfg_path: PathBuf,
    ) -> StandaloneHost {
        StandaloneHost {
            drafts,
            bot_handle,
            svc: Service::new(wxlink_core::service::Config::default()),
            cfg,
            cfg_path,
            watch_alive: Arc::new(AtomicBool::new(false)),
            watched_targets: Vec::new(),
            unresolved_tables: Vec::new(),
            last_event_at: None,
            history_reader: Box::new(|_svc, _conv, _limit| Ok(Vec::new())),
            resident_claimed: false,
            resident_prewarmed: false,
            send_hooks: TestSendHooks {
                guard: None,
                physical_send: Some(Box::new(|_t, _x| Err("测试未预期调用物理发送".to_string()))),
                ..Default::default()
            },
        }
    }

    fn bare_draft(id: u64, target: &str, created_at: u64, msg_key: Option<&str>) -> Draft {
        Draft {
            id,
            target: target.to_string(),
            table: "Msg_test".to_string(),
            incoming_text: "对方原文".to_string(),
            reply: "原草稿回复".to_string(),
            segments: Vec::new(),
            source: "llm".to_string(),
            llm_ms: Some(12),
            created_at,
            msg_key: msg_key.map(str::to_string),
            source_conversation: Some(target.to_string()),
            account_id: Some("acc_self".to_string()),
            speaker_id: Some("wxid_speaker".to_string()),
            speaker_name: Some("阿哲".to_string()),
            trigger_texts: vec!["对方原文".to_string()],
            status: DraftStatus::Pending,
            last_error: None,
            updated_at: created_at,
        }
    }

    fn push_sample_draft(drafts: &mut DraftStore, target: &str) -> Draft {
        drafts
            .push_rich(NewDraft {
                target: target.to_string(),
                table: "Msg_test".to_string(),
                incoming_text: "周末去拍照吗".to_string(),
                reply: "好呀去拍照".to_string(),
                source: "llm".to_string(),
                llm_ms: Some(25),
                msg_key: Some("message_0.db|Msg_test|1".to_string()),
                source_conversation: Some(target.to_string()),
                account_id: Some("acc_self".to_string()),
                speaker_id: None,
                speaker_name: Some("阿哲".to_string()),
                trigger_texts: vec!["周末去拍照吗".to_string()],
                segments: Vec::new(),
            })
            .unwrap()
    }

    fn row(db: &str, local_id: &str, create_time: i64, is_self: bool) -> MessageRow {
        MessageRow {
            db: db.to_string(),
            local_id: local_id.to_string(),
            sender_id: "2".to_string(),
            sender_name: "小林".to_string(),
            is_self,
            local_type: 1,
            create_time,
            body: String::new(),
            group_sender: None,
            kind: "text".to_string(),
            text: "测试".to_string(),
            error: None,
            sender_display: "小林".to_string(),
            sender_wxid: "wxid_other".to_string(),
            quote_text: None,
        }
    }

    fn make_deliver_req(mode: CandidateMode, target: &str, text: &str) -> DeliverRequest {
        DeliverRequest {
            target: target.to_string(),
            text: text.to_string(),
            source_code: "llm".to_string(),
            mode,
            source_conversation: "wxid_src".to_string(),
            is_group: false,
            job_id: 7,
            delivery_info: DeliveryInfo {
                account_id: "acc_self".to_string(),
                source_conversation: "wxid_src".to_string(),
                source_is_group: false,
                table: "Msg_src".to_string(),
                incoming_text: "触发原文".to_string(),
                msg_key: Some("message_1.db|Msg_src|42".to_string()),
                trigger_keys: vec!["message_1.db|Msg_src|42".to_string()],
                trigger_texts: vec!["触发原文".to_string(), "补充一句".to_string()],
                speaker_label: "发言人小林".to_string(),
                llm_ms: Some(88),
                segments: Vec::new(),
            },
        }
    }

    #[test]
    fn approve_edited_text_success_removes_draft_and_updates_mood_via_supervisor() {
        let dir = TestDir::new("approve-ok");
        let cfg = llm_cfg("wxid_a");
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mood_path = dir.join("bot-state.json");
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(
            FnModelExecutor::new(|_req, _cancel| Ok(completion_resp("闲聊回复")))
                .with_judge({
                    let jc = Arc::clone(&judge_calls);
                    move |_req, _cancel| {
                        jc.fetch_add(1, Ordering::SeqCst);
                        Ok(completion_resp(
                            r#"{"moodDelta":8,"dims":{"happy":2},"reason":"聊得开心","memory_fact":"对方喜欢徒步摄影","nickname":"徒步君"}"#,
                        ))
                    }
                }),
        );
        let mut sup = start_supervisor(
            cfg.clone(),
            &mood_path,
            executor,
            null_reply_port(),
            true,
            false,
        );

        let mut drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let d = push_sample_draft(&mut drafts, "wxid_a");
        let sent_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sc = Arc::clone(&sent_calls);

        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path);
        host.send_hooks.physical_send = Some(Box::new(move |target, text| {
            sc.lock()
                .unwrap()
                .push((target.to_string(), text.to_string()));
            Ok(Some(4242))
        }));

        let v = host
            .approve(d.id, Some("  改字：带上相机去徒步  ".to_string()))
            .expect("批准应成功");
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["id"], json!(d.id));
        assert_eq!(v["target"], json!("wxid_a"));
        assert_eq!(v["wxid"], json!("wxid_a"));
        assert_eq!(v["seq"], json!(4242));
        assert_eq!(v["text"], json!("改字：带上相机去徒步"));
        assert_eq!(v["remaining"], json!(0));

        assert_eq!(
            &*sent_calls.lock().unwrap(),
            &vec![("wxid_a".to_string(), "改字：带上相机去徒步".to_string())]
        );
        assert!(host.drafts.list_fresh().unwrap().is_empty());
        assert_eq!(host.status_json()["drafts_pending"], json!(0));

        assert!(wait_until(
            || judge_calls.load(Ordering::SeqCst) >= 1,
            Duration::from_secs(3)
        ));
        assert!(wait_until(
            || {
                let st = MoodStore::open(&mood_path).get("wxid_a");
                st.facts.iter().any(|f| f.contains("徒步摄影")) && st.nickname == "徒步君"
            },
            Duration::from_secs(3)
        ));

        let live_rcpt = host
            .execute_delivery(make_deliver_req(
                CandidateMode::Live,
                "wxid_a",
                "状态机已清洗的自动回复",
            ))
            .expect("Live 投递应成功");
        assert_eq!(
            live_rcpt,
            DeliverReceipt {
                seq: Some(4242),
                draft_id: None
            }
        );
        assert_eq!(sent_calls.lock().unwrap().len(), 2);
        assert_eq!(sent_calls.lock().unwrap()[1].1, "状态机已清洗的自动回复");

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn concurrent_approve_same_draft_sends_only_once() {
        fn assert_send<T: Send>(_: &T) {}

        let dir = TestDir::new("concurrent-approve");
        let cfg = BotConfig {
            targets: vec!["wxid_a".to_string()],
            allow: vec!["wxid_a".to_string()],
            ..Default::default()
        };
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], false);
        let mood_path = dir.join("bot-state.json");
        let mut sup = start_supervisor(
            cfg.clone(),
            &mood_path,
            noop_executor(),
            null_reply_port(),
            false,
            false,
        );
        let handle = sup.handle();

        let drafts_path = dir.join("bot-drafts.json");
        let mut dstore_a = DraftStore::new(drafts_path.clone());
        let d = push_sample_draft(&mut dstore_a, "wxid_a");
        let dstore_b = DraftStore::new(drafts_path.clone());

        let send_count = Arc::new(AtomicUsize::new(0));
        let send_started = Arc::new(AtomicBool::new(false));
        let sc = Arc::clone(&send_count);
        let ss = Arc::clone(&send_started);

        let mut host_a = test_host(dstore_a, handle.clone(), cfg.clone(), cfg_path.clone());
        host_a.send_hooks.physical_send = Some(Box::new(move |_t, _x| {
            sc.fetch_add(1, Ordering::SeqCst);
            ss.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(150));
            Ok(Some(11))
        }));

        let mut host_b = test_host(dstore_b, handle.clone(), cfg, cfg_path);
        host_b.send_hooks.physical_send = Some(Box::new(move |_t, _x| {
            Err("第二个实例不应进入物理发送".to_string())
        }));

        assert_send(&host_a);
        let t1 = thread::spawn(move || host_a.approve(d.id, None));

        assert!(wait_until(
            || send_started.load(Ordering::SeqCst),
            Duration::from_secs(2)
        ));
        let t0 = Instant::now();
        let err_b = host_b
            .approve(d.id, Some("并发改字不应发出".to_string()))
            .expect_err("并发第二次批准必须被拒绝");
        assert!(t0.elapsed() < Duration::from_secs(1), "并发拒绝应立即返回");
        assert_eq!(err_b.code, "internal");
        assert!(
            err_b.message.contains("正在审批发送中"),
            "实际错误: {err_b}"
        );
        assert_eq!(send_count.load(Ordering::SeqCst), 1);

        let reject_err = host_b.reject(d.id).expect_err("Approving 中不能拒绝");
        assert!(reject_err.message.contains("正在审批发送中"));

        let res_a = t1.join().unwrap();
        assert!(res_a.is_ok(), "第一次批准应成功: {res_a:?}");
        assert_eq!(res_a.unwrap()["text"], json!("好呀去拍照"));
        assert_eq!(send_count.load(Ordering::SeqCst), 1, "慢发送全程只执行一次");
        assert!(host_b.drafts.list_fresh().unwrap().is_empty());
        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn approve_failure_rolls_back_and_guards_allow_blank_and_missing() {
        let dir = TestDir::new("approve-fail");
        let cfg = BotConfig {
            targets: vec!["wxid_a".to_string()],
            allow: vec!["wxid_a".to_string()],
            ..Default::default()
        };
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mood_path = dir.join("bot-state.json");
        let mut sup = start_supervisor(
            cfg.clone(),
            &mood_path,
            noop_executor(),
            null_reply_port(),
            true,
            false,
        );
        let mut drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let d = push_sample_draft(&mut drafts, "wxid_a");

        let send_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&send_calls);
        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path.clone());
        host.send_hooks.physical_send = Some(Box::new(move |_t, _x| {
            sc.fetch_add(1, Ordering::SeqCst);
            Err("模拟网络断开，发送失败".to_string())
        }));

        let err = host.approve(d.id, None).expect_err("发送失败应返回 Err");
        assert_eq!(err.code, "internal");
        assert!(err.message.contains("断开"), "{err}");
        let on_disk = DraftStore::new(dir.join("bot-drafts.json"));
        let fresh = on_disk.list_fresh().unwrap();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].status, DraftStatus::Pending);
        assert!(fresh[0]
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("断开"));
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);

        let blank_err = host
            .approve(d.id, Some("   \n\t ".to_string()))
            .expect_err("空白改字必须拒绝");
        assert_eq!(blank_err.code, "bad_params");
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.drafts.get(d.id).map(|x| x.status),
            Some(DraftStatus::Pending)
        );

        host.send_hooks.guard = Some(Box::new(|| Err("模拟 profile 未验证".to_string())));
        let g_err = host.approve(d.id, None).expect_err("护栏暂停必须拦截发送");
        assert_eq!(g_err.code, "send_paused");
        assert!(g_err.message.contains("已暂停真发"), "{}", g_err.message);
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.drafts.get(d.id).map(|x| x.status),
            Some(DraftStatus::Pending)
        );
        host.send_hooks.guard = None;

        for content in [
            "targets = [\"wxid_a\"]\nallow = []\n".to_string(),
            "targets = [\"wxid_a\"]\nallow = [\"wxid_other\"]\n".to_string(),
            "not valid toml = [".to_string(),
        ] {
            std::fs::write(&cfg_path, content).unwrap();
            let a_err = host.approve(d.id, None).expect_err("白名单拒绝必须拦截");
            assert_eq!(a_err.code, "not_allowed", "实际: {a_err:?}");
            assert_eq!(send_calls.load(Ordering::SeqCst), 1);
        }
        std::fs::remove_file(&cfg_path).unwrap();
        let missing_err = host.approve(d.id, None).expect_err("配置不可读必须拒绝");
        assert!(missing_err.message.contains("白名单为空或配置不可读"));
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);

        write_cfg_file(&dir, &["*"], true);
        host.send_hooks.physical_send = Some(Box::new(|_t, text| {
            assert_eq!(text, "重试成功文本");
            Ok(None)
        }));
        let ok_v = host
            .approve(d.id, Some("重试成功文本".to_string()))
            .unwrap();
        assert_eq!(ok_v["seq"], Value::Null, "seq 为 None 时序列化为 null");
        assert_eq!(ok_v["remaining"], json!(0));

        let nf = host.approve(999_999, None).expect_err("不存在 id 必须报错");
        assert!(nf.message.contains("不存在"));
        let nf_rej = host.reject(999_999).expect_err("拒绝不存在 id 必须报错");
        assert!(nf_rej.message.contains("不存在"));
        assert!(host.drafts.list_fresh().unwrap().is_empty());

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn approve_segmented_draft_sends_first_sync_and_schedules_rest_nonblocking() {
        let dir = TestDir::new("approve-seg");
        let mut cfg = llm_cfg("wxid_a");
        cfg.segmented_reply.enable = true;
        cfg.segmented_reply.interval_ms_min = 300;
        cfg.segmented_reply.interval_ms_max = 300;
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mut raw_toml = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        raw_toml.push_str(
            "\n[segmented_reply]\nenable = true\ninterval_ms_min = 300\ninterval_ms_max = 300\n",
        );
        std::fs::write(&cfg_path, raw_toml).expect("写测试配置");

        let rest_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rt = Arc::clone(&rest_texts);
        let reply_port: Arc<dyn ReplyPort> = Arc::new(move |req: DeliverRequest| {
            rt.lock().unwrap().push(req.text.clone());
            Ok(DeliverReceipt {
                seq: Some(7788),
                draft_id: None,
            })
        });
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            reply_port,
            true,
            true,
        );

        let mut drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let d = drafts
            .push_rich(NewDraft {
                target: "wxid_a".to_string(),
                table: "Msg_test".to_string(),
                incoming_text: "周末去拍照吗".to_string(),
                reply: "第一段文案\n第二段文案\n第三段文案".to_string(),
                segments: vec![
                    "第一段文案".to_string(),
                    "第二段文案".to_string(),
                    "第三段文案".to_string(),
                ],
                source: "llm".to_string(),
                llm_ms: Some(25),
                msg_key: Some("message_0.db|Msg_test|1".to_string()),
                source_conversation: Some("wxid_a".to_string()),
                account_id: Some("acc_self".to_string()),
                speaker_id: None,
                speaker_name: Some("阿哲".to_string()),
                trigger_texts: vec!["周末去拍照吗".to_string()],
            })
            .unwrap();

        let first_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ft = Arc::clone(&first_texts);
        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path);
        host.send_hooks.physical_send = Some(Box::new(move |_target, text| {
            ft.lock().unwrap().push(text.to_string());
            Ok(Some(4242))
        }));

        let started = std::time::Instant::now();
        let v = host.approve(d.id, None).expect("分段草稿批准应成功");
        let elapsed = started.elapsed();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["text"], json!("第一段文案\n第二段文案\n第三段文案"));
        assert!(
            elapsed < Duration::from_millis(200),
            "approve 绝不能为后续气泡在主循环 sleep 打字间隔（实际耗时 {elapsed:?}）"
        );
        assert_eq!(
            first_texts.lock().unwrap().as_slice(),
            &["第一段文案".to_string()],
            "主线程只同步发第一个气泡"
        );

        // 后续两个气泡由监督器按 ~300ms 打字间隔依次经 reply_port 发出
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while rest_texts.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            rest_texts.lock().unwrap().as_slice(),
            &["第二段文案".to_string(), "第三段文案".to_string()],
            "后续气泡必须完整且按顺序经监督器投递"
        );
        let _ = sup.shutdown(Duration::from_secs(3));
    }

    #[test]
    fn reject_checked_and_startup_orphan_recovery_once() {
        let dir = TestDir::new("reject-orphan");
        let cfg = BotConfig::default();
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            null_reply_port(),
            true,
            false,
        );
        let mut drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let d1 = push_sample_draft(&mut drafts, "wxid_a");
        let d2 = push_sample_draft(&mut drafts, "wxid_b");

        let mut writer_a = DraftStore::new(dir.join("bot-drafts.json"));
        let claimed = writer_a.claim_for_approve(d2.id).unwrap();
        assert_eq!(claimed.status, DraftStatus::Approving);

        let recovered = drafts.recover_orphaned_claims().unwrap();
        assert_eq!(recovered, 1);
        assert_eq!(
            drafts.recover_orphaned_claims().unwrap(),
            0,
            "第二次恢复幂等返回 0"
        );
        let d2_after = drafts.get(d2.id).unwrap();
        assert_eq!(d2_after.status, DraftStatus::Pending);
        assert_eq!(
            ORPHAN_CLAIM_WARNING,
            d2_after.last_error.as_deref().unwrap()
        );

        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path);
        let v = host.reject(d1.id).expect("正常 Pending 草稿可拒绝");
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["id"], json!(d1.id));
        assert_eq!(v["rejected"], json!(true));
        assert_eq!(v["remaining"], json!(1));

        host.drafts.claim_for_approve(d2.id).unwrap();
        let r_err = host.reject(d2.id).expect_err("Approving 拒绝报错");
        assert!(r_err.message.contains("正在审批发送中"));
        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn newer_incoming_and_stale_pure_rules_and_single_read_per_conversation() {
        let d = bare_draft(1, "wxid_a", 1_000, Some("message_3.db|Msg_abc|10"));
        let rows = vec![
            row("message_3.db", "11", 1_000, true),
            row("message_3.db", "9", 999, false),
            row("message_3.db", "10", 1_000, false),
            row("message_3.db", "11", 1_000, false),
            row("message_1.db", "99", 1_001, false),
            row("message_1.db", "50", 1_000, false),
            row("message_3.db", "5", 1_002, false),
        ];
        assert_eq!(newer_incoming_from_rows(&d, &rows), 3);

        let legacy = bare_draft(2, "wxid_a", 1_000, None);
        assert_eq!(newer_incoming_from_rows(&legacy, &rows), 2);

        assert!(!compute_stale(2, 599));
        assert!(compute_stale(3, 0), "新消息 >= 3 条即提示 stale");
        assert!(compute_stale(0, 600), "草稿年龄 >= 600 秒即提示 stale");

        let dir = TestDir::new("drafts-fresh");
        let cfg = BotConfig {
            draft_mode: true,
            ..Default::default()
        };
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            null_reply_port(),
            true,
            false,
        );
        let mut drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let now_secs = unix_now_secs();
        let mut d_a = push_sample_draft(&mut drafts, "wxid_a");
        let mut d_b = push_sample_draft(&mut drafts, "wxid_a");
        d_a.created_at = now_secs;
        d_a.msg_key = None;
        d_b.created_at = now_secs;
        d_b.msg_key = None;
        let mut map = Map::new();
        map.insert("next_id".into(), json!(d_b.id + 1));
        map.insert("drafts".into(), json!(vec![d_a.clone(), d_b.clone()]));
        std::fs::write(
            dir.join("bot-drafts.json"),
            serde_json::to_vec(&Value::Object(map)).unwrap(),
        )
        .unwrap();

        let read_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&read_calls);
        let newer_rows = vec![
            row("message_0.db", "101", now_secs as i64 + 10, false),
            row("message_0.db", "102", now_secs as i64 + 11, false),
            row("message_0.db", "103", now_secs as i64 + 12, false),
            row("message_0.db", "104", now_secs as i64 + 13, true),
        ];
        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path);
        host.history_reader = Box::new(move |_svc, conv, limit| {
            assert_eq!(conv, "wxid_a");
            assert_eq!(limit, 100);
            rc.fetch_add(1, Ordering::SeqCst);
            Ok(newer_rows.clone())
        });

        let v = host.drafts_json().unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["draft_mode"], json!(true));
        assert_eq!(v["count"], json!(2));
        assert_eq!(v["drafts"][0]["newer_incoming_count"], json!(3));
        assert_eq!(v["drafts"][0]["stale"], json!(true));
        assert_eq!(v["drafts"][0]["status"], json!("pending"));
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            1,
            "同一源会话最多读一次历史"
        );

        host.history_reader = Box::new(|_svc, _conv, _limit| Err("库不可读".to_string()));
        let v2 = host.drafts_json().unwrap();
        assert_eq!(v2["drafts"][0]["newer_incoming_count"], json!(0));
        assert_eq!(v2["drafts"][0]["stale"], json!(false));
        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn execute_delivery_modes_and_handle_reply_job_always_receipt() {
        let dir = TestDir::new("deliver-modes");
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], false);
        let cfg = BotConfig {
            allow: vec!["wxid_a".to_string()],
            ..Default::default()
        };
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            null_reply_port(),
            true,
            true,
        );
        let drafts = DraftStore::new(dir.join("bot-drafts.json"));
        let mut host = test_host(drafts, sup.handle(), cfg, cfg_path);

        let send_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&send_calls);
        host.send_hooks.physical_send = Some(Box::new(move |target, text| {
            assert_eq!(target, "wxid_a");
            assert_eq!(text, "原文不二次清洗【】");
            sc.fetch_add(1, Ordering::SeqCst);
            Ok(Some(555))
        }));

        let r_live = host.execute_delivery(make_deliver_req(
            CandidateMode::Live,
            "wxid_a",
            "原文不二次清洗【】",
        ));
        assert_eq!(
            r_live.unwrap(),
            DeliverReceipt {
                seq: Some(555),
                draft_id: None
            }
        );
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);

        let r_draft = host
            .execute_delivery(make_deliver_req(
                CandidateMode::Draft,
                "wxid_a",
                "原文不二次清洗【】",
            ))
            .unwrap();
        let draft_id = r_draft.draft_id.expect("Draft 回执带 draft_id");
        assert_eq!(r_draft.seq, None);
        assert_eq!(send_calls.load(Ordering::SeqCst), 1, "Draft 绝不走真发");
        let saved = host.drafts.get(draft_id).unwrap();
        assert_eq!(saved.target, "wxid_a");
        assert_eq!(saved.table, "Msg_src");
        assert_eq!(saved.reply, "原文不二次清洗【】");
        assert_eq!(saved.incoming_text, "触发原文");
        assert_eq!(saved.msg_key.as_deref(), Some("message_1.db|Msg_src|42"));
        assert_eq!(saved.source_conversation.as_deref(), Some("wxid_src"));
        assert_eq!(saved.account_id.as_deref(), Some("acc_self"));
        assert_eq!(saved.speaker_name.as_deref(), Some("发言人小林"));
        assert_eq!(saved.trigger_texts, vec!["触发原文", "补充一句"]);
        assert_eq!(saved.llm_ms, Some(88));

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        host.handle_reply_job(ReplyJob {
            request: make_deliver_req(CandidateMode::DryRun, "wxid_a", "dry 文本"),
            reply: reply_tx,
        });
        let got = reply_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("DryRun 必须回执不能卡死会话")
            .expect("DryRun 回执为 Ok");
        assert_eq!(got, DeliverReceipt::default());
        assert_eq!(send_calls.load(Ordering::SeqCst), 1, "DryRun 绝不真发");
        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn status_shape_matches_engine_contract_running_and_stopped() {
        let dir = TestDir::new("status-shape");
        let cfg = BotConfig {
            targets: vec!["wxid_a".to_string(), "wxid_unresolved".to_string()],
            allow: vec!["*".to_string()],
            draft_mode: true,
            human_takeover_secs: 120,
            ..Default::default()
        };
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], true);
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            null_reply_port(),
            false,
            true,
        );
        let mut host = test_host(
            DraftStore::new(dir.join("bot-drafts.json")),
            sup.handle(),
            cfg,
            cfg_path,
        );
        host.watched_targets = vec!["wxid_a".to_string()];
        host.watch_alive = Arc::new(AtomicBool::new(true));
        host.unresolved_tables = vec!["wxid_unresolved".to_string()];
        host.last_event_at = Some(1_700_000_000_123);

        let v_stop = host.status_json();
        assert_eq!(v_stop["ok"], json!(true));
        assert_eq!(v_stop["running"], json!(false));
        assert_eq!(v_stop["live"], json!(true), "停止时 live 反映真实开关");
        assert_eq!(v_stop["llm_enabled"], Value::Null);
        assert_eq!(v_stop["llm_disabled_reason"], Value::Null);
        assert_eq!(v_stop["context"], Value::Null);
        assert_eq!(v_stop["draft_mode"], json!(true));
        assert!(v_stop["takeovers"].is_array());
        assert!(v_stop["muted_targets"].is_array());
        for k in [
            "watching",
            "subscribed_targets",
            "covered_targets",
            "unresolved_tables",
            "last_event_at",
        ] {
            assert!(v_stop["source"].get(k).is_some(), "source 缺键 {k}");
        }
        assert_eq!(v_stop["source"]["watching"], json!(false));
        assert_eq!(v_stop["source"]["covered_targets"], json!(["wxid_a"]));
        assert_eq!(
            v_stop["source"]["unresolved_tables"],
            json!(["wxid_unresolved"])
        );

        let handle = sup.handle();
        handle.set_running(true, Some(false)).unwrap();
        let msg = WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_a".into(),
            local_id: "self-1".into(),
            sender_id: "1".into(),
            is_self: true,
            local_type: 1,
            create_time: unix_now_secs() as i64,
            kind: "text".into(),
            text: "我自己手动发一句".into(),
            group_sender: None,
            sender_name: None,
            at_users: Vec::new(),
            own_wxid: Some("acc_self".into()),
            sender_wxid: Some("wxid_a".into()),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        };
        handle
            .incoming(InboundItem {
                session_key: SessionKey::new("acc_self", "wxid_a"),
                msg,
                is_group: false,
            })
            .unwrap();
        assert!(wait_until(
            || !handle.snapshot().takeovers.is_empty(),
            Duration::from_secs(2)
        ));
        handle.set_muted("wxid_a", true).unwrap();

        let v_run = host.status_json();
        assert_eq!(v_run["running"], json!(true));
        assert_eq!(v_run["live"], json!(false));
        assert!(v_run["llm_enabled"].is_boolean());
        assert!(v_run["llm_disabled_reason"].is_null() || v_run["llm_disabled_reason"].is_string());
        assert_eq!(v_run["muted_targets"], json!(["wxid_a"]));
        let to = v_run["takeovers"].as_array().unwrap();
        assert_eq!(to.len(), 1);
        assert_eq!(to[0]["target"], json!("wxid_a"));
        assert!(to[0]["remaining_secs"].is_u64());
        assert_eq!(
            v_run["source"]["last_event_at"],
            json!(1_700_000_000_123_i64)
        );
        for k in [
            "ok",
            "running",
            "live",
            "received",
            "sent",
            "drafted",
            "dry_runs",
            "skipped",
            "failed",
            "drafts_pending",
            "draft_mode",
            "llm_enabled",
            "llm_disabled_reason",
            "context",
            "muted_targets",
            "takeovers",
            "source",
        ] {
            assert!(v_run.get(k).is_some(), "status 缺字段 {k}");
        }

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn control_handler_channel_disconnect_and_timeout_and_shutdown_paths() {
        // 1) 真实 HostCmd::run_on_main 经 channel 在主循环线程执行并回包；cmd_tx 全 drop 后线程干净退出。
        let dir = TestDir::new("handler-roundtrip");
        let cfg = BotConfig::default();
        let cfg_path = write_cfg_file(&dir, &["wxid_a"], false);
        let mut sup = start_supervisor(
            cfg.clone(),
            &dir.join("bot-state.json"),
            noop_executor(),
            null_reply_port(),
            true,
            false,
        );
        let host = test_host(
            DraftStore::new(dir.join("bot-drafts.json")),
            sup.handle(),
            cfg,
            cfg_path,
        );
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostCmd>();
        let worker = thread::spawn(move || {
            let mut host = host;
            let mut n = 0usize;
            while let Ok(cmd) = cmd_rx.recv() {
                cmd.run_on_main(&mut host);
                n += 1;
            }
            n
        });
        let sd = Arc::new(AtomicBool::new(false));
        let handler = StandaloneControlHandler::new(cmd_tx, sd, "通道测试");
        assert_eq!(handler.status().unwrap()["running"], json!(true));
        assert_eq!(handler.drafts().unwrap()["count"], json!(0));
        assert!(handler
            .approve(42, None)
            .expect_err("不存在草稿 approve 返回 Err")
            .message
            .contains("不存在"));
        assert!(handler
            .reject(42)
            .expect_err("不存在草稿 reject 返回 Err")
            .message
            .contains("不存在"));
        assert_eq!(
            handler.approve(1, Some("  ".to_string())).unwrap_err().code,
            "bad_params"
        );
        drop(handler);
        assert_eq!(
            worker.join().unwrap(),
            4,
            "恰好处理 4 条进入主循环的命令后随 channel 关闭退出"
        );
        assert!(sup.shutdown(Duration::from_secs(3)));

        // receiver 已 drop -> handler 立即报「主循环已退出」。
        let (tx_exit, rx_exit) = mpsc::channel::<HostCmd>();
        drop(rx_exit);
        let h_exit =
            StandaloneControlHandler::new(tx_exit, Arc::new(AtomicBool::new(false)), "退出测试");
        let exit_err = h_exit.status().expect_err("receiver drop 后应立即报错");
        assert!(exit_err.message.contains("主循环已退出"), "{exit_err}");

        // 2) receiver 存活但无人消费 -> Timeout 分支。
        let (cmd_tx2, _cmd_rx2) = mpsc::channel::<HostCmd>();
        let h2 =
            StandaloneControlHandler::new(cmd_tx2, Arc::new(AtomicBool::new(false)), "超时测试");
        let t_err = h2
            .request(Duration::from_millis(50), |reply| HostCmd::Status { reply })
            .expect_err("无人处理超时分支");
        assert_eq!(t_err.code, "internal");
        assert!(t_err.message.contains("超时"), "{}", t_err.message);

        // 3) 主循环取走命令后随停机 drop（不发送 reply）-> Disconnected 分支立即返回中文错误。
        //    用全新 channel 避免第 2 步超时残留的那条旧命令干扰。
        let (cmd_tx_d, cmd_rx_d) = mpsc::channel::<HostCmd>();
        let h_d = Arc::new(StandaloneControlHandler::new(
            cmd_tx_d,
            Arc::new(AtomicBool::new(false)),
            "断连测试",
        ));
        let h_d_clone = Arc::clone(&h_d);
        let t_disc = thread::spawn(move || h_d_clone.drafts());
        let queued = cmd_rx_d.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(queued);
        let disc_err = t_disc
            .join()
            .unwrap()
            .expect_err("drop 命令后应 Disconnected");
        assert_eq!(disc_err.code, "internal");
        assert!(disc_err.message.contains("已停止处理请求"), "{disc_err}");

        // 4) 停机标志置位 -> 立即返回 not_running 且绝不进 channel。
        let (cmd_tx3, cmd_rx3) = mpsc::channel::<HostCmd>();
        let sd3 = Arc::new(AtomicBool::new(true));
        let h3 = StandaloneControlHandler::new(cmd_tx3, sd3, "停机标志测试");
        let sd_err = h3.status().expect_err("停机中 status 拒绝");
        assert_eq!(sd_err.code, "not_running");
        assert!(sd_err.message.contains("正在停止"));
        let sd_app = h3.approve(1, None).expect_err("停机中 approve 拒绝");
        assert_eq!(sd_app.code, "not_running");
        let sd_rej = h3.reject(1).expect_err("停机中 reject 拒绝");
        assert_eq!(sd_rej.code, "not_running");
        let sd_drafts = h3.drafts().expect_err("停机中 drafts 拒绝");
        assert_eq!(sd_drafts.code, "not_running");
        assert!(
            cmd_rx3.try_recv().is_err(),
            "停机中绝不往主循环 channel 塞命令"
        );
    }

    #[test]
    fn wxerror_maps_to_engine_control_error_codes_and_retry_after() {
        use wxlink_core::error::WxError;
        let rl: LiveSendError = WxError::RateLimited {
            reason: "min_interval".into(),
            message: "距上条消息仅 500 毫秒".into(),
            retry_after_ms: 1500,
        }
        .into();
        let rl_str = rl.to_string();
        assert!(rl_str.contains("限流") && rl_str.contains("1500ms"));
        let rl_ce: BotControlError = rl.into_control_error();
        assert_eq!(rl_ce.code, "rate_limited");
        assert_eq!(rl_ce.retry_after_ms, Some(1500));

        let rl_zero: LiveSendError = WxError::RateLimited {
            reason: "quiet_hours".into(),
            message: "静音时段".into(),
            retry_after_ms: 0,
        }
        .into();
        assert_eq!(rl_zero.retry_after_ms, None);
        assert_eq!(rl_zero.to_string(), "发送被限流，请稍后再试：静音时段");

        let cases = [
            (
                WxError::NotAllowed {
                    target: "wxid_x".into(),
                    allow: vec![],
                },
                "not_allowed",
            ),
            (
                WxError::SendPaused {
                    reason: "r".into(),
                    guidance: "g".into(),
                },
                "send_paused",
            ),
            (WxError::NotRunning, "not_running"),
            (WxError::NotResponding { pid: 123 }, "not_responding"),
            (WxError::Database("合成".into()), "internal"),
        ];
        for (wx_err, expected_code) in cases {
            let le = LiveSendError::from(wx_err);
            assert_eq!(le.code, expected_code);
            let ce = le.into_control_error();
            assert_eq!(ce.code, expected_code);
            assert_eq!(ce.retry_after_ms, None);
            assert!(!ce.message.is_empty());
        }
    }

    #[test]
    fn context_stats_json_includes_all_engine_fields() {
        let c = ContextPlanStats {
            tokens: 750,
            budget: 1_000,
            output_reserve: 100,
            history_total: 30,
            history_full: 10,
            history_compressed: 5,
            history_folded: 15,
            history_truncated: 2,
            memories_trimmed: 0,
            persona_overflow: false,
        };
        let v = context_stats_json(&c);
        assert_eq!(v["tokens"], json!(750));
        assert_eq!(v["budget"], json!(1_000));
        assert_eq!(v["percent"], json!(75));
        assert_eq!(v["output_reserve"], json!(100));
        assert_eq!(v["compressed"], json!(true));
        assert_eq!(v["history_total"], json!(30));
        assert_eq!(v["history_full"], json!(10));
        assert_eq!(v["history_compressed"], json!(5));
        assert_eq!(v["history_folded"], json!(15));
        assert_eq!(v["history_truncated"], json!(2));
    }

    fn unique_pipe(tag: &str) -> String {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\wxlink-standalone-{tag}-{}-{n}",
            std::process::id()
        )
    }

    fn call_pipe(
        pipe: &str,
        id: u64,
        op: wxlink_ipc::Op,
        params: Value,
    ) -> Result<Value, wxlink_ipc::pipe::BotCallError> {
        let map: Map<String, Value> = params.as_object().cloned().unwrap_or_default();
        wxlink_ipc::pipe::call_once_labeled(
            pipe,
            "独立bot端到端测试",
            id,
            op,
            map,
            2_000,
            Some(Duration::from_secs(10)),
            None,
        )
    }

    #[cfg(windows)]
    #[test]
    fn e2e_named_pipe_full_supervisor_and_control_closed_loop() {
        use wxlink_ipc::Op;

        let dir = TestDir::new("e2e-pipe");
        let mut cfg = llm_cfg("wxid_e2e");
        cfg.draft_mode = true;
        let cfg_path = dir.join("bot-config.toml");
        std::fs::write(
            &cfg_path,
            "targets = [\"wxid_e2e\"]\nallow = [\"wxid_e2e\"]\ndraft_mode = true\n[llm]\nenabled = true\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"fake-test-key\"\nmodel = \"fake-model\"\nsystem_prompt = \"测试人设\"\n",
        )
        .unwrap();

        let base_pipe = unique_pipe("e2e-base");
        // 用生产派生函数从测试基础管道派生 -bot 端点名，绝不绑定生产 bot_pipe_name()。
        let pipe_name = wxlink_ipc::pipe::bot_pipe_name_for(Some(&base_pipe));
        assert_eq!(pipe_name, format!("{base_pipe}-bot"));
        assert_ne!(pipe_name, wxlink_ipc::pipe::pipe_name());

        let mood_path = dir.join("bot-state.json");
        let drafts_path = dir.join("bot-drafts.json");
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(
            FnModelExecutor::new(|_req, _cancel| Ok(completion_resp("模型自动草稿回复")))
                .with_judge({
                    let jc = Arc::clone(&judge_calls);
                    move |_req, _cancel| {
                        jc.fetch_add(1, Ordering::SeqCst);
                        Ok(completion_resp(
                            r#"{"moodDelta":5,"dims":{"happy":1},"reason":"批准回复后心情好","memory_fact":"对方喜欢徒步旅行","nickname":"徒步君"}"#,
                        ))
                    }
                }),
        );
        let (bot_reply_tx, bot_reply_rx) = mpsc::channel::<ReplyJob>();
        let port = channel_reply_port(bot_reply_tx);
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let dc = Arc::clone(&decisions);
        let on_decision: Arc<dyn Fn(wxlink_assistant::session::SessionDecision) + Send + Sync> =
            Arc::new(move |d| {
                dc.lock().unwrap().push(d);
            });

        let mut sup = BotSupervisor::start(
            cfg.clone(),
            Arc::new(TestHistory),
            MoodStore::open(&mood_path),
            executor,
            port,
            on_decision,
            true,
            false,
        )
        .unwrap();
        let bot_handle = sup.handle();

        let drafts = DraftStore::new(drafts_path.clone());
        let mut host = test_host(drafts, bot_handle.clone(), cfg.clone(), cfg_path.clone());
        host.watched_targets = vec!["wxid_e2e".to_string()];
        host.watch_alive = Arc::new(AtomicBool::new(true));
        host.last_event_at = Some(unix_now_ms());
        host.history_reader = Box::new(|_svc, _conv, _limit| {
            Ok(vec![row(
                "message_0.db",
                "88888",
                unix_now_secs() as i64 + 30,
                false,
            )])
        });

        // 物理发送模式：0=成功 seq=888，1=限流失败，2=慢成功(120ms) 供并发双批准实证。
        let send_mode = Arc::new(Mutex::new(0u8));
        let sent_log: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sm = Arc::clone(&send_mode);
        let slog = Arc::clone(&sent_log);
        host.send_hooks.physical_send = Some(Box::new(move |t, x| {
            let mode = *sm.lock().unwrap();
            slog.lock().unwrap().push((t.to_string(), x.to_string()));
            match mode {
                0 => Ok(Some(888)),
                1 => Err("发送被限流：距上条消息仅 300ms，请稍后再试".to_string()),
                2 => {
                    thread::sleep(Duration::from_millis(120));
                    Ok(Some(889))
                }
                _ => Ok(Some(890)),
            }
        }));

        let (host_cmd_tx, host_cmd_rx) = mpsc::channel::<HostCmd>();
        let shutting_down = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::new(AtomicBool::new(false));
        let ls = Arc::clone(&loop_stop);

        // 后台模拟宿主主循环：真实驱动 bot_reply_rx（ReplyJob 回执）与 host_cmd_rx（HostCmd）。
        let main_loop_thread = thread::spawn(move || {
            let mut host = host;
            while !ls.load(Ordering::SeqCst) {
                for job in bot_reply_rx.try_iter().take(16) {
                    host.handle_reply_job(job);
                }
                for cmd in host_cmd_rx.try_iter().take(16) {
                    cmd.run_on_main(&mut host);
                }
                thread::sleep(Duration::from_millis(3));
            }
            // 模拟真实停机顺序：调用方已置 shutting_down；这里 drop receiver 使未处理命令与投递立即断开。
            drop(host_cmd_rx);
            drop(bot_reply_rx);
        });

        let handler = Arc::new(StandaloneControlHandler::new(
            host_cmd_tx,
            Arc::clone(&shutting_down),
            "e2e测试",
        ));
        let mut server =
            wxlink_bot::control_server::BotControlServer::start_on_pipe(&pipe_name, handler)
                .expect("测试专用管道服务端启动成功");

        let pong = call_pipe(&pipe_name, 1, Op::Ping, json!({})).unwrap();
        assert_eq!(pong["ok"], json!(true));
        let st0 = call_pipe(&pipe_name, 2, Op::BotStatus, json!({})).unwrap();
        assert_eq!(st0["ok"], json!(true));
        assert_eq!(st0["running"], json!(true));
        assert_eq!(st0["draft_mode"], json!(true));
        assert_eq!(st0["drafts_pending"], json!(0));

        let now_unix = unix_now_secs() as i64;
        let msg = WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_wxid_e2e".into(),
            local_id: "e2e-1".into(),
            sender_id: "3".into(),
            is_self: false,
            local_type: 1,
            create_time: now_unix,
            kind: "text".into(),
            text: "周末去徒步吗".into(),
            group_sender: None,
            sender_name: Some("阿哲".into()),
            at_users: Vec::new(),
            own_wxid: Some("acc_self".into()),
            sender_wxid: Some("wxid_e2e".into()),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        };
        bot_handle
            .post_event(SessionEvent::Incoming {
                item: InboundItem {
                    session_key: SessionKey::new("acc_self", "wxid_e2e"),
                    msg,
                    is_group: false,
                },
                now: Instant::now(),
                now_unix,
            })
            .unwrap();
        bot_handle
            .post_event(SessionEvent::Tick {
                now: Instant::now() + Duration::from_millis(1_600),
                now_unix: now_unix + 2,
            })
            .unwrap();

        assert!(wait_until(
            || bot_handle.snapshot().stats.drafted == 1,
            Duration::from_secs(4)
        ));

        let mut draft_id = 0u64;
        assert!(wait_until(
            || {
                let Ok(v) = call_pipe(&pipe_name, 3, Op::BotDrafts, json!({})) else {
                    return false;
                };
                if v["count"].as_u64() == Some(1) {
                    draft_id = v["drafts"][0]["id"].as_u64().unwrap_or(0);
                    return true;
                }
                false
            },
            Duration::from_secs(3)
        ));
        assert!(draft_id > 0);

        let dlist = call_pipe(&pipe_name, 4, Op::BotDrafts, json!({})).unwrap();
        let d0 = &dlist["drafts"][0];
        assert_eq!(d0["reply"], json!("模型自动草稿回复"));
        assert_eq!(d0["source"], json!("llm"));
        assert_eq!(d0["status"], json!("pending"));
        assert_eq!(d0["newer_incoming_count"], json!(1));
        assert_eq!(d0["stale"], json!(false));
        assert_eq!(d0["source_conversation"], json!("wxid_e2e"));
        assert!(decisions
            .lock()
            .unwrap()
            .iter()
            .any(|d| d.action == "drafted" && d.draft_id == Some(draft_id)));

        let app_v = call_pipe(
            &pipe_name,
            5,
            Op::BotApprove,
            json!({"draft_id": draft_id, "edited_text": "改字：周末一起去徒步"}),
        )
        .unwrap();
        assert_eq!(app_v["ok"], json!(true));
        assert_eq!(app_v["id"], json!(draft_id));
        assert_eq!(app_v["target"], json!("wxid_e2e"));
        assert_eq!(app_v["wxid"], json!("wxid_e2e"));
        assert_eq!(app_v["seq"], json!(888));
        assert_eq!(app_v["text"], json!("改字：周末一起去徒步"));
        assert_eq!(app_v["remaining"], json!(0));
        assert!(sent_log
            .lock()
            .unwrap()
            .contains(&("wxid_e2e".to_string(), "改字：周末一起去徒步".to_string())));
        assert_eq!(
            call_pipe(&pipe_name, 6, Op::BotDrafts, json!({})).unwrap()["count"],
            json!(0)
        );
        assert!(DraftStore::new(drafts_path.clone())
            .list_fresh()
            .unwrap()
            .is_empty());
        assert!(wait_until(
            || {
                judge_calls.load(Ordering::SeqCst) >= 1
                    && MoodStore::open(&mood_path)
                        .get("wxid_e2e")
                        .facts
                        .iter()
                        .any(|f| f.contains("徒步旅行"))
            },
            Duration::from_secs(3)
        ));

        let d_ext = DraftStore::new(drafts_path.clone())
            .push_rich(NewDraft {
                target: "wxid_e2e".to_string(),
                table: "Msg_wxid_e2e".to_string(),
                incoming_text: "外部触发".to_string(),
                reply: "外部草稿原文".to_string(),
                source: "fallback".to_string(),
                llm_ms: None,
                ..NewDraft::default()
            })
            .unwrap();
        let dlist2 = call_pipe(&pipe_name, 7, Op::BotDrafts, json!({})).unwrap();
        assert_eq!(dlist2["count"], json!(1));
        assert_eq!(dlist2["drafts"][0]["id"], json!(d_ext.id));

        let blank_e = call_pipe(
            &pipe_name,
            8,
            Op::BotApprove,
            json!({"draft_id": d_ext.id, "edited_text": "   "}),
        )
        .expect_err("空白 edited_text 必须 bad_params");
        assert_eq!(blank_e.remote.as_ref().unwrap().code, "bad_params");

        *send_mode.lock().unwrap() = 1;
        let rl_e = call_pipe(&pipe_name, 9, Op::BotApprove, json!({"draft_id": d_ext.id}))
            .expect_err("限流失败返回远端业务错误");
        let rl_info = rl_e.remote.as_ref().unwrap();
        assert_eq!(rl_info.code, "rate_limited", "实际错误: {rl_info:?}");
        let d_after_rl = call_pipe(&pipe_name, 10, Op::BotDrafts, json!({})).unwrap();
        assert_eq!(d_after_rl["count"], json!(1));
        assert_eq!(d_after_rl["drafts"][0]["status"], json!("pending"));
        assert!(d_after_rl["drafts"][0]["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("限流"));

        let before_concurrent = sent_log.lock().unwrap().len();
        *send_mode.lock().unwrap() = 2;
        let pipe_c1 = pipe_name.clone();
        let pipe_c2 = pipe_name.clone();
        let id_c = d_ext.id;
        let h1 = thread::spawn(move || {
            call_pipe(&pipe_c1, 101, Op::BotApprove, json!({"draft_id": id_c}))
        });
        let h2 = thread::spawn(move || {
            call_pipe(&pipe_c2, 102, Op::BotApprove, json!({"draft_id": id_c}))
        });
        let r1 = h1.join().unwrap();
        let r2 = h2.join().unwrap();
        let oks = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        assert_eq!(oks, 1, "并发两次批准必须恰好成功一次: {r1:?} / {r2:?}");
        assert_eq!(
            sent_log.lock().unwrap().len() - before_concurrent,
            1,
            "并发批准物理真发次数必须恰好为 1"
        );
        if let Ok(v) = r1.as_ref().or(r2.as_ref()) {
            assert_eq!(v["text"], json!("外部草稿原文"), "未改字时应发原 reply");
        }

        let d_rej = DraftStore::new(drafts_path.clone())
            .push_rich(NewDraft {
                target: "wxid_e2e".to_string(),
                reply: "将被拒绝".to_string(),
                ..NewDraft::default()
            })
            .unwrap();
        let rej_v =
            call_pipe(&pipe_name, 11, Op::BotReject, json!({"draft_id": d_rej.id})).unwrap();
        assert_eq!(rej_v["ok"], json!(true));
        assert_eq!(rej_v["id"], json!(d_rej.id));
        assert_eq!(rej_v["rejected"], json!(true));
        assert_eq!(rej_v["remaining"], json!(0));

        let bad_op = call_pipe(
            &pipe_name,
            12,
            Op::BotSet,
            json!({"running": true, "live": true}),
        )
        .expect_err("白名单外 Op 必须拒绝");
        assert_eq!(bad_op.remote.as_ref().unwrap().code, "bad_params");
        assert_eq!(
            call_pipe(&pipe_name, 13, Op::BotStatus, json!({})).unwrap()["running"],
            json!(true)
        );

        // 停机顺序演练：先置 shutting_down（此后 handler 立即拒绝新请求）→ 停 supervisor → stop 控制管道 → join 主循环线程。
        shutting_down.store(true, Ordering::SeqCst);
        assert!(call_pipe(&pipe_name, 14, Op::BotStatus, json!({})).is_err());
        assert!(sup.shutdown(Duration::from_secs(3)));
        server.stop();
        loop_stop.store(true, Ordering::SeqCst);
        main_loop_thread.join().expect("模拟主循环线程干净退出");
        drop(server);

        assert!(wxlink_ipc::pipe::connect_named(&pipe_name, 150).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn scoped_lease_exclusive_and_released_after_server_stop() {
        use wxlink_ipc::Op;

        let dir = TestDir::new("scoped-lease");
        let scope_tag = format!(
            "standalone-host-test-{}",
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        // BotRunnerLease 是 !Send（带 PhantomData<Rc<()>>），全程留在本测试线程栈上，最后释放。
        let lease = wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
            "standalone-test",
            &scope_tag,
            &dir.0,
        )
        .unwrap()
        .expect("首次应获取测试作用域租约");

        // Windows 命名互斥锁对同一线程可重入，互斥语义跨线程/跨进程生效；!Send 租约不跨线程移动，
        // 在另一个线程内获取并立即 drop，验证其它线程抢不到锁。
        let scope_c = scope_tag.clone();
        let dir_c = dir.0.clone();
        let second_acquired = thread::spawn(move || {
            wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
                "standalone-test",
                &scope_c,
                &dir_c,
            )
            .unwrap()
            .is_some()
        })
        .join()
        .unwrap();
        assert!(!second_acquired, "其它线程在租约持有期间必须抢不到锁");

        let pipe = unique_pipe("lease-pipe");
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostCmd>();
        let handler = Arc::new(StandaloneControlHandler::new(
            cmd_tx,
            Arc::new(AtomicBool::new(false)),
            "租约测试",
        ));
        let mut server =
            wxlink_bot::control_server::BotControlServer::start_on_pipe(&pipe, handler).unwrap();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sf = Arc::clone(&stop_flag);
        let worker = thread::spawn(move || {
            while !sf.load(Ordering::SeqCst) {
                if let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(10)) {
                    match cmd {
                        HostCmd::Status { reply } => {
                            let _ = reply.send(Ok(json!({"ok": true, "running": true})));
                        }
                        other => drop(other),
                    }
                }
            }
        });

        let st = call_pipe(&pipe, 1, Op::BotStatus, json!({})).unwrap();
        assert_eq!(st["ok"], json!(true));

        server.stop();
        stop_flag.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        drop(lease);
        let reacquired = wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
            "standalone-test",
            &scope_tag,
            &dir.0,
        )
        .unwrap();
        assert!(reacquired.is_some(), "释放租约后同作用域应立即能重新获取");
    }
    #[test]
    fn f04_remark_allow_matches_wxid_and_reverse_and_hot_disk_changes_apply_immediately() {
        let dir = TestDir::new("f04-remark-allow");
        let cfg_path = write_cfg_file(&dir, &["好友备注"], true);
        let cfg = BotConfig::load_host(&cfg_path).unwrap();
        let drafts = DraftStore::new(dir.join("drafts.json"));
        let mut sup = start_supervisor(
            llm_cfg("wxid_peer"),
            &dir.join("mood.json"),
            noop_executor(),
            null_reply_port(),
            true,
            true,
        );
        let handle = sup.handle();
        let mut host = test_host(drafts, handle, cfg, cfg_path.clone());

        host.send_hooks.guard = Some(Box::new(|| Ok(())));
        let sent_log = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sl = Arc::clone(&sent_log);
        host.send_hooks.physical_send = Some(Box::new(move |t, x| {
            sl.lock().unwrap().push((t.to_string(), x.to_string()));
            Ok(Some(7))
        }));
        host.send_hooks.expand_allow = Some(Box::new(|raw| {
            let mut out = raw.to_vec();
            for a in raw {
                if a.trim() == "好友备注" && !out.iter().any(|x| x == "wxid_peer") {
                    out.push("wxid_peer".to_string());
                }
            }
            out
        }));

        // 1) allow 写备注，传 wxid：通过展开后的 username 命中。
        assert_eq!(host.execute_live_send("wxid_peer", "第一条").unwrap(), Some(7));
        // 2) allow 写备注，传备注本身：同样命中。
        assert_eq!(host.execute_live_send("好友备注", "第二条").unwrap(), Some(7));
        assert_eq!(sent_log.lock().unwrap().len(), 2);

        // 3) 热改磁盘 allow 为其它人（不重启）：旧目标立即被拒且不进物理发送。
        std::fs::write(&cfg_path, "targets = [\"wxid_a\"]\nallow = [\"其它人\"]\n").unwrap();
        let err = host.execute_live_send("wxid_peer", "第三条").unwrap_err();
        assert_eq!(err.code, "not_allowed");
        assert_eq!(sent_log.lock().unwrap().len(), 2);

        // 4) allow 改为 wxid 而传备注：通过 resolve_target_wxid 钩子解析到同一 wxid 也放行。
        std::fs::write(&cfg_path, "targets = [\"wxid_a\"]\nallow = [\"wxid_peer\"]\n").unwrap();
        host.send_hooks.resolve_target_wxid = Some(Box::new(|t| {
            (t == "好友备注").then(|| "wxid_peer".to_string())
        }));
        assert_eq!(host.execute_live_send("好友备注", "第四条").unwrap(), Some(7));

        // 5) allow 清空立即 fail-closed。
        std::fs::write(&cfg_path, "targets = []\nallow = []\n").unwrap();
        assert_eq!(host.execute_live_send("wxid_peer", "第五条").unwrap_err().code, "not_allowed");
        drop(host);
        let _ = sup.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn f04_resident_prewarm_only_after_gates_and_only_once_per_host() {
        let dir = TestDir::new("f04-prewarm");
        let cfg_path = write_cfg_file(&dir, &["wxid_peer"], false);
        let cfg = BotConfig::load_host(&cfg_path).unwrap();
        let drafts = DraftStore::new(dir.join("drafts.json"));
        let mut sup = start_supervisor(
            llm_cfg("wxid_peer"),
            &dir.join("mood.json"),
            noop_executor(),
            null_reply_port(),
            true,
            true,
        );
        let handle = sup.handle();
        let mut host = test_host(drafts, handle, cfg, cfg_path);

        let physical_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&physical_calls);
        host.send_hooks.physical_send = Some(Box::new(move |_t, _x| {
            pc.fetch_add(1, Ordering::SeqCst);
            Ok(Some(1))
        }));

        // 白名单拒绝：既不预热也不发。
        let e1 = host.execute_live_send("wxid_stranger", "hi").unwrap_err();
        assert_eq!(e1.code, "not_allowed");
        assert_eq!(host.send_hooks.prewarm_calls, 0);
        assert_eq!(physical_calls.load(Ordering::SeqCst), 0);

        // 护栏拒绝：同样不预热。
        host.send_hooks.guard = Some(Box::new(|| Err("模拟版本护栏暂停".to_string())));
        let e2 = host.execute_live_send("wxid_peer", "hi").unwrap_err();
        assert_eq!(e2.code, "send_paused");
        assert_eq!(host.send_hooks.prewarm_calls, 0);
        assert_eq!(physical_calls.load(Ordering::SeqCst), 0);

        // 护栏恢复 + 白名单通过：多气泡只预热一次，每条都发到物理层。
        host.send_hooks.guard = Some(Box::new(|| Ok(())));
        assert!(host.execute_live_send("wxid_peer", "气泡1").is_ok());
        assert!(host.execute_live_send("wxid_peer", "气泡2").is_ok());
        assert!(host.execute_live_send("wxid_peer", "气泡3").is_ok());
        assert_eq!(host.send_hooks.prewarm_calls, 1, "多气泡回复不得重复预热常驻泵");
        assert_eq!(physical_calls.load(Ordering::SeqCst), 3);
        // 单测 Drop 不碰真实全局常驻文件。
        host.release_resident();
        drop(host);
        let _ = sup.shutdown(Duration::from_secs(2));
    }
