//! 面向「一批新触发消息」的纯函数上下文构建器。
//!
//! # 为什么要有这个模块（修掉旧 `context::prepare` 的四个已审计根因）
//!
//! 1. **追问失忆**：旧路径会把历史末尾连续的 `is_self`（bot 上一轮刚发的回复）弹掉，
//!    对方紧接着追问「刚才那个呢」时模型看不到自己刚说过什么。这里**绝不弹末尾 `is_self`**。
//! 2. **时间线倒置**：队列积压时，比本批更晚入库的消息若留在背景里排在前面，会把未来的话
//!    放到「现在」之前。这里按本批末尾 `(time, local_id_num)` 截断背景，只把真正更早的留下。
//! 3. **发言人身份漂移**：用昵称兜底当 ID 会把同一个人拆成 `#1/#2`，或把不同人并成一个。
//!    这里消歧**只看非空 `speaker.wxid`**，且编号在「背景 + 本轮」全请求范围内统一计算一次。
//! 4. **预算失真 / 铁律被截**：旧实现按裸正文估预算，拼上引用、间隔提示、折叠提示后实际超标；
//!    紧预算时直接 `clip` system 头部保留、尾部砍掉，把【格式】与聚焦铁律截没。
//!    这里按**最终拼装出的 `messages` 字符串**量预算收口，且永不 `clip` system 字符串。
//!
//! # 前缀缓存友好分层
//!
//! - `system` 只放稳定内容：`persona` + 固定【格式】+ 固定【怎么用上面的对话】。
//!   不放时间、心情、记忆、群名、成员名单 —— 这些每轮都可能变的东西全部放本轮 `user` 的状态块。
//! - 背景历史放在中间的 `user`/`assistant` 消息里（连续同角色合并，首条背景非 `user` 的去掉）。
//! - 最后一条 `user` **独立成条、永不与背景合并**，内含可省略的【本轮参考状态】和永远存在的【本轮新消息】。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};
use wxlink_ai::llm::ChatMessage;

use crate::context::{
    estimate_tokens, is_readable, ANONYMOUS, LEGACY_IDENTITIES, MAX_CONTEXT_TOKENS,
};

/// system 里格式铁律块的标志（测试与外部预览断言用）。
pub const FORMAT_RULES_MARKER: &str = "【格式】";
/// system 里聚焦铁律块的标志（测试与外部预览断言用）。
pub const FOCUS_RULES_MARKER: &str = "【怎么用上面的对话】";
/// 本轮批次在末尾独立 `user` 消息里的块标题（永远保留）。
pub const BATCH_MARKER: &str = "【本轮新消息】";
/// 本轮参考状态块标题（全空或紧预算兜底时可整块省略）。
pub const STATE_BLOCK_MARKER: &str = "【本轮参考状态】";

/// 每条消息的固定 token 开销（role 标记与协议分隔符），与 `context` 口径保持一致。
const MSG_OVERHEAD: usize = 6;
/// `from_row` 存入 `quote` 摘要时的最大字符数（渲染时还会再收到 50 字）。
const QUOTE_STORE_CHARS: usize = 120;
/// 渲染历史/本轮行内引用摘要时的最大字符数。
const QUOTE_RENDER_CHARS: usize = 50;
/// 压缩档单条正文硬字符上限（即使调用方把 `max_message_chars` 调大也不超过它）。
const COMPRESSED_HARD_CHARS: usize = 320;
/// 选择 system 时给本轮最小壳预留的固定 token 余量。
///
/// 用固定常数而不是按当批条数估算，是为了让 `system` 的字节只依赖
/// `persona` 与预算参数，绝不随 `batch` 条数抖动 —— 否则边缘人设会在两轮间来回切换 system。
const MIN_BATCH_RESERVE_TOKENS: usize = 80;

/// 固定格式铁律：沿用 `context.rs` 实测有效的措辞（防止模型模仿「发言人：」标签给自己加前缀）。
const FORMAT_RULES: &str = "【格式】每条消息开头的「名字：」是别人的发言人标签，不是消息内容。\n\
     你回复时直接说话，绝对不要给自己加任何名字前缀——不要写「我：」，也不要写你的名字，只输出要说的那句话本身。";

/// 固定聚焦铁律：明确历史只是背景、【本轮新消息】才是要回应的新内容，并声明媒体提示看不到细节。
/// 精炼控制在 ~350 token 内，确保 `hard = 1000` 的最小预算也能完整放下而不被截断。
const FOCUS_RULES: &str = "【怎么用上面的对话】\n\
     上面的对话是历史背景资料，用来知道大家聊过什么、有什么约定。最末尾一条 user 消息里的【本轮新消息】块才是对方刚发来的新内容（可能包含同一人连发的几条短消息）。你只需要回应【本轮新消息】块里的内容，不要逐条重答历史，也不要翻已聊完的旧话题。\n\
     铁律：\n\
     1. 已聊完、已回答过的话题一个字都不要再提，不解释、不总结、不追问历史。\n\
     2. 新消息若只是几个字或一个表情，就用同样简短的方式接一句，别展开。\n\
     3. 历史里的信息该用时自然用上，但不是把旧话题重新翻出来说。\n\
     4. 历史里出现的「（发了一张图片）」等媒体提示只代表对方发过这类内容，你看不到具体内容，不要编造其中细节。";

/// 本机账号稳定标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AccountId(pub String);

impl AccountId {
    /// 用稳定字符串 ID 构造。
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 会话（私聊对端或群）稳定标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConversationId(pub String);

impl ConversationId {
    /// 用稳定字符串 ID 构造。
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 消息全局身份：`(db, table, local_id)` 三元组。
///
/// 微信分片的 `local_id` 只在单个分库/表内唯一，跨库比较 `local_id` 数字会误杀不同消息。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MessageKey {
    pub db: String,
    pub table: String,
    pub local_id: String,
}

impl MessageKey {
    /// 用 `(db, table, local_id)` 三元组构造。
    pub fn new(
        db: impl Into<String>,
        table: impl Into<String>,
        local_id: impl Into<String>,
    ) -> Self {
        Self {
            db: db.into(),
            table: table.into(),
            local_id: local_id.into(),
        }
    }

    /// 拼成 `"db|table|local_id"` 字符串（兼容旧 `msg_key` 展示/去重场景）。
    pub fn as_key_string(&self) -> String {
        format!("{}|{}|{}", self.db, self.table, self.local_id)
    }

    /// `local_id` 的数值形式，非数字或解析失败时为 0（只用于同秒内的次序比较）。
    fn local_num(&self) -> i64 {
        self.local_id.trim().parse::<i64>().unwrap_or(0)
    }
}

impl fmt::Display for MessageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}|{}", self.db, self.table, self.local_id)
    }
}

/// 发言人：`wxid` 只放稳定 wxid / 原始 ID（绝不拿昵称冒充），显示名放 `display_name`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Speaker {
    pub wxid: Option<String>,
    pub display_name: String,
}

impl Speaker {
    /// 构造发言人；`wxid` 传稳定原始 ID（无则 `None`），不要传昵称。
    pub fn new(wxid: Option<String>, display_name: impl Into<String>) -> Self {
        Self {
            wxid,
            display_name: display_name.into(),
        }
    }
}

/// 一条可供上下文构建的候选消息（背景或本轮批次项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextItem {
    pub key: MessageKey,
    pub speaker: Speaker,
    pub is_self: bool,
    /// 已清理乱码/媒体提示后的可读正文（或自然语意提示）。
    pub text: String,
    /// Unix 秒；0 表示未知。
    pub time: i64,
    pub mentioned_me: bool,
    /// 被引用原文摘要。
    pub quote: Option<String>,
}

impl ContextItem {
    /// 直接构造一条候选消息（适合从 `WatchedMessage` 等非 `MessageRow` 来源接入）。
    pub fn new(
        key: MessageKey,
        speaker: Speaker,
        is_self: bool,
        text: impl Into<String>,
        time: i64,
    ) -> Self {
        Self {
            key,
            speaker,
            is_self,
            text: text.into(),
            time,
            mentioned_me: false,
            quote: None,
        }
    }

    /// 设置被引用原文摘要（链式辅助，与 `context::Turn` 习惯一致）。
    pub fn with_quote(mut self, quote: impl Into<String>) -> Self {
        self.quote = Some(quote.into());
        self
    }

    /// 设置是否 @ 了本机/助手。
    pub fn with_mentioned_me(mut self, mentioned_me: bool) -> Self {
        self.mentioned_me = mentioned_me;
        self
    }

    /// 从数据库行构造候选消息。
    ///
    /// 已核实 `wxlink-message/src/row.rs` 的 `MessageRow` **没有 `table` 字段**，所以表名由调用方
    /// 通过 `table` 显式传入（分片 `local_id` 离开表名不唯一）。不知道表名时可传 `""` 后自行补 `key.table`，
    /// 或使用两参便捷方法 [`Self::from_message_row`]。
    ///
    /// - 跳过系统消息（`base == 10000`）、空文本与 `is_readable` 不通过的乱码/解压失败占位。
    /// - 媒体方括号占位（如 `[图片 12.3KB]`）转自然语意提示（`（发了一张图片）`），已是自然提示的原样保留。
    /// - `speaker_hint`：调用方补充的发言人提示（可以是稳定 wxid，也可以是昵称兜底）。
    ///   wxid 绝不取昵称：仅当 `row.sender_wxid` 为空且 `speaker_hint` 像 wxid 时才用它，再退到 `group_sender`。
    pub fn from_row(
        row: &wxlink_message::MessageRow,
        table: &str,
        speaker_hint: Option<&str>,
    ) -> Option<Self> {
        if wxlink_message::decode(row.local_type).base == 10000 {
            return None;
        }
        let text = sanitize_media_cue(row.text.trim())?;
        if text.trim().is_empty() || !is_readable(&text) {
            return None;
        }

        let (wxid, display_name) = if row.is_self {
            // 本机 `wxid` 只在本机身份明确时才有意义，这里不拿对端/群 ID 冒充本机 wxid。
            (None, "我".to_string())
        } else {
            let hint = speaker_hint.map(str::trim).filter(|s| !s.is_empty());
            let wxid = non_empty_trimmed(&row.sender_wxid)
                .map(str::to_string)
                .or_else(|| hint.filter(|h| is_wxid_like(h)).map(str::to_string))
                .or_else(|| {
                    row.group_sender
                        .as_deref()
                        .and_then(non_empty_trimmed)
                        .map(str::to_string)
                });
            let display_name = if !row.sender_display.trim().is_empty()
                && !looks_machine_label(&row.sender_display)
            {
                row.sender_display.trim().to_string()
            } else if let Some(h) = hint.filter(|h| !looks_machine_label(h)) {
                h.to_string()
            } else {
                ANONYMOUS.to_string()
            };
            (wxid, display_name)
        };

        let quote = row
            .quote_text
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| clip_chars(&one_line(q), QUOTE_STORE_CHARS));

        Some(Self {
            key: MessageKey::new(row.db.clone(), table.trim(), row.local_id.trim()),
            speaker: Speaker { wxid, display_name },
            is_self: row.is_self,
            text,
            time: row.create_time,
            // `MessageRow` 不带 at_users 列表，调用方有 at 信息时用 `with_mentioned_me` 补上。
            mentioned_me: false,
            quote,
        })
    }

    /// 两参便捷构造：`table` 留空，由调用方随后填 `item.key.table`。
    pub fn from_message_row(
        row: &wxlink_message::MessageRow,
        speaker_hint: Option<&str>,
    ) -> Option<Self> {
        Self::from_row(row, "", speaker_hint)
    }

    /// 排序/截断位置：`(time, local_id_num)`。
    fn sort_pos(&self) -> (i64, i64) {
        (self.time, self.key.local_num())
    }

    /// 稳定排序分桶键：`time <= 0`（未知时间）统一放最前且保持原相对顺序。
    fn sort_bucket(&self) -> (u8, i64, i64) {
        if self.time > 0 {
            (1, self.time, self.key.local_num())
        } else {
            (0, 0, 0)
        }
    }
}

/// 一批触发消息的可选拥有型容器（方便入队侧收集后通过 `as_slice()` 传给 `ContextRequest::batch`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnBatch {
    /// 批内消息（按时间正序）。
    pub items: Vec<ContextItem>,
}

impl TurnBatch {
    /// 新建空批次。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一条触发消息。
    pub fn push(&mut self, item: ContextItem) {
        self.items.push(item);
    }

    /// 作为切片视图供 `ContextRequest::batch` 直接使用。
    pub fn as_slice(&self) -> &[ContextItem] {
        &self.items
    }

    /// 批次是否为空。
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 批内消息条数。
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

impl From<Vec<ContextItem>> for TurnBatch {
    fn from(items: Vec<ContextItem>) -> Self {
        Self { items }
    }
}

/// 记忆/心情状态输入（避免上下文模块反向依赖心情模块内部结构）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StateBlockInput {
    pub mood: String,
    pub memories: Vec<String>,
    pub intimacy: String,
    pub nickname: String,
}

impl StateBlockInput {
    /// 四个状态字段是否全为空（记忆全为空白串也算空）。
    pub fn is_empty(&self) -> bool {
        self.mood.trim().is_empty()
            && self.memories.iter().all(|m| m.trim().is_empty())
            && self.intimacy.trim().is_empty()
            && self.nickname.trim().is_empty()
    }
}

impl From<&crate::context::StateBlock> for StateBlockInput {
    fn from(st: &crate::context::StateBlock) -> Self {
        Self {
            mood: st.mood.clone(),
            memories: st.memories.clone(),
            intimacy: st.intimacy.clone(),
            nickname: st.nickname.clone(),
        }
    }
}

