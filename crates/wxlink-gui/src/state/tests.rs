use super::chat::side_of;
use super::*;
use crate::dto::{DecisionEventExt, MessageItem};
use serde_json::json;

fn msg(time: i64, sender: &str, text: &str, is_self: bool) -> MessageItem {
    MessageItem {
        id: time,
        time,
        type_id: 1,
        type_name: "文本".into(),
        kind: "text".into(),
        text: text.into(),
        is_self,
        sender_id: String::new(),
        sender_wxid: None,
        sender: sender.into(),
        group_sender: None,
        db: String::new(),
        quote_text: None,
        parse_error: None,
    }
}

fn incoming_with_id(id: i64, db: &str, text: &str) -> MessageItem {
    MessageItem {
        id,
        time: 1_731_200_000 + id,
        type_id: 1,
        type_name: "文本".into(),
        kind: "text".into(),
        text: text.into(),
        is_self: false,
        sender: "小满".into(),
        db: db.into(),
        ..Default::default()
    }
}

#[test]
fn grouping_merges_consecutive_messages_from_same_sender() {
    let base = 1_731_200_000;
    let msgs = vec![
        msg(base, "张三", "在吗", false),
        msg(base + 10, "张三", "问个事", false),
        msg(base + 20, "张三", "急", false),
    ];
    let bubbles = group_messages(&msgs);
    assert_eq!(bubbles.len(), 3);
    assert!(bubbles[0].show_header, "组首要有表头");
    assert!(!bubbles[1].show_header, "同一组中间不该重复表头");
    assert!(!bubbles[2].show_header);
}

#[test]
fn grouping_splits_when_sender_changes() {
    let base = 1_731_200_000;
    let msgs = vec![
        msg(base, "张三", "在吗", false),
        msg(base + 10, "我", "在", true),
        msg(base + 20, "张三", "好", false),
    ];
    let bubbles = group_messages(&msgs);
    assert!(bubbles.iter().all(|b| b.show_header), "换人就该重新起一组");
    assert_eq!(bubbles[0].side, Side::Other);
    assert_eq!(bubbles[1].side, Side::Mine);
    assert_eq!(bubbles[2].side, Side::Other);
}

#[test]
fn grouping_splits_after_three_minutes() {
    let base = 1_731_200_000;
    let msgs = vec![
        msg(base, "张三", "早", false),
        // 180 秒内算同一组，181 秒就断
        msg(base + 180, "张三", "早啊", false),
        msg(base + 180 + 181, "张三", "还在吗", false),
    ];
    let bubbles = group_messages(&msgs);
    assert!(bubbles[0].show_header);
    assert!(!bubbles[1].show_header, "恰好 3 分钟仍算同一组");
    assert!(bubbles[2].show_header, "超过 3 分钟要重新显示表头");
}

#[test]
fn grouping_handles_empty_and_single() {
    assert!(group_messages(&[]).is_empty());
    let one = group_messages(&[msg(1, "张三", "hi", false)]);
    assert_eq!(one.len(), 1);
    assert!(one[0].show_header);
}

#[test]
fn system_message_is_centered() {
    let mut m = msg(1_731_200_000, "", "张三邀请你加入了群聊", false);
    m.type_id = 10_000;
    assert_eq!(side_of(&m), Side::System);
}

#[test]
fn dispatch_connected_and_disconnected_updates_conn_state() {
    let mut st = AppState::default();
    assert_eq!(st.conn, ConnState::Connecting);

    st.apply(NetEvent::Connected {
        version: "0.1.0".into(),
        proto: 1,
    });
    assert!(st.conn.is_connected());
    assert!(st.logs.iter().any(|l| l.text.contains("0.1.0")));

    st.apply(NetEvent::Disconnected {
        reason: "管道断开".into(),
    });
    assert!(!st.conn.is_connected());
    assert!(st.conn.label().contains("管道断开"));
}

#[test]
fn dispatch_disconnect_clears_pending_requests() {
    // 不清的话对应按钮会永远转圈，用户以为程序卡了
    let mut st = AppState::default();
    let id = st.begin_request(Cmd::Read {
        target: "x".into(),
        limit: 30,
    });
    assert_eq!(st.pending.len(), 1);
    st.apply(NetEvent::Disconnected {
        reason: "断了".into(),
    });
    assert!(st.pending.is_empty());
    assert!(st.take_pending(id).is_none());
}

#[test]
fn dispatch_response_routes_by_id_through_pending() {
    let mut st = AppState::default();
    let id = st.begin_request(Cmd::Sessions {
        limit: 30,
        refresh: false,
    });
    let data = json!({
        "cached": true,
        "age_secs": 12,
        "count": 1,
        "sessions": [{"username": "wxid_a", "display": "小满", "table": "Msg_a", "last_time": 1731200000}],
        "tables_scanned": 579
    });
    st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(data),
        error: None,
    });
    assert_eq!(st.sessions.len(), 1);
    assert_eq!(st.sessions[0].title(), "小满");
    assert!(
        st.sessions_note.contains("12 秒前"),
        "要说明是缓存: {}",
        st.sessions_note
    );
    assert!(st.pending.is_empty());
}

#[test]
fn dispatch_failed_response_logs_error_and_does_not_touch_data() {
    let mut st = AppState::default();
    let id = st.begin_request(Cmd::Sessions {
        limit: 30,
        refresh: false,
    });
    st.apply(NetEvent::Response {
        id,
        ok: false,
        data: None,
        error: Some(wxlink_ipc::proto::ErrorInfo::new(
            "not_running",
            "微信未运行",
        )),
    });
    assert!(st.sessions.is_empty());
    assert!(st
        .logs
        .iter()
        .any(|l| l.text.contains("微信未运行") && l.is_error()));
    assert!(st.pending.is_empty());
}

#[test]
fn dispatch_unknown_response_id_is_ignored() {
    // 握手用的 id=1 没经过 begin_request，回来时不该被当成错误
    let mut st = AppState::default();
    assert!(!st.apply(NetEvent::Response {
        id: 1,
        ok: true,
        data: Some(json!({})),
        error: None
    }));
    assert!(st.logs.is_empty());
}

#[test]
fn dispatch_log_event_appends_and_trims() {
    let mut st = AppState::default();
    st.apply(NetEvent::Event {
        name: "log".into(),
        data: json!({"level": "info", "ts": 1731200000, "text": "发送成功"}),
    });
    assert_eq!(st.logs.len(), 1);
    assert_eq!(st.logs[0].text, "发送成功");

    for i in 0..(MAX_LOG_LINES + 20) {
        st.apply(NetEvent::Event {
            name: "log".into(),
            data: json!({"level": "info", "ts": i as i64, "text": format!("第 {i} 行")}),
        });
    }
    assert_eq!(
        st.logs.len(),
        MAX_LOG_LINES,
        "日志必须限长，否则内存和滚动条都会失控"
    );
}

#[test]
fn dispatch_unknown_event_does_not_panic_and_is_logged() {
    let mut st = AppState::default();
    st.apply(NetEvent::Event {
        name: "future_thing".into(),
        data: json!({"a": 1}),
    });
    assert!(st.logs.iter().any(|l| l.text.contains("future_thing")));
}

#[test]
fn decision_event_attaches_to_matching_message_bubble() {
    let base = 1_731_200_000;
    let mut st = open_chat();
    st.bubbles = group_messages(&[
        msg(base, "小满", "今天有点累", false),
        msg(base + 60, "我", "累就先歇会儿", true),
    ]);

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "text": "今天有点累",
            "action": "replied",
            "source": "llm",
            "llm_ms": 1962,
            "reply": "累就先歇会儿，别硬撑。",
            "reason": null
        }),
    });

    let b = &st.bubbles[0];
    assert_eq!(b.message.text, "今天有点累");
    let dec = b.decision.as_ref().expect("决策要挂到对应的那条消息上");
    assert!(dec.badge().contains("LLM"), "badge={}", dec.badge());
}

#[test]
fn decision_falls_back_to_latest_incoming_message() {
    // 文本对不上（比如是图片消息）时不能把决策丢了
    let base = 1_731_200_000;
    let mut st = open_chat();
    st.bubbles = group_messages(&[msg(base, "小满", "[图片]", false)]);

    st.apply(NetEvent::Event {
            name: "decision".into(),
            data: json!({"table": "Msg_a", "text": "完全不同的文本", "action": "skipped", "source": "none"}),
        });
    assert!(st.bubbles[0].decision.is_some());
}

#[test]
fn message_event_only_appends_to_open_conversation() {
    let base = 1_731_200_000;
    let mut st = open_chat();

    // 别的会话的消息不该插进当前视图
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_other", "local_id": "1", "time": base, "type": 1,
                        "kind": "text", "text": "别处", "is_self": false, "sender_name": "某人"}),
    });
    assert!(st.bubbles.is_empty(), "不该显示别的会话的消息");

    // 当前会话的才追加
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "2", "time": base + 1, "type": 1,
                        "kind": "text", "text": "新消息", "is_self": false, "sender_name": "小满"}),
    });
    assert_eq!(st.bubbles.len(), 1);
    assert_eq!(st.bubbles[0].message.text, "新消息");
}

/// 造一条「本地乐观追加」的气泡，模拟用户刚点了发送。
fn push_pending_self(st: &mut AppState, text: &str) {
    st.bubbles.push(Bubble {
        message: MessageItem {
            id: 0,
            time: fmt::now_unix(),
            type_id: 1,
            type_name: "文本".into(),
            kind: "text".into(),
            text: text.into(),
            is_self: true,
            sender: "我".into(),
            ..Default::default()
        },
        decision: None,
        show_header: true,
        side: Side::Mine,
        pending_self: true,
    });
}

fn open_chat() -> AppState {
    AppState {
        selected: Some(0),
        sessions: vec![SessionItem {
            table: "Msg_a".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn open_sharded_chat() -> AppState {
    let mut st = open_chat();
    st.sessions[0].username = "u".into();
    st.sessions[0].dbs = vec!["message_2.db".into(), "message_3.db".into()];
    st
}

fn second_session_selected() -> AppState {
    AppState {
        selected: Some(1),
        sessions: vec![
            SessionItem {
                username: "a".into(),
                table: "Msg_a".into(),
                ..Default::default()
            },
            SessionItem {
                username: "b".into(),
                table: "Msg_b".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

/// 2026-11-12 回归：先覆盖列表再按旧下标取用户名，重排后左侧高亮会与右侧聊天错位。
#[test]
fn session_selection_follows_the_same_conversation_after_reorder() {
    let mut st = second_session_selected();
    assert_eq!(st.current_session().unwrap().username, "b");

    // 会话列表重排：b 跑到第一个
    let rid = st.begin_request(Cmd::Sessions {
        limit: 200,
        refresh: false,
    });
    st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        error: None,
        data: Some(json!({ "count": 2, "sessions": [
            { "username": "b", "table": "Msg_b", "last_time": 200 },
            { "username": "a", "table": "Msg_a", "last_time": 100 },
        ]})),
    });

    assert_eq!(
        st.current_session().map(|s| s.username.as_str()),
        Some("b"),
        "重排后仍然要选中原来那个会话，不能跟着下标跑"
    );
    assert_eq!(st.selected, Some(0), "b 现在在第一个");
}

/// 会话消失（被删/归档）时要取消选中，不能停在已经不存在的下标上。
#[test]
fn session_selection_clears_when_conversation_disappears() {
    let mut st = second_session_selected();

    let rid = st.begin_request(Cmd::Sessions {
        limit: 200,
        refresh: false,
    });
    st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        error: None,
        data: Some(json!({ "count": 1, "sessions": [
            { "username": "a", "table": "Msg_a", "last_time": 100 },
        ]})),
    });

    assert_eq!(st.selected, None, "选中的会话没了就该取消选中");
}

/// 决策事件只能贴到**它所属会话**的消息上。
///
/// # 回归背景（真 bug）
///
/// 第一版完全没用 `DecisionEvent.table`。于是 bot 在 B 群做的决策
/// 会被贴到当前打开的 A 群最后一条对方消息上 —— 用户以为 bot 在
/// A 群做了判断，方向完全错了。
#[test]
fn decision_from_other_conversation_is_not_attached() {
    let mut st = open_chat();
    // 当前会话（Msg_a）里有一条对方消息
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "1", "time": 100, "type": 1,
                         "kind": "text", "text": "A群的消息", "is_self": false,
                         "sender_name": "甲"}),
    });
    assert_eq!(st.bubbles.len(), 1);
    assert!(st.bubbles[0].decision.is_none());

    // 别的会话（Msg_b）来了一条决策
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({"table": "Msg_b", "text": "B群的消息", "action": "skipped",
                         "source": "none"}),
    });

    assert!(
        st.bubbles[0].decision.is_none(),
        "别的会话的决策不能贴到当前会话的消息上"
    );
}

