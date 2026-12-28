//! 业务数据 DTO：把 `Response.data` 与 `Event.data` 里的 JSON 映射成强类型。
//!
//! # 为什么这一层放在协议 crate，而不是各客户端各写一份
//!
//! 过去 engine 在业务方法里手写 `json!`、dispatch 里手写 `get_str/get_bool`，
//! GUI 再手写一份字段名略有出入的结构体 —— 字段一旦漂移，编译期完全不报错，
//! 只在运行时表现为「整块面板变默认值」或「反序列化失败」。
//!
//! # 兼容原则（比「字段写得严」更重要）
//!
//! 1. **响应 / 事件 DTO 全部 `#[serde(default)]` 并派生 `Default`**：
//!    旧 engine 少发字段、新 engine 多发字段、字段显式为 `null`（对 `Option`），
//!    都不该让整次调用失败。
//! 2. **参数 DTO 只对「旧协议本来就有默认值」的字段写 `serde(default)`**：
//!    像 `BotMuteParams.target`、`BotApproveParams.draft_id` 这类必填项，
//!    缺了就应当本地反序列化失败，而不是悄悄拿空串 / 0 去执行。
//! 3. **`action` / `source` / `status` 用 `String` 而不是封闭枚举**：
//!    未来 engine 新增一种决策动作或草稿状态时，旧客户端仍能解析整条数据，
//!    只是把不认识的值原样展示，而不是整块状态解析失败。常用值提供常量。

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

/// `decision` 事件 / 草稿来源动作：真发出去了。
pub const ACTION_REPLIED: &str = "replied";
/// `decision` 事件动作：生成了回复，但 dry-run 模式未发送。
pub const ACTION_DRY_RUN: &str = "dry_run";
/// `decision` 事件动作：进入了待审批草稿队列。
pub const ACTION_DRAFTED: &str = "drafted";
/// `decision` 事件动作：主动跳过（不是错误）。
pub const ACTION_SKIPPED: &str = "skipped";
/// `decision` 事件动作：尝试回复但失败。
pub const ACTION_FAILED: &str = "failed";
/// `decision` 事件动作：待审批草稿被人工拒绝（不发送，仅同步各端标签）。
pub const ACTION_REJECTED: &str = "rejected";

/// 回复来源：精确规则命中。
pub const SOURCE_EXACT: &str = "exact";
/// 回复来源：包含规则命中。
pub const SOURCE_CONTAINS: &str = "contains";
/// 回复来源：大模型生成。
pub const SOURCE_LLM: &str = "llm";
/// 回复来源：兜底文本。
pub const SOURCE_FALLBACK: &str = "fallback";
/// 回复来源：无模型/规则来源（跳过、失败等）。
pub const SOURCE_NONE: &str = "none";

/// 草稿状态（预留）：待审批。
pub const DRAFT_STATUS_PENDING: &str = "pending";
/// 草稿状态（预留）：正在审批发送中。
pub const DRAFT_STATUS_APPROVING: &str = "approving";

/// `bot_mood` 默认动作（与 dispatch 的 `unwrap_or("get")` 一致）。
pub const DEFAULT_MOOD_ACTION: &str = "get";

fn default_running() -> bool {
    true
}

fn default_mood_action() -> String {
    DEFAULT_MOOD_ACTION.to_string()
}

/// engine 对「发送者昵称缺失」会显式发 `"sender_name": null`（`json!` 不会省略 `None`），
/// 而界面侧通常按 `String` 使用；统一把缺键与 `null` 都归一成空串，避免整条消息事件解析失败。
fn string_or_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// 接受「可选的数字或数字字符串」，统一转成 `Option<String>`。
///
/// decision 的 `local_id` 线上是字符串（`"20245"`），但文档示例或旧 engine 可能给
/// 数字（`20245`）或 `null`；空串同样视为「未提供身份键」。
fn opt_string_from_number_or_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    })
}

/// 最近一次上下文组装的 token / 压缩统计。
///
/// 老版本上下文统计可能没有 `history_truncated`，靠字段默认值补 0。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ContextUsageDto {
    #[serde(default)]
    pub tokens: usize,
    #[serde(default)]
    pub budget: usize,
    #[serde(default)]
    pub percent: u32,
    #[serde(default)]
    pub history_total: usize,
    #[serde(default)]
    pub history_full: usize,
    #[serde(default)]
    pub history_compressed: usize,
    #[serde(default)]
    pub history_folded: usize,
    #[serde(default)]
    pub history_truncated: usize,
    #[serde(default)]
    pub compressed: bool,
    /// 为模型生成预留的 token 数（硬预算内部划分；旧 engine 未发时为 0）。
    #[serde(default)]
    pub output_reserve: usize,
}

/// 人工介入接管退避倒计时条目。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TakeoverItemDto {
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub remaining_secs: u64,
}

/// 自动回复消息来源健康度（新增可选结构，旧 engine 不发时为 `None`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotSourceHealthDto {
    #[serde(default)]
    pub watching: bool,
    #[serde(default)]
    pub subscribed_targets: Vec<String>,
    #[serde(default)]
    pub covered_targets: Vec<String>,
    #[serde(default)]
    pub unresolved_tables: Vec<String>,
    #[serde(default)]
    pub last_event_at: Option<i64>,
}