impl From<crate::context::StateBlock> for StateBlockInput {
    fn from(st: crate::context::StateBlock) -> Self {
        Self {
            mood: st.mood,
            memories: st.memories,
            intimacy: st.intimacy,
            nickname: st.nickname,
        }
    }
}

/// 构建器配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderConfig {
    /// 上下文硬上限，实际夹到 `1_000..=MAX_CONTEXT_TOKENS`。
    pub max_tokens: usize,
    /// 模型生成 `max_tokens`，用来在硬预算内部划分输出预留（不再写死 2000）。
    pub max_output_tokens: u32,
    /// 最近这么多条历史优先保原文（受预算约束）。
    pub recent_full: usize,
    /// 更老历史压缩时的单条字符上限（同时不超过 320）。
    pub max_message_chars: usize,
    /// 单条正文绝对字符上限。
    pub max_single_chars: usize,
    /// 非空时把 `is_self` 历史里的旧名替换为它；空串关闭旧名替换（仍剥 `我：`）。
    pub identity_name: String,
    /// `Some(>0)` 时注入本地当前时间与消息间隔提示；`None` 不加时间（方便确定性测试）。
    pub now_unix: Option<i64>,
}

impl Default for BuilderConfig {
    fn default() -> Self {
        Self {
            max_tokens: MAX_CONTEXT_TOKENS,
            max_output_tokens: wxlink_common::defaults::DEFAULT_LLM_MAX_TOKENS,
            recent_full: 8,
            max_message_chars: 320,
            max_single_chars: 4_000,
            identity_name: crate::persona::NAME.to_string(),
            now_unix: None,
        }
    }
}

/// 一次上下文构建请求（所有输入显式传入，不读数据库/全局心情/不调模型）。
#[derive(Debug, Clone)]
pub struct ContextRequest<'a> {
    /// 已组合好的完整人设正文（稳定部分）。
    pub persona: &'a str,
    /// 是否群聊（决定会话说明、发言人前缀与当前说话人行）。
    pub is_group: bool,
    /// 群名（空则退化为「未知名群」）。
    pub group_title: &'a str,
    /// 私聊对端展示名。
    pub peer_title: &'a str,
    /// 候选历史（可含本轮/未来消息，builder 自己过滤）。
    pub history: &'a [ContextItem],
    /// 本轮触发消息批次（调用方保证非空且时间正序；为空时按 1 条空批兜底不 panic）。
    pub batch: &'a [ContextItem],
    pub state: Option<&'a StateBlockInput>,
    pub cfg: &'a BuilderConfig,
}

/// 构建统计。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextPlanStats {
    /// 最终 `messages` 的实际估算 token 总和（含每条 `MSG_OVERHEAD`，且 `<= budget - output_reserve`）。
    pub tokens: usize,
    /// 生效硬上限 `hard`（已夹到 `1_000..=MAX_CONTEXT_TOKENS`）。
    pub budget: usize,
    /// 为模型输出预留的 token（在 `budget` 内部划分，已夹到 `<= budget / 3`）。
    pub output_reserve: usize,
    /// 有效候选背景历史条数（已剔除本批、重复、更晚消息以及开头的 assistant 背景）。
    pub history_total: usize,
    /// 最终带入且属于最近原文档的背景条数。
    pub history_full: usize,
    /// 最终带入且属于更早压缩档的背景条数。
    pub history_compressed: usize,
    /// 没带进背景的历史条数（`history_total - history_full - history_compressed`）。
    pub history_folded: usize,
    /// 最终带入的背景中正文因字符上限被截短的条数。
    pub history_truncated: usize,
    /// 因预算被省掉的记忆条数。
    pub memories_trimmed: usize,
    /// 人设过大（连最小本轮壳都放不下）未放入 system；此时 system 只含完整铁律块，绝不截断铁律。
    pub persona_overflow: bool,
}

impl ContextPlanStats {
    /// `tokens` 占 `budget` 的整数百分比（`budget == 0` 时为 0）。
    pub fn percent(&self) -> u32 {
        if self.budget == 0 {
            return 0;
        }
        ((self.tokens as u128 * 100) / self.budget as u128) as u32
    }

    /// 是否发生了任一压缩/折叠/裁剪/人设省略降级。
    pub fn compressed(&self) -> bool {
        self.history_compressed > 0
            || self.history_folded > 0
            || self.history_truncated > 0
            || self.memories_trimmed > 0
            || self.persona_overflow
    }
}

/// 一次构建的完整输出。
#[derive(Debug, Clone)]
pub struct ContextPlan {
    /// 可直接发给 LLM 的消息序列：`[system, ...背景, user(本轮)]`。
    pub messages: Vec<ChatMessage>,
    /// 与 `messages[0].content` 完全一致（方便界面预览，不用去解 messages）。
    pub system_prompt: String,
    /// 本批合并正文（清洗后、未按 `max_single_chars` 截断的原文 trim，多条用 `\n` 连接），供规则匹配。
    pub current_text: String,
    /// 本批每条未截断原文列表（精确规则匹配按原文，不受模型侧预算截短影响）。
    pub trigger_texts: Vec<String>,
    /// 实际带上的背景历史 `db|table|local_id` 字符串（时间正序、无重复、不含本批）。
    pub included_keys: Vec<String>,
    /// token 预算与压缩降级统计。
    pub stats: ContextPlanStats,
}

// ---------------------------------------------------------------------------
// 过渡期自有清洗实现，后续收敛旧 context 时统一
// （`context.rs` 的 strip_self_prefix / scrub_legacy_identity / sanitize_context_text 是私有 fn，
//  这里不跨模块调用、也不改旧模块可见性，只复用公开的 estimate_tokens / LEGACY_IDENTITIES / ANONYMOUS / is_readable。）
// ---------------------------------------------------------------------------