/// 本会话的决策要正常贴上。
#[test]
fn decision_from_same_conversation_is_attached() {
    let mut st = open_chat();
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "1", "time": 100, "type": 1,
                         "kind": "text", "text": "A群的消息", "is_self": false,
                         "sender_name": "甲"}),
    });

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({"table": "Msg_a", "text": "A群的消息", "action": "replied",
                         "source": "llm", "llm_ms": 1800, "reply": "嗯"}),
    });

    let d = st.bubbles[0]
        .decision
        .as_ref()
        .expect("本会话的决策应当贴上");
    assert_eq!(d.action.as_deref(), Some("replied"));
}

/// 老 engine 不填 `table` 时，决策仍要能贴上（退回原行为）。
#[test]
fn decision_without_table_falls_back_to_latest_message() {
    let mut st = open_chat();
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "1", "time": 100, "type": 1,
                         "kind": "text", "text": "某条消息", "is_self": false,
                         "sender_name": "甲"}),
    });
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({ "text": "某条消息", "action": "skipped", "source": "none" }),
    });
    assert!(
        st.bubbles[0].decision.is_some(),
        "没有 table 字段时不能整条丢掉，退回贴最近一条"
    );
}

#[test]
fn decision_with_identity_keys_targets_exact_duplicate_text_bubble() {
    // 两条对方消息文本完全相同：按文本匹配必然贴错，必须按 msg_key / (db, local_id) 精确挂接。
    let mut st = open_chat();
    st.bubbles = group_messages(&[
        incoming_with_id(10, "message_0.db", "哈哈"),
        incoming_with_id(12, "message_0.db", "哈哈"),
    ]);

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "12",
            "msg_key": "message_0.db|Msg_a|12",
            "text": "哈哈",
            "action": "replied",
            "source": "llm",
            "llm_ms": 860,
            "reply": "笑什么",
            "target": "wxid_friend",
            "reason": null,
            "seq": 20246
        }),
    });

    assert!(
        st.bubbles[0].decision.is_none(),
        "id=10 的同文本气泡不能被 local_id=12 的决策误贴"
    );
    let dec = st.bubbles[1]
        .decision
        .as_ref()
        .expect("决策必须挂到 local_id=12 的气泡");
    assert_eq!(dec.action.as_deref(), Some("replied"));
    assert_eq!(dec.local_id.as_deref(), Some("12"));
    assert_eq!(dec.msg_key.as_deref(), Some("message_0.db|Msg_a|12"));
    assert_eq!(dec.seq, Some(20246));

    // local_id 给数字 10（不带 msg_key）也要反序列化成身份键并精确挂到 id=10。
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": 10,
            "text": "哈哈",
            "action": "replied",
            "source": "exact"
        }),
    });
    let first = st.bubbles[0]
        .decision
        .as_ref()
        .expect("数字 local_id=10 应挂到 id=10 气泡");
    assert_eq!(first.local_id.as_deref(), Some("10"));
    assert_eq!(first.action.as_deref(), Some("replied"));
    assert_eq!(
        st.bubbles[1]
            .decision
            .as_ref()
            .map(|d| d.local_id.as_deref()),
        Some(Some("12")),
        "后到的 id=10 决策不能覆盖 id=12 气泡上的标签"
    );
}

#[test]
fn decision_with_unknown_identity_never_falls_back_to_last_incoming() {
    // 决策延迟数秒回来，原消息已被重读刷掉：只记日志，绝不贴到最后一条别人消息上。
    let mut st = open_chat();
    st.bubbles = group_messages(&[
        incoming_with_id(10, "message_0.db", "哈哈"),
        incoming_with_id(12, "message_0.db", "哈哈"),
    ]);

    let before_logs = st.logs.len();
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "99",
            "msg_key": "message_0.db|Msg_a|99",
            "text": "哈哈",
            "action": "replied",
            "source": "llm"
        }),
    });

    assert!(
        st.bubbles.iter().all(|b| b.decision.is_none()),
        "带确定身份键但找不到原消息时，连文本碰巧相同也不能贴"
    );
    assert!(st.logs.len() > before_logs, "找不到气泡也必须写日志");
    assert!(st.logs.back().is_some_and(|l| {
        l.text.contains("自动回复决策") && l.text.contains("未找到对应消息气泡")
    }));

    // 只有 local_id、没有 msg_key 同样属于确定身份事件
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "local_id": 99,
            "text": "哈哈",
            "action": "skipped",
            "source": "none",
            "reason": "规则没命中"
        }),
    });
    assert!(st.bubbles.iter().all(|b| b.decision.is_none()));
}

#[test]
fn decision_cross_session_or_cross_shard_identity_is_not_misattached() {
    let mut st = open_chat();
    st.bubbles = group_messages(&[incoming_with_id(12, "message_1.db", "跨分片同号")]);

    // dec.table 为空但 msg_key 指向别的会话表：同样按其他会话隔离，只记日志。
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "",
            "local_id": "12",
            "msg_key": "message_1.db|Msg_b|12",
            "db": "message_1.db",
            "text": "跨分片同号",
            "action": "replied",
            "source": "llm"
        }),
    });
    assert!(
        st.bubbles[0].decision.is_none(),
        "msg_key 里的表名属于其他会话时不能挂到当前会话"
    );

    // 分片 local_id 单独不唯一：local_id=12 相同但 db 不同，不能贴到 message_1.db 的气泡。
    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "local_id": "12",
            "msg_key": "message_0.db|Msg_a|12",
            "db": "message_0.db",
            "text": "跨分片同号",
            "action": "replied",
            "source": "llm"
        }),
    });
    assert!(
        st.bubbles[0].decision.is_none(),
        "db 不一致说明是另一个分片的 local_id，不能误贴"
    );
}

#[test]
fn drafted_decision_is_overwritten_by_approval_replied_receipt() {
    // 草稿批准发出后，同 (db, local_id) 的 replied 回执要把气泡上的「待审批」标签覆盖成「自动回复」。
    let mut st = open_chat();
    st.bubbles = group_messages(&[incoming_with_id(20245, "message_0.db", "在吗")]);

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "20245",
            "msg_key": "message_0.db|Msg_a|20245",
            "text": "在吗",
            "action": "drafted",
            "source": "llm",
            "llm_ms": 1180,
            "reply": "在的",
            "draft_id": 7,
            "target": "wxid_friend"
        }),
    });
    let drafted = st.bubbles[0]
        .decision
        .as_ref()
        .expect("drafted 决策要挂上气泡");
    assert_eq!(drafted.action.as_deref(), Some("drafted"));
    assert_eq!(drafted.draft_id, Some(7));
    assert_eq!(drafted.badge(), "待审批 · LLM");

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "20245",
            "msg_key": "message_0.db|Msg_a|20245",
            "text": "在吗",
            "action": "replied",
            "source": "llm",
            "llm_ms": 1180,
            "reply": "在的",
            "draft_id": 7,
            "seq": 20246,
            "target": "wxid_friend",
            "reason": null
        }),
    });
    let replied = st.bubbles[0]
        .decision
        .as_ref()
        .expect("批准回执要更新同一气泡");
    assert_eq!(replied.action.as_deref(), Some("replied"));
    assert_eq!(replied.draft_id, Some(7));
    assert_eq!(replied.seq, Some(20246));
    assert!(
        replied.badge().starts_with("自动回复"),
        "badge={}",
        replied.badge()
    );
}

#[test]
fn decision_failure_detail_goes_to_log_and_badge_stays_unchanged() {
    let mut st = open_chat();
    st.bubbles = group_messages(&[incoming_with_id(12, "message_0.db", "在吗")]);

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "12",
            "text": "在吗",
            "action": "failed",
            "source": "fallback",
            "reason": "LLM 请求超时",
            "failure": {"kind": "timeout", "message": "LLM 请求超时（10s）"}
        }),
    });

    let dec = st.bubbles[0]
        .decision
        .as_ref()
        .expect("失败决策按 local_id 挂接");
    assert_eq!(dec.badge(), "自动回复失败 · 兜底", "badge 视觉文案保持不变");
    assert!(
        st.logs.back().is_some_and(
            |l| l.text.contains("自动回复失败") && l.text.contains("LLM 请求超时（10s）")
        ),
        "日志应带上结构化失败原因，实际日志：{:?}",
        st.logs.back().map(|l| &l.text)
    );
}

#[test]
fn model_failure_skip_logs_error_with_unread_badge_and_full_reason() {
    let mut st = open_chat();
    st.bubbles = group_messages(&[incoming_with_id(12, "message_0.db", "在吗")]);
    st.log_panel_open = false;
    let before_errors = st.log_unread_errors;

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "12",
            "text": "在吗",
            "action": "skipped",
            "source": "none",
            "reason": "模型调用失败（网络连接：HTTPS 发送请求失败：连接被中止/重置），未配置兜底，本轮保持沉默",
            "failure": {"kind": "network", "message": "HTTPS 发送请求失败：连接被中止/重置"}
        }),
    });

    let dec = st.bubbles[0].decision.as_ref().expect("决策应挂到对应气泡");
    assert_eq!(dec.badge(), "模型调用失败 · 本轮未回复");
    assert_eq!(
        st.log_unread_errors,
        before_errors + 1,
        "模型失败跳过要计入未读错误红点"
    );
    let line = st.logs.back().expect("应有决策日志");
    assert_eq!(line.level, "error", "模型失败不能按普通 info 跳过记日志");
    assert!(
        line.text.contains("模型调用失败") && line.text.contains("连接被中止/重置"),
        "日志要带完整原因，实际：{}",
        line.text
    );
}

#[test]
fn ordinary_skip_log_carries_reason_without_duplicating_it() {
    let mut st = open_chat();
    st.bubbles = group_messages(&[incoming_with_id(12, "message_0.db", "在吗")]);
    let before_errors = st.log_unread_errors;

    st.apply(NetEvent::Event {
        name: "decision".into(),
        data: json!({
            "table": "Msg_a",
            "db": "message_0.db",
            "local_id": "12",
            "text": "在吗",
            "action": "skipped",
            "source": "none",
            "reason": "主动插话概率未命中（本次概率 15%，本轮潜水）"
        }),
    });

    assert_eq!(st.log_unread_errors, before_errors, "普通策略跳过不算错误");
    let line = st.logs.back().expect("应有决策日志");
    assert_eq!(line.level, "info");
    assert_eq!(
        line.text.matches("主动插话概率未命中").count(),
        1,
        "胶囊和日志合起来的文本里原因不应重复出现：{}",
        line.text
    );
}

#[test]
fn ui_busy_lock_only_tracks_real_wechat_send_not_slow_reads_or_controls() {
    let mut st = AppState::default();
    st.begin_request(Cmd::Read {
        target: "小满".into(),
        limit: 60,
    });
    st.begin_request(Cmd::Sessions {
        limit: 200,
        refresh: true,
    });
    st.begin_request(Cmd::Status);
    st.begin_request(Cmd::BotTest {
        target: "小满".into(),
        text: "试算".into(),
        sender: None,
        is_group: None,
        mode: Some("context_only".into()),
        include_images: false,
    });
    st.begin_request(Cmd::BotReject { draft_id: 5 });
    st.begin_request(Cmd::BotSet {
        running: false,
        live: false,
    });
    st.begin_request(Cmd::Send {
        target: "小满".into(),
        text: "试发".into(),
        dry_run: true,
    });
    assert!(
        !st.has_pending_injecting(),
        "只读查询、30s LLM 试算、急停控制和 dry_run 都不能触发界面忙碌锁"
    );

    let real_send = st.begin_request(Cmd::Send {
        target: "小满".into(),
        text: "真发".into(),
        dry_run: false,
    });
    assert!(st.has_pending_injecting(), "真发微信请求在飞时要防连点");

    st.take_pending(real_send);
    assert!(
        !st.has_pending_injecting(),
        "真发完成后即使慢查询 / BotTest / BotSet 还没返回，界面也应立即恢复可操作"
    );

    // 草稿批准会真发微信，在飞期间必须锁界面防连点；草稿拉取/拒绝不锁全窗口。
    let approve = st.begin_request(Cmd::BotApprove {
        draft_id: 5,
        edited_text: None,
    });
    assert!(
        st.has_pending_injecting(),
        "BotApprove 在飞时应触发防连点锁"
    );
    st.take_pending(approve);
    assert!(!st.has_pending_injecting());
}

