//! 只使用进程内通道和合成快照。来源、历史与事件来自同一份数据。
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc,
    },
};
use wxlink_bot::runtime::BotStep;
use wxlink_bot::{BotConfig, BotRuntime, DraftStore, MessageSource};
use wxlink_engine::{
    cache::SessionCache,
    dll_guard::{DllGuard, DllSnapshot, LookupResult, ProfileMatch},
    events::{
        apply_bot_step, decision_event, ingest_message, message_event, process_bot_offline, Output,
    },
    Monitor, Session,
};
use wxlink_formats::{read_json_bundle, write_json_snapshot, ExportBundle, ExportBundleMeta};
use wxlink_message::{ActiveSession, Discovery, MessageRow, WatchedMessage};

const TARGET: &str = "demo";

#[derive(Clone)]
struct Conversation {
    table: String,
    rows: Vec<MessageRow>,
}

impl MessageSource for Conversation {
    fn contact_count(&self) -> usize {
        1
    }
    fn resolve(&self, table: &str) -> Option<&str> {
        (table == self.table).then_some(TARGET)
    }
    fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        assert_eq!(target, TARGET);
        Ok(self.rows[self.rows.len().saturating_sub(limit)..].to_vec())
    }
}

impl Conversation {
    fn event(&self) -> WatchedMessage {
        WatchedMessage::from_row(self.table.clone(), self.rows.last().unwrap().clone())
    }
}

fn memory() -> Conversation {
    let rows = ["周五讨论预算", "ping"]
        .into_iter()
        .enumerate()
        .map(|(i, text)| MessageRow {
            db: "memory".into(),
            local_id: i.to_string(),
            sender_id: "1".into(),
            sender_name: "小林".into(),
            is_self: false,
            local_type: 1,
            create_time: 1700000000 + i as i64,
            body: String::new(),
            group_sender: None,
            kind: "text".into(),
            text: text.into(),
            error: None,
            sender_display: "小林".into(),
            sender_wxid: TARGET.into(),
            quote_text: None,
        })
        .collect();
    Conversation {
        table: "memory".into(),
        rows,
    }
}

fn session() -> Session {
    let alive = Arc::new(AtomicBool::new(true));
    Session::new(alive.clone(), move || alive.store(false, Ordering::SeqCst))
}