fn non_empty_trimmed(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// 只用于显示名过滤的机器串判据（不调 `context::looks_like_wxid`，避免外部版本差异）。
fn looks_machine_label(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || t.starts_with("wxid_")
        || t.starts_with("gh_")
        || t.contains("@chatroom")
        || t.contains("@openim")
        || t.starts_with("id=")
}

/// 判断字符串是否像稳定 wxid / 微信原始 ID（用于 `speaker_hint` 能否进 `wxid` 字段）。
fn is_wxid_like(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("wxid_")
        || t.starts_with("gh_")
        || t.ends_with("@chatroom")
        || t.ends_with("@openim")
        || t == "filehelper"
        || t == "weixin"
}

/// 逐行循环剥行首 `我：` / `我:`，不动句中的「我：」（与 `context.rs` 实测口径一致）。
fn strip_self_prefix_local(text: &str) -> String {
    text.lines()
        .map(|line| {
            let mut s = line.trim_start();
            while let Some(rest) = s.strip_prefix("我：").or_else(|| s.strip_prefix("我:")) {
                s = rest.trim_start();
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把旧名字替换为当前名字。调用方必须保证只传 `is_self` 文本进来。
fn scrub_legacy_identity_local(text: &str, current_name: &str) -> String {
    let mut out = text.to_string();
    for old in LEGACY_IDENTITIES {
        if out.contains(old) {
            out = out.replace(old, current_name);
        }
    }
    out
}

fn clean_self_text(text: &str, identity_name: &str) -> String {
    let scrubbed = if identity_name.is_empty() {
        text.to_string()
    } else {
        scrub_legacy_identity_local(text, identity_name)
    };
    strip_self_prefix_local(&scrubbed)
}

/// 把解析层合成的 `[图片 ...]` 等媒体方括号占位转成自然语意提示；无法恢复的坏占位返回 `None`。
///
/// 已经是自然语意的「（发了一张图片）」不以 `[` 开头，原样返回，不会重复包一层。
fn sanitize_media_cue(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.contains("zstd 解压失败")
        || t.ends_with("XML 解析失败]")
        || (t.starts_with('[') && t.ends_with(" 字节]"))
    {
        return None;
    }

    const CUES: &[(&str, &str)] = &[
        ("图片", "（发了一张图片）"),
        ("动画表情", "（发了一个动画表情）"),
        ("语音", "（发了一段语音）"),
        ("视频号", "（分享了一个视频号内容）"),
        ("视频", "（发了一个视频）"),
        ("文件", "（发了一个文件）"),
        ("位置", "（发了一个位置）"),
        ("微信红包", "（发了一个红包）"),
        ("名片", "（分享了一张名片）"),
        ("聊天记录", "（转发了聊天记录）"),
        ("拍一拍", "（拍了拍你）"),
        ("通话", "（发起了一次通话）"),
        ("转账", "（发了一笔转账）"),
        ("小程序", "（分享了一个小程序）"),
        ("链接", "（分享了一个链接）"),
        ("音乐", "（分享了一首音乐）"),
        ("邮件", "（发了一封邮件）"),
        ("应用消息", "（分享了一条应用消息）"),
    ];

    if let Some(body) = t.strip_prefix('[') {
        for (tag, cue) in CUES {
            if let Some(after) = body.strip_prefix(tag) {
                if after == "]" || after.starts_with(']') || after.starts_with(' ') {
                    return Some((*cue).to_string());
                }
            }
        }
        if let Some(after_quote_hdr) = body.strip_prefix("引用") {
            if let Some((who, tail)) = after_quote_hdr.split_once(']') {
                let who = who.trim();
                let title = tail.trim();
                let formatted = match (who.is_empty(), title.is_empty()) {
                    (true, true) => "（引用了一条消息）".to_string(),
                    (true, false) => format!("（引用消息：{title}）"),
                    (false, true) => format!("（引用了{who}的消息）"),
                    (false, false) => format!("（引用了{who}的话）{title}"),
                };
                return Some(formatted);
            }
        }
    }

    Some(t.to_string())
}

/// 按字符截断（不按字节，避免切出半个 UTF-8 字）。
/// 把 `s` 按 `max_chars` 裁剪后写入复用的 `out` 缓冲（先 clear），返回是否截断。
///
/// `truncated` 等价于旧版 `body.chars().count() < s.chars().count()`（含 `max_chars == 0` 边界）。
fn clip_chars_into(out: &mut String, s: &str, max_chars: usize) -> bool {
    out.clear();
    if max_chars == 0 {
        return s.chars().next().is_some();
    }
    match s.char_indices().nth(max_chars) {
        None => {
            out.push_str(s);
            false
        }
        Some(_) => {
            let end_pos = if max_chars == 1 {
                0
            } else {
                s.char_indices()
                    .nth(max_chars - 1)
                    .map(|(i, c)| i + c.len_utf8())
                    .unwrap_or(0)
            };
            out.push_str(&s[..end_pos]);
            out.push('…');
            true
        }
    }
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// 发言人消歧（只按真实 wxid，全请求统一一次映射）
// ---------------------------------------------------------------------------

type WxidIndexMap = HashMap<String, usize>;

struct LabelMaps {
    /// `base_label -> (wxid -> 1-based 编号)`，仅记录对应了 >=2 个不同 wxid 的非匿名名字。
    numbered: HashMap<String, WxidIndexMap>,
    /// 匿名 wxid -> 0-based 序号（按首次出现顺序）。
    anon_order: WxidIndexMap,
    use_anon_labels: bool,
    private_show_prefix: bool,
}

fn base_display_name(raw: &str) -> &str {
    match non_empty_trimmed(raw) {
        Some(t) if !looks_machine_label(t) => t,
        _ => ANONYMOUS,
    }
}

fn norm_wxid(wxid: &Option<String>) -> Option<&str> {
    wxid.as_deref().and_then(non_empty_trimmed)
}

/// 匿名群友序号转标签：0..26 -> `群友A..群友Z`，之后 `群友A2..` 循环加后缀，永不碰撞也永不 panic。
fn group_friend_label(index: usize) -> String {
    let cycle = index / 26;
    let letter = char::from(b'A' + (index % 26) as u8);
    if cycle == 0 {
        format!("群友{letter}")
    } else {
        let suffix = cycle + 1;
        format!("群友{letter}{suffix}")
    }
}

impl LabelMaps {
    fn build<'a>(
        is_group: bool,
        bg: impl Iterator<Item = &'a ContextItem>,
        batch: impl Iterator<Item = &'a ContextItem>,
    ) -> Self {
        // 临时索引借用原文 &str，只有最终写入编号表时才转一次 String。
        let mut name_wxids: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        let mut anon_wxids: Vec<&'a str> = Vec::new();
        // 私聊只判不同身份是否多于 1 个：满 2 个即停止收集；tag 区分 wxid 与昵称，保持与原 w:/n: 前缀等价。
        let mut distinct_ids: HashSet<(u8, &'a str)> = HashSet::new();

        for it in bg.chain(batch) {
            if it.is_self {
                continue;
            }
            let base = base_display_name(&it.speaker.display_name);
            let wx = norm_wxid(&it.speaker.wxid);
            if !is_group && distinct_ids.len() < 2 {
                let id_key = match wx {
                    Some(w) => (1u8, w),
                    None => (0u8, base),
                };
                distinct_ids.insert(id_key);
            }
            if let Some(w) = wx {
                if base == ANONYMOUS {
                    if !anon_wxids.contains(&w) {
                        anon_wxids.push(w);
                    }
                } else {
                    let list = name_wxids.entry(base).or_default();
                    if !list.contains(&w) {
                        list.push(w);
                    }
                }
            }
        }

        let mut numbered = HashMap::new();
        for (name, wxids) in name_wxids {
            if wxids.len() >= 2 {
                let map: WxidIndexMap = wxids
                    .into_iter()
                    .enumerate()
                    .map(|(i, w)| (w.to_string(), i + 1))
                    .collect();
                numbered.insert(name.to_string(), map);
            }
        }

        let use_anon_labels = is_group && anon_wxids.len() >= 2;
        let anon_order: WxidIndexMap = anon_wxids
            .into_iter()
            .enumerate()
            .map(|(i, w)| (w.to_string(), i))
            .collect();

        Self {
            numbered,
            anon_order,
            use_anon_labels,
            private_show_prefix: !is_group && distinct_ids.len() > 1,
        }
    }

    fn label_for<'b>(&self, item: &'b ContextItem) -> Cow<'b, str> {
        if item.is_self {
            return Cow::Borrowed("我");
        }
        let base = base_display_name(&item.speaker.display_name);
        let wx = norm_wxid(&item.speaker.wxid);
        if base != ANONYMOUS {
            if let Some(n) = wx.and_then(|w| self.numbered.get(base).and_then(|m| m.get(w))) {
                return Cow::Owned(format!("{base}#{n}"));
            }
            return Cow::Borrowed(base);
        }
        if self.use_anon_labels {
            if let Some(idx) = wx.and_then(|w| self.anon_order.get(w)) {
                return Cow::Owned(group_friend_label(*idx));
            }
        }
        Cow::Borrowed(ANONYMOUS)
    }
}

// ---------------------------------------------------------------------------
// 纯渲染与预算装填
// ---------------------------------------------------------------------------

fn total_tokens(msgs: &[ChatMessage]) -> usize {
    msgs.iter()
        .map(|m| MSG_OVERHEAD + estimate_tokens(&m.content))
        .sum()
}

fn time_gap_cue(prev_time: i64, cur_time: i64) -> Option<String> {
    if prev_time <= 0 || cur_time <= prev_time {
        return None;
    }
    let gap = cur_time - prev_time;
    if gap < 1_800 {
        None
    } else if gap < 3_600 {
        Some(format!("[隔了{}分钟]", gap / 60))
    } else if gap < 86_400 {
        Some(format!("[隔了{}小时]", gap / 3_600))
    } else {
        Some(format!("[隔了{}天]", gap / 86_400))
    }
}

/// 与 `context::estimate_tokens` 同口径的原始 `(cjk, other)` 计数。
///
/// 为什么不能逐行 `estimate_tokens` 再相加：每行各自 `div_ceil(4)` 会在向上取整边界累积误差。
/// 而合法 UTF-8 字符串拼接时码点解码互不影响，`(cjk, other)` 原始计数严格可加，
/// 对合并后的总量只做一次 `div_ceil(4)` 就与整段 `estimate_tokens` 逐位相等。
fn token_counts(s: &str) -> (usize, usize) {
    let b = s.as_bytes();
    let n = b.len();
    let mut cjk = 0usize;
    let mut other = 0usize;
    let mut i = 0usize;
    while i < n {
        let b0 = b[i];
        if b0 < 0x80 {
            other += 1;
            i += 1;
        } else if b0 < 0xE0 {
            if i + 2 > n {
                other += 1;
                break;
            }
            other += 1;
            i += 2;
        } else if b0 < 0xF0 {
            if i + 3 > n {
                other += 1;
                break;
            }
            let cp = (((b0 & 0x0F) as u32) << 12)
                | (((b[i + 1] & 0x3F) as u32) << 6)
                | ((b[i + 2] & 0x3F) as u32);
            if is_cjk_cp(cp) {
                cjk += 1;
            } else {
                other += 1;
            }
            i += 3;
        } else {
            if i + 4 > n {
                other += 1;
                break;
            }
            let cp = (((b0 & 0x07) as u32) << 18)
                | (((b[i + 1] & 0x3F) as u32) << 12)
                | (((b[i + 2] & 0x3F) as u32) << 6)
                | ((b[i + 3] & 0x3F) as u32);
            if is_cjk_cp(cp) {
                cjk += 1;
            } else {
                other += 1;
            }
            i += 4;
        }
    }
    (cjk, other)
}

#[inline]
fn is_cjk_cp(cp: u32) -> bool {
    matches!(cp,
        0x1100..=0x11FF   // 韩文字母
        | 0x2E80..=0x2EFF // 部首
        | 0x3000..=0x303F // 中文标点
        | 0x3040..=0x30FF // 日文假名
        | 0x3400..=0x4DBF // 扩展 A
        | 0x4E00..=0x9FFF // 基本汉字
        | 0xAC00..=0xD7AF // 韩文音节
        | 0xF900..=0xFAFF // 兼容汉字
        | 0xFF00..=0xFFEF // 全角符号
        | 0x20000..=0x2FA1F // 扩展 B~F
    )
}

/// 本地时间标签（只用纯公历换算 + 系统偏移，不碰任何全局可变状态）。
fn format_local_label(ts: i64, offset_secs: i64) -> String {
    let local = ts + offset_secs;
    let day = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let h = rem / 3_600;
    let mi = (rem % 3_600) / 60;
    let (y, m, d) = wxlink_common::time::civil_from_days(day);
    let weekday = match (day + 4).rem_euclid(7) {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        _ => "周六",
    };
    format!("{y:04}-{m:02}-{d:02} {weekday} {h:02}:{mi:02}")
}

fn compose_stable_system(persona: &str) -> String {
    let mut s = persona.trim().to_string();
    if !s.is_empty() {
        s.push_str("\n\n");
    }
    s.push_str(FORMAT_RULES);
    s.push('\n');
    s.push_str(FOCUS_RULES);
    s
}

/// 渲染前准备好的条目：清洗与消歧只算一次，预算循环里不重复算。
struct PreparedItem {
    is_self: bool,
    time: i64,
    quote: Option<String>,
    mentioned_me: bool,
    label: String,
    clean_text: String,
}

struct BatchRenderArgs<'a> {
    batch: &'a [PreparedItem],
    batch_cap: usize,
    memories_kept: usize,
    minimal_batch: bool,
    start_prev_time: i64,
}

struct CandItem {
    /// 在初筛时 `bg_valid` 中的原始下标（唯一标识该条目；只从头部弹出所以天然单调）。
    seq: usize,
    prep: PreparedItem,
    /// 预计算的「发言人前缀 + 引用摘要 + 正文」基础行（gap 提示依赖前一条时间，在循环内即时拼接）。
    /// 预算收口每轮可能调用几十上百次拼装，预计算后循环内只做 `push_str` 不再逐行 `format!`。
    full_base: String,
    /// 「发言人前缀 + 引用摘要 + 正文」基础行的原始 (cjk, other) 计数（构造时算一次）。
    full_base_co: (usize, usize),
    is_full: bool,
    truncated: bool,
}

struct AssembleParams<'a> {
    system_text: &'a str,
    is_group: bool,
    private_show_prefix: bool,
    now_unix: Option<i64>,
    group_title: &'a str,
    peer_title: &'a str,
    state: Option<&'a StateBlockInput>,
    facts: Vec<&'a str>,
    history_total: usize,
}

impl AssembleParams<'_> {
    fn write_core(
        &self,
        out: &mut String,
        item: &PreparedItem,
        body: &str,
        with_quote_and_gap: bool,
    ) {
        self.write_core_parts(
            out,
            &item.label,
            item.is_self,
            item.quote.as_deref(),
            body,
            with_quote_and_gap,
        );
    }

    fn write_core_parts(
        &self,
        out: &mut String,
        label: &str,
        is_self: bool,
        quote: Option<&str>,
        body: &str,
        with_quote_and_gap: bool,
    ) {
        let start = out.len();
        if !(is_self || label.is_empty() || label == ANONYMOUS)
            && (self.is_group || self.private_show_prefix)
        {
            out.push_str(label);
            out.push('：');
        }
        if with_quote_and_gap {
            if let Some(q) = quote.map(str::trim).filter(|q| !q.is_empty()) {
                let short = clip_chars(&one_line(q), QUOTE_RENDER_CHARS);
                out.push_str("（回复前文「");
                out.push_str(&short);
                out.push_str("」）");
            }
        }
        out.push_str(body);
        if out.len() == start {
            out.push('…');
        }
    }

    fn write_full_line(&self, out: &mut String, cand: &CandItem, prev_time: i64) {
        if prev_time > 0 && cand.prep.time > prev_time {
            if let Some(cue) = time_gap_cue(prev_time, cand.prep.time) {
                out.push_str(&cue);
                out.push('\n');
            }
        }
        out.push_str(&cand.full_base);
    }

    fn render_batch_user_into(&self, out: &mut String, bg_len: usize, args: BatchRenderArgs<'_>) {
        let BatchRenderArgs {
            batch,
            batch_cap,
            memories_kept,
            minimal_batch,
            start_prev_time,
        } = args;
        // S 段与 B 段之间无任何额外字节，顺序拼接与原版逐字节一致。
        self.write_state_rows_into(out, batch, bg_len, memories_kept, minimal_batch);
        self.write_batch_marker_items_into(out, batch, batch_cap, minimal_batch, start_prev_time);
    }

    fn write_state_rows_into(
        &self,
        out: &mut String,
        batch: &[PreparedItem],
        bg_len: usize,
        memories_kept: usize,
        minimal_batch: bool,
    ) {
        if !minimal_batch {
            let mut pushed_any = false;
            {
                let mut push_row = |parts: &[&str]| {
                    if !pushed_any {
                        out.push_str(STATE_BLOCK_MARKER);
                        out.push('\n');
                        pushed_any = true;
                    } else {
                        out.push('\n');
                    }
                    for p in parts {
                        out.push_str(p);
                    }
                };

                if let Some(ts) = self.now_unix.filter(|&t| t > 0) {
                    let label = format_local_label(ts, wxlink_common::time::local_offset_secs());
                    push_row(&["- 时间：", &label]);
                }
                if self.is_group {
                    let g = non_empty_trimmed(self.group_title).unwrap_or("未知名群");
                    push_row(&["- 会话：群聊「", g, "」"]);
                } else {
                    let p = non_empty_trimmed(self.peer_title).unwrap_or(ANONYMOUS);
                    push_row(&["- 会话：私聊「", p, "」"]);
                }
                if self.is_group {
                    if let Some(last) = batch.last() {
                        if last.label != ANONYMOUS && !last.label.is_empty() {
                            push_row(&["- 当前说话人：", &last.label]);
                        }
                    }
                }
                if batch.iter().any(|b| b.mentioned_me) {
                    push_row(&["- 提醒：本轮消息中有人 @ 了助手"]);
                }
                if let Some(st) = self.state {
                    let nick = st.nickname.trim();
                    if !nick.is_empty() {
                        push_row(&["- 对方昵称：", nick]);
                    }
                    let intimacy = st.intimacy.trim();
                    if !intimacy.is_empty() {
                        push_row(&["- 关系：", intimacy]);
                    }
                    let mood = st.mood.trim();
                    if !mood.is_empty() {
                        push_row(&["- 心情状态："]);
                        for ml in mood.lines().filter(|l| !l.trim().is_empty()) {
                            push_row(&["  ", ml.trim()]);
                        }
                    }
                }
                if memories_kept > 0 {
                    push_row(&["- 关于对方的记忆："]);
                    for &fact in self.facts.iter().take(memories_kept) {
                        push_row(&["  - ", fact]);
                    }
                }
                let folded = self.history_total.saturating_sub(bg_len);
                if folded > 0 {
                    let folded_s = folded.to_string();
                    push_row(&["注：更早还有 ", &folded_s, " 条历史因长度未带入"]);
                }
            }
            if pushed_any {
                out.push_str("\n\n");
            }
        }
    }

    fn write_batch_marker_items_into(
        &self,
        out: &mut String,
        batch: &[PreparedItem],
        batch_cap: usize,
        minimal_batch: bool,
        start_prev_time: i64,
    ) {
        out.push_str(BATCH_MARKER);
        if !batch.is_empty() {
            out.push('\n');
            let mut prev_time = start_prev_time;
            for (idx, item) in batch.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let body = clip_chars(&item.clean_text, batch_cap);
                if !minimal_batch && prev_time > 0 && item.time > prev_time {
                    if let Some(cue) = time_gap_cue(prev_time, item.time) {
                        out.push_str(&cue);
                        out.push('\n');
                    }
                }
                self.write_core(out, item, &body, !minimal_batch);
                if item.time > 0 {
                    prev_time = item.time;
                }
            }
        }
    }

    fn assemble_messages(
        &self,
        bg: &VecDeque<CandItem>,
        batch: &[PreparedItem],
        batch_cap: usize,
        memories_kept: usize,
        minimal_batch: bool,
    ) -> Vec<ChatMessage> {
        let mut msgs: Vec<ChatMessage> = Vec::with_capacity(bg.len() + 2);
        msgs.push(ChatMessage::system(self.system_text));

        let mut prev_time: i64 = 0;
        for cand in bg.iter() {
            let role: &'static str = if cand.prep.is_self {
                "assistant"
            } else {
                "user"
            };
            let merge_into_last = matches!(msgs.last(), Some(m) if m.role == role);
            if merge_into_last {
                if let Some(last) = msgs.last_mut() {
                    last.content.push('\n');
                    self.write_full_line(&mut last.content, cand, prev_time);
                }
            } else {
                let mut content = String::with_capacity(cand.full_base.len() + 32);
                self.write_full_line(&mut content, cand, prev_time);
                msgs.push(ChatMessage {
                    role: role.to_string(),
                    content,
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    name: None,
                });
            }
            if cand.prep.time > 0 {
                prev_time = cand.prep.time;
            }
        }

        let mut batch_content = String::with_capacity(1024);
        self.render_batch_user_into(
            &mut batch_content,
            bg.len(),
            BatchRenderArgs {
                batch,
                batch_cap,
                memories_kept,
                minimal_batch,
                start_prev_time: prev_time,
            },
        );
        msgs.push(ChatMessage::user(batch_content));
        msgs
    }
}