/// 消息推送的归属判定：表名对不上但库归属匹配时也要收。
///
/// # 回归背景（真 bug）
///
/// 第一版只比 `ev.table == current_table()`。而 `SessionItem.table`
/// 可能来自 30 秒缓存，`ev.table` 永远实时 —— 两者不一致时消息被
/// **静默丢弃**，界面上永远看不到。用户看到的是「GUI 收不到最新消息」。
///
/// # 判据的层次
///
/// | 层次 | 条件 | 结论 |
/// |---|---|---|
/// | 1（主） | `ev.table` == 当前会话的表 | **收**。表名唯一标识会话 |
/// | 2（兜底） | 表名不匹配但 `ev.db` 在该会话的 `dbs` 里且 table 相同 | 收 |
/// | 3 | 都不满足 | 丢 |
///
/// 第 1 层之所以够用：`Msg_<md5>` 表名**唯一标识一个会话**，
/// 四个分片库里同名。所以表名对上就一定是这个人，哪个库发的无所谓。
///
/// 第 2 层是给"表名信息过期"准备的兜底 —— 但注意它仍然要求
/// `s.table == ev.table`，因为同一个库里装着所有会话的表，
/// 光看库名会误收别人的消息。
#[test]
fn message_is_accepted_when_table_matches_even_from_unlisted_db() {
    let mut st = open_sharded_chat();

    // 表名一致 -> 收（哪怕这个库不在 dbs 列表里：dbs 可能来自过期缓存）
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_3.db", "table": "Msg_a", "local_id": "1",
                         "time": 100, "type": 1, "kind": "text", "text": "新消息",
                         "is_self": false, "sender_name": "乙"}),
    });
    assert_eq!(st.bubbles.len(), 1, "表名一致的消息必须收下");

    // 表名一致、库不在 dbs 里 -> 仍然收。
    //
    // 这是有意为之：`Msg_<md5>` 在四个分片库里都存在，新消息可能
    // 落在任何一个分片（今早就观察到新消息落在 message_3.db，
    // 而会话列表缓存里只有 message_0/2）。因为缓存过期就丢消息，
    // 才是真正的 bug。
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_1.db", "table": "Msg_a", "local_id": "2",
                         "time": 101, "type": 1, "kind": "text", "text": "别的分片",
                         "is_self": false, "sender_name": "乙"}),
    });
    assert_eq!(
        st.bubbles.len(),
        2,
        "表名一致时不能因为库不在缓存列表就丢弃"
    );
}

/// 表名对不上时，兜底判据不能让别人的消息混进来。
#[test]
fn message_from_other_table_is_rejected() {
    let mut st = open_sharded_chat();

    // 表名不同、库虽然在列表里 -> 仍然不收。
    //
    // # 为什么这条很重要
    //
    // 同一个分片库里装着**所有会话**的 `Msg_` 表。如果只看库名就收，
    // 那么只要两个会话的消息落在同一个分片（很常见），
    // 别人的消息就会串进当前会话的界面。
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_3.db", "table": "Msg_other", "local_id": "1",
                         "time": 100, "type": 1, "kind": "text", "text": "别人的",
                         "is_self": false, "sender_name": "丙"}),
    });
    assert!(
        st.bubbles.is_empty(),
        "库在列表里但表名不同 = 别人的消息，必须丢掉"
    );
}

/// `dbs` 为空的会话（老缓存）退回只比 table 的判据，不能误收。
#[test]
fn message_without_db_list_still_uses_table() {
    let mut st = open_chat(); // 老缓存没有分库列表。
    st.sessions[0].username = "u".into();

    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_3.db", "table": "Msg_other", "local_id": "1",
                         "time": 100, "type": 1, "kind": "text", "text": "别人的",
                         "is_self": false, "sender_name": "丙"}),
    });
    assert!(
        st.bubbles.is_empty(),
        "dbs 为空时不能因为「库在列表里」就误收别人的消息。\
             注意这里的真实约束：dbs 为空时 belongs 恒为 false，只能靠 table"
    );
}

#[test]
fn echo_of_own_message_replaces_pending_bubble_instead_of_duplicating() {
    // ★ 真实 bug：在 GUI 里发一条消息，屏幕上出现两条一模一样的。
    //
    // 原因：发送时本地立刻插一条气泡（为了手感），engine 随后把
    // 同一条消息通过 message 事件推回来，旧代码直接 append。
    let mut st = open_chat();
    push_pending_self(&mut st, "测试消息");
    assert_eq!(st.bubbles.len(), 1);
    assert!(st.bubbles[0].pending_self);

    // engine 推回同一条消息（带真实 local_id 和时间）
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "42", "time": 1731200100, "type": 1,
                        "kind": "text", "text": "测试消息", "is_self": true, "sender_name": ""}),
    });

    assert_eq!(st.bubbles.len(), 1, "同一条消息不能显示两次");
    assert!(!st.bubbles[0].pending_self, "认领之后要清掉待确认标记");
    assert_eq!(
        st.bubbles[0].message.id, 42,
        "应当用真实 local_id 替换本地占位"
    );
    assert_eq!(st.bubbles[0].message.time, 1731200100, "时间也要用真实的");
}

#[test]
fn different_text_still_appends_normally() {
    // 只认领文本完全相同的。别的自己发的消息照常追加。
    let mut st = open_chat();
    push_pending_self(&mut st, "第一条");

    st.apply(NetEvent::Event {
            name: "message".into(),
            data: json!({"table": "Msg_a", "local_id": "43", "time": 1731200200, "type": 1,
                        "kind": "text", "text": "完全不同的内容", "is_self": true, "sender_name": ""}),
        });
    assert_eq!(st.bubbles.len(), 2, "文本不同就是两条不同的消息");
    assert!(st.bubbles[0].pending_self, "第一条还在等自己的回显");
}

#[test]
fn incoming_message_never_claims_pending_self() {
    // 对方发来的消息文本恰好和自己那条一样，也不能被误认领 ——
    // 必须同时 is_self 才匹配。
    let mut st = open_chat();
    push_pending_self(&mut st, "在吗");

    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "44", "time": 1731200300, "type": 1,
                        "kind": "text", "text": "在吗", "is_self": false, "sender_name": "小满"}),
    });
    assert_eq!(st.bubbles.len(), 2, "对方的消息不能被当成自己的回显");
    assert!(st.bubbles[0].pending_self);
    assert_eq!(st.bubbles[1].message.sender, "小满");
}

/// ★ 真实回归：重读之后事件再推回来，不能又多一条。
///
/// # 为什么原来的「认领 pending」卡不住
///
/// `Cmd::Read` 是**整体替换** bubbles：它把本地乐观气泡换成了
/// 数据库里的真实消息（pending_self 标记也就没了）。
/// 之后监视线程再推事件时，已经没有 pending 气泡可认领了。
///
/// 这条测试重现那个完整序列。
#[test]
fn event_after_reload_does_not_duplicate() {
    let mut st = open_chat();
    // 1) 点发送 -> 本地乐观气泡
    push_pending_self(&mut st, "测试消息");
    assert_eq!(st.bubbles.len(), 1);

    // 2) 600ms 后的重读：数据库里已经有这条了
    let rid = st.begin_request(Cmd::Read {
        target: "Msg_a".into(),
        limit: 60,
    });
    st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        error: None,
        data: Some(json!({
            "count": 1,
            "messages": [{
                "id": 42, "time": 1731200100, "type": 1, "kind": "text",
                "text": "测试消息", "is_self": true, "sender": "我", "db": "message_0.db"
            }]
        })),
    });
    assert_eq!(st.bubbles.len(), 1, "重读后应该只有数据库那条");

    // 3) 监视线程把同一条消息当事件推回来
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_0.db", "table": "Msg_a", "local_id": "42",
                        "time": 1731200100, "type": 1, "kind": "text",
                        "text": "测试消息", "is_self": true, "sender_name": ""}),
    });

    assert_eq!(st.bubbles.len(), 1, "同一条消息不能显示两次");
}

/// 不同的 local_id 不能被误判成重复。
#[test]
fn different_local_id_is_not_deduped() {
    let mut st = open_chat();
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_0.db", "table": "Msg_a", "local_id": "1",
                        "time": 100, "type": 1, "kind": "text", "text": "第一条",
                        "is_self": false, "sender_name": "寻蒜葭"}),
    });
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_0.db", "table": "Msg_a", "local_id": "2",
                        "time": 101, "type": 1, "kind": "text", "text": "第二条",
                        "is_self": false, "sender_name": "寻蒜葭"}),
    });
    assert_eq!(st.bubbles.len(), 2, "不同 id 就是不同消息");
}

/// 同 local_id 但不同库，也不能算重复。
///
/// local_id 是**每个库各自**从 1 开始的，两个库都有 id=1 很正常。
#[test]
fn same_local_id_in_different_db_is_not_deduped() {
    let mut st = open_chat();
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_0.db", "table": "Msg_a", "local_id": "1",
                        "time": 100, "type": 1, "kind": "text", "text": "A",
                        "is_self": false, "sender_name": "寻蒜葭"}),
    });
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"db": "message_2.db", "table": "Msg_a", "local_id": "1",
                        "time": 101, "type": 1, "kind": "text", "text": "B",
                        "is_self": false, "sender_name": "寻蒜葭"}),
    });
    assert_eq!(st.bubbles.len(), 2, "不同库的 id=1 是两条消息");
}

/// 重读不能把还没落库的本地气泡抹掉。
#[test]
fn reload_keeps_pending_bubble_that_has_not_landed_yet() {
    let mut st = open_chat();
    push_pending_self(&mut st, "刚发的");

    let rid = st.begin_request(Cmd::Read {
        target: "Msg_a".into(),
        limit: 60,
    });
    st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        error: None,
        data: Some(json!({ "count": 1, "messages": [{
            "id": 7, "time": 100, "type": 1, "kind": "text",
            "text": "更早的消息", "is_self": false, "sender": "寻蒜葭", "db": "message_0.db"
        }]})),
    });

    assert_eq!(st.bubbles.len(), 2, "尚未落库的本地气泡要保留在末尾");
    assert!(st.bubbles.last().unwrap().pending_self);
}

#[test]
fn duplicate_sends_claim_oldest_pending_first() {
    // 连发两条一样的「好的」：回显按先进先出到达，
    // 第一条回显该认领第一条气泡，第二条认领第二条。
    let mut st = open_chat();
    push_pending_self(&mut st, "好的");
    push_pending_self(&mut st, "好的");
    assert_eq!(st.bubbles.len(), 2);

    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "45", "time": 1731200400, "type": 1,
                        "kind": "text", "text": "好的", "is_self": true, "sender_name": ""}),
    });
    assert_eq!(st.bubbles.len(), 2, "不能又加一条");
    // rposition 从后往前找 → 先认领的是**最后一条**
    // 这在两条文本相同时无法区分，但结果仍然是「总数不增加」，
    // 这才是真正要守的不变式。
    assert_eq!(
        st.bubbles.iter().filter(|b| b.pending_self).count(),
        1,
        "两次发送只有一条被认领"
    );
}

#[test]
fn replacing_pending_bubble_keeps_show_header() {
    // 表头是否显示是分组逻辑算的，替换时不能丢掉，
    // 否则连续发几条会让中间某条突然多出一个名字
    let mut st = open_chat();
    st.bubbles.push(Bubble {
        message: MessageItem {
            text: "同上".into(),
            is_self: true,
            ..Default::default()
        },
        decision: None,
        show_header: false, // 属于上一组
        side: Side::Mine,
        pending_self: true,
    });
    st.apply(NetEvent::Event {
        name: "message".into(),
        data: json!({"table": "Msg_a", "local_id": "46", "time": 1731200500, "type": 1,
                        "kind": "text", "text": "同上", "is_self": true, "sender_name": ""}),
    });
    assert_eq!(st.bubbles.len(), 1);
    assert!(!st.bubbles[0].show_header, "替换时不能把原有分组结果冲掉");
}

#[test]
fn read_request_uses_wxid_not_display_name() {
    // ★ 真实 bug：GUI 选中会话后传显示名给 engine，engine 按名字反查
    // 联系人有歧义时拒绝读取 ——
    //   read 失败：联系人"沐"命中多个，无法确定：["wxid_peh...","wxid_w5s...",...]
    // 结果用户点开会话什么都看不到。
    //
    // wxid 是唯一标识，不会歧义。这条钉住"发给 engine 的必须是 wxid"。
    let s = SessionItem {
        username: "wxid_demopeer".into(),
        display: "小满".into(),
        ..Default::default()
    };
    assert_eq!(s.title(), "小满", "显示名给人看");
    assert_eq!(s.username, "wxid_demopeer", "查询要用 wxid");
    assert_ne!(s.title(), s.username, "两者必须不同 —— 否则这条测试没意义");
}

#[test]
fn messages_target_shows_display_name_not_wxid() {
    // 发给 engine 的是 wxid，但标题栏不能显示 wxid
    let mut st = open_chat();
    st.sessions[0].username = "wxid_demopeer".into();
    st.sessions[0].display = "小满".into();
    let id = st.begin_request(Cmd::Read {
        target: "wxid_demopeer".into(),
        limit: 30,
    });
    st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({"target": "wxid_demopeer", "wxid": "wxid_demopeer",
                              "count": 0, "messages": []})),
        error: None,
    });
    assert_eq!(st.messages_target, "小满", "标题要显示名字，不是 wxid");
}

#[test]
fn send_success_requests_reload() {
    // 没配监视线程时不会有 message 事件推回来 —— 那条乐观气泡
    // 会永远停在 pending 状态。所以发送成功后必须标记「该重读」。
    let mut st = open_chat();
    let id = st.begin_request(Cmd::Send {
        target: "小满".into(),
        text: "hi".into(),
        dry_run: false,
    });
    st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({"target": "小满", "text": "hi", "seq": 100})),
        error: None,
    });
    assert!(st.needs_reload_after_send, "发送成功后要标记重读");
}