fn exercise(load: impl Fn() -> Conversation) {
    let cfg =
        BotConfig::parse("targets=['demo']\nallow=['demo']\n[keywords]\nping='pong'").unwrap();
    let sample = load();
    let mut bot = BotRuntime::with_source(cfg.clone(), sample.clone());
    let mut cache = SessionCache::new();
    cache.store_with_meta(
        Discovery {
            sessions: vec![ActiveSession {
                username: TARGET.into(),
                display: "小林".into(),
                is_group: false,
                table: sample.table.clone(),
                last_time: 1,
                last_id: 1,
                dbs: vec![],
                total: 10,
            }],
            tables_scanned: 1,
            resolved: 1,
            failed_dbs: vec![],
            closed_dbs: vec![],
        },
        0,
        1,
        false,
    );
    let path = std::env::temp_dir().join(format!(
        "wxlink-flow-{}-{}.json",
        sample.table,
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    let mut drafts = DraftStore::new(path.clone());
    let mut seen = 0u64;
    let guard = DllGuard::new();
    let targets = vec![TARGET.to_owned()];
    let mut monitor = Monitor::new(|selected, tx| {
        assert_eq!(selected, targets);
        tx.send(load().event()).unwrap();
        Ok(session())
    });
    assert!(!monitor.is_running());
    let first = monitor.restart(&targets).unwrap().unwrap();
    assert!(monitor.is_running());
    let mut outputs = Vec::new();
    monitor.drain(|msg| {
        outputs.push(ingest_message(
            &mut seen,
            &mut cache,
            &msg,
            Some(TARGET),
            false,
        ));
        let d = process_bot_offline(&mut bot, &msg, &mut drafts, &mut |_, _| {
            panic!("dry-run 绝不调用发送回调")
        });
        outputs.push(Output::Decision(d));
    });
    check_reply(&outputs, &sample, "dry_run");
    assert!(drafts.is_empty());
    assert_eq!(bot.last_context().unwrap().history_total, 1);
    monitor.drain(|_| panic!("同一事件不应重复交付"));
    let second = monitor.restart(&targets).unwrap().unwrap();
    assert!(!first.load(Ordering::SeqCst));
    assert!(second.load(Ordering::SeqCst));

    // 版本护栏暂停期间：草稿模式照常生成并入队（契约：send_paused 只拦真发，不拦草稿/dry-run）。
    let mut cfg_draft = cfg.clone();
    cfg_draft.draft_mode = true;
    bot.reload(cfg_draft);
    let mut guard = guard;
    guard.observe_missing("合成暂停".into());
    assert!(guard.pause().is_some());
    outputs.clear();
    monitor.drain(|msg| {
        outputs.push(ingest_message(
            &mut seen,
            &mut cache,
            &msg,
            Some(TARGET),
            false,
        ));
        let d = process_bot_offline(&mut bot, &msg, &mut drafts, &mut |_, _| {
            panic!("草稿模式绝不能走发送回调")
        });
        outputs.push(Output::Decision(d));
    });
    assert!(
        matches!(outputs.as_slice(), [Output::Message(_), Output::Decision(d)] if d["action"] == "drafted"),
        "暂停期间草稿模式必须照常产出 drafted，实际 {outputs:?}"
    );
    assert!(guard.pause().is_some(), "产出草稿不能改变护栏暂停状态");
    assert_eq!(seen, 2);
    assert_eq!(drafts.len(), 1, "草稿已持久化入队");
    assert_eq!(bot.stats().drafted, 1);
    assert_eq!(bot.stats().received, 2);

    // 已入队的草稿在触发 drafted 事件时就已落盘可读（顺序不能先广播再落盘）。
    let saved = DraftStore::new(path.clone());
    assert_eq!(saved.len(), 1);
    let draft = saved.get(1).unwrap();
    assert_eq!(draft.table, sample.table);
    assert_eq!(draft.target, TARGET);
    assert_eq!(draft.incoming_text, "ping");
    assert_eq!(draft.reply, "pong");
    assert_eq!(draft.source, "exact");

    let third = monitor.restart(&targets).unwrap().unwrap();
    let mut paused_guard = DllGuard::new();
    paused_guard.observe_missing("合成暂停".into());
    let live_step = BotStep::Live {
        target: TARGET.to_string(),
        text: "候选回复".to_string(),
        source: wxlink_bot::ReplySource::Exact,
        llm_ms: None,
        is_group: false,
        speaker: "小林".to_string(),
        user_text: "ping".to_string(),
    };
    // 模拟 execute_send 前置 send_gate：已暂停时先返回 Err，绝不调用真实底层发送。
    // Cell 计数与内层块限定闭包生命周期，避免闭包跨护栏恢复持有借用导致 E0502。
    let inner_send_calls = std::cell::Cell::new(0usize);
    let failed = {
        let mut gate_send = |_target: &str, _text: &str| -> Result<Option<u64>, String> {
            if let Some(p) = paused_guard.pause() {
                return Err(format!(
                    "发送已暂停：{}\n处理建议：{}",
                    p.reason, p.guidance
                ));
            }
            inner_send_calls.set(inner_send_calls.get() + 1);
            Ok(Some(999))
        };
        apply_bot_step(
            &mut bot,
            live_step.clone(),
            &sample.event(),
            &mut drafts,
            &mut gate_send,
        )
    };
    assert_eq!(inner_send_calls.get(), 0, "护栏暂停时绝不允许进入底层真发");
    assert_eq!(failed.label(), "failed");
    let failed_ev = decision_event(&sample.event(), &failed);
    assert_eq!(failed_ev["action"], "failed");
    let reason = failed_ev["reason"].as_str().unwrap();
    assert!(
        reason.contains("合成暂停") && reason.contains("处理建议"),
        "failed 的 reason 必须带护栏原因与处理建议: {reason}"
    );
    assert_eq!(bot.stats().failed, 1);

    // 护栏恢复后真发走 execute_send 语义成功返回 seq。
    paused_guard.observe(
        DllSnapshot {
            pid: 1,
            path: "synthetic.dll".into(),
            size: 1,
            modified: None,
            sha256: "0".repeat(64),
        },
        LookupResult::Found(ProfileMatch {
            version: "synthetic".into(),
            verified: true,
            send_ready: true,
        }),
    );
    assert!(paused_guard.pause().is_none());
    let replied = {
        let mut gate_send = |_target: &str, _text: &str| -> Result<Option<u64>, String> {
            if let Some(p) = paused_guard.pause() {
                return Err(format!(
                    "发送已暂停：{}\n处理建议：{}",
                    p.reason, p.guidance
                ));
            }
            inner_send_calls.set(inner_send_calls.get() + 1);
            Ok(Some(999))
        };
        apply_bot_step(
            &mut bot,
            live_step,
            &sample.event(),
            &mut drafts,
            &mut gate_send,
        )
    };
    assert_eq!(inner_send_calls.get(), 1);
    assert_eq!(replied.label(), "replied");
    assert_eq!(bot.stats().sent, 1);
    let stats = bot.stats();
    assert_eq!(
        (
            stats.received,
            stats.dry_runs,
            stats.drafted,
            stats.sent,
            stats.failed
        ),
        (2, 1, 1, 1, 1)
    );

    // 未启动 Bot 时只做 ingest（message 事件），不产出 decision。
    outputs.clear();
    let out = ingest_message(&mut seen, &mut cache, &sample.event(), None, false);
    outputs.push(out);
    assert!(matches!(outputs.as_slice(), [Output::Message(_)]));
    assert_eq!(seen, 3);
    // 初始 total=10，共发生 3 次 ingest（首轮 dry-run、暂停期草稿、停止 bot 后这次）各 touch 一次 -> 13。
    assert_eq!(cache.get().unwrap().sessions[0].total, 13);
    assert_eq!(drafts.len(), 1);
    fs::remove_file(&path).unwrap();
    assert!(monitor.restart(&[]).unwrap().is_none());
    assert!(!third.load(Ordering::SeqCst));
    assert!(!second.load(Ordering::SeqCst));
    assert!(!monitor.is_running());
    monitor.drain(|_| panic!("停止后不应交付事件"));
}

fn check_reply(outputs: &[Output], sample: &Conversation, action: &str) {
    let [Output::Message(message), Output::Decision(decision)] = outputs else {
        panic!("事件顺序错误: {outputs:?}")
    };
    assert_eq!(message["table"], sample.table);
    assert_eq!(message["local_id"], sample.event().local_id);
    assert_eq!(message["text"], "ping");
    let ev = sample.event();
    assert_eq!(
        message["msg_key"],
        serde_json::json!(format!("{}|{}|{}", ev.db, ev.table, ev.local_id))
    );
    assert_eq!(message["conversation_id"], TARGET);
    assert_eq!(message["is_group"], false);
    assert_eq!(message["at_users"], serde_json::json!([]));
    assert!(message.get("quote_text").is_some());
    assert_eq!(
        decision,
        &serde_json::json!({
            "action": action,
            "source": "exact",
            "target": TARGET,
            "table": sample.table,
            "text": "ping",
            "reply": "pong",
            "reason": null,
            "llm_ms": null,
            "seq": null,
            "db": ev.db,
            "local_id": ev.local_id,
            "msg_key": format!("{}|{}|{}", ev.db, ev.table, ev.local_id),
        })
    );
}

#[test]
fn message_event_carries_route_and_quote_fields() {
    let mut ev = memory().event();
    ev.group_sender = Some("wxid_speaker".into());
    ev.at_users = vec!["wxid_me".into()];
    ev.quote_text = Some("被引用的原文".into());
    let v = message_event(&ev, Some("12345@chatroom"));
    assert_eq!(v["is_group"], true);
    assert_eq!(v["conversation_id"], "12345@chatroom");
    assert_eq!(v["sender_wxid"], TARGET);
    assert_eq!(v["at_users"], serde_json::json!(["wxid_me"]));
    assert_eq!(v["quote_text"], "被引用的原文");
    assert_eq!(
        v["msg_key"],
        serde_json::json!(format!("{}|{}|{}", ev.db, ev.table, ev.local_id))
    );
    let unmapped = message_event(&ev, None);
    assert!(unmapped["conversation_id"].is_null());
}

#[test]
fn memory_events_drive_bot_across_restart() {
    exercise(memory);
}

#[test]
fn restart_joins_the_previous_worker_before_starting_another() {
    use std::{sync::mpsc, thread, time::Duration};
    let running = Arc::new(AtomicBool::new(false));
    let (ready, started) = mpsc::channel();
    let mut monitor = Monitor::new(|targets, events| {
        assert!(
            !running.swap(true, Ordering::SeqCst),
            "两轮来源不能同时运行"
        );
        let running = running.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let flag = alive.clone();
        let ready = ready.clone();
        let (stop, wait) = mpsc::channel();
        let table = targets[0].clone();
        let worker = thread::spawn(move || {
            let mut event = memory().event();
            event.table = table;
            events.send(event).unwrap();
            ready.send(()).unwrap();
            wait.recv().unwrap();
            flag.store(false, Ordering::SeqCst);
            running.store(false, Ordering::SeqCst);
        });
        Ok(Session::new(alive, move || {
            stop.send(()).unwrap();
            worker.join().unwrap();
        }))
    });
    let mut tables = Vec::new();
    for table in ["first", "second"] {
        monitor.restart(&[table.into()]).unwrap();
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        monitor.drain(|msg| tables.push(msg.table));
    }
    monitor.stop();
    assert!(!running.load(Ordering::SeqCst));
    assert_eq!(tables, ["first", "second"]);
}

#[test]
fn archive_events_drive_bot_across_restart() {
    let path =
        std::env::temp_dir().join(format!("wxlink-engine-events-{}.json", std::process::id()));
    let messages = ["周五讨论预算", "ping"]
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            serde_json::from_value(serde_json::json!({
        "shard":"saved.db","local_id":(80+i).to_string(),"sort_seq":i,"create_time":1700000000+i,
        "time_text":"","local_type":1,"kind":"text","is_self":false,"sender_id":"8",
        "sender_wxid":"demo","sender_display":"小林","text":text
    })).unwrap()
        })
        .collect();
    let meta = ExportBundleMeta {
        table_name: "saved".into(),
        session_wxid: TARGET.into(),
        ..Default::default()
    };
    write_json_snapshot(
        &path,
        &ExportBundle {
            schema_version: 2,
            meta,
            messages,
        },
    )
    .unwrap();
    exercise(|| {
        let bundle = read_json_bundle(&path).unwrap();
        assert_eq!(bundle.meta.session_wxid, TARGET);
        Conversation {
            table: bundle.meta.table_name,
            rows: bundle.messages.into_iter().map(Into::into).collect(),
        }
    });
    fs::remove_file(path).unwrap();
}

