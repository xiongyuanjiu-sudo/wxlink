//! 正式宿主和离线回放共享的 ingest、决策步应用和事件格式。
//!
//! 版本护栏不再在事件入口把自动回复一刀切跳过：它只在真发环节（`execute_send`）拦截，
//! 因此 `send_paused` 期间 dry-run 和草稿照常生成，只有 live 真发产出带护栏指引的 `failed`。

use crate::cache::SessionCache;
use serde_json::{json, Value};
use wxlink_bot::runtime::{BotStep, LiveReplyMeta};
use wxlink_bot::{BotRuntime, DraftStore, Outcome};
use wxlink_message::WatchedMessage;

#[derive(Debug)]
pub enum Output {
    Message(Value),
    Decision(Value),
}

/// 宿主真发回调类型别名：线上接 `Engine::execute_send`，离线测试接假发送闭包。
pub type LiveSendFn<'a> = dyn FnMut(&str, &str) -> Result<Option<u64>, String> + 'a;

pub fn message_key(db: &str, table: &str, local_id: &str) -> String {
    format!("{db}|{table}|{local_id}")
}

/// 构造 `message` 事件（路由未提供 `is_group` 时的便捷入口）。
pub fn message_event(m: &WatchedMessage, conversation_id: Option<&str>) -> Value {
    let is_group =
        conversation_id.is_some_and(|c| c.ends_with("@chatroom")) || m.group_sender.is_some();
    message_event_with_group(m, conversation_id, is_group)
}

pub fn message_event_with_group(
    m: &WatchedMessage,
    conversation_id: Option<&str>,
    is_group: bool,
) -> Value {
    json!({
        "db": m.db,
        "table": m.table,
        "local_id": m.local_id,
        "time": m.create_time,
        "type": m.local_type,
        "kind": m.kind,
        "text": m.text,
        "is_self": m.is_self,
        "sender_id": m.sender_id,
        "sender_wxid": m.sender_wxid,
        "group_sender": m.group_sender,
        "sender_name": m.sender_name,
        "msg_key": message_key(&m.db, &m.table, &m.local_id),
        "conversation_id": conversation_id,
        "is_group": is_group,
        "at_users": m.at_users,
        "quote_text": m.quote_text,
        "server_id": m.server_id,
        "revoke_target_id": m.revoke_target_id,
    })
}

/// 每条被监控消息共享的入口：累计 `seen`、更新会话缓存并返回 `message` 输出。
pub fn ingest_message(
    seen: &mut u64,
    cache: &mut SessionCache,
    msg: &WatchedMessage,
    conversation_id: Option<&str>,
    is_group: bool,
) -> Output {
    *seen += 1;
    cache.touch(&msg.table, msg.create_time);
    Output::Message(message_event_with_group(msg, conversation_id, is_group))
}

/// 把真发的宿主执行结果落到 `BotRuntime` 统计与 `Outcome`（线上 execute_send 与离线假发送共用）。
pub fn finish_live_result(
    rt: &mut BotRuntime,
    meta: LiveReplyMeta,
    sent: Result<Option<u64>, String>,
) -> Outcome {
    match sent {
        Ok(seq) => rt.finish_step_live_ok(meta, seq),
        Err(reason) => rt.finish_step_live_err(reason),
    }
}

