//! 离线契约测试：来源与决策一致性、上下文快照组装、`history_turns` 遗留配置兼容。
//! 全程只使用合成记录、共享 fixture 与临时文件，不联网、不碰微信。

use std::path::Path;

use wxlink_assistant::{
    context::{prepare, turns_from_rows, ContextConfig, Turn},
    decision::Evaluation,
    BotConfig, DecisionRuntime, ReplySource,
};
use wxlink_formats::{
    read_html_bundle, read_json_bundle, render_html, write_json_snapshot, ExportBundle,
    ExportBundleMeta,
};
use wxlink_message::{MessageRow, WatchedMessage};

const TARGET: &str = "demo@chatroom";

const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/legacy_history_turns.toml"
);

const EXPECTED_ALLOW: [&str; 2] = ["wxid_synthetic_peer", "syntheticgroup01@chatroom"];

fn config() -> BotConfig {
    BotConfig::parse(
        r#"
        targets = ["demo@chatroom"]
        allow = ["demo@chatroom"]
        reply_in_group = true
        [keywords]
        "开会吗" = "全局规则"
        [sessions."demo@chatroom"]
        draft_mode = true
        [sessions."demo@chatroom".keywords]
        "开会吗" = "会话规则"
    "#,
    )
    .unwrap()
}

fn memory() -> Vec<MessageRow> {
    [
        ("小林", "周五讨论预算", "text"),
        ("系统", "不可见通知", "system"),
        ("我", "上一轮回复", "text"),
        ("小陈", "[引用 小林] 开会吗", "quote"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (name, text, kind))| MessageRow {
        db: "demo".into(),
        local_id: i.to_string(),
        sender_id: name.into(),
        sender_name: name.into(),
        is_self: name == "我",
        local_type: match kind {
            "system" => 10000,
            "quote" => 49,
            _ => 1,
        },
        create_time: 1700000000 + i as i64,
        body: String::new(),
        group_sender: None,
        kind: kind.into(),
        text: text.into(),
        error: None,
        sender_display: name.into(),
        sender_wxid: format!("wxid_{i}"),
        quote_text: (kind == "quote").then(|| "预算议题".into()),
    })
    .collect()
}