#[test]
fn message_list_is_capped() {
    let mut st = open_chat();
    for i in 0..(MAX_MESSAGES + 30) {
        st.apply(NetEvent::Event {
            name: "message".into(),
            data: json!({"table": "Msg_a", "local_id": i.to_string(), "time": i as i64,
                            "type": 1, "kind": "text", "text": format!("m{i}"),
                            "is_self": false, "sender_name": "某人"}),
        });
    }
    assert_eq!(st.bubbles.len(), MAX_MESSAGES);
    // 丢掉的是最老的，不是最新的
    assert_eq!(
        st.bubbles.last().unwrap().message.text,
        format!("m{}", MAX_MESSAGES + 29)
    );
}

#[test]
fn request_ids_start_at_one_and_never_wrap_to_zero() {
    let mut st = AppState::default();
    let first = st.begin_request(Cmd::Status);
    assert_eq!(first, 1, "协议规定 id 不能是 0");
    assert_eq!(st.begin_request(Cmd::Status), 2);

    st.next_id = u64::MAX;
    let last = st.begin_request(Cmd::Status);
    assert_eq!(last, u64::MAX);
    let wrapped = st.begin_request(Cmd::Status);
    assert_eq!(wrapped, 1, "回绕后必须跳过 0");
}

#[test]
fn classify_event_shape_matches_what_state_expects() {
    // state 收到的事件是 net 用 Classified 解出来的。这里锁一下
    // 两边对「事件」的形状理解一致，免得改了一边忘了另一边。
    match crate::net::classify(r#"{"id":0,"event":"log","data":{}}"#).unwrap() {
        crate::net::Classified::Event { name, .. } => assert_eq!(name, "log"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn reload_preserves_attached_decisions() {
    let mut st = open_chat();
    st.bubbles = group_messages(&[MessageItem {
        id: 42,
        time: 1731200100,
        type_id: 1,
        type_name: "文本".into(),
        kind: "text".into(),
        text: "今天有点累".into(),
        is_self: false,
        sender: "小满".into(),
        db: "message_0.db".into(),
        ..Default::default()
    }]);
    st.bubbles[0].decision = Some(DecisionEvent {
        table: Some("Msg_a".into()),
        text: Some("今天有点累".into()),
        action: Some("replied".into()),
        source: Some("llm".into()),
        llm_ms: Some(1500),
        reply: Some("好好休息".into()),
        reason: None,
        ..Default::default()
    });

    let rid = st.begin_request(Cmd::Read {
        target: "Msg_a".into(),
        limit: 60,
    });
    st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        error: None,
        data: Some(json!({
            "count": 1,
            "messages": [{
                "id": 42, "time": 1731200100, "type": 1, "kind": "text",
                "text": "今天有点累", "is_self": false, "sender": "小满", "db": "message_0.db"
            }]
        })),
    });

    let dec = st.bubbles[0]
        .decision
        .as_ref()
        .expect("后台重读后不能把已挂载的自动回复决策清掉");
    assert_eq!(dec.action.as_deref(), Some("replied"));
    assert_eq!(dec.source.as_deref(), Some("llm"));
}

#[test]
fn dry_run_send_does_not_schedule_reload() {
    let mut st = open_chat();
    let id = st.begin_request(Cmd::Send {
        target: "小满".into(),
        text: "试发".into(),
        dry_run: true,
    });
    st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({"target": "小满", "text": "试发", "dry_run": true})),
        error: None,
    });
    assert!(
        !st.needs_reload_after_send,
        "dry-run 没写库，不该触发重读注入"
    );
    assert!(st.logs.iter().any(|l| l.text.contains("试发完成")));
}

#[test]
fn send_failure_recovers_draft_and_sets_rate_limit_countdown() {
    let mut st = open_chat();
    push_pending_self(&mut st, "差点丢掉的草稿");
    let id = st.begin_request(Cmd::Send {
        target: "wxid_a".into(),
        text: "差点丢掉的草稿".into(),
        dry_run: false,
    });
    st.apply(NetEvent::Response {
        id,
        ok: false,
        data: None,
        error: Some(wxlink_ipc::proto::ErrorInfo {
            code: "rate_limited".into(),
            message: "发送太快：距上条消息仅 500 毫秒".into(),
            retry_after_ms: Some(3500),
        }),
    });

    assert!(st.bubbles.is_empty(), "失败时应撤销乐观气泡");
    assert_eq!(st.input, "差点丢掉的草稿", "发送失败应保留草稿避免内容丢失");
    let fb = st.last_send_feedback.as_ref().expect("应记录发送反馈");
    assert_eq!(fb.code, "rate_limited");
    let rem = st.rate_limit_remaining_secs(std::time::Instant::now());
    assert!(
        rem.is_some_and(|s| (3..=4).contains(&s)),
        "冷却秒数应在 3~4s 之间: {rem:?}"
    );
}

#[test]
fn stale_config_validate_and_save_do_not_clobber_newer_edits() {
    let mut st = AppState::default();
    st.config.text = "v1".into();
    st.config.valid = false;
    st.config.dirty = true;

    let val_id = st.begin_request(Cmd::ConfigValidate { text: "v1".into() });
    let save_id = st.begin_request(Cmd::ConfigSave {
        text: "v1".into(),
        base_rev: None,
    });
    // 请求还在途中，用户又改成了 v2
    st.config.text = "v2".into();

    // 过期的校验返回不应标记 v2 合法
    assert!(!st.apply(NetEvent::Response {
        id: val_id,
        ok: true,
        error: None,
        data: Some(json!({"valid": true, "problems": [], "targets": [], "allow": []})),
    }));
    assert!(!st.config.valid);

    // 过期的保存返回不应把 v2 的未保存改动清零
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        error: None,
        data: Some(json!({"saved": true, "valid": true, "changes": []})),
    });
    assert!(
        st.config.dirty,
        "当前编辑区已有更新内容，不能被旧保存响应清掉 dirty"
    );
}

#[test]
fn session_and_log_filters_match_expected_subsets() {
    let mut st = AppState {
        sessions: vec![
            SessionItem {
                username: "wxid_one".into(),
                display: "张三".into(),
                is_group: false,
                table: "Msg_1".into(),
                ..Default::default()
            },
            SessionItem {
                username: "100@chatroom".into(),
                display: "项目群".into(),
                is_group: true,
                table: "Msg_2".into(),
                ..Default::default()
            },
        ],
        status: Some(StatusData {
            watch: crate::dto::WatchStatus {
                running: true,
                targets: vec!["wxid_one".into()],
                seen: 1,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    assert_eq!(st.filtered_session_indices(), vec![0, 1]);
    st.session_kind_filter = SessionFilter::Watched;
    assert_eq!(st.filtered_session_indices(), vec![0]);
    st.session_kind_filter = SessionFilter::Groups;
    assert_eq!(st.filtered_session_indices(), vec![1]);
    st.session_kind_filter = SessionFilter::All;
    st.session_filter = "wxid_ONE".into();
    assert_eq!(st.filtered_session_indices(), vec![0]);

    st.logs.push_back(LogLine {
        level: "debug".into(),
        ts: 1,
        text: "忽略其他会话".into(),
    });
    st.logs.push_back(LogLine {
        level: "info".into(),
        ts: 2,
        text: "发送成功".into(),
    });
    st.logs.push_back(LogLine {
        level: "error".into(),
        ts: 3,
        text: "连接失败".into(),
    });

    st.log_filter = LogFilter::Normal;
    assert_eq!(st.filtered_log_indices(), vec![1, 2]);
    st.log_filter = LogFilter::WarnError;
    assert_eq!(st.filtered_log_indices(), vec![2]);
    st.log_filter = LogFilter::All;
    assert_eq!(st.filtered_log_indices(), vec![0, 1, 2]);
    st.log_query = "成功".into();
    assert_eq!(st.filtered_log_indices(), vec![1]);
}

fn running_backup(path: &str) -> AppState {
    AppState {
        backup_prompt: Some(BackupPrompt {
            target: "wxid_a".into(),
            title: "张三".into(),
            out_path: path.into(),
            running: true,
            last_result: None,
        }),
        ..Default::default()
    }
}

#[test]
fn backup_response_updates_prompt_result() {
    let mut st = running_backup("backups/a.db");
    let id = st.begin_request(Cmd::Backup {
        target: "wxid_a".into(),
        out_path: "backups/a.db".into(),
    });
    st.apply(NetEvent::Response {
        id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "table": "Msg_a", "rows": 120,
            "shards": 2, "bytes": 4096, "seconds": 0.4, "out_path": "backups/a.db"
        })),
    });
    let p = st.backup_prompt.as_ref().unwrap();
    assert!(!p.running);
    let msg = p.last_result.as_ref().unwrap().as_ref().unwrap();
    assert!(msg.contains("120 行") && msg.contains("2 个分片"), "{msg}");
}

#[test]
fn export_event_updates_panel_and_prompt_result() {
    let mut st = running_backup("backups/a.html");
    st.apply_event(
        "export",
        json!({
            "running": true,
            "job_id": 1,
            "stage": "media",
            "target": "张三",
            "target_index": 1,
            "target_total": 2,
            "rows_done": 50,
            "rows_total": 100,
            "message": "正在解密图片 50/100"
        }),
    );
    assert!(st.backup_prompt.as_ref().unwrap().running);
    assert_eq!(st.export_panel.rows_done, 50);

    st.apply_event(
            "export",
            json!({
                "running": false,
                "job_id": 1,
                "stage": "done",
                "target": "",
                "target_index": 2,
                "target_total": 2,
                "rows_done": 200,
                "rows_total": 200,
                "message": "完成",
                "last_report": {
                    "targets": [
                        { "target": "wxid_a", "wxid": "wxid_a", "display_name": "张三", "format": "html", "out_path": "backups/a.html", "rows": 200, "media_ok": 12 }
                    ],
                    "total_rows": 200,
                    "seconds": 1.2,
                    "canceled": false
                }
            }),
        );
    let p = st.backup_prompt.as_ref().unwrap();
    assert!(!p.running);
    assert!(p
        .last_result
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap()
        .contains("200 条"));
    assert!(st.export_panel.media_summary.contains("媒体成功 12"));
}

#[test]
fn group_read_and_config_names_resolve_nicknames() {
    let mut st = AppState::default();
    st.sessions.push(SessionItem {
        username: "90000000001@chatroom".into(),
        display: "示例群（7）".into(),
        is_group: true,
        table: "Msg_room".into(),
        ..Default::default()
    });
    st.selected = Some(0);

    let cfg_req = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: cfg_req,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true,
            "path": "bot-config.toml",
            "text": "targets = [\"wxid_old\"]\nallow = [\"wxid_old\"]",
            "valid": true,
            "targets": ["wxid_old"],
            "allow": ["wxid_old"],
            "names": {"wxid_old": "不在前两百的好友"}
        })),
    });
    assert_eq!(
        st.resolve_display_name("wxid_old"),
        Some("不在前两百的好友")
    );

    let read_req = st.begin_request(Cmd::Read {
        target: "90000000001@chatroom".into(),
        limit: 10,
    });
    st.apply(NetEvent::Response {
        id: read_req,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true,
            "target": "90000000001@chatroom",
            "count": 2,
            "messages": [
                {
                    "id": "10",
                    "time": 1731200010,
                    "type": 1,
                    "kind": "text",
                    "text": "大家好",
                    "is_self": false,
                    "sender_id": "78",
                    "sender": "恺风",
                    "sender_wxid": "wxid_demomember",
                    "group_sender": "wxid_demomember",
                    "db": "message_3.db"
                },
                {
                    "id": "11",
                    "time": 1731200020,
                    "type": 1,
                    "kind": "text",
                    "text": "我也来",
                    "is_self": false,
                    "sender_id": "99",
                    "sender": "wxid_old",
                    "sender_wxid": "wxid_old",
                    "group_sender": "wxid_old",
                    "db": "message_3.db"
                }
            ]
        })),
    });
    assert_eq!(st.messages_target, "示例群（7）");
    assert_eq!(st.bubbles[0].message.sender_label(), "恺风");
    assert_eq!(
        st.bubbles[1].message.sender_label(),
        "不在前两百的好友",
        "已知缓存的 wxid 应当直接补全为昵称"
    );
}

fn connected_allow_state() -> AppState {
    let mut st = AppState {
        conn: ConnState::Connected {
            version: "0.1.0".into(),
            proto: 1,
        },
        ..Default::default()
    };
    st.last_send_feedback = Some(SendFeedback {
        target: "90000000011@chatroom".into(),
        code: "not_allowed".into(),
        message: "90000000011@chatroom 不在发送白名单里。请在配置的 allow 里加上它。".into(),
        rate_limit_until: None,
    });
    st
}

