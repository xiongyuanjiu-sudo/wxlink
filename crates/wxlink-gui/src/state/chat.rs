//! 聊天消息气泡、乐观发送认领、决策绑定等聊天区状态逻辑。

use crate::dto::{
    DecisionEvent, DecisionEventExt, MessageEvent, MessageItem, ReadData, RecallItem, SessionItem,
};

use super::{AppState, MAX_CACHED_RECALLS, MAX_MESSAGES};

/// 气泡属于谁。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// 自己发的，靠右。
    Mine,
    /// 对方发的，靠左。
    Other,
    /// 系统提示（加入群聊、撤回提示之类），居中弱化显示。
    System,
}

impl Side {
    pub fn is_self(self) -> bool {
        self == Self::Mine
    }
}

/// 一条消息 + 它对应的自动回复决策。
#[derive(Debug, Clone, PartialEq)]
pub struct Bubble {
    pub message: MessageItem,
    pub decision: Option<DecisionEvent>,
    pub show_header: bool,
    pub side: Side,
    pub pending_self: bool,
}

impl Bubble {
    pub fn side(&self) -> Side {
        self.side
    }
}

/// 判定「同一组」的时间间隔（3 分钟内连续同人消息合并表头）。
pub(super) const GROUP_WINDOW_SECS: i64 = 180;

/// 把原始消息切成气泡组（同侧、同人、间隔 <= 3 分钟归组）。
pub fn group_messages(messages: &[MessageItem]) -> Vec<Bubble> {
    let mut out: Vec<Bubble> = Vec::with_capacity(messages.len());
    for msg in messages {
        let side = side_of(msg);
        let starts_group = match out.last() {
            None => true,
            Some(prev) => {
                let prev_side = prev.side;
                let same_sender = prev.message.sender_label() == msg.sender_label();
                let close_in_time = (msg.time - prev.message.time).abs() <= GROUP_WINDOW_SECS;
                !(prev_side == side && same_sender && close_in_time)
            }
        };
        out.push(Bubble {
            message: msg.clone(),
            decision: None,
            show_header: starts_group,
            side,
            pending_self: false,
        });
    }
    out
}

/// 依据消息内容判断气泡方向。
pub(super) fn side_of(msg: &MessageItem) -> Side {
    if msg.is_self || msg.sender == "我" {
        return Side::Mine;
    }
    if msg.is_system_message() {
        return Side::System;
    }
    Side::Other
}

/// 解析稳定消息键 `"{db}|{table}|{local_id}"`；格式不完整时返回 None，绝不猜半截键。
fn parse_msg_key(key: &str) -> Option<(&str, &str, &str)> {
    let mut parts = key.split('|');
    let db = parts.next()?;
    let table = parts.next()?;
    let local_id = parts.next()?;
    if parts.next().is_some() || db.is_empty() || table.is_empty() || local_id.is_empty() {
        return None;
    }
    Some((db, table, local_id))
}

impl AppState {
    fn sync_message_sender_name(&mut self, msg: &mut MessageItem) {
        if msg.is_self || msg.sender == "我" {
            return;
        }
        let sender_key = msg.sender_wxid_for_copy().map(str::to_string);
        if let Some(key) = sender_key.as_deref() {
            let is_group_msg = msg.group_sender.as_deref().is_some_and(|g| !g.is_empty());
            if !msg.sender.is_empty() && !crate::dto::looks_like_wxid(&msg.sender) {
                // 群昵称仅属于特定群，不能覆盖好友全局昵称；仅当未缓存或为单聊时写入全局缓存
                if !is_group_msg || !self.known_names.contains_key(key) {
                    self.remember_name(key, &msg.sender);
                }
            } else if let Some(known) = self.resolve_display_name(key) {
                msg.sender = known.to_string();
            }
        }
    }