/// `bot_status` 返回数据。停止与运行两种分支字段名完全一致（`live` 始终反映当前持久化 live 开关，可选项不适用时为 `null`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotStatusDto {
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub received: u64,
    #[serde(default)]
    pub sent: u64,
    #[serde(default)]
    pub drafted: u64,
    /// 持久化待审批队列当前长度（跨重启保留，停止时也会上报）。
    #[serde(default)]
    pub drafts_pending: usize,
    #[serde(default)]
    pub draft_mode: bool,
    #[serde(default)]
    pub dry_runs: u64,
    #[serde(default)]
    pub skipped: u64,
    #[serde(default)]
    pub failed: u64,
    /// bot 停止时为 `None`（不是 `Some(false)`），避免把「没运行」误读成「LLM 被禁用」。
    #[serde(default)]
    pub llm_enabled: Option<bool>,
    #[serde(default)]
    pub llm_disabled_reason: Option<String>,
    #[serde(default)]
    pub context: Option<ContextUsageDto>,
    #[serde(default)]
    pub muted_targets: Vec<String>,
    #[serde(default)]
    pub takeovers: Vec<TakeoverItemDto>,
    /// 新增可选：消息来源订阅健康度。
    #[serde(default)]
    pub source: Option<BotSourceHealthDto>,
    /// 新增可选：本进程内模型运行指标（token、缓存命中、延迟与主备切换），无模型时为 `None`。
    #[serde(default)]
    pub llm_metrics: Option<LlmMetricsDto>,
    /// 新增可选：模型费用台账汇总（`quota`）。
    #[serde(default)]
    pub billing: Option<serde_json::Value>,
}

/// `bot_status.llm_metrics` 模型运行指标 DTO（与 `docs/GUI-PROTOCOL.md` 示例一致）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LlmMetricsDto {
    #[serde(default)]
    pub chat_calls: u64,
    #[serde(default)]
    pub judge_calls: u64,
    #[serde(default)]
    pub failures: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cache_hit_tokens: u64,
    #[serde(default)]
    pub last_latency_ms: u64,
    #[serde(default)]
    pub failover_count: u64,
    #[serde(default)]
    pub last_failover: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<String>,
}

/// `bot_set` 参数。`running` 缺省为 `true`（与 dispatch 的 `get_bool(p, "running", true)` 一致）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotSetParams {
    #[serde(default = "default_running")]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
}

impl Default for BotSetParams {
    fn default() -> Self {
        Self {
            running: true,
            live: None,
        }
    }
}

/// `bot_mute` 参数。`target` 在协议上必填（dispatch 用 `get_str` 强校验），所以不加 `default`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotMuteParams {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(default)]
    pub clear_takeover: bool,
}

/// `bot_mute` 返回数据。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotMuteData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub muted_targets: Vec<String>,
    #[serde(default)]
    pub takeovers: Vec<TakeoverItemDto>,
}

/// `bot_test` 沙盒试算参数。
///
/// `text` 在协议上必填（dispatch `get_str(p, "text")`）；`target` 缺省为空串；
/// `mode` 是预留的可选模式参数，旧 engine 的 dispatch 会忽略不认识的平铺字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BotTestParams {
    #[serde(default)]
    pub target: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_group: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub include_images: bool,
}

/// `bot_test` 新增的可选触发闸门判定信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotGateInfo {
    #[serde(default)]
    pub would_trigger: bool,
    #[serde(default)]
    pub blocked_by: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// 结构化失败原因（供 `bot_test` 与 `decision` 事件共用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DecisionFailureDto {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub message: String,
}

/// `bot_test` 新增的可选上下文消息预览条目。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChatTurnPreviewDto {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: String,
}

/// `bot_test` 返回数据（现有字段 + 预留的可选诊断字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotTestData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub is_group: bool,
    #[serde(default)]
    pub speaker: String,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub llm_ms: Option<u64>,
    #[serde(default)]
    pub context: Option<ContextUsageDto>,
    #[serde(default)]
    pub system_preview: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub gate: Option<BotGateInfo>,
    #[serde(default)]
    pub llm_enabled: Option<bool>,
    #[serde(default)]
    pub llm_disabled_reason: Option<String>,
    #[serde(default)]
    pub messages_preview: Vec<ChatTurnPreviewDto>,
    #[serde(default)]
    pub images_attached: u32,
    #[serde(default)]
    pub failure: Option<DecisionFailureDto>,
}

/// `bot_mood` 参数。`action` 默认 `"get"`，`target` 默认空串（dispatch 均为 `unwrap_or` 默认值）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotMoodParams {
    #[serde(default = "default_mood_action")]
    pub action: String,
    #[serde(default)]
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mood: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

impl Default for BotMoodParams {
    fn default() -> Self {
        Self {
            action: default_mood_action(),
            target: String::new(),
            nickname: None,
            mood: None,
            fact: None,
            index: None,
        }
    }
}