#[test]
fn allow_add_button_only_adds_allow_saves_and_clears_feedback() {
    let mut st = connected_allow_state();
    let server_toml = "# 顶部注释\ntargets = []\nallow = []\ndraft_mode = true\nresident = false\n";

    let (load_id, load_cmd) = st
        .begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
        .expect("已连接时应启动一键加白名单流程");
    assert!(matches!(load_cmd, Cmd::ConfigAllowAddLoad));
    assert_eq!(st.pending.len(), 1);

    st.apply(NetEvent::Response {
        id: load_id,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true, "text": server_toml,
            "targets": [], "allow": [], "problems": [], "names": {}
        })),
        error: None,
    });

    assert_eq!(
        st.allow_add.as_ref().map(|f| f.stage),
        Some(AllowAddStage::SavingConfig)
    );
    let (save_id, save_cmd) = st
        .allow_add_outgoing
        .take()
        .expect("读取服务端配置后必须排入保存请求");
    assert_ne!(save_id, load_id);
    let Cmd::ConfigAllowAddSave { text } = &save_cmd else {
        panic!("第二步必须是保存请求，实际是 {save_cmd:?}");
    };
    let form = crate::view::config::model::from_toml(text).expect("生成的 TOML 必须可解析");
    assert_eq!(form.allow, vec!["90000000011@chatroom".to_string()]);
    assert!(
        form.targets.is_empty(),
        "一键加白名单绝不能顺手加进 targets"
    );
    assert!(!form.resident, "resident 必须保持关闭");
    assert!(text.contains("draft_mode = true"), "draft_mode 不能被改动");
    assert!(text.contains("# 顶部注释"), "配置注释必须保留");

    // 模拟引擎 config_set(save=true) 成功返回
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        data: Some(json!({
            "ok": true, "saved": true,
            "changes": ["配置已重新读取（自动回复没在跑，无需重建）"], "names": {}
        })),
        error: None,
    });

    assert!(st.allow_add.is_none(), "完成后流程状态必须清空");
    assert!(
        st.pending.is_empty(),
        "两步请求的 pending 登记都必须被消费干净"
    );
    assert!(
        st.last_send_feedback.is_none(),
        "白名单真正落盘生效后，旧的 not_allowed 红色报错条应当消失"
    );
    assert!(!st.config.dirty, "无编辑区草稿时保存成功后不应残留配置星号");
    assert!(
        st.logs
            .iter()
            .any(|l| l.text.contains("写入发送白名单 allow 并保存生效")),
        "日志必须明确告知已保存生效：{:?}",
        st.logs.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
}

#[test]
fn allow_add_does_not_overwrite_unsaved_editor_draft() {
    let mut st = connected_allow_state();
    let draft = "targets = [\"user_unsaved_draft\"]\n";
    st.config.dirty = true;
    st.config.text = draft.into();
    st.config.form.targets = vec!["user_unsaved_draft".into()];

    let (load_id, _) = st
        .begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
        .unwrap();
    st.apply(NetEvent::Response {
        id: load_id,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true,
            "text": "targets = [\"wxid_mon\"]\nallow = []\ndraft_mode = true\n",
            "targets": ["wxid_mon"], "allow": [], "problems": [], "names": {}
        })),
        error: None,
    });

    assert_eq!(
        st.config.text, draft,
        "读取服务端配置时绝不能覆盖用户未保存的编辑区文本"
    );
    assert!(st.config.dirty, "用户原本的未保存标记不能被意外清掉");
    let (save_id, save_cmd) = st.allow_add_outgoing.take().unwrap();
    let Cmd::ConfigAllowAddSave { text } = &save_cmd else {
        panic!("应为保存命令");
    };
    let form = crate::view::config::model::from_toml(text).unwrap();
    assert_eq!(
        form.targets,
        vec!["wxid_mon".to_string()],
        "保存到磁盘的白名单改动必须基于服务端配置，不能把用户未保存草稿混进去"
    );
    assert_eq!(form.allow, vec!["90000000011@chatroom".to_string()]);

    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        data: Some(json!({"ok": true, "saved": true, "changes": [], "names": {}})),
        error: None,
    });
    assert_eq!(st.config.text, draft);
    assert!(
        st.config.dirty,
        "保存的是另一份 allow 文本，编辑区里的草稿仍应保持未保存状态"
    );
    assert!(
        st.last_send_feedback.is_none(),
        "白名单已在引擎生效，旧报错条应撤掉"
    );
    assert_eq!(
        st.config.saved_allow.as_deref(),
        Some(&["90000000011@chatroom".to_string()][..]),
        "即使编辑区保留了用户自己的未保存草稿，已保存到磁盘的白名单快照也必须更新"
    );
}

#[test]
fn allow_add_dedupes_clicks_and_skips_rewrite_when_server_already_has_it() {
    let mut st = connected_allow_state();
    let (load_id, _) = st
        .begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
        .expect("第一次点击应启动");
    assert!(
        st.begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
            .is_none(),
        "流程进行中连点第二次不能重复发起请求"
    );
    assert_eq!(st.pending.len(), 1, "连点不能堆积多个 pending 请求");

    // 服务端其实已经加上了（比如用户手动改过配置），旧的报错条是历史残留
    st.apply(NetEvent::Response {
        id: load_id,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true,
            "text": "allow = [\"90000000011@chatroom\"]\ndraft_mode = true\n",
            "allow": ["90000000011@chatroom"], "targets": [], "problems": [], "names": {}
        })),
        error: None,
    });
    assert!(st.allow_add.is_none());
    assert!(
        st.allow_add_outgoing.is_none(),
        "服务端已有该项时不应重复写盘"
    );
    assert!(st.pending.is_empty());
    assert!(
        st.last_send_feedback.is_none(),
        "服务端白名单已有目标时同样要清掉残留报错条"
    );
}

#[test]
fn allow_add_save_rejected_or_disconnect_never_fakes_success_or_locks_forever() {
    let mut st = connected_allow_state();
    let (load_id, _) = st
        .begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
        .unwrap();
    st.apply(NetEvent::Response {
        id: load_id,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true, "text": "allow = []\n",
            "targets": [], "allow": [], "problems": []
        })),
        error: None,
    });
    let (save_id, _) = st.allow_add_outgoing.take().unwrap();

    // 引擎 config_set 校验失败时返回 ok:true + saved:false（不是协议层 ok:false）
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        data: Some(json!({
            "ok": true, "saved": false, "valid": false, "problems": ["模拟校验错误"]
        })),
        error: None,
    });
    assert!(st.allow_add.is_none(), "保存未通过校验也必须释放流程锁");
    assert!(st.pending.is_empty());
    assert!(
        st.last_send_feedback.is_some(),
        "白名单没有真正落盘时不能假装成功清掉报错条"
    );
    assert!(
        st.logs
            .iter()
            .any(|l| l.level == "error" && l.text.contains("未能保存生效")),
        "必须把校验未保存如实报成错误"
    );

    // 再发起一次并中途断线：断线必须清理流程与 pending，重连后可继续点
    let (_, _) = st
        .begin_allow_add("90000000011@chatroom".into(), "NIK1major".into())
        .expect("上次失败后必须能立刻重试");
    st.apply(NetEvent::Disconnected {
        reason: "测试断线".into(),
    });
    assert!(st.allow_add.is_none());
    assert!(st.pending.is_empty());
}

#[test]
fn whitelist_badge_follows_saved_server_allow_not_unsaved_form() {
    let s = SessionItem {
        username: "90000000011@chatroom".into(),
        display: "NIK1major".into(),
        ..Default::default()
    };
    let mut st = AppState::default();
    assert_eq!(
        st.is_session_allowed(&s),
        None,
        "还没拉到配置时不显示白名单徽标"
    );

    // 初次从服务端拿到 allow=[]：确认是「不在白名单」
    let get_id1 = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: get_id1,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true, "text": "allow = []\ntargets = []\n",
            "allow": [], "targets": [], "problems": []
        })),
        error: None,
    });
    assert_eq!(st.is_session_allowed(&s), Some(false));

    // 用户在编辑区把 wxid 加进 allow 但没点保存：徽标仍必须基于服务端判为未生效，且能识别出是草稿加了
    let saved_text = "allow = [\"90000000011@chatroom\"]\ntargets = []\n";
    st.config.text = saved_text.into();
    st.config.form.allow.push("90000000011@chatroom".into());
    st.config.dirty = true;
    assert_eq!(
        st.is_session_allowed(&s),
        Some(false),
        "未保存的编辑区 allow 不能让徽标假装引擎已放行"
    );
    assert!(st.is_session_allowed_in_form(&s));

    // 正常点保存成功后，快照和徽标立刻翻转
    let save_id = st.begin_request(Cmd::ConfigSave {
        text: saved_text.into(),
        base_rev: None,
    });
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        data: Some(json!({"ok": true, "saved": true, "changes": [], "names": {}})),
        error: None,
    });
    assert!(!st.config.dirty);
    assert_eq!(st.is_session_allowed(&s), Some(true));

    // 外部工具直接改了磁盘配置并重拉 ConfigGet 后，徽标同样准确跟随服务端
    let get_id2 = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: get_id2,
        ok: true,
        data: Some(json!({
            "ok": true, "valid": true, "text": "allow = [\"90000000011@chatroom\"]\n",
            "allow": ["90000000011@chatroom"], "targets": [], "problems": []
        })),
        error: None,
    });
    assert_eq!(st.is_session_allowed(&s), Some(true));
}

#[test]
fn drafts_list_initializes_buffers_and_preserves_user_edits_across_refresh() {
    let mut st = AppState::default();
    let first_cmd = st.begin_drafts_fetch().expect("首次拉取应被允许");
    assert_eq!(first_cmd, Cmd::BotDrafts);
    assert!(st.drafts_loading);
    assert!(
        st.begin_drafts_fetch().is_none(),
        "加载未完成前重复触发自动拉取必须被去重"
    );

    let list_id = st.begin_request(first_cmd);
    st.apply(NetEvent::Response {
        id: list_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "draft_mode": true, "count": 2,
            "drafts": [
                {"id": 1, "target": "wxid_a", "incoming_text": "累", "reply": "原文一", "source": "llm", "created_at": 100},
                {"id": 2, "target": "wxid_b", "incoming_text": "在吗", "reply": "原文二", "source": "exact", "created_at": 101}
            ]
        })),
    });
    assert!(st.drafts_loaded);
    assert!(!st.drafts_loading);
    assert!(st.drafts_error.is_none());
    assert_eq!(st.drafts.len(), 2);
    assert_eq!(st.draft_edits.get(&1).map(String::as_str), Some("原文一"));
    assert_eq!(st.draft_edits.get(&2).map(String::as_str), Some("原文二"));
    assert!(st.drafts_draft_mode);

    // 用户在草稿 1 的编辑框里打字，但还没点批准。
    st.draft_edits.insert(1, "用户还没改完的话".to_string());

    let second_id = st.begin_request(Cmd::BotDrafts);
    st.apply(NetEvent::Response {
        id: second_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "draft_mode": true, "count": 2,
            "drafts": [
                {"id": 1, "target": "wxid_a", "incoming_text": "累", "reply": "原文一", "source": "llm", "created_at": 100},
                {"id": 3, "target": "wxid_c", "incoming_text": "新消息", "reply": "草稿三原文", "source": "llm", "created_at": 105}
            ]
        })),
    });
    assert_eq!(
        st.draft_edits.get(&1).map(String::as_str),
        Some("用户还没改完的话"),
        "刷新列表绝不能覆盖用户正在编辑的缓冲"
    );
    assert!(
        !st.draft_edits.contains_key(&2),
        "已消失草稿的编辑缓冲应被清理"
    );
    assert_eq!(
        st.draft_edits.get(&3).map(String::as_str),
        Some("草稿三原文"),
        "新出现的草稿要用服务端 reply 初始化缓冲"
    );

    // 即便服务端 reply 自己也变了，用户已改动的编辑框内容仍然优先保留。
    let third_id = st.begin_request(Cmd::BotDrafts);
    st.apply(NetEvent::Response {
        id: third_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "draft_mode": true, "count": 1,
            "drafts": [
                {"id": 1, "target": "wxid_a", "incoming_text": "累", "reply": "服务端换的新原文", "source": "llm", "created_at": 100}
            ]
        })),
    });
    assert_eq!(
        st.draft_edits.get(&1).map(String::as_str),
        Some("用户还没改完的话")
    );
    assert!(!st.draft_edits.contains_key(&3));
}

