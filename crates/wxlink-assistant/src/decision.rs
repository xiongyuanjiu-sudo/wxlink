//! 消息决策只产出候选回复。来源、记忆存储和执行动作由调用方选择。
use crate::{context, BotConfig, Decision, Prepared, Responder, StateBlock, Turn};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};
use wxlink_message::{MessageRow, WatchedMessage};
const SELF_ECHO_WINDOW: Duration = Duration::from_secs(45);
/// 运行时控制状态（静音、人工介入退避、群冷却、bot 回声去重），纯逻辑可单测。
#[derive(Debug, Default)]
pub struct RuntimeGate {
    muted_targets: BTreeSet<String>,
    human_takeovers: HashMap<String, Instant>,
    group_last_reply: HashMap<String, Instant>,
    recent_bot_sends: HashMap<String, VecDeque<(String, Instant)>>,
    active_last_reply: HashMap<String, Instant>,
    active_reply_times: HashMap<String, VecDeque<Instant>>,
}

impl RuntimeGate {
    pub fn set_muted(&mut self, target: &str, muted: bool) -> bool {
        if muted {
            self.muted_targets.insert(target.to_string());
            true
        } else {
            self.muted_targets.remove(target);
            false
        }
    }

    pub fn is_muted(&self, target: &str) -> bool {
        self.muted_targets.contains(target)
    }

    pub fn muted_targets(&self) -> Vec<String> {
        self.muted_targets.iter().cloned().collect()
    }

    pub fn record_bot_send(&mut self, target: &str, text: &str, now: Instant, is_group: bool) {
        let q = self.recent_bot_sends.entry(target.to_string()).or_default();
        while q
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) > SELF_ECHO_WINDOW)
        {
            q.pop_front();
        }
        q.push_back((text.trim().to_string(), now));
        if q.len() > 12 {
            q.pop_front();
        }
        if is_group {
            self.group_last_reply.insert(target.to_string(), now);
        }
    }

    /// 收到本机 `is_self` 消息：若匹配刚才 bot 发的回声则吞掉，否则视为人工介入并在 `human_takeover_secs > 0` 时启动暂停。
    pub fn on_self_message(
        &mut self,
        target: &str,
        text: &str,
        now: Instant,
        human_takeover_secs: u64,
    ) -> bool {
        let trimmed = text.trim();
        if let Some(q) = self.recent_bot_sends.get_mut(target) {
            while q
                .front()
                .is_some_and(|(_, at)| now.duration_since(*at) > SELF_ECHO_WINDOW)
            {
                q.pop_front();
            }
            if let Some(pos) = q.iter().position(|(sent, _)| sent == trimmed) {
                q.remove(pos);
                return false;
            }
        }
        if human_takeover_secs > 0 {
            self.human_takeovers.insert(
                target.to_string(),
                now + Duration::from_secs(human_takeover_secs),
            );
            return true;
        }
        false
    }

    pub fn takeover_remaining_secs(&mut self, target: &str, now: Instant) -> Option<u64> {
        let &until = self.human_takeovers.get(target)?;
        if now >= until {
            self.human_takeovers.remove(target);
            None
        } else {
            Some(until.duration_since(now).as_secs().max(1))
        }
    }

    pub fn active_takeovers(&mut self, now: Instant) -> Vec<(String, u64)> {
        self.human_takeovers.retain(|_, until| *until > now);
        self.peek_takeovers(now)
    }

    pub fn peek_takeovers(&self, now: Instant) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = self
            .human_takeovers
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(k, until)| (k.clone(), until.duration_since(now).as_secs().max(1)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn clear_takeover(&mut self, target: &str) -> bool {
        self.human_takeovers.remove(target).is_some()
    }

    pub fn group_cooldown_remaining_secs(
        &self,
        target: &str,
        cooldown_secs: u64,
        now: Instant,
    ) -> Option<u64> {
        if cooldown_secs == 0 {
            return None;
        }
        let &last = self.group_last_reply.get(target)?;
        let elapsed = now.duration_since(last);
        let limit = Duration::from_secs(cooldown_secs);
        if elapsed < limit {
            Some((limit - elapsed).as_secs().max(1))
        } else {
            None
        }
    }

    /// 主动插话独立冷却剩余秒数。
    pub fn active_cooldown_remaining_secs(
        &self,
        target: &str,
        cooldown_secs: u64,
        now: Instant,
    ) -> Option<u64> {
        if cooldown_secs == 0 {
            return None;
        }
        let &last = self.active_last_reply.get(target)?;
        let elapsed = now.saturating_duration_since(last);
        let limit = Duration::from_secs(cooldown_secs);
        if elapsed < limit {
            Some((limit - elapsed).as_secs().max(1))
        } else {
            None
        }
    }

    /// 滚动一小时主动插话额度是否还有余量（只读检查，不预留；由 `record_active_reply` 落账）。
    pub fn active_hourly_allowed(&self, target: &str, hourly_limit: u32, now: Instant) -> bool {
        if hourly_limit == 0 {
            return false;
        }
        let Some(q) = self.active_reply_times.get(target) else {
            return true;
        };
        let cutoff = now.checked_sub(Duration::from_secs(3600)).unwrap_or(now);
        q.iter().filter(|&&t| t >= cutoff).count() < hourly_limit as usize
    }

    /// 记录一次已放行的主动插话（在放行触发时预留额度，避免并发生成期间超额）。
    pub fn record_active_reply(&mut self, target: &str, now: Instant) {
        self.active_last_reply.insert(target.to_string(), now);
        let cutoff = now.checked_sub(Duration::from_secs(3600)).unwrap_or(now);
        let q = self
            .active_reply_times
            .entry(target.to_string())
            .or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        q.push_back(now);
    }
}