/// `bot_mood` 单用户返回数据。
///
/// 注意：当 `action == "list"`，或 `action == "get"` 且 `target` 为空时，
/// engine 返回的是 `{ "ok": true, "users": [...] }`，请改用 [`BotMoodListData`] 解析。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotMoodData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub mood: i32,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub intimacy: String,
    #[serde(default)]
    pub last_reason: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub dims: BTreeMap<String, i32>,
    #[serde(default)]
    pub facts: Vec<String>,
}

/// `bot_mood` 列表模式下的单个用户摘要。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotMoodUserDto {
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub mood: i32,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub facts_count: usize,
    #[serde(default)]
    pub updated_at: i64,
}

/// `bot_mood` 列表模式返回数据（`action == "list"` 或 `get` 且 `target` 为空）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotMoodListData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub users: Vec<BotMoodUserDto>,
}

/// 一条待审批草稿。基础字段来自草稿队列的 `Draft`，新增字段全部可选。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DraftDto {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub table: String,
    #[serde(default)]
    pub incoming_text: String,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub llm_ms: Option<u64>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub msg_key: Option<String>,
    #[serde(default)]
    pub source_conversation: Option<String>,
    #[serde(default)]
    pub speaker_id: Option<String>,
    #[serde(default)]
    pub speaker_name: Option<String>,
    #[serde(default)]
    pub trigger_texts: Vec<String>,
    /// 预留：`pending` / `approving`（见 `DRAFT_STATUS_*` 常量）。
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub newer_incoming_count: Option<u64>,
    #[serde(default)]
    pub stale: Option<bool>,
    /// 上次审批失败原因或中断恢复的人工核对警告。
    #[serde(default)]
    pub last_error: Option<String>,
    /// 最近一次状态更新时间（Unix 秒）。
    #[serde(default)]
    pub updated_at: u64,
}

/// `bot_drafts` 返回数据。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotDraftsData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub draft_mode: bool,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub drafts: Vec<DraftDto>,
}

/// `bot_approve` 参数。参数名必须是 `draft_id`，不能叫 `id`（会撞请求信封的序号）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotApproveParams {
    pub draft_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_text: Option<String>,
}

/// `shutdown` 参数：全部可选，用于防止误停其它数据根或其它版本的 engine。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ShutdownParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_pid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `shutdown` 成功确认数据（发送本响应后 engine 主循环才开始收尾退出）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShutdownData {
    pub ok: bool,
    pub stopping: bool,
    pub pid: u32,
    pub reason: String,
}

/// `bot_reject` 参数。与 `bot_approve` 一样用 `draft_id` 避开信封 `id`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotRejectParams {
    pub draft_id: u64,
}

/// `bot_approve` / `bot_reject` 返回数据。
///
/// approve 返回 `target/wxid/seq/text`；reject 返回 `rejected: true`；
/// 两者都带 `ok/id/remaining`，其余字段按默认补齐。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotDraftActionResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub wxid: String,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub rejected: bool,
    #[serde(default)]
    pub remaining: usize,
}

/// `message` 事件数据（对应 engine 的 `message_event`）。
///
/// 线上键名是 `"type"`（反序列化同时兼容 `"type_id"`），字段名用 `type_id` 避免 Rust 关键字。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MessageEventDto {
    #[serde(default)]
    pub db: String,
    #[serde(default)]
    pub table: String,
    #[serde(default)]
    pub local_id: String,
    #[serde(default)]
    pub time: i64,
    #[serde(default, rename = "type", alias = "type_id")]
    pub type_id: i64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub is_self: bool,
    #[serde(default)]
    pub sender_id: String,
    #[serde(default)]
    pub sender_wxid: Option<String>,
    #[serde(default)]
    pub group_sender: Option<String>,
    #[serde(default, deserialize_with = "string_or_empty")]
    pub sender_name: String,
    #[serde(default)]
    pub msg_key: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub is_group: Option<bool>,
    /// 当前 `message_event` 尚未发送该字段；缺键时默认为空数组。
    #[serde(default)]
    pub at_users: Vec<String>,
    /// 当前 `message_event` 尚未发送该字段；缺键时默认为 `None`。
    #[serde(default)]
    pub quote_text: Option<String>,
    /// 服务端消息编号（`message_*.db` 的 `server_id`）。
    #[serde(default)]
    pub server_id: Option<String>,
    /// 撤回提示指向的原消息 `server_id`。
    #[serde(default)]
    pub revoke_target_id: Option<String>,
    /// 若本条撤回提示即时命中了路径 A 留档原文，随事件附带原记录。
    #[serde(default)]
    pub recalled_original: Option<serde_json::Value>,
}

/// `decision` 事件数据：同时兼容 replied / dry_run / drafted / skipped / failed 五种形状。
///
/// `skipped` / `failed` 没有 `reply` / `target` / `llm_ms` / `seq`，`dry_run` / `drafted` 没有 `seq`，
/// 有回复的分支没有 `reason` —— 因此这些字段统一用 `Option` + `default`。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DecisionEventDto {
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub llm_ms: Option<u64>,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub db: Option<String>,
    #[serde(default, deserialize_with = "opt_string_from_number_or_string")]
    pub local_id: Option<String>,
    #[serde(default)]
    pub msg_key: Option<String>,
    #[serde(default)]
    pub trigger_keys: Vec<String>,
    #[serde(default)]
    pub draft_id: Option<u64>,
    #[serde(default)]
    pub job_id: Option<u64>,
    #[serde(default)]
    pub failure: Option<DecisionFailureDto>,
    #[serde(default)]
    pub context: Option<ContextUsageDto>,
}