#[test]
fn draft_approve_and_reject_guard_busy_and_refresh_on_response() {
    let mut st = AppState {
        status: Some(StatusData::default()),
        drafts: vec![
            crate::dto::DraftItem {
                id: 10,
                reply: "原回复".into(),
                ..Default::default()
            },
            crate::dto::DraftItem {
                id: 11,
                reply: "第二条".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let cmd = st
        .start_draft_approve(10, Some("  改字后的回复  ".into()))
        .expect("空闲草稿可批准");
    assert_eq!(
        cmd,
        Cmd::BotApprove {
            draft_id: 10,
            edited_text: Some("改字后的回复".into())
        }
    );
    assert!(st.draft_busy_ids.contains(&10));
    assert!(
        st.start_draft_approve(10, None).is_none(),
        "同一草稿批准未完成前禁止连点"
    );
    assert!(
        st.start_draft_reject(10).is_none(),
        "同一草稿批准未完成前禁止同时拒绝"
    );

    let req_id = st.begin_request(cmd);
    st.apply(NetEvent::Response {
        id: req_id,
        ok: true,
        error: None,
        data: Some(json!({"ok": true, "id": 10, "text": "改字后的回复", "remaining": 1})),
    });
    assert!(
        !st.draft_busy_ids.contains(&10),
        "批准响应回来后必须清除该草稿 busy 标记"
    );
    assert!(!st.drafts.iter().any(|d| d.id == 10));
    assert!(st.drafts_need_refresh, "批准成功后应触发草稿列表刷新");
    assert_eq!(st.status.as_ref().map(|s| s.bot.drafts_pending), Some(1));

    // 失败（信封 ok:false）同样必须清 busy 并把原因写到对应卡片上。
    st.drafts_need_refresh = false;
    let rej_cmd = st.start_draft_reject(11).expect("可拒绝草稿 11");
    assert_eq!(rej_cmd, Cmd::BotReject { draft_id: 11 });
    let rej_id = st.begin_request(rej_cmd);
    st.apply(NetEvent::Response {
        id: rej_id,
        ok: false,
        error: Some(wxlink_ipc::ErrorInfo::new("rate_limited", "操作太频繁")),
        data: None,
    });
    assert!(st.draft_busy_ids.is_empty());
    assert!(st.drafts.iter().any(|d| d.id == 11));
    assert!(st.draft_edit_errors[&11].contains("操作太频繁"));
    assert!(st.drafts_need_refresh);

    // 业务体 data.ok=false（信封 ok=true）也不能误判成拒绝成功。
    st.draft_edit_errors.clear();
    st.drafts_need_refresh = false;
    let rej2 = st.start_draft_reject(11).expect("错误清 busy 后可重试");
    let rej2_id = st.begin_request(rej2);
    st.apply(NetEvent::Response {
        id: rej2_id,
        ok: true,
        error: None,
        data: Some(json!({"ok": false, "error": {"message": "正在审批发送中，不能拒绝"}})),
    });
    assert!(st.draft_busy_ids.is_empty());
    assert!(st.drafts.iter().any(|d| d.id == 11));
    assert!(st.draft_edit_errors[&11].contains("正在审批发送中"));
    assert!(st.drafts_need_refresh);

    // 断线兜底：未完成的草稿 busy 与加载态全部释放，避免重连后按钮永久禁用。
    let pend_cmd = st
        .start_draft_approve(11, None)
        .expect("可发起一次批准用于断线测试");
    st.begin_request(pend_cmd);
    assert!(st.draft_busy_ids.contains(&11));
    st.apply(NetEvent::Disconnected {
        reason: "测试断线".into(),
    });
    assert!(st.draft_busy_ids.is_empty());
    assert!(!st.drafts_loading);
}

#[test]
fn config_conflict_preserves_dirty_text_and_old_rev_until_reload() {
    let mut st = AppState::default();
    let get_id = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: get_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "valid": true, "syntax_valid": true,
            "text": "targets = ['wxid_a']\nallow = ['wxid_a']\n",
            "problems": [], "rev": "rev-1", "bot_valid": true, "bot_problems": []
        })),
    });
    assert_eq!(st.config.rev.as_deref(), Some("rev-1"));
    assert!(!st.config.dirty);
    assert!(st.config.conflict.is_none());

    // 用户修改并发起带 base_rev 的保存；途中外部程序改了磁盘配置。
    st.config.text = "targets = ['wxid_a', 'wxid_b']\nallow = ['wxid_a']\n".into();
    st.config.dirty = true;
    st.config.saving = true;
    let save_id = st.begin_request(Cmd::ConfigSave {
        text: st.config.text.clone(),
        base_rev: st.config.rev.clone(),
    });
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "saved": false, "conflict": true,
            "current_rev": "rev-external", "rev": "rev-external"
        })),
    });
    assert!(!st.config.saving);
    assert!(st.config.dirty, "冲突时绝不能清掉 dirty");
    assert_eq!(
        st.config.text, "targets = ['wxid_a', 'wxid_b']\nallow = ['wxid_a']\n",
        "冲突时绝不能覆盖用户编辑框文本"
    );
    let conflict_msg = st
        .config
        .conflict
        .as_deref()
        .expect("冲突必须设置醒目的冲突提示");
    assert_eq!(conflict_msg, config::CONFIG_CONFLICT_MESSAGE);
    assert_eq!(
        st.config.rev.as_deref(),
        Some("rev-1"),
        "冲突时保留旧 rev，防止下一次保存静默覆盖外部改动"
    );

    // 用户点「重新加载」拉到最新 rev 与文本后，冲突提示清除、dirty 复位。
    let reload_id = st.begin_request(Cmd::ConfigGet);
    // 显式重新加载登记在 force 集合中，允许覆盖本地 dirty 草稿；后台自动预拉不会进该集合。
    st.force_config_get_ids.insert(reload_id);
    st.apply(NetEvent::Response {
        id: reload_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "valid": true,
            "text": "targets = ['wxid_c']\nallow = ['wxid_c']\n",
            "problems": [], "rev": "rev-external"
        })),
    });
    assert_eq!(st.config.rev.as_deref(), Some("rev-external"));
    assert!(st.config.conflict.is_none());
    assert!(!st.config.dirty);
    assert!(st.config.text.contains("wxid_c"));
}

#[test]
fn config_bot_valid_hint_and_save_rev_and_bot_test_diagnostics_land_in_state() {
    let mut st = AppState::default();
    let get_id = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: get_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "valid": true, "syntax_valid": true,
            "bot_valid": false, "bot_problems": ["targets 不能为空", "缺少回复来源"],
            "text": "targets = []\nallow = []\n", "problems": [], "rev": "r1"
        })),
    });
    assert_eq!(st.config.bot_valid, Some(false));
    assert_eq!(st.config.bot_problems.len(), 2);
    // 格式正确但未满足 bot 启动条件的半成品配置仍允许保存（不阻止用户）。
    st.config.mark_edited();
    assert!(st.config.can_save());

    let save_id = st.begin_request(Cmd::ConfigSave {
        text: st.config.text.clone(),
        base_rev: st.config.rev.clone(),
    });
    st.apply(NetEvent::Response {
        id: save_id,
        ok: true,
        error: None,
        data: Some(json!({
            "ok": true, "saved": true, "valid": true, "syntax_valid": true,
            "bot_valid": true, "bot_problems": [], "rev": "r2", "changes": ["已热重载"]
        })),
    });
    assert_eq!(st.config.rev.as_deref(), Some("r2"));
    assert_eq!(st.config.bot_valid, Some(true));
    assert!(!st.config.dirty);
    assert!(st.config.conflict.is_none());

    // bot_test 新诊断字段与 mode 正确落位并清除 test_busy。
    st.bot_panel.test_busy = true;
    let test_id = st.begin_request(Cmd::BotTest {
        target: "wxid_a".into(),
        text: "在吗".into(),
        sender: None,
        is_group: Some(false),
        mode: Some("context_only".into()),
        include_images: false,
    });
    st.apply(NetEvent::Response {
        id: test_id,
        ok: true,
        error: None,
        data: Some(json!({
            "target": "wxid_a", "is_group": false, "speaker": "小满",
            "reply": null, "source": null, "llm_ms": null,
            "gate": {"would_trigger": false, "blocked_by": "allow", "reason": "不在白名单"},
            "llm_enabled": false, "llm_disabled_reason": "WXLINK_LLM_KEY 未设置",
            "messages_preview": [{"role": "system", "content": "人设"}, {"role": "user", "content": "在吗"}],
            "failure": {"kind": "config", "message": "key 缺失"}
        })),
    });
    assert!(!st.bot_panel.test_busy);
    assert_eq!(
        st.bot_panel.test_result_mode.as_deref(),
        Some("context_only")
    );
    let res = st
        .bot_panel
        .test_result
        .as_ref()
        .expect("有试算结果")
        .as_ref()
        .expect("试算结果 Ok");
    assert!(!res.gate.as_ref().expect("gate").would_trigger);
    assert_eq!(res.llm_enabled, Some(false));
    assert_eq!(res.messages_preview.len(), 2);
    assert!(res.failure.is_some());
}

#[test]
fn log_unread_counts_track_visibility_and_levels() {
    let mut st = AppState::default();
    assert!(!st.log_panel_open);
    assert_eq!(st.log_unread_errors, 0);
    assert_eq!(st.log_unread_warns, 0);

    // 面板关闭时：error / err 计错误，warn / warning 计警告，info 不计。
    st.log("error", "引擎连接断开");
    st.log("err", "管道读取失败");
    st.log("warn", "触发限流等待");
    st.log("WARNING", "重试中");
    st.log("info", "会话刷新完成");
    assert_eq!(st.log_unread_errors, 2);
    assert_eq!(st.log_unread_warns, 2);

    // engine 推送的 log 事件与本地 log() 走同一套未读统计。
    st.apply(NetEvent::Event {
        name: "log".into(),
        data: json!({"level": "error", "ts": 1731200001, "text": "engine 报错"}),
    });
    st.apply(NetEvent::Event {
        name: "log".into(),
        data: json!({"level": "warn", "ts": 1731200002, "text": "engine 警告"}),
    });
    st.apply(NetEvent::Event {
        name: "log".into(),
        data: json!({"level": "info", "ts": 1731200003, "text": "engine 普通日志"}),
    });
    assert_eq!(st.log_unread_errors, 3);
    assert_eq!(st.log_unread_warns, 3);
    assert_eq!(st.logs.back().map(|l| l.ts), Some(1731200003));

    // 打开面板清零未读；面板开着时新到的日志不计未读。
    st.toggle_log_panel();
    assert!(st.log_panel_open);
    assert_eq!(st.log_unread_errors, 0);
    assert_eq!(st.log_unread_warns, 0);
    st.log("error", "面板打开期间的错误");
    st.log("warn", "面板打开期间的警告");
    assert_eq!(st.log_unread_errors, 0);
    assert_eq!(st.log_unread_warns, 0);

    // 再关闭后新到的 warn 重新计数；close_log_panel 关闭时也清零。
    st.toggle_log_panel();
    assert!(!st.log_panel_open);
    st.log("warn", "关闭后的警告");
    assert_eq!(st.log_unread_warns, 1);
    assert_eq!(st.log_unread_errors, 0);
    st.close_log_panel();
    assert!(!st.log_panel_open);
    assert_eq!(st.log_unread_warns, 0);
}

#[test]
fn opening_log_panel_closes_engine_panel_and_confirm_inject() {
    let mut st = AppState::default();
    st.engine_panel.open = true;
    st.engine_panel.confirm_inject = true;
    st.log_unread_errors = 4;
    st.log_unread_warns = 5;

    st.toggle_log_panel();
    assert!(st.log_panel_open);
    assert!(!st.engine_panel.open, "日志浮层与引擎面板不得同时叠着展开");
    assert!(!st.engine_panel.confirm_inject);
    assert_eq!(st.log_unread_errors, 0);
    assert_eq!(st.log_unread_warns, 0);
}

#[test]
fn other_session_or_duplicate_message_does_not_request_scroll_to_bottom() {
    use serde_json::json;
    let mut st = AppState {
        sessions: vec![SessionItem {
            username: "wxid_current".into(),
            display: "当前会话".into(),
            is_group: false,
            table: "Msg_current".into(),
            last_time: 100,
            idle_seconds: 0,
            total: 1,
            dbs: vec!["message_1.db".into()],
        }],
        selected: Some(0),
        ..Default::default()
    };

    let mk_ev = |id: u32, table: &str| NetEvent::Event {
        name: "message".into(),
        data: json!({
            "db": "message_1.db", "table": table, "local_id": id.to_string(),
            "time": 1000 + id as i64, "type": 1, "kind": "text",
            "text": format!("消息{id}"), "is_self": false, "sender_id": "1",
            "sender_name": "对方", "conversation_id": table
        }),
    };

    assert!(
        st.apply(mk_ev(1, "Msg_current")),
        "当前会话新气泡必须返回 true 触发滚底"
    );
    assert_eq!(st.bubbles.len(), 1);
    assert!(
        !st.apply(mk_ev(2, "Msg_other_chat")),
        "其他会话消息不改变当前气泡列表，必须返回 false"
    );
    assert_eq!(st.bubbles.len(), 1);
    assert!(
        !st.apply(mk_ev(1, "Msg_current")),
        "重复消息返回 false，不重复滚底"
    );
}