    pub(super) fn apply_read_response(&mut self, target: String, mut r: ReadData) {
        self.messages_target = self
            .resolve_display_name(&target)
            .or_else(|| self.resolve_display_name(&r.wxid))
            .map(str::to_string)
            .unwrap_or_else(|| {
                if r.target.is_empty() {
                    target
                } else {
                    r.target
                }
            });

        for m in &mut r.messages {
            self.sync_message_sender_name(m);
        }

        // 在替换 self.bubbles 之前提取已挂载的自动回复决策，
        // 避免每 30 秒后台重读或发送后重读把气泡上的决策角标清空。
        let mut merged = group_messages(&r.messages);
        // 键与值全部借用旧气泡，避免建表和每次查找深拷贝 db/text/DecisionEvent；
        // 块作用域保证 self.bubbles 的不可变借用先于后面的合并移动赋值结束。
        {
            let mut by_id_db: std::collections::HashMap<(i64, &str), &DecisionEvent> =
                std::collections::HashMap::new();
            let mut by_fallback: std::collections::HashMap<(bool, i64, &str), &DecisionEvent> =
                std::collections::HashMap::new();
            for b in &self.bubbles {
                if b.pending_self {
                    continue;
                }
                if let Some(dec) = &b.decision {
                    if b.message.id != 0 {
                        by_id_db.insert((b.message.id, b.message.db.as_str()), dec);
                    }
                    by_fallback.insert(
                        (b.message.is_self, b.message.time, b.message.text.as_str()),
                        dec,
                    );
                }
            }

            for b in &mut merged {
                let matched = (b.message.id != 0)
                    .then(|| {
                        by_id_db
                            .get(&(b.message.id, b.message.db.as_str()))
                            .copied()
                            .or_else(|| {
                                b.message
                                    .db
                                    .is_empty()
                                    .then(|| {
                                        by_id_db
                                            .iter()
                                            .find(|((id, _), _)| *id == b.message.id)
                                            .map(|(_, d)| *d)
                                    })
                                    .flatten()
                            })
                    })
                    .flatten()
                    .or_else(|| {
                        by_fallback
                            .get(&(b.message.is_self, b.message.time, b.message.text.as_str()))
                            .copied()
                    });
                if let Some(dec) = matched {
                    b.decision = Some(dec.clone());
                }
            }
        }
        // 统计刷新前已经落库的同类自己消息条数与本次读回的总条数：
        // 只有「新读回多出来的那部分」才能认领当前 pending 气泡，
        // 避免聊天历史里原本就有同文本消息、WAL 尚未落盘时就把刚发的那条误删。
        let mut prev_landed: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for b in &self.bubbles {
            if !b.pending_self && b.message.is_self {
                *prev_landed.entry(b.message.text.as_str()).or_insert(0) += 1;
            }
        }
        let mut new_counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for m in &merged {
            if m.message.is_self {
                *new_counts.entry(m.message.text.as_str()).or_insert(0) += 1;
            }
        }
        let mut available_claims: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (text, cnt) in new_counts {
            let old = prev_landed.get(text).copied().unwrap_or(0);
            if cnt > old {
                available_claims.insert(text.to_string(), cnt - old);
            }
        }

        let now = crate::fmt::now_unix();
        let mut kept_pending = Vec::new();
        for b in &self.bubbles {
            if !b.pending_self {
                continue;
            }
            if let Some(left) = available_claims.get_mut(&b.message.text) {
                if *left > 0 {
                    *left -= 1;
                    continue;
                }
            }
            if now - b.message.time > 300 {
                continue;
            }
            kept_pending.push(b.clone());
        }
        merged.extend(kept_pending);
        self.bubbles = merged;
        self.messages_note = if r.messages.is_empty() {
            "这个会话还没有消息".to_string()
        } else {
            format!("共 {} 条", r.count)
        };
    }

    pub(super) fn on_message_event(&mut self, ev: MessageEvent) -> bool {
        let current_table = self.current_table();
        let same_table = Some(ev.table.clone()) == current_table;

        if !same_table {
            let belongs = self
                .selected
                .and_then(|i| self.sessions.get(i))
                .map(|s| {
                    !s.dbs.is_empty() && s.dbs.iter().any(|d| d == &ev.db) && s.table == ev.table
                })
                .unwrap_or(false);

            if !belongs {
                self.log(
                    "debug",
                    format!(
                        "忽略其他会话的消息 {}/{}（当前 {:?}）",
                        ev.table, ev.db, current_table
                    ),
                );
                return false;
            }
        }

        // 若实时事件携带了路径 A 留档命中的撤回原文，同步写入前端缓存便于立刻内联还原。
        if let Some(raw_recall) = &ev.recalled_original {
            if let Ok(mut item) = serde_json::from_value::<RecallItem>(raw_recall.clone()) {
                item.refresh_media_exists();
                let dup = self
                    .recalls
                    .iter()
                    .any(|r| r.session == item.session && r.server_id == item.server_id);
                if !dup {
                    self.recalls.insert(0, item);
                    if self.recalls.len() > MAX_CACHED_RECALLS {
                        self.recalls.truncate(MAX_CACHED_RECALLS);
                    }
                }
            }
        }

        let mut msg = MessageItem {
            id: ev.local_id.parse().unwrap_or(0),
            time: ev.time,
            type_id: ev.type_id.max(0) as u64,
            type_name: wxlink_message::msgtype::decode(ev.type_id).name(),
            kind: ev.kind.clone(),
            text: ev.text.clone(),
            is_self: ev.is_self,
            sender_id: ev.sender_id.clone(),
            sender_wxid: ev.sender_wxid.clone(),
            sender: ev.sender_name.clone(),
            group_sender: ev.group_sender.clone(),
            db: ev.db.clone(),
            quote_text: ev.quote_text.clone(),
            parse_error: None,
        };
        self.sync_message_sender_name(&mut msg);
        let side = side_of(&msg);

        if msg.id != 0 {
            let dup = self.bubbles.iter().any(|b| {
                b.message.id == msg.id
                    && (b.message.db == msg.db || (msg.db.is_empty() && b.message.text == msg.text))
            });
            if dup {
                return false;
            }
        }

        if msg.is_self && !msg.text.is_empty() {
            let idx = self
                .bubbles
                .iter()
                .rposition(|b| b.pending_self && b.message.is_self && b.message.text == msg.text);

            if let Some(i) = idx {
                let decision = self.bubbles[i].decision.clone();
                let show_header = self.bubbles[i].show_header;
                self.bubbles[i] = Bubble {
                    message: msg,
                    decision,
                    show_header,
                    side,
                    pending_self: false,
                };
                return true;
            }
        }

        let starts_group = match self.bubbles.last() {
            None => true,
            Some(prev) => {
                !(prev.side == side
                    && prev.message.sender_label() == msg.sender_label()
                    && (msg.time - prev.message.time).abs() <= GROUP_WINDOW_SECS)
            }
        };
        self.bubbles.push(Bubble {
            message: msg,
            decision: None,
            show_header: starts_group,
            side,
            pending_self: false,
        });
        while self.bubbles.len() > MAX_MESSAGES {
            self.bubbles.remove(0);
        }
        true
    }