/// 预算收口循环专用的增量 token 计算器（只活一次 `build` 调用内，只服务同一组 `params`/`batch`）。
///
/// 所有缓存都存原始 `(cjk, other)` 计数而非已取整 token 数，合并后只做一次 `div_ceil(4)`：
///
/// - 单行文本只由 `(cand.seq, 该行生成前的 prev_time)` 决定，用稠密 Vec 下标缓存免 HashMap 哈希；
/// - 状态块 S 只随 `(bg.len(), memories_kept, minimal_batch)` 变，本轮新消息 B 只随
///   `(batch_cap, minimal_batch, prev_time)` 变，收口与二分各自只重算变化的一段。
type CountPair = (usize, usize);
type StatePartKey = (usize, usize, bool);
type BatchPartKey = (usize, bool, i64);

struct BudgetTokenCalc {
    sys_tokens: usize,
    line_co: Vec<Option<(i64, usize, usize)>>,
    state_part_cache: Option<(StatePartKey, CountPair)>,
    batch_part_cache: Option<(BatchPartKey, CountPair)>,
    scratch: String,
}

impl BudgetTokenCalc {
    fn new(system_text: &str, n_bg: usize) -> Self {
        Self {
            sys_tokens: MSG_OVERHEAD + estimate_tokens(system_text),
            line_co: vec![None; n_bg.max(1)],
            state_part_cache: None,
            batch_part_cache: None,
            scratch: String::with_capacity(1024),
        }
    }

    fn compute(
        &mut self,
        params: &AssembleParams<'_>,
        bg: &VecDeque<CandItem>,
        batch: &[PreparedItem],
        batch_cap: usize,
        memories_kept: usize,
        minimal_batch: bool,
    ) -> usize {
        let mut total = self.sys_tokens;
        let mut prev_time: i64 = 0;
        let mut i = 0usize;

        while i < bg.len() {
            let role_self = bg[i].prep.is_self;
            let mut j = i;
            let mut slot_c = 0usize;
            let mut slot_o = 0usize;
            while j < bg.len() && bg[j].prep.is_self == role_self {
                let cand = &bg[j];
                // 行内 gap 提示用的是更新 prev_time 之前的值（与 write_full_line 顺序一致）。
                let cur_pt = prev_time;
                let (lc, lo) = match self.line_co.get(cand.seq).copied().flatten() {
                    Some((pt, lc, lo)) if pt == cur_pt => (lc, lo),
                    _ => {
                        // time_gap_cue 内部已判 prev_time > 0 && cur_time > prev_time，
                        // 与 write_full_line 写 cue + 换行 的条件完全等价，可直接用可加计数免拼行串。
                        let co = match time_gap_cue(cur_pt, cand.prep.time) {
                            Some(cue) => {
                                let cue_co = token_counts(&cue);
                                (
                                    cue_co.0 + cand.full_base_co.0,
                                    cue_co.1 + 1 + cand.full_base_co.1,
                                )
                            }
                            None => cand.full_base_co,
                        };
                        if let Some(slot) = self.line_co.get_mut(cand.seq) {
                            *slot = Some((cur_pt, co.0, co.1));
                        }
                        co
                    }
                };
                if j > i {
                    // 同角色槽内行间 push 一个换行符，计 1 个 other。
                    slot_o += 1;
                }
                slot_c += lc;
                slot_o += lo;
                if cand.prep.time > 0 {
                    prev_time = cand.prep.time;
                }
                j += 1;
            }
            total += MSG_OVERHEAD + slot_c + slot_o.div_ceil(4);
            i = j;
        }

        let s_key = (bg.len(), memories_kept, minimal_batch);
        let (sc, so) = match self.state_part_cache {
            Some((k, co)) if k == s_key => co,
            _ => {
                self.scratch.clear();
                params.write_state_rows_into(
                    &mut self.scratch,
                    batch,
                    bg.len(),
                    memories_kept,
                    minimal_batch,
                );
                let co = token_counts(&self.scratch);
                self.state_part_cache = Some((s_key, co));
                co
            }
        };

        let b_key = (batch_cap, minimal_batch, prev_time);
        let (bc, bo) = match self.batch_part_cache {
            Some((k, co)) if k == b_key => co,
            _ => {
                self.scratch.clear();
                params.write_batch_marker_items_into(
                    &mut self.scratch,
                    batch,
                    batch_cap,
                    minimal_batch,
                    prev_time,
                );
                let co = token_counts(&self.scratch);
                self.batch_part_cache = Some((b_key, co));
                co
            }
        };

        // batch_buf 恰为 S + B 直接拼接，合并 (cjk, other) 后只做一次向上取整。
        total += MSG_OVERHEAD + (sc + bc) + (so + bo).div_ceil(4);
        total
    }
}
fn pop_oldest_continuous_bg(bg: &mut VecDeque<CandItem>) {
    if bg.pop_front().is_some() {
        // 去掉最旧一条后，若紧接着露出 assistant 条目，一并去掉，
        // 否则首条非 system 消息会变成 assistant，被严格端点拒绝。
        while bg.front().is_some_and(|c| c.prep.is_self) {
            bg.pop_front();
        }
    }
}

