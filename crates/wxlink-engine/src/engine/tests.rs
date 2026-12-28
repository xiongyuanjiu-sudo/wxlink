    use super::*;

    fn engine() -> Engine {
        let clients = Arc::new(Mutex::new(Vec::new()));
        // 配置路径放在独立临时目录：草稿队列默认落在配置文件同目录，
        // 不能读到仓库根可能存在的真实 bot-drafts.json 影响断言。
        let cfg = std::env::temp_dir()
            .join(format!(
                "wxlink-engine-test-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ))
            .join("nonexistent-config.toml");
        Engine::new(cfg, clients)
    }

    #[test]
    fn broadcaster_drops_dead_clients() {
        let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx_alive, rx_alive) = std::sync::mpsc::sync_channel::<Arc<str>>(8);
        let (tx_dead, rx_dead) = std::sync::mpsc::sync_channel::<Arc<str>>(8);
        drop(rx_dead); // 让 tx_dead 的 try_send 立刻返回 Disconnected

        {
            let mut g = clients.lock().unwrap();
            g.push(ClientHandle {
                id: 1,
                tx: tx_alive,
            });
            g.push(ClientHandle { id: 2, tx: tx_dead });
        }

        let b = Broadcaster::new(clients.clone());
        assert_eq!(b.count(), 2);

        b.send(Event::new("message", serde_json::json!({"x": 1})));

        assert_eq!(b.count(), 1, "断开的客户端必须被摘掉");
        let raw = rx_alive.try_recv().expect("活连接应当收到事件");
        let got: Event = serde_json::from_str(&raw).expect("广播内容应为合法 Event JSON");
        assert_eq!(got.event, "message");
        assert_eq!(got.data["x"], 1);
    }

    #[test]
    fn broadcaster_evicts_slow_consumer_without_blocking_healthy_client() {
        let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
        // 好客户端队列容量大于 300 保证自身不溢出；慢客户端用生产容量 256 且全程不读。
        let (tx_good, rx_good) = std::sync::mpsc::sync_channel::<Arc<str>>(512);
        let (tx_slow, rx_slow) = std::sync::mpsc::sync_channel::<Arc<str>>(256);
        {
            let mut g = clients.lock().unwrap();
            g.push(ClientHandle { id: 1, tx: tx_good });
            g.push(ClientHandle { id: 2, tx: tx_slow });
        }

        let b = Broadcaster::new(clients);
        let start = Instant::now();
        for i in 0..300u64 {
            let t0 = Instant::now();
            b.send(Event::new("message", json!({ "seq": i })));
            assert!(
                t0.elapsed() < Duration::from_millis(50),
                "第 {i} 次广播不得被慢客户端卡住"
            );
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(b.count(), 1, "积压超 256 的慢客户端必须被摘出 clients");

        let got: Vec<Event> = rx_good
            .try_iter()
            .map(|raw| serde_json::from_str(&raw).expect("合法 Event JSON"))
            .collect();
        assert_eq!(got.len(), 300, "好客户端必须收齐全部 300 条");
        for (i, ev) in got.iter().enumerate() {
            assert_eq!(ev.event, "message");
            assert_eq!(ev.data["seq"], i as u64);
        }
        assert_eq!(
            rx_slow.try_iter().count(),
            256,
            "慢客户端通道积压严格封顶 256 条，不无界增长"
        );
    }

    #[test]
    fn image_preserve_queue_full_or_disconnected_skips_without_blocking() {
        type Job = ImagePreserveJob;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(16);
        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        for i in 0..16 {
            let order_ref = Arc::clone(&order);
            assert!(enqueue_image_preserve_job(
                &tx,
                Box::new(move || order_ref.lock().unwrap().push(i)),
            ));
        }

        let overflow_order = Arc::clone(&order);
        let t0 = Instant::now();
        assert!(
            !enqueue_image_preserve_job(
                &tx,
                Box::new(move || overflow_order.lock().unwrap().push(99)),
            ),
            "容量 16 队列满后第 17 个任务必须立即跳过"
        );
        assert!(t0.elapsed() < Duration::from_millis(50));

        // 模拟 worker 消费：按入队顺序执行 16 个任务，第 17 个不在其中。
        drop(tx);
        for job in rx {
            job();
        }
        assert_eq!(
            *order.lock().unwrap(),
            (0..16).collect::<Vec<usize>>(),
            "入队的 16 个任务按序完整执行"
        );

        // 接收端已 drop 时立即返回 false，不阻塞也不 panic。
        let (tx2, rx2) = std::sync::mpsc::sync_channel::<Job>(1);
        drop(rx2);
        assert!(!enqueue_image_preserve_job(&tx2, Box::new(|| {})));
    }

    #[test]
    fn broadcaster_with_no_clients_is_noop() {
        let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
        let b = Broadcaster::new(clients);
        b.send(Event::new("status", serde_json::json!({})));
        assert_eq!(b.count(), 0);
    }

    #[test]
    fn client_ids_are_unique() {
        let a = next_client_id();
        let b = next_client_id();
        assert_ne!(a, b);
    }

    #[test]
    fn watch_set_rejects_empty_targets() {
        // 全量监控会把微信拖死（历史上崩过两次），必须挡住
        let mut e = engine();
        let err = e.watch_set_for(true, vec![], None, None).unwrap_err();
        assert!(err.to_string().contains("targets"), "{err}");
    }

    /// 监控状态必须和真实线程一致 —— 不能出现「running 和 targets 互相矛盾」。
    ///
    /// # 回归背景
    ///
    /// 真实观察到 watch_status 返回 `{"running": true, "targets": []}`，
    /// 而 seen 一直在涨 —— 说明线程在跑，但 Engine 不知道它在盯谁。
    /// 根因是热重载绕过 Engine 直接重启了线程。
    #[test]
    fn watch_state_stays_consistent_with_threads() {
        let mut e = engine();

        // 启动监控：running 和 targets 必须同步成立
        e.watch_set_for(true, vec!["wxid_a".into()], None, None)
            .unwrap();
        let v = e.watch_status();
        assert_eq!(v["running"], true);
        assert_eq!(v["targets"], serde_json::json!(["wxid_a"]));

        // 停止：targets 必须同时清空，不能留下上次的残留
        e.watch_set_for(false, vec![], None, None).unwrap();
        let v = e.watch_status();
        assert_eq!(v["running"], false);
        assert_eq!(
            v["targets"],
            serde_json::json!([]),
            "停止后还留着旧 targets，说明两个字段各写各的"
        );
    }

    /// 热重载自己重启线程后，Engine 的记录必须跟着改。
    ///
    /// 不调 note_watch_restarted 的话下一轮热重载会认为「targets 变了」，
    /// 于是每存一次配置就重建一次监视线程 —— 有空窗期，会漏消息。
    #[test]
    fn note_watch_restarted_updates_bookkeeping() {
        let mut e = engine();
        e.note_watch_restarted(vec!["wxid_a".into(), "wxid_b".into()]);
        let v = e.watch_status();
        assert_eq!(v["running"], true);
        assert_eq!(v["targets"], serde_json::json!(["wxid_a", "wxid_b"]));

        // 空 targets = 线程被停掉了
        e.note_watch_restarted(vec![]);
        assert_eq!(e.watch_status()["running"], false);
    }

    /// 线程死了，`watch_status` 必须立刻报 `running: false`。
    ///
    /// # 回归背景（2026-11-12，空跑 7 小时）
    ///
    /// 监视线程因为「连续失败 60 轮」自己退出了，但 `Engine.watch.running`
    /// 停在 true —— 没人会来改它。结果 `watch_status` 一直报正常，
    /// 而监控是 bot **唯一的消息来源**：引擎空跑 7 小时，
    /// 界面全绿、一条消息都不回。
    ///
    /// 这条测试直接模拟「线程退出」：把存活标志置 false（线程的 Drop guard
    /// 做的就是这个），然后断言状态必须跟着变。
    #[test]
    fn watch_status_reports_dead_thread_as_not_running() {
        let mut e = engine();
        e.watch_set_for(true, vec!["wxid_a".into()], None, None)
            .unwrap();

        // 模拟 main 交接存活标志（真实运行里由 restart_watch 返回）
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        e.set_watch_alive_flag(Some(flag.clone()));
        assert_eq!(
            e.watch_status()["running"],
            true,
            "标志为 true 时应当报在跑"
        );

        // ★ 模拟线程退出：Drop guard 把标志置 false
        flag.store(false, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(
            e.watch_status()["running"],
            false,
            "线程已经退出，watch_status 还报 true —— \
             这就是 bot 收不到消息却毫无提示的直接原因"
        );
        assert!(
            e.watch_should_restart(),
            "线程死了且用户意图是开着，必须返回 true 让主循环去重建"
        );
    }

    /// 意图关闭时，即使线程标志还是 true 也不能报「在跑」。
    ///
    /// 反过来的方向也要守住：stop 之后标志可能还没来得及置 false
    /// （线程在 sleep 里），这时不能因为标志还是 true 就报运行中。
    #[test]
    fn watch_status_honours_stop_intent_over_stale_flag() {
        let mut e = engine();
        e.watch_set_for(true, vec!["wxid_a".into()], None, None)
            .unwrap();

        // 标志还停在 true（线程还没退出），但用户已经要求停止
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        e.set_watch_alive_flag(Some(flag));
        e.watch_set_for(false, vec![], None, None).unwrap();

        assert_eq!(
            e.watch_status()["running"],
            false,
            "已经 stop 了还报 running，会让界面永远显示「监控中」"
        );
        assert!(
            !e.watch_should_restart(),
            "用户主动停掉的监控不能被自动重建 —— 否则「停」按钮形同虚设"
        );
    }

    /// 没有存活标志时（单元测试 / 没接 main 的 Engine）退回看意图值。
    ///
    /// 这条守的是「不要因为拿不到标志就把一切判死」 ——
    /// 那会让已有的 4 条 watch 测试全部变红。
    #[test]
    fn watch_status_falls_back_to_intent_without_flag() {
        let mut e = engine();
        e.watch_set_for(true, vec!["wxid_a".into()], None, None)
            .unwrap();

        // 注意：这里**没有** set_watch_alive_flag
        assert_eq!(
            e.watch_status()["running"],
            true,
            "没有标志时应当退回信 running 意图，而不是一律报 false"
        );
    }

    /// bot_status 在两种状态下都必须是同样形状，且带上 dry_runs。
    ///
    /// dry_runs 缺失会让界面把「被 dry-run 拦下」误读成「什么都没发生」。
    #[test]
    fn bot_status_exposes_dry_runs() {
        let e = engine();
        let v = e.bot_status();
        assert_eq!(v["running"], false);
        assert_eq!(
            v["dry_runs"], 0,
            "停止时也必须给 dry_runs，客户端不需要写「有就显示」的分支"
        );
        // 形状稳定：这些字段一个都不能少
        for k in [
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
        ] {
            assert!(!v[k].is_null(), "bot_status 缺字段 {k}");
        }
        assert_eq!(v["drafted"], 0);
        assert_eq!(v["drafts_pending"], 0);
        assert_eq!(v["draft_mode"], false);
    }

    #[test]
    fn status_file_cache_reuses_without_reload_and_invalidates_on_stamp_or_ttl() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-status-cache-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, "a").unwrap();

        let slot: Mutex<Option<FileStampCache<String>>> = Mutex::new(None);
        let mut loads = 0usize;
        let ttl = Duration::from_secs(60);

        let v1 = cached_file_value(&slot, &path, ttl, || {
            loads += 1;
            "first".to_string()
        });
        let v2 = cached_file_value(&slot, &path, ttl, || {
            loads += 1;
            "unexpected-reload".to_string()
        });
        assert_eq!(v1, "first");
        assert_eq!(v2, "first");
        assert_eq!(loads, 1, "元数据未变且未超 TTL 时不得重复读文件");

        // 手动把上次读取时间推到 TTL 之外：即使 mtime/len 不变也重读。
        slot.lock().unwrap().as_mut().unwrap().read_at = Instant::now() - Duration::from_secs(120);
        let v_after_ttl = cached_file_value(&slot, &path, ttl, || {
            loads += 1;
            "after-ttl".to_string()
        });
        assert_eq!(v_after_ttl, "after-ttl");
        assert_eq!(loads, 2, "超 TTL 后必须重读");

        // len 改变保证 stamp 必变（不依赖文件系统 mtime 分辨率），立即失效。
        std::fs::write(&path, "longer-body").unwrap();
        let v3 = cached_file_value(&slot, &path, ttl, || {
            loads += 1;
            "after-change".to_string()
        });
        assert_eq!(v3, "after-change");
        assert_eq!(loads, 3, "元数据变化必须在 1s 内立即触发重读");

        // 文件被外部删除同样因 stamp 变为 None 而失效。
        std::fs::remove_file(&path).unwrap();
        let v_missing = cached_file_value(&slot, &path, ttl, || {
            loads += 1;
            "missing".to_string()
        });
        assert_eq!(v_missing, "missing");
        assert_eq!(loads, 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_bot_status_share_config_quota_and_refresh_external_drafts() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-status-once-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("bot-config.toml");
        std::fs::write(&cfg_path, "targets = []\nallow = []\ndraft_mode = true\n").unwrap();
        let quota_path = dir.join("isolated-quota.json");
        let mut qst = wxlink_core::quota::read_state_at(&quota_path);
        qst.calls_today = 5;
        qst.calls_this_hour = 2;
        std::fs::write(&quota_path, serde_json::to_vec(&qst).unwrap()).unwrap();

        let mut e = Engine::new(cfg_path, Arc::new(Mutex::new(Vec::new())));
        e.quota_path_override = Some(quota_path.clone());

        let s1 = e.status().expect("首次 status 成功");
        let s2 = e.status().expect("第二次 status 成功");
        assert_eq!(s1["bot"]["draft_mode"], s2["bot"]["draft_mode"]);
        assert_eq!(s1["bot"]["drafts_pending"], s2["bot"]["drafts_pending"]);
        assert_eq!(s1["llm_quota"], s2["llm_quota"]);
        assert_eq!(s1["bot"]["billing"], s2["bot"]["billing"]);
        assert_eq!(s1["bot"]["draft_mode"], true);
        assert_eq!(s1["llm_quota"]["calls_today"], 5);
        assert_eq!(
            s1["llm_quota"]["state_path"],
            json!(quota_path.display().to_string()),
            "单测必须使用隔离配额路径，绝不读默认线上配额文件"
        );
        assert_eq!(
            s1["bot"]["billing"]["quota"], s1["llm_quota"],
            "同一次 status 的 llm_quota 与 billing.quota 必须来自同一 QuotaState"
        );

        // 外部独立 DraftStore 写同一草稿文件（模拟独立 bot 进程写草稿）。
        let mut external = DraftStore::new(e.drafts.path().to_path_buf());
        external.push(
            "wxid_external",
            "Msg_external",
            "外部消息",
            "外部回复",
            "test",
            None,
        );
        assert_eq!(external.list_fresh().unwrap().len(), 1);
        drop(external);

        let s3 = e.status().expect("外部改草稿后 status 成功");
        assert_eq!(
            s3["bot"]["drafts_pending"], 1,
            "草稿文件 (mtime, len) 变化后 drafts_pending 立即重读更新"
        );
        assert_eq!(s3["bot"]["draft_mode"], true);
        assert_eq!(s3["llm_quota"], s1["llm_quota"]);

        // 单独调用 pub bot_status()（传 None 自行 load_host）行为保持不变。
        let standalone = e.bot_status();
        assert_eq!(standalone["draft_mode"], true);
        assert_eq!(standalone["drafts_pending"], 1);
        assert_eq!(standalone["billing"]["quota"], s1["llm_quota"]);

        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_numeric_backups_keeps_20_newest_and_ignores_distractors() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-prune-bak-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("bot-config.toml");
        std::fs::write(&cfg, "targets = []\n").unwrap();

        for n in 1..=25u32 {
            let bak = dir.join(format!("bot-config.toml.bak-{n}"));
            std::fs::write(bak, format!("bak-{n}")).unwrap();
        }
        // 字典序陷阱：1..=25 字符串排序会让 9 排在 25 前，数字排序必须保留 6..=25。
        for name in [
            "bot-config.toml.bak-manual",
            "bot-config.toml.bak-12a",
            "bot-config.toml.bak-+5",
            "bot-config.toml.bak-",
            "other.toml.bak-1",
        ] {
            std::fs::write(dir.join(name), b"keep-me").unwrap();
        }
        let dir_bak = dir.join("bot-config.toml.bak-99999");
        std::fs::create_dir(&dir_bak).unwrap();

        #[cfg(windows)]
        let link_path = dir.join("bot-config.toml.bak-88888");
        #[cfg(windows)]
        let made_link = std::os::windows::fs::symlink_file(&cfg, &link_path).is_ok();

        prune_numeric_backups(&cfg, 20);
        // 幂等：再跑一次不能多删。
        prune_numeric_backups(&cfg, 20);

        for n in 1..=5u32 {
            assert!(
                !dir.join(format!("bot-config.toml.bak-{n}")).exists(),
                "旧备份 {n} 应删"
            );
        }
        for n in 6..=25u32 {
            assert!(
                dir.join(format!("bot-config.toml.bak-{n}")).is_file(),
                "新备份 {n} 应保留"
            );
        }
        for name in [
            "bot-config.toml.bak-manual",
            "bot-config.toml.bak-12a",
            "bot-config.toml.bak-+5",
            "bot-config.toml.bak-",
            "other.toml.bak-1",
        ] {
            assert!(dir.join(name).is_file(), "干扰文件 {name} 不能被动");
        }
        assert!(dir_bak.is_dir(), "同名前缀目录绝不能删");
        #[cfg(windows)]
        if made_link {
            assert!(
                std::fs::symlink_metadata(&link_path).is_ok(),
                "符号链接本身绝不能被删除"
            );
        }

        // 不存在的路径/目录静默返回不 panic。
        prune_numeric_backups(&dir.join("missing").join("bot-config.toml"), 20);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// status().injector 必须带注入方式与来源，resident 必须带 instance_mode；
    /// 默认（测试进程没有 WXLINK_INJECT_MODE）是 standard/default。
    #[test]
    fn status_exposes_injector_mode_and_resident_instance_mode() {
        if std::env::var_os("WXLINK_INJECT_MODE").is_some() {
            // 环境变量由外部设置时来源会是 env，这里只钉默认形状，避免环境依赖。
            return;
        }
        let e = engine();
        let v = e.status().expect("status 应成功");
        let injector = &v["injector"];
        assert!(injector["path"].is_string(), "{injector}");
        assert!(injector["ready"].is_boolean(), "{injector}");
        assert_eq!(injector["mode"], "standard", "{injector}");
        // 注入方式是进程级静态：同进程其它测试若先用真实配置文件构造过 Engine，
        // 来源会变成 config（值同样是 standard）。这里只钉值，来源允许 default/config。
        assert!(
            matches!(
                injector["mode_source"].as_str(),
                Some("default" | "config")
            ),
            "{injector}"
        );
        let resident = &v["resident"];
        for k in ["enabled", "alive", "loaded", "instance_mode", "state"] {
            assert!(resident.get(k).is_some(), "resident 缺字段 {k}: {resident}");
        }
        assert!(
            resident["instance_mode"].is_null()
                || matches!(
                    resident["instance_mode"].as_str(),
                    Some("standard" | "reflective")
                ),
            "instance_mode 必须是 null/standard/reflective: {resident}"
        );
    }

    #[test]
    fn engine_history_source_delegates_image_port_when_boxed_as_trait_object() {
        let mut data = TestHistoryData::default();
        data.images.insert(
            "img_local_1".to_string(),
            "data:image/jpeg;base64,REAL_PIXELS".to_string(),
        );
        let history: Arc<dyn HistorySource> = Arc::new(EngineHistorySource {
            test_data: Arc::new(RwLock::new(data)),
        });
        let mut row = history_row(
            "message_0.db",
            "img_local_1",
            false,
            1_700_000_000,
            "[图片]",
        );
        row.kind = "image".into();
        row.local_type = 3;
        let req = ImageFetchRequest {
            account_id: "acc",
            conversation_id: "wxid_peer",
            row: &row,
            max_edge: 1024,
            jpeg_quality: 80,
        };
        let got = history
            .read_image_data_url(&req)
            .expect("图片端口调用不应报错");
        assert_eq!(
            got.as_deref(),
            Some("data:image/jpeg;base64,REAL_PIXELS"),
            "装箱成 dyn HistorySource 后不得掉回默认 Ok(None)（否则线上模型收不到像素）"
        );
    }

    #[test]
    fn bot_test_include_images_attaches_pixels_and_reports_count() {
        let (e, dir) = drafts_engine();
        let toml = r#"targets = ["wxid_peer"]
allow = ["wxid_peer"]
[llm]
enabled = true
base_url = "http://127.0.0.1:9/v1"
api_key = "k"
model = "vision-test"
system_prompt = "测试"
[multimodal]
enable = true
max_images_per_turn = 2
"#;
        std::fs::write(&e.cfg_path, toml).unwrap();

        let now = unix_now_secs();
        let img_row = |lid: &str, ts: i64| {
            let mut r = history_row("message_0.db", lid, false, ts, "[图片]");
            r.kind = "image".to_string();
            r.local_type = 3;
            r
        };
        e.set_test_history(
            "wxid_peer",
            vec![img_row("101", now - 20), img_row("102", now - 10)],
        );
        e.set_test_image_url("101", "data:image/jpeg;base64,PIC101");
        e.set_test_image_url("102", "data:image/jpeg;base64,PIC102");

        let captured: Arc<Mutex<Vec<CompletionRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let cc = Arc::clone(&captured);
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                move |r: CompletionRequest, _c: CancelFlag| {
                    cc.lock().unwrap().push(r);
                    ok_completion("图里有测试图案", 55)
                },
            ),
        )));

        let out = match e.prepare_bot_test(
            "wxid_peer",
            "图里是什么",
            None,
            Some(false),
            Some("reply"),
            true,
        ) {
            Ok(BotTestPrepared::Async(job)) => job.run(),
            _ => panic!("开启 LLM 且未命中规则应返回 Async 任务"),
        };
        assert_eq!(out["images_attached"], 2, "{out}");
        assert_eq!(out["source"], "llm", "{out}");
        assert_eq!(out["reply"], "图里有测试图案");
        assert!(
            !out.to_string().contains("PIC101"),
            "base64 不得泄入 IPC 返回预览"
        );

        {
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            let lu = reqs[0]
                .messages
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .unwrap();
            assert_eq!(
                lu.images,
                vec![
                    "data:image/jpeg;base64,PIC101".to_string(),
                    "data:image/jpeg;base64,PIC102".to_string()
                ]
            );
            assert!(lu.content.contains("已真实附带"), "{}", lu.content);
        }

        // 不勾选 include_images：不带像素
        let out_plain = match e.prepare_bot_test(
            "wxid_peer",
            "图里是什么",
            None,
            Some(false),
            Some("reply"),
            false,
        ) {
            Ok(BotTestPrepared::Async(job)) => job.run(),
            _ => panic!("应返回 Async 任务"),
        };
        assert_eq!(out_plain["images_attached"], 0);

        // 勾选了但本地读图返回 Ok(None)：images_attached=0 且 note 说明未附像素，绝不声称已附图
        e.set_test_history("wxid_peer", vec![img_row("103", now - 5)]);
        let out_missing = match e.prepare_bot_test(
            "wxid_peer",
            "图里是什么",
            None,
            Some(false),
            Some("reply"),
            true,
        ) {
            Ok(BotTestPrepared::Async(job)) => job.run(),
            _ => panic!("应返回 Async 任务"),
        };
        assert_eq!(out_missing["images_attached"], 0);
        let note = out_missing["note"].as_str().unwrap_or("");
        assert!(note.contains("本次未附像素"), "{note}");
        {
            let reqs = captured.lock().unwrap();
            let last_req = reqs.last().unwrap();
            assert!(last_req.messages.iter().all(|m| m.images.is_empty()));
            assert!(!last_req
                .messages
                .iter()
                .any(|m| m.content.contains("已真实附带")));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn drafts_engine() -> (Engine, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-drafts-eng-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        let clients = Arc::new(Mutex::new(Vec::new()));
        (Engine::new(cfg, clients), dir)
    }

    #[test]
    fn draft_queue_lists_rejects_and_reports_pending() {
        let (mut e, dir) = drafts_engine();
        let d = e
            .drafts
            .push_rich(wxlink_assistant::draft::NewDraft {
                target: "wxid_x".into(),
                table: "Msg_a".into(),
                incoming_text: "hi".into(),
                reply: "hello".into(),
                segments: Vec::new(),
                source: "llm".into(),
                llm_ms: Some(12),
                msg_key: Some("message_0.db|Msg_a|10".into()),
                source_conversation: Some("wxid_x".into()),
                account_id: Some("wxid_own".into()),
                speaker_id: None,
                speaker_name: Some("小林".into()),
                trigger_texts: vec!["hi".into()],
            })
            .unwrap();
        assert_eq!(d.id, 1);

        let list = e.bot_drafts();
        assert_eq!(list["count"], 1);
        assert_eq!(list["drafts"][0]["reply"], "hello");
        assert_eq!(list["drafts"][0]["source"], "llm");
        assert_eq!(list["drafts"][0]["status"], "pending");
        assert_eq!(list["drafts"][0]["newer_incoming_count"], 0);
        assert_eq!(list["drafts"][0]["stale"], false);
        assert_eq!(list["drafts"][0]["account_id"], "wxid_own");
        assert_eq!(list["draft_mode"], false);
        assert_eq!(
            e.bot_status()["drafts_pending"],
            1,
            "停止时也要显示持久化队列里的待审批数（读 list_fresh 磁盘）"
        );

        // 不存在的 id 要报错，不能静默成功或误删别的草稿，也不广播 rejected
        let err = e.bot_reject(99).unwrap_err();
        assert!(err.to_string().contains("99"), "{err}");
        assert!(e.drain_bot_io().is_empty());
        assert_eq!(e.drafts.list_fresh().unwrap().len(), 1);

        let rejected = e.bot_reject(1).unwrap();
        assert_eq!(rejected["rejected"], true);
        assert_eq!(rejected["remaining"], 0);
        assert_eq!(e.bot_status()["drafts_pending"], 0);
        assert!(
            e.drafts.list_fresh().unwrap().is_empty(),
            "拒绝后必须已落盘删除"
        );

        let outs = e.drain_bot_io();
        let rej_events: Vec<&Value> = outs
            .iter()
            .filter_map(|o| match o {
                wxlink_engine::events::Output::Decision(v) if v["action"] == "rejected" => Some(v),
                _ => None,
            })
            .collect();
        assert_eq!(
            rej_events.len(),
            1,
            "拒绝草稿必须产生一条 rejected decision: {outs:?}"
        );
        let rv = rej_events[0];
        assert_eq!(rv["draft_id"], 1);
        assert_eq!(rv["msg_key"], "message_0.db|Msg_a|10");
        assert_eq!(rv["db"], "message_0.db");
        assert_eq!(rv["local_id"], "10");
        assert_eq!(rv["table"], "Msg_a");
        assert!(rv["reason"].as_str().unwrap_or("").contains("#1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn draft_approve_enforces_allowlist_and_guard_and_keeps_draft() {
        let (mut e, dir) = drafts_engine();
        e.drafts.push("wxid_x", "Msg_a", "hi", "hello", "llm", None);

        // 1) 配置文件不存在 -> 白名单为空 -> 拒绝并回滚 Pending，草稿保留
        match e.bot_approve(1) {
            Err(WxError::NotAllowed { target, .. }) => assert_eq!(target, "wxid_x"),
            other => panic!("白名单为空时审批必须被拒绝，实际 {other:?}"),
        }
        let fresh = e.drafts.list_fresh().unwrap();
        assert_eq!(fresh.len(), 1, "审批失败不能把草稿吞掉");
        assert_eq!(fresh[0].status.as_str(), "pending");
        assert!(fresh[0].last_error.is_some(), "失败原因必须写入 last_error");

        // 2) 白名单有目标，但版本护栏暂停 -> send_paused，草稿退回 pending 且 last_error 带护栏指引
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nfallback = \"x\"\n",
        )
        .unwrap();
        e.dll_guard.observe(
            DllSnapshot {
                pid: 1,
                path: "synthetic.dll".into(),
                size: 1,
                modified: None,
                sha256: "0".repeat(64),
            },
            LookupResult::NotFound { known: vec![] },
        );
        match e.bot_approve_with(1, Some("改过的回复".into())) {
            Err(WxError::SendPaused { .. }) => {}
            other => panic!("护栏暂停时审批必须返回 send_paused，实际 {other:?}"),
        }
        let fresh = e.drafts.list_fresh().unwrap();
        assert_eq!(fresh.len(), 1, "发送失败时草稿必须留着，可重试或拒绝");
        assert_eq!(fresh[0].status.as_str(), "pending");
        let last_err = fresh[0].last_error.as_deref().unwrap_or("");
        assert!(
            last_err.contains("wxlink adapt") || last_err.contains("发送已暂停"),
            "{last_err}"
        );
        assert_eq!(
            fresh[0].reply, "hello",
            "发送失败不能把草稿改成 edited_text 保存"
        );
        assert_eq!(e.resident_ensure_calls, 0);
        assert!(
            e.recorded_test_sends.is_empty(),
            "护栏拦截绝不能进入物理发送层"
        );
        assert!(e.drain_bot_io().iter().all(
            |o| !matches!(o, wxlink_engine::events::Output::Decision(v) if v["action"] == "replied")
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 启动 bot 必须顺带把监控拉起来。
    ///
    /// # 回归背景
    ///
    /// 这条是最坑的一个：用户点「启动自动回复」，所有状态灯都正常，
    /// 然后一条消息也收不到。因为 bot 的输入来自监视线程，
    /// 而监视线程只在 watch_set 或热重载时才启动 —— GUI 从不调 watch_set。
    ///
    /// 用通道接收实际命令，无需创建 BotRuntime 或写入全局 live 状态。
    #[test]
    fn bot_watch_sends_restart_and_records_targets() {
        let mut e = engine();
        let (tx, rx) = std::sync::mpsc::channel();
        e.attach_watch_cmd(tx);
        e.ensure_bot_watch(vec!["wxid_a".into()]).unwrap();
        assert!(matches!(rx.try_recv(), Ok(WatchCmd::Restart(t)) if t == ["wxid_a"]));
        // 管理器收到重启请求时，线程尚未报告存活。
        assert_eq!(e.watch_status()["running"], false);
        e.set_watch_alive_flag(Some(Arc::new(AtomicBool::new(true))));

        let w = e.watch_status();
        assert_eq!(
            w["running"], true,
            "启动 bot 必须同时启动监控，否则 bot 没有消息来源"
        );
        assert_eq!(w["targets"], serde_json::json!(["wxid_a"]));
        e.ensure_bot_watch(vec!["wxid_a".into()]).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(rx);
        assert!(e.ensure_bot_watch(vec!["wxid_b".into()]).is_err());
        assert_eq!(e.watch_status()["targets"], json!(["wxid_a"]));
    }

    #[test]
    fn read_response_preserves_high_type_bits() {
        // 普通文本的 type 只有低位，随机抽取真实会话不能保证覆盖截断。
        let local_type = (57_i64 << 32) | 49;
        let row = wxlink_core::service::MessageRow {
            db: "demo.db".into(),
            local_id: "1".into(),
            sender_id: "2".into(),
            sender_name: "demo".into(),
            is_self: false,
            local_type,
            create_time: 1,
            body: String::new(),
            group_sender: None,
            kind: "quote".into(),
            text: "合成引用".into(),
            error: None,
            sender_display: String::new(),
            sender_wxid: "demo".into(),
            quote_text: None,
        };
        let response = Engine::read_response("demo", &[row]);
        assert_eq!(response["messages"][0]["type"].as_i64(), Some(local_type));
    }

    /// live 开关必须能被读回来。
    ///
    /// # 回归背景
    ///
    /// 2026-11-12 00:03 engine 崩了，GUI 把它重拉起来。如果 live 不落盘，
    /// 重拉回来的 bot 会是 dry-run —— 界面显示「运行中」、计数器在涨，
    /// **但一条都不会真发**。这是「静默死亡」换了个位置重现。
    #[test]
    fn live_flag_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("wxlink-live-rt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("runtime.json");
        write_live_flag_to(&p, true);
        assert!(read_live_flag_from(&p), "live 落盘后必须能读回真值");
        write_live_flag_to(&p, false);
        assert!(!read_live_flag_from(&p), "关闭 live 后也必须能覆盖更新");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读不到状态文件时必须安全默认成 dry-run。
    #[test]
    fn missing_or_broken_live_state_defaults_to_dry_run() {
        let dir = std::env::temp_dir().join(format!("wxlink-live-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("missing.json");
        assert!(!read_live_flag_from(&p), "文件缺失必须回落到 dry-run");

        for bad in ["{}", "{\"live\": null}", "{\"live\": \"yes\"}", "not json"] {
            std::fs::write(&p, bad).unwrap();
            assert!(
                !read_live_flag_from(&p),
                "坏数据必须回落到 dry-run，实际 {bad}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 配置里没 targets 时不该自动启动 bot。
    ///
    /// 用户的明确意图是「配了 targets 才让它工作」。
    /// 没配还自动开，等于擅自开始收发消息。
    #[test]
    fn auto_restore_skips_when_no_targets_configured() {
        let dir = std::env::temp_dir().join(format!("wxlink-autorestore-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("c.toml");
        std::fs::write(&cfg, "targets = []\nallow = []\nfallback = \"hi\"\n").unwrap();
        assert!(BotConfig::load_host(&cfg).unwrap().targets.is_empty());

        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut e = Engine::new(cfg, clients);

        assert!(!e.auto_restore(), "没配 targets 就不该自动启动 bot");
        assert_eq!(e.bot_status()["running"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ping_does_not_touch_wechat() {
        // ping 必须能在微信没开、甚至没装的情况下返回
        let e = engine();
        let v = e.ping();
        assert_eq!(v["pong"], true);
        assert_eq!(v["proto"], PROTO_VERSION);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn send_refuses_when_config_missing() {
        // 配置文件不存在 -> 白名单为空 -> 拒绝一切发送。
        // 这是安全默认：不知道白名单时宁可发不出去。
        let mut e = engine();
        match e.send("wxid_x", "hi", false) {
            Err(WxError::NotAllowed { .. }) => {}
            other => panic!("应当拒绝，实际 {:?}", other.map(|v| v.to_string())),
        }
        assert_eq!(
            e.resident_ensure_calls, 0,
            "白名单拒绝时绝不能触发常驻预热注入"
        );
    }

    #[test]
    fn dry_run_send_never_enables_resident() {
        let mut e = engine();
        std::fs::create_dir_all(e.cfg_path.parent().unwrap()).unwrap();
        std::fs::write(&e.cfg_path, "targets = []\nallow = [\"wxid_x\"]\n").unwrap();
        // dry_run 可能因离线 resolve 失败返回 Err，但无论成败都必须从 dry_run 分支提前返回。
        let _ = e.send("wxid_x", "hi", true);
        assert_eq!(
            e.resident_ensure_calls, 0,
            "试发（dry_run）不注入也不发送，绝不能开启常驻"
        );
    }

    #[test]
    fn resident_noop_only_when_owned_by_this_engine() {
        use wxlink_core::wechat::InjectMode::{LoadLibrary, Reflective};
        // 核心回归：开关开着、DLL 也在跑，但没绑 owner（None）或绑的是旧 engine PID 时，
        // 绝不能幂等复用——必须先收掉重绑本 engine，否则强杀时不会自卸（真机抓到的漏洞）。
        assert!(!should_noop_resident(true, true, true, None, 100, None, LoadLibrary));
        assert!(!should_noop_resident(
            true, true, true, Some(200), 100, None, LoadLibrary
        ));
        // 只有绑定本 engine 且开关对、DLL 活着才幂等不动
        assert!(should_noop_resident(
            true, true, true, Some(100), 100, None, LoadLibrary
        ));
        assert!(should_noop_resident(
            true,
            true,
            true,
            Some(100),
            100,
            Some(LoadLibrary),
            LoadLibrary
        ));
        assert!(!should_noop_resident(true, true, false, Some(100), 100, None, LoadLibrary));
        assert!(!should_noop_resident(true, false, false, None, 100, None, LoadLibrary));
        // 关闭分支：开关已关则无需重复关；开关还开着必须走卸载
        assert!(should_noop_resident(false, false, false, None, 100, None, LoadLibrary));
        assert!(!should_noop_resident(false, true, false, None, 100, None, LoadLibrary));
        // 注入方式改了：进程里驻留的是旧方式实例时必须先卸载再按新方式重注，
        // 否则改配置永远不生效（复用旧模块）。
        assert!(!should_noop_resident(
            true,
            true,
            true,
            Some(100),
            100,
            Some(LoadLibrary),
            Reflective
        ));
        assert!(!should_noop_resident(
            true,
            true,
            true,
            Some(100),
            100,
            Some(Reflective),
            LoadLibrary
        ));
        assert!(should_noop_resident(
            true,
            true,
            true,
            Some(100),
            100,
            Some(Reflective),
            Reflective
        ));
    }

    #[test]
    fn ensure_resident_test_hook_never_writes_files() {
        let mut e = engine();
        assert!(!e.cfg_path.exists());
        e.ensure_resident_for_send();
        e.ensure_resident_for_send();
        assert_eq!(e.resident_ensure_calls, 2);
        assert!(!e.cfg_path.exists(), "单测替身不得创建或修改配置文件");
    }

    #[test]
    fn ensure_resident_true_in_toml_cases() {
        // false 改 true：保留顶部注释、行尾注释、CRLF 换行与其余字段原样不动
        let src =
            "# 用户配置\r\ntargets = []\r\nresident = false  # 旧的单次\r\nallow = [\"a\"]\r\n";
        assert_eq!(
            ensure_resident_true_in_toml(src).unwrap(),
            "# 用户配置\r\ntargets = []\r\nresident = true  # 旧的单次\r\nallow = [\"a\"]\r\n"
        );

        // 已是 true -> None 不写盘
        assert!(ensure_resident_true_in_toml("resident = true\n").is_none());
        assert!(ensure_resident_true_in_toml("  resident = true  # yes\nallow = []\n").is_none());

        // 忽略注释掉的 resident，并插在第一个表头之前，不误改子表里的 resident
        let src = "# resident = true\nallow = [\"a\"]\n[llm]\nresident = false\n";
        let out = ensure_resident_true_in_toml(src).unwrap();
        assert_eq!(
            out,
            "# resident = true\nallow = [\"a\"]\nresident = true\n\n[llm]\nresident = false\n"
        );

        // 不误匹配前缀同名键 resident_extra
        let src2 = "resident_extra = 1\n";
        let out2 = ensure_resident_true_in_toml(src2).unwrap();
        assert_eq!(out2, "resident_extra = 1\nresident = true\n");

        // 空文本 / 无尾换行
        assert_eq!(
            ensure_resident_true_in_toml("").unwrap(),
            "resident = true\n"
        );
        assert_eq!(
            ensure_resident_true_in_toml("allow = [\"a\"]").unwrap(),
            "allow = [\"a\"]\nresident = true\n"
        );
    }

    fn bot_msg_with_id(conv: &str, local_id: &str, text: &str) -> wxlink_message::WatchedMessage {
        wxlink_message::WatchedMessage {
            db: "message_0.db".into(),
            table: wxlink_message::table_of(conv),
            local_id: local_id.to_string(),
            sender_id: "2".into(),
            is_self: false,
            local_type: 1,
            create_time: unix_now_secs(),
            kind: "text".into(),
            text: text.to_string(),
            group_sender: None,
            sender_name: Some("小林".into()),
            at_users: Vec::new(),
            own_wxid: Some("wxid_own".into()),
            sender_wxid: Some(if conv.ends_with("@chatroom") {
                "wxid_speaker".to_string()
            } else {
                conv.to_string()
            }),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    fn bot_msg(conv: &str, text: &str) -> wxlink_message::WatchedMessage {
        static LID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10_000);
        let id = LID.fetch_add(1, Ordering::Relaxed).to_string();
        bot_msg_with_id(conv, &id, text)
    }

    fn history_row(
        db: &str,
        local_id: &str,
        is_self: bool,
        create_time: i64,
        text: &str,
    ) -> wxlink_message::MessageRow {
        wxlink_message::MessageRow {
            db: db.to_string(),
            local_id: local_id.to_string(),
            sender_id: "2".into(),
            sender_name: "小林".into(),
            is_self,
            local_type: 1,
            create_time,
            body: String::new(),
            group_sender: None,
            kind: "text".into(),
            text: text.to_string(),
            error: None,
            sender_display: "小林".into(),
            sender_wxid: if is_self {
                "wxid_own".into()
            } else {
                "wxid_x".into()
            },
            quote_text: None,
        }
    }

    fn pause_guard(guard: &mut DllGuard) {
        guard.observe(
            DllSnapshot {
                pid: 1,
                path: "synthetic.dll".into(),
                size: 1,
                modified: None,
                sha256: "0".repeat(64),
            },
            LookupResult::NotFound { known: vec![] },
        );
    }

    /// 推一个略超 1.5s 连发合并窗口的未来 Tick，立刻触发 flush，单测零真实等待。
    fn flush_bot_window(e: &Engine) {
        if let Some(h) = &e.bot_handle {
            let now_unix = unix_now_secs();
            h.post_event(wxlink_assistant::session::SessionEvent::Tick {
                now: Instant::now() + Duration::from_millis(2100),
                now_unix: now_unix + 3,
            })
            .unwrap();
        }
    }

    fn collect_decisions(e: &mut Engine, want: usize, timeout_ms: u64) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut out = Vec::new();
        while Instant::now() < deadline {
            for o in e.drain_bot_io() {
                if let wxlink_engine::events::Output::Decision(v) = o {
                    out.push(v);
                }
            }
            if out.len() >= want {
                return out;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        out
    }

    fn wait_until(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cond()
    }

    /// 常驻状态机产生的 `SessionDecision` 事件固定 17 键（含 msg_key/db/local_id/draft_id/failure/context）。
    fn assert_supervisor_decision_keys(v: &Value) {
        let obj = v.as_object().expect("decision 必须是 JSON 对象");
        assert_eq!(obj.len(), 17, "decision 必须固定 17 个键: {v}");
        for k in [
            "action",
            "source",
            "target",
            "table",
            "text",
            "reply",
            "reason",
            "llm_ms",
            "seq",
            "db",
            "local_id",
            "msg_key",
            "trigger_keys",
            "job_id",
            "draft_id",
            "context",
            "failure",
        ] {
            assert!(obj.contains_key(k), "decision 缺键 {k}: {v}");
        }
    }

    fn guard_rule_cfg() -> BotConfig {
        BotConfig::parse(
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap()
    }

    /// 新契约：版本护栏只拦真发（send / bot_approve / bot live 统一走 execute_send），
    /// 不拦 dry-run 与草稿；MCP/legacy 额外表的消息不喂给 bot；全部经常驻 BotSupervisor 异步驱动。
    #[test]
    fn guard_pause_blocks_send_and_bot_with_guidance() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        pause_guard(&mut e.dll_guard);

        // 1) 底层 send_gate 与 WxError::code 保持 send_paused + 处理建议
        match e.send_gate() {
            Err(WxError::SendPaused { reason, guidance }) => {
                assert!(reason.contains("不在已适配列表"), "{reason}");
                assert!(guidance.contains("wxlink adapt"), "{guidance}");
            }
            other => panic!("暂停时发送闸门必须拒绝，实际 {other:?}"),
        }

        // 2) 手动真发 send(dry_run=false) 与协议层 Op::Send 返回 send_paused 错误码，且不触发常驻预热/底层发送
        match e.send("wxid_x", "hi", false) {
            Err(WxError::SendPaused { .. }) => {}
            other => panic!("send(dry_run=false) 在暂停时必须返回 send_paused，实际 {other:?}"),
        }
        assert_eq!(e.resident_ensure_calls, 0);
        let mut send_params = serde_json::Map::new();
        send_params.insert("target".into(), json!("wxid_x"));
        send_params.insert("text".into(), json!("hi"));
        send_params.insert("dry_run".into(), json!(false));
        let send_resp = crate::dispatch::dispatch_from(
            &mut e,
            &wxlink_ipc::Request {
                id: 11,
                v: PROTO_VERSION,
                op: wxlink_ipc::Op::Send.as_str().to_string(),
                params: send_params,
            },
            None,
        );
        assert!(!send_resp.ok);
        let send_err = send_resp.error.unwrap();
        assert_eq!(send_err.code, "send_paused");
        assert!(
            send_err.message.contains("wxlink adapt"),
            "{}",
            send_err.message
        );
        assert_eq!(e.resident_ensure_calls, 0);

        // 3) send(dry_run=true) 不被护栏拦截
        let dry_res = e.send("wxid_x", "hi", true);
        assert!(
            !matches!(dry_res, Err(WxError::SendPaused { .. })),
            "{dry_res:?}"
        );
        assert_eq!(e.resident_ensure_calls, 0);

        // 4) 草稿审批走 execute_send：护栏暂停拒绝且草稿退回 Pending 保留
        let d = e
            .drafts
            .push("wxid_x", "Msg_guard_demo", "hi", "pong", "exact", None);
        match e.bot_approve(d.id) {
            Err(WxError::SendPaused { .. }) => {}
            other => panic!("bot_approve 在暂停时必须返回 send_paused，实际 {other:?}"),
        }
        assert_eq!(e.drafts.list_fresh().unwrap().len(), 1);
        assert_eq!(e.resident_ensure_calls, 0);
        e.drafts.remove(d.id);

        // 5) 启动常驻 bot（dry-run），只挂在 MCP 订阅下的表只广播 message，不进 bot
        e.bot_set(true, Some(false)).unwrap();
        assert!(e.bot_handle.as_ref().unwrap().snapshot().running);
        let mcp_conv = "wxid_mcp_only_user";
        let mcp_table = wxlink_message::table_of(mcp_conv);
        e.watch_hub
            .set_subscriber("mcp:push", true, vec![mcp_table.clone()], Some(77))
            .unwrap();
        e.sync_watch_from_hub().unwrap();

        let mut mcp_out = Vec::new();
        e.process_event(&bot_msg(mcp_conv, "ping"), |o| mcp_out.push(o));
        assert!(
            matches!(mcp_out.as_slice(), [wxlink_engine::events::Output::Message(m)] if m["table"] == mcp_table),
            "只属于 MCP 订阅的表必须只立即产出 message: {mcp_out:?}"
        );
        std::thread::sleep(Duration::from_millis(40));
        for _ in 0..3 {
            e.drain_bot_io();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            e.bot_handle.as_ref().unwrap().snapshot().stats.received,
            0,
            "MCP 额外表绝不能喂给 bot"
        );
        assert_eq!(e.watch.seen, 1);

        // 6) 护栏暂停下 bot dry-run 照常异步生成 decision（process_event 立即只广播 message），且字段含 db/local_id
        let msg = bot_msg_with_id("wxid_x", "99", "ping");
        let mut direct = Vec::new();
        e.process_event(&msg, |o| direct.push(o));
        assert!(
            matches!(direct.as_slice(), [wxlink_engine::events::Output::Message(m)] if m["local_id"] == "99" && m["db"] == "message_0.db"),
            "process_event 必须立即只发 message，不等 LLM/决策: {direct:?}"
        );
        flush_bot_window(&e);
        let decs = collect_decisions(&mut e, 1, 3000);
        assert_eq!(decs.len(), 1, "应产出 1 条 dry_run decision: {decs:?}");
        let dv = &decs[0];
        assert_supervisor_decision_keys(dv);
        assert_eq!(dv["action"], "dry_run");
        assert_eq!(dv["source"], "exact");
        assert_eq!(dv["target"], "wxid_x");
        assert_eq!(dv["text"], "ping");
        assert_eq!(dv["reply"], "pong");
        assert!(dv["reason"].is_null());
        assert!(dv["seq"].is_null());
        assert_eq!(dv["msg_key"], format!("message_0.db|{}|99", msg.table));
        assert_eq!(dv["db"], "message_0.db");
        assert_eq!(dv["local_id"], "99");
        assert!(wait_until(2000, || {
            let s = e.bot_handle.as_ref().unwrap().snapshot().stats;
            s.dry_runs == 1 && s.failed == 0
        }));
        assert!(
            e.dll_guard.pause().is_some(),
            "dry-run 产出不能解除护栏暂停"
        );
        assert_eq!(e.resident_ensure_calls, 0);

        // 7) 护栏暂停下草稿模式照常入队并落盘（Draft 回执带 draft_id 给状态机计 drafted）
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        e.reload_config_with_meta().unwrap();
        let msg2 = bot_msg("wxid_x", "ping");
        e.process_event(&msg2, |_| {});
        flush_bot_window(&e);
        let decs = collect_decisions(&mut e, 1, 3000);
        assert_eq!(decs.len(), 1, "应产出 1 条 drafted decision: {decs:?}");
        let dv = &decs[0];
        assert_supervisor_decision_keys(dv);
        assert_eq!(dv["action"], "drafted");
        assert_eq!(dv["reply"], "pong");
        assert_eq!(dv["local_id"].as_str().unwrap(), msg2.local_id.as_str());
        assert_eq!(dv["db"], "message_0.db");
        let draft_id = dv["draft_id"].as_u64().expect("drafted 必须带 draft_id");
        assert!(wait_until(2000, || {
            e.bot_handle.as_ref().unwrap().snapshot().stats.drafted == 1
        }));
        let on_disk = DraftStore::new(e.drafts.path().to_path_buf())
            .list_fresh()
            .unwrap();
        assert_eq!(on_disk.len(), 1, "草稿在 decision 产出时已落盘可读");
        assert_eq!(on_disk[0].id, draft_id);
        assert_eq!(on_disk[0].source_conversation.as_deref(), Some("wxid_x"));
        assert_eq!(
            on_disk[0].msg_key.as_deref(),
            Some(format!("message_0.db|{}|{}", msg2.table, msg2.local_id).as_str())
        );
        assert_eq!(e.resident_ensure_calls, 0);

        // 8) bot live 真发走 execute_send 被护栏拦截：产出 failed 且 reason 带护栏原因与 wxlink adapt 指引
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = false\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        e.bot_set(true, Some(true)).unwrap();
        assert!(e.bot_handle.as_ref().unwrap().snapshot().live);
        let msg3 = bot_msg("wxid_x", "ping");
        e.process_event(&msg3, |_| {});
        flush_bot_window(&e);
        let decs = collect_decisions(&mut e, 1, 3000);
        assert_eq!(decs.len(), 1, "应产出 1 条 failed decision: {decs:?}");
        let fv = &decs[0];
        assert_supervisor_decision_keys(fv);
        assert_eq!(fv["action"], "failed");
        assert!(fv["seq"].is_null());
        assert_eq!(fv["local_id"].as_str().unwrap(), msg3.local_id.as_str());
        let reason = fv["reason"].as_str().unwrap_or("");
        assert!(
            reason.contains("不在已适配列表")
                && reason.contains("处理建议")
                && reason.contains("wxlink adapt"),
            "failed reason 必须带护栏原因与指引: {fv}"
        );
        assert!(wait_until(2000, || {
            let s = e.bot_handle.as_ref().unwrap().snapshot().stats;
            s.failed == 1 && s.sent == 0
        }));
        assert!(
            e.recorded_test_sends.is_empty(),
            "护栏拦截绝不能进入物理发送层"
        );
        assert_eq!(e.resident_ensure_calls, 0);

        let g = e.dll_guard.to_json();
        assert_eq!(g["paused"], true);
        assert_eq!(g["code"], "version_unmatched");
        e.bot_set(false, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_not_paused_allows_gate_and_status_is_clear() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        assert!(e.send_gate().is_ok());
        assert!(e.dll_guard.pause().is_none());
        e.bot_set(true, Some(false)).unwrap();
        let msg = bot_msg("wxid_x", "ping");
        e.process_event(&msg, |_| {});
        flush_bot_window(&e);
        let decs = collect_decisions(&mut e, 1, 3000);
        assert_eq!(decs.len(), 1, "{decs:?}");
        assert_eq!(decs[0]["action"], "dry_run");
        assert!(decs[0]["reason"].is_null());
        assert_eq!(e.resident_ensure_calls, 0);
        e.bot_set(false, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_get_reports_missing_file() {
        let e = engine();
        let err = e.config_get().unwrap_err();
        assert_eq!(err.code, "internal");
    }

    #[test]
    fn watch_hub_subscriptions_union_owner_races_and_restart_dedup() {
        let mut e = engine();
        let (tx, rx) = std::sync::mpsc::channel();
        e.attach_watch_cmd(tx);

        // legacy 订阅：即使传了 client_id 也不绑定连接，跨断连保留
        e.watch_set_for(true, vec!["Msg_a".into()], None, Some(11))
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(WatchCmd::Restart(t)) if t == vec!["Msg_a".to_string()]
        ));
        e.set_watch_alive_flag(Some(Arc::new(AtomicBool::new(true))));
        assert_eq!(e.watch_status()["running"], true);

        e.ensure_bot_watch(vec!["Msg_bot".into()]).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(WatchCmd::Restart(t)) if t == vec!["Msg_a".to_string(), "Msg_bot".to_string()]
        ));

        e.watch_set_for(
            true,
            vec!["Msg_a".into(), "Msg_b".into()],
            Some("mcp:push"),
            Some(100),
        )
        .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(WatchCmd::Restart(t)) if t == vec!["Msg_a".to_string(), "Msg_b".to_string(), "Msg_bot".to_string()]
        ));

        // 新增重叠目标订阅：订阅表变了但并集不变 -> 不重启底层监控
        e.watch_set_for(true, vec!["Msg_a".into()], Some("mcp:other"), Some(101))
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert_eq!(
            e.watch_status()["subscriptions"].as_array().unwrap().len(),
            4
        );
        assert_eq!(
            e.watch_status()["subscriptions"],
            json!([
                {"id": "bot", "targets": ["Msg_bot"]},
                {"id": "legacy", "targets": ["Msg_a"]},
                {"id": "mcp:other", "targets": ["Msg_a"]},
                {"id": "mcp:push", "targets": ["Msg_a", "Msg_b"]},
            ])
        );

        // MCP 竞态①：running=false 不校验请求来源 client_id，按订阅名移除
        e.watch_set_for(false, vec![], Some("mcp:other"), Some(999))
            .unwrap();
        assert_eq!(
            e.watch_status()["subscriptions"].as_array().unwrap().len(),
            3
        );
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        // MCP 竞态②：同一 subscriber upsert 把 owner_client 更新为本次 client_id
        e.watch_set_for(
            true,
            vec!["Msg_a".into(), "Msg_b".into()],
            Some("mcp:push"),
            Some(200),
        )
        .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        // 旧连接 100 断开但属主已是 200 -> mcp:push 保留；200 仍活跃也不影响其它订阅
        e.prune_disconnected_watch_clients(&[200]);
        assert_eq!(
            e.watch_status()["subscriptions"].as_array().unwrap().len(),
            3
        );
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        // 所有客户端断开：只删具名属主订阅 mcp:push，legacy 和 bot 保留
        e.prune_disconnected_watch_clients(&[]);
        assert!(matches!(
            rx.try_recv(),
            Ok(WatchCmd::Restart(t)) if t == vec!["Msg_a".to_string(), "Msg_bot".to_string()]
        ));
        assert_eq!(e.watch_status()["targets"], json!(["Msg_a", "Msg_bot"]));
        assert_eq!(
            e.watch_status()["subscriptions"],
            json!([
                {"id": "bot", "targets": ["Msg_bot"]},
                {"id": "legacy", "targets": ["Msg_a"]},
            ])
        );
        assert!(e
            .watch_set_for(true, vec!["Msg_x".into()], Some("bot"), None)
            .is_err());
    }

    #[test]
    fn bot_runtime_state_persistence_and_restore_rules() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-bot-state-pure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let p = dir.join("wxlink-bot-runtime.json");

        // 旧格式只有 live：targets 非空时沿用一次旧恢复行为
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, r#"{"live":true}"#).unwrap();
        let legacy = read_runtime_bot_state_from(&p);
        assert_eq!(
            legacy,
            BotRuntimeState {
                enabled: None,
                live: true
            }
        );
        assert!(should_auto_restore(&legacy, false));
        assert!(!should_auto_restore(&legacy, true));

        // 新格式 enabled=false 绝不自动恢复
        write_runtime_bot_state_to(
            &p,
            BotRuntimeState {
                enabled: Some(false),
                live: true,
            },
        );
        let stopped = read_runtime_bot_state_from(&p);
        assert_eq!(stopped.enabled, Some(false));
        assert!(stopped.live);
        assert!(!should_auto_restore(&stopped, false));
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(raw, json!({"enabled": false, "live": true}));

        // enabled=true 且 targets 非空才恢复
        write_runtime_bot_state_to(
            &p,
            BotRuntimeState {
                enabled: Some(true),
                live: false,
            },
        );
        let enabled = read_runtime_bot_state_from(&p);
        assert!(should_auto_restore(&enabled, false));
        assert!(!should_auto_restore(&enabled, true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_set_stop_releases_lease_after_runtime_and_keeps_other_watchers() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        e.watch_hub
            .set_subscriber("legacy", true, vec!["Msg_l".into()], None)
            .unwrap();
        e.watch_hub
            .set_subscriber("mcp:k", true, vec!["Msg_m".into()], Some(9))
            .unwrap();

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scope = format!("eng-stop-{}-{stamp}", std::process::id());
        e.bot_lease_test_scope = Some(scope.clone());

        // 走真实 bot_set(true) 拿租约、启动状态机、同步 WatchHub
        e.bot_set(true, Some(false)).unwrap();
        assert!(e.bot_handle.as_ref().unwrap().snapshot().running);
        assert!(e.bot_lease.is_some());
        e.bot_mute("wxid_x", Some(true), false).unwrap();

        // 主线程持锁期间其它线程拿不到同一作用域互斥
        let s1 = scope.clone();
        let busy = std::thread::spawn(move || {
            wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
                "standalone",
                &s1,
                &std::env::temp_dir(),
            )
            .unwrap()
            .is_none()
        })
        .join()
        .unwrap();
        assert!(busy, "持锁期间其它线程必须拿不到租约");

        let v = e.bot_set(false, Some(true)).unwrap();
        assert_eq!(v["running"], false);
        assert_eq!(v["live"], true);
        assert!(!e.bot_handle.as_ref().unwrap().snapshot().running);
        assert!(
            e.bot_lease.is_none(),
            "停止后必须释放租约，但常驻 supervisor 保留"
        );
        assert!(
            e.bot_supervisor.is_some(),
            "bot_set(false) 绝不销毁常驻 supervisor"
        );

        let st = read_runtime_bot_state_from(&e.bot_state_path());
        assert_eq!(
            st,
            BotRuntimeState {
                enabled: Some(false),
                live: true
            }
        );
        assert!(!e.auto_restore(), "enabled=false 手动停止后绝不自动恢复");

        let bs = e.bot_status();
        assert_eq!(bs["running"], false);
        assert_eq!(bs["live"], true, "停止态 live 不能硬编码 false");
        assert_eq!(bs["draft_mode"], true, "停止态 draft_mode 读配置文件");
        assert!(bs["llm_enabled"].is_null());
        assert!(bs["llm_disabled_reason"].is_null());
        assert_eq!(
            bs["muted_targets"],
            json!(["wxid_x"]),
            "v2 契约：静音跨停启保留"
        );
        assert_eq!(bs["source"]["watching"], false);
        assert_eq!(bs["source"]["subscribed_targets"], json!([]));
        assert_eq!(
            e.watch_status()["subscriptions"].as_array().unwrap().len(),
            2
        );
        assert_eq!(e.watch_status()["targets"], json!(["Msg_l", "Msg_m"]));

        // 停止态下 mood / mute 仍可操作
        let m = e
            .bot_mood("set_mood", "wxid_x", None, Some(88), None, None)
            .unwrap();
        assert_eq!(m["mood"], 88);
        assert_eq!(
            e.bot_mute("wxid_x", Some(false), false).unwrap()["muted"],
            false
        );

        // 租约互斥已真正释放：另一线程现在能拿到（Windows 同线程可重入，必须跨线程验证）
        let s2 = scope.clone();
        let reacquired = std::thread::spawn(move || {
            wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
                "standalone",
                &s2,
                &std::env::temp_dir(),
            )
            .unwrap()
            .is_some()
        })
        .join()
        .unwrap();
        assert!(reacquired, "bot_set(false) 后跨进程租约必须已释放");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_set_busy_lease_returns_bot_runner_busy_via_engine_and_dispatch() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        let scope = format!("eng-busy-{}", std::process::id());
        e.bot_lease_test_scope = Some(scope.clone());

        // 持有者必须在另一个线程（Windows 互斥锁同线程重入），模拟独立 bot 进程占锁
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let s_holder = scope.clone();
        let holder = std::thread::spawn(move || {
            let lease = wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
                "holder-test",
                &s_holder,
                &std::env::temp_dir(),
            )
            .unwrap()
            .expect("持有者线程首次抢租约成功");
            ready_tx.send(()).unwrap();
            done_rx.recv().unwrap();
            drop(lease);
        });
        ready_rx.recv().unwrap();

        match e.bot_set(true, Some(false)) {
            Err(err @ WxError::BotRunnerBusy { .. }) => {
                assert_eq!(err.code(), "bot_runner_busy");
                let info = crate::dispatch::map_error(&err);
                assert_eq!(info.code, "bot_runner_busy");
                assert!(
                    info.message.contains("kind=holder-test"),
                    "{}",
                    info.message
                );
            }
            other => panic!("租约被占时 bot_set(true) 必须返回 BotRunnerBusy，实际 {other:?}"),
        }

        // 协议层 Op::BotSet 同样映射为 bot_runner_busy（不被 internal 吞掉）
        let mut p = serde_json::Map::new();
        p.insert("running".into(), json!(true));
        p.insert("live".into(), json!(false));
        let resp = crate::dispatch::dispatch_from(
            &mut e,
            &wxlink_ipc::Request {
                id: 12,
                v: PROTO_VERSION,
                op: wxlink_ipc::Op::BotSet.as_str().to_string(),
                params: p,
            },
            None,
        );
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "bot_runner_busy");
        assert!(!e.bot_handle.as_ref().unwrap().snapshot().running);
        assert!(
            !e.bot_state_path().exists(),
            "启动失败绝不写 enabled=true 状态文件"
        );

        done_tx.send(()).unwrap();
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_config_invalid_bot_keeps_running_targets_but_applies_new_resident() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        e.bot_set(true, Some(false)).unwrap();

        // 新配置 parse_host 通过但 bot validate() 失败（targets/allow 空），resident 改为 true
        std::fs::write(&e.cfg_path, "targets = []\nallow = []\nresident = true\n").unwrap();
        let (changes, bot_targets, want_resident) = e.reload_config_with_meta().unwrap();
        assert!(
            want_resident,
            "want_resident 必须取 new.resident=true，不能被 bot 校验失败连坐回旧值"
        );
        assert_eq!(bot_targets, vec!["wxid_x".to_string()]);
        assert!(changes.iter().any(|c| c.contains("保持原参数")));
        assert_eq!(e.last_bot_cfg.targets, vec!["wxid_x".to_string()]);
        assert!(e.bot_handle.as_ref().unwrap().snapshot().running);

        // 落盘后立即应用的副作用入口：bot 运行时只更新 bot 订阅，不覆盖其它订阅
        e.watch_hub
            .set_subscriber("legacy", true, vec!["Msg_keep".into()], None)
            .unwrap();
        let _ = e.apply_config_runtime_effects(bot_targets, want_resident);
        assert!(e.watch_hub.bot_targets().contains("wxid_x"));
        assert!(e.watch_hub.targets_for("legacy").contains("Msg_keep"));

        // bot 停止时热重载绝不擅自拉起 bot 监控订阅
        e.bot_set(false, None).unwrap();
        assert!(e.watch_hub.bot_targets().is_empty());
        let _ = e.apply_config_runtime_effects(vec!["wxid_new".into()], false);
        assert!(e.watch_hub.bot_targets().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_rev_and_cas_base_rev_protect_concurrent_edits() {
        assert_eq!(config_rev("abc"), config_rev("abc"));
        assert_ne!(config_rev("abc"), config_rev("abd"));
        assert_eq!(config_rev("abc").len(), 16);

        let (mut e, dir) = drafts_engine();
        let initial = "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\n[keywords]\nping = \"pong\"\n";
        std::fs::write(&e.cfg_path, initial).unwrap();

        let g = e.config_get().unwrap();
        assert_eq!(g["valid"], true);
        assert_eq!(g["syntax_valid"], true);
        assert_eq!(g["bot_valid"], true);
        assert_eq!(g["bot_problems"], json!([]));
        assert_eq!(g["rev"].as_str().unwrap(), config_rev(initial));

        // 半成品 bot 字段：语法通过、bot_valid=false 并给 bot_problems；save=false 不做 base_rev 冲突判断
        let draft_only = "targets = []\nallow = []\nresident = true\n";
        let dry = e
            .config_set_with_base_rev(draft_only, false, Some("stale-rev"))
            .unwrap();
        assert_eq!(dry["saved"], false);
        assert_eq!(dry["valid"], true);
        assert_eq!(dry["syntax_valid"], true);
        assert_eq!(dry["bot_valid"], false);
        assert!(!dry["bot_problems"].as_array().unwrap().is_empty());
        assert!(dry.get("conflict").is_none());
        assert_eq!(std::fs::read_to_string(&e.cfg_path).unwrap(), initial);

        // 磁盘被外部改过：旧 base_rev 保存判 conflict:true，文件和 .bak 都不动
        let external = "targets = [\"wxid_y\"]\nallow = [\"wxid_y\"]\nresident = false\n[keywords]\nping = \"yo\"\n";
        std::fs::write(&e.cfg_path, external).unwrap();
        let rev0 = config_rev(initial);
        let conflict = e
            .config_set_with_base_rev(initial, true, Some(&rev0))
            .unwrap();
        assert_eq!(conflict["ok"], true);
        assert_eq!(conflict["saved"], false);
        assert_eq!(conflict["conflict"], true);
        assert_eq!(conflict["valid"], true);
        assert_eq!(conflict["current_rev"], config_rev(external));
        assert_eq!(conflict["rev"], config_rev(external));
        assert_eq!(std::fs::read_to_string(&e.cfg_path).unwrap(), external);
        let count_baks = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
                .count()
        };
        assert_eq!(count_baks(), 0, "冲突拒绝时绝不写 .bak");

        // 传匹配的最新 base_rev 正常原子保存，带新 rev 与旧字段 changes/names，并生成 .bak
        let latest_rev = conflict["current_rev"].as_str().unwrap().to_string();
        let saved = e
            .config_set_with_base_rev(initial, true, Some(&latest_rev))
            .unwrap();
        assert_eq!(saved["saved"], true);
        assert_eq!(saved["valid"], true);
        assert_eq!(saved["syntax_valid"], true);
        assert_eq!(saved["bot_valid"], true);
        assert_eq!(saved["rev"], config_rev(initial));
        assert!(saved.get("changes").is_some() && saved.get("names").is_some());
        assert_eq!(std::fs::read_to_string(&e.cfg_path).unwrap(), initial);
        assert_eq!(count_baks(), 1, "正常保存生成毫秒时间戳 .bak");

        // 不传 base_rev 兼容旧覆盖行为
        let saved_legacy = e.config_set(initial, true).unwrap();
        assert_eq!(saved_legacy["saved"], true);

        // 语法/类型错误不落盘，syntax_valid=false / bot_valid=false / bot_problems=[]
        let before_bad = std::fs::read_to_string(&e.cfg_path).unwrap();
        let bad = e
            .config_set_with_base_rev("targets = \"bad\"", true, Some(&config_rev(&before_bad)))
            .unwrap();
        assert_eq!(bad["saved"], false);
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["syntax_valid"], false);
        assert_eq!(bad["bot_valid"], false);
        assert_eq!(bad["bot_problems"], json!([]));
        assert_eq!(std::fs::read_to_string(&e.cfg_path).unwrap(), before_bad);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_template_is_readable_but_strict_bot_load_rejects_it() {
        let dir = std::env::temp_dir().join(format!("wxlink-default-tpl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("c.toml");
        std::fs::write(
            &p,
            "targets = []\nallow = []\ndraft_mode = true\nresident = false\n",
        )
        .unwrap();
        assert!(BotConfig::load_host(&p).is_ok());
        assert!(BotConfig::load(&p).is_err());
        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut e = Engine::new(p, clients);
        assert!(!e.auto_restore());
        assert!(e.load_allow().is_empty());
        assert_eq!(e.config_get().unwrap()["valid"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_set_rejects_invalid_without_writing() {
        // 字段类型错误绝不能落盘；空 targets/allow 属于允许保存的“未启用 bot”宿主配置。
        let dir = std::env::temp_dir().join(format!("wxlink-engine-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("c.toml");
        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut e = Engine::new(p.clone(), clients);

        let v = e
            .config_set("targets = \"not-a-list\"", true)
            .expect("校验失败是正常结果，不是协议错误");
        assert_eq!(v["valid"], false, "必须明确告诉客户端不合法");
        assert_eq!(v["saved"], false);
        let problems = v["problems"].as_array().expect("必须逐条给出问题");
        assert!(!problems.is_empty());
        assert!(
            problems
                .iter()
                .any(|p| p.as_str().unwrap_or("").contains("targets")),
            "问题里要指出是哪个字段: {problems:?}"
        );
        assert!(!p.exists(), "校验失败不能落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_problems_parses_numbered_list() {
        let text = "配置有问题：
  1. targets 不能为空
  2. allow 不能为空
";
        let p = split_problems(text);
        assert_eq!(p.len(), 2, "标题行不该算一条: {p:?}");
        assert_eq!(p[0], "targets 不能为空", "序号要去掉，只留内容");
        assert_eq!(p[1], "allow 不能为空");
    }

    #[test]
    fn split_problems_parses_bullet_list() {
        // 结构检查（config_check）用的是 • 而不是数字
        let text = "配置结构有问题：
  • 第 3 行：fallback 写在了 [keywords] 里
";
        let p = split_problems(text);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("fallback"), "{p:?}");
        assert!(!p[0].starts_with('•'), "项目符号要去掉");
    }

    #[test]
    fn split_problems_never_returns_empty() {
        // 解析不出条目时必须至少给一条原文 —— 否则客户端会显示「失败了但没有原因」
        let p = split_problems("某个完全没格式的错误");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0], "某个完全没格式的错误");

        // 全是空行也不能返回空
        assert_eq!(split_problems("\n\n  \n").len(), 1);
    }

    #[test]
    fn config_set_dry_validation_does_not_write() {
        let dir = std::env::temp_dir().join(format!("wxlink-engine-dry-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("c.toml");
        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut e = Engine::new(p.clone(), clients);

        let valid = "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nfallback = \"嗯\"\n";
        let v = e.config_set(valid, false).expect("应当校验通过");
        assert_eq!(v["saved"], false);
        assert!(!p.exists(), "save=false 时不许写文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_test_offline_renders_system_and_matches_rules() {
        let dir =
            std::env::temp_dir().join(format!("wxlink-engine-preview-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("c.toml");
        std::fs::write(
            &p,
            "targets = [\"wxid_u\"]\nallow = [\"wxid_u\"]\nfallback = \"嗯呢\"\n[keywords]\n\"ping\" = \"pong\"\n",
        )
        .unwrap();
        let clients = Arc::new(Mutex::new(Vec::new()));
        let e = Engine::new(p.clone(), clients);

        // 用没有成员 ID 的群消息，避免私聊预览加载本机 bot-state.json。
        let r = e
            .bot_test("demo@chatroom", "ping", Some("小满"), Some(true))
            .unwrap();
        assert_eq!(r["reply"], "pong");
        assert_eq!(r["source"], "exact");
        assert_eq!(r["speaker"], "小满");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_start_offline_completes_and_emits_event() {
        let dir = std::env::temp_dir().join(format!("wxlink-engine-exp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("src.db");
        let out_html = dir.join("out.html");
        {
            use wxlink_core::export_fmt::{ExportBundleMeta, ExportRecord};
            let meta = ExportBundleMeta {
                schema_version: 2,
                session_wxid: "wxid_demo".into(),
                session_display: "演示好友".into(),
                table_name: "Msg_demo".into(),
                ..Default::default()
            };
            let rec = ExportRecord {
                shard: "message_0.db".into(),
                local_id: "1".into(),
                sort_seq: 1,
                create_time: 1700000000,
                time_text: "2023-11-15 06:13:20".into(),
                local_type: 1,
                kind: "text".into(),
                is_self: false,
                sender_id: "2".into(),
                sender_wxid: "wxid_demo".into(),
                sender_display: "演示好友".into(),
                text: "测试离线异步导出".into(),
                quote_text: None,
                detail: Default::default(),
                media: None,
                error: None,
            };
            wxlink_core::export::write_decoded_sqlite(&db, &meta, &[rec]).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<str>>(64);
        let clients = Arc::new(Mutex::new(vec![ClientHandle { id: 1, tx }]));
        let mut e = Engine::new(dir.join("c.toml"), clients);
        let res = e
            .export_start(ExportOptions {
                format: ExportFormat::Html,
                out_path: out_html.clone(),
                from_db: Some(db),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res["running"], true);

        // 等待后台线程完成
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let st = e.export_status();
            if st["running"] == false {
                assert_eq!(st["stage"], "done");
                assert_eq!(st["last_report"]["total_rows"], 1);
                break;
            }
            assert!(Instant::now() < deadline, "后台导出超时");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut saw_export_event = false;
        while let Ok(raw) = rx.try_recv() {
            let ev: Event = serde_json::from_str(&raw).expect("导出事件应为合法 Event JSON");
            if ev.event == event::EXPORT {
                saw_export_event = true;
            }
        }
        assert!(saw_export_event);
        assert!(out_html.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_get_and_validate_include_cached_session_names() {
        let dir = std::env::temp_dir().join(format!("wxlink-engine-names-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("c.toml");
        std::fs::write(
            &cfg_path,
            "targets = [\"wxid_cached_a\"]\nallow = [\"90000000001@chatroom\"]\nfallback = \"嗯呢\"\n",
        )
        .unwrap();
        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut e = Engine::new(cfg_path, clients);
        lock_cache(&e.cache).store_with_meta(
            wxlink_core::discover::Discovery {
                sessions: vec![
                    wxlink_core::discover::ActiveSession {
                        username: "wxid_cached_a".into(),
                        display: "阿澈".into(),
                        is_group: false,
                        table: "Msg_a".into(),
                        last_time: 10,
                        last_id: 1,
                        dbs: vec![],
                        total: 1,
                    },
                    wxlink_core::discover::ActiveSession {
                        username: "90000000001@chatroom".into(),
                        display: "示例群（7）".into(),
                        is_group: true,
                        table: "Msg_r".into(),
                        last_time: 9,
                        last_id: 1,
                        dbs: vec![],
                        total: 1,
                    },
                ],
                tables_scanned: 2,
                resolved: 2,
                failed_dbs: vec![],
                closed_dbs: vec![],
            },
            10,
            200,
            false,
        );
        let g = e.config_get().unwrap();
        assert_eq!(g["valid"], true);
        assert_eq!(g["names"]["wxid_cached_a"], "阿澈");
        assert_eq!(g["names"]["90000000001@chatroom"], "示例群（7）");
        let v = e
            .config_set(
                "targets = [\"wxid_cached_a\"]\nallow = [\"90000000001@chatroom\"]\nfallback = \"嗯呢\"\n",
                false,
            )
            .unwrap();
        assert_eq!(v["valid"], true);
        assert_eq!(v["names"]["wxid_cached_a"], "阿澈");
        assert_eq!(v["names"]["90000000001@chatroom"], "示例群（7）");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // -----------------------------------------------------------------------
    // BotSupervisor 常驻接入与阶段 3/4 接口收口测试
    // -----------------------------------------------------------------------

    fn llm_section(enabled: bool, extra: &str) -> String {
        format!(
            "[llm]\nenabled = {enabled}\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"test-key\"\nmodel = \"test-model\"\nsystem_prompt = \"\"\ntimeout_secs = 5\nmax_tokens = 128\n{extra}\n"
        )
    }

    fn fake_send_ok_seq(
        _e: &mut Engine,
        t: &str,
        x: &str,
    ) -> Result<wxlink_core::service::SendOutcome, WxError> {
        Ok(wxlink_core::service::SendOutcome {
            ok: true,
            target: t.to_string(),
            wxid: t.to_string(),
            text: x.to_string(),
            seq: Some(8888),
        })
    }

    fn ok_completion(text: &str, ms: u64) -> Result<CompletionResponse, SessionFailure> {
        Ok(CompletionResponse {
            text: text.to_string(),
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            elapsed_ms: ms,
            chunks: 1,
        })
    }

    fn sample_draft(created_at: u64, msg_key: Option<&str>) -> Draft {
        Draft {
            id: 1,
            target: "wxid_x".to_string(),
            table: "Msg_t".to_string(),
            incoming_text: "原消息".to_string(),
            reply: "候选回复".to_string(),
            segments: Vec::new(),
            source: "llm".to_string(),
            llm_ms: Some(50),
            created_at,
            msg_key: msg_key.map(str::to_string),
            source_conversation: Some("wxid_x".to_string()),
            account_id: Some("wxid_own".to_string()),
            speaker_id: None,
            speaker_name: Some("小林".to_string()),
            trigger_texts: Vec::new(),
            status: wxlink_assistant::draft::DraftStatus::Pending,
            last_error: None,
            updated_at: created_at,
        }
    }

    #[test]
    fn session_decision_json_extracts_db_local_id_and_keeps_17_keys() {
        let d = SessionDecision {
            action: "replied".to_string(),
            source: "llm".to_string(),
            target: Some("wxid_x".to_string()),
            table: String::new(),
            text: "触发原文".to_string(),
            reply: Some("回复文本".to_string()),
            reason: None,
            llm_ms: Some(88),
            seq: Some(20246),
            msg_key: Some("message_2.db|Msg_abc|314".to_string()),
            trigger_keys: vec![
                "message_2.db|Msg_abc|314".to_string(),
                "message_2.db|Msg_abc|315".to_string(),
            ],
            job_id: Some(7),
            draft_id: None,
            context: Some(ContextPlanStats::default()),
            failure: Some(SessionFailure::new("timeout", "上游超时")),
            agent_steps: None,
            tools_used: Vec::new(),
        };
        let v = session_decision_value(&d);
        assert_supervisor_decision_keys(&v);
        assert_eq!(v["db"], "message_2.db");
        assert_eq!(v["local_id"], "314");
        assert_eq!(v["msg_key"], "message_2.db|Msg_abc|314");
        assert_eq!(v["table"], "Msg_abc", "d.table 为空时从 msg_key 第二段补齐");
        assert_eq!(v["text"], "触发原文");
        assert_eq!(v["reply"], "回复文本");
        assert_eq!(v["job_id"], 7);
        assert!(v["context"].is_object());
        assert_eq!(v["failure"]["kind"], "timeout");

        // msg_key 缺失时回退首个 trigger_keys；两者皆无或格式坏时 db/local_id/msg_key 都给 null
        let mut d2 = d.clone();
        d2.msg_key = None;
        d2.table = "Msg_own".to_string();
        let v2 = session_decision_value(&d2);
        assert_eq!(v2["msg_key"], "message_2.db|Msg_abc|314");
        assert_eq!(v2["db"], "message_2.db");
        assert_eq!(v2["local_id"], "314");
        assert_eq!(v2["table"], "Msg_own");

        let mut d3 = d2;
        d3.trigger_keys = Vec::new();
        d3.msg_key = Some("broken_key_without_bars".to_string());
        let v3 = session_decision_value(&d3);
        assert!(v3["db"].is_null() && v3["local_id"].is_null());
        assert_eq!(v3["msg_key"], "broken_key_without_bars");

        // 保证原有 guard_rule_cfg 辅助仍被覆盖使用
        assert_eq!(
            guard_rule_cfg().keywords.get("ping").map(String::as_str),
            Some("pong")
        );
    }

    #[test]
    fn newer_incoming_pure_function_handles_same_second_and_cross_db() {
        let d = sample_draft(1000, Some("message_1.db|Msg_t|10"));
        let rows = vec![
            history_row("message_1.db", "10", false, 1000, "源消息本身"),
            history_row("message_1.db", "11", false, 1000, "同秒同库下一条"),
            history_row("message_1.db", "9", false, 1000, "同秒同库更小local_id不算"),
            history_row("message_2.db", "50", false, 1000, "跨库同秒不误比local_id"),
            history_row("message_1.db", "12", true, 2000, "bot自己发的消息不计"),
            history_row("message_2.db", "3", false, 1005, "之后时间的新消息计入"),
        ];
        assert_eq!(
            newer_incoming_from_rows(&rows, &d),
            2,
            "只计同库同秒后续与更晚时间的对方消息"
        );

        let legacy = sample_draft(1000, None);
        assert_eq!(
            newer_incoming_from_rows(&rows, &legacy),
            1,
            "老草稿无 msg_key 时按 create_time > created_at 且非自己消息计"
        );
    }

    #[test]
    fn newer_incoming_stamps_match_rows_fuzz_10000() {
        struct SplitMix64(u64);
        impl SplitMix64 {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }

            fn below(&mut self, n: u64) -> u64 {
                self.next_u64() % n
            }
        }

        fn gen_lid(rng: &mut SplitMix64, lids: &[&str]) -> String {
            if rng.below(3) == 0 {
                format!("{}", rng.below(5000))
            } else {
                lids[rng.below(lids.len() as u64) as usize].to_string()
            }
        }

        let mut rng = SplitMix64(0xD1B5_4A32_D192_ED03);
        let dbs = [
            "message_0.db",
            "message_1.db",
            "message_2.db",
            "message_10.db",
        ];
        let lids = [
            "0",
            "1",
            "2",
            "9",
            "10",
            "11",
            "12",
            "100",
            "0012",
            " 12 ",
            "+13",
            "-3",
            "abc",
            "",
            "18446744073709551615",
            "18446744073709551616",
        ];

        for case_idx in 0..2_000usize {
            let base_time = if case_idx % 97 == 0 {
                0
            } else if case_idx % 89 == 0 {
                u64::MAX
            } else {
                1_700_000_000u64 + rng.below(7)
            };
            let msg_key_owned: Option<String> = match rng.below(12) {
                0..=2 => None,
                3 => Some("broken_key_without_bars".to_string()),
                4 => Some("message_0.db||12".to_string()),
                5 => Some("message_0.db|Msg_t|".to_string()),
                6 => Some("message_0.db|Msg_t|12|extra".to_string()),
                _ => Some(format!(
                    "{}|Msg_t|{}",
                    dbs[rng.below(dbs.len() as u64) as usize],
                    gen_lid(&mut rng, &lids)
                )),
            };
            let d = sample_draft(base_time, msg_key_owned.as_deref());
            let row_count = rng.below(64) as usize;
            let mut rows = Vec::with_capacity(row_count);
            for _ in 0..row_count {
                let db = dbs[rng.below(dbs.len() as u64) as usize];
                let lid = gen_lid(&mut rng, &lids);
                let is_self = rng.below(3) == 0;
                let ct = 1_700_000_000i64 + rng.below(10) as i64 - 1;
                rows.push(history_row(db, &lid, is_self, ct, "随机正文不应影响计数"));
            }
            let stamps: Vec<TurnStamp> = rows
                .iter()
                .map(|row| TurnStamp {
                    db: row.db.clone(),
                    local_id: row.local_id.clone(),
                    create_time: row.create_time,
                    is_self: row.is_self,
                })
                .collect();
            let from_rows = newer_incoming_from_rows(&rows, &d);
            let from_stamps = newer_incoming_from_stamps(&stamps, &d);
            assert_eq!(
                from_rows, from_stamps,
                "第 {case_idx} 组随机输入新旧计数路径必须完全一致"
            );
            if case_idx % 50 == 0 {
                let mut reversed = stamps.clone();
                reversed.reverse();
                assert_eq!(
                    newer_incoming_from_stamps(&reversed, &d),
                    from_stamps,
                    "计数结果与行排列顺序无关"
                );
            }
        }
    }

    #[test]
    fn bot_drafts_turn_stamps_test_history_limit_and_error_semantics() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nfallback = \"嗯\"\n",
        )
        .unwrap();
        let d = e
            .drafts
            .push_rich(wxlink_assistant::draft::NewDraft {
                target: "wxid_x".into(),
                table: "Msg_t".into(),
                incoming_text: "hi".into(),
                reply: "draft reply".into(),
                segments: Vec::new(),
                source: "llm".into(),
                llm_ms: None,
                msg_key: Some("message_0.db|Msg_t|40".into()),
                source_conversation: Some("wxid_x".into()),
                account_id: None,
                speaker_id: None,
                speaker_name: None,
                trigger_texts: Vec::new(),
            })
            .unwrap();
        let now = d.created_at as i64;
        let all_rows: Vec<wxlink_message::MessageRow> = (0..150i64)
            .map(|i| {
                let db = if i % 3 == 0 {
                    "message_1.db"
                } else {
                    "message_0.db"
                };
                let lid = format!("{}", i + 1);
                let is_self = i % 7 == 0;
                let ct = now - 60 + (i % 30);
                history_row(db, &lid, is_self, ct, "正文甲")
            })
            .collect();
        e.set_test_history("wxid_x", all_rows.clone());

        let stamps100 = e.read_turn_stamps("wxid_x", 100).unwrap();
        assert_eq!(stamps100.len(), 100);
        for (st, row) in stamps100.iter().zip(all_rows[50..].iter()) {
            assert_eq!(
                (
                    st.db.as_str(),
                    st.local_id.as_str(),
                    st.create_time,
                    st.is_self
                ),
                (
                    row.db.as_str(),
                    row.local_id.as_str(),
                    row.create_time,
                    row.is_self
                ),
                "test_history 轻量映射必须保留尾部截尾与原四字段"
            );
        }
        assert!(e.read_turn_stamps("wxid_x", 0).unwrap().is_empty());
        assert_eq!(
            e.read_turn_stamps("wxid_x", 500).unwrap().len(),
            all_rows.len()
        );

        let tail100 = &all_rows[all_rows.len() - 100..];
        let expected_from_rows = newer_incoming_from_rows(tail100, &d);
        let expected_from_stamps = newer_incoming_from_stamps(&stamps100, &d);
        assert_eq!(expected_from_rows, expected_from_stamps);

        let v = e.bot_drafts();
        assert_eq!(v["draft_mode"], true);
        assert_eq!(
            v["drafts"][0]["newer_incoming_count"].as_u64(),
            Some(expected_from_rows)
        );

        e.set_test_history_error("wxid_x", "测试模拟读库失败");
        assert!(e.read_turn_stamps("wxid_x", 100).is_err());
        let v_err = e.bot_drafts();
        assert_eq!(v_err["drafts"][0]["newer_incoming_count"].as_u64(), Some(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_drafts_computes_newer_count_and_stale_from_history() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nfallback = \"嗯\"\n",
        )
        .unwrap();
        let d = e
            .drafts
            .push_rich(wxlink_assistant::draft::NewDraft {
                target: "wxid_x".into(),
                table: "Msg_t".into(),
                incoming_text: "hi".into(),
                reply: "draft reply".into(),
                segments: Vec::new(),
                source: "llm".into(),
                llm_ms: None,
                msg_key: Some("message_0.db|Msg_t|10".into()),
                source_conversation: Some("wxid_x".into()),
                account_id: None,
                speaker_id: None,
                speaker_name: None,
                trigger_texts: Vec::new(),
            })
            .unwrap();
        let now = d.created_at as i64;
        e.set_test_history(
            "wxid_x",
            vec![
                history_row("message_0.db", "11", false, now, "后一条"),
                history_row("message_0.db", "12", false, now + 1, "后二条"),
            ],
        );
        let v = e.bot_drafts();
        assert_eq!(v["draft_mode"], true);
        assert_eq!(v["drafts"][0]["newer_incoming_count"], 2);
        assert_eq!(v["drafts"][0]["stale"], false);
        assert_eq!(v["drafts"][0]["last_error"], Value::Null);

        e.set_test_history(
            "wxid_x",
            vec![
                history_row("message_0.db", "11", false, now, "后一"),
                history_row("message_0.db", "12", false, now + 1, "后二"),
                history_row("message_0.db", "13", false, now + 2, "后三"),
            ],
        );
        let v2 = e.bot_drafts();
        assert_eq!(v2["drafts"][0]["newer_incoming_count"], 3);
        assert_eq!(
            v2["drafts"][0]["stale"], true,
            "newer>=3 时 stale=true（仅提示不阻止审批）"
        );

        // 历史读失败时 newer=0 但接口不报错
        e.set_test_history_error("wxid_x", "测试模拟读库失败");
        let v3 = e.bot_drafts();
        assert_eq!(v3["ok"], true);
        assert_eq!(v3["drafts"][0]["newer_incoming_count"], 0);
        assert!(v3["drafts"][0]["stale"].is_boolean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_set_rejects_invalid_config_and_orphan_recovery_runs_once_per_process() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(&e.cfg_path, "targets = []\nallow = []\nresident = false\n").unwrap();
        assert!(
            e.bot_set(true, Some(false)).is_err(),
            "空 targets/allow 不能启动 bot"
        );
        assert!(!e.bot_handle.as_ref().unwrap().snapshot().running);
        assert!(!e.bot_state_path().exists());

        // 预置一条残留的 Approving 草稿（模拟上次进程发送途中退出）
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\ndraft_mode = true\nresident = false\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        let orphan = e.drafts.push("wxid_x", "Msg_a", "hi", "old", "llm", None);
        e.drafts.claim_for_approve(orphan.id).unwrap();
        assert_eq!(
            e.drafts.list_fresh().unwrap()[0].status.as_str(),
            "approving"
        );

        e.bot_set(true, Some(false)).unwrap();
        let fresh = e.drafts.list_fresh().unwrap();
        assert_eq!(
            fresh[0].status.as_str(),
            "pending",
            "首次拿租约应把孤儿 Approving 恢复为 pending"
        );
        assert_eq!(
            fresh[0].last_error.as_deref(),
            Some(wxlink_assistant::draft::ORPHAN_CLAIM_WARNING)
        );

        // 本进程运行中新产生一笔正常认领的 Approving：反复 bot_set(true) 绝不能把它当孤儿退回！
        let inflight = e.drafts.push("wxid_x", "Msg_a", "hi2", "now", "llm", None);
        e.drafts.claim_for_approve(inflight.id).unwrap();
        e.bot_set(true, Some(true)).unwrap();
        e.bot_set(false, None).unwrap();
        e.bot_set(true, Some(false)).unwrap();
        let fresh2 = e.drafts.list_fresh().unwrap();
        assert_eq!(fresh2.len(), 2);
        assert_eq!(
            fresh2
                .iter()
                .find(|d| d.id == inflight.id)
                .unwrap()
                .status
                .as_str(),
            "approving",
            "同进程再次启停绝不能重置正在审批的 Approving 草稿"
        );
        e.bot_set(false, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_mute_and_bot_mood_work_while_stopped_with_full_contract() {
        let (mut e, dir) = drafts_engine();
        assert_eq!(e.bot_status()["running"], false);

        // bot_mute 不要求 bot running
        let m = e.bot_mute("wxid_a", Some(true), false).unwrap();
        assert_eq!(m["ok"], true);
        assert_eq!(m["muted"], true);
        assert_eq!(m["muted_targets"], json!(["wxid_a"]));
        assert!(m["takeovers"].is_array());
        assert_eq!(
            e.bot_mute("wxid_a", None, true).unwrap()["target"],
            "wxid_a"
        );
        assert!(e.bot_mute("  ", Some(true), false).is_err());
        assert_eq!(
            e.bot_mute("wxid_a", Some(false), false).unwrap()["muted"],
            false
        );

        // bot_mood 走常驻 MoodStore
        assert_eq!(
            e.bot_mood("list", "", None, None, None, None).unwrap()["users"],
            json!([])
        );
        assert_eq!(
            e.bot_mood("get", "  ", None, None, None, None).unwrap()["users"],
            json!([])
        );

        // 纯 get 不存在的 target 返回默认视图但不往账本插入默认用户
        let g = e
            .bot_mood("get", "wxid_never_seen", None, None, None, None)
            .unwrap();
        assert_eq!(g["ok"], true);
        for k in [
            "target",
            "mood",
            "tone",
            "nickname",
            "intimacy",
            "last_reason",
            "updated_at",
            "dims",
            "facts",
        ] {
            assert!(g.get(k).is_some(), "MoodEntryView 缺字段 {k}: {g}");
        }
        assert_eq!(
            e.bot_mood("list", "", None, None, None, None).unwrap()["users"],
            json!([]),
            "get 不得往账本插入默认用户"
        );

        e.bot_mood("set_nickname", "wxid_a", Some("阿宝"), None, None, None)
            .unwrap();
        let f = e
            .bot_mood(
                "add_fact",
                "wxid_a",
                None,
                None,
                Some("喜欢周末去爬山"),
                None,
            )
            .unwrap();
        assert_eq!(f["facts"], json!(["喜欢周末去爬山"]));
        assert_eq!(f["nickname"], "阿宝");

        let err = e
            .bot_mood("add_fact", "wxid_a", None, None, Some("短"), None)
            .unwrap_err();
        assert!(err.to_string().contains("4"), "{err}");
        assert!(e
            .bot_mood("set_nickname", "wxid_a", None, None, None, None)
            .is_err());
        assert!(e
            .bot_mood("set_mood", "wxid_a", None, None, None, None)
            .is_err());
        assert!(e
            .bot_mood("remove_fact", "wxid_a", None, None, None, Some(99))
            .is_err());
        assert!(e
            .bot_mood("unknown_act", "wxid_a", None, None, None, None)
            .is_err());

        assert_eq!(
            e.bot_mood("set_mood", "wxid_a", None, Some(500), None, None)
                .unwrap()["mood"],
            100
        );
        e.bot_mood("remove_fact", "wxid_a", None, None, None, Some(0))
            .unwrap();
        let list = e.bot_mood("list", "", None, None, None, None).unwrap();
        let users = list["users"].as_array().unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["target"], "wxid_a");
        assert_eq!(users[0]["nickname"], "阿宝");
        assert_eq!(users[0]["facts_count"], 0);

        // 磁盘落盘验证：重新打开同一 mood_path 文件能读到（证明落盘到实例路径而非全局默认文件）
        let reopened = MoodStore::open(&e.mood_path);
        assert_eq!(reopened.get("wxid_a").nickname, "阿宝");

        e.bot_mood("reset", "wxid_a", None, None, None, None)
            .unwrap();
        let after_reset = e.bot_mood("get", "wxid_a", None, None, None, None).unwrap();
        assert_eq!(after_reset["nickname"], "");
        assert_eq!(after_reset["facts"], json!([]));
        assert_eq!(
            e.bot_mood("list", "", None, None, None, None).unwrap()["users"],
            json!([])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_approve_edited_text_full_chain_and_approving_guards() {
        let (mut e, dir) = drafts_engine();
        let mut toml = String::from(
            "targets = [\"wxid_peer\"]\nallow = [\"wxid_peer\"]\ndraft_mode = true\nresident = false\nfallback = \"静态兜底\"\n",
        );
        toml.push_str(&llm_section(true, ""));
        std::fs::write(&e.cfg_path, &toml).unwrap();
        // 停止态也把含 [llm] 的配置同步进常驻 supervisor，验证批准草稿即使 bot 停止也触发心情 judge。
        e.reload_config_with_meta().unwrap();
        assert!(!e.bot_handle.as_ref().unwrap().snapshot().running);

        let judge_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let jc = Arc::clone(&judge_calls);
        let cc = Arc::clone(&chat_calls);
        let hook = wxlink_bot::supervisor::FnModelExecutor::new(move |_r: CompletionRequest, _c: CancelFlag| {
            cc.fetch_add(1, Ordering::SeqCst);
            ok_completion("主回复不应在 judge 测试里被调用", 10)
        })
        .with_judge(move |_r: CompletionRequest, _c: CancelFlag| {
            jc.fetch_add(1, Ordering::SeqCst);
            ok_completion("{\"moodDelta\": 8, \"reason\": \"聊得投机\", \"memory_fact\": \"对方喜欢摄影\", \"nickname\": \"\"}", 5)
        });
        e.set_model_hook(Some(Arc::new(hook)));
        e.set_test_send_hook(Some(fake_send_ok_seq));

        let d = e
            .drafts
            .push_rich(wxlink_assistant::draft::NewDraft {
                target: "wxid_peer".into(),
                table: "Msg_peer".into(),
                incoming_text: "周末去拍照吗".into(),
                reply: "好呀".into(),
                segments: Vec::new(),
                source: "llm".into(),
                llm_ms: Some(321),
                msg_key: Some("message_0.db|Msg_peer|42".into()),
                source_conversation: Some("wxid_peer".into()),
                account_id: Some("wxid_own".into()),
                speaker_id: None,
                speaker_name: Some("小林".into()),
                trigger_texts: vec!["周末去拍照吗".into()],
            })
            .unwrap();

        // 空白 edited_text 在认领前拒绝，状态与物理发送次数都不变
        let err = e.bot_approve_with(d.id, Some("   \n".into())).unwrap_err();
        assert!(err.to_string().contains("不能为空"), "{err}");
        assert_eq!(e.drafts.list_fresh().unwrap()[0].status.as_str(), "pending");

        // dispatch 层参数校验：非字符串与空白 edited_text 都给 bad_params，绝不改草稿状态
        for bad_val in [json!(123), json!("   "), json!([1])] {
            let mut p = serde_json::Map::new();
            p.insert("draft_id".into(), json!(d.id));
            p.insert("edited_text".into(), bad_val);
            let resp = crate::dispatch::dispatch_from(
                &mut e,
                &wxlink_ipc::Request {
                    id: 88,
                    v: PROTO_VERSION,
                    op: wxlink_ipc::Op::BotApprove.as_str().to_string(),
                    params: p,
                },
                None,
            );
            assert!(!resp.ok);
            assert_eq!(resp.error.unwrap().code, "bad_params");
        }
        assert!(e.recorded_test_sends.is_empty());

        // 手工模拟另一实例已认领 Approving：重复 approve 与 reject 都拒绝
        e.drafts.claim_for_approve(d.id).unwrap();
        let dup = e.bot_approve(d.id).unwrap_err();
        assert!(dup.to_string().contains("正在审批发送中"), "{dup}");
        let rej_busy = e.bot_reject(d.id).unwrap_err();
        assert!(
            rej_busy.to_string().contains("正在审批发送中"),
            "{rej_busy}"
        );
        assert!(e.recorded_test_sends.is_empty());
        e.drafts.rollback_approve(d.id, "测试复位").unwrap();

        // 正式带改字批准：claim -> 改字后真发 -> 出队 -> replied 广播（带 db/local_id/draft_id）-> judge 更新心情
        let out = e
            .bot_approve_with(d.id, Some("  带相机，走起！  ".into()))
            .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["id"], d.id);
        assert_eq!(out["remaining"], 0);
        assert_eq!(out["seq"], 8888);
        assert_eq!(out["text"], "带相机，走起！");
        assert_eq!(out["wxid"], "wxid_peer");
        assert_eq!(out["target"], "wxid_peer");
        assert!(
            e.drafts.list_fresh().unwrap().is_empty(),
            "成功后磁盘草稿必须出队"
        );
        assert_eq!(
            e.recorded_test_sends,
            vec![("wxid_peer".to_string(), "带相机，走起！".to_string())]
        );

        let mut replied = None;
        for o in e.drain_bot_io() {
            if let wxlink_engine::events::Output::Decision(v) = o {
                assert_supervisor_decision_keys(&v);
                if v["action"] == "replied" {
                    replied = Some(v);
                }
            }
        }
        let rv = replied.expect("审批成功必须广播 action=replied 的 decision");
        assert_eq!(rv["draft_id"], d.id);
        assert_eq!(rv["db"], "message_0.db");
        assert_eq!(rv["local_id"], "42");
        assert_eq!(rv["msg_key"], "message_0.db|Msg_peer|42");
        assert_eq!(rv["table"], "Msg_peer");
        assert_eq!(rv["text"], "周末去拍照吗");
        assert_eq!(rv["reply"], "带相机，走起！");
        assert_eq!(rv["seq"], 8888);

        assert!(
            wait_until(3000, || judge_calls.load(Ordering::SeqCst) >= 1),
            "批准后必须触发 judge 调用"
        );
        assert!(
            wait_until(3000, || {
                e.bot_mood("get", "wxid_peer", None, None, None, None)
                    .map(|v| {
                        v["facts"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|x| x == "对方喜欢摄影"))
                    })
                    .unwrap_or(false)
            }),
            "judge 结果必须由状态机写进 MoodStore"
        );
        assert_eq!(
            chat_calls.load(Ordering::SeqCst),
            0,
            "judge 必须走 execute_judge 而非主回复 chat"
        );

        // 超时类发送失败：退回 Pending，last_error 附「先到微信核对」提示，bot_drafts 如实显示
        let d2 = e
            .drafts
            .push("wxid_peer", "Msg_peer", "在吗", "在的", "llm", None);
        e.set_test_send_hook(Some(|_e: &mut Engine, _t: &str, _x: &str| {
            Err(WxError::SendFailed("等待回执超时（结果未知）".into()))
        }));
        assert!(e.bot_approve(d2.id).is_err());
        let list = e.bot_drafts();
        let last_err = list["drafts"][0]["last_error"].as_str().unwrap_or("");
        assert!(
            last_err.contains("若超时未确认送达，请先到微信核对是否已收到"),
            "{last_err}"
        );
        assert_eq!(list["drafts"][0]["status"], "pending");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_test_modes_cover_gate_history_readonly_mood_and_llm_failures() {
        let (e, dir) = drafts_engine();
        // allow 故意不含 wxid_peer：沙盒必须仍组装上下文并在 gate 给出 allow 拦截原因，绝不直接报错
        let toml = String::from(
            "targets = [\"wxid_peer\"]\nallow = [\"wxid_other\"]\nfallback = \"静态兜底\"\nfallbacks = [\"轮换甲\", \"轮换乙\"]\n[keywords]\nping = \"pong\"\n",
        );
        std::fs::write(&e.cfg_path, &toml).unwrap();

        let now = unix_now_secs();
        e.set_test_history(
            "wxid_peer",
            vec![
                history_row("message_0.db", "1", false, now - 120, "上次提到的徒步路线"),
                history_row("message_0.db", "2", true, now - 110, "那条路线很难走"),
            ],
        );
        e.set_test_history_title("wxid_peer", "小满同学");
        e.bot_mood("set_nickname", "wxid_peer", Some("老周"), None, None, None)
            .unwrap();
        e.bot_mood(
            "add_fact",
            "wxid_peer",
            None,
            None,
            Some("对花生过敏严重"),
            None,
        )
        .unwrap();

        // 挂一个会计数的假模型：context_only / 规则命中 / LLM 未启用都绝不能调用模型
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cc = Arc::clone(&calls);
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                move |_r: CompletionRequest, _c: CancelFlag| {
                    cc.fetch_add(1, Ordering::SeqCst);
                    ok_completion("模型原话", 42)
                },
            ),
        )));

        let co = e
            .bot_test_with_mode(
                "wxid_peer",
                "ping",
                Some("小满"),
                Some(false),
                Some("context_only"),
            )
            .unwrap();
        assert_eq!(co["ok"], true);
        assert!(
            co["reply"].is_null()
                && co["source"].is_null()
                && co["llm_ms"].is_null()
                && co["failure"].is_null()
        );
        assert_eq!(co["llm_enabled"], false);
        assert!(co["llm_disabled_reason"].is_string());
        assert_eq!(co["gate"]["would_trigger"], false);
        assert_eq!(co["gate"]["blocked_by"], "allow");
        assert_eq!(co["speaker"], "小满");
        assert_eq!(co["is_group"], false);
        assert!(!co["messages_preview"].as_array().unwrap().is_empty());
        assert!(
            co["messages_preview"][0]["role"].is_string()
                && co["messages_preview"][0]["content"].is_string()
        );
        assert!(!co["system_preview"].as_str().unwrap().is_empty());
        assert!(co["context"]["tokens"].as_u64().unwrap() > 0);
        let co_note = co["note"].as_str().unwrap_or("");
        assert!(
            co_note.contains("context_only") && co_note.contains("规则"),
            "{co_note}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "context_only 绝不能调用模型"
        );

        // bot 没在运行也真读了历史 + 只读心情状态块进入了 messages_preview
        let preview_all = serde_json::to_string(&co["messages_preview"]).unwrap();
        assert!(
            preview_all.contains("徒步路线"),
            "context_only 应包含真读到的历史: {preview_all}"
        );
        assert!(
            preview_all.contains("花生过敏"),
            "context_only 应包含只读心情/记忆块: {preview_all}"
        );

        // 历史读取失败不 panic 不 Err，在 note 显著提示
        e.set_test_history_error("wxid_peer", "模拟快照密钥不可用");
        let co_err = e
            .bot_test_with_mode(
                "wxid_peer",
                "随便一句不在规则里的长文本",
                None,
                None,
                Some("context_only"),
            )
            .unwrap();
        assert!(
            co_err["note"]
                .as_str()
                .unwrap_or("")
                .contains("历史读取失败"),
            "{co_err}"
        );
        e.set_test_history(
            "wxid_peer",
            vec![history_row(
                "message_0.db",
                "1",
                false,
                now - 60,
                "在聊徒步",
            )],
        );

        // reply 模式命中规则优先：不调用模型
        let rule = e
            .bot_test("wxid_peer", "ping", Some("小满"), Some(false))
            .unwrap();
        assert_eq!(rule["reply"], "pong");
        assert_eq!(rule["source"], "exact");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // LLM 未启用 + 多条 fallbacks：取静态兜底且不推进轮换位置（两次都是「轮换甲」）
        let fb1 = e
            .bot_test_with_mode("wxid_peer", "未命中规则的话", None, None, None)
            .unwrap();
        let fb2 = e
            .bot_test_with_mode("wxid_peer", "未命中规则的话", None, None, Some("reply"))
            .unwrap();
        assert_eq!(fb1["reply"], "轮换甲");
        assert_eq!(fb2["reply"], "轮换甲");
        assert_eq!(fb1["source"], "fallback");
        assert!(fb1["failure"].is_null());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 沙盒只读视图绝不修改线上心情账本：上面调用后 nickname/facts 保持不变
        let mood_after = e
            .bot_mood("get", "wxid_peer", None, None, None, None)
            .unwrap();
        assert_eq!(mood_after["nickname"], "老周");
        assert_eq!(mood_after["facts"], json!(["对花生过敏严重"]));

        // 参数错误：空 text 与非法 mode
        assert!(e.bot_test("wxid_peer", "   ", None, None).is_err());
        let m_err = e
            .bot_test_with_mode("wxid_peer", "hi", None, None, Some("bogus"))
            .unwrap_err();
        assert!(m_err.to_string().contains("mode"), "{m_err}");

        // 开启 LLM 的 reply 模式：成功走 clean_reply、失败带 failure + 静态 fallback、无 fallback 时不伪装成功
        let mut llm_toml = String::from(
            "targets = [\"wxid_peer\"]\nallow = [\"wxid_peer\"]\nfallback = \"静态兜底\"\n",
        );
        llm_toml.push_str(&llm_section(true, ""));
        std::fs::write(&e.cfg_path, llm_toml.clone()).unwrap();

        let seen_req = Arc::new(std::sync::Mutex::new(None::<CompletionRequest>));
        let sr = Arc::clone(&seen_req);
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                move |r: CompletionRequest, _c: CancelFlag| {
                    *sr.lock().unwrap() = Some(r);
                    ok_completion("回复：模型试算真回复", 156)
                },
            ),
        )));
        let okv = e
            .bot_test_with_mode(
                "wxid_peer",
                "未命中规则",
                Some("wxid_peer"),
                Some(false),
                Some("reply"),
            )
            .unwrap();
        assert_eq!(
            okv["reply"], "模型试算真回复",
            "模型输出必须过 clean_reply 去掉「回复：」前缀"
        );
        assert_eq!(okv["source"], "llm");
        assert_eq!(okv["llm_ms"], 156);
        assert!(okv["failure"].is_null());
        assert_eq!(okv["llm_enabled"], true);
        {
            let req = seen_req.lock().unwrap();
            let req = req.as_ref().unwrap();
            assert_eq!(req.model, "test-model");
            assert!(!req.messages.is_empty());
            assert!(
                req.timeout_total <= Duration::from_secs(45)
                    && req.timeout_total >= Duration::from_secs(1)
            );
            assert_eq!(req.max_tokens, 128);
            assert!(req.temperature.is_some());
        }

        // auth 失败：返回 Ok 但 source=fallback + failure.kind=auth + reply 为兜底话术（GUI 据此亮红框）
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                |_r: CompletionRequest, _c: CancelFlag| {
                    Err(SessionFailure::new("auth", "API key 无效或已过期"))
                },
            ),
        )));
        let fail_v = e
            .bot_test_with_mode("wxid_peer", "在吗朋友", None, None, Some("reply"))
            .unwrap();
        assert_eq!(fail_v["failure"]["kind"], "auth");
        assert_eq!(fail_v["source"], "fallback");
        assert_eq!(fail_v["reply"], "静态兜底");
        assert!(fail_v["llm_ms"].is_null());
        assert!(fail_v["note"]
            .as_str()
            .unwrap_or("")
            .contains("模型调用失败"));

        // 空回复（清洗后为空）记 invalid_response
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                |_r: CompletionRequest, _c: CancelFlag| ok_completion("  \n ", 9),
            ),
        )));
        let empty_v = e
            .bot_test_with_mode("wxid_peer", "在吗朋友", None, None, None)
            .unwrap();
        assert_eq!(empty_v["failure"]["kind"], "invalid_response");

        // 未配置 fallback 时模型失败：reply=null、source=none、failure 仍在
        let no_fb_toml = format!(
            "targets = [\"wxid_peer\"]\nallow = [\"wxid_peer\"]\n{}",
            llm_section(true, "")
        );
        std::fs::write(&e.cfg_path, no_fb_toml).unwrap();
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                |_r: CompletionRequest, _c: CancelFlag| {
                    Err(SessionFailure::new("timeout", "模型响应超时"))
                },
            ),
        )));
        let silent_v = e
            .bot_test_with_mode("wxid_peer", "在吗朋友", None, None, Some("reply"))
            .unwrap();
        assert!(silent_v["reply"].is_null());
        assert_eq!(silent_v["source"], "none");
        assert_eq!(silent_v["failure"]["kind"], "timeout");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_test_async_job_runs_off_engine_caller_thread() {
        let (mut e, dir) = drafts_engine();
        let mut toml = String::from("targets = [\"wxid_peer\"]\nallow = [\"wxid_peer\"]\n");
        toml.push_str(&llm_section(true, ""));
        std::fs::write(&e.cfg_path, &toml).unwrap();

        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                |_r: CompletionRequest, _c: CancelFlag| {
                    std::thread::sleep(Duration::from_millis(600));
                    ok_completion("慢模型终于回复了", 600)
                },
            ),
        )));

        let t0 = Instant::now();
        let prepared = e
            .prepare_bot_test(
                "wxid_peer",
                "试算慢回复",
                Some("小满"),
                Some(false),
                Some("reply"),
                false,
            )
            .unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "准备阶段不能等慢模型"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        match prepared {
            BotTestPrepared::Async(job) => {
                std::thread::spawn(move || {
                    let _ = tx.send(job.run_response(4321));
                });
            }
            BotTestPrepared::Immediate(_) => panic!("开启 LLM 且未命中规则必须返回 Async 模型任务"),
        }

        // worker 还在 sleep 600ms 期间，持有 Engine 的主线程能立即处理其它调用
        let busy_start = Instant::now();
        for _ in 0..5 {
            assert_eq!(e.bot_status()["ok"], true);
            assert_eq!(e.ping()["pong"], true);
            e.bot_mood("get", "wxid_peer", None, None, None, None)
                .unwrap();
            e.drain_bot_io();
        }
        assert!(
            busy_start.elapsed() < Duration::from_millis(200),
            "慢模型在飞时 Engine 主线程调用必须毫秒返回"
        );
        assert!(
            !e.recorded_test_sends
                .iter()
                .any(|(_, x)| x.contains("慢模型")),
            "bot_test 绝不发微信"
        );

        let resp = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("慢模型任务应在 3 秒内回包");
        assert_eq!(resp.id, 4321);
        assert!(resp.ok);
        let data = resp.data.unwrap();
        assert_eq!(data["reply"], "慢模型终于回复了");
        assert_eq!(data["source"], "llm");
        assert_eq!(data["llm_ms"], 600);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supervisor_live_llm_dry_and_hot_reload_keep_mute_and_stats() {
        let (mut e, dir) = drafts_engine();
        let mut toml = String::from(
            "targets = [\"wxid_a\", \"wxid_b\"]\nallow = [\"wxid_a\", \"wxid_b\"]\nresident = false\nfallback = \"兜底话\"\n[keywords]\nping = \"pong\"\n",
        );
        toml.push_str(&llm_section(true, ""));
        std::fs::write(&e.cfg_path, &toml).unwrap();

        e.set_test_history(
            "wxid_a",
            vec![history_row(
                "message_0.db",
                "1",
                false,
                unix_now_secs() - 10,
                "前文",
            )],
        );
        e.set_test_history_title("wxid_b", "会话乙标题");
        e.set_test_send_hook(Some(fake_send_ok_seq));

        let chat_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let judge_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cc = Arc::clone(&chat_calls);
        let jc = Arc::clone(&judge_calls);
        let fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fm = Arc::clone(&fail_mode);
        let seen_prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sp = Arc::clone(&seen_prompts);
        e.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                move |r: CompletionRequest, _c: CancelFlag| {
                    cc.fetch_add(1, Ordering::SeqCst);
                    let joined: String = r
                        .messages
                        .iter()
                        .map(|m| m.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    sp.lock().unwrap().push(joined);
                    // 模拟 250ms 慢模型：期间主线程 snapshot/status 必须毫秒级可读
                    std::thread::sleep(Duration::from_millis(250));
                    if fm.load(Ordering::SeqCst) {
                        Err(SessionFailure::new("rate_limit", "限流 429"))
                    } else {
                        ok_completion("回复：我在呢||稍等", 250)
                    }
                },
            )
            .with_judge(move |_r: CompletionRequest, _c: CancelFlag| {
                jc.fetch_add(1, Ordering::SeqCst);
                ok_completion("{\"moodDelta\": 1, \"reason\": \"平稳\"}", 10)
            }),
        )));

        e.bot_set(true, Some(true)).unwrap();
        assert_eq!(e.bot_status()["running"], true);
        assert_eq!(e.bot_status()["llm_enabled"], true);

        // 1) 给 wxid_b 发普通文本触发慢模型：process_event 本身必须毫秒返回，慢模型期间 bot_status 快照不排队
        let m1 = bot_msg("wxid_b", "今天心情不错");
        let t0 = Instant::now();
        e.process_event(&m1, |_| {});
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "process_event 必须只做非阻塞投递"
        );
        flush_bot_window(&e);
        assert!(
            wait_until(1000, || {
                e.bot_handle.as_ref().unwrap().snapshot().active_llm_jobs >= 1
            }),
            "模型任务应在 worker 池中执行"
        );
        let ts = Instant::now();
        let mid_status = e.bot_status();
        assert_eq!(mid_status["running"], true);
        assert!(
            ts.elapsed() < Duration::from_millis(120),
            "模型在飞（250ms）时 bot_status 快照读取不能等模型: {:?}",
            ts.elapsed()
        );

        let decs = collect_decisions(&mut e, 1, 4000);
        assert_eq!(decs.len(), 1, "{decs:?}");
        let d0 = &decs[0];
        assert_supervisor_decision_keys(d0);
        assert_eq!(d0["action"], "replied");
        assert_eq!(d0["source"], "llm");
        assert_eq!(d0["llm_ms"], 250);
        // clean_reply 剥掉「回复：」并把 `||` 换成空格（状态机只清洗一次，宿主绝不二次 clean 导致再次截断）
        assert_eq!(d0["reply"], "我在呢 稍等");
        assert_eq!(
            e.recorded_test_sends.last().map(|p| p.1.as_str()),
            Some("我在呢 稍等")
        );
        assert_eq!(chat_calls.load(Ordering::SeqCst), 1);
        assert!(
            wait_until(2000, || judge_calls.load(Ordering::SeqCst) >= 1),
            "Live 真发成功后状态机应自动追加一次心情 judge 调用"
        );

        // 2) 模型失败且有静态兜底：走 fallback 发送，但 decision 带 source=fallback + failure 不冒充模型成功
        fail_mode.store(true, Ordering::SeqCst);
        let m2 = bot_msg("wxid_b", "再问一句别的");
        e.process_event(&m2, |_| {});
        flush_bot_window(&e);
        let decs2 = collect_decisions(&mut e, 1, 4000);
        assert_eq!(decs2.len(), 1);
        assert_eq!(decs2[0]["source"], "fallback");
        assert_eq!(decs2[0]["reply"], "兜底话");
        assert_eq!(decs2[0]["failure"]["kind"], "rate_limit", "{:?}", decs2[0]);
        assert_eq!(decs2[0]["failure"]["message"], "限流 429");

        // 3) 静音 wxid_a 后改配置热重载（换关键词），静音与 stats 跨热重载保留，新规则对未静音会话生效
        e.bot_mute("wxid_a", Some(true), false).unwrap();
        fail_mode.store(false, Ordering::SeqCst);
        let received_before = e.bot_handle.as_ref().unwrap().snapshot().stats.received;
        assert!(received_before >= 2);

        let mut new_toml = String::from(
            "targets = [\"wxid_a\", \"wxid_b\"]\nallow = [\"wxid_a\", \"wxid_b\"]\nresident = false\n[keywords]\nping = \"pong-new\"\n",
        );
        new_toml.push_str(&llm_section(true, ""));
        std::fs::write(&e.cfg_path, new_toml).unwrap();
        e.reload_config_with_meta().unwrap();

        // 已静音的 wxid_a：即使命中新规则也被静音门禁拦下 skipped，不发送
        let ma = bot_msg("wxid_a", "ping");
        e.process_event(&ma, |_| {});
        // wxid_b 发命中新规则的 ping：规则优先于 LLM，直接回 pong-new
        let mb = bot_msg("wxid_b", "ping");
        e.process_event(&mb, |_| {});
        flush_bot_window(&e);
        let mut got = collect_decisions(&mut e, 2, 4000);
        // 过滤出与这两条 local_id 匹配的 decision
        got.retain(|v| {
            let lid = v["local_id"].as_str().unwrap_or("");
            lid == ma.local_id || lid == mb.local_id
        });
        assert_eq!(got.len(), 2, "两条源消息都应有对应 decision: {got:?}");
        let a_dec = got.iter().find(|v| v["local_id"] == ma.local_id).unwrap();
        let b_dec = got.iter().find(|v| v["local_id"] == mb.local_id).unwrap();
        assert_eq!(
            a_dec["action"], "skipped",
            "静音会话命中规则也不能回: {a_dec}"
        );
        assert!(a_dec["reason"].as_str().unwrap_or("").contains("手动暂停"));
        assert_eq!(
            b_dec["action"], "replied",
            "live=true 下新规则回复应走真发内核"
        );
        assert_eq!(b_dec["reply"], "pong-new");
        assert_eq!(b_dec["source"], "exact");
        let snap = e.bot_handle.as_ref().unwrap().snapshot();
        assert!(
            snap.muted_targets.iter().any(|t| t == "wxid_a"),
            "热重载后静音保留"
        );
        assert!(
            snap.stats.received > received_before,
            "累计 stats.received 不被热重载清零"
        );

        // 4) 停止态拒绝新 incoming，stats 不再增长
        e.bot_set(false, None).unwrap();
        let recv_at_stop = e.bot_handle.as_ref().unwrap().snapshot().stats.received;
        e.process_event(&bot_msg("wxid_b", "ping"), |_| {});
        flush_bot_window(&e);
        std::thread::sleep(Duration::from_millis(60));
        e.drain_bot_io();
        assert_eq!(
            e.bot_handle.as_ref().unwrap().snapshot().stats.received,
            recv_at_stop
        );
        assert!(
            seen_prompts
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("会话乙标题")),
            "HistorySource.conversation_title 应进入线上模型上下文"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_status_llm_broken_reason_only_when_config_enabled_but_runner_unhealthy() {
        let (mut e, dir) = drafts_engine();
        // base_url 用未知 ftp scheme：validate() 不拦 scheme（只查 key 非空），但 build_llm_runner 会失败并记 disabled_reason
        let toml = "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\n[llm]\nenabled = true\nbase_url = \"ftp://invalid.invalid/v1\"\napi_key = \"test-key\"\nmodel = \"m\"\nsystem_prompt = \"\"\n".to_string();
        std::fs::write(&e.cfg_path, &toml).unwrap();
        e.bot_set(true, Some(false)).unwrap();
        let s = e.bot_status();
        assert_eq!(s["running"], true);
        assert_eq!(s["llm_enabled"], true);
        assert!(
            s["llm_disabled_reason"].is_string(),
            "runner 构建失败原因必须透传到 llm_disabled_reason: {s}"
        );

        e.bot_set(false, None).unwrap();
        let s_off = e.bot_status();
        assert_eq!(s_off["running"], false);
        assert!(s_off["llm_enabled"].is_null());
        assert!(
            s_off["llm_disabled_reason"].is_null(),
            "停止态绝不报 LLM 坏了"
        );

        // 用户主动 enabled=false：running 时 llm_enabled=Some(false)，但 llm_disabled_reason 为 null（不误报坏模型）
        let toml_off = "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\nfallback = \"嗯\"\n[llm]\nenabled = false\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"test-key\"\nsystem_prompt = \"\"\n".to_string();
        std::fs::write(&e.cfg_path, &toml_off).unwrap();
        e.bot_set(true, Some(false)).unwrap();
        let s_dis = e.bot_status();
        assert_eq!(s_dis["llm_enabled"], false);
        assert!(s_dis["llm_disabled_reason"].is_null());
        e.bot_set(false, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn process_event_skips_msg_table_source_until_username_resolved() {
        let (mut e, dir) = drafts_engine();
        std::fs::write(
            &e.cfg_path,
            "targets = [\"wxid_x\"]\nallow = [\"wxid_x\"]\nresident = false\nfallback = \"嗯\"\n",
        )
        .unwrap();
        e.bot_set(true, Some(false)).unwrap();
        // 手工把一张未解析 username 的 Msg_ 表塞进 bot_tables，模拟反查尚未拿到 wxid 的表
        e.bot_tables.insert("Msg_unresolved_only".to_string());
        let mut m = bot_msg("wxid_x", "ping");
        m.table = "Msg_unresolved_only".to_string();
        let mut outs = Vec::new();
        e.process_event(&m, |o| outs.push(o));
        assert_eq!(
            outs.len(),
            1,
            "表名未解析出会话 username 时只广播 message，不把表名当会话喂 bot"
        );
        flush_bot_window(&e);
        std::thread::sleep(Duration::from_millis(60));
        e.drain_bot_io();
        assert_eq!(e.bot_handle.as_ref().unwrap().snapshot().stats.received, 0);
        assert!(e.bot_unresolved.iter().any(|t| t == "Msg_unresolved_only"));
        e.bot_set(false, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn norm_cmp_path_strips_windows_extended_length_prefix() {
        let a = norm_cmp_path(std::path::Path::new(r"\\?\C:\Temp\WxLink\bot-config.toml"));
        let b = norm_cmp_path(std::path::Path::new(r"C:/temp/wxlink/bot-config.toml"));
        assert_eq!(a, b);
    }
