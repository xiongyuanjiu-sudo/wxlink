use serde::{Deserialize, Serialize};

/// 一条被监控到的消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedMessage {
    /// 所属库（如 `message_3.db`）。
    ///
    /// # 为什么必须有
    ///
    /// 同一个会话的表在 `message_0..3.db` 里**同时存在**，
    /// 而 `local_id` 是**每个库各自从 1 开始**的。
    /// 只有 (db, table, local_id) 三元组才能全局唯一标识一条消息。
    ///
    /// 自动回复必须靠它去重 —— 否则同一条消息会被回两次，
    /// 或者进程重启后把历史消息又回一遍。
    pub db: String,
    pub table: String,
    pub local_id: String,
    pub sender_id: String,
    /// 是否本机发送。
    ///
    /// 判据：**该分库** `Name2Id` 解析出的 username == 本机 wxid。
    /// **不是** `sender_id == "1"` —— 那条规则只在 message_3.db 恰好成立，
    /// message_2.db 里 1 是群、"我"是 2。
    ///
    /// # 这个字段错了会怎样
    ///
    /// bot 的「别回复自己」就靠它（`runtime.rs::handle`）。
    /// 判错 = bot 把自己的回复当成新消息再回一遍 = 死循环。
    /// 所以它必须有单测守着（见本模块 `tests`）。
    pub is_self: bool,
    pub local_type: i64,
    pub create_time: i64,
    pub kind: String,
    pub text: String,
    /// 群消息的真实发送者 wxid（从内容前缀剥出来的）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_sender: Option<String>,
    /// 发送者昵称。
    ///
    /// 两个来源，按优先级：
    /// 1. 群消息：`fill_sender_names` 把 `group_sender` 换成联系人昵称
    /// 2. 单聊：`fetch_new_batch` 里 `LEFT JOIN Name2Id` 直接带回的 username
    ///
    /// 查不到就是 `None`（老库没有 `Name2Id` 时会这样），
    /// **不要**塞空串冒充 —— 上层靠 `is_none` 决定要不要回退显示 `sender_id`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// 从 `source` XML `<atuserlist>` 提取的被 @ 用户 wxid 列表（含 `notify@all`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub at_users: Vec<String>,
    /// 本机账号 wxid（用于判定群消息是否 `@我`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_wxid: Option<String>,
    /// 发送者原始 wxid（群前缀 wxid 或分库 Name2Id username）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_wxid: Option<String>,
    /// 被引用消息的发送者 wxid（优先 `<chatusr>`/`<fromusr>`）或展示名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_sender: Option<String>,
    /// 被引用消息的内容摘要（仅 `kind == "quote"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_text: Option<String>,
    /// 服务端消息编号（`message_*.db` 的 `server_id`，用于撤回提示精确反查）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    /// 撤回提示指向的原消息 `server_id`（来自 `revokemsg` XML 的 `newmsgid` / `oldmsgid`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke_target_id: Option<String>,
}

impl WatchedMessage {
    /// 单会话回放。快照没有可靠的 @ 列表与引用发送者，不能从文本猜测。
    pub fn from_row(table: String, row: crate::MessageRow) -> Self {
        let name = if row.sender_display.is_empty() {
            row.sender_name
        } else {
            row.sender_display
        };
        Self {
            db: row.db,
            table,
            local_id: row.local_id,
            sender_id: row.sender_id,
            is_self: row.is_self,
            local_type: row.local_type,
            create_time: row.create_time,
            kind: row.kind,
            text: row.text,
            group_sender: row.group_sender,
            sender_name: (!name.is_empty()).then_some(name),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: (!row.sender_wxid.is_empty()).then_some(row.sender_wxid),
            quote_sender: None,
            quote_text: row.quote_text,
            server_id: None,
            revoke_target_id: None,
        }
    }

    /// 该条群消息是否提及了本机账号（`@我` 或 `@所有人`）。
    pub fn mentions_me(&self) -> bool {
        if self.at_users.iter().any(|u| u == "notify@all") {
            return true;
        }
        let Some(me) = self.own_wxid.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        self.at_users.iter().any(|u| u == me)
    }

    /// 该条消息是否引用了我发过的消息（仅当提取到了引用发送者且等于本机 wxid）。
    pub fn quotes_me(&self) -> bool {
        let Some(me) = self.own_wxid.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        self.quote_sender.as_deref().is_some_and(|u| u == me)
    }

    /// 消息文本是否直接点名呼唤了 bot 名字（忽略 `[引用 xx]` 头部里的昵称误匹配）。
    pub fn mentions_name(&self, names: &[&str]) -> bool {
        let body = if self.kind == "quote" {
            self.text
                .strip_prefix("[引用")
                .and_then(|rest| rest.split_once(']').map(|(_, tail)| tail.trim()))
                .unwrap_or(self.text.as_str())
        } else {
            self.text.as_str()
        };
        names
            .iter()
            .filter(|n| !n.is_empty())
            .any(|n| body.contains(n))
    }
}