    /// 查找 decision 应挂接的气泡下标（纯只读查询，不修改状态）。
    ///
    /// 挂接优先级：
    /// 1. 带身份键（`local_id` 或 `msg_key`）的新协议事件：只按稳定身份精确匹配气泡，
    ///    匹配不到返回 `None`（由调用方只记日志），绝不回退贴到最后一条别人消息。
    /// 2. 完全不带身份键的旧 engine 事件：先按 `text` 相等匹配，再退到最后一条别人消息。
    pub(super) fn find_target_bubble(&self, dec: &DecisionEvent) -> Option<usize> {
        let local_id = dec
            .local_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg_key = dec
            .msg_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key_parts = msg_key.and_then(parse_msg_key);

        if let Some(lid) = local_id.or_else(|| key_parts.map(|(_, _, lid)| lid)) {
            let db = dec
                .db
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| key_parts.map(|(db, _, _)| db));
            // 循环外只解析一次 local_id；非规范数字串（前导零、+、溢出）同样不会误匹配。
            let lid_num = lid.parse::<i64>().ok().filter(|n| n.to_string() == lid);
            return self.bubbles.iter().rposition(|b| {
                !b.side.is_self()
                    && lid_num == Some(b.message.id)
                    // 气泡自己知道分片库且事件也给了库名时，必须同库才算同一条消息；
                    // 气泡没记库名（部分旧 read 数据）时不因库名缺失误杀 id 精确匹配。
                    && db.is_none_or(|d| b.message.db.is_empty() || b.message.db == d)
            });
        }

        if msg_key.is_some() {
            // 给了非空 msg_key 但解析不出 local_id，同样按「有身份键但没匹配到」处理。
            return None;
        }