/// 应用一个 `BotStep`：草稿入队、dry-run 计数、真发回调与失败/成功回执。
///
/// 注意这里**不做护栏跳过**；护栏由 `send_live`（线上为 `Engine::execute_send`）在真正写微信前检查，
/// 护栏拦截通过 `Err(reason)` 传回，转成 `Outcome::Failed`（reason 含护栏原因与处理建议）。
pub fn apply_bot_step(
    rt: &mut BotRuntime,
    step: BotStep,
    msg: &WatchedMessage,
    drafts: &mut DraftStore,
    send_live: &mut LiveSendFn<'_>,
) -> Outcome {
    match step {
        BotStep::Skip { reason } => Outcome::Skipped { reason },
        BotStep::Draft {
            target,
            text,
            source,
            llm_ms,
            incoming_text,
        } => {
            let draft = drafts.push(
                &target,
                &msg.table,
                &incoming_text,
                &text,
                source.code(),
                llm_ms,
            );
            tracing::info!(
                id = draft.id,
                target = %draft.target,
                "draft_mode：回复已进入待审批队列"
            );
            rt.finish_step_draft(target, text, source, llm_ms)
        }
        BotStep::DryRun {
            target,
            text,
            source,
            llm_ms,
        } => rt.finish_step_dry_run(target, text, source, llm_ms),
        BotStep::Live {
            target,
            text,
            source,
            llm_ms,
            is_group,
            speaker,
            user_text,
        } => {
            let meta = LiveReplyMeta {
                target,
                text,
                source,
                llm_ms,
                is_group,
                speaker,
                user_text,
            };
            let sent = send_live(&meta.target, &meta.text);
            finish_live_result(rt, meta, sent)
        }
    }
}

/// 离线回放与 `event_sources` 测试使用的一步入口：与线上 `Engine::process_event` 调同一组函数。
pub fn process_bot_offline(
    rt: &mut BotRuntime,
    msg: &WatchedMessage,
    drafts: &mut DraftStore,
    send_live: &mut LiveSendFn<'_>,
) -> Value {
    let step = rt.decide_message(msg);
    let outcome = apply_bot_step(rt, step, msg, drafts, send_live);
    decision_event(msg, &outcome)
}

/// 构造一条 decision 事件。
///
/// 固定包含 12 个键（`action, source, target, table, text, reply, reason, llm_ms, seq, db, local_id, msg_key`），
/// 不适用的给 `null`，GUI 不需要按 action 写缺键分支；`msg_key` 优先于文本用于把决策挂到对应气泡上。
pub fn decision_event(msg: &WatchedMessage, outcome: &Outcome) -> Value {
    use wxlink_bot::Outcome as O;
    let key = message_key(&msg.db, &msg.table, &msg.local_id);
    match outcome {
        O::Replied {
            target,
            text: reply,
            source,
            llm_ms,
            seq,
        } => json!({
            "action": "replied",
            "source": source.code(),
            "target": target,
            "table": msg.table,
            "text": msg.text,
            "reply": reply,
            "reason": Value::Null,
            "llm_ms": llm_ms,
            "seq": seq,
            "db": msg.db,
            "local_id": msg.local_id,
            "msg_key": key,
        }),
        O::DryRun {
            target,
            text: reply,
            source,
            llm_ms,
        } => json!({
            "action": "dry_run",
            "source": source.code(),
            "target": target,
            "table": msg.table,
            "text": msg.text,
            "reply": reply,
            "reason": Value::Null,
            "llm_ms": llm_ms,
            "seq": Value::Null,
            "db": msg.db,
            "local_id": msg.local_id,
            "msg_key": key,
        }),
        O::Drafted {
            target,
            text: reply,
            source,
            llm_ms,
        } => json!({
            "action": "drafted",
            "source": source.code(),
            "target": target,
            "table": msg.table,
            "text": msg.text,
            "reply": reply,
            "reason": Value::Null,
            "llm_ms": llm_ms,
            "seq": Value::Null,
            "db": msg.db,
            "local_id": msg.local_id,
            "msg_key": key,
        }),
        O::Skipped { reason } => json!({
            "action": "skipped",
            "source": "none",
            "target": Value::Null,
            "table": msg.table,
            "text": msg.text,
            "reply": Value::Null,
            "reason": reason,
            "llm_ms": Value::Null,
            "seq": Value::Null,
            "db": msg.db,
            "local_id": msg.local_id,
            "msg_key": key,
        }),
        O::Failed { reason } => json!({
            "action": "failed",
            "source": "none",
            "target": Value::Null,
            "table": msg.table,
            "text": msg.text,
            "reply": Value::Null,
            "reason": reason,
            "llm_ms": Value::Null,
            "seq": Value::Null,
            "db": msg.db,
            "local_id": msg.local_id,
            "msg_key": key,
        }),
    }
}
