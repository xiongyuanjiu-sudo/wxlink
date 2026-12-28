    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Condvar;

    use wxlink_ai::llm::ChatMessage;
    use wxlink_ai::model::{LlmError, TokenUsage};
    use wxlink_assistant::mood_store::MoodStore;
    use wxlink_assistant::LlmSettings;
    use wxlink_message::{MessageRow, WatchedMessage};

    use super::*;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TestPaths {
        root: PathBuf,
        mood_file: PathBuf,
    }

    impl TestPaths {
        fn new(tag: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "wxlink-supervisor-{tag}-{}-{seq}",
                std::process::id()
            ));
            let mood_file = root.join("bot-state.json");
            Self { root, mood_file }
        }

        fn mood_store(&self) -> MoodStore {
            MoodStore::open(&self.mood_file)
        }
    }

    impl Drop for TestPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.mood_file.with_extension("json.tmp"));
            let _ = std::fs::remove_file(&self.mood_file);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    struct FakeHistory;

    impl HistorySource for FakeHistory {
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

    struct Latch {
        state: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Self {
            Self {
                state: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        fn release(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
            self.cv.notify_all();
        }

        fn wait_timeout(&self, dur: Duration) -> bool {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if *g {
                return true;
            }
            let (g, _) = self
                .cv
                .wait_timeout_while(g, dur, |released| !*released)
                .unwrap_or_else(|e| e.into_inner());
            *g
        }
    }

    fn make_req() -> CompletionRequest {
        CompletionRequest {
            model: "test-model".to_string(),
            messages: vec![ChatMessage::user("你好")],
            max_tokens: 64,
            temperature: None,
            stream: false,
            json_mode: false,
            include_usage: false,
            strip_images_on_reject: false,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p: None,
            presence_penalty: None,
            timeout_total: Duration::from_secs(5),
        }
    }

    fn make_resp(text: &str) -> CompletionResponse {
        CompletionResponse {
            text: text.to_string(),
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage::default()),
            elapsed_ms: 1,
            chunks: 1,
        }
    }

    fn make_decision(action: &str, text: &str) -> SessionDecision {
        SessionDecision {
            action: action.to_string(),
            source: "llm".to_string(),
            target: Some("wxid_a".to_string()),
            table: "wxid_a".to_string(),
            text: text.to_string(),
            reply: Some(text.to_string()),
            reason: None,
            llm_ms: Some(1),
            seq: None,
            msg_key: None,
            trigger_keys: Vec::new(),
            job_id: None,
            draft_id: None,
            context: None,
            failure: None,
            agent_steps: None,
            tools_used: Vec::new(),
        }
    }

    fn make_core(
        executor: Arc<dyn ModelExecutor>,
        port: Arc<dyn ReplyPort>,
        on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync>,
    ) -> (SupervisorCore, mpsc::Receiver<SupervisorCmd>, TestPaths) {
        let tp = TestPaths::new("core");
        let (worker_tx, worker_rx) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::default()));
        let core = SupervisorCore {
            manager: SessionManager::new(
                BotConfig::default(),
                Arc::new(FakeHistory),
                tp.mood_store(),
                true,
                true,
            ),
            model_executor: executor,
            reply_port: port,
            on_decision,
            worker_tx,
            snapshot,
            stopping: false,
            pending_llm: VecDeque::new(),
            in_flight_cancels: HashMap::new(),
            active_llm_jobs: HashSet::new(),
            in_flight_deliveries: HashSet::new(),
            recent_decisions: VecDeque::new(),
            decisions_dirty: false,
            session_overrides_path: None,
            overrides_revision_seen: 0,
        };
        (core, worker_rx, tp)
    }

    fn drain_worker_events(core: &mut SupervisorCore, rx: &mpsc::Receiver<SupervisorCmd>) {
        while let Ok(cmd) = rx.try_recv() {
            if let SupervisorCmd::Event(ev) = cmd {
                core.handle_event(*ev);
            }
        }
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    #[test]
    fn closure_adapters_dispatch_chat_judge_and_circuit() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&chat_calls);
        let j1 = Arc::clone(&judge_calls);
        let exec = FnModelExecutor::new(move |_req, cancel| {
            c1.fetch_add(1, AtomicOrdering::Relaxed);
            assert!(!cancel.is_cancelled());
            Ok(make_resp("chat"))
        })
        .with_judge(move |_req, _cancel| {
            j1.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(make_resp("judge"))
        })
        .with_circuit(|| Some("测试熔断".to_string()));

        assert_eq!(
            exec.execute_chat(make_req(), CancelFlag::new())
                .unwrap()
                .text,
            "chat"
        );
        assert_eq!(
            exec.execute_judge(make_req(), CancelFlag::new())
                .unwrap()
                .text,
            "judge"
        );
        assert_eq!(exec.circuit_reason().as_deref(), Some("测试熔断"));
        assert_eq!(chat_calls.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(judge_calls.load(AtomicOrdering::Relaxed), 1);

        // 默认 execute_judge 委托 execute_chat；纯闭包也能直接当 ModelExecutor 用。
        let default_judge = FnModelExecutor::new(|_r, _c| Ok(make_resp("shared")));
        assert_eq!(
            default_judge
                .execute_judge(make_req(), CancelFlag::new())
                .unwrap()
                .text,
            "shared"
        );
        assert!(default_judge.circuit_reason().is_none());

        let bare: Arc<dyn ModelExecutor> =
            Arc::new(|_r: CompletionRequest, _c: CancelFlag| Ok(make_resp("bare")));
        assert_eq!(
            bare.execute_judge(make_req(), CancelFlag::new())
                .unwrap()
                .text,
            "bare"
        );
    }

    #[test]
    fn llm_runner_executor_maps_errors_and_circuit() {
        struct AuthModel;
        impl wxlink_ai::model::ChatModel for AuthModel {
            fn complete(
                &self,
                _req: &CompletionRequest,
                _cancel: CancelFlag,
            ) -> Result<CompletionResponse, LlmError> {
                Err(LlmError::Auth)
            }
        }

        let tp = TestPaths::new("runner");
        let quota_file = tp.root.join("quota.json");
        let runner = Arc::new(
            LlmRunner::new(
                Arc::new(AuthModel),
                wxlink_assistant::llm_bridge::LlmSettings {
                    enabled: true,
                    base_url: "http://127.0.0.1:9/v1".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    system_prompt: "p".into(),
                    max_tokens: 16,
                    temperature: 0.1,
                    timeout_secs: 1,
                    context_tokens: 2000,
                    context_recent: 4,
                    legacy_history_turns: None,
                    persona_extra: String::new(),
                    max_reply_chars: 100,
                    top_p: None,
                    presence_penalty: None,
                    fallback_models: Vec::new(),
                    price_input: None,
                    price_cache_hit: None,
                    price_output: None,
                    billing_mode: None,
                    quota: Default::default(),
                }
                .quota,
            )
            .with_quota_state_path(quota_file),
        );
        let exec = LlmRunnerExecutor(Arc::clone(&runner));
        assert!(exec.circuit_reason().is_none());

        let err = exec
            .execute_chat(make_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(
            err.kind, "auth",
            "RunnerError kind.code() 必须映射到 SessionFailure.kind"
        );
        assert!(!err.message.is_empty());
        assert!(exec.circuit_reason().is_some(), "auth 失败后熔断原因应非空");

        // 编译期与运行期双重断言：LlmRunner 直接实现 ModelExecutor，Arc<LlmRunner> 可直接转型。
        fn assert_model_executor<T: ModelExecutor + ?Sized>() {}
        assert_model_executor::<LlmRunner>();
        assert_model_executor::<LlmRunnerExecutor>();
        let direct: Arc<dyn ModelExecutor> = runner.clone();
        let circuit_err = direct
            .execute_judge(make_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(circuit_err.kind, "circuit_open");
        direct.circuit_reason().expect("熔断后原因非空");

        // judge 默认走 complete_judge 且计入 judge 统计前检查配额/熔断；取消标志优先返回 cancelled。
        let cancel = CancelFlag::new();
        cancel.cancel();
        let cancelled_err = exec.execute_chat(make_req(), cancel).unwrap_err();
        assert_eq!(cancelled_err.kind, "cancelled");

        runner.reset_circuit();
        assert!(runner.circuit_reason().is_none());
        drop(exec);
        drop(runner);
        drop(tp);
    }

    #[test]
    fn channel_reply_port_happy_timeout_and_closed_paths() {
        let (tx, rx) = mpsc::channel::<ReplyJob>();
        let port = channel_reply_port_with_timeout(tx, Duration::from_millis(120));

        let host = thread::spawn(move || {
            let job = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("收到投递请求");
            assert_eq!(job.request.target, "wxid_target");
            assert_eq!(job.request.text, "  原样正文  ");
            assert!(!job.request.is_group);
            let res = Ok(DeliverReceipt {
                seq: Some(88),
                draft_id: None,
            });
            assert!(job.reply.send(res).is_ok());
        });
        let got = port
            .deliver(DeliverRequest {
                target: "wxid_target".into(),
                text: "  原样正文  ".into(),
                source_code: "llm".into(),
                mode: CandidateMode::Live,
                source_conversation: "wxid_target".into(),
                is_group: false,
                job_id: 5,
                delivery_info: DeliveryInfo::default(),
            })
            .unwrap();
        assert_eq!(got.seq, Some(88));
        host.join().unwrap();

        // 宿主收到但不回：120ms 后超时返回中文 Err，不永久挂死。
        let (tx2, rx2) = mpsc::channel::<ReplyJob>();
        let slow_port = channel_reply_port_with_timeout(tx2, Duration::from_millis(80));
        let t0 = Instant::now();
        let timeout_err = slow_port
            .deliver(DeliverRequest {
                target: "123@chatroom".into(),
                text: "hi".into(),
                source_code: "exact".into(),
                mode: CandidateMode::DryRun,
                source_conversation: "123@chatroom".into(),
                is_group: true,
                job_id: 6,
                delivery_info: DeliveryInfo::default(),
            })
            .unwrap_err();
        assert!(timeout_err.contains("超时"), "{timeout_err}");
        assert!(t0.elapsed() < Duration::from_secs(2));
        drop(rx2);

        // 宿主通道已关闭：立即返回中文 Err。
        let (tx3, rx3) = mpsc::channel::<ReplyJob>();
        drop(rx3);
        let closed_port = channel_reply_port(tx3);
        let closed_err = closed_port
            .deliver(DeliverRequest {
                target: "wxid_a".into(),
                text: "hi".into(),
                source_code: "exact".into(),
                mode: CandidateMode::Live,
                source_conversation: "wxid_a".into(),
                is_group: false,
                job_id: 7,
                delivery_info: DeliveryInfo::default(),
            })
            .unwrap_err();
        assert!(closed_err.contains("关闭"), "{closed_err}");
    }

    #[test]
    fn llm_slots_are_bounded_and_cancel_keeps_active_slot_until_receipt() {
        let active_now = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let total_started = Arc::new(AtomicUsize::new(0));
        let latch = Arc::new(Latch::new());

        let a1 = Arc::clone(&active_now);
        let p1 = Arc::clone(&peak);
        let t1 = Arc::clone(&total_started);
        let l1 = Arc::clone(&latch);
        let exec: Arc<dyn ModelExecutor> =
            Arc::new(move |_req: CompletionRequest, _c: CancelFlag| {
                t1.fetch_add(1, AtomicOrdering::SeqCst);
                let cur = a1.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                p1.fetch_max(cur, AtomicOrdering::SeqCst);
                l1.wait_timeout(Duration::from_secs(5));
                a1.fetch_sub(1, AtomicOrdering::SeqCst);
                Ok(make_resp("ok"))
            });

        let port: Arc<dyn ReplyPort> =
            Arc::new(|_req: DeliverRequest| Ok(DeliverReceipt::default()));
        let (mut core, rx, _tp) = make_core(exec, port, Arc::new(|_d| {}));
        let mut followups = VecDeque::new();

        // 12 个 CallLlm：只 spawn 8 个，剩 4 个排队。
        for job_id in 1..=12 {
            core.apply_effect(
                Effect::CallLlm {
                    session_key: wxlink_assistant::session::SessionKey::new(
                        "acc",
                        format!("wxid_{job_id}"),
                    ),
                    job_id,
                    epoch: 1,
                    purpose: LlmPurpose::Reply,
                    request: make_req(),
                },
                &mut followups,
            );
        }
        assert!(wait_until(Duration::from_secs(2), || {
            total_started.load(AtomicOrdering::SeqCst) == MAX_CONCURRENT_LLM
        }));
        assert_eq!(core.active_llm_jobs.len(), MAX_CONCURRENT_LLM);
        assert_eq!(core.pending_llm.len(), 4);
        assert_eq!(peak.load(AtomicOrdering::SeqCst), MAX_CONCURRENT_LLM);

        // 取消一个排队任务（job 9）与一个 active 任务（job 1）：
        // - job 9 出队，永不被 spawn；
        // - job 1 的 flag 被 cancel，但 active_llm_jobs 仍是 8（槽位不提前释放，也不补进 job 10）！
        core.apply_effect(Effect::CancelLlm { job_id: 9 }, &mut followups);
        core.apply_effect(Effect::CancelLlm { job_id: 1 }, &mut followups);
        assert_eq!(core.pending_llm.len(), 3, "排队 job 9 应被剔除");
        assert_eq!(
            core.active_llm_jobs.len(),
            MAX_CONCURRENT_LLM,
            "active 槽位绝不能提前释放"
        );
        assert!(core.in_flight_cancels[&1].is_cancelled());
        assert!(!core.in_flight_cancels[&2].is_cancelled());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            total_started.load(AtomicOrdering::SeqCst),
            MAX_CONCURRENT_LLM,
            "取消后不得补 spawn 新任务占用假空闲槽位"
        );

        // 释放物理模型阻塞 -> 8 个 worker 回执陆续回来 -> 队列里剩下的 3 个非取消任务依次补进槽位，
        // 被取消的 job 9 始终不执行，总启动数最终 = 8 + 3 = 11（12 - 1 个被取消排队任务）。
        latch.release();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            drain_worker_events(&mut core, &rx);
            if total_started.load(AtomicOrdering::SeqCst) == 11
                && core.active_llm_jobs.is_empty()
                && core.pending_llm.is_empty()
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        drain_worker_events(&mut core, &rx);
        assert_eq!(
            total_started.load(AtomicOrdering::SeqCst),
            11,
            "被取消的排队任务绝不 spawn"
        );
        assert!(core.active_llm_jobs.is_empty());
        assert!(core.in_flight_cancels.is_empty());
        assert_eq!(peak.load(AtomicOrdering::SeqCst), MAX_CONCURRENT_LLM);
        core.refresh_snapshot();
        assert_eq!(core.snapshot.lock().unwrap().active_llm_jobs, 0);
    }

    #[test]
    fn delivery_worker_catches_panic_maps_fields_and_releases_inflight() {
        let seen: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let port: Arc<dyn ReplyPort> = Arc::new(move |req: DeliverRequest| {
            seen_clone.lock().unwrap().push(req.clone());
            if req.job_id == 100 {
                panic!("模拟宿主投递闭包 panic");
            }
            Ok(DeliverReceipt {
                seq: Some(req.job_id),
                draft_id: None,
            })
        });

        let (mut core, rx, _tp) = make_core(
            Arc::new(FnModelExecutor::new(|_r, _c| Ok(make_resp("x")))),
            port,
            Arc::new(|_| {}),
        );

        // job 100 会 panic，job 101 正常；is_group 按实际 target 判断，text 不二次清洗。
        for (job_id, target) in [(100_u64, "123@chatroom"), (101_u64, "wxid_peer")] {
            core.apply_effect(
                Effect::DeliverCandidate {
                    session_key: wxlink_assistant::session::SessionKey::new("acc", "src_conv"),
                    job_id,
                    epoch: 1,
                    target: target.to_string(),
                    text: "  保持原文  ".to_string(),
                    source_code: "llm".to_string(),
                    mode: CandidateMode::Live,
                },
                &mut VecDeque::new(),
            );
        }
        assert_eq!(core.in_flight_deliveries.len(), 2);

        // 直接收 worker 发回的真实回执，验证 panic 被 catch_unwind 转成中文 Err 而不是丢回执。
        let mut saw_panic_err = false;
        let mut saw_ok = false;
        for _ in 0..2 {
            let cmd = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("两个投递回执都必须回来");
            let SupervisorCmd::Event(ev) = cmd else {
                panic!("投递 worker 只应回传 SessionEvent");
            };
            let ev = *ev;
            if let SessionEvent::DeliverFinished {
                job_id, ref result, ..
            } = ev
            {
                if job_id == 100 {
                    let msg = result.as_ref().unwrap_err();
                    assert!(msg.contains("panic") || msg.contains("异常"), "{msg}");
                    saw_panic_err = true;
                } else if job_id == 101 {
                    assert_eq!(result.as_ref().unwrap().seq, Some(101));
                    saw_ok = true;
                }
            }
            core.handle_event(ev);
        }
        assert!(saw_panic_err && saw_ok);
        assert!(
            core.in_flight_deliveries.is_empty(),
            "回执处理完后 in_flight_deliveries 必须清空，不悬挂"
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let g = seen
            .iter()
            .find(|r| r.job_id == 100)
            .expect("job 100 已投递");
        assert_eq!(g.text, "  保持原文  ", "候选正文绝不二次清洗");
        assert_eq!(g.source_conversation, "src_conv");
        assert!(g.is_group, "@chatroom 实际目标应判为群");
        assert_eq!(g.target, "123@chatroom");
        let p = seen
            .iter()
            .find(|r| r.job_id == 101)
            .expect("job 101 已投递");
        assert!(
            !p.is_group,
            "两个投递 worker 并发执行顺序不定，不能按 Vec 下标假定先后"
        );
    }

    #[test]
    fn decision_ring_buffer_caps_at_50_and_survives_panicking_callback() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&calls);
        let on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync> = Arc::new(move |d| {
            c1.fetch_add(1, AtomicOrdering::Relaxed);
            if d.action == "boom" {
                panic!("模拟宿主 on_decision panic");
            }
        });
        let (mut core, _rx, _tp) = make_core(
            Arc::new(FnModelExecutor::new(|_r, _c| Ok(make_resp("x")))),
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            on_decision,
        );

        core.apply_effect(
            Effect::EmitDecision(make_decision("boom", "x")),
            &mut VecDeque::new(),
        );
        for i in 0..60 {
            core.apply_effect(
                Effect::EmitDecision(make_decision("replied", &format!("msg-{i}"))),
                &mut VecDeque::new(),
            );
        }
        assert_eq!(
            calls.load(AtomicOrdering::Relaxed),
            61,
            "回调 panic 不能中断后续分发"
        );
        core.refresh_snapshot();
        let snap = core.snapshot.lock().unwrap();
        assert_eq!(snap.recent_decisions.len(), 50);
        assert_eq!(snap.recent_decisions[0].text, "msg-10");
        assert_eq!(snap.recent_decisions[49].text, "msg-59");
    }

    #[test]
    fn snapshot_dirty_flag_skips_decision_reclone_on_idle_refresh() {
        let (mut core, _rx, _tp) = make_core(
            Arc::new(FnModelExecutor::new(|_r, _c| Ok(make_resp("x")))),
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            Arc::new(|_| {}),
        );
        core.refresh_snapshot();
        assert!(!core.decisions_dirty);

        core.apply_effect(
            Effect::EmitDecision(make_decision("replied", "第一条")),
            &mut VecDeque::new(),
        );
        assert!(core.decisions_dirty, "EmitDecision 新入决策后必须置脏标记");
        core.refresh_snapshot();
        assert!(
            !core.decisions_dirty,
            "refresh_snapshot 同步后必须清掉脏标记"
        );
        {
            let snap = core.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(snap.recent_decisions.len(), 1);
            assert_eq!(snap.recent_decisions[0].text, "第一条");
        }

        // 纯 Tick/心跳刷新路径：内部缓冲未标脏时缓存里的 recent_decisions 不重刷，
        // 直接守住「无新决策时每 50ms 不再深克隆 50 条决策正文」的性能契约。
        core.recent_decisions
            .push_back(make_decision("replied", "未标脏的内部追加"));
        core.refresh_snapshot();
        assert_eq!(
            core.snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recent_decisions
                .len(),
            1
        );

        // 下次新决策置脏后一次性追平全部内部决策，读到的内容仍与旧版逐字节一致。
        core.apply_effect(
            Effect::EmitDecision(make_decision("replied", "第三条")),
            &mut VecDeque::new(),
        );
        core.refresh_snapshot();
        let snap = core.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(snap.recent_decisions.len(), 3);
        assert_eq!(snap.recent_decisions[0].text, "第一条");
        assert_eq!(snap.recent_decisions[2].text, "第三条");
    }

    #[test]
    fn handle_is_running_and_with_snapshot_match_snapshot_and_release_lock() {
        let tp = TestPaths::new("handle-fast-snap");
        let mut sup = BotSupervisor::start(
            BotConfig::default(),
            Arc::new(FakeHistory),
            tp.mood_store(),
            Arc::new(FnModelExecutor::new(|_r, _c| Ok(make_resp("x")))),
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            Arc::new(|_| {}),
            true,
            false,
        )
        .unwrap();
        let handle = sup.handle();

        assert!(handle.is_running());
        // with_snapshot 在闭包返回后即放锁：出来再调 set_running / snapshot 不会死锁。
        let (r1, live1, active1) = handle.with_snapshot(|s| (s.running, s.live, s.active_llm_jobs));
        assert_eq!((r1, live1, active1), (true, false, 0));

        handle.set_running(false, None).expect("set_running 应成功");
        assert!(!handle.is_running());
        assert!(!handle.with_snapshot(|s| s.running));
        assert!(!handle.snapshot().running);
        assert_eq!(handle.snapshot().running, handle.is_running());

        assert!(sup.shutdown(Duration::from_secs(3)), "测试结束应正常停机");
    }

    #[test]
    fn pump_llm_skips_already_cancelled_queued_tasks_without_spawning() {
        let started = Arc::new(AtomicUsize::new(0));
        let s1 = Arc::clone(&started);
        let exec: Arc<dyn ModelExecutor> =
            Arc::new(move |_r: CompletionRequest, _c: CancelFlag| {
                s1.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(make_resp("ok"))
            });
        let (mut core, _rx, _tp) = make_core(
            exec,
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            Arc::new(|_| {}),
        );

        let cancelled_flag = CancelFlag::new();
        cancelled_flag.cancel();
        core.in_flight_cancels.insert(77, cancelled_flag.clone());
        core.pending_llm.push_back(PendingLlm {
            job_id: 77,
            purpose: LlmPurpose::Reply,
            request: make_req(),
            cancel: cancelled_flag,
        });

        let mut followups = VecDeque::new();
        core.pump_llm(&mut followups);
        assert_eq!(
            started.load(AtomicOrdering::SeqCst),
            0,
            "已取消的排队任务绝不被 spawn"
        );
        assert!(core.pending_llm.is_empty());
        assert!(core.in_flight_cancels.is_empty(), "取消跳过后清理取消注册");
        assert!(core.active_llm_jobs.is_empty());
    }

    #[test]
    fn bot_supervisor_start_shutdown_is_idempotent_and_bounded() {
        let mut sup = BotSupervisor::start(
            BotConfig::default(),
            Arc::new(FakeHistory),
            MoodStore::open(std::env::temp_dir().join(format!(
                "wxlink-sup-unused-{}-{}.json",
                std::process::id(),
                TEST_SEQ.fetch_add(1, AtomicOrdering::Relaxed)
            ))),
            Arc::new(FnModelExecutor::new(|_r, _c| Ok(make_resp("unused")))),
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            Arc::new(|_d| {}),
            false,
            false,
        )
        .expect("监督线程应正常启动");
        let handle = sup.handle();
        let handle2 = handle.clone();
        assert!(handle
            .post_event(SessionEvent::Tick {
                now: Instant::now(),
                now_unix: unix_now_secs(),
            })
            .is_ok());
        let _ = handle2.snapshot();

        let t0 = Instant::now();
        assert!(
            sup.shutdown(Duration::from_secs(3)),
            "首次 shutdown 应干净退出"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(
            sup.shutdown(Duration::from_secs(3)),
            "重复 shutdown 幂等返回 true"
        );
        assert!(
            handle
                .post_event(SessionEvent::Tick {
                    now: Instant::now(),
                    now_unix: unix_now_secs(),
                })
                .is_err(),
            "停机后句柄投递事件应立即报错"
        );
        assert!(handle.set_running(true, None).is_err());
        assert!(handle
            .incoming(InboundItem {
                session_key: wxlink_assistant::session::SessionKey::new("acc", "wxid_x"),
                msg: wxlink_message::WatchedMessage {
                    db: "d".into(),
                    table: "t".into(),
                    local_id: "1".into(),
                    sender_id: "1".into(),
                    is_self: false,
                    local_type: 1,
                    create_time: 1,
                    kind: "text".into(),
                    text: "hi".into(),
                    group_sender: None,
                    sender_name: None,
                    at_users: Vec::new(),
                    own_wxid: None,
                    sender_wxid: None,
                    quote_sender: None,
                    quote_text: None,
                    server_id: None,
                    revoke_target_id: None,
                },
                is_group: false,
            })
            .is_err());
        // Drop 再触发一次 shutdown 也不应 panic。
        drop(sup);
    }

    // -----------------------------------------------------------------------
    // 以下用例依赖真实 SessionManager 状态流转（端到端闭环）
    // -----------------------------------------------------------------------

    fn e2e_llm_config() -> BotConfig {
        BotConfig {
            targets: vec!["*".to_string()],
            allow: vec!["*".to_string()],
            llm: Some(LlmSettings {
                enabled: true,
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "fake-test-key".to_string(),
                model: "fake-model".to_string(),
                system_prompt: "你是测试助手".to_string(),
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

    fn make_incoming(conv: &str, local_id: &str, text: &str, now_unix: i64) -> InboundItem {
        InboundItem {
            session_key: wxlink_assistant::session::SessionKey::new("acc_self", conv),
            msg: WatchedMessage {
                db: "message_0.db".to_string(),
                table: conv.to_string(),
                local_id: local_id.to_string(),
                sender_id: "9".to_string(),
                is_self: false,
                local_type: 1,
                create_time: now_unix,
                kind: "text".to_string(),
                text: text.to_string(),
                group_sender: None,
                sender_name: Some("对方昵称".to_string()),
                at_users: Vec::new(),
                own_wxid: Some("acc_self".to_string()),
                sender_wxid: Some(conv.to_string()),
                quote_sender: None,
                quote_text: None,
                server_id: None,
                revoke_target_id: None,
            },
            is_group: conv.ends_with("@chatroom"),
        }
    }

    fn judge_json_resp() -> CompletionResponse {
        make_resp(
            r#"{"moodDelta":1,"dims":{"happy":1},"reason":"测试心情变化","confidence":85,"memory_fact":"","nickname":""}"#,
        )
    }

    fn post_timed(handle: &BotSupervisorHandle, item: InboundItem, now: Instant, now_unix: i64) {
        handle
            .post_event(SessionEvent::Incoming {
                item,
                now,
                now_unix,
            })
            .expect("投递 Incoming 成功");
    }

    fn post_tick(handle: &BotSupervisorHandle, now: Instant, now_unix: i64) {
        handle
            .post_event(SessionEvent::Tick { now, now_unix })
            .expect("投递 Tick 成功");
    }

    #[test]
    fn e2e_scenario1_burst_coalesces_and_delivers_once() {
        let tp = TestPaths::new("s1");
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let cc = Arc::clone(&chat_calls);
        let pr = Arc::clone(&prompts);
        let executor = Arc::new(
            FnModelExecutor::new(move |req: CompletionRequest, _c: CancelFlag| {
                cc.fetch_add(1, AtomicOrdering::SeqCst);
                let joined = req
                    .messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                pr.lock().unwrap().push(joined);
                Ok(make_resp("合并后的回复"))
            })
            .with_judge({
                let jc = Arc::clone(&judge_calls);
                move |_req, _c| {
                    jc.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(judge_json_resp())
                }
            }),
        );

        let delivered: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let dl = Arc::clone(&delivered);
        let port = Arc::new(move |req: DeliverRequest| {
            dl.lock().unwrap().push(req);
            Ok(DeliverReceipt {
                seq: Some(101),
                draft_id: None,
            })
        });

        let decisions: Arc<Mutex<Vec<SessionDecision>>> = Arc::new(Mutex::new(Vec::new()));
        let dc = Arc::clone(&decisions);
        let on_decision = Arc::new(move |d: SessionDecision| {
            dc.lock().unwrap().push(d);
        });

        let mut sup = BotSupervisor::start(
            e2e_llm_config(),
            Arc::new(FakeHistory),
            tp.mood_store(),
            executor,
            port,
            on_decision,
            true,
            true,
        )
        .unwrap();
        let handle = sup.handle();

        let t0 = Instant::now();
        let base_unix = unix_now_secs();
        post_timed(
            &handle,
            make_incoming("wxid_alice", "101", "第一条连发", base_unix),
            t0,
            base_unix,
        );
        post_timed(
            &handle,
            make_incoming("wxid_alice", "102", "第二条连发", base_unix),
            t0 + Duration::from_millis(10),
            base_unix,
        );
        post_timed(
            &handle,
            make_incoming("wxid_alice", "103", "第三条连发", base_unix),
            t0 + Duration::from_millis(20),
            base_unix,
        );
        // 用确定性未来 1.6s 的 Tick 立即触发 1.5s 连发窗口（自动 Tick 用真实时间，此刻不会提前触发）。
        post_tick(&handle, t0 + Duration::from_millis(1600), base_unix + 2);

        assert!(
            wait_until(Duration::from_secs(5), || {
                let has_replied = decisions
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|d| d.action == "replied");
                has_replied && handle.snapshot().stats.sent == 1
            }),
            "5 秒内应完成一次 replied 闭环，decisions={:?}",
            decisions.lock().unwrap()
        );

        assert_eq!(
            chat_calls.load(AtomicOrdering::SeqCst),
            1,
            "3 条连发只调一次主回复模型"
        );
        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1, "只投递一次");
        assert_eq!(
            delivered[0].text, "合并后的回复",
            "候选正文原样传给 ReplyPort"
        );
        assert_eq!(delivered[0].source_code, "llm");
        assert_eq!(delivered[0].mode, CandidateMode::Live);
        assert_eq!(delivered[0].target, "wxid_alice");
        assert_eq!(delivered[0].source_conversation, "wxid_alice");
        assert!(!delivered[0].is_group);

        let prompts = prompts.lock().unwrap();
        let p = &prompts[0];
        for frag in ["第一条连发", "第二条连发", "第三条连发"] {
            assert!(p.contains(frag), "合并后的模型上下文应包含 {frag}: {p}");
        }
        let decisions = decisions.lock().unwrap();
        let replied: Vec<_> = decisions.iter().filter(|d| d.action == "replied").collect();
        assert_eq!(replied.len(), 1);
        assert_eq!(replied[0].seq, Some(101));
        assert_eq!(replied[0].reply.as_deref(), Some("合并后的回复"));

        let snap = handle.snapshot();
        assert_eq!(snap.stats.received, 3);
        assert_eq!(snap.stats.sent, 1);
        assert!(snap.running && snap.live && snap.llm_enabled);

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn e2e_scenario2_stuck_model_stop_never_delivers_late_reply() {
        // A) 先 set_running(false) 再让「迟到模型」返回：状态机忽略迟到结果，deliver 保持 0 次。
        let tp = TestPaths::new("s2a");
        let (enter_tx, enter_rx) = mpsc::channel::<()>();
        let latch = Arc::new(Latch::new());
        let l1 = Arc::clone(&latch);
        let executor = Arc::new(FnModelExecutor::new(move |_req, _cancel| {
            let _ = enter_tx.send(());
            // 模拟极端不配合取消的慢端点：即使 cancel 置位也不理，直到测试放行或 5s 兜底。
            l1.wait_timeout(Duration::from_secs(5));
            Ok(make_resp("迟到的模型回复"))
        }));
        let delivered: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let dl = Arc::clone(&delivered);
        let port = Arc::new(move |req: DeliverRequest| {
            dl.lock().unwrap().push(req);
            Ok(DeliverReceipt {
                seq: Some(1),
                draft_id: None,
            })
        });
        let mut sup = BotSupervisor::start(
            e2e_llm_config(),
            Arc::new(FakeHistory),
            tp.mood_store(),
            executor,
            port,
            Arc::new(|_| {}),
            true,
            true,
        )
        .unwrap();
        let handle = sup.handle();
        let t0 = Instant::now();
        let base_unix = unix_now_secs();
        post_timed(
            &handle,
            make_incoming("wxid_slow", "1", "在吗", base_unix),
            t0,
            base_unix,
        );
        post_tick(&handle, t0 + Duration::from_millis(1600), base_unix + 2);
        enter_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("模型 worker 应已进入阻塞调用");

        let ts = Instant::now();
        handle
            .set_running(false, None)
            .expect("模型卡住时 set_running(false) 也必须及时返回");
        assert!(ts.elapsed() < Duration::from_secs(2));
        assert!(!handle.snapshot().running);

        // 现在放行迟到模型结果（监督器仍活着，LlmFinished 会真的被处理）。
        latch.release();
        assert!(wait_until(Duration::from_secs(2), || {
            handle.snapshot().active_llm_jobs == 0
        }));
        thread::sleep(Duration::from_millis(50));
        assert!(
            delivered.lock().unwrap().is_empty(),
            "急停后迟到模型结果绝不能触发投递"
        );
        assert_eq!(handle.snapshot().stats.sent, 0);
        assert!(sup.shutdown(Duration::from_secs(3)));

        // B) 模型完全卡死不放行，直接 shutdown：不 join 卡死模型线程，立即干净退出。
        let tp2 = TestPaths::new("s2b");
        let (enter_tx2, enter_rx2) = mpsc::channel::<()>();
        let latch2 = Arc::new(Latch::new());
        let l2 = Arc::clone(&latch2);
        let executor2 = Arc::new(FnModelExecutor::new(move |_req, _cancel| {
            let _ = enter_tx2.send(());
            l2.wait_timeout(Duration::from_secs(5));
            Ok(make_resp("永远不该发出的迟到回复"))
        }));
        let delivered2: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let dl2 = Arc::clone(&delivered2);
        let port2 = Arc::new(move |req: DeliverRequest| {
            dl2.lock().unwrap().push(req);
            Ok(DeliverReceipt {
                seq: Some(2),
                draft_id: None,
            })
        });
        let mut sup2 = BotSupervisor::start(
            e2e_llm_config(),
            Arc::new(FakeHistory),
            tp2.mood_store(),
            executor2,
            port2,
            Arc::new(|_| {}),
            true,
            true,
        )
        .unwrap();
        let handle2 = sup2.handle();
        let t1 = Instant::now();
        let base_unix2 = unix_now_secs();
        post_timed(
            &handle2,
            make_incoming("wxid_stuck", "1", "快回", base_unix2),
            t1,
            base_unix2,
        );
        post_tick(&handle2, t1 + Duration::from_millis(1600), base_unix2 + 2);
        enter_rx2
            .recv_timeout(Duration::from_secs(3))
            .expect("模型 worker 2 应已进入阻塞调用");

        let ts2 = Instant::now();
        assert!(
            sup2.shutdown(Duration::from_secs(3)),
            "模型卡死时 shutdown 也必须有界完成"
        );
        assert!(
            ts2.elapsed() < Duration::from_secs(2),
            "shutdown 绝不能 join 卡死模型 worker 线程，实际耗时 {:?}",
            ts2.elapsed()
        );
        latch2.release();
        thread::sleep(Duration::from_millis(100));
        assert!(delivered2.lock().unwrap().is_empty());
        assert_eq!(sup2.snapshot().stats.sent, 0);
    }

    #[test]
    fn e2e_scenario3_inflight_delivery_during_stop_is_accounted() {
        // 分别覆盖「停机前回执已处理」与「回执在 Stop 的 drain 等待期间到达才处理」两条路径。
        for during_drain in [false, true] {
            let tp = TestPaths::new(if during_drain { "s3-drain" } else { "s3-pre" });
            let executor = Arc::new(FnModelExecutor::new(|_r, _c| {
                Ok(make_resp("急停前已交给宿主的正文"))
            }));
            let (started_tx, started_rx) = mpsc::channel::<()>();
            let deliver_latch = Arc::new(Latch::new());
            let dl_latch = Arc::clone(&deliver_latch);
            let delivered: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
            let dl = Arc::clone(&delivered);
            let port = Arc::new(move |req: DeliverRequest| {
                dl.lock().unwrap().push(req);
                let _ = started_tx.send(());
                dl_latch.wait_timeout(Duration::from_secs(5));
                Ok(DeliverReceipt {
                    seq: Some(42),
                    draft_id: None,
                })
            });
            let decisions: Arc<Mutex<Vec<SessionDecision>>> = Arc::new(Mutex::new(Vec::new()));
            let dc = Arc::clone(&decisions);
            let mut sup = BotSupervisor::start(
                e2e_llm_config(),
                Arc::new(FakeHistory),
                tp.mood_store(),
                executor,
                port,
                Arc::new(move |d| dc.lock().unwrap().push(d)),
                true,
                true,
            )
            .unwrap();
            let handle = sup.handle();
            let t0 = Instant::now();
            let base_unix = unix_now_secs();
            post_timed(
                &handle,
                make_incoming("wxid_deliver", "1", "发一条", base_unix),
                t0,
                base_unix,
            );
            post_tick(&handle, t0 + Duration::from_millis(1600), base_unix + 2);
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("投递 worker 应已开始执行");

            handle.set_running(false, None).expect("急停返回 Ok");
            assert!(!handle.snapshot().running);

            if during_drain {
                // 后台延迟 80ms 放行投递：保证 Stop 先被监督线程处理并进入 drain 等待，
                // DeliverFinished 在 drain 期间到达，由停机收尾逻辑落账 stats.sent 与 decision。
                let l_bg = Arc::clone(&deliver_latch);
                let releaser = thread::spawn(move || {
                    thread::sleep(Duration::from_millis(80));
                    l_bg.release();
                });
                assert!(
                    sup.shutdown(Duration::from_secs(3)),
                    "drain 应在有界时间内干净完成"
                );
                releaser.join().unwrap();
            } else {
                deliver_latch.release();
                assert!(wait_until(Duration::from_secs(2), || {
                    handle.snapshot().active_deliveries == 0 && handle.snapshot().stats.sent == 1
                }));
                assert!(sup.shutdown(Duration::from_secs(3)));
            }

            assert_eq!(
                sup.snapshot().stats.sent,
                1,
                "停机前已在飞的投递成功回执必须落账 stats.sent（during_drain={during_drain}）"
            );
            assert_eq!(delivered.lock().unwrap().len(), 1);
            let decisions = decisions.lock().unwrap();
            let replied: Vec<_> = decisions.iter().filter(|d| d.action == "replied").collect();
            assert_eq!(replied.len(), 1);
            assert_eq!(replied[0].seq, Some(42));
            assert_eq!(replied[0].reply.as_deref(), Some("急停前已交给宿主的正文"));
        }
    }

    #[test]
    fn e2e_scenario4_mood_mute_takeover_work_while_bot_stopped() {
        let tp = TestPaths::new("s4");
        let mut cfg = e2e_llm_config();
        cfg.human_takeover_secs = 60;
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let jc = Arc::clone(&judge_calls);
        let executor = Arc::new(
            FnModelExecutor::new(|_r, _c| Ok(make_resp("chat 不应被调用"))).with_judge(
                move |_r, _c| {
                    jc.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(judge_json_resp())
                },
            ),
        );
        let mut sup = BotSupervisor::start(
            cfg,
            Arc::new(FakeHistory),
            tp.mood_store(),
            executor,
            Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
            Arc::new(|_| {}),
            false, // initial_running = false：bot 停止状态
            false,
        )
        .unwrap();
        let handle = sup.handle();
        assert!(!handle.snapshot().running);

        // bot 未运行时手动增删改查心情账本全部可用且落盘。
        let added = handle
            .mood_command(MoodCommand::AddFact(
                "wxid_a".to_string(),
                "对方喜欢摄影".to_string(),
            ))
            .unwrap();
        match added {
            MoodResponse::One(v) => assert!(v.facts.contains(&"对方喜欢摄影".to_string())),
            other => panic!("AddFact 应返回 One，实际 {other:?}"),
        }
        let reopened = MoodStore::open(tp.mood_store().path());
        assert!(
            reopened
                .get("wxid_a")
                .facts
                .contains(&"对方喜欢摄影".to_string()),
            "AddFact 必须已落盘到磁盘文件"
        );

        let nick = handle
            .mood_command(MoodCommand::SetNickname(
                "wxid_a".to_string(),
                "阿哲".to_string(),
            ))
            .unwrap();
        assert!(matches!(nick, MoodResponse::One(v) if v.nickname == "阿哲"));
        let mood = handle
            .mood_command(MoodCommand::SetMood("wxid_a".to_string(), 200))
            .unwrap();
        assert!(matches!(mood, MoodResponse::One(v) if v.mood == 100));
        assert!(handle
            .mood_command(MoodCommand::AddFact("wxid_a".to_string(), "短".to_string()))
            .is_err());
        let got = handle
            .mood_command(MoodCommand::Get("wxid_a".to_string()))
            .unwrap();
        assert!(matches!(got, MoodResponse::One(v) if v.facts.len() == 1));
        let listed = handle.mood_command(MoodCommand::List).unwrap();
        assert!(matches!(listed, MoodResponse::List(l) if l.iter().any(|e| e.target == "wxid_a")));
        assert!(handle
            .mood_command(MoodCommand::RemoveFact("wxid_a".to_string(), 0))
            .is_ok());
        let reset = handle
            .mood_command(MoodCommand::Reset("wxid_a".to_string()))
            .unwrap();
        assert!(matches!(reset, MoodResponse::One(v) if v.facts.is_empty()));

        // 静音与读取在 bot 停止时同样生效。
        assert!(handle.set_muted("wxid_a", true).unwrap());
        assert!(handle
            .snapshot()
            .muted_targets
            .contains(&"wxid_a".to_string()));
        assert!(!handle.set_muted("wxid_a", false).unwrap());
        assert!(handle.snapshot().muted_targets.is_empty());

        // 人工接管：开运行发一条自己手打的消息触发接管，再停掉 bot，takeover 仍可查可清。
        handle.set_running(true, None).unwrap();
        assert!(handle.snapshot().running);
        let t0 = Instant::now();
        let now_unix = unix_now_secs();
        let mut self_msg = make_incoming("wxid_b", "self-1", "我自己手动回一句", now_unix);
        self_msg.msg.is_self = true;
        post_timed(&handle, self_msg, t0, now_unix);
        handle.set_running(false, None).unwrap();
        assert!(handle
            .snapshot()
            .takeovers
            .iter()
            .any(|(t, rem)| t == "wxid_b" && *rem > 0));
        assert!(handle.clear_takeover("wxid_b").unwrap());
        assert!(!handle.clear_takeover("wxid_b").unwrap());
        assert!(handle.snapshot().takeovers.is_empty());

        // 人工批准草稿真发后转发：即使在 running=false 时也能触发后台 judge 模型调用。
        handle
            .note_approved_reply_sent(ApprovedReplyInfo {
                account_id: "acc_self".to_string(),
                source_conversation: "wxid_a".to_string(),
                is_group: false,
                speaker_label: "阿哲".to_string(),
                user_texts: vec!["周末去拍照吗".to_string()],
                sent_text: "好呀，我去背上相机".to_string(),
            })
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || {
                judge_calls.load(AtomicOrdering::SeqCst) >= 1
            }),
            "人工批准回复后应触发一次 judge CallLlm"
        );

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn e2e_scenario5_concurrent_llm_slots_never_exceed_max_and_queued_cancel_skipped() {
        struct ActiveGuard(Arc<AtomicUsize>);
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, AtomicOrdering::SeqCst);
            }
        }

        let tp = TestPaths::new("s5");
        let active_now = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let latch = Arc::new(Latch::new());

        let (an, pk, st, lt) = (
            Arc::clone(&active_now),
            Arc::clone(&peak),
            Arc::clone(&started),
            Arc::clone(&latch),
        );
        let executor = Arc::new(FnModelExecutor::new(move |_req, _cancel| {
            st.fetch_add(1, AtomicOrdering::SeqCst);
            let guard = ActiveGuard(Arc::clone(&an));
            let cur = guard.0.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            pk.fetch_max(cur, AtomicOrdering::SeqCst);
            // 忽略取消，卡住所有槽位，测试可精确观察排队/取消行为。
            lt.wait_timeout(Duration::from_secs(5));
            drop(guard);
            Ok(make_resp("迟到回复"))
        }));

        let delivered: Arc<Mutex<Vec<DeliverRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let dl = Arc::clone(&delivered);
        let port = Arc::new(move |req: DeliverRequest| {
            dl.lock().unwrap().push(req);
            Ok(DeliverReceipt::default())
        });

        let mut sup = BotSupervisor::start(
            e2e_llm_config(),
            Arc::new(FakeHistory),
            tp.mood_store(),
            executor,
            port,
            Arc::new(|_| {}),
            true,
            true,
        )
        .unwrap();
        let handle = sup.handle();

        const TOTAL_SESSIONS: usize = 20;
        let t0 = Instant::now();
        let base_unix = unix_now_secs();
        for i in 0..TOTAL_SESSIONS {
            post_timed(
                &handle,
                make_incoming(
                    &format!("wxid_u{i:02}"),
                    &format!("m{i}"),
                    "并发测试消息",
                    base_unix,
                ),
                t0,
                base_unix,
            );
        }
        // 一次 Tick 触发全部 20 个会话的合并批次 flush，单轮吐出 20 个 CallLlm。
        post_tick(&handle, t0 + Duration::from_millis(1600), base_unix + 2);

        assert!(wait_until(Duration::from_secs(3), || {
            started.load(AtomicOrdering::SeqCst) == MAX_CONCURRENT_LLM
                && handle.snapshot().active_llm_jobs == MAX_CONCURRENT_LLM
        }));
        assert_eq!(started.load(AtomicOrdering::SeqCst), MAX_CONCURRENT_LLM);
        assert_eq!(peak.load(AtomicOrdering::SeqCst), MAX_CONCURRENT_LLM);

        // 急停：12 个排队任务被 CancelLlm 从队列剔除，8 个在跑任务 flag.cancel() 但槽位保留。
        handle.set_running(false, None).unwrap();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            handle.snapshot().active_llm_jobs,
            MAX_CONCURRENT_LLM,
            "模型 worker 尚未物理退出时槽位数必须仍为 8"
        );
        assert_eq!(started.load(AtomicOrdering::SeqCst), MAX_CONCURRENT_LLM);

        // 放行 8 个卡住的 worker：迟到回执回来释放槽位，但队列里的 12 个已取消任务绝不补 spawn。
        latch.release();
        assert!(wait_until(Duration::from_secs(3), || {
            handle.snapshot().active_llm_jobs == 0
        }));
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            started.load(AtomicOrdering::SeqCst),
            MAX_CONCURRENT_LLM,
            "被急停取消的 12 个排队任务一个都不允许启动"
        );
        assert!(peak.load(AtomicOrdering::SeqCst) <= MAX_CONCURRENT_LLM);
        assert!(
            delivered.lock().unwrap().is_empty(),
            "急停后不得有任何物理投递"
        );
        assert_eq!(sup.snapshot().stats.sent, 0);

        assert!(sup.shutdown(Duration::from_secs(3)));
    }

    #[test]
    fn e2e_channel_reply_port_draft_dryrun_and_config_updated() {
        let tp = TestPaths::new("s-extra");
        let (job_tx, job_rx) = mpsc::channel::<ReplyJob>();
        let reply_port = channel_reply_port(job_tx);

        // 模拟 engine 主线程消费 ReplyJob 并回执。
        let host = thread::spawn(move || {
            let mut modes = Vec::new();
            for _ in 0..2 {
                let job = job_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("收到投递 job");
                modes.push((job.request.mode, job.request.source_code.clone()));
                let receipt = match job.request.mode {
                    CandidateMode::Draft => DeliverReceipt {
                        seq: None,
                        draft_id: Some(777),
                    },
                    _ => DeliverReceipt {
                        seq: None,
                        draft_id: None,
                    },
                };
                assert!(job.reply.send(Ok(receipt)).is_ok());
            }
            modes
        });

        let mut cfg = e2e_llm_config();
        cfg.llm = None;
        cfg.keywords
            .insert("在吗".to_string(), "在的，怎么啦".to_string());
        cfg.draft_mode = true;

        let decisions: Arc<Mutex<Vec<SessionDecision>>> = Arc::new(Mutex::new(Vec::new()));
        let dc = Arc::clone(&decisions);
        let mut sup = BotSupervisor::start(
            cfg,
            Arc::new(FakeHistory),
            tp.mood_store(),
            Arc::new(FnModelExecutor::new(|_r, _c| {
                Err(SessionFailure::new("network", "规则命中时不应调模型"))
            })),
            reply_port,
            Arc::new(move |d| dc.lock().unwrap().push(d)),
            true,
            true,
        )
        .unwrap();
        let handle = sup.handle();

        // 第一条：draft_mode=true -> Draft 投递，命中规则不经过模型。
        handle
            .incoming(make_incoming("wxid_rule", "r1", "在吗", unix_now_secs()))
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || {
                handle.snapshot().stats.drafted == 1
            }),
            "应有一条 drafted 记录，decisions={:?}",
            decisions.lock().unwrap()
        );

        // 热更新关闭 draft_mode，再把 live 切为 false 验证 DryRun。
        let mut cfg2 = e2e_llm_config();
        cfg2.llm = None;
        cfg2.keywords
            .insert("在吗".to_string(), "在的，怎么啦".to_string());
        cfg2.draft_mode = false;
        handle.config_updated(cfg2).unwrap();
        handle.set_running(true, Some(false)).unwrap();
        assert!(!handle.snapshot().live);

        handle
            .incoming(make_incoming("wxid_rule", "r2", "在吗", unix_now_secs()))
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || {
                handle.snapshot().stats.dry_runs == 1
            }),
            "应有一条 dry_run 记录，decisions={:?}",
            decisions.lock().unwrap()
        );
        assert_eq!(handle.snapshot().stats.sent, 0);

        assert!(sup.shutdown(Duration::from_secs(3)));
        let modes = host.join().unwrap();
        assert_eq!(modes[0], (CandidateMode::Draft, "exact".to_string()));
        assert_eq!(modes[1], (CandidateMode::DryRun, "exact".to_string()));
    }