        let text = dec.text.as_deref().unwrap_or("");
        self.bubbles
            .iter()
            .rposition(|b| !b.side.is_self() && b.message.text == text)
            .or_else(|| self.bubbles.iter().rposition(|b| !b.side.is_self()))
    }

    pub(super) fn on_decision_event(&mut self, dec: DecisionEvent) {
        let current = self.current_table();
        let msg_key_table = dec
            .msg_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(parse_msg_key)
            .map(|(_, table, _)| table);
        let effective_table = dec
            .table
            .as_deref()
            .filter(|t| !t.is_empty())
            .or(msg_key_table)
            .unwrap_or("");
        // 模型失败未兜底在协议里仍是 `skipped`，但必须按 error 记日志，否则顶栏「日志」胶囊红点不亮。
        let log_level = if dec.is_error_like() { "error" } else { "info" };
        if !effective_table.is_empty() && current.as_deref().is_some_and(|c| c != effective_table) {
            self.log(
                log_level,
                format!(
                    "自动回复决策（其他会话 {}）：{}",
                    effective_table,
                    dec.log_detail()
                ),
            );
            return;
        }

        let has_identity = dec
            .local_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || dec.msg_key.as_deref().is_some_and(|s| !s.trim().is_empty());

        let mut log_text = format!("自动回复决策：{}", dec.log_detail());

        if let Some(idx) = self.find_target_bubble(&dec) {
            self.bubbles[idx].decision = Some(dec.clone());
        } else if has_identity {
            log_text.push_str("（未找到对应消息气泡，仅记录日志）");
        }
        self.log(log_level, log_text);
    }

    pub(super) fn current_table(&self) -> Option<String> {
        let idx = self.selected?;
        self.sessions.get(idx).map(|s| s.table.clone())
    }

    /// 当前选中的会话。
    pub fn current_session(&self) -> Option<&SessionItem> {
        self.sessions.get(self.selected?)
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use std::hint::black_box;
    use std::time::{Duration, Instant};

    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn gen_index(&mut self, n: usize) -> usize {
            (self.next_u64() % (n as u64)) as usize
        }
    }

    fn make_dec(tag: &str) -> DecisionEvent {
        DecisionEvent {
            action: Some("sent".to_owned()),
            reply: Some(format!("回复-{tag}")),
            reason: Some(format!("原因-{tag}")),
            llm_ms: Some(15),
            ..Default::default()
        }
    }

    fn make_bubble(
        id: i64,
        db: &str,
        text: &str,
        time: i64,
        side: Side,
        pending_self: bool,
        decision: Option<DecisionEvent>,
    ) -> Bubble {
        Bubble {
            message: MessageItem {
                id,
                time,
                type_id: 1,
                text: text.to_owned(),
                is_self: side.is_self(),
                sender: if side.is_self() {
                    "我".to_owned()
                } else {
                    "对方甲".to_owned()
                },
                db: db.to_owned(),
                ..Default::default()
            },
            decision,
            show_header: true,
            side,
            pending_self,
        }
    }

    fn ref_group_messages(messages: &[MessageItem]) -> Vec<Bubble> {
        let mut out: Vec<Bubble> = Vec::with_capacity(messages.len());
        for msg in messages {
            let side = side_of(msg);
            let starts_group = match out.last() {
                None => true,
                Some(prev) => {
                    let prev_side = prev.side;
                    let prev_sender = prev.message.sender_label().to_string();
                    let same_sender = prev_sender == msg.sender_label();
                    let close_in_time = (msg.time - prev.message.time).abs() <= GROUP_WINDOW_SECS;
                    !(prev_side == side && same_sender && close_in_time)
                }
            };
            out.push(Bubble {
                message: msg.clone(),
                decision: None,
                show_header: starts_group,
                side,
                pending_self: false,
            });
        }
        out
    }

    fn ref_find_target_bubble(st: &AppState, dec: &DecisionEvent) -> Option<usize> {
        let local_id = dec
            .local_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg_key = dec
            .msg_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key_parts = msg_key.and_then(parse_msg_key);

        if let Some(lid) = local_id.or_else(|| key_parts.map(|(_, _, lid)| lid)) {
            let db = dec
                .db
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| key_parts.map(|(db, _, _)| db));
            return st.bubbles.iter().rposition(|b| {
                !b.side.is_self()
                    && b.message.id.to_string() == lid
                    && db.is_none_or(|d| b.message.db.is_empty() || b.message.db == d)
            });
        }

        if msg_key.is_some() {
            return None;
        }

        let text = dec.text.as_deref().unwrap_or("");
        st.bubbles
            .iter()
            .rposition(|b| !b.side.is_self() && b.message.text == text)
            .or_else(|| st.bubbles.iter().rposition(|b| !b.side.is_self()))
    }

    fn ref_apply_read_response(st: &mut AppState, target: String, mut r: ReadData) {
        st.messages_target = st
            .resolve_display_name(&target)
            .or_else(|| st.resolve_display_name(&r.wxid))
            .map(str::to_string)
            .unwrap_or_else(|| {
                if r.target.is_empty() {
                    target
                } else {
                    r.target
                }
            });

        for m in &mut r.messages {
            st.sync_message_sender_name(m);
        }

        let mut by_id_db: std::collections::HashMap<(i64, String), DecisionEvent> =
            std::collections::HashMap::new();
        let mut by_fallback: std::collections::HashMap<(bool, i64, String), DecisionEvent> =
            std::collections::HashMap::new();
        for b in &st.bubbles {
            if b.pending_self {
                continue;
            }
            if let Some(dec) = &b.decision {
                if b.message.id != 0 {
                    by_id_db.insert((b.message.id, b.message.db.clone()), dec.clone());
                }
                by_fallback.insert(
                    (b.message.is_self, b.message.time, b.message.text.clone()),
                    dec.clone(),
                );
            }
        }

        let mut merged = group_messages(&r.messages);
        for b in &mut merged {
            let matched = (b.message.id != 0)
                .then(|| {
                    by_id_db
                        .get(&(b.message.id, b.message.db.clone()))
                        .or_else(|| {
                            b.message
                                .db
                                .is_empty()
                                .then(|| {
                                    by_id_db
                                        .iter()
                                        .find(|((id, _), _)| *id == b.message.id)
                                        .map(|(_, d)| d)
                                })
                                .flatten()
                        })
                })
                .flatten()
                .or_else(|| {
                    by_fallback.get(&(b.message.is_self, b.message.time, b.message.text.clone()))
                });
            if let Some(dec) = matched {
                b.decision = Some(dec.clone());
            }
        }
        let mut prev_landed: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for b in &st.bubbles {
            if !b.pending_self && b.message.is_self {
                *prev_landed.entry(b.message.text.as_str()).or_insert(0) += 1;
            }
        }
        let mut new_counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for m in &merged {
            if m.message.is_self {
                *new_counts.entry(m.message.text.as_str()).or_insert(0) += 1;
            }
        }
        let mut available_claims: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (text, cnt) in new_counts {
            let old = prev_landed.get(text).copied().unwrap_or(0);
            if cnt > old {
                available_claims.insert(text.to_string(), cnt - old);
            }
        }

        let now = crate::fmt::now_unix();
        let mut kept_pending = Vec::new();
        for b in &st.bubbles {
            if !b.pending_self {
                continue;
            }
            if let Some(left) = available_claims.get_mut(&b.message.text) {
                if *left > 0 {
                    *left -= 1;
                    continue;
                }
            }
            if now - b.message.time > 300 {
                continue;
            }
            kept_pending.push(b.clone());
        }
        merged.extend(kept_pending);
        st.bubbles = merged;
        st.messages_note = if r.messages.is_empty() {
            "这个会话还没有消息".to_string()
        } else {
            format!("共 {} 条", r.count)
        };
    }

    #[test]
    fn find_target_bubble_20k_differential_against_reference() {
        let mut rng = XorShift64(0x1357_9BDF_2468_ACE0);
        let lid_pool = [
            "12",
            "012",
            "+12",
            "-1",
            "-0",
            "0",
            "1",
            "77",
            " 12",
            "12 ",
            "\t42\n",
            "9223372036854775807",
            "-9223372036854775808",
            "9223372036854775808",
            "-9223372036854775809",
            "",
            "   ",
            "abc",
            "12a",
            "+0",
        ];
        let text_pool = [
            "在吗",
            "重复文本",
            "同文本",
            "",
            "特殊\n文本",
            "🙂回复",
            "不存在文本xyz",
        ];
        let db_pool = ["", "msg0.db", "msg1.db", "db_分片.db"];
        let id_pool = [0, 1, -1, 12, -2, 42, 77, 1000, i64::MAX, i64::MIN, 999_999];

        for case_idx in 0..2_000usize {
            let n_bubbles = rng.gen_index(35);
            let mut bubbles = Vec::with_capacity(n_bubbles);
            for b in 0..n_bubbles {
                let side = match rng.gen_index(4) {
                    0 => Side::Mine,
                    1 => Side::System,
                    _ => Side::Other,
                };
                let id = if rng.gen_index(3) == 0 {
                    id_pool[rng.gen_index(id_pool.len())]
                } else {
                    (rng.next_u64() % 120) as i64 - 10
                };
                bubbles.push(make_bubble(
                    id,
                    db_pool[rng.gen_index(db_pool.len())],
                    text_pool[rng.gen_index(text_pool.len())],
                    1_731_200_000 + b as i64 * 10,
                    side,
                    rng.gen_index(6) == 0,
                    None,
                ));
            }

            let mut dec = match case_idx % 5 {
                0 | 1 => {
                    let lid = lid_pool[rng.gen_index(lid_pool.len())];
                    let msg_key = if case_idx % 2 == 1 {
                        Some(format!(
                            "msg1.db|Msg_1|{}",
                            lid_pool[rng.gen_index(lid_pool.len())]
                        ))
                    } else {
                        None
                    };
                    DecisionEvent {
                        local_id: Some(lid.to_owned()),
                        msg_key,
                        ..Default::default()
                    }
                }
                2 => {
                    let local_id = if rng.gen_index(2) == 0 {
                        Some("   ".to_owned())
                    } else {
                        None
                    };
                    let lid = lid_pool[rng.gen_index(lid_pool.len())];
                    DecisionEvent {
                        local_id,
                        msg_key: Some(format!(
                            "{}|Msg_1|{lid}",
                            db_pool[rng.gen_index(db_pool.len())]
                        )),
                        ..Default::default()
                    }
                }
                3 => {
                    let bad_keys = ["|", "a|b", "a|b|c|d", "a||12", "|b|12", "msg0.db|table|"];
                    DecisionEvent {
                        msg_key: Some(bad_keys[rng.gen_index(bad_keys.len())].to_owned()),
                        ..Default::default()
                    }
                }
                _ => {
                    let local_id = if rng.gen_index(3) == 0 {
                        Some("  ".to_owned())
                    } else {
                        None
                    };
                    let msg_key = if rng.gen_index(4) == 0 {
                        Some(" \t ".to_owned())
                    } else {
                        None
                    };
                    let text = if rng.gen_index(5) == 0 {
                        None
                    } else {
                        Some(text_pool[rng.gen_index(text_pool.len())].to_owned())
                    };
                    DecisionEvent {
                        local_id,
                        msg_key,
                        text,
                        ..Default::default()
                    }
                }
            };
            dec.db = match rng.gen_index(5) {
                0 => None,
                1 => Some("   ".to_owned()),
                2 => Some("".to_owned()),
                _ => Some(db_pool[rng.gen_index(db_pool.len())].to_owned()),
            };

            let mut st = AppState::default();
            st.bubbles.extend(bubbles);
            assert_eq!(
                st.find_target_bubble(&dec),
                ref_find_target_bubble(&st, &dec),
                "第 {case_idx} 组 find_target_bubble 与参考不一致: dec={dec:?}"
            );
        }
    }

    fn build_read_case(seed: u64, now: i64) -> (AppState, String, ReadData) {
        let mut rng = XorShift64(seed.max(1));
        let texts = [
            "无id消息",
            "分片",
            "认",
            "同文本",
            "历史",
            "",
            "特殊\n文本",
            "朋友",
        ];
        let dbs = ["", "msg0.db", "msg1.db"];
        let mut bubbles = Vec::new();
        let mut used_dec_ids: Vec<i64> = Vec::new();
        let bubble_count = rng.gen_index(45);
        for i in 0..bubble_count {
            let pending_self = rng.gen_index(5) == 0;
            let side = match rng.gen_index(5) {
                0 => Side::Mine,
                1 => Side::System,
                _ => Side::Other,
            };
            let mut id = [0, 1, 2, 3, 4, 5, 10, 12, 77, 101][rng.gen_index(10)];
            let db = dbs[rng.gen_index(dbs.len())];
            let text = texts[rng.gen_index(texts.len())];
            let time = now - 400 + (i as i64 % 12) * 15 + rng.gen_index(8) as i64;
            let mut decision = if !pending_self && rng.gen_index(3) != 0 {
                Some(make_dec(&format!("{seed}-{i}")))
            } else {
                None
            };
            // 保证空 db 走 by_id_db.iter().find 时不存在跨库同 id 多解，让对拍确定性可复现。
            if decision.is_some() && id != 0 {
                let mut tries = 0;
                while used_dec_ids.contains(&id) && tries < 30 {
                    id = 1 + rng.gen_index(500) as i64;
                    tries += 1;
                }
                if used_dec_ids.contains(&id) {
                    decision = None;
                } else {
                    used_dec_ids.push(id);
                }
            }
            bubbles.push(make_bubble(
                id,
                db,
                text,
                time,
                side,
                pending_self,
                decision,
            ));
        }
        bubbles.push(make_bubble(0, "", "认", now - 120, Side::Mine, false, None));

        let mut st = AppState::default();
        st.bubbles.extend(bubbles);
        if seed.is_multiple_of(2) {
            st.remember_name("wxid_named", "已知昵称");
        }

        let bubble_times: Vec<i64> = st.bubbles.iter().map(|b| b.message.time).collect();
        let mut messages = Vec::new();
        let msg_count = rng.gen_index(60);
        for j in 0..msg_count {
            let id = [0, 1, 2, 3, 4, 5, 10, 12, 77, 101, 999][rng.gen_index(11)];
            let db = dbs[rng.gen_index(dbs.len())];
            let text = texts[rng.gen_index(texts.len())];
            let time = if !bubble_times.is_empty() && rng.gen_index(2) == 0 {
                bubble_times[rng.gen_index(bubble_times.len())]
            } else {
                now - 150 + rng.gen_index(160) as i64
            };
            let is_self = rng.gen_index(2) == 0;
            let mut m = MessageItem {
                id,
                time,
                type_id: 1,
                text: text.to_owned(),
                is_self,
                sender: if is_self {
                    "我".into()
                } else {
                    "对方甲".into()
                },
                group_sender: if rng.gen_index(4) == 0 {
                    Some("群昵称".to_owned())
                } else {
                    None
                },
                db: db.to_owned(),
                sender_wxid: if rng.gen_index(4) == 0 {
                    Some("wxid_sender_known".to_owned())
                } else {
                    None
                },
                ..Default::default()
            };
            if j % 7 == 0 {
                m.sender = "wxid_raw_sender".to_owned();
            }
            messages.push(m);
        }
        st.remember_name("wxid_sender_known", "发送者缓存名");

        let count = messages.len() as u32 + rng.gen_index(3) as u32;
        let target = ["wxid_named", "wxid_unknown", "", "好友甲"][rng.gen_index(4)].to_owned();
        let r = ReadData {
            target: if rng.gen_index(2) == 0 {
                String::new()
            } else {
                "回包显示名".to_owned()
            },
            wxid: "wxid_named".to_owned(),
            count,
            messages,
        };
        (st, target, r)
    }

    fn run_and_compare_read(
        label: &str,
        base_bubbles: Vec<Bubble>,
        target: &str,
        r: ReadData,
    ) -> Vec<Bubble> {
        let mut s_old = AppState::default();
        let mut s_new = AppState::default();
        s_old.bubbles.extend(base_bubbles);
        s_new.bubbles.clone_from(&s_old.bubbles);
        ref_apply_read_response(&mut s_old, target.to_owned(), r.clone());
        s_new.apply_read_response(target.to_owned(), r);
        assert_eq!(s_new.bubbles, s_old.bubbles, "{label}: bubbles 不一致");
        assert_eq!(
            s_new.messages_target, s_old.messages_target,
            "{label}: messages_target 不一致"
        );
        assert_eq!(
            s_new.messages_note, s_old.messages_note,
            "{label}: messages_note 不一致"
        );
        s_new.bubbles
    }

    #[test]
    fn group_and_apply_read_match_reference_branches_and_random() {
        let mut rng = XorShift64(0x2468_ACE0_1357_9BDF);
        let base_time = 1_731_200_000i64;
        for case_idx in 0..500 {
            let n = rng.gen_index(80);
            let mut msgs = Vec::with_capacity(n);
            let mut t = base_time;
            for j in 0..n {
                t += rng.gen_index(230) as i64 - 25;
                let is_self = rng.gen_index(4) == 0;
                let sender = ["张三", "李四", "我", "", "wxid_x"][rng.gen_index(5)];
                msgs.push(MessageItem {
                    id: j as i64 + 1,
                    time: t,
                    type_id: [1u64, 3, 49, 10_000][rng.gen_index(4)],
                    text: format!("内容{j}"),
                    is_self,
                    sender: sender.to_owned(),
                    group_sender: match rng.gen_index(4) {
                        0 => Some("群友昵称".to_owned()),
                        1 => Some("wxid_member".to_owned()),
                        2 => Some("  ".to_owned()),
                        _ => None,
                    },
                    db: if rng.gen_index(2) == 0 {
                        "msg0.db".to_owned()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                });
            }
            assert_eq!(
                group_messages(&msgs),
                ref_group_messages(&msgs),
                "group_messages 第 {case_idx} 组与参考不一致"
            );
        }

        let now = crate::fmt::now_unix();
        for i in 0..600u64 {
            let (mut s_old, target, r) = build_read_case(10_000 + i, now);
            let (mut s_new, target2, r2) = build_read_case(10_000 + i, now);
            assert_eq!(s_old.bubbles, s_new.bubbles);
            assert_eq!(target, target2);
            ref_apply_read_response(&mut s_old, target, r);
            s_new.apply_read_response(target2, r2);
            assert_eq!(
                s_new.bubbles, s_old.bubbles,
                "随机 apply_read 第 {i} 组 bubbles 不等"
            );
            assert_eq!(
                s_new.messages_target, s_old.messages_target,
                "随机第 {i} 组 target 不等"
            );
            assert_eq!(
                s_new.messages_note, s_old.messages_note,
                "随机第 {i} 组 note 不等"
            );
        }

        // 显式分支 1：id==0 走 by_fallback 精确匹配并挂回决策。
        let dec0 = make_dec("id0");
        let b0 = make_bubble(
            0,
            "",
            "无id消息",
            1_700_000_000,
            Side::Other,
            false,
            Some(dec0.clone()),
        );
        let m0 = MessageItem {
            id: 0,
            time: 1_700_000_000,
            text: "无id消息".to_owned(),
            ..Default::default()
        };
        let out0 = run_and_compare_read(
            "id==0 回退",
            vec![b0],
            "wxid_x",
            ReadData {
                count: 1,
                messages: vec![m0],
                ..Default::default()
            },
        );
        assert_eq!(out0.len(), 1);
        assert_eq!(out0[0].decision, Some(dec0));

        // 显式分支 2：非零 id 但读回 db 为空，走 by_id_db.iter().find 跨库回退。
        let dec_a = make_dec("db-a");
        let ba = make_bubble(
            77,
            "msg0.db",
            "分片",
            1_700_000_500,
            Side::Other,
            false,
            Some(dec_a.clone()),
        );
        let ma = MessageItem {
            id: 77,
            db: String::new(),
            time: 1_700_000_600,
            text: "分片".to_owned(),
            ..Default::default()
        };
        let outa = run_and_compare_read(
            "空 db 回退",
            vec![ba],
            "wxid_x",
            ReadData {
                count: 1,
                messages: vec![ma],
                ..Default::default()
            },
        );
        assert_eq!(outa[0].decision, Some(dec_a));

        // 显式分支 3：多 pending_self 认领 —— 旧已落库 1 条，新读回共 2 条同文本自己消息，
        // 只有多出来的 1 条认领消耗 pending，第二个 pending 未认领且未超时被保留。
        let landed = make_bubble(501, "msg0.db", "认", now - 80, Side::Mine, false, None);
        let p1 = make_bubble(0, "", "认", now - 10, Side::Mine, true, None);
        let p2 = make_bubble(0, "", "认", now - 9, Side::Mine, true, None);
        let r_msgs = vec![
            MessageItem {
                id: 501,
                time: now - 80,
                text: "认".into(),
                is_self: true,
                sender: "我".into(),
                db: "msg0.db".into(),
                ..Default::default()
            },
            MessageItem {
                id: 502,
                time: now - 3,
                text: "认".into(),
                is_self: true,
                sender: "我".into(),
                db: "msg0.db".into(),
                ..Default::default()
            },
        ];
        let outp = run_and_compare_read(
            "多 pending 认领",
            vec![landed, p1, p2],
            "wxid_x",
            ReadData {
                count: 2,
                messages: r_msgs,
                ..Default::default()
            },
        );
        assert_eq!(outp.iter().filter(|b| b.pending_self).count(), 1);

        // 显式分支 4：超时淘汰旧 pending，保留新鲜未认领 pending，空读回 note 文案。
        let expired = make_bubble(0, "", "超时过期", now - 600, Side::Mine, true, None);
        let fresh = make_bubble(0, "", "新鲜待落盘", now - 5, Side::Mine, true, None);
        let outt = run_and_compare_read(
            "超时淘汰",
            vec![expired, fresh],
            "wxid_x",
            ReadData {
                count: 0,
                messages: Vec::new(),
                target: String::new(),
                wxid: String::new(),
            },
        );
        assert_eq!(outt.len(), 1);
        assert!(outt[0].pending_self && outt[0].message.text == "新鲜待落盘");

        // 显式分支 5：同一 (id, db) 多次插入后写覆盖（按插入顺序确定性覆盖），按 id+db 命中最后一次决策。
        let d1 = make_dec("overwrite-1");
        let d2 = make_dec("overwrite-2");
        let b_old1 = make_bubble(
            55,
            "msg0.db",
            "旧1",
            now - 300,
            Side::Other,
            false,
            Some(d1),
        );
        let b_old2 = make_bubble(
            55,
            "msg0.db",
            "旧2",
            now - 200,
            Side::Other,
            false,
            Some(d2.clone()),
        );
        let m55 = MessageItem {
            id: 55,
            db: "msg0.db".into(),
            text: "新55".into(),
            time: now - 20,
            ..Default::default()
        };
        let out5 = run_and_compare_read(
            "同键覆盖",
            vec![b_old1, b_old2],
            "wxid_x",
            ReadData {
                count: 1,
                messages: vec![m55],
                ..Default::default()
            },
        );
        assert_eq!(out5[0].decision, Some(d2));
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_find_target_bubble_400_bubbles_100k_calls() {
        let mut bubbles = Vec::with_capacity(400);
        for i in 0..400i64 {
            let side = if i % 5 == 0 { Side::Mine } else { Side::Other };
            bubbles.push(make_bubble(
                10_000 + i,
                if i % 2 == 0 { "msg0.db" } else { "msg1.db" },
                &format!("消息内容 {i}"),
                1_731_200_000 + i * 200,
                side,
                false,
                None,
            ));
        }
        let mut st = AppState::default();
        st.bubbles.extend(bubbles);
        // 选中一个不存在的 local_id 迫使每次 rposition 扫满 400 个气泡。
        let dec = DecisionEvent {
            local_id: Some("888888".to_owned()),
            db: Some("msg0.db".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            st.find_target_bubble(&dec),
            ref_find_target_bubble(&st, &dec)
        );

        for _ in 0..2_000 {
            black_box(ref_find_target_bubble(black_box(&st), black_box(&dec)));
            black_box(st.find_target_bubble(black_box(&dec)));
        }

        let iters = 100_000u32;
        let t_old = Instant::now();
        let mut sink_old = 0usize;
        for _ in 0..iters {
            if let Some(i) = ref_find_target_bubble(black_box(&st), black_box(&dec)) {
                sink_old += i;
            }
        }
        let old_dt = t_old.elapsed();

        let t_new = Instant::now();
        let mut sink_new = 0usize;
        for _ in 0..iters {
            if let Some(i) = st.find_target_bubble(black_box(&dec)) {
                sink_new += i;
            }
        }
        let new_dt = t_new.elapsed();

        assert_eq!(sink_old, sink_new);
        black_box((sink_old, sink_new));
        eprintln!(
            "find_target_bubble (400 气泡 × {iters} 次调用): 旧逐泡 to_string {} ms, 新预解析 lid_num {} ms",
            old_dt.as_secs_f64() * 1e3,
            new_dt.as_secs_f64() * 1e3
        );
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_apply_read_response_200_bubbles_60_decisions() {
        let now = crate::fmt::now_unix();
        let mut base_bubbles = Vec::with_capacity(200);
        for i in 0..200i64 {
            let decision = if i < 60 {
                Some(make_dec(&format!("bench-{i}")))
            } else {
                None
            };
            let pending = i >= 60 && i % 10 == 0;
            base_bubbles.push(make_bubble(
                i + 1,
                "msg0.db",
                &format!("基准消息文本 {}", i % 35),
                now - 900 + i * 20,
                if i % 3 == 0 { Side::Mine } else { Side::Other },
                pending,
                decision,
            ));
        }
        let mut messages = Vec::with_capacity(200);
        for i in 0..200i64 {
            messages.push(MessageItem {
                id: i + 1,
                time: now - 880 + i * 20,
                type_id: 1,
                text: format!("基准消息文本 {}", i % 35),
                is_self: i % 3 == 0,
                sender: if i % 3 == 0 {
                    "我".into()
                } else {
                    "对方甲".into()
                },
                db: "msg0.db".into(),
                ..Default::default()
            });
        }
        let r = ReadData {
            target: "基准会话".to_owned(),
            wxid: "wxid_bench".to_owned(),
            count: messages.len() as u32,
            messages,
        };
        let target = "wxid_bench".to_owned();

        let mut s_old = AppState::default();
        let mut s_new = AppState::default();
        s_old.bubbles.clone_from(&base_bubbles);
        s_new.bubbles.clone_from(&base_bubbles);

        // 预热 100 次。
        for _ in 0..100 {
            s_old.bubbles = base_bubbles.clone();
            s_new.bubbles = base_bubbles.clone();
            ref_apply_read_response(&mut s_old, target.clone(), r.clone());
            s_new.apply_read_response(target.clone(), r.clone());
        }
        assert_eq!(s_old.bubbles, s_new.bubbles);

        let mut old_total = Duration::ZERO;
        let mut new_total = Duration::ZERO;
        for round in 0..2 {
            for _ in 0..1_500 {
                s_old.bubbles = base_bubbles.clone();
                let r_call = r.clone();
                let target_call = target.clone();
                let t0 = Instant::now();
                ref_apply_read_response(
                    black_box(&mut s_old),
                    black_box(target_call),
                    black_box(r_call),
                );
                old_total += t0.elapsed();

                s_new.bubbles = base_bubbles.clone();
                let r_call2 = r.clone();
                let target_call2 = target.clone();
                let t1 = Instant::now();
                s_new.apply_read_response(black_box(target_call2), black_box(r_call2));
                new_total += t1.elapsed();
            }
            eprintln!(
                "apply_read_response (200 气泡/60 带 decision, round {round} 累计): 旧 {} ms, 新 {} ms",
                old_total.as_secs_f64() * 1e3,
                new_total.as_secs_f64() * 1e3
            );
        }
        assert_eq!(s_old.bubbles, s_new.bubbles);
        eprintln!(
            "apply_read_response 合计 3,000 次: 旧 {} ms, 新 {} ms",
            old_total.as_secs_f64() * 1e3,
            new_total.as_secs_f64() * 1e3
        );
    }
}