/// 运行时没有发送接口。配置启用模型时，规则未命中仍可能调用模型。
pub struct DecisionRuntime {
    config: BotConfig,
    responder: Responder,
    pub gate: RuntimeGate,
}

#[derive(Debug)]
pub struct Evaluation {
    pub target: String,
    pub is_group: bool,
    pub current: Turn,
    pub context: Prepared,
    pub decision: Option<Decision>,
    pub draft: bool,
}

impl DecisionRuntime {
    pub fn new(config: BotConfig) -> Self {
        Self {
            responder: Responder::new(&config),
            config,
            gate: RuntimeGate::default(),
        }
    }
    pub fn config(&self) -> &BotConfig {
        &self.config
    }
    pub fn responder(&self) -> &Responder {
        &self.responder
    }
    pub fn reload(&mut self, config: BotConfig) {
        self.responder = Responder::new(&config);
        self.config = config;
    }

    /// 回放一个会话的最后一条消息。保留来源顺序，不跳过末尾的自身或系统消息去回答旧问题。
    /// 回放不读取本机记忆；拒绝启用模型的配置，避免把离线内容交给外部端点。
    pub fn replay_latest(
        &mut self,
        target: &str,
        mut rows: Vec<MessageRow>,
    ) -> Result<Evaluation, String> {
        if self.config.llm.as_ref().is_some_and(|model| model.enabled) {
            return Err("离线回放请使用未启用模型的配置".into());
        }
        let latest = rows.pop().ok_or("没有可回放的消息")?;
        let event = WatchedMessage::from_row(String::new(), latest);
        self.evaluate(
            &event,
            Ok(target),
            |selected| {
                if selected != target {
                    return Err("回放会话与配置指定的目标不同，无法共用历史".into());
                }
                Ok(rows)
            },
            |_, _, _| None,
        )
    }