/// 多订阅者监控状态里的单条订阅（新增可选结构）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WatchSubscriptionInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub targets: Vec<String>,
}

/// `watch_status` 返回数据。当前 engine 不发 `ok` 和 `subscriptions`，靠默认值兼容。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WatchStatusDto {
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub seen: u64,
    #[serde(default)]
    pub subscriptions: Vec<WatchSubscriptionInfo>,
}

/// `config_get` 返回数据。
///
/// 配置校验失败的分支只回 `ok/path/text/valid=false/problems`，
/// 所以 `targets/allow/names/llm` 全部带默认值。`llm` 保留原始 JSON，避免绑定 GUI 表单形状。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConfigGetData {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub valid: bool,
    #[serde(default)]
    pub problems: Vec<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub names: BTreeMap<String, String>,
    #[serde(default)]
    pub llm: Option<serde_json::Value>,
    #[serde(default)]
    pub syntax_valid: Option<bool>,
    #[serde(default)]
    pub bot_valid: Option<bool>,
    #[serde(default)]
    pub bot_problems: Vec<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

/// `config_set` 返回数据（兼容 `save=false` 校验、保存成功、校验失败三种分支）。
///
/// 注意保存成功的分支当前只发 `{ok, saved, changes, names}`，不带 `valid`，所以全部字段宽容默认。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConfigSetResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub valid: bool,
    #[serde(default)]
    pub changes: Vec<String>,
    #[serde(default)]
    pub problems: Vec<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub names: BTreeMap<String, String>,
    #[serde(default)]
    pub conflict: Option<bool>,
    #[serde(default)]
    pub current_rev: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub syntax_valid: Option<bool>,
    #[serde(default)]
    pub bot_valid: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn roundtrip<T>(value: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let text = serde_json::to_string(value).expect("DTO 序列化应成功");
        serde_json::from_str(&text).expect("DTO 反序列化应成功")
    }

    #[test]
    fn bot_status_stopped_and_running_match_engine_shape() {
        // 抄自 engine.rs `bot_status()` 的 None 分支：停止时也发全字段，可选项显式为 null。
        let stopped_json = json!({
            "running": false,
            "live": false,
            "received": 0,
            "sent": 0,
            "drafted": 0,
            "dry_runs": 0,
            "skipped": 0,
            "failed": 0,
            "drafts_pending": 3,
            "draft_mode": false,
            "llm_enabled": null,
            "llm_disabled_reason": null,
            "context": null,
            "muted_targets": [],
            "takeovers": []
        });
        let stopped: BotStatusDto = serde_json::from_value(stopped_json).expect("停止状态应能解析");
        assert!(!stopped.running);
        assert_eq!(stopped.drafts_pending, 3);
        assert_eq!(stopped.llm_enabled, None);
        assert_eq!(stopped.context, None);
        assert_eq!(stopped.source, None);
        assert_eq!(roundtrip(&stopped), stopped);

        // 抄自 engine.rs `bot_status()` 的 Some 分支。
        let running_json = json!({
            "running": true,
            "live": true,
            "received": 12,
            "sent": 5,
            "drafted": 2,
            "dry_runs": 3,
            "skipped": 1,
            "failed": 1,
            "drafts_pending": 2,
            "draft_mode": true,
            "llm_enabled": true,
            "llm_disabled_reason": null,
            "context": {
                "tokens": 1500,
                "budget": 10000,
                "percent": 15,
                "history_total": 40,
                "history_full": 20,
                "history_compressed": 15,
                "history_folded": 5,
                "history_truncated": 4,
                "compressed": true
            },
            "muted_targets": ["wxid_muted"],
            "takeovers": [{ "target": "wxid_takeover", "remaining_secs": 58 }]
        });
        let running: BotStatusDto = serde_json::from_value(running_json).expect("运行状态应能解析");
        assert!(running.running && running.live);
        assert_eq!(running.llm_enabled, Some(true));
        assert_eq!(running.sent, 5);
        let ctx = running.context.as_ref().expect("有 context");
        assert_eq!(ctx.history_truncated, 4);
        assert!(ctx.compressed);
        assert_eq!(running.takeovers[0].remaining_secs, 58);
        assert_eq!(roundtrip(&running), running);

        // 旧 engine 的 context 缺 `history_truncated` 时必须补默认值 0。
        let legacy_ctx = json!({
            "tokens": 10, "budget": 100, "percent": 10,
            "history_total": 2, "history_full": 2, "history_compressed": 0,
            "history_folded": 0, "compressed": false
        });
        let ctx: ContextUsageDto =
            serde_json::from_value(legacy_ctx).expect("缺 history_truncated 不应报错");
        assert_eq!(ctx.history_truncated, 0);

        // 新增 `source` 健康度字段序列化往返。
        let with_source = BotStatusDto {
            source: Some(BotSourceHealthDto {
                watching: true,
                subscribed_targets: vec!["Msg_a".into()],
                covered_targets: vec!["Msg_a".into()],
                unresolved_tables: vec!["Msg_missing".into()],
                last_event_at: Some(1_700_000_000_123),
            }),
            ..running
        };
        assert_eq!(roundtrip(&with_source), with_source);
        assert!(with_source.source.as_ref().unwrap().watching);
    }

    #[test]
    fn decision_event_all_five_actions_match_events_rs() {
        // 逐条对应 engine `events.rs` 的 `decision_event` 五个分支的精确键集合。
        let samples = [
            json!({
                "table": "Msg_1", "text": "在吗", "action": "replied",
                "source": "llm", "llm_ms": 1830, "reply": "在呢",
                "target": "wxid_a", "seq": 42
            }),
            json!({
                "table": "Msg_1", "text": "在吗", "action": "dry_run",
                "source": "exact", "llm_ms": null, "reply": "在的",
                "target": "wxid_a"
            }),
            json!({
                "table": "Msg_1", "text": "在吗", "action": "drafted",
                "source": "fallback", "llm_ms": null, "reply": "稍后回你",
                "target": "wxid_a"
            }),
            json!({
                "table": "Msg_1", "text": "在吗", "action": "skipped",
                "source": "none", "reason": "不在白名单"
            }),
            json!({
                "table": "Msg_1", "text": "在吗", "action": "failed",
                "source": "none", "reason": "发送超时"
            }),
        ];

        let mut parsed = Vec::new();
        for s in samples {
            let d: DecisionEventDto = serde_json::from_value(s).expect("五种 decision 都应能解析");
            assert_eq!(d.table.as_deref(), Some("Msg_1"));
            assert_eq!(d.text.as_deref(), Some("在吗"));
            assert_eq!(roundtrip(&d), d);
            parsed.push(d);
        }

        assert_eq!(parsed[0].action.as_deref(), Some(ACTION_REPLIED));
        assert_eq!(parsed[0].source.as_deref(), Some(SOURCE_LLM));
        assert_eq!(parsed[0].reply.as_deref(), Some("在呢"));
        assert_eq!(parsed[0].seq, Some(42));
        assert_eq!(parsed[0].reason, None);

        assert_eq!(parsed[1].action.as_deref(), Some(ACTION_DRY_RUN));
        assert_eq!(parsed[1].reply.as_deref(), Some("在的"));
        assert_eq!(parsed[1].seq, None);

        assert_eq!(parsed[2].action.as_deref(), Some(ACTION_DRAFTED));
        assert_eq!(parsed[2].source.as_deref(), Some(SOURCE_FALLBACK));
        assert_eq!(parsed[2].reply.as_deref(), Some("稍后回你"));

        for (d, act, why) in [
            (&parsed[3], ACTION_SKIPPED, "不在白名单"),
            (&parsed[4], ACTION_FAILED, "发送超时"),
        ] {
            assert_eq!(d.action.as_deref(), Some(act));
            assert_eq!(d.source.as_deref(), Some(SOURCE_NONE));
            assert_eq!(d.reason.as_deref(), Some(why));
            assert_eq!(d.reply, None);
            assert_eq!(d.target, None);
            assert_eq!(d.llm_ms, None);
            assert_eq!(d.seq, None);
            assert_eq!(d.failure, None);
        }

        // 未知的新动作字符串也不能让解析失败（String 而非封闭枚举的意义）。
        let future: DecisionEventDto = serde_json::from_value(json!({
            "action": "scheduled_future_action", "source": "future_source"
        }))
        .expect("未知 action/source 字符串应原样保留");
        assert_eq!(future.action.as_deref(), Some("scheduled_future_action"));

        // 预留的新增字段完整往返。
        let full = DecisionEventDto {
            action: Some(ACTION_FAILED.to_string()),
            source: Some(SOURCE_LLM.to_string()),
            target: Some("wxid_a".into()),
            table: Some("Msg_1".into()),
            text: Some("原文".into()),
            reply: None,
            reason: Some("超时".into()),
            llm_ms: Some(3000),
            seq: None,
            db: Some("message_3.db".into()),
            local_id: Some("99".into()),
            msg_key: Some("message_3.db:Msg_1:99".into()),
            trigger_keys: vec!["k1".into(), "k2".into()],
            draft_id: Some(7),
            job_id: Some(11),
            failure: Some(DecisionFailureDto {
                kind: "timeout".into(),
                message: "模型请求超时".into(),
            }),
            context: Some(ContextUsageDto {
                tokens: 800,
                budget: 4000,
                ..ContextUsageDto::default()
            }),
        };
        assert_eq!(roundtrip(&full), full);
    }

    #[test]
    fn bot_test_mute_and_mood_match_engine_shapes() {
        // engine.rs `bot_test` 返回（bot 未运行、走离线配置试算的分支）。
        let test_offline = json!({
            "ok": true,
            "target": "wxid_a",
            "is_group": false,
            "speaker": "小满",
            "reply": "你好呀",
            "source": "llm",
            "llm_ms": 2100,
            "context": {
                "tokens": 500, "budget": 8000, "percent": 6,
                "history_total": 5, "history_full": 5, "history_compressed": 0,
                "history_folded": 0, "history_truncated": 0, "compressed": false
            },
            "system_preview": "你是……",
            "note": "bot 未在运行，未连接微信读历史，仅基于当前配置与记忆档案试算"
        });
        let t: BotTestData = serde_json::from_value(test_offline).expect("bot_test 当前形状");
        assert!(t.ok && t.reply.as_deref() == Some("你好呀"));
        assert_eq!(t.source.as_deref(), Some(SOURCE_LLM));
        assert_eq!(t.gate, None);
        assert_eq!(t.llm_enabled, None);
        assert_eq!(t.llm_disabled_reason, None);
        assert!(t.messages_preview.is_empty());
        assert_eq!(t.failure, None);

        let t_full = BotTestData {
            gate: Some(BotGateInfo {
                would_trigger: false,
                blocked_by: Some("whitelist".into()),
                reason: Some("不在白名单".into()),
            }),
            llm_enabled: Some(false),
            llm_disabled_reason: Some("WXLINK_LLM_KEY 未设置".into()),
            messages_preview: vec![ChatTurnPreviewDto {
                role: "user".into(),
                content: "你好".into(),
            }],
            failure: Some(DecisionFailureDto {
                kind: "llm_disabled".into(),
                message: "LLM 未启用".into(),
            }),
            ..t
        };
        assert_eq!(roundtrip(&t_full), t_full);

        // `bot_test` 被跳过时的 reply/source 均为 null。
        let skipped_test = json!({
            "ok": true, "target": "wxid_b", "is_group": true, "speaker": "群友",
            "reply": null, "source": null, "llm_ms": null,
            "context": null, "system_preview": "sys", "note": "未命中触发条件"
        });
        let st: BotTestData = serde_json::from_value(skipped_test).expect("null reply 应能解析");
        assert_eq!(st.reply, None);
        assert_eq!(st.context, None);

        // engine.rs `bot_mute` 返回。
        let mute_json = json!({
            "ok": true, "target": "wxid_a", "muted": true,
            "muted_targets": ["wxid_a"],
            "takeovers": [{ "target": "wxid_b", "remaining_secs": 30 }]
        });
        let m: BotMuteData = serde_json::from_value(mute_json).expect("bot_mute 当前形状");
        assert!(m.ok && m.muted && m.muted_targets == vec!["wxid_a"]);
        assert_eq!(m.takeovers[0].target, "wxid_b");
        assert_eq!(roundtrip(&m), m);

        // engine.rs `bot_mood` 单用户返回。
        let mood_json = json!({
            "ok": true, "target": "wxid_a", "mood": 72, "tone": "不错",
            "nickname": "阿满", "intimacy": "熟悉", "last_reason": "聊得开心",
            "updated_at": 1_700_000_000_000_i64,
            "dims": { "joy": 70, "calm": 60 }, "facts": ["喜欢喝美式"]
        });
        let md: BotMoodData = serde_json::from_value(mood_json).expect("bot_mood 当前形状");
        assert_eq!(md.mood, 72);
        assert_eq!(md.dims.get("joy"), Some(&70));
        assert_eq!(md.facts, vec!["喜欢喝美式"]);
        assert_eq!(roundtrip(&md), md);

        // `bot_mood` 的 list 分支是另一种形状 `{ ok, users }`。
        let list_json = json!({
            "ok": true,
            "users": [{
                "target": "wxid_a", "mood": 72, "tone": "不错",
                "nickname": "阿满", "facts_count": 1, "updated_at": 1_700_000_000_000_i64
            }]
        });
        let ml: BotMoodListData = serde_json::from_value(list_json).expect("bot_mood list 形状");
        assert!(ml.ok && ml.users.len() == 1 && ml.users[0].facts_count == 1);
        assert_eq!(roundtrip(&ml), ml);
    }

    #[test]
    fn drafts_approve_and_reject_match_engine_shapes() {
        // Draft 序列化字段（draft.rs）+ engine `bot_drafts` 包装。
        let drafts_json = json!({
            "ok": true,
            "draft_mode": true,
            "count": 1,
            "drafts": [{
                "id": 5,
                "target": "wxid_a",
                "table": "Msg_abc",
                "incoming_text": "在吗",
                "reply": "在的",
                "source": "llm",
                "llm_ms": 980,
                "created_at": 1_700_000_100_u64
            }]
        });
        let dd: BotDraftsData = serde_json::from_value(drafts_json).expect("bot_drafts 当前形状");
        assert!(dd.ok && dd.draft_mode && dd.count == 1);
        let draft = &dd.drafts[0];
        assert_eq!(draft.id, 5);
        assert_eq!(draft.llm_ms, Some(980));
        assert_eq!(draft.msg_key, None);
        assert_eq!(draft.status, None);
        assert_eq!(draft.stale, None);
        assert!(draft.trigger_texts.is_empty());
        assert_eq!(roundtrip(&dd), dd);

        let rich_draft = DraftDto {
            msg_key: Some("mk-1".into()),
            source_conversation: Some("wxid_a".into()),
            speaker_id: Some("2".into()),
            speaker_name: Some("小满".into()),
            trigger_texts: vec!["在吗".into()],
            status: Some(DRAFT_STATUS_PENDING.into()),
            newer_incoming_count: Some(3),
            stale: Some(true),
            ..draft.clone()
        };
        assert_eq!(roundtrip(&rich_draft), rich_draft);

        // engine.rs `bot_approve` 与 `bot_reject` 两种返回共用同一结果 DTO。
        let approve_json = json!({
            "ok": true, "id": 5, "target": "小满", "wxid": "wxid_a",
            "seq": 12345, "text": "在的", "remaining": 0
        });
        let ar: BotDraftActionResult =
            serde_json::from_value(approve_json).expect("approve 返回应能解析");
        assert!(ar.ok && !ar.rejected && ar.id == 5 && ar.seq == Some(12345) && ar.remaining == 0);
        assert_eq!(roundtrip(&ar), ar);

        let reject_json = json!({
            "ok": true, "id": 6, "rejected": true, "remaining": 2
        });
        let rr: BotDraftActionResult =
            serde_json::from_value(reject_json).expect("reject 返回应能解析");
        assert!(rr.ok && rr.rejected && rr.id == 6 && rr.remaining == 2);
        assert_eq!(rr.target, "");
        assert_eq!(roundtrip(&rr), rr);
    }

    #[test]
    fn message_event_matches_current_engine_and_tolerates_null_sender_name() {
        // events.rs `message_event` 原样字段：m.sender_wxid / group_sender / sender_name 为 None 时
        // `json!` 会显式输出 null（不做 skip_serializing_if）。
        let msg_json = json!({
            "db": "message_3.db",
            "table": "Msg_abc",
            "local_id": "42",
            "time": 1_700_000_000_i64,
            "type": 1,
            "kind": "text",
            "text": "晚上好",
            "is_self": false,
            "sender_id": "2",
            "sender_wxid": null,
            "group_sender": null,
            "sender_name": null
        });
        let m: MessageEventDto =
            serde_json::from_value(msg_json).expect("当前 message 事件应能解析");
        assert_eq!(m.db, "message_3.db");
        assert_eq!(m.type_id, 1);
        assert_eq!(m.local_id, "42");
        assert_eq!(m.sender_name, "");
        assert_eq!(m.msg_key, None);
        assert_eq!(m.conversation_id, None);
        assert_eq!(m.is_group, None);
        assert!(m.at_users.is_empty());
        assert_eq!(m.quote_text, None);

        let rich = MessageEventDto {
            sender_name: "小满".into(),
            sender_wxid: Some("wxid_a".into()),
            msg_key: Some("mk-99".into()),
            conversation_id: Some("chatroom_1@chatroom".into()),
            is_group: Some(true),
            at_users: vec!["wxid_me".into(), "notify@all".into()],
            quote_text: Some("引用内容".into()),
            ..m
        };
        let back = roundtrip(&rich);
        assert_eq!(back, rich);
        let v = serde_json::to_value(&rich).unwrap();
        assert_eq!(v.get("type").and_then(|x| x.as_i64()), Some(1));
        assert!(v.get("type_id").is_none(), "线上键名必须保持 type");
    }

    #[test]
    fn config_and_watch_match_all_current_branches() {
        // config_get：校验通过分支（engine.rs 1925-1939）。
        let cfg_ok = json!({
            "ok": true,
            "path": "C:\\cfg\\bot-config.toml",
            "text": "targets = [\"wxid_a\"]",
            "valid": true,
            "problems": [],
            "targets": ["wxid_a"],
            "allow": ["wxid_a"],
            "names": { "wxid_a": "小满" },
            "llm": { "configured": true, "enabled": true, "model": "deepseek-chat" }
        });
        let cg: ConfigGetData = serde_json::from_value(cfg_ok).expect("config_get valid 分支");
        assert!(cg.valid && cg.llm.is_some());
        assert_eq!(cg.names.get("wxid_a").map(String::as_str), Some("小满"));
        assert_eq!(cg.rev, None);
        assert_eq!(roundtrip(&cg), cg);

        // config_get：校验失败分支只发 6 个字段，targets/allow/names/llm 必须靠默认补齐。
        let cfg_bad = json!({
            "ok": true, "path": "C:\\cfg\\bot-config.toml", "text": "bad toml",
            "valid": false, "problems": ["第 1 行语法错误"]
        });
        let cg_bad: ConfigGetData =
            serde_json::from_value(cfg_bad).expect("config_get invalid 分支");
        assert!(!cg_bad.valid && cg_bad.targets.is_empty() && cg_bad.llm.is_none());
        assert!(cg_bad.names.is_empty() && cg_bad.bot_problems.is_empty());

        let cg_ext = ConfigGetData {
            syntax_valid: Some(true),
            bot_valid: Some(false),
            bot_problems: vec!["allow 为空".into()],
            rev: Some("rev-123".into()),
            ..cg
        };
        assert_eq!(roundtrip(&cg_ext), cg_ext);

        // config_set 三种真实返回：save=false、save=true（没有 valid 键！）、校验失败。
        let cs_dry = json!({
            "ok": true, "saved": false, "valid": true,
            "targets": ["wxid_a"], "allow": ["wxid_a"], "names": {}
        });
        let cs_saved = json!({
            "ok": true, "saved": true, "changes": ["已热重载"], "names": { "wxid_a": "小满" }
        });
        let cs_err = json!({
            "ok": true, "saved": false, "valid": false,
            "problems": ["语法错误"], "path": "C:\\cfg\\bot-config.toml"
        });
        let a: ConfigSetResult = serde_json::from_value(cs_dry).expect("config_set dry");
        assert!(!a.saved && a.valid);
        let b: ConfigSetResult = serde_json::from_value(cs_saved).expect("config_set saved");
        assert!(b.saved && b.changes == vec!["已热重载"]);
        let c: ConfigSetResult = serde_json::from_value(cs_err).expect("config_set invalid");
        assert!(!c.valid && c.problems.len() == 1);

        let cs_ext = ConfigSetResult {
            conflict: Some(true),
            current_rev: Some("rev-old".into()),
            rev: Some("rev-new".into()),
            syntax_valid: Some(true),
            bot_valid: Some(false),
            ..b
        };
        assert_eq!(roundtrip(&cs_ext), cs_ext);

        // watch_status 当前返回没有 ok / subscriptions。
        let ws_json = json!({ "running": true, "targets": ["Msg_a"], "seen": 17 });
        let ws: WatchStatusDto = serde_json::from_value(ws_json).expect("watch_status 当前形状");
        assert_eq!(ws.ok, None);
        assert!(ws.running && ws.seen == 17 && ws.subscriptions.is_empty());

        let ws_ext = WatchStatusDto {
            ok: Some(true),
            subscriptions: vec![WatchSubscriptionInfo {
                id: "mcp".into(),
                targets: vec!["Msg_a".into()],
            }],
            ..ws
        };
        assert_eq!(roundtrip(&ws_ext), ws_ext);
    }

    #[test]
    fn params_defaults_and_required_fields_are_explicit() {
        // BotSetParams：running 缺省 true，与 dispatch `get_bool(p, "running", true)` 一致。
        let bs: BotSetParams = serde_json::from_str("{}").expect("running 有默认值");
        assert!(bs.running && bs.live.is_none());
        assert_eq!(BotSetParams::default(), bs);
        let bs_off: BotSetParams =
            serde_json::from_str(r#"{"running":false,"live":false}"#).unwrap();
        assert!(!bs_off.running && bs_off.live == Some(false));

        // BotMuteParams：target 必填，缺失时报错而不是拿空串去执行。
        let bm: BotMuteParams = serde_json::from_str(r#"{"target":"wxid_a"}"#).unwrap();
        assert_eq!(bm.target, "wxid_a");
        assert_eq!(bm.muted, None);
        assert!(!bm.clear_takeover);
        assert!(serde_json::from_str::<BotMuteParams>("{}").is_err());
        assert_eq!(roundtrip(&bm), bm);

        // BotTestParams：target 默认空串、mode 可选；text 必填。
        let bt: BotTestParams = serde_json::from_str(r#"{"text":"在吗"}"#).unwrap();
        assert_eq!(bt.target, "");
        assert_eq!(bt.text, "在吗");
        assert_eq!(bt.mode, None);
        assert!(serde_json::from_str::<BotTestParams>(r#"{"target":"wxid_a"}"#).is_err());
        assert_eq!(roundtrip(&bt), bt);

        // BotMoodParams：action 默认 "get"，与 Default 实现一致。
        let bmood: BotMoodParams = serde_json::from_str("{}").unwrap();
        assert_eq!(bmood.action, "get");
        assert_eq!(BotMoodParams::default(), bmood);

        // 草稿参数用 draft_id，缺失或误写成 id 都要拒绝。
        let ba: BotApproveParams = serde_json::from_str(r#"{"draft_id":9}"#).unwrap();
        assert_eq!(ba.draft_id, 9);
        assert_eq!(ba.edited_text, None);
        assert!(serde_json::from_str::<BotApproveParams>(r#"{"id":9}"#).is_err());
        let br: BotRejectParams = serde_json::from_str(r#"{"draft_id":10}"#).unwrap();
        assert_eq!(br.draft_id, 10);
        assert!(serde_json::from_str::<BotRejectParams>("{}").is_err());
    }

    #[test]
    fn decision_event_local_id_accepts_number_string_empty_and_null() {
        let num: DecisionEventDto = serde_json::from_str(r#"{"local_id":20245}"#).unwrap();
        assert_eq!(num.local_id.as_deref(), Some("20245"));
        let txt: DecisionEventDto = serde_json::from_str(r#"{"local_id":" 42 "}"#).unwrap();
        assert_eq!(txt.local_id.as_deref(), Some("42"));
        let empty: DecisionEventDto = serde_json::from_str(r#"{"local_id":"   "}"#).unwrap();
        assert_eq!(empty.local_id, None);
        let nul: DecisionEventDto = serde_json::from_str(r#"{"local_id":null}"#).unwrap();
        assert_eq!(nul.local_id, None);
    }
}