#[test]
fn restart_isolates_queues_and_recovers_after_start_failure() {
    let mut old: Option<Sender<WatchedMessage>> = None;
    let mut monitor = Monitor::new(|targets, tx| {
        if let Some(previous) = old.take() {
            assert!(previous.send(memory().event()).is_err());
        }
        tx.send(memory().event()).unwrap();
        old = Some(tx);
        if targets[0] == "fail" {
            return Err("来源不可用".into());
        }
        Ok(session())
    });
    let targets = vec![TARGET.to_owned()];
    let first = monitor.restart(&targets).unwrap().unwrap();
    assert_eq!(monitor.restart(&["fail".into()]).unwrap_err(), "来源不可用");
    assert!(!monitor.is_running() && !first.load(Ordering::SeqCst));
    monitor.drain(|_| panic!("旧队列和失败来源的消息都不能进入新订阅"));
    let current = monitor.restart(&targets).unwrap().unwrap();
    current.store(false, Ordering::SeqCst);
    assert!(!monitor.is_running());
    let mut count = 0;
    monitor.drain(|_| count += 1);
    assert_eq!(count, 1, "来源自然退出仍应交付最后一条消息");
    let last = monitor.restart(&targets).unwrap().unwrap();
    drop(monitor);
    assert!(!last.load(Ordering::SeqCst));
}