    /// 消息先经过会话策略，只有可处理的消息才会请求历史和状态。
    /// 历史按时间正序，可包含本轮消息；返回错误表示本轮跳过。
    pub fn evaluate(
        &mut self,
        msg: &WatchedMessage,
        resolved_target: Result<&str, String>,
        history: impl FnOnce(&str) -> Result<Vec<MessageRow>, String>,
        state: impl FnOnce(bool, &str, Option<&str>) -> Option<StateBlock>,
    ) -> Result<Evaluation, String> {
        let now = Instant::now();
        let resolved = resolved_target.as_ref().ok().copied();
        let is_group =
            msg.group_sender.is_some() || resolved.is_some_and(|t| t.ends_with("@chatroom"));

        if msg.is_self {
            if msg.kind != "system" {
                // 人工介入退避按目标会话取（会话可覆盖 human_takeover_secs）。
                let target_opt = if is_group {
                    self.config.group_target.as_deref().or(resolved)
                } else {
                    resolved
                };
                if let Some(t) = target_opt {
                    let secs = self.config.human_takeover_secs_for(t);
                    if secs > 0 {
                        let paused = self.gate.on_self_message(t, &msg.text, now, secs);
                        if paused {
                            tracing::info!(target = %t, secs, "检测到人工发送消息，暂停自动回复");
                        }
                    }
                }
            }
            return Err("自己发的消息（防死循环）".into());
        }

        if msg.kind != "text" && msg.kind != "quote" {
            return Err(format!("非文本消息（{}）", msg.kind));
        }

        // 先解析发送目标：会话级覆盖、白名单、静音/退避/冷却都以它为准。
        // 群消息的 target 与历史行为一致（group_target 优先，否则反查来源群）。
        let target = if is_group {
            self.config
                .group_target
                .as_deref()
                .or(resolved)
                .unwrap_or(&msg.table)
        } else {
            resolved_target?
        }
        .to_owned();

        if is_sender_ignored(self.config.ignore_senders_for(&target), msg) {
            return Err("发送者在忽略列表 (ignore_senders)".into());
        }

        if is_group && !self.config.reply_in_group_for(&target) {
            return Err("群聊未开启自动回复".into());
        }
        if is_group
            && self.config.reply_in_group_only_at_for(&target)
            && !group_message_triggered_for(&self.config, &target, msg)
        {
            return Err("群聊仅回复 @我 / 点名 / 引用".into());
        }

        if !self.config.allow.iter().any(|a| a == "*" || a == &target) {
            return Err(format!("{target} 不在发送白名单里"));
        }

        if self.gate.is_muted(&target) {
            return Err(format!("会话 {target} 已手动暂停回复"));
        }

        if let Some(rem) = self.gate.takeover_remaining_secs(&target, now) {
            return Err(format!("人工介入暂停中（剩余 {rem} 秒）"));
        }

        if is_group {
            if let Some(rem) = self.gate.group_cooldown_remaining_secs(
                &target,
                self.config.group_cooldown_secs_for(&target),
                now,
            ) {
                return Err(format!("群聊冷却中（剩余 {rem} 秒）"));
            }
        }

        let speaker_id = msg
            .sender_wxid
            .as_deref()
            .or(msg.group_sender.as_deref())
            .or(msg.sender_name.as_deref())
            .filter(|s| !s.is_empty());

        let speaker = msg
            .sender_name
            .as_deref()
            .filter(|s| !s.is_empty() && !context::looks_like_wxid(s))
            .unwrap_or(context::ANONYMOUS)
            .to_string();

        let cur_text = if msg.kind == "quote" {
            extract_quote_reply_body(&msg.text)
        } else {
            msg.text.trim()
        };

        let mut current = Turn::new(speaker, msg.is_self, cur_text)
            .with_time(msg.create_time)
            .with_mentioned_me(msg.mentions_me() || msg.quotes_me());
        // 外部快照可能缺少稳定标识。空键会让多条无关历史被当成本轮消息。
        if !msg.db.is_empty() && !msg.local_id.is_empty() {
            current = current.with_key(&msg.db, &msg.local_id);
        }
        if let Some(id) = speaker_id {
            current = current.with_speaker_id(id);
        }
        if let Some(q) = msg.quote_text.as_deref().filter(|s| !s.is_empty()) {
            current = current.with_reply_to(context::clip(q, 50));
        }

        let turns = context::turns_from_rows(&history(&target)?);
        let state = state(is_group, &target, current.speaker_id.as_deref());
        let (context, decision) = evaluate_turn(
            &self.responder,
            &target,
            is_group,
            &current,
            turns,
            state.as_ref(),
        );
        let draft = self.config.draft_mode_for(&target);
        Ok(Evaluation {
            target,
            is_group,
            current,
            context,
            decision,
            draft,
        })
    }
}

// 当前消息可能夹在同秒的其他消息中。按分片与行号去重，不能误删其他人的同文消息。
fn trim_history(mut turns: Vec<Turn>, current: &Turn) -> Vec<Turn> {
    turns.retain(|t| !t.is_same_message(current));
    while turns.last().is_some_and(|t| t.is_self) {
        turns.pop();
    }
    turns
}