/// 面向一批新触发消息构建完整 LLM 上下文（纯函数，不读库、不读全局心情、不调模型）。
pub fn build(req: &ContextRequest<'_>) -> ContextPlan {
    let cfg = req.cfg;
    let hard = cfg.max_tokens.clamp(1_000, MAX_CONTEXT_TOKENS);
    let raw_reserve = (cfg.max_output_tokens as usize)
        .saturating_add((cfg.max_output_tokens as usize / 5).max(512));
    let output_reserve = raw_reserve.min(hard / 3);
    let allowance = hard.saturating_sub(output_reserve);

    // 1) 背景清洗与筛选：全部用 `&ContextItem` 引用排序筛选，避免对最多 400 条历史消息做整棵结构深拷贝。
    let batch_key_refs: HashSet<&MessageKey> = req.batch.iter().map(|b| &b.key).collect();
    let last_batch_pos = req.batch.last().map(|b| b.sort_pos()).unwrap_or((0, 0));
    let cutoff_enabled = last_batch_pos.0 > 0;

    let mut seen_refs: HashSet<&MessageKey> = HashSet::new();
    let mut bg_refs: Vec<&ContextItem> = Vec::new();
    for h in req.history {
        if batch_key_refs.contains(&h.key) {
            continue;
        }
        if !seen_refs.insert(&h.key) {
            continue;
        }
        if cutoff_enabled && h.sort_pos() > last_batch_pos {
            continue;
        }
        bg_refs.push(h);
    }
    // 稳定排序且 sort_bucket 每条只算一次（避免比较时反复 trim+parse local_id）。
    bg_refs.sort_by_cached_key(|h| h.sort_bucket());

    // 只丢最前面连续的 assistant 背景，绝不弹末尾 is_self；引用视图零拷贝。
    let first_user_idx = bg_refs
        .iter()
        .position(|it| !it.is_self)
        .unwrap_or(bg_refs.len());
    let bg_valid: Vec<&ContextItem> = bg_refs.into_iter().skip(first_user_idx).collect();
    let history_total = bg_valid.len();

    // `LabelMaps` 只读发言人字段不看正文，`is_self` 文本清洗在下方本轮清洗循环内统一做一次，
    // 不需要先克隆并预清洗一份 `batch_clean_items`。
    let labels = LabelMaps::build(req.is_group, bg_valid.iter().copied(), req.batch.iter());
    let private_show_prefix = labels.private_show_prefix;

    // 规则匹配永远用未截断原文（即使后面模型侧被 max_single_chars / 预算截短也不受影响）。
    // 非空 batch 只清洗一次同时供规则匹配文本与 PreparedItem 使用；
    // 空 batch 保留原特殊分支：trigger_texts 为空 Vec，batch_prep 为 1 个空兜底项。
    let (trigger_texts, current_text, batch_prep) = if req.batch.is_empty() {
        (
            Vec::new(),
            String::new(),
            vec![PreparedItem {
                is_self: false,
                time: 0,
                quote: None,
                mentioned_me: false,
                label: ANONYMOUS.to_string(),
                clean_text: String::new(),
            }],
        )
    } else {
        let mut texts = Vec::with_capacity(req.batch.len());
        let mut prep = Vec::with_capacity(req.batch.len());
        for it in req.batch {
            let raw_clean = if it.is_self {
                clean_self_text(&it.text, &cfg.identity_name)
            } else {
                it.text.clone()
            };
            let clean_trimmed = raw_clean.trim();
            texts.push(clean_trimmed.to_string());
            prep.push(PreparedItem {
                is_self: it.is_self,
                time: it.time,
                quote: it.quote.clone(),
                mentioned_me: it.mentioned_me,
                label: labels.label_for(it).into_owned(),
                clean_text: clean_trimmed.to_string(),
            });
        }
        let joined = texts.join("\n");
        (texts, joined, prep)
    };

    let facts: Vec<&str> = req
        .state
        .map(|st| {
            st.memories
                .iter()
                .map(|m| m.trim())
                .filter(|m| !m.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // 2) 选择稳定 system：绝不 clip system 字符串。
    let sys_full = compose_stable_system(req.persona);
    let sys_full_cost = MSG_OVERHEAD + estimate_tokens(&sys_full);
    let persona_overflow = sys_full_cost + MIN_BATCH_RESERVE_TOKENS > allowance;
    let system_text = if persona_overflow {
        compose_stable_system("")
    } else {
        sys_full
    };

    let params = AssembleParams {
        system_text: &system_text,
        is_group: req.is_group,
        private_show_prefix,
        now_unix: cfg.now_unix,
        group_title: req.group_title,
        peer_title: req.peer_title,
        state: req.state,
        facts,
        history_total,
    };

    // 3) 候选背景初筛：从新到旧连续不跳空。**全程复用 body_scratch / line_scratch 缓冲且不构造 PreparedItem**，
    // 只有真正入选初筛后缀的条目才会在随后构建一次 PreparedItem 与 full_base。
    struct SelectedBg {
        idx: usize,
        label: String,
        full_base: String,
        is_full: bool,
        truncated: bool,
    }

    let n_bg = bg_valid.len();
    let recent_n = cfg.recent_full.min(n_bg);
    let recent_start = n_bg - recent_n;
    let older_cap = cfg
        .max_message_chars
        .min(COMPRESSED_HARD_CHARS)
        .min(cfg.max_single_chars);

    let mut selected_rev: Vec<SelectedBg> = Vec::new();
    let mut rough_avail = allowance;
    let mut body_scratch = String::with_capacity(512);
    let mut line_scratch = String::with_capacity(512);

    for (idx, it) in bg_valid.iter().enumerate().rev() {
        let is_full = idx >= recent_start;
        let cap = if is_full {
            cfg.max_single_chars
        } else {
            older_cap
        };
        let clean_owned = if it.is_self {
            Some(clean_self_text(&it.text, &cfg.identity_name))
        } else {
            None
        };
        let raw_clean: &str = match &clean_owned {
            Some(s) => s.trim(),
            None => it.text.trim(),
        };
        let truncated = clip_chars_into(&mut body_scratch, raw_clean, cap);
        // 初筛未保留的候选不为普通名字分配 label String；确定保留时再 into_owned。
        let label = labels.label_for(it);

        line_scratch.clear();
        params.write_core_parts(
            &mut line_scratch,
            label.as_ref(),
            it.is_self,
            None,
            &body_scratch,
            false,
        );
        let rough_cost = MSG_OVERHEAD + estimate_tokens(&line_scratch);
        if rough_cost <= rough_avail {
            rough_avail -= rough_cost;
            line_scratch.clear();
            params.write_core_parts(
                &mut line_scratch,
                label.as_ref(),
                it.is_self,
                it.quote.as_deref(),
                &body_scratch,
                true,
            );
            selected_rev.push(SelectedBg {
                idx,
                label: label.into_owned(),
                full_base: std::mem::take(&mut line_scratch),
                is_full,
                truncated,
            });
        } else {
            break;
        }
    }

    // selected_rev 是从新到旧：头部连续 `is_self` 对应后缀末尾，剥掉后反转回时间正序。
    let mut skip_tail = 0usize;
    while skip_tail < selected_rev.len()
        && bg_valid[selected_rev[selected_rev.len() - 1 - skip_tail].idx].is_self
    {
        skip_tail += 1;
    }
    selected_rev.truncate(selected_rev.len() - skip_tail);
    selected_rev.reverse();

    // 只为最终入选 `bg_deque` 的条目构建 PreparedItem（quote/clean_text 对背景组装已不再需要，留空零分配）。
    let mut bg_deque: VecDeque<CandItem> = selected_rev
        .into_iter()
        .map(|s| {
            let it = bg_valid[s.idx];
            let full_base_co = token_counts(&s.full_base);
            CandItem {
                seq: s.idx,
                prep: PreparedItem {
                    is_self: it.is_self,
                    time: it.time,
                    quote: None,
                    mentioned_me: it.mentioned_me,
                    label: s.label,
                    clean_text: String::new(),
                },
                full_base: s.full_base,
                full_base_co,
                is_full: s.is_full,
                truncated: s.truncated,
            }
        })
        .collect();
    let mut memories_kept = params.facts.len();
    let bg_init_len = bg_deque.len().max(1);
    let mem_init_len = memories_kept.max(1);

    let mut budget_calc = BudgetTokenCalc::new(params.system_text, n_bg);
    let mut current_tokens = budget_calc.compute(
        &params,
        &bg_deque,
        &batch_prep,
        cfg.max_single_chars,
        memories_kept,
        false,
    );

    // 4) 精确收口循环：删减顺序与比例判断和旧版完全一致，只是预算判断改走增量缓存计算。
    while current_tokens > allowance {
        let can_drop_bg = !bg_deque.is_empty();
        let can_drop_mem = memories_kept > 0;
        if !can_drop_bg && !can_drop_mem {
            break;
        }
        let drop_bg = if can_drop_bg && can_drop_mem {
            let bg_dropped = bg_init_len.saturating_sub(bg_deque.len());
            let mem_dropped = mem_init_len.saturating_sub(memories_kept);
            bg_dropped * mem_init_len <= mem_dropped * bg_init_len
        } else {
            can_drop_bg
        };
        if drop_bg {
            pop_oldest_continuous_bg(&mut bg_deque);
        } else {
            memories_kept -= 1;
        }
        current_tokens = budget_calc.compute(
            &params,
            &bg_deque,
            &batch_prep,
            cfg.max_single_chars,
            memories_kept,
            false,
        );
    }

    // 5) 二分查找本轮正文最大可容纳字符数（lo 不变量与旧版一致；背景槽缓存不受 batch_cap 影响直接命中）。
    let mut final_cap = cfg.max_single_chars;
    let mut final_minimal = false;
    if current_tokens > allowance {
        let probe_min =
            budget_calc.compute(&params, &bg_deque, &batch_prep, 0, memories_kept, false);
        if probe_min <= allowance {
            let mut lo = 0usize;
            let mut hi = cfg.max_single_chars;
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let cost =
                    budget_calc.compute(&params, &bg_deque, &batch_prep, mid, memories_kept, false);
                if cost <= allowance {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            final_cap = lo;
        } else {
            let mut lo = 0usize;
            let mut hi = cfg.max_single_chars;
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let cost = budget_calc.compute(&params, &bg_deque, &batch_prep, mid, 0, true);
                if cost <= allowance {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            memories_kept = 0;
            final_cap = lo;
            final_minimal = true;
        }
    }

    // 预算已定：全轮只这一次生成完整消息内容。
    let messages = params.assemble_messages(
        &bg_deque,
        &batch_prep,
        final_cap,
        memories_kept,
        final_minimal,
    );
    // 增量预算与全量对账只在 debug 下跑：放进 debug_assert_eq! 宏参数内，release 完全消除两次多余扫描。
    debug_assert_eq!(
        budget_calc.compute(
            &params,
            &bg_deque,
            &batch_prep,
            final_cap,
            memories_kept,
            final_minimal,
        ),
        total_tokens(&messages),
        "增量预算缓存与全量 token 计算不一致"
    );

    let mut history_full = 0usize;
    let mut history_compressed = 0usize;
    let mut history_truncated = 0usize;
    let mut included_keys = Vec::with_capacity(bg_deque.len());
    for cand in &bg_deque {
        if cand.is_full {
            history_full += 1;
        } else {
            history_compressed += 1;
        }
        if cand.truncated {
            history_truncated += 1;
        }
        // 背景原 key 从 bg_valid 借（bg_deque 内不存 key 省深拷贝）；seq 即初筛后 bg_valid 下标。
        let orig_key = &bg_valid[cand.seq].key;
        if !batch_key_refs.contains(orig_key) {
            included_keys.push(orig_key.as_key_string());
        }
    }

    let stats = ContextPlanStats {
        tokens: total_tokens(&messages),
        budget: hard,
        output_reserve,
        history_total,
        history_full,
        history_compressed,
        history_folded: history_total.saturating_sub(bg_deque.len()),
        history_truncated,
        memories_trimmed: params.facts.len().saturating_sub(memories_kept),
        persona_overflow,
    };
    debug_assert_eq!(
        stats.history_full + stats.history_compressed + stats.history_folded,
        stats.history_total
    );
    debug_assert_eq!(stats.tokens, total_tokens(&messages));

    ContextPlan {
        messages,
        system_prompt: system_text,
        current_text,
        trigger_texts,
        included_keys,
        stats,
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    // -----------------------------------------------------------------------
    // 旧实现原样参考：RefBudgetCalc（含原 HashMap 缓存与整段 batch 重拼）
    // -----------------------------------------------------------------------
    struct RefBudgetCalc {
        sys_tokens: usize,
        line_cache: HashMap<usize, (i64, String)>,
        slot_tokens: HashMap<(usize, usize, i64), usize>,
    }

    impl RefBudgetCalc {
        fn new(system_text: &str) -> Self {
            Self {
                sys_tokens: MSG_OVERHEAD + estimate_tokens(system_text),
                line_cache: HashMap::new(),
                slot_tokens: HashMap::new(),
            }
        }

        fn compute(
            &mut self,
            params: &AssembleParams<'_>,
            bg: &VecDeque<CandItem>,
            batch: &[PreparedItem],
            batch_cap: usize,
            memories_kept: usize,
            minimal_batch: bool,
        ) -> usize {
            let mut total = self.sys_tokens;
            let mut prev_time: i64 = 0;
            let mut i = 0usize;

            while i < bg.len() {
                let role_self = bg[i].prep.is_self;
                let first_seq = bg[i].seq;
                let start_prev_time = prev_time;
                let mut j = i;
                while j < bg.len() && bg[j].prep.is_self == role_self {
                    if bg[j].prep.time > 0 {
                        prev_time = bg[j].prep.time;
                    }
                    j += 1;
                }
                let last_seq = bg[j - 1].seq;
                let key = (first_seq, last_seq, start_prev_time);
                let slot_tok = match self.slot_tokens.get(&key) {
                    Some(&t) => t,
                    None => {
                        let mut content = String::with_capacity(512);
                        let mut pt = start_prev_time;
                        for (k, cand) in bg.iter().enumerate().take(j).skip(i) {
                            let cur_pt = pt;
                            if cand.prep.time > 0 {
                                pt = cand.prep.time;
                            }
                            let hit = matches!(self.line_cache.get(&cand.seq), Some((cached_pt, _)) if *cached_pt == cur_pt);
                            if !hit {
                                let mut line = String::with_capacity(cand.full_base.len() + 16);
                                params.write_full_line(&mut line, cand, cur_pt);
                                self.line_cache.insert(cand.seq, (cur_pt, line));
                            }
                            if k > i {
                                content.push('\n');
                            }
                            if let Some((_, line)) = self.line_cache.get(&cand.seq) {
                                content.push_str(line);
                            }
                        }
                        let t = MSG_OVERHEAD + estimate_tokens(&content);
                        self.slot_tokens.insert(key, t);
                        t
                    }
                };
                total += slot_tok;
                i = j;
            }

            let mut batch_buf = String::with_capacity(1024);
            params.render_batch_user_into(
                &mut batch_buf,
                bg.len(),
                BatchRenderArgs {
                    batch,
                    batch_cap,
                    memories_kept,
                    minimal_batch,
                    start_prev_time: prev_time,
                },
            );
            total += MSG_OVERHEAD + estimate_tokens(&batch_buf);
            total
        }
    }

    // 旧 LabelMaps / label_for / PreparedItem / assemble_tuples 原样参考实现
    fn ref_base_display_name(raw: &str) -> String {
        match non_empty_trimmed(raw) {
            Some(t) if !looks_machine_label(t) => t.to_string(),
            _ => ANONYMOUS.to_string(),
        }
    }

    fn ref_build_labels<'a>(
        is_group: bool,
        bg: impl Iterator<Item = &'a ContextItem>,
        batch: impl Iterator<Item = &'a ContextItem>,
    ) -> LabelMaps {
        let mut name_wxids: HashMap<String, Vec<String>> = HashMap::new();
        let mut anon_wxids: Vec<String> = Vec::new();
        let mut distinct_ids: HashSet<String> = HashSet::new();

        for it in bg.chain(batch) {
            if it.is_self {
                continue;
            }
            let base = ref_base_display_name(&it.speaker.display_name);
            let wx = norm_wxid(&it.speaker.wxid);
            if !is_group {
                let id_key = match wx {
                    Some(w) => format!("w:{w}"),
                    None => format!("n:{base}"),
                };
                distinct_ids.insert(id_key);
            }
            if let Some(w) = wx {
                if base == ANONYMOUS {
                    if !anon_wxids.iter().any(|x| x == w) {
                        anon_wxids.push(w.to_string());
                    }
                } else {
                    let list = name_wxids.entry(base).or_default();
                    if !list.iter().any(|x| x == w) {
                        list.push(w.to_string());
                    }
                }
            }
        }

        let mut numbered = HashMap::new();
        for (name, wxids) in name_wxids {
            if wxids.len() >= 2 {
                let map: WxidIndexMap = wxids
                    .into_iter()
                    .enumerate()
                    .map(|(i, w)| (w, i + 1))
                    .collect();
                numbered.insert(name, map);
            }
        }

        let use_anon_labels = is_group && anon_wxids.len() >= 2;
        let anon_order: WxidIndexMap = anon_wxids
            .into_iter()
            .enumerate()
            .map(|(i, w)| (w, i))
            .collect();

        LabelMaps {
            numbered,
            anon_order,
            use_anon_labels,
            private_show_prefix: !is_group && distinct_ids.len() > 1,
        }
    }

    fn ref_label_for(maps: &LabelMaps, item: &ContextItem) -> String {
        if item.is_self {
            return "我".to_string();
        }
        let base = ref_base_display_name(&item.speaker.display_name);
        let wx = norm_wxid(&item.speaker.wxid);
        if base != ANONYMOUS {
            if let Some(n) = wx.and_then(|w| maps.numbered.get(&base).and_then(|m| m.get(w))) {
                return format!("{base}#{n}");
            }
            return base;
        }
        if maps.use_anon_labels {
            if let Some(idx) = wx.and_then(|w| maps.anon_order.get(w)) {
                return group_friend_label(*idx);
            }
        }
        ANONYMOUS.to_string()
    }

    fn ref_from_item(it: &ContextItem, identity_name: &str, labels: &LabelMaps) -> PreparedItem {
        let raw_clean = if it.is_self {
            clean_self_text(&it.text, identity_name)
        } else {
            it.text.clone()
        };
        PreparedItem {
            is_self: it.is_self,
            time: it.time,
            quote: it.quote.clone(),
            mentioned_me: it.mentioned_me,
            label: ref_label_for(labels, it),
            clean_text: raw_clean.trim().to_string(),
        }
    }

    fn ref_assemble_tuples(
        params: &AssembleParams<'_>,
        bg: &VecDeque<CandItem>,
        batch: &[PreparedItem],
        batch_cap: usize,
        memories_kept: usize,
        minimal_batch: bool,
    ) -> Vec<(&'static str, String)> {
        let mut msgs: Vec<(&'static str, String)> = Vec::with_capacity(bg.len() + 2);
        msgs.push(("system", params.system_text.to_string()));

        let mut prev_time: i64 = 0;
        for cand in bg.iter() {
            let role: &'static str = if cand.prep.is_self {
                "assistant"
            } else {
                "user"
            };
            let merge_into_last = matches!(msgs.last(), Some((r, _)) if *r == role);
            if merge_into_last {
                if let Some((_, content)) = msgs.last_mut() {
                    content.push('\n');
                    params.write_full_line(content, cand, prev_time);
                }
            } else {
                let mut content = String::with_capacity(cand.full_base.len() + 32);
                params.write_full_line(&mut content, cand, prev_time);
                msgs.push((role, content));
            }
            if cand.prep.time > 0 {
                prev_time = cand.prep.time;
            }
        }

        let mut batch_content = String::with_capacity(1024);
        params.render_batch_user_into(
            &mut batch_content,
            bg.len(),
            BatchRenderArgs {
                batch,
                batch_cap,
                memories_kept,
                minimal_batch,
                start_prev_time: prev_time,
            },
        );
        msgs.push(("user", batch_content));
        msgs
    }

    fn ref_total_tokens_tuples(msgs: &[(&'static str, String)]) -> usize {
        msgs.iter()
            .map(|(_, c)| MSG_OVERHEAD + estimate_tokens(c))
            .sum()
    }

    struct RefOutcome {
        plan: ContextPlan,
        bg_seqs: Vec<usize>,
        memories_kept: usize,
        final_cap: usize,
        minimal_batch: bool,
        used_bisect: bool,
    }

    /// 旧版 build 全流程参考（走 RefBudgetCalc 与旧拼装），返回完整 ContextPlan 与内部收口终态。
    fn ref_build(req: &ContextRequest<'_>) -> RefOutcome {
        let cfg = req.cfg;
        let hard = cfg.max_tokens.clamp(1_000, MAX_CONTEXT_TOKENS);
        let raw_reserve = (cfg.max_output_tokens as usize)
            .saturating_add((cfg.max_output_tokens as usize / 5).max(512));
        let output_reserve = raw_reserve.min(hard / 3);
        let allowance = hard.saturating_sub(output_reserve);

        let batch_key_refs: HashSet<&MessageKey> = req.batch.iter().map(|b| &b.key).collect();
        let last_batch_pos = req.batch.last().map(|b| b.sort_pos()).unwrap_or((0, 0));
        let cutoff_enabled = last_batch_pos.0 > 0;

        let mut seen_refs: HashSet<&MessageKey> = HashSet::new();
        let mut bg_refs: Vec<&ContextItem> = Vec::new();
        for h in req.history {
            if batch_key_refs.contains(&h.key) {
                continue;
            }
            if !seen_refs.insert(&h.key) {
                continue;
            }
            if cutoff_enabled && h.sort_pos() > last_batch_pos {
                continue;
            }
            bg_refs.push(h);
        }
        bg_refs.sort_by_key(|h| h.sort_bucket());

        let first_user_idx = bg_refs
            .iter()
            .position(|it| !it.is_self)
            .unwrap_or(bg_refs.len());
        let bg_valid: Vec<&ContextItem> = bg_refs.into_iter().skip(first_user_idx).collect();
        let history_total = bg_valid.len();

        let labels = ref_build_labels(req.is_group, bg_valid.iter().copied(), req.batch.iter());
        let private_show_prefix = labels.private_show_prefix;

        let (trigger_texts, current_text) = if req.batch.is_empty() {
            (Vec::new(), String::new())
        } else {
            let texts: Vec<String> = req
                .batch
                .iter()
                .map(|it| {
                    let raw = if it.is_self {
                        clean_self_text(&it.text, &cfg.identity_name)
                    } else {
                        it.text.clone()
                    };
                    raw.trim().to_string()
                })
                .collect();
            let joined = texts.join("\n");
            (texts, joined)
        };

        let batch_prep: Vec<PreparedItem> = if req.batch.is_empty() {
            vec![PreparedItem {
                is_self: false,
                time: 0,
                quote: None,
                mentioned_me: false,
                label: ANONYMOUS.to_string(),
                clean_text: String::new(),
            }]
        } else {
            req.batch
                .iter()
                .map(|it| ref_from_item(it, &cfg.identity_name, &labels))
                .collect()
        };

        let facts: Vec<String> = req
            .state
            .map(|st| {
                st.memories
                    .iter()
                    .map(|m| m.trim())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let fact_refs: Vec<&str> = facts.iter().map(String::as_str).collect();

        let sys_full = compose_stable_system(req.persona);
        let sys_full_cost = MSG_OVERHEAD + estimate_tokens(&sys_full);
        let persona_overflow = sys_full_cost + MIN_BATCH_RESERVE_TOKENS > allowance;
        let system_text = if persona_overflow {
            compose_stable_system("")
        } else {
            sys_full
        };

        let params = AssembleParams {
            system_text: &system_text,
            is_group: req.is_group,
            private_show_prefix,
            now_unix: cfg.now_unix,
            group_title: req.group_title,
            peer_title: req.peer_title,
            state: req.state,
            facts: fact_refs,
            history_total,
        };

        struct SelectedBg {
            idx: usize,
            label: String,
            full_base: String,
            is_full: bool,
            truncated: bool,
        }

        let n_bg = bg_valid.len();
        let recent_n = cfg.recent_full.min(n_bg);
        let recent_start = n_bg - recent_n;
        let older_cap = cfg
            .max_message_chars
            .min(COMPRESSED_HARD_CHARS)
            .min(cfg.max_single_chars);

        let mut selected_rev: Vec<SelectedBg> = Vec::new();
        let mut rough_avail = allowance;
        let mut body_scratch = String::with_capacity(512);
        let mut line_scratch = String::with_capacity(512);

        for (idx, it) in bg_valid.iter().enumerate().rev() {
            let is_full = idx >= recent_start;
            let cap = if is_full {
                cfg.max_single_chars
            } else {
                older_cap
            };
            let clean_owned = if it.is_self {
                Some(clean_self_text(&it.text, &cfg.identity_name))
            } else {
                None
            };
            let raw_clean: &str = match &clean_owned {
                Some(s) => s.trim(),
                None => it.text.trim(),
            };
            let truncated = clip_chars_into(&mut body_scratch, raw_clean, cap);
            let label = ref_label_for(&labels, it);

            line_scratch.clear();
            params.write_core_parts(
                &mut line_scratch,
                &label,
                it.is_self,
                None,
                &body_scratch,
                false,
            );
            let rough_cost = MSG_OVERHEAD + estimate_tokens(&line_scratch);
            if rough_cost <= rough_avail {
                rough_avail -= rough_cost;
                line_scratch.clear();
                params.write_core_parts(
                    &mut line_scratch,
                    &label,
                    it.is_self,
                    it.quote.as_deref(),
                    &body_scratch,
                    true,
                );
                selected_rev.push(SelectedBg {
                    idx,
                    label,
                    full_base: std::mem::take(&mut line_scratch),
                    is_full,
                    truncated,
                });
            } else {
                break;
            }
        }

        let mut skip_tail = 0usize;
        while skip_tail < selected_rev.len()
            && bg_valid[selected_rev[selected_rev.len() - 1 - skip_tail].idx].is_self
        {
            skip_tail += 1;
        }
        selected_rev.truncate(selected_rev.len() - skip_tail);
        selected_rev.reverse();

        let mut bg_deque: VecDeque<CandItem> = selected_rev
            .into_iter()
            .map(|s| {
                let it = bg_valid[s.idx];
                CandItem {
                    seq: s.idx,
                    prep: PreparedItem {
                        is_self: it.is_self,
                        time: it.time,
                        quote: None,
                        mentioned_me: it.mentioned_me,
                        label: s.label,
                        clean_text: String::new(),
                    },
                    full_base: s.full_base,
                    full_base_co: (0, 0),
                    is_full: s.is_full,
                    truncated: s.truncated,
                }
            })
            .collect();
        let mut memories_kept = facts.len();
        let bg_init_len = bg_deque.len().max(1);
        let mem_init_len = memories_kept.max(1);

        let mut ref_calc = RefBudgetCalc::new(params.system_text);
        let mut current_tokens = ref_calc.compute(
            &params,
            &bg_deque,
            &batch_prep,
            cfg.max_single_chars,
            memories_kept,
            false,
        );

        while current_tokens > allowance {
            let can_drop_bg = !bg_deque.is_empty();
            let can_drop_mem = memories_kept > 0;
            if !can_drop_bg && !can_drop_mem {
                break;
            }
            let drop_bg = if can_drop_bg && can_drop_mem {
                let bg_dropped = bg_init_len.saturating_sub(bg_deque.len());
                let mem_dropped = mem_init_len.saturating_sub(memories_kept);
                bg_dropped * mem_init_len <= mem_dropped * bg_init_len
            } else {
                can_drop_bg
            };
            if drop_bg {
                pop_oldest_continuous_bg(&mut bg_deque);
            } else {
                memories_kept -= 1;
            }
            current_tokens = ref_calc.compute(
                &params,
                &bg_deque,
                &batch_prep,
                cfg.max_single_chars,
                memories_kept,
                false,
            );
        }

        let mut final_cap = cfg.max_single_chars;
        let mut final_minimal = false;
        let mut used_bisect = false;
        if current_tokens > allowance {
            used_bisect = true;
            let probe_min =
                ref_calc.compute(&params, &bg_deque, &batch_prep, 0, memories_kept, false);
            if probe_min <= allowance {
                let mut lo = 0usize;
                let mut hi = cfg.max_single_chars;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let cost = ref_calc.compute(
                        &params,
                        &bg_deque,
                        &batch_prep,
                        mid,
                        memories_kept,
                        false,
                    );
                    if cost <= allowance {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                final_cap = lo;
            } else {
                let mut lo = 0usize;
                let mut hi = cfg.max_single_chars;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let cost = ref_calc.compute(&params, &bg_deque, &batch_prep, mid, 0, true);
                    if cost <= allowance {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                memories_kept = 0;
                final_cap = lo;
                final_minimal = true;
            }
        }

        let final_tokens = ref_calc.compute(
            &params,
            &bg_deque,
            &batch_prep,
            final_cap,
            memories_kept,
            final_minimal,
        );
        let tuples = ref_assemble_tuples(
            &params,
            &bg_deque,
            &batch_prep,
            final_cap,
            memories_kept,
            final_minimal,
        );
        assert_eq!(
            final_tokens,
            ref_total_tokens_tuples(&tuples),
            "RefBudgetCalc 自身与全量 token 不一致"
        );
        let messages: Vec<ChatMessage> = tuples
            .into_iter()
            .map(|(role, content)| ChatMessage {
                role: role.to_string(),
                content,
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            })
            .collect();

        let mut history_full = 0usize;
        let mut history_compressed = 0usize;
        let mut history_truncated = 0usize;
        let mut included_keys = Vec::with_capacity(bg_deque.len());
        for cand in &bg_deque {
            if cand.is_full {
                history_full += 1;
            } else {
                history_compressed += 1;
            }
            if cand.truncated {
                history_truncated += 1;
            }
            let orig_key = &bg_valid[cand.seq].key;
            if !batch_key_refs.contains(orig_key) {
                included_keys.push(orig_key.as_key_string());
            }
        }

        let stats = ContextPlanStats {
            tokens: total_tokens(&messages),
            budget: hard,
            output_reserve,
            history_total,
            history_full,
            history_compressed,
            history_folded: history_total.saturating_sub(bg_deque.len()),
            history_truncated,
            memories_trimmed: facts.len().saturating_sub(memories_kept),
            persona_overflow,
        };

        let bg_seqs = bg_deque.iter().map(|c| c.seq).collect();
        RefOutcome {
            plan: ContextPlan {
                messages,
                system_prompt: system_text,
                current_text,
                trigger_texts,
                included_keys,
                stats,
            },
            bg_seqs,
            memories_kept,
            final_cap,
            minimal_batch: final_minimal,
            used_bisect,
        }
    }

    fn assert_plan_eq(actual: &ContextPlan, expected: &ContextPlan, case: usize) {
        assert_eq!(
            actual.messages.len(),
            expected.messages.len(),
            "case {case} messages 长度不一致"
        );
        for (i, (a, b)) in actual
            .messages
            .iter()
            .zip(expected.messages.iter())
            .enumerate()
        {
            assert_eq!(a.role, b.role, "case {case} msg[{i}] role");
            assert_eq!(a.content, b.content, "case {case} msg[{i}] content");
            assert_eq!(a.images, b.images, "case {case} msg[{i}] images");
        }
        assert_eq!(
            actual.system_prompt, expected.system_prompt,
            "case {case} system_prompt"
        );
        assert_eq!(
            actual.current_text, expected.current_text,
            "case {case} current_text"
        );
        assert_eq!(
            actual.trigger_texts, expected.trigger_texts,
            "case {case} trigger_texts"
        );
        assert_eq!(
            actual.included_keys, expected.included_keys,
            "case {case} included_keys"
        );
        assert_eq!(actual.stats, expected.stats, "case {case} stats");
    }

    /// 用旧 label/facts 准备同样的初筛状态，把新旧两个计算器沿完整删减+二分路径逐次对拍。
    fn sim_lockstep_check(
        case: usize,
        req: &ContextRequest<'_>,
        ref_out: &RefOutcome,
        total_checks: &mut usize,
    ) {
        let cfg = req.cfg;
        let hard = cfg.max_tokens.clamp(1_000, MAX_CONTEXT_TOKENS);
        let raw_reserve = (cfg.max_output_tokens as usize)
            .saturating_add((cfg.max_output_tokens as usize / 5).max(512));
        let output_reserve = raw_reserve.min(hard / 3);
        let allowance = hard.saturating_sub(output_reserve);

        let batch_key_refs: HashSet<&MessageKey> = req.batch.iter().map(|b| &b.key).collect();
        let last_batch_pos = req.batch.last().map(|b| b.sort_pos()).unwrap_or((0, 0));
        let cutoff_enabled = last_batch_pos.0 > 0;
        let mut seen_refs: HashSet<&MessageKey> = HashSet::new();
        let mut bg_refs: Vec<&ContextItem> = Vec::new();
        for h in req.history {
            if batch_key_refs.contains(&h.key) || !seen_refs.insert(&h.key) {
                continue;
            }
            if cutoff_enabled && h.sort_pos() > last_batch_pos {
                continue;
            }
            bg_refs.push(h);
        }
        bg_refs.sort_by_key(|h| h.sort_bucket());
        let first_user_idx = bg_refs
            .iter()
            .position(|it| !it.is_self)
            .unwrap_or(bg_refs.len());
        let bg_valid: Vec<&ContextItem> = bg_refs.into_iter().skip(first_user_idx).collect();
        let history_total = bg_valid.len();

        let labels = ref_build_labels(req.is_group, bg_valid.iter().copied(), req.batch.iter());
        let batch_prep: Vec<PreparedItem> = if req.batch.is_empty() {
            vec![PreparedItem {
                is_self: false,
                time: 0,
                quote: None,
                mentioned_me: false,
                label: ANONYMOUS.to_string(),
                clean_text: String::new(),
            }]
        } else {
            req.batch
                .iter()
                .map(|it| ref_from_item(it, &cfg.identity_name, &labels))
                .collect()
        };
        let facts: Vec<String> = req
            .state
            .map(|st| {
                st.memories
                    .iter()
                    .map(|m| m.trim())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let fact_refs: Vec<&str> = facts.iter().map(String::as_str).collect();

        let sys_full = compose_stable_system(req.persona);
        let sys_full_cost = MSG_OVERHEAD + estimate_tokens(&sys_full);
        let persona_overflow = sys_full_cost + MIN_BATCH_RESERVE_TOKENS > allowance;
        let system_text = if persona_overflow {
            compose_stable_system("")
        } else {
            sys_full
        };

        let params = AssembleParams {
            system_text: &system_text,
            is_group: req.is_group,
            private_show_prefix: labels.private_show_prefix,
            now_unix: cfg.now_unix,
            group_title: req.group_title,
            peer_title: req.peer_title,
            state: req.state,
            facts: fact_refs,
            history_total,
        };

        struct SelectedBg {
            idx: usize,
            label: String,
            full_base: String,
            is_full: bool,
            truncated: bool,
        }
        let n_bg = bg_valid.len();
        let recent_n = cfg.recent_full.min(n_bg);
        let recent_start = n_bg - recent_n;
        let older_cap = cfg
            .max_message_chars
            .min(COMPRESSED_HARD_CHARS)
            .min(cfg.max_single_chars);
        let mut selected_rev: Vec<SelectedBg> = Vec::new();
        let mut rough_avail = allowance;
        let mut body_scratch = String::with_capacity(512);
        let mut line_scratch = String::with_capacity(512);
        for (idx, it) in bg_valid.iter().enumerate().rev() {
            let is_full = idx >= recent_start;
            let cap = if is_full {
                cfg.max_single_chars
            } else {
                older_cap
            };
            let clean_owned = if it.is_self {
                Some(clean_self_text(&it.text, &cfg.identity_name))
            } else {
                None
            };
            let raw_clean: &str = match &clean_owned {
                Some(s) => s.trim(),
                None => it.text.trim(),
            };
            let truncated = clip_chars_into(&mut body_scratch, raw_clean, cap);
            let label = ref_label_for(&labels, it);
            line_scratch.clear();
            params.write_core_parts(
                &mut line_scratch,
                &label,
                it.is_self,
                None,
                &body_scratch,
                false,
            );
            let rough_cost = MSG_OVERHEAD + estimate_tokens(&line_scratch);
            if rough_cost <= rough_avail {
                rough_avail -= rough_cost;
                line_scratch.clear();
                params.write_core_parts(
                    &mut line_scratch,
                    &label,
                    it.is_self,
                    it.quote.as_deref(),
                    &body_scratch,
                    true,
                );
                selected_rev.push(SelectedBg {
                    idx,
                    label,
                    full_base: std::mem::take(&mut line_scratch),
                    is_full,
                    truncated,
                });
            } else {
                break;
            }
        }
        let mut skip_tail = 0usize;
        while skip_tail < selected_rev.len()
            && bg_valid[selected_rev[selected_rev.len() - 1 - skip_tail].idx].is_self
        {
            skip_tail += 1;
        }
        selected_rev.truncate(selected_rev.len() - skip_tail);
        selected_rev.reverse();

        let mut bg_deque: VecDeque<CandItem> = selected_rev
            .into_iter()
            .map(|s| {
                let it = bg_valid[s.idx];
                let full_base_co = token_counts(&s.full_base);
                CandItem {
                    seq: s.idx,
                    prep: PreparedItem {
                        is_self: it.is_self,
                        time: it.time,
                        quote: None,
                        mentioned_me: it.mentioned_me,
                        label: s.label,
                        clean_text: String::new(),
                    },
                    full_base: s.full_base,
                    full_base_co,
                    is_full: s.is_full,
                    truncated: s.truncated,
                }
            })
            .collect();

        let mut new_calc = BudgetTokenCalc::new(params.system_text, n_bg);
        let mut ref_calc = RefBudgetCalc::new(params.system_text);
        let mut check =
            |bg_q: &VecDeque<CandItem>, cap: usize, mem: usize, minimal: bool| -> usize {
                let nv = new_calc.compute(&params, bg_q, &batch_prep, cap, mem, minimal);
                let rv = ref_calc.compute(&params, bg_q, &batch_prep, cap, mem, minimal);
                assert_eq!(
                    nv, rv,
                    "case {case} compute 返回值不一致 (cap={cap}, mem={mem}, minimal={minimal})"
                );
                *total_checks += 1;
                nv
            };

        let mut memories_kept = facts.len();
        let bg_init_len = bg_deque.len().max(1);
        let mem_init_len = memories_kept.max(1);
        let mut current_tokens = check(&bg_deque, cfg.max_single_chars, memories_kept, false);

        while current_tokens > allowance {
            let can_drop_bg = !bg_deque.is_empty();
            let can_drop_mem = memories_kept > 0;
            if !can_drop_bg && !can_drop_mem {
                break;
            }
            let drop_bg = if can_drop_bg && can_drop_mem {
                let bg_dropped = bg_init_len.saturating_sub(bg_deque.len());
                let mem_dropped = mem_init_len.saturating_sub(memories_kept);
                bg_dropped * mem_init_len <= mem_dropped * bg_init_len
            } else {
                can_drop_bg
            };
            if drop_bg {
                pop_oldest_continuous_bg(&mut bg_deque);
            } else {
                memories_kept -= 1;
            }
            current_tokens = check(&bg_deque, cfg.max_single_chars, memories_kept, false);
        }

        let mut final_cap = cfg.max_single_chars;
        let mut final_minimal = false;
        if current_tokens > allowance {
            let probe_min = check(&bg_deque, 0, memories_kept, false);
            if probe_min <= allowance {
                let mut lo = 0usize;
                let mut hi = cfg.max_single_chars;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let cost = check(&bg_deque, mid, memories_kept, false);
                    if cost <= allowance {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                final_cap = lo;
            } else {
                let mut lo = 0usize;
                let mut hi = cfg.max_single_chars;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let cost = check(&bg_deque, mid, 0, true);
                    if cost <= allowance {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                memories_kept = 0;
                final_cap = lo;
                final_minimal = true;
            }
        }

        let last_new = check(&bg_deque, final_cap, memories_kept, final_minimal);
        let bg_seqs: Vec<usize> = bg_deque.iter().map(|c| c.seq).collect();
        assert_eq!(
            bg_seqs, ref_out.bg_seqs,
            "case {case} 最终背景 seq 序列不一致"
        );
        assert_eq!(
            memories_kept, ref_out.memories_kept,
            "case {case} memories_kept 不一致"
        );
        assert_eq!(final_cap, ref_out.final_cap, "case {case} final_cap 不一致");
        assert_eq!(
            final_minimal, ref_out.minimal_batch,
            "case {case} minimal_batch 不一致"
        );
        assert_eq!(
            last_new, ref_out.plan.stats.tokens,
            "case {case} 最终 token 与全量不一致"
        );
    }

    struct RngLcg(u64);

    impl RngLcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % (n as u64)) as usize
        }

        fn pick<'b, T>(&mut self, arr: &'b [T]) -> &'b T {
            &arr[self.below(arr.len())]
        }
    }

    struct CaseInput {
        persona: String,
        is_group: bool,
        group_title: String,
        peer_title: String,
        history: Vec<ContextItem>,
        batch: Vec<ContextItem>,
        state: Option<StateBlockInput>,
        cfg: BuilderConfig,
    }

    impl CaseInput {
        fn req(&self) -> ContextRequest<'_> {
            ContextRequest {
                persona: &self.persona,
                is_group: self.is_group,
                group_title: &self.group_title,
                peer_title: &self.peer_title,
                history: &self.history,
                batch: &self.batch,
                state: self.state.as_ref(),
                cfg: &self.cfg,
            }
        }
    }

    fn gen_case(case: usize, rng: &mut RngLcg) -> CaseInput {
        let char_budgets = [0usize, 1, 2, 320, 500, 40, 150, 600];
        let max_message_chars = if case.is_multiple_of(3) {
            char_budgets[rng.below(char_budgets.len())]
        } else {
            rng.below(600)
        };
        let max_single_chars = *rng.pick(&[0usize, 1, 2, 15, 40, 320, 500, 4000]);
        let rand_tokens = 1_000 + rng.below(149_001);
        let max_tokens = *rng.pick(&[
            1_000usize,
            1_001,
            1_050,
            1_200,
            3_000,
            12_000,
            150_000,
            rand_tokens,
        ]);
        let max_output_tokens = *rng.pick(&[0u32, 100, 300, 512, 2_000, 8_000]);
        let cfg = BuilderConfig {
            max_tokens,
            max_output_tokens,
            recent_full: *rng.pick(&[0usize, 1, 8, 12, 25]),
            max_message_chars,
            max_single_chars,
            identity_name: rng.pick(&["", "大肥鱼", "小鲸鱼", "阿宁"]).to_string(),
            now_unix: if rng.below(2) == 0 {
                None
            } else {
                Some(if rng.below(6) == 0 {
                    0
                } else {
                    1_700_000_000 + rng.below(10_000_000) as i64
                })
            },
        };

        let names = [
            "阿伟",
            "小红",
            "张伟",
            ANONYMOUS,
            "wxid_hidden",
            "wxid_dup",
            "",
            "老张",
        ];
        let wxids = [
            None,
            Some(""),
            Some("  "),
            Some("wxid_a"),
            Some("wxid_b"),
            Some("wxid_c"),
            Some("  wxid_a  "),
        ];
        let text_pool = [
            "我：我：小鲸鱼来也\n  我: 第二行 大肥鱼".to_string(),
            "对方说我：你好   多空格\t测试  ".to_string(),
            "短".to_string(),
            "😀🎉✨🐳".repeat(4),
            "INFO [worker] retrying request after timeout 0xdeadbeef".repeat(2),
            "隔\r\n\n多行  文本  ".to_string(),
            String::new(),
            "   ".to_string(),
            "我：".to_string(),
            "长文".repeat(80),
        ];
        let quote_pool = [
            None,
            Some(String::new()),
            Some("   ".to_string()),
            Some("  引  文  多  空  格\n  换行  ".to_string()),
            Some("😀引".repeat(40)),
        ];
        let lid_pool = ["0", "1", "2", "+5", "  10  ", "-3", "abc", "007", "30"];
        let gaps = [
            0i64, 0, 1, 1799, 1800, 1801, 3599, 3600, 86399, 86400, 172800, -10, -1800,
        ];
        let base_t = 1_700_000_000i64;

        let batch_n = if case.is_multiple_of(7) {
            0
        } else {
            1 + rng.below(6)
        };
        let mut batch = Vec::with_capacity(batch_n);
        let mut bt = base_t
            + if rng.below(6) == 0 {
                0
            } else {
                rng.below(100_000) as i64
            };
        for _ in 0..batch_n {
            bt += *rng.pick(&gaps);
            let tval = if rng.below(5) == 0 {
                *rng.pick(&[bt, 0, -1])
            } else {
                bt
            };
            let lid = if rng.below(3) == 0 {
                rng.pick(&lid_pool).to_string()
            } else {
                rng.below(50).to_string()
            };
            let mut it = ContextItem::new(
                MessageKey::new(
                    format!("db{}", rng.below(2)),
                    format!("T{}", rng.below(2)),
                    lid,
                ),
                Speaker::new(
                    (*rng.pick(&wxids)).map(str::to_string),
                    rng.pick(&names).to_string(),
                ),
                rng.below(4) == 0,
                rng.pick(&text_pool).clone(),
                tval,
            );
            it.mentioned_me = rng.below(4) == 0;
            it.quote = rng.pick(&quote_pool).clone();
            batch.push(it);
        }

        let hist_n = rng.below(60);
        let mut history = Vec::with_capacity(hist_n + hist_n / 8);
        let mut ht = base_t - 100_000;
        for _ in 0..hist_n {
            ht += *rng.pick(&gaps);
            let key = if rng.below(8) == 0 && !batch.is_empty() {
                let bidx = rng.below(batch.len());
                batch[bidx].key.clone()
            } else {
                let lid = if rng.below(4) == 0 {
                    rng.pick(&lid_pool).to_string()
                } else {
                    rng.below(hist_n / 2 + 5).to_string()
                };
                MessageKey::new(
                    format!("hdb{}", rng.below(2)),
                    format!("T{}", rng.below(2)),
                    lid,
                )
            };
            let time = if rng.below(6) == 0 {
                *rng.pick(&[0i64, -5i64])
            } else {
                ht
            };
            let mut it = ContextItem::new(
                key,
                Speaker::new(
                    (*rng.pick(&wxids)).map(str::to_string),
                    rng.pick(&names).to_string(),
                ),
                rng.below(3) == 0,
                rng.pick(&text_pool).clone(),
                time,
            );
            it.mentioned_me = rng.below(5) == 0;
            it.quote = rng.pick(&quote_pool).clone();
            history.push(it.clone());
            if rng.below(10) == 0 {
                history.push(it);
            }
        }

        let state = if rng.below(4) == 0 {
            None
        } else {
            let mem_pool = [
                "喜欢猫".to_string(),
                "  有空格的记忆  ".to_string(),
                String::new(),
                "   ".to_string(),
                "记忆😀".repeat(12),
            ];
            Some(StateBlockInput {
                mood: rng.pick(&["", "开心\n  想摸鱼  ", "  \n\r\n "]).to_string(),
                memories: (0..rng.below(18))
                    .map(|_| rng.pick(&mem_pool).clone())
                    .collect(),
                intimacy: rng.pick(&["", "铁瓷", "  熟人  "]).to_string(),
                nickname: rng.pick(&["", "阿猫", "  "]).to_string(),
            })
        };

        let persona = if case.is_multiple_of(13) || rng.below(12) == 0 {
            "人设超长条款😀。".repeat(500)
        } else if rng.below(5) == 0 {
            String::new()
        } else {
            "你是测试助手，性格随和。".to_string()
        };

        let mut persona_out = persona;
        let mut is_group_out = rng.below(2) == 0;
        let mut group_title_out = rng.pick(&["", "周末爬山群", "  群  "]).to_string();
        let mut peer_title_out = rng.pick(&["", "老张", ANONYMOUS]).to_string();
        let mut cfg_out = cfg;
        let mut batch_out = batch;
        let mut state_out = state;

        // 固定覆盖必进 minimal_batch 与 persona_overflow 的极端样本（每 40 个 case 一个）：
        // 状态块群名与引用极长，使 probe_min（batch_cap=0 非 minimal）也超过 allowance。
        if case.is_multiple_of(40) {
            cfg_out.max_tokens = 1_000;
            cfg_out.max_output_tokens = 8_000;
            cfg_out.max_single_chars = 4_000;
            cfg_out.now_unix = Some(1_700_000_100);
            is_group_out = true;
            group_title_out = "超长群名".repeat(60);
            persona_out = "人设超长条款😀。".repeat(600);
            state_out = Some(StateBlockInput {
                mood: "心情波动很大".repeat(40),
                memories: (0..15)
                    .map(|i| format!("第{i}条很长很长的记忆细节"))
                    .collect(),
                intimacy: "非常亲密的老朋友关系".to_string(),
                nickname: "特别长的昵称备注".to_string(),
            });
            batch_out = (0..8)
                .map(|i| {
                    let mut it = ContextItem::new(
                        MessageKey::new("db", "T", format!("b{i}")),
                        Speaker::new(Some("wxid_x".to_string()), "发言人甲"),
                        false,
                        "本轮正文内容测试".repeat(30),
                        1_700_000_000 + (i as i64) * 1_900,
                    )
                    .with_quote("引".repeat(80));
                    it.mentioned_me = true;
                    it
                })
                .collect();
        } else if case % 40 == 10 {
            // 必进非 minimal 二分分支：batch_cap=0 时正文收成一个省略号可放下，满正文放不下。
            cfg_out.max_tokens = 1_000;
            cfg_out.max_output_tokens = 8_000;
            cfg_out.max_single_chars = 4_000;
            cfg_out.now_unix = None;
            is_group_out = false;
            group_title_out = String::new();
            peer_title_out = "甲".to_string();
            state_out = None;
            persona_out = "你是测试助手。".to_string();
            batch_out = (0..3)
                .map(|i| {
                    ContextItem::new(
                        MessageKey::new("db", "T", format!("m{i}")),
                        Speaker::new(Some("wxid_y".to_string()), "发言人乙"),
                        false,
                        "本轮很长的正文内容".repeat(200),
                        1_700_000_000 + (i as i64) * 60,
                    )
                })
                .collect();
        }

        CaseInput {
            persona: persona_out,
            is_group: is_group_out,
            group_title: group_title_out,
            peer_title: peer_title_out,
            history,
            batch: batch_out,
            state: state_out,
            cfg: cfg_out,
        }
    }

    #[test]
    fn token_counts_matches_estimate_tokens_and_additive_on_30k_strings() {
        let mut rng = RngLcg(0xA11C_E555_1234_5678);
        let edge_cps = [
            0x0u32, 0x9, 0xA, 0xD, 0x20, 0x7F, 0x80, 0x7FF, 0x800, 0x10FF, 0x1100, 0x11FF, 0x1200,
            0x2E7F, 0x2E80, 0x2EFF, 0x2F00, 0x2FFF, 0x3000, 0x303F, 0x3040, 0x30FF, 0x3100, 0x3400,
            0x4DBF, 0x4E00, 0x9FFF, 0xA000, 0xAC00, 0xD7AF, 0xD7B0, 0xF900, 0xFAFF, 0xFF00, 0xFFEF,
            0x20000, 0x2FA1F, 0x2FA20, 0x1F600, 0x10FFFF,
        ];
        for case in 0..3_000usize {
            let mut s = String::new();
            let chars_n = rng.below(60);
            for _ in 0..chars_n {
                let cp = if rng.below(3) == 0 {
                    edge_cps[rng.below(edge_cps.len())]
                } else {
                    rng.below(0x11_0000) as u32
                };
                if let Some(ch) = char::from_u32(cp) {
                    s.push(ch);
                }
            }
            let co = token_counts(&s);
            assert_eq!(
                co.0 + co.1.div_ceil(4),
                estimate_tokens(&s),
                "case {case} token_counts 与 estimate_tokens 不等"
            );
            if case < 5_000 && !s.is_empty() {
                let bounds: Vec<usize> = s
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain(std::iter::once(s.len()))
                    .collect();
                let bpos = bounds[rng.below(bounds.len())];
                let (s1, s2) = s.split_at(bpos);
                let a = token_counts(s1);
                let b = token_counts(s2);
                assert_eq!((a.0 + b.0, a.1 + b.1), co, "case {case} 拼接可加性失败");
            }
        }

        // S 段与 B 段顺序拼接必须与 render_batch_user_into 逐字节一致。
        let sys_text = compose_stable_system("人设");
        for case in 0..2_000usize {
            let facts_store: Vec<String> = (0..rng.below(6))
                .map(|i| format!("  事实 {i} 测试  "))
                .collect();
            let fact_refs: Vec<&str> = facts_store.iter().map(|s| s.trim()).collect();
            let state_store = StateBlockInput {
                mood: "开心\n  想摸鱼\n".to_string(),
                memories: facts_store.clone(),
                intimacy: "熟人".to_string(),
                nickname: if case % 3 == 0 {
                    String::new()
                } else {
                    "昵称".to_string()
                },
            };
            let batch: Vec<PreparedItem> = (0..rng.below(5))
                .map(|i| PreparedItem {
                    is_self: i % 2 == 1,
                    time: 1_700_000_000 + (i as i64) * 1_900,
                    quote: Some("  引  文  ".to_string()),
                    mentioned_me: i == 0,
                    label: if i % 2 == 1 {
                        "我".to_string()
                    } else {
                        "群友".to_string()
                    },
                    clean_text: format!("  正文 {i} 测试正文  "),
                })
                .collect();
            let params = AssembleParams {
                system_text: &sys_text,
                is_group: case % 2 == 0,
                private_show_prefix: case % 4 == 0,
                now_unix: if case % 5 == 0 {
                    None
                } else {
                    Some(1_700_000_100)
                },
                group_title: if case % 7 == 0 { "" } else { "群名" },
                peer_title: "对端",
                state: if case % 6 == 0 {
                    None
                } else {
                    Some(&state_store)
                },
                facts: fact_refs,
                history_total: 50 + rng.below(100),
            };
            let bg_len = rng.below(50);
            let batch_cap = rng.below(80);
            let memories_kept = rng.below(facts_store.len() + 2);
            let minimal_batch = case % 3 == 0;
            let start_prev_time = if case % 2 == 0 { 1_699_999_000 } else { 0 };

            let mut whole = String::new();
            params.render_batch_user_into(
                &mut whole,
                bg_len,
                BatchRenderArgs {
                    batch: &batch,
                    batch_cap,
                    memories_kept,
                    minimal_batch,
                    start_prev_time,
                },
            );
            let mut sb = String::new();
            params.write_state_rows_into(&mut sb, &batch, bg_len, memories_kept, minimal_batch);
            params.write_batch_marker_items_into(
                &mut sb,
                &batch,
                batch_cap,
                minimal_batch,
                start_prev_time,
            );
            assert_eq!(
                whole, sb,
                "case {case} S+B 拼接与 render_batch_user_into 不一致"
            );
        }
    }

    #[test]
    fn budget_calc_and_build_match_ref_3000_random_cases() {
        let mut rng = RngLcg(0x5EED_CAFE_BABE_0042);
        let mut total_compute_checks = 0usize;
        let mut minimal_cases = 0usize;
        let mut bisect_cases = 0usize;
        let mut empty_batch_cases = 0usize;
        let mut overflow_cases = 0usize;

        for case in 0..3_000usize {
            let input = gen_case(case, &mut rng);
            let req = input.req();
            let ref_out = ref_build(&req);
            let new_plan = build(&req);
            assert_plan_eq(&new_plan, &ref_out.plan, case);
            assert_eq!(
                new_plan.stats.tokens,
                total_tokens(&new_plan.messages),
                "case {case} stats.tokens 与全量估算不等"
            );
            if ref_out.minimal_batch {
                minimal_cases += 1;
            }
            if ref_out.used_bisect {
                bisect_cases += 1;
            }
            if input.batch.is_empty() {
                empty_batch_cases += 1;
            }
            if new_plan.stats.persona_overflow {
                overflow_cases += 1;
            }
            sim_lockstep_check(case, &req, &ref_out, &mut total_compute_checks);
        }

        assert!(
            total_compute_checks >= 6_000,
            "compute 对拍次数过少：{total_compute_checks}"
        );
        assert!(minimal_cases > 0, "随机未覆盖 minimal_batch 分支");
        assert!(bisect_cases > 0, "随机未覆盖二分分支");
        assert!(empty_batch_cases > 0, "随机未覆盖空 batch 分支");
        assert!(overflow_cases > 0, "随机未覆盖 persona_overflow 分支");
        println!(
            "3000 组 LCG 对拍全过：compute 逐次相等 {} 次，minimal={} bisect={} empty_batch={} overflow={}",
            total_compute_checks, minimal_cases, bisect_cases, empty_batch_cases, overflow_cases
        );
    }

    #[test]
    fn state_block_input_from_owned_and_ref_match() {
        let st = crate::context::StateBlock {
            mood: "平稳".to_string(),
            memories: vec!["喜欢咖啡".to_string(), "夜猫子".to_string()],
            intimacy: "初识网友".to_string(),
            nickname: "小陈".to_string(),
        };
        let by_ref = StateBlockInput::from(&st);
        let by_val = StateBlockInput::from(st);
        assert_eq!(by_ref, by_val);
        assert_eq!(by_val.mood, "平稳");
        assert_eq!(
            by_val.memories,
            vec!["喜欢咖啡".to_string(), "夜猫子".to_string()]
        );
        assert_eq!(by_val.intimacy, "初识网友");
        assert_eq!(by_val.nickname, "小陈");
    }

    fn make_bench_items(n: usize, batch_start: usize) -> Vec<ContextItem> {
        (0..n)
            .map(|i| {
                let is_self = i % 3 == 1;
                let sp = if is_self {
                    Speaker::new(None, "我")
                } else {
                    let wx = if i % 7 == 0 { "wxid_dup_a" } else { "wxid_main" };
                    Speaker::new(
                        Some(wx.to_string()),
                        if i % 7 == 0 { "重名群友" } else { "阿哲" },
                    )
                };
                let text = format!(
                    "第 {i} 条聊天内容 今天工作挺忙的先回去吃口饭再说，代码那边的 bug 我晚点看一下 ({})",
                    i % 17
                );
                let mut it = ContextItem::new(
                    MessageKey::new("message_0.db", "Msg_bench", i.to_string()),
                    sp,
                    is_self,
                    text,
                    1_800_000_000 - (n - i) as i64 * 12,
                )
                .with_quote(format!("前文引用片段 {}", i.wrapping_sub(1)))
                .with_mentioned_me(i >= batch_start && i % 2 == 0);
                it.key.local_id = i.to_string();
                it
            })
            .collect()
    }

    fn bench_fnv(plan: &ContextPlan) -> u64 {
        let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
        let fp_text = format!(
            "{:?}|{:?}|{:?}|{:?}",
            plan.messages, plan.stats, plan.included_keys, plan.system_prompt
        );
        for b in fp_text.bytes() {
            fp ^= b as u64;
            fp = fp.wrapping_mul(0x0000_0100_0000_01b3);
        }
        fp
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn context_builder_budget_perf_non_ignored() {
        let all = make_bench_items(360, 352);
        let history = &all[..352];
        let batch = &all[352..];
        let st = StateBlockInput {
            nickname: "小哲".into(),
            mood: "现在心情还行，略有点懒".into(),
            intimacy: "熟人".into(),
            memories: (0..25)
                .map(|i| format!("对方喜欢的东西编号 {i}：登山、摄影、喝咖啡不加糖"))
                .collect(),
        };

        for (label, max_tokens) in [
            ("紧预算 12000（强制大量丢背景）", 12_000usize),
            ("极紧预算 3000（深度收口循环）", 3_000usize),
            ("宽松预算 150000（无丢弃）", 150_000usize),
        ] {
            let cfg = BuilderConfig {
                max_tokens,
                recent_full: 12,
                max_message_chars: 500,
                now_unix: Some(1_800_000_010),
                ..Default::default()
            };
            let req = ContextRequest {
                persona: "你是测试助手，说话简短自然。",
                is_group: true,
                group_title: "性能基准群",
                peer_title: "",
                history,
                batch,
                state: Some(&st),
                cfg: &cfg,
            };

            // 预热并核对输出逐字节一致 + 黄金 FNV 指纹稳定非零。
            let warm_new = build(black_box(&req));
            let warm_ref = ref_build(black_box(&req));
            assert_plan_eq(&warm_new, &warm_ref.plan, 0);
            let fp_new = bench_fnv(&warm_new);
            let fp_ref = bench_fnv(&warm_ref.plan);
            assert_eq!(fp_new, fp_ref, "{label} 新旧指纹不一致");
            assert_ne!(fp_new, 0, "{label} 指纹不应为 0");

            let loops = 200usize;
            let mut new_us_trials = Vec::with_capacity(3);
            let mut ref_us_trials = Vec::with_capacity(3);
            for trial in 0..3usize {
                let mut checksum = 0usize;
                if trial % 2 == 0 {
                    let t0 = Instant::now();
                    for _ in 0..loops {
                        let p = build(black_box(&req));
                        checksum = checksum.wrapping_add(black_box(p.stats.tokens));
                    }
                    let el_new = t0.elapsed();
                    let t1 = Instant::now();
                    for _ in 0..loops {
                        let p = ref_build(black_box(&req));
                        checksum = checksum.wrapping_add(black_box(p.plan.stats.tokens));
                    }
                    let el_ref = t1.elapsed();
                    black_box(checksum);
                    new_us_trials.push(el_new.as_secs_f64() * 1e6 / loops as f64);
                    ref_us_trials.push(el_ref.as_secs_f64() * 1e6 / loops as f64);
                } else {
                    let t0 = Instant::now();
                    for _ in 0..loops {
                        let p = ref_build(black_box(&req));
                        checksum = checksum.wrapping_add(black_box(p.plan.stats.tokens));
                    }
                    let el_ref = t0.elapsed();
                    let t1 = Instant::now();
                    for _ in 0..loops {
                        let p = build(black_box(&req));
                        checksum = checksum.wrapping_add(black_box(p.stats.tokens));
                    }
                    let el_new = t1.elapsed();
                    black_box(checksum);
                    ref_us_trials.push(el_ref.as_secs_f64() * 1e6 / loops as f64);
                    new_us_trials.push(el_new.as_secs_f64() * 1e6 / loops as f64);
                }
            }
            new_us_trials.sort_by(|a, b| a.total_cmp(b));
            ref_us_trials.sort_by(|a, b| a.total_cmp(b));
            let new_med = new_us_trials[1];
            let ref_med = ref_us_trials[1];
            println!(
                "[context_builder perf] {label}: 旧参考 {}.0 µs/轮 -> 新 build {}.0 µs/轮（加速 {:.2}x），200 轮x3 取中位，fp={:016x}",
                ref_med as u64,
                new_med as u64,
                ref_med / new_med.max(1e-9),
                fp_new
            );
            eprintln!(
                "[context_builder perf] {label}: ref_us={ref_med:.1} new_us={new_med:.1} fp={fp_new:016x}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    include!("context_builder/tests.rs");
}