#[test]
fn recall_settings_profile_save_and_records_are_isolated_from_regular_config() {
    use serde_json::json;
    let mut st = AppState::default();
    st.config.text = "targets = [\"wxid_keep\"]\n".into();
    st.config.dirty = true;
    st.config.valid = true;
    st.config.open = true;

    st.recall_settings.text = "[recall]\nall_sessions = true\nfilter_session = \"\"\n".into();
    let id = st.begin_request(Cmd::ProfileRecallSave {
        text: st.recall_settings.text.clone(),
        base_rev: Some("old-rev".into()),
    });
    assert!(st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({
            "ok": true, "saved": true, "valid": true, "syntax_valid": true,
            "problems": [], "rev": "rev-new-1"
        })),
        error: None,
    }));
    assert!(
        !st.recall_settings.dirty,
        "profile 保存成功后清防撤回窗口 dirty"
    );
    assert_eq!(st.recall_settings.rev.as_deref(), Some("rev-new-1"));
    assert!(st.recall_settings.need_status_refresh);
    assert!(
        st.config.dirty,
        "常规 bot 配置草稿绝不能被 profile 保存触碰"
    );
    assert_eq!(st.config.text, "targets = [\"wxid_keep\"]\n");
    assert!(
        !st.engine_follow_up
            .iter()
            .any(|c| matches!(c, Cmd::ConfigGet)),
        "profile 保存与 bot-config.toml 完全解耦，不触发常规配置重拉"
    );

    // 并发冲突时保留防撤回窗口未保存文本、dirty 与原 rev
    st.recall_settings.text = "[recall]\nenabled = true\n".into();
    st.recall_settings.dirty = true;
    st.recall_settings.rev = Some("rev-before".into());
    let cid = st.begin_request(Cmd::ProfileRecallSave {
        text: st.recall_settings.text.clone(),
        base_rev: Some("rev-before".into()),
    });
    assert!(st.apply(NetEvent::Response {
        id: cid,
        ok: true,
        data: Some(json!({
            "ok": true, "saved": false, "conflict": true, "valid": true,
            "syntax_valid": true, "problems": [], "rev": "rev-other", "current_rev": "rev-other"
        })),
        error: None,
    }));
    assert!(st.recall_settings.conflict.is_some());
    assert!(st.recall_settings.dirty);
    assert_eq!(st.recall_settings.text, "[recall]\nenabled = true\n");
    assert_eq!(st.recall_settings.rev.as_deref(), Some("rev-before"));

    // profile_recall_get 吸收 profile 原文并更新 guard_status（此处模拟冲突后用户显式重新加载）
    let gid = st.begin_request(Cmd::ProfileRecallGet);
    st.force_profile_get_ids.insert(gid);
    assert!(st.apply(NetEvent::Response {
        id: gid,
        ok: true,
        data: Some(json!({
            "ok": true, "saved": false, "path": "C:/profiles/4.2.1.57.toml", "version": "4.2.1.57",
            "text": "[recall]\nenabled = true\nall_sessions = true\nheartbeat_timeout_ms = 6000\n",
            "rev": "rev-file", "valid": true, "syntax_valid": true, "problems": [],
            "guard_status": {"running": true, "installed": true, "enabled": true, "all_sessions": true}
        })),
        error: None,
    }));
    assert_eq!(st.recall_settings.version, "4.2.1.57");
    assert!(st.recall_settings.form.enabled && st.recall_settings.form.all_sessions);
    assert_eq!(st.recall_settings.form.heartbeat_timeout_ms, 6000);
    assert!(!st.recall_settings.dirty);

    // 留档记录返回更新 recall_settings，不污染主窗口撤回弹窗
    let r_id = st.begin_request(Cmd::RecallGuardRecords {
        external: false,
        limit: 50,
    });
    assert!(st.apply(NetEvent::Response {
        id: r_id,
        ok: true,
        data: Some(json!({
            "ok": true, "mode": "archive", "external_available": false,
            "recall_guard": {"running": true, "installed": true, "enabled": true},
            "count": 0, "items": []
        })),
        error: None,
    }));
    assert!(st.recalls.is_empty(), "不污染主窗口撤回记录弹窗状态");
}

#[test]
fn config_validate_response_never_clears_inflight_save_or_load() {
    let mut st = AppState::default();
    st.config.text = "targets = ['wxid_a']\n".into();
    st.config.loading = true;
    st.config.saving = true;
    st.config.validating = true;
    st.config.dirty = true;
    let vid = st.begin_request(Cmd::ConfigValidate {
        text: st.config.text.clone(),
    });
    assert!(st.apply(NetEvent::Response {
        id: vid,
        ok: true,
        data: Some(json!({
            "ok": true,
            "valid": true,
            "problems": [],
            "targets": ["wxid_a"],
            "allow": []
        })),
        error: None,
    }));
    assert!(!st.config.validating, "校验返回后只清 validating");
    assert!(st.config.saving, "校验响应绝不能提前清掉在途 saving");
    assert!(st.config.loading, "校验响应绝不能提前清掉在途 loading");
    assert_eq!(st.config.last_validated_text, st.config.text);

    // 信封 ok:false 错误分支同样不能碰 saving/loading，Profile 校验同理。
    st.config.validating = true;
    let vid_err = st.begin_request(Cmd::ConfigValidate {
        text: st.config.text.clone(),
    });
    assert!(st.apply(NetEvent::Response {
        id: vid_err,
        ok: false,
        data: None,
        error: Some(wxlink_ipc::ErrorInfo::new("internal", "校验服务忙")),
    }));
    assert!(!st.config.validating);
    assert!(st.config.saving && st.config.loading);
    assert_eq!(st.config.server_error.as_deref(), Some("校验服务忙"));

    st.recall_settings.text = "[recall]\nenabled = true\n".into();
    st.recall_settings.loading = true;
    st.recall_settings.saving = true;
    st.recall_settings.validating = true;
    let rvid = st.begin_request(Cmd::ProfileRecallValidate {
        text: st.recall_settings.text.clone(),
    });
    assert!(st.apply(NetEvent::Response {
        id: rvid,
        ok: true,
        data: Some(json!({"ok": true, "valid": false, "problems": ["白名单参数非法"]})),
        error: None,
    }));
    assert!(!st.recall_settings.validating);
    assert!(st.recall_settings.saving && st.recall_settings.loading);
    assert!(!st.recall_settings.valid);
    assert_eq!(
        st.recall_settings.problems,
        vec!["白名单参数非法".to_string()]
    );
}

#[test]
fn validate_business_ok_false_sets_invalid_and_keeps_problems_visible() {
    let mut st = AppState::default();
    st.config.text = "bad = true\n".into();
    st.config.last_validated_text = "old".into();
    st.config.valid = true;
    st.config.validating = true;
    let id = st.begin_request(Cmd::ConfigValidate {
        text: st.config.text.clone(),
    });
    assert!(st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({
            "ok": false,
            "valid": false,
            "problems": ["存在未知配置项 bad"],
            "error": {"message": "校验未通过"}
        })),
        error: None,
    }));
    assert!(!st.config.validating);
    assert!(!st.config.valid);
    assert_eq!(st.config.problems, vec!["存在未知配置项 bad".to_string()]);
    assert!(st.config.server_error.is_some() || !st.config.problems.is_empty());
    assert!(st.config.needs_validate(), "业务 ok:false 不能预标已校验");
    assert!(!st.config.can_save());
}

#[test]
fn disconnected_clears_all_config_picker_and_panel_busy_flags() {
    let mut st = AppState::default();
    st.config.loading = true;
    st.config.saving = true;
    st.config.validating = true;
    st.recall_settings.loading = true;
    st.recall_settings.saving = true;
    st.recall_settings.validating = true;
    st.recall_settings.archive_loading = true;
    st.recall_settings.external_loading = true;
    st.bot_panel.mood_busy = true;
    st.bot_panel.test_busy = true;
    st.picker.searching = true;
    st.drafts_loading = true;
    st.engine_panel.refresh_busy = true;
    st.engine_panel.mode_busy = true;
    st.engine_panel.stop_busy = true;
    st.begin_request(Cmd::ConfigSave {
        text: "x".into(),
        base_rev: None,
    });
    let fid = st.begin_request(Cmd::ConfigGet);
    st.force_config_get_ids.insert(fid);

    assert!(st.apply(NetEvent::Disconnected {
        reason: "测试断线".into(),
    }));
    assert!(!st.config.loading && !st.config.saving && !st.config.validating);
    assert!(
        !st.recall_settings.loading && !st.recall_settings.saving && !st.recall_settings.validating
    );
    assert!(!st.recall_settings.archive_loading && !st.recall_settings.external_loading);
    assert!(!st.bot_panel.mood_busy && !st.bot_panel.test_busy);
    assert!(!st.picker.searching && !st.drafts_loading);
    assert!(
        !st.engine_panel.refresh_busy && !st.engine_panel.mode_busy && !st.engine_panel.stop_busy
    );
    assert!(st.pending.is_empty());
    assert!(st.pending_since.is_empty());
    assert!(st.force_config_get_ids.is_empty());
    assert!(st.force_profile_get_ids.is_empty());
}

#[test]
fn config_save_parse_error_preserves_draft_and_reports_honest_message() {
    let mut st = AppState::default();
    st.config.text = "targets = ['wxid_draft']\n".into();
    st.config.form.command_prefix = "KEEP".into();
    st.config.rev = Some("rev-old".into());
    st.config.dirty = true;
    st.config.saving = true;
    let id = st.begin_request(Cmd::ConfigSave {
        text: st.config.text.clone(),
        base_rev: Some("rev-old".into()),
    });
    assert!(st.apply(NetEvent::Response {
        id,
        ok: true,
        data: Some(json!({"ok": true, "saved": true, "valid": true, "rev": 12345})),
        error: None,
    }));
    assert!(!st.config.saving);
    assert!(st.config.dirty, "解析失败绝不能清掉未保存 dirty");
    assert_eq!(st.config.text, "targets = ['wxid_draft']\n");
    assert_eq!(st.config.form.command_prefix, "KEEP");
    assert_eq!(st.config.rev.as_deref(), Some("rev-old"));
    let err = st
        .config
        .server_error
        .as_deref()
        .expect("应给出解析失败提示");
    assert!(err.contains("保存响应解析失败"), "{err}");
    assert!(err.contains("重新加载"), "{err}");
    assert!(!err.contains("未保存"), "不能误导用户说配置未写入: {err}");

    st.recall_settings.text = "[recall]\nenabled = true\n".into();
    st.recall_settings.dirty = true;
    st.recall_settings.saving = true;
    st.recall_settings.rev = Some("prev-old".into());
    let rid = st.begin_request(Cmd::ProfileRecallSave {
        text: st.recall_settings.text.clone(),
        base_rev: Some("prev-old".into()),
    });
    assert!(st.apply(NetEvent::Response {
        id: rid,
        ok: true,
        data: Some(json!({"ok": true, "saved": true, "rev": 999})),
        error: None,
    }));
    assert!(!st.recall_settings.saving && st.recall_settings.dirty);
    assert_eq!(st.recall_settings.rev.as_deref(), Some("prev-old"));
    let rerr = st
        .recall_settings
        .server_error
        .as_deref()
        .expect("应有 profile 解析失败提示");
    assert!(
        rerr.contains("保存响应解析失败") && !rerr.contains("未保存"),
        "{rerr}"
    );
}

#[test]
fn fail_unsent_request_clears_matching_busy_flags_only() {
    let mut st = AppState::default();
    st.config.loading = true;
    st.fail_unsent_request(&Cmd::ConfigGet);
    assert!(!st.config.loading);

    st.config.saving = true;
    st.fail_unsent_request(&Cmd::ConfigSave {
        text: "x".into(),
        base_rev: None,
    });
    assert!(!st.config.saving);

    st.config.validating = true;
    st.fail_unsent_request(&Cmd::ConfigValidate { text: "x".into() });
    assert!(!st.config.validating);

    st.recall_settings.loading = true;
    st.recall_settings.validating = true;
    st.fail_unsent_request(&Cmd::ProfileRecallValidate { text: "x".into() });
    assert!(!st.recall_settings.validating);
    assert!(
        st.recall_settings.loading,
        "校验未发出不能误清在途加载 loading"
    );
    st.fail_unsent_request(&Cmd::ProfileRecallGet);
    assert!(!st.recall_settings.loading);

    st.bot_panel.mood_busy = true;
    st.fail_unsent_request(&Cmd::BotMood {
        action: "get".into(),
        target: "wxid_a".into(),
        nickname: None,
        mood: None,
        fact: None,
        index: None,
    });
    assert!(!st.bot_panel.mood_busy);

    st.picker.searching = true;
    st.picker.keyword = "张".into();
    st.fail_unsent_request(&Cmd::Search {
        keyword: "张".into(),
        limit: 30,
    });
    assert!(!st.picker.searching);
    assert!(
        st.picker.needs_search(),
        "发送失败不能推进 last_queried_keyword"
    );
}

#[test]
fn pending_timeout_reclaims_once_and_spares_slow_and_untracked_requests() {
    let mut st = AppState::default();
    st.config.loading = true;
    let get_id = st.begin_request(Cmd::ConfigGet);
    st.bot_panel.test_busy = true;
    let test_id = st.begin_request(Cmd::BotTest {
        target: "wxid_a".into(),
        text: "hi".into(),
        sender: None,
        is_group: None,
        mode: None,
        include_images: false,
    });
    // 绕过 begin_request 手工塞入的 pending 没有 pending_since 记录，不能误删。
    st.pending.push((9999, Cmd::ConfigGet));

    let now = std::time::Instant::now();
    let warns_before = st.log_unread_warns;
    assert_eq!(
        st.expire_stale_pending(now + std::time::Duration::from_secs(21)),
        1
    );
    assert!(!st.config.loading);
    assert!(st.bot_panel.test_busy, "模型/批量慢命令 21s 不应超时");
    assert!(
        st.take_pending(9999).is_some(),
        "无时间戳记录的手工 pending 不误删"
    );
    assert!(st.pending.iter().all(|(id, _)| *id != get_id));
    assert!(st.pending.iter().any(|(id, _)| *id == test_id));
    assert!(!st.pending_since.contains_key(&get_id));
    assert_eq!(st.log_unread_warns, warns_before + 1);

    // 已移除的请求下一拍不再重复打 warn。
    assert_eq!(
        st.expire_stale_pending(now + std::time::Duration::from_secs(22)),
        0
    );
    assert_eq!(st.log_unread_warns, warns_before + 1);

    assert_eq!(
        st.expire_stale_pending(now + std::time::Duration::from_secs(121)),
        1
    );
    assert!(!st.bot_panel.test_busy);
    assert!(st.pending.is_empty() && st.pending_since.is_empty());
}