/// 正式处理和试算共享同一份会话人设、上下文预算与规则优先级。
pub fn evaluate_turn(
    responder: &Responder,
    target: &str,
    is_group: bool,
    current: &Turn,
    history: Vec<Turn>,
    state: Option<&StateBlock>,
) -> (Prepared, Option<Decision>) {
    let turns = trim_history(history, current);
    let prepared = context::prepare_with_state(
        responder.persona_for(target),
        is_group,
        &turns,
        current,
        &responder.context_config_now_for(target),
        state,
    );
    let decision = responder.decide_with_context_for(target, current, &prepared);
    (prepared, decision)
}
pub fn is_sender_ignored(ignore: &[String], msg: &WatchedMessage) -> bool {
    if ignore.is_empty() {
        return false;
    }
    let candidates = [
        msg.sender_wxid.as_deref(),
        msg.group_sender.as_deref(),
        msg.sender_name.as_deref(),
    ];
    ignore
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .any(|pat| candidates.iter().flatten().any(|cand| cand.trim() == pat))
}

pub fn group_message_triggered(cfg: &BotConfig, msg: &WatchedMessage) -> bool {
    group_message_triggered_for(cfg, "", msg)
}

/// 指定发送目标的群聊触发判定（会话级 `reply_in_group_on_name` 覆盖全局）。
pub fn group_message_triggered_for(cfg: &BotConfig, target: &str, msg: &WatchedMessage) -> bool {
    if mentions_me_filtered(msg, cfg.ignore_at_all_for(target)) {
        return true;
    }
    cfg.reply_in_group_on_name_for(target)
        && (msg.quotes_me() || msg.mentions_name(&[crate::persona::NAME]))
}

/// 判断消息是否 @ 了本机；`ignore_at_all = true` 时不把 `notify@all`（@所有人）算作 @ 我。
pub fn mentions_me_filtered(msg: &WatchedMessage, ignore_at_all: bool) -> bool {
    if !ignore_at_all {
        return msg.mentions_me();
    }
    let me = msg.own_wxid.as_deref().filter(|s| !s.is_empty());
    msg.at_users
        .iter()
        .any(|u| u != "notify@all" && me.is_some_and(|m| u == m))
}

