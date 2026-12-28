use std::{fs, path::PathBuf};
use wxlink_bot::{BotConfig, BotRuntime, MessageSource, Outcome, ReplySource};
use wxlink_formats::{read_json_bundle, write_json_snapshot, ExportBundle, ExportBundleMeta};
use wxlink_message::{MessageRow, WatchedMessage};

const TARGET: &str = "demo";

fn config() -> BotConfig {
    BotConfig::parse(
        r#"
        targets = ["demo"]
        allow = ["demo"]
        [llm]
        enabled = true
        api_key = "unused-test-placeholder"
        base_url = "https://unused.invalid/v1"
        system_prompt = "合成测试"
        [keywords]
        ping = "全局"
        [sessions.demo.keywords]
        ping = "会话回复"
    "#,
    )
    .unwrap()
}

struct Memory;
impl MessageSource for Memory {
    fn contact_count(&self) -> usize {
        1
    }
    fn resolve(&self, table: &str) -> Option<&str> {
        (table == "memory").then_some(TARGET)
    }
    fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        assert_eq!(target, TARGET);
        assert_eq!(limit, 400);
        Ok(["周五讨论预算", "ping"]
            .into_iter()
            .enumerate()
            .map(|(i, text)| MessageRow {
                db: "mem".into(),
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
                sender_wxid: "demo".into(),
                quote_text: None,
            })
            .collect())
    }
}

struct Archive {
    path: PathBuf,
    meta: ExportBundleMeta,
}
impl MessageSource for Archive {
    fn contact_count(&self) -> usize {
        1
    }
    fn resolve(&self, table: &str) -> Option<&str> {
        (table == self.meta.table_name).then_some(&self.meta.session_wxid)
    }
    fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        let bundle = read_json_bundle(&self.path)?;
        assert_eq!(bundle.meta.session_wxid, target);
        let start = bundle.messages.len().saturating_sub(limit);
        Ok(bundle
            .messages
            .into_iter()
            .skip(start)
            .map(Into::into)
            .collect())
    }
}

fn archive(case: &str) -> (Archive, WatchedMessage) {
    let path = std::env::temp_dir().join(format!("wxlink-host-{case}-{}.json", std::process::id()));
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
    let mut bundle = read_json_bundle(&path).unwrap();
    let event = WatchedMessage::from_row(
        bundle.meta.table_name.clone(),
        bundle.messages.pop().unwrap().into(),
    );
    (
        Archive {
            path,
            meta: bundle.meta,
        },
        event,
    )
}

fn exercise(source: impl MessageSource + Send + Sync + 'static, event: WatchedMessage) {
    let mut bot = BotRuntime::with_source(config(), source);
    assert_eq!(bot.contact_count(), 1);
    bot.set_live(true);
    assert!(!bot.live() && !bot.llm_enabled());
    assert!(!bot.config().llm.as_ref().unwrap().enabled);
    assert!(
        matches!(bot.handle(&event),Outcome::DryRun{target,text,source:ReplySource::Exact,llm_ms:None} if target==TARGET && text=="会话回复")
    );
    assert_eq!(bot.last_context().unwrap().history_total, 1);
    bot.set_muted(TARGET, true);
    let mut cfg = config();
    cfg.draft_mode = true;
    bot.reload(cfg);
    assert!(!bot.config().llm.as_ref().unwrap().enabled);
    assert!(matches!(bot.handle(&event),Outcome::Skipped{reason} if reason.contains("手动暂停")));
    bot.set_muted(TARGET, false);
    assert!(
        matches!(bot.handle(&event),Outcome::Drafted{target,text,source:ReplySource::Exact,llm_ms:None} if target==TARGET && text=="会话回复")
    );
    let preview = bot.preview_reply(TARGET, "ping", None, None);
    assert_eq!(preview.reply.as_deref(), Some("会话回复"));
    assert_eq!(preview.stats.unwrap().history_total, 2);
    let stats = bot.stats();
    assert_eq!(
        (
            stats.received,
            stats.dry_runs,
            stats.drafted,
            stats.skipped,
            stats.sent,
            stats.failed
        ),
        (3, 1, 1, 1, 0, 0)
    );
}

#[test]
fn memory_and_json_drive_bot_handle_and_preview() {
    let event = WatchedMessage::from_row(
        "memory".into(),
        Memory.read_messages(TARGET, 400).unwrap().pop().unwrap(),
    );
    exercise(Memory, event);
    let (source, event) = archive("replay");
    let path = source.path.clone();
    exercise(source, event);
    fs::remove_file(path).unwrap();
}

#[test]
fn missing_history_skips_instead_of_producing_a_candidate() {
    let (source, mut event) = archive("missing");
    fs::remove_file(&source.path).unwrap();
    let mut bot = BotRuntime::with_source(config(), source);
    assert!(
        matches!(bot.handle(&event),Outcome::Skipped{reason} if reason.contains("历史读取失败"))
    );
    event.table = "unknown".into();
    assert!(matches!(bot.handle(&event),Outcome::Skipped{reason} if reason.contains("无法从表")));
    assert_eq!(bot.stats().skipped, 2);
    assert!(bot.last_context().is_none());
}