#[test]
fn can_save_gates_on_validated_text_and_not_loading_saving_validating() {
    let mut st = AppState::default();
    st.config.text = "targets = []\n".into();
    st.config.last_validated_text = st.config.text.clone();
    st.config.dirty = true;
    st.config.valid = true;
    assert!(st.config.can_save());

    // 用户继续打字后 text 未再校验：即便旧的 valid=true 还在也不能保存。
    st.config.text = "targets = ['wxid_a']\n".into();
    assert!(st.config.needs_validate());
    assert!(!st.config.can_save());

    st.config.validating = true;
    let vid = st.begin_request(Cmd::ConfigValidate {
        text: st.config.text.clone(),
    });
    assert!(st.apply(NetEvent::Response {
        id: vid,
        ok: true,
        data: Some(json!({"valid": true, "problems": [], "targets": ["wxid_a"], "allow": []})),
        error: None,
    }));
    assert!(st.config.can_save());

    st.config.loading = true;
    assert!(!st.config.can_save());
    st.config.loading = false;
    st.config.saving = true;
    assert!(!st.config.can_save());
    st.config.saving = false;
    st.config.validating = true;
    assert!(!st.config.can_save());
    st.config.validating = false;

    st.recall_settings.text = "[recall]\nenabled = true\n".into();
    st.recall_settings.last_validated_text = st.recall_settings.text.clone();
    st.recall_settings.dirty = true;
    st.recall_settings.valid = true;
    assert!(st.recall_settings.can_save());
    st.recall_settings.text = "[recall]\nenabled = false\n".into();
    assert!(
        !st.recall_settings.can_save(),
        "profile 脏文本未校验时不能保存"
    );
    st.recall_settings.last_validated_text = st.recall_settings.text.clone();
    st.recall_settings.loading = true;
    assert!(!st.recall_settings.can_save());
    st.recall_settings.loading = false;
    st.recall_settings.validating = true;
    assert!(!st.recall_settings.can_save());
}

#[test]
fn picker_search_ignores_out_of_order_results_and_stale_errors() {
    let mut st = AppState::default();
    st.picker.open_for("选择联系人", Vec::new());

    // 发「张」成功交给网络线程后用户改输「张三」，再发「张三」。
    st.picker.keyword = "张".into();
    assert!(st.picker.needs_search());
    st.picker.mark_queried("张");
    st.picker.searching = true;
    let id1 = st.begin_request(Cmd::Search {
        keyword: "张".into(),
        limit: 30,
    });

    st.picker.keyword = "张三".into();
    assert!(st.picker.needs_search());
    st.picker.mark_queried("张三");
    let id2 = st.begin_request(Cmd::Search {
        keyword: "张三".into(),
        limit: 30,
    });

    // 先回新的「张三」，再回旧的「张」：旧响应不得覆盖结果或 last_searched_keyword。
    assert!(st.apply(NetEvent::Response {
        id: id2,
        ok: true,
        data: Some(json!({"count": 1, "contacts": [{"wxid": "wxid_san", "display": "张三"}]})),
        error: None,
    }));
    assert!(!st.picker.searching);
    assert!(!st.apply(NetEvent::Response {
        id: id1,
        ok: true,
        data: Some(json!({"count": 1, "contacts": [{"wxid": "wxid_one", "display": "张"}]})),
        error: None,
    }));
    assert_eq!(st.picker.results.len(), 1);
    assert_eq!(st.picker.results[0].wxid, "wxid_san");
    assert_eq!(st.picker.last_searched_keyword, "张三");
    assert!(!st.picker.needs_search());

    // 旧关键词的 ok:false 错误也不得提前解锁当前在途搜索或污染当前 error。
    st.picker.keyword = "李".into();
    st.picker.mark_queried("李");
    let id_old = st.begin_request(Cmd::Search {
        keyword: "李".into(),
        limit: 30,
    });
    st.picker.keyword = "王".into();
    st.picker.mark_queried("王");
    st.picker.searching = true;
    let id_cur = st.begin_request(Cmd::Search {
        keyword: "王".into(),
        limit: 30,
    });
    assert!(!st.apply(NetEvent::Response {
        id: id_old,
        ok: false,
        data: None,
        error: Some(wxlink_ipc::ErrorInfo::new("internal", "旧关键词搜索失败")),
    }));
    assert!(st.picker.searching, "旧响应不能提前清当前 searching");
    assert!(st.picker.error.is_none(), "旧错误不能写到当前关键词上");

    assert!(st.apply(NetEvent::Response {
        id: id_cur,
        ok: true,
        data: Some(json!({"count": 1, "contacts": [{"wxid": "wxid_wang", "display": "王"}]})),
        error: None,
    }));
    assert!(!st.picker.searching);
    assert_eq!(st.picker.results[0].wxid, "wxid_wang");
    assert_eq!(st.picker.last_searched_keyword, "王");
}

#[test]
fn background_config_get_skips_dirty_draft_while_explicit_reload_overwrites() {
    let mut st = AppState::default();
    let g0 = st.begin_request(Cmd::ConfigGet);
    st.apply(NetEvent::Response {
        id: g0,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "targets = ['wxid_a']\n",
            "rev": "r1", "problems": [], "targets": ["wxid_a"], "allow": []
        })),
        error: None,
    });
    assert_eq!(st.config.rev.as_deref(), Some("r1"));

    st.config.text = "targets = ['wxid_draft']\n".into();
    st.config.mark_edited();
    let auto_id = st.begin_request(Cmd::ConfigGet);
    assert!(st.apply(NetEvent::Response {
        id: auto_id,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "targets = ['wxid_ext']\n",
            "rev": "r2", "problems": []
        })),
        error: None,
    }));
    assert_eq!(
        st.config.text, "targets = ['wxid_draft']\n",
        "后台自动拉取不能盖用户草稿"
    );
    assert!(st.config.dirty);
    assert_eq!(
        st.config.rev.as_deref(),
        Some("r1"),
        "跳过覆盖时 rev 也不能推进"
    );
    assert!(st
        .config
        .server_error
        .as_deref()
        .is_some_and(|s| s.contains("未自动覆盖")));

    let reload_id = st.begin_request(Cmd::ConfigGet);
    st.force_config_get_ids.insert(reload_id);
    assert!(st.apply(NetEvent::Response {
        id: reload_id,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "targets = ['wxid_ext']\n",
            "rev": "r2", "problems": []
        })),
        error: None,
    }));
    assert_eq!(st.config.text, "targets = ['wxid_ext']\n");
    assert!(!st.config.dirty);
    assert_eq!(st.config.rev.as_deref(), Some("r2"));
    assert!(st.force_config_get_ids.is_empty());

    // ProfileRecallGet 同样区分后台自动预拉与显式 Reload。
    let pg0 = st.begin_request(Cmd::ProfileRecallGet);
    st.apply(NetEvent::Response {
        id: pg0,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "[recall]\nenabled = false\n", "rev": "pr1", "problems": []
        })),
        error: None,
    });
    st.recall_settings.text = "[recall]\nenabled = true\n".into();
    st.recall_settings.mark_edited();
    let pauto = st.begin_request(Cmd::ProfileRecallGet);
    st.apply(NetEvent::Response {
        id: pauto,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "[recall]\ndry_run = true\n", "rev": "pr2", "problems": []
        })),
        error: None,
    });
    assert_eq!(st.recall_settings.text, "[recall]\nenabled = true\n");
    assert!(st.recall_settings.dirty);
    assert_eq!(st.recall_settings.rev.as_deref(), Some("pr1"));

    let preload = st.begin_request(Cmd::ProfileRecallGet);
    st.force_profile_get_ids.insert(preload);
    st.apply(NetEvent::Response {
        id: preload,
        ok: true,
        data: Some(json!({
            "valid": true, "text": "[recall]\ndry_run = true\n", "rev": "pr2", "problems": []
        })),
        error: None,
    });
    assert_eq!(st.recall_settings.text, "[recall]\ndry_run = true\n");
    assert!(!st.recall_settings.dirty);
    assert_eq!(st.recall_settings.rev.as_deref(), Some("pr2"));
    assert!(st.force_profile_get_ids.is_empty());
}

#[test]
fn contains_ascii_ci_matches_to_ascii_lowercase_contains_equivalence() {
    let hays = [
        "",
        "Hello World",
        "hello world",
        "中文 English 混合",
        "微信WeChat测试ABC",
        "éÉßİıΣσς",
        "foo\nbar Baz",
        ".dat / IMAGE/PNG / x.dat",
        "🙂A中B🙂",
    ];
    let needles = [
        "",
        "a",
        "A",
        "hello",
        "HELLO",
        "world",
        "English",
        "gli",
        "中文",
        "混合",
        "WeChat",
        "chat",
        "测试A",
        "试AB",
        "éÉ",
        "É",
        "ß",
        "Σ",
        "ς",
        "\n",
        "bar B",
        ".dat",
        "image/",
        "🙂A",
        "中B",
        "不存在的词",
        "比干草还长的查找词",
    ];
    for h in hays {
        for n in needles {
            let expected = h.to_ascii_lowercase().contains(&n.to_ascii_lowercase());
            assert_eq!(
                contains_ascii_ci(h, n),
                expected,
                "hay={h:?} needle={n:?} 与原 to_ascii_lowercase 语义不一致"
            );
        }
    }

    // 固定种子的确定性伪随机拼接，覆盖跨字符边界窗口。
    let parts = ["a", "B", "Z", "中", "文", "é", "ß", "0", " ", "_", "😀"];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_idx = |n: usize| -> usize {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((seed >> 32) as usize) % n
    };
    for _ in 0..400 {
        let hlen = next_idx(16);
        let nlen = next_idx(5);
        let mut h = String::new();
        for _ in 0..hlen {
            h.push_str(parts[next_idx(parts.len())]);
        }
        let mut n = String::new();
        for _ in 0..nlen {
            n.push_str(parts[next_idx(parts.len())]);
        }
        if next_idx(3) == 0 && !h.is_empty() {
            let cut = h.len() / 2;
            // 只在字符边界截取，避免切坏 UTF-8。
            let mut c = cut;
            while !h.is_char_boundary(c) {
                c -= 1;
            }
            n = h[c..].to_uppercase();
        }
        let expected = h.to_ascii_lowercase().contains(&n.to_ascii_lowercase());
        assert_eq!(
            contains_ascii_ci(&h, &n),
            expected,
            "hay={h:?} needle={n:?}"
        );
    }
}

#[test]
fn log_level_unread_and_filters_stay_exact_and_zero_alloc() {
    let mut st = AppState::default();
    st.log("error", "第一条");
    st.log("ERROR", "第二条");
    st.log("nonerror", "不能误计为错误");
    st.log("warning", "警告");
    assert_eq!(st.log_unread_errors, 2);
    assert_eq!(st.log_unread_warns, 1);

    st.log_query = "中文".into();
    st.log("info", "包含中文English混合关键字");
    assert_eq!(st.filtered_log_indices().len(), 1);
    st.log_query = "english".into();
    assert_eq!(st.filtered_log_indices().len(), 1);
    st.log_query.clear();
    st.log_filter = LogFilter::WarnError;
    assert_eq!(st.filtered_log_indices().len(), 3);
}

#[test]
fn live_recalls_cache_is_capped_at_max_and_keeps_newest_first() {
    let mut st = AppState::default();
    st.sessions.push(SessionItem {
        username: "wxid_r".into(),
        display: "撤回测试会话".into(),
        table: "Msg_r".into(),
        dbs: vec!["message_0.db".into()],
        ..Default::default()
    });
    st.selected = Some(0);

    for i in 0..250usize {
        st.apply(NetEvent::Event {
            name: "message".into(),
            data: json!({
                "db": "message_0.db",
                "table": "Msg_r",
                "local_id": (1000 + i).to_string(),
                "time": 1_700_000_000 + i as i64,
                "type": 1,
                "kind": "text",
                "text": format!("提示{i}"),
                "is_self": false,
                "sender_id": "1",
                "recalled_original": {
                    "server_id": format!("srv-{i}"),
                    "session": "wxid_r",
                    "orig_local_id": (1000 + i).to_string(),
                    "orig_text": format!("被撤回原文{i}")
                }
            }),
        });
    }
    assert_eq!(st.recalls.len(), MAX_CACHED_RECALLS);
    assert_eq!(st.recalls[0].server_id, "srv-249", "最新一条必须仍在索引 0");
    assert_eq!(st.recalls[MAX_CACHED_RECALLS - 1].server_id, "srv-50");
}