pub fn extract_quote_reply_body(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("[引用") {
        if let Some((_, tail)) = rest.split_once(']') {
            let trimmed = tail.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(is_self: bool, kind: &str, table: &str, group: Option<&str>) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: table.into(),
            local_id: "1".into(),
            sender_id: "55".into(),
            is_self,
            local_type: 1,
            create_time: 0,
            kind: kind.into(),
            text: "hi".into(),
            group_sender: group.map(String::from),
            sender_name: None,
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: None,
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    #[test]
    fn self_message_is_skipped_before_history_and_state() {
        let mut runtime = DecisionRuntime::new(BotConfig::default());
        let error = runtime
            .evaluate(
                &msg(true, "text", "Msg_x", None),
                Ok("demo"),
                |_| panic!("不应读取历史"),
                |_, _, _| panic!("不应读取记忆"),
            )
            .unwrap_err();
        assert!(error.contains("自己发的消息"));
    }

    #[test]
    fn current_message_is_removed_from_history_tail() {
        let helper = |speaker: &str, text: &str, key: &str| {
            Turn::new(speaker, false, text).with_key("message_3.db", key)
        };
        let history = vec![
            helper("小风", "那你妈妈呢", "199"),
            Turn::new("我", true, "我连爸妈都没有"),
            helper("小风", "帮我统计下消耗了多少token", "201"),
        ];
        let current = helper("小风", "帮我统计下消耗了多少token", "201");

        let kept = trim_history(history, &current);
        assert_eq!(kept.len(), 1, "末尾两条（自己 + 本轮）都要弹掉: {kept:?}");
        assert_eq!(kept[0].text, "那你妈妈呢");
        assert!(
            !kept.iter().any(|t| t.is_same_message(&current)),
            "本轮那条不能留在历史里 —— 否则 prompt 里会有两份"
        );
    }

    /// 两个人先后说同一句话时，**不能**把前一条当成"本轮重复"删掉。
    ///
    /// 实测群里就有：小玄和小风一人一句「我去不早说」。
    #[test]
    fn identical_text_from_two_people_is_kept() {
        let a = Turn::new("小玄", false, "我去不早说").with_key("message_3.db", "283");
        let b = Turn::new("小风", false, "我去不早说").with_key("message_3.db", "285");
        let kept = trim_history(vec![a, b.clone()], &b);
        assert_eq!(kept.len(), 1, "只弹掉本轮 b，a 是另一个人的真消息");
        assert_eq!(kept[0].speaker, "小玄");
    }

    #[test]
    fn watched_message_mentions_me_checks_own_wxid_and_all() {
        let mut m = msg(false, "text", "Msg_g", Some("wxid_other"));
        m.own_wxid = Some("wxid_me".into());
        assert!(!m.mentions_me());

        m.at_users = vec!["wxid_someone_else".into()];
        assert!(!m.mentions_me());

        m.at_users.push("wxid_me".into());
        assert!(m.mentions_me());

        m.at_users = vec!["notify@all".into()];
        assert!(m.mentions_me());
    }

    #[test]
    fn runtime_gate_handles_mute_cooldown_and_human_takeover() {
        let mut gate = RuntimeGate::default();
        let t0 = Instant::now();

        // 静音开关
        assert!(gate.set_muted("wxid_u", true));
        assert!(gate.is_muted("wxid_u"));
        assert_eq!(gate.muted_targets(), vec!["wxid_u".to_string()]);
        assert!(!gate.set_muted("wxid_u", false));
        assert!(!gate.is_muted("wxid_u"));

        // bot 自己的回声不该触发人工接管暂停
        gate.record_bot_send("wxid_u", "你好呀", t0, true);
        assert!(!gate.on_self_message("wxid_u", "你好呀", t0 + Duration::from_secs(1), 60));
        assert!(gate
            .takeover_remaining_secs("wxid_u", t0 + Duration::from_secs(2))
            .is_none());

        // 人工手动发送 -> 暂停 60s
        assert!(gate.on_self_message("wxid_u", "我自己回一句", t0 + Duration::from_secs(2), 60));
        assert!(gate
            .takeover_remaining_secs("wxid_u", t0 + Duration::from_secs(10))
            .is_some());
        assert!(gate
            .takeover_remaining_secs("wxid_u", t0 + Duration::from_secs(70))
            .is_none());

        // 群冷却
        assert!(gate
            .group_cooldown_remaining_secs("wxid_u", 15, t0 + Duration::from_secs(5))
            .is_some());
        assert!(gate
            .group_cooldown_remaining_secs("wxid_u", 15, t0 + Duration::from_secs(20))
            .is_none());
    }

    #[test]
    fn group_trigger_and_ignore_senders_and_quote_body() {
        let mut cfg = BotConfig {
            targets: vec!["123@chatroom".into()],
            allow: vec!["*".into()],
            reply_in_group: true,
            reply_in_group_only_at: true,
            reply_in_group_on_name: false,
            ignore_senders: vec!["wxid_robot".into(), "刷屏号".into()],
            ..Default::default()
        };
        let mut m = msg(false, "text", "Msg_g", Some("wxid_robot"));
        assert!(is_sender_ignored(&cfg.ignore_senders, &m));
        m.group_sender = Some("wxid_alice".into());
        m.sender_name = Some("阿宁 你今天干嘛".into()); // not in ignore
        assert!(!is_sender_ignored(&cfg.ignore_senders, &m));

        // 仅 @ 我关闭点名时，点名/引用不触发
        m.own_wxid = Some("wxid_me".into());
        m.text = format!("{} 在吗", crate::persona::NAME);
        assert!(!group_message_triggered(&cfg, &m));

        cfg.reply_in_group_on_name = true;
        assert!(group_message_triggered(&cfg, &m));

        let mut q = msg(false, "quote", "Msg_g", Some("wxid_alice"));
        q.own_wxid = Some("wxid_me".into());
        q.quote_sender = Some("wxid_me".into());
        q.text = format!("[引用 {}] 这个算不算", crate::persona::NAME);
        assert!(group_message_triggered(&cfg, &q));
        assert_eq!(extract_quote_reply_body(&q.text), "这个算不算");
    }
}