fn archive() -> (String, Vec<MessageRow>) {
    let path = std::env::temp_dir().join(format!("wxlink-decisions-{}.json", std::process::id()));
    // 快照只有保留的两条对话，分片和行号与内存来源不同。
    let messages = [
        (70, 1700000000, 1, "text", "小林", "周五讨论预算", None),
        (
            85,
            1700000003,
            49,
            "quote",
            "小陈",
            "[引用 小林] 开会吗",
            Some("预算议题"),
        ),
    ]
    .into_iter()
    .map(
        |(id, create_time, local_type, kind, name, text, quote)| wxlink_formats::ExportRecord {
            shard: "saved.db".into(),
            local_id: id.to_string(),
            sort_seq: id,
            create_time,
            time_text: String::new(),
            local_type,
            kind: kind.into(),
            is_self: false,
            sender_id: id.to_string(),
            sender_wxid: format!("saved_{id}"),
            sender_display: name.into(),
            text: text.into(),
            quote_text: quote.map(String::from),
            detail: Default::default(),
            media: None,
            error: None,
        },
    )
    .collect();
    let bundle = ExportBundle {
        schema_version: 2,
        meta: ExportBundleMeta {
            session_wxid: TARGET.into(),
            ..Default::default()
        },
        messages,
    };
    write_json_snapshot(&path, &bundle).unwrap();
    let loaded = read_json_bundle(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    (
        loaded.meta.session_wxid,
        loaded.messages.into_iter().map(Into::into).collect(),
    )
}

fn check(result: Evaluation) -> Vec<(String, String)> {
    assert_eq!(result.target, TARGET);
    assert!(result.is_group && result.draft);
    assert_eq!(result.current.speaker, "小陈");
    assert_eq!(result.context.current_text, "开会吗");
    assert_eq!(result.context.stats.history_total, 1);
    let candidate = result.decision.unwrap();
    assert_eq!(candidate.source, ReplySource::Exact);
    assert_eq!(candidate.text, "会话规则");
    assert_eq!(candidate.llm_ms, None);
    // system 包含本机当前时间；只比较各来源生成的对话部分。
    let conversation: Vec<_> = result
        .context
        .messages
        .into_iter()
        .filter(|m| m.role != "system")
        .map(|m| (m.role, m.content))
        .collect();
    let text = conversation
        .iter()
        .map(|(_, body)| body.as_str())
        .collect::<String>();
    assert!(
        text.contains("周五讨论预算") && text.contains("预算议题"),
        "{text}"
    );
    assert_eq!(text.matches("开会吗").count(), 1);
    assert!(!text.contains("上一轮回复") && !text.contains("不可见通知"));
    conversation
}

#[test]
fn memory_and_saved_archive_drive_same_runtime_as_event_with_lazy_history() {
    let mut runtime = DecisionRuntime::new(config());
    assert!(!runtime.responder().llm_enabled());
    let expected = check(runtime.replay_latest(TARGET, memory()).unwrap());
    let (target, rows) = archive();
    assert_eq!(
        expected,
        check(runtime.replay_latest(&target, rows).unwrap())
    );
    // 事件来源的历史还包含当前行；与已取走最后一条的快照应完全一致。
    let rows = memory();
    let event = WatchedMessage::from_row("Msg_demo".into(), rows.last().unwrap().clone());
    let result = runtime
        .evaluate(
            &event,
            Ok(TARGET),
            |target| {
                assert_eq!(target, TARGET);
                Ok(rows)
            },
            |_, _, _| None,
        )
        .unwrap();
    assert_eq!(expected, check(result));
}

#[test]
fn policies_run_before_reading_and_survive_reload() {
    let mut runtime = DecisionRuntime::new(config());
    let event = WatchedMessage::from_row("Msg_demo".into(), memory().pop().unwrap());
    runtime.gate.set_muted(TARGET, true);
    runtime.reload(config());
    let muted = runtime.evaluate(
        &event,
        Ok(TARGET),
        |_| panic!("静音后不应读取历史"),
        |_, _, _| panic!("静音后不应读取状态"),
    );
    assert!(muted.unwrap_err().contains("手动暂停"));
    runtime.gate.set_muted(TARGET, false);
    let failed = runtime.evaluate(
        &event,
        Ok(TARGET),
        |_| Err("归档不可用".into()),
        |_, _, _| panic!("历史读取失败后不应读取状态"),
    );
    assert_eq!(failed.unwrap_err(), "归档不可用");
    assert!(runtime.replay_latest(TARGET, Vec::new()).is_err());
    let mut rows = memory();
    rows.pop();
    assert!(runtime
        .replay_latest(TARGET, rows)
        .unwrap_err()
        .contains("自己发的消息"));
    assert!(runtime
        .replay_latest("other@chatroom", memory())
        .unwrap_err()
        .contains("白名单"));
}

#[test]
fn saved_snapshot_supplies_history_without_a_client() {
    let messages = [(1, "周五开会"), (10000, "系统通知")]
        .into_iter()
        .enumerate()
        .map(|(i, (ty, text))| {
            serde_json::from_value(serde_json::json!({
                "shard":"demo","local_id":i.to_string(),"sort_seq":i,"create_time":1700000000+i,
                "time_text":"","local_type":ty,"kind":"text","is_self":false,"sender_id":"1",
                "sender_wxid":"wxid_demo","sender_display":"小林","text":text
            }))
            .unwrap()
        })
        .collect();
    let bundle = ExportBundle {
        schema_version: 2,
        meta: ExportBundleMeta::default(),
        messages,
    };
    let path = std::env::temp_dir().join(format!("wxlink-context-{}.html", std::process::id()));
    std::fs::write(&path, render_html(&bundle).unwrap()).unwrap();
    let saved = read_html_bundle(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let rows: Vec<_> = saved.messages.into_iter().map(MessageRow::from).collect();
    let history = turns_from_rows(&rows);
    assert_eq!(history.len(), 1);
    let request = prepare(
        "整理日程",
        true,
        &history,
        &Turn::new("小陈", false, "哪天开会？"),
        &ContextConfig::default(),
    );
    let text: String = request
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert!(text.contains("小林") && text.contains("周五开会"));
    assert!(!text.contains("系统通知"));
}

#[test]
fn shared_fixture_parses_in_host_and_full_load_paths() {
    let text = std::fs::read_to_string(FIXTURE_PATH).expect("读取共享 fixture");
    let expected: Vec<String> = EXPECTED_ALLOW.iter().map(|s| (*s).to_string()).collect();

    // 1. parse_host：engine `load_allow()` 走的解析路径，必须拿到精确白名单而不是空 Vec。
    let host = BotConfig::parse_host(&text).expect("含 history_turns 的配置 parse_host 必须成功");
    assert_eq!(host.allow, expected, "allow 白名单必须与 fixture 完全一致");
    assert_eq!(host.targets, expected, "targets 必须与 fixture 完全一致");
    assert!(host.draft_mode);
    assert_eq!(host.fallback.as_deref(), Some("稍后回复你"));
    assert_eq!(host.keywords.get("在吗").map(String::as_str), Some("在的"));
    let llm = host.llm.as_ref().expect("fixture 含 [llm]");
    assert_eq!(llm.context_tokens, 20_000);
    assert_eq!(llm.context_recent, 8);
    assert_eq!(
        llm.legacy_history_turns
            .as_ref()
            .and_then(|v| v.as_integer()),
        Some(6),
        "history_turns 应被读进 legacy_history_turns"
    );

    // 2. BotConfig::load（完整语义校验）与 load_host（engine 实际读文件入口）也必须成功。
    let loaded = BotConfig::load(Path::new(FIXTURE_PATH)).expect("BotConfig::load 必须成功");
    assert_eq!(loaded.allow, expected);
    let loaded_host =
        BotConfig::load_host(Path::new(FIXTURE_PATH)).expect("BotConfig::load_host 必须成功");
    assert_eq!(loaded_host.allow, expected);

    // 3. skip_serializing：序列化回写时绝不把 history_turns 写回去，且回写文本仍是合法配置。
    let serialized = toml::to_string(&host).expect("BotConfig 序列化应成功");
    assert!(
        !serialized.contains("history_turns"),
        "序列化结果不得包含 history_turns: {serialized}"
    );
    let reparsed = BotConfig::parse(&serialized).expect("序列化回写后的文本必须能通过完整校验");
    assert_eq!(reparsed.allow, expected);
}

#[test]
fn gui_style_edited_text_with_history_turns_still_parses() {
    // 模拟 GUI 的 toml_edit 编辑器写回后的文本形状：
    // history_turns 被原样保留，数组可能被重排为多行，context_tokens 被用户调大，
    // 且 [llm] 内键顺序发生变化。engine 端 parse_host / 完整校验都必须照样吃下。
    let simulated_gui_text = r#"# 用户在 GUI 保存后的配置（注释也保留）
targets = [
    "wxid_synthetic_peer",
    "syntheticgroup01@chatroom",
]
allow = ["wxid_synthetic_peer", "syntheticgroup01@chatroom"]
fallback = "稍后回复你"
reply_in_group = false
draft_mode = true

[llm]
enabled = false
base_url = "http://127.0.0.1:3000/v1"
api_key = "${WXLINK_FIXTURE_LLM_KEY}"
model = "synthetic-model"
max_tokens = 300
temperature = 0.85
timeout_secs = 30
history_turns = 6
context_tokens = 30000
context_recent = 8
system_prompt = "你是测试助手"

[llm.quota]
enabled = true
calls_per_hour = 30
calls_per_day = 200
daily_cost = 5.0

[keywords]
"在吗" = "在的"
"#;

    let expected: Vec<String> = EXPECTED_ALLOW.iter().map(|s| (*s).to_string()).collect();
    let cfg = BotConfig::parse_host(simulated_gui_text)
        .expect("GUI 写回且保留 history_turns 的文本 parse_host 必须成功");
    assert_eq!(cfg.allow, expected);
    assert_eq!(cfg.llm.as_ref().unwrap().context_tokens, 30_000);

    let full =
        BotConfig::parse(simulated_gui_text).expect("GUI 写回文本的完整 bot 语义校验也必须通过");
    assert_eq!(full.allow, expected);
}
