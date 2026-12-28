//! 按会话隔离的纯决策状态机（无内部线程、无 HTTP、无全局 static）。
//!
//! 本文件中的公开类型与 `SessionManager` 方法签名由 lead 作为跨智能体协作契约预先固定，
//! 供 `wxlink-assistant` 的 `SessionManager` 实现与 `wxlink-bot` 的 `BotSupervisor` 并行开发对接。
//!
//! # 设计要点（为什么这样切分）
//!
//! - 状态机只做决策与账本记账，所有 IO（读历史快照、调模型、真发/入草稿）都以 `Effect` 交给宿主，
//!   宿主完成后把结果作为 `SessionEvent` 喂回。同一会话任意时刻最多一笔「模型回复或投递中」的活跃候选，
//!   连发窗口内新来的消息在 `pending_burst` 里合并，前一笔回执回来后立即接着处理，保证回复不乱序。
//! - `source_conversation`（源会话，决定策略覆盖/历史/记忆作用域/静音/接管/冷却）与 `target`
//!   （`group_target` 重定向后的实际投递目标，决定 allow 白名单与物理发送地址）严格分离。
//! - `RuntimeGate` 与 `stats` 常驻在 `SessionManager` 上，不随 `SetRunning(false)` 或 `ConfigUpdated` 清空，
//!   避免停启后丢静音/丢人工接管退避，或 bot 自己刚发的消息回库被误判为「人工介入」。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use wxlink_ai::llm::ChatMessage;
use wxlink_ai::model::{CompletionRequest, CompletionResponse};
use wxlink_message::{MessageRow, WatchedMessage};

use crate::commands::{help_text, parse_command, CommandRequest};
use crate::context::{is_readable, ANONYMOUS};
use crate::context_builder::{
    build as build_context, BuilderConfig, ContextItem, ContextPlan, ContextPlanStats,
    ContextRequest, MessageKey, Speaker, StateBlockInput,
};
use crate::decision::{
    extract_quote_reply_body, group_message_triggered_for, is_sender_ignored, mentions_me_filtered,
    RuntimeGate,
};
use crate::llm_bridge::{compose_persona, LlmSettings};
use crate::mood_store::{parse_judge_raw, MemoryScope, MoodStore};
use crate::reply_style::{
    next_random_unit, prepare_llm_segments, segment_delay_ms, split_rule_segments, TemplateVars,
};
use crate::responder::ReplySource;
use crate::rules::RuleSet;
use crate::safety::SafetyFilter;
use crate::BotConfig;

/// 内置连发合并窗口（毫秒）：对方连续短消息先攒成一批再回一次。
pub const DEFAULT_BURST_WINDOW_MS: u64 = 1500;
/// 合并窗口最长顺延上限（毫秒），防止一直有人说话导致永不回复。
pub const MAX_BURST_WINDOW_MS: u64 = 4000;
/// 宿主驱动 `Tick` 的建议间隔（毫秒），保证窗口到期后及时触发。
pub const TICK_INTERVAL_MS: u64 = 50;
/// 每次通过门禁、进入模型组装前从 `HistorySource` 读取的候选历史条数。
pub const HISTORY_WINDOW: usize = 400;

/// 源消息 key 去重 TTL：同一条消息行在 10 分钟内重复投递只处理一次。
const SEEN_KEYS_TTL: Duration = Duration::from_secs(10 * 60);
/// 单会话去重表容量上限，防止长期运行无限增长。
const SEEN_KEYS_CAPACITY: usize = 2_000;
/// 去重表 TTL 全量扫描间隔：避免每 50ms Tick 对所有会话 HashMap 做 retain 全扫；
/// 容量硬上限仍在入站插入处即时守护，不依赖本周期。
const SEEN_KEYS_PRUNE_INTERVAL: Duration = Duration::from_secs(5);
/// 启用 LLM 时包含规则只对不超过该字符数的短消息生效（与 `responder.rs` 口径一致）。
const SHORT_CONTAINS_MAX_CHARS: usize = 12;
/// 纯规则模式默认上下文预算参数（LLM 未配置时仅用于预览/规则判断）。
const DEFAULT_PLAIN_CONTEXT_TOKENS: usize = 150_000;
const DEFAULT_PLAIN_MAX_OUTPUT_TOKENS: u32 = 300;
const DEFAULT_PLAIN_RECENT_FULL: usize = 8;
/// 心情/记忆 judge 的输出预算与超时常数：限制在短平快范围，不拖垮主会话队列。
const MOOD_JUDGE_MAX_TOKENS: u32 = 600;
const MOOD_JUDGE_TIMEOUT_MIN_SECS: u64 = 5;
const MOOD_JUDGE_TIMEOUT_MAX_SECS: u64 = 30;

/// 会话主键：本机账号 + 规范化后的源会话（私聊 wxid 或群 id）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionKey {
    pub account_id: String,
    pub conversation_id: String,
}

impl SessionKey {
    pub fn new(account_id: impl Into<String>, conversation_id: impl Into<String>) -> Self {
        Self {
            account_id: account_id.into(),
            conversation_id: conversation_id.into(),
        }
    }
}

/// 进入 bot 的一条入站消息（由宿主路由层给出账号、源会话与群/私属性）。
#[derive(Debug, Clone)]
pub struct InboundItem {
    pub session_key: SessionKey,
    pub msg: WatchedMessage,
    pub is_group: bool,
}

/// 多模态图片读取请求（宿主据此在内存中定位、解密并编码图片为 data URL）。
#[derive(Debug, Clone, Copy)]
pub struct ImageFetchRequest<'a> {
    pub account_id: &'a str,
    pub conversation_id: &'a str,
    pub row: &'a MessageRow,
    pub max_edge: u32,
    pub jpeg_quality: u8,
}

/// 历史读取端口：在线由宿主接共享只读快照 `Service`，测试用内存合成数据实现。
pub trait HistorySource: Send + Sync {
    /// 读取指定源会话最近 `limit` 条历史（按时间升序返回；包含系统/非文本行也可，构建器会筛选）。
    fn read_history(
        &self,
        account_id: &str,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, String>;

    /// 会话展示名（群名或私聊对方昵称），拿不到返回 `None`。
    fn conversation_title(
        &self,
        account_id: &str,
        conversation_id: &str,
        is_group: bool,
    ) -> Option<String>;

    /// 可选多模态端口：为一条图片历史行读取并编码图片 data URL。
    ///
    /// 默认返回 `Ok(None)`（宿主不支持读图时自动退化为文本占位上下文，原有实现零改动兼容）。
    /// 实现在内存中完成解密/编码，不得阻塞数秒或写明文图片落盘；返回 `Ok(None)` 表示暂缺图/密钥未就绪。
    fn read_image_data_url(&self, _req: &ImageFetchRequest<'_>) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// 可选智能体工具端口：读取**当前群**成员摘要（零注入只读快照）。
    fn group_members_summary(
        &self,
        _account_id: &str,
        _group_id: &str,
        _limit: usize,
    ) -> Result<String, String> {
        Err("当前宿主未接入群成员只读工具".to_string())
    }

    /// 可选智能体工具端口：只读检索朋友圈摘要（须 `[agent].allow_moments = true`）。
    fn search_moments_summary(
        &self,
        _account_id: &str,
        _query: &str,
        _limit: usize,
    ) -> Result<String, String> {
        Err("当前宿主未接入朋友圈只读工具".to_string())
    }

    /// 可选智能体工具端口：只读检索收藏夹摘要（须 `[agent].allow_favorites = true`）。
    fn search_favorites_summary(
        &self,
        _account_id: &str,
        _query: &str,
        _limit: usize,
    ) -> Result<String, String> {
        Err("当前宿主未接入收藏夹只读工具".to_string())
    }
}

/// 模型调用失败的中立结构（由宿主把 `LlmRunner` 的 `RunnerError` 转换进来，避免状态机耦合具体 runner）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFailure {
    /// 稳定小写类别（如 `auth` / `rate_limit` / `quota` / `timeout` / `network` / `context_length` / `invalid_response` / `cancelled` 等）。
    pub kind: String,
    /// 已脱敏、可直接给用户看的中文原因（绝不包含 API key）。
    pub message: String,
}

impl SessionFailure {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

/// 模型任务用途（内部追踪与外部执行器识别用）。
#[derive(Debug, Clone)]
pub enum LlmPurpose {
    Reply,
    MoodJudge { scope: MemoryScope, generation: u64 },
}

/// 候选回复投递方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateMode {
    Live,
    Draft,
    DryRun,
}

/// 投递回执（宿主完成实际物理动作后回传给状态机）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliverReceipt {
    pub seq: Option<u64>,
    pub draft_id: Option<u64>,
}

/// 投递候选关联的源消息与触发批次元信息（宿主执行 `DeliverCandidate` 时用于写草稿来源字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryInfo {
    pub account_id: String,
    pub source_conversation: String,
    /// 源会话是否为群（区别于 `group_target` 重定向后的投递目标形态）。
    pub source_is_group: bool,
    pub table: String,
    pub incoming_text: String,
    pub msg_key: Option<String>,
    pub trigger_keys: Vec<String>,
    pub trigger_texts: Vec<String>,
    pub speaker_label: String,
    /// 若候选来自模型生成，对应的模型耗时（毫秒），规则/兜底为 `None`；写入 `Draft.llm_ms` 用。
    pub llm_ms: Option<u64>,
    /// 多气泡精确分段列表（仅 >= 2 段时非空），宿主写草稿时持久化到 `Draft.segments`。
    pub segments: Vec<String>,
}

/// 累计运行统计（跨 bot 停启保留，由状态机唯一更新）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStats {
    pub received: u64,
    pub sent: u64,
    pub drafted: u64,
    pub dry_runs: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// 一条最终决策事件记录（对应协议 `decision` 事件的语义，统计已在状态机内同步记好）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDecision {
    pub action: String,
    pub source: String,
    pub target: Option<String>,
    pub table: String,
    pub text: String,
    pub reply: Option<String>,
    pub reason: Option<String>,
    pub llm_ms: Option<u64>,
    pub seq: Option<u64>,
    pub msg_key: Option<String>,
    pub trigger_keys: Vec<String>,
    pub job_id: Option<u64>,
    pub draft_id: Option<u64>,
    pub context: Option<ContextPlanStats>,
    pub failure: Option<SessionFailure>,
    /// 智能体工具循环实际推理步数（未启用或未触发工具时为 `None`，不改变既有 JSON 键）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_steps: Option<u32>,
    /// 本轮智能体实际调用过的工具名列表（仅记工具名，不记参数或查询结果，防隐私泄露）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools_used: Vec<String>,
}

/// 状态机对外发出的副作用指令（全部由宿主执行；执行结果通过 `SessionEvent` 喂回）。
#[derive(Debug, Clone)]
pub enum Effect {
    /// 交给宿主模型执行器调用 `LlmRunner`（结果回来后以 `SessionEvent::LlmFinished { job_id, .. }` 喂回）。
    CallLlm {
        session_key: SessionKey,
        job_id: u64,
        epoch: u64,
        purpose: LlmPurpose,
        request: CompletionRequest,
    },
    /// 请求取消某个尚未完成的模型调用（宿主对对应 `CancelFlag` 调 `cancel()`，并丢弃后续返回）。
    CancelLlm { job_id: u64 },
    /// 交给宿主执行候选投递：Live 走真发内核 / Draft 入待审批库 / DryRun 不执行外部发送。
    /// 无论哪种方式，宿主完成后都必须以 `SessionEvent::DeliverFinished` 回执（Draft 把新草稿 id 放 `receipt.draft_id`）。
    DeliverCandidate {
        session_key: SessionKey,
        job_id: u64,
        epoch: u64,
        target: String,
        text: String,
        source_code: String,
        mode: CandidateMode,
    },
    /// 终态决策已确定且状态与统计已更新，宿主只需广播 / 输出（直接转成 `decision` 事件 JSON）。
    EmitDecision(SessionDecision),
}

/// 状态机输入事件（`now` 单调时钟供合并窗口与冷却计算，`now_unix` 供消息时间标注与心情衰减）。
///
/// `ConfigUpdated` 按公开契约携带完整 `BotConfig`（含多个子表配置），跨线程投递时外层
/// `SupervisorCmd::Event` 已经 `Box` 包装，保持值类型字段让调用方写法不变。
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SessionEvent {
    Incoming {
        item: InboundItem,
        now: Instant,
        now_unix: i64,
    },
    Tick {
        now: Instant,
        now_unix: i64,
    },
    LlmFinished {
        job_id: u64,
        result: Result<CompletionResponse, SessionFailure>,
        now: Instant,
        now_unix: i64,
    },
    DeliverFinished {
        job_id: u64,
        result: Result<DeliverReceipt, String>,
        now: Instant,
        now_unix: i64,
    },
    SetRunning {
        running: bool,
        live: Option<bool>,
    },
    ConfigUpdated {
        config: BotConfig,
    },
    /// 人工批准分段草稿后，首段已同步发出，剩余气泡交给状态机按打字间隔非阻塞补发。
    ApprovedSegments {
        session_key: SessionKey,
        target: String,
        source_code: String,
        segments: Vec<String>,
        is_group: bool,
        now: Instant,
    },
}

/// `bot_test` 门禁预判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewGate {
    pub would_trigger: bool,
    pub blocked_by: Option<String>,
    pub reason: Option<String>,
}

/// `bot_test` 纯上下文预览结果（无副作用）。
#[derive(Debug, Clone)]
pub struct PreviewBundle {
    pub gate: PreviewGate,
    pub plan: ContextPlan,
    /// 命中的确定性规则（若有）：`(回复文本, 来源代码 "exact" | "contains")`。
    pub rule_hit: Option<(String, &'static str)>,
}

// ---------------------------------------------------------------------------
// 私有结构与纯 helper（不暴露给外部 crate）
// ---------------------------------------------------------------------------

/// 连发批次里的一条已清洗消息。
#[derive(Debug, Clone)]
struct BurstEntry {
    item: ContextItem,
    is_group: bool,
    table: String,
    key_string: String,
    speaker_label: String,
    /// 是否属于「直接唤醒」（@我/点名/引用我 或私聊）。主动插话只对非直接唤醒批次掷概率。
    direct_triggered: bool,
    /// 若本条是图片消息（多模态开启时可触发），记录其 `local_id` 以便后续从已读历史行中取出像素。
    image_local_id: Option<String>,
}

/// 一次候选投递共用的会话/批次元信息（模型重试与回执记账复用，绝不重复读库）。
#[derive(Debug, Clone)]
struct DeliveryBase {
    session_key: SessionKey,
    source_conversation: String,
    target: String,
    is_group: bool,
    table: String,
    incoming_text: String,
    msg_key: Option<String>,
    trigger_keys: Vec<String>,
    speaker_label: String,
    trigger_texts: Vec<String>,
    persona_name: String,
    context: Option<ContextPlanStats>,
    agent_steps: Option<u32>,
    tools_used: Vec<String>,
}

/// 候选正文与来源信息。
///
/// `text` 是用于展示/记草稿/写 decision 的可读全文（多气泡时用换行连接）；
/// `segments` 是实际物理发送的气泡列表（单气泡时长度为 1 且与 `text` 相同）。
#[derive(Debug, Clone)]
struct CandidateText {
    text: String,
    segments: Vec<String>,
    source: ReplySource,
    llm_ms: Option<u64>,
    failure: Option<SessionFailure>,
}

impl CandidateText {
    fn single(
        text: String,
        source: ReplySource,
        llm_ms: Option<u64>,
        failure: Option<SessionFailure>,
    ) -> Self {
        Self {
            segments: vec![text.clone()],
            text,
            source,
            llm_ms,
            failure,
        }
    }

    fn segmented(
        text: String,
        segments: Vec<String>,
        source: ReplySource,
        llm_ms: Option<u64>,
        failure: Option<SessionFailure>,
    ) -> Self {
        let text = if segments.len() > 1 {
            segments.join("\n")
        } else {
            text
        };
        Self {
            text,
            segments,
            source,
            llm_ms,
            failure,
        }
    }
}

/// 在飞的多气泡分段计划（仅 Live 模式使用；Draft/DryRun 一次性投递汇总文本）。
///
/// 逐气泡串行推进的好处：
/// - 每个气泡各自走 `execute_send`，白名单、护栏、限流逐条生效；
/// - 等待间隔只记在 `next_segment_due`，由 50ms Tick 触发，不阻塞 engine 主线程；
/// - `segment_plan` 存在期间 `flush_session` 不会启动新批次，别人的回复不会插进我们两条气泡中间。
#[derive(Debug, Clone)]
struct SegmentPlan {
    segments: Vec<String>,
    next_idx: usize,
    base: DeliveryBase,
    source: ReplySource,
    llm_ms: Option<u64>,
    failure: Option<SessionFailure>,
}

/// 已批准的多段草稿里还没发完的后续气泡批次（首段由 `bot_approve` 同步发出拿 seq，余下交给这里非阻塞发）。
#[derive(Debug)]
struct ApprovedBatch {
    session_key: SessionKey,
    target: String,
    source_code: String,
    segments: Vec<String>,
    next_idx: usize,
    is_group: bool,
}

#[derive(Debug)]
struct ApprovedInflight {
    job_id: u64,
    session_key: SessionKey,
    target: String,
    is_group: bool,
    text: String,
}

/// 已交给宿主的在飞投递元数据（每会话单槽）。
#[derive(Debug, Clone)]
struct DeliveryMeta {
    job_id: u64,
    base: DeliveryBase,
    cand: CandidateText,
    mode: CandidateMode,
}

/// 组装上下文时的快照，供 `context_length` 紧预算重试原样复用（避免重读库混入更新的消息）。
#[derive(Debug, Clone)]
struct ReplyContextSnapshot {
    persona: String,
    title: String,
    is_group: bool,
    history_items: Vec<ContextItem>,
    batch_items: Vec<ContextItem>,
    state_input: Option<StateBlockInput>,
    builder_cfg: BuilderConfig,
    /// 本轮已成功读取并编号的图片 data URL（紧预算重试时原样继续携带，防止重试丢图失忆）。
    images: Vec<String>,
}

/// 单轮智能体 ReAct 工具循环的运行态（随 `PendingReply` 在多步 `CallLlm` 之间流转）。
#[derive(Debug, Default)]
struct AgentLoopState {
    messages: Vec<ChatMessage>,
    steps: usize,
    tool_calls_count: usize,
    tools_used: Vec<String>,
    seen_calls: std::collections::BTreeSet<String>,
    elapsed_ms_total: u64,
    forced_synthesis: bool,
}

/// 在飞 LLM 回复任务上下文。
#[derive(Debug)]
struct PendingReply {
    epoch: u64,
    attempt: u8,
    reply_ctx: ReplyContextSnapshot,
    base: DeliveryBase,
    llm_settings: LlmSettings,
    /// 本批原始触发条目：用于 `follow_up_mode = "steer"` 打断时原样并回队列头部重算。
    batch_entries: Vec<BurstEntry>,
    /// 启用 `[agent]` 时跟踪多步工具调用对话历史与预算。
    agent: Option<AgentLoopState>,
}

/// `tracked_llm` 总表条目：回复任务与后台心情判断任务共用 `job_id` 命名空间但互不影响。
#[derive(Debug)]
enum TrackedLlmJob {
    // Box 存放大型上下文快照，避免与轻量 MoodJudge 变体形成 large_enum_variant 尺寸差。
    Reply(Box<PendingReply>),
    MoodJudge { scope: MemoryScope, generation: u64 },
}

struct MoodJudgeInput {
    session_key: SessionKey,
    is_group: bool,
    source_conversation: String,
    persona_name: String,
    speaker_label: String,
    user_texts: Vec<String>,
    reply_text: String,
    now_unix: i64,
}

struct SessionState {
    epoch: u64,
    pending_burst: Vec<BurstEntry>,
    pending_since: Option<Instant>,
    pending_due: Option<Instant>,
    seen_keys: HashMap<String, Instant>,
    syn_seq: u64,
    active_reply_job: Option<u64>,
    active_delivery: Option<DeliveryMeta>,
    fallback_idx: usize,
    /// 多气泡分段中的在飞计划（None = 当前没有多气泡链在跑）。
    segment_plan: Option<SegmentPlan>,
    next_segment_due: Option<Instant>,
    /// 等待投递单槽空闲的指令回复（指令立即执行本地逻辑，发送排队不覆盖在飞投递）。
    pending_immediate: VecDeque<(DeliveryBase, CandidateText)>,
    /// `/new` 设置的短期上下文起点 Unix 秒：背景历史只保留 `create_time > context_since_unix` 的行。
    context_since_unix: i64,
    /// `/persona` 会话级临时切换的人设预设名（None = 用配置默认）。
    persona_choice: Option<String>,
    /// `/model` 会话级临时切换的回复模型名（None = 用 `[llm].model`）。
    model_override: Option<String>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            epoch: 1,
            pending_burst: Vec::new(),
            pending_since: None,
            pending_due: None,
            seen_keys: HashMap::new(),
            syn_seq: 0,
            active_reply_job: None,
            active_delivery: None,
            fallback_idx: 0,
            segment_plan: None,
            next_segment_due: None,
            pending_immediate: VecDeque::new(),
            context_since_unix: 0,
            persona_choice: None,
            model_override: None,
        }
    }
}

struct GateRejection {
    /// `bot_test` 预览里的机器可读 `blocked_by` 标识。
    code: &'static str,
    reason: String,
}

struct CommandContext {
    key: MessageKey,
    key_string: String,
    session_key: SessionKey,
    source_conversation: String,
    reply_target: String,
    is_group: bool,
    table: String,
    raw_text: String,
    speaker_label: String,
    speaker_wxid: Option<String>,
    now_unix: i64,
}

struct SkipMeta {
    target: Option<String>,
    table: String,
    text: String,
    msg_key: Option<String>,
    trigger_keys: Vec<String>,
    context: Option<ContextPlanStats>,
    failure: Option<SessionFailure>,
}

fn bump_epoch(session: &mut SessionState) {
    // wrapping_add 后避开 0，保证 epoch 永远是非零单调递增序列（除极端 2^64 次回绕外）
    session.epoch = session.epoch.wrapping_add(1).max(1);
}

fn prune_seen_keys(map: &mut HashMap<String, Instant>, now: Instant) {
    map.retain(|_, at| now.saturating_duration_since(*at) < SEEN_KEYS_TTL);
    if map.len() > SEEN_KEYS_CAPACITY {
        let mut entries: Vec<(String, Instant)> =
            map.iter().map(|(k, &t)| (k.clone(), t)).collect();
        entries.sort_by_key(|(_, t)| *t);
        let excess = entries.len() - SEEN_KEYS_CAPACITY;
        for (k, _) in entries.into_iter().take(excess) {
            map.remove(&k);
        }
    }
}

fn memory_scope_for(account_id: &str, source_conversation: &str, is_group: bool) -> MemoryScope {
    if is_group {
        MemoryScope::group(account_id, source_conversation)
    } else {
        MemoryScope::private(account_id, source_conversation)
    }
}

/// 会话展示表名兜底：优先用源会话/消息自带的非空表名，缺失时再按会话 id 计算 md5 表名。
fn fallback_table_name(msg_table: &str, source_conversation: &str) -> String {
    if !msg_table.trim().is_empty() {
        return msg_table.trim().to_string();
    }
    if source_conversation.starts_with("Msg_") {
        source_conversation.to_string()
    } else {
        wxlink_message::table_of(source_conversation)
    }
}

fn build_message_key(
    session: &mut SessionState,
    source_conversation: &str,
    msg: &WatchedMessage,
) -> MessageKey {
    let table = fallback_table_name(&msg.table, source_conversation);
    let db = msg.db.trim();
    let local_id = msg.local_id.trim();
    if !db.is_empty() && !local_id.is_empty() {
        MessageKey::new(db, table, local_id)
    } else {
        // 缺 (db, local_id) 时外部快照无法按三元组去重：用会话内单调序号合成非空 key，
        // 保证 `MessageKey` 始终有效，绝不拿空串当 key 把无关历史误判成同一轮。
        session.syn_seq = session.syn_seq.wrapping_add(1).max(1);
        let syn_local = format!(
            "{source_conversation}|{}|{}",
            msg.create_time, session.syn_seq
        );
        MessageKey::new("syn", table, syn_local)
    }
}

fn clean_wxid_candidate(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("id=") && !s.chars().any(char::is_whitespace))
        .map(str::to_string)
}

fn display_label_from_name(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !wxlink_message::is_opaque_id_label(s))
        .unwrap_or(ANONYMOUS)
        .to_string()
}

fn resolve_reply_target_for(
    config: &BotConfig,
    source_conversation: &str,
    is_group: bool,
) -> String {
    if is_group {
        if let Some(g) = config
            .group_target
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
        {
            return g.to_string();
        }
    }
    source_conversation.to_string()
}

/// 配置层门禁（线上 `Incoming` 与 `build_preview` 共用同一份顺序与文案）。
/// 静音/人工接管/群冷却属于运行时 `RuntimeGate` 状态，由线上在调用本函数后继续检查。
/// 把 `FailureKind` 的小写机器码翻成用户看得懂的中文类别，拼进 `reason` 时不再出现英文代码。
fn failure_kind_label(kind: &str) -> &str {
    match kind {
        "network" | "connect" => "网络连接",
        "timeout" => "超时",
        "auth" => "密钥或权限",
        "rate_limit" => "接口限流",
        "quota" => "配额耗尽",
        "circuit_open" => "熔断冷却",
        "context_length" => "上下文超长",
        "content_filter" => "内容审核拦截",
        "bad_request" => "请求参数被拒",
        "server" => "平台服务端错误",
        "invalid_response" => "返回内容异常",
        "cancelled" => "已取消",
        "disabled" => "模型未启用",
        other => other,
    }
}

fn check_config_gates(
    config: &BotConfig,
    source_conversation: &str,
    reply_target: &str,
    is_group: bool,
    msg: &WatchedMessage,
    check_allow: bool,
) -> Result<(), GateRejection> {
    if is_sender_ignored(config.ignore_senders_for(source_conversation), msg) {
        return Err(GateRejection {
            code: "ignore_senders",
            reason: "发送者在忽略列表 (ignore_senders)".to_string(),
        });
    }
    if is_group && !config.reply_in_group_for(source_conversation) {
        return Err(GateRejection {
            code: "reply_in_group",
            reason: "群聊未开启自动回复".to_string(),
        });
    }
    if is_group
        && config.reply_in_group_only_at_for(source_conversation)
        && !group_message_triggered_for(config, source_conversation, msg)
    {
        return Err(GateRejection {
            code: "group_only_at",
            reason: "群聊仅回复 @我 / 点名 / 引用".to_string(),
        });
    }
    if check_allow && !config.allow.iter().any(|a| a == "*" || a == reply_target) {
        return Err(GateRejection {
            code: "allow",
            reason: format!("{reply_target} 不在发送白名单里"),
        });
    }
    Ok(())
}

/// 叠加 `[sessions."<源会话>"]` 的人设覆盖，规则与 `responder.rs` 的 `session_llm_settings` 一致。
fn effective_llm_settings_for(
    config: &BotConfig,
    source_conversation: &str,
) -> Option<LlmSettings> {
    config.llm.as_ref().map(|base| {
        let mut eff = base.clone();
        // 顶层默认预设先替换 system_prompt/persona_extra，再叠会话级显式覆盖
        if let Some(def_name) = config
            .persona
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(preset) = config.personas.get(def_name) {
                eff.system_prompt = preset.system_prompt.clone();
                eff.persona_extra = preset.persona_extra.clone();
            }
        }
        if let Some(session) = config.session(source_conversation) {
            if let Some(prompt) = &session.system_prompt {
                eff.system_prompt = prompt.clone();
            }
            if let Some(extra) = session
                .persona_extra
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                let base_extra = eff.persona_extra.trim();
                eff.persona_extra = if base_extra.is_empty() {
                    extra.to_string()
                } else {
                    format!("{base_extra}\n{extra}")
                };
            }
        }
        eff
    })
}

/// 在配置层人设基础上叠加本会话 `/persona` 临时切换的预设（若预设仍存在）。
fn apply_runtime_persona_choice(
    mut eff: LlmSettings,
    choice: Option<&str>,
    config: &BotConfig,
) -> LlmSettings {
    if let Some(name) = choice.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(preset) = config.personas.get(name) {
            eff.system_prompt = preset.system_prompt.clone();
            eff.persona_extra = preset.persona_extra.clone();
        }
    }
    eff
}

fn persona_and_builder_cfg(
    config: &BotConfig,
    eff: Option<&LlmSettings>,
    now_unix: Option<i64>,
) -> (String, BuilderConfig, String) {
    let mut persona = eff.map(compose_persona).unwrap_or_default();
    if eff.is_some_and(|l| l.enabled) && config.segmented_reply.enable {
        persona.push_str(crate::persona::SEGMENTED_ADDENDUM);
    }
    // 自定义 system_prompt 非空时关闭旧名替换（与 `llm_bridge::context_config` 一致）；
    // 未启用内置人设但配置了空 system_prompt 时仍用内置名替换旧称。
    let identity_name = match &eff {
        Some(s) if !s.system_prompt.trim().is_empty() => String::new(),
        _ => crate::persona::NAME.to_string(),
    };
    let builder_cfg = BuilderConfig {
        max_tokens: eff
            .map(|l| l.context_tokens)
            .unwrap_or(DEFAULT_PLAIN_CONTEXT_TOKENS),
        max_output_tokens: eff
            .map(|l| l.max_tokens)
            .unwrap_or(DEFAULT_PLAIN_MAX_OUTPUT_TOKENS),
        recent_full: eff
            .map(|l| l.context_recent)
            .unwrap_or(DEFAULT_PLAIN_RECENT_FULL),
        identity_name: identity_name.clone(),
        now_unix,
        ..Default::default()
    };
    (persona, builder_cfg, identity_name)
}

#[allow(clippy::too_many_arguments)]
fn match_rule_text_compiled(
    rules: &RuleSet,
    regex_rules: &[(Regex, String)],
    current_text: &str,
    speaker_label: &str,
    target: &str,
    now_unix: i64,
    use_llm: bool,
) -> Option<(String, ReplySource)> {
    let local = (now_unix + wxlink_common::time::local_offset_secs()).rem_euclid(86400);
    let time_str = format!("{:02}:{:02}", local / 3600, (local % 3600) / 60);

    if let Some(r) = rules.match_exact(current_text) {
        let vars = TemplateVars {
            sender: speaker_label,
            text: current_text,
            target,
            time: &time_str,
            matched: current_text,
            groups: &[],
        };
        let rendered = vars.render(r);
        if !rendered.is_empty() {
            return Some((rendered, ReplySource::Exact));
        }
    }

    for (re, tpl) in regex_rules {
        if let Some(caps) = re.captures(current_text) {
            let matched = caps.get(0).map(|m| m.as_str()).unwrap_or(current_text);
            let groups: Vec<String> = caps
                .iter()
                .skip(1)
                .map(|g| g.map(|m| m.as_str().to_string()).unwrap_or_default())
                .collect();
            let vars = TemplateVars {
                sender: speaker_label,
                text: current_text,
                target,
                time: &time_str,
                matched,
                groups: &groups,
            };
            let rendered = vars.render(tpl);
            if !rendered.is_empty() {
                return Some((rendered, ReplySource::Regex));
            }
        }
    }

    let contains_ok = if use_llm {
        current_text.chars().count() <= SHORT_CONTAINS_MAX_CHARS
    } else {
        true
    };
    if contains_ok {
        if let Some(r) = rules.match_contains(current_text) {
            let vars = TemplateVars {
                sender: speaker_label,
                text: current_text,
                target,
                time: &time_str,
                matched: current_text,
                groups: &[],
            };
            let rendered = vars.render(r);
            if !rendered.is_empty() {
                return Some((rendered, ReplySource::Contains));
            }
        }
    }
    None
}

/// `wake_prefixes` 门禁：未配前缀时恒放行；配了前缀后，带唤醒前缀或命中本地规则的消息放行。
///
/// `rules` 由调用方传入已编译缓存的规则表，绝不在每条入站消息里临时构建 `RuleSet`。
fn wake_gate_pass(
    config: &BotConfig,
    regex_rules: &[(Regex, String)],
    rules: &RuleSet,
    raw_body: &str,
) -> bool {
    if !config.wake_prefixes.iter().any(|w| !w.trim().is_empty()) {
        return true;
    }
    let t = raw_body.trim();
    if config
        .wake_prefixes
        .iter()
        .any(|w| !w.trim().is_empty() && t.starts_with(w.trim()))
    {
        return true;
    }
    // 本地确定性规则（精确/包含/正则）是主人显式配置的触发器，不要求唤醒前缀。
    if rules.match_exact(t).is_some() || rules.match_contains(t).is_some() {
        return true;
    }
    regex_rules.iter().any(|(re, _)| re.is_match(t))
}

fn build_reply_completion_request(
    s: &LlmSettings,
    messages: Vec<ChatMessage>,
) -> CompletionRequest {
    build_reply_completion_request_with_tools(s, messages, Vec::new())
}

fn build_reply_completion_request_with_tools(
    s: &LlmSettings,
    messages: Vec<ChatMessage>,
    tools: Vec<wxlink_ai::llm::ToolDefinition>,
) -> CompletionRequest {
    let has_tools = !tools.is_empty();
    CompletionRequest {
        model: s.model.clone(),
        messages,
        max_tokens: s.max_tokens,
        temperature: Some(s.temperature),
        stream: true,
        json_mode: false,
        include_usage: true,
        strip_images_on_reject: true,
        tool_choice: has_tools.then(|| "auto".to_string()),
        strip_tools_on_reject: has_tools,
        tools,
        top_p: s.top_p,
        presence_penalty: s.presence_penalty,
        timeout_total: Duration::from_secs(s.timeout_secs.max(1)),
    }
}

/// 两遍借用迭代取第 `fallback_idx` 个非空白兜底项（取模后），只分配最终选中的那 1 个 String。
/// 列表全为空白时返回 `None`，与旧 `clean_fallback_list` 后判空的语义一致。
fn pick_trimmed_fallback(list: &[String], fallback_idx: usize) -> Option<String> {
    let n = list.iter().filter(|s| !s.trim().is_empty()).count();
    if n == 0 {
        return None;
    }
    list.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .nth(fallback_idx % n)
        .map(str::to_owned)
}

/// 纯函数 `bot_test` 预览：不修改任何会话状态、不读全局记忆、不推进兜底轮换、不发微信。
#[allow(clippy::too_many_arguments)]
pub fn build_preview(
    config: &BotConfig,
    target: &str,
    sender_wxid: Option<&str>,
    sender_name: Option<&str>,
    text: &str,
    is_group: bool,
    history_rows: &[MessageRow],
    state: Option<StateBlockInput>,
    now_unix: i64,
) -> PreviewBundle {
    let target_trimmed = target.trim();
    // target 为空时是「只传 text 试人设」的沙盒模式：用占位名查会话覆盖（自然落到全局配置），
    // 并跳过 allow 白名单（不把沙盒输入误判为白名单外目标）。
    let lookup_target = if target_trimmed.is_empty() {
        "preview"
    } else {
        target_trimmed
    };
    let reply_target = resolve_reply_target_for(config, target_trimmed, is_group);

    let preview_table = if target_trimmed.is_empty() {
        wxlink_message::table_of("preview")
    } else {
        fallback_table_name("", target_trimmed)
    };

    // 构造合成消息复用与线上一致的 ignore_senders / group_message_triggered_for 判据。
    // 预览没有原始 at_users XML 与 own_wxid，因此 @ 判定只覆盖 `notify@all` 等合成文本外信息缺省的情况。
    let synth_msg = WatchedMessage {
        db: "preview".to_string(),
        table: preview_table.clone(),
        local_id: "__preview_current__".to_string(),
        sender_id: "preview".to_string(),
        is_self: false,
        local_type: 1,
        create_time: now_unix,
        kind: "text".to_string(),
        text: text.to_string(),
        group_sender: if is_group {
            sender_wxid.map(str::to_string)
        } else {
            None
        },
        sender_name: sender_name.map(str::to_string),
        at_users: Vec::new(),
        own_wxid: None,
        sender_wxid: sender_wxid.map(str::to_string),
        quote_sender: None,
        quote_text: None,
        server_id: None,
        revoke_target_id: None,
    };

    let regex_rules = build_regex_rules(config);
    let safety = SafetyFilter::new(&config.safety).ok();
    let cmd_req = parse_command(text, &config.command_prefix);
    let body_for_match = config.strip_wake_prefix(text);

    let gate = if let Some(cmd) = &cmd_req {
        let allow_ok = target_trimmed.is_empty()
            || config.allow.iter().any(|a| a == "*" || a == &reply_target);
        if !allow_ok {
            PreviewGate {
                would_trigger: false,
                blocked_by: Some("allow".to_string()),
                reason: Some(format!(
                    "{reply_target} 不在发送白名单里（指令同样受 allow 约束）"
                )),
            }
        } else {
            let extra = match cmd {
                CommandRequest::Help | CommandRequest::Sid => "",
                _ => "；该指令依赖运行中会话状态，线上才会执行，预览不修改会话/记忆",
            };
            PreviewGate {
                would_trigger: true,
                blocked_by: None,
                reason: Some(format!("斜杠指令本地执行（不调用模型、不耗配额）{extra}")),
            }
        }
    } else {
        match check_config_gates(
            config,
            lookup_target,
            &reply_target,
            is_group,
            &synth_msg,
            !target_trimmed.is_empty(),
        ) {
            Ok(()) => {
                // 与 wake_gate_pass 内部首行判空完全一致：未配有效唤醒前缀时门禁恒放行，不构建 RuleSet。
                let wake_ok = if !config.wake_prefixes.iter().any(|w| !w.trim().is_empty()) {
                    true
                } else {
                    let preview_rules = RuleSet::for_target(config, lookup_target);
                    wake_gate_pass(config, &regex_rules, &preview_rules, text)
                };
                if !wake_ok {
                    PreviewGate {
                        would_trigger: false,
                        blocked_by: Some("wake_prefix".to_string()),
                        reason: Some("未以唤醒前缀开头（wake_prefixes 已启用）".to_string()),
                    }
                } else if safety
                    .as_ref()
                    .is_some_and(|f| f.input_block_hit(text).is_some())
                {
                    PreviewGate {
                        would_trigger: false,
                        blocked_by: Some("input_block".to_string()),
                        reason: Some("命中入站屏蔽词（safety.input_block_words）".to_string()),
                    }
                } else {
                    let reason = if target_trimmed.is_empty() {
                        "沙盒预览（未指定 target）：已跳过 allow 白名单；运行时静音/人工接管/群冷却请查看 bot_status"
                            .to_string()
                    } else {
                        "配置层门禁通过（预览不检查运行时静音/人工接管/群冷却，请结合 bot_status 查看）"
                            .to_string()
                    };
                    PreviewGate {
                        would_trigger: true,
                        blocked_by: None,
                        reason: Some(reason),
                    }
                }
            }
            Err(g) => PreviewGate {
                would_trigger: false,
                blocked_by: Some(g.code.to_string()),
                reason: Some(g.reason),
            },
        }
    };

    let history_items: Vec<ContextItem> = history_rows
        .iter()
        .filter_map(|r| ContextItem::from_row(r, &preview_table, None))
        .collect();
    let cur_item = ContextItem::new(
        MessageKey::new("preview", &preview_table, "__preview_current__"),
        Speaker::new(
            clean_wxid_candidate(sender_wxid),
            display_label_from_name(sender_name),
        ),
        false,
        body_for_match.to_string(),
        now_unix,
    );
    let batch = vec![cur_item];

    let eff_llm = effective_llm_settings_for(config, lookup_target);
    let (persona, builder_cfg, _identity_name) =
        persona_and_builder_cfg(config, eff_llm.as_ref(), Some(now_unix));
    let plan = build_context(&ContextRequest {
        persona: &persona,
        is_group,
        group_title: "",
        peer_title: "",
        history: &history_items,
        batch: &batch,
        state: state.as_ref(),
        cfg: &builder_cfg,
    });

    // 预览与线上走同一份规则优先级；纯函数绝不推进 fallbacks 轮换下标。
    let use_llm = config.llm.as_ref().is_some_and(|l| l.enabled);
    let rule_hit = match cmd_req {
        Some(CommandRequest::Help) => Some((
            help_text(&config.command_prefix, config.is_admin(sender_wxid)),
            "command",
        )),
        Some(CommandRequest::Sid) => Some((
            format!("会话 ID：{lookup_target}\n投递目标：{reply_target}"),
            "command",
        )),
        Some(_) => None,
        None => {
            // 只有非指令文本才会读规则表；指令分支不构建 RuleSet。
            let rules = RuleSet::for_target(config, lookup_target);
            let speaker_disp = display_label_from_name(sender_name);
            match_rule_text_compiled(
                &rules,
                &regex_rules,
                &plan.current_text,
                &speaker_disp,
                &reply_target,
                now_unix,
                use_llm,
            )
            .map(|(t, src)| (t, src.code()))
        }
    };

    PreviewBundle {
        gate,
        plan,
        rule_hit,
    }
}

/// 按会话隔离的决策状态机。所有方法只由拥有它的单一线程（`BotSupervisor` 线程）顺序调用。
pub struct SessionManager {
    config: BotConfig,
    history: Arc<dyn HistorySource>,
    mood_store: MoodStore,
    running: bool,
    live: bool,
    /// 常驻运行时门控：跨停启与配置热重载保留，防止静音/接管丢失或自消息回声误触发接管。
    gate: RuntimeGate,
    stats: SessionStats,
    last_context: Option<ContextPlanStats>,
    next_job_id: u64,
    sessions: HashMap<SessionKey, SessionState>,
    /// `/new`、`/persona`、`/model` 覆盖或配置清理发生变更时递增，供监督器据此落盘。
    overrides_revision: u64,
    /// 所有尚未回执的模型调用（Reply + MoodJudge）按 `job_id` 索引：不在表里的迟到/重复回执一律丢弃。
    tracked_llm: HashMap<u64, TrackedLlmJob>,
    /// 投递 `job_id` -> 所属会话，O(1) 找回单槽 `active_delivery` 做幂等回执。
    deliver_index: HashMap<u64, SessionKey>,
    /// 预编译的正则规则（保持 `BTreeMap` 字典序稳定），配置热重载时重建。
    regex_rules: Vec<(Regex, String)>,
    /// 预编译的内容安全过滤器，配置热重载时重建。
    safety_filter: SafetyFilter,
    /// 默认规则集缓存（`Arc` 克隆只做引用计数加一，避免每批次克隆 BTreeMap 重建 HashMap）。
    default_rules: Arc<RuleSet>,
    /// 有 `keywords`/`contains`/`fallback` 会话覆盖的目标的懒缓存规则表（`ConfigUpdated` 清空）。
    session_rules: HashMap<String, Arc<RuleSet>>,
    /// 主动插话概率与打字间隔共用的伪随机种子状态（测试可固定种子复现）。
    rng_state: u64,
    approved_queue: VecDeque<ApprovedBatch>,
    approved_current: Option<ApprovedBatch>,
    approved_in_flight: Option<ApprovedInflight>,
    approved_next_due: Option<Instant>,
    /// 上次在 `on_tick` 做 `seen_keys` TTL 全量清理的时刻（节流用；None 表示尚未清理过）。
    last_seen_prune: Option<Instant>,
}

fn build_regex_rules(cfg: &BotConfig) -> Vec<(Regex, String)> {
    cfg.regex
        .iter()
        .filter_map(|(k, tpl)| match Regex::new(k) {
            Ok(re) => Some((re, tpl.clone())),
            Err(e) => {
                tracing::warn!(pattern = %k, "忽略非法正则规则（validate 正常会提前拦下）：{e}");
                None
            }
        })
        .collect()
}

fn build_safety_filter(cfg: &BotConfig) -> SafetyFilter {
    SafetyFilter::new(&cfg.safety).unwrap_or_else(|e| {
        tracing::warn!("内容安全过滤配置有误，本轮安全过滤器按空处理：{e}");
        SafetyFilter::default()
    })
}

/// `LlmSettings` 未派生 `PartialEq`（含配额子结构同样未派生），逐字段比较用于热更新失效判断。
/// `legacy_history_turns` 是只兼容解析、不参与运行的历史残留字段，变化不影响在飞语义，故意不比。
fn llm_settings_eq(a: &LlmSettings, b: &LlmSettings) -> bool {
    a.enabled == b.enabled
        && a.base_url == b.base_url
        && a.api_key == b.api_key
        && a.model == b.model
        && a.system_prompt == b.system_prompt
        && a.max_tokens == b.max_tokens
        && a.temperature == b.temperature
        && a.timeout_secs == b.timeout_secs
        && a.context_tokens == b.context_tokens
        && a.context_recent == b.context_recent
        && a.persona_extra == b.persona_extra
        && a.max_reply_chars == b.max_reply_chars
        && a.top_p == b.top_p
        && a.presence_penalty == b.presence_penalty
        && a.fallback_models == b.fallback_models
        && a.price_input == b.price_input
        && a.price_cache_hit == b.price_cache_hit
        && a.price_output == b.price_output
        && a.billing_mode == b.billing_mode
        && a.quota.enabled == b.quota.enabled
        && a.quota.calls_per_hour == b.quota.calls_per_hour
        && a.quota.calls_per_day == b.quota.calls_per_day
        && a.quota.daily_cost == b.quota.daily_cost
}

fn llm_opt_eq(a: Option<&LlmSettings>, b: Option<&LlmSettings>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => llm_settings_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// `RuleSet` 只编译 `keywords`/`contains`/`fallback` 及会话同名覆盖，其余字段变化不应清空规则缓存。
fn rules_cache_inputs_changed(old: &BotConfig, new: &BotConfig) -> bool {
    old.keywords != new.keywords
        || old.contains != new.contains
        || old.fallback != new.fallback
        || old.sessions != new.sessions
}

/// 仅当影响在飞 prompt / 人设 / 回复内容 / 分段语义的字段变化时才取消在飞并清 `segment_plan`。
///
/// 上游仅配置文件 mtime 变化、改 `draft_mode`/`admins`/`command_prefix` 等运行或指令开关时
/// 也会广播 `ConfigUpdated`：这些场景绝不能把正在生成的回复白取消、把发到一半的气泡链吞掉。
/// 未列出的纯门禁/注入/界面开关保守留给下一批入站消息使用新配置即可。
fn affects_inflight_work(old: &BotConfig, new: &BotConfig) -> bool {
    !llm_opt_eq(old.llm.as_ref(), new.llm.as_ref())
        || old.persona != new.persona
        || old.personas != new.personas
        || old.segmented_reply != new.segmented_reply
        || rules_cache_inputs_changed(old, new)
        || old.fallbacks != new.fallbacks
        || old.regex != new.regex
        || old.safety != new.safety
        || old.active_reply != new.active_reply
        || old.multimodal != new.multimodal
}

fn initial_rng_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678_9abc_def0);
    let seed = nanos ^ 0xA5A5_5A5A_3C3C_C3C3 ^ (std::process::id() as u64).rotate_left(17);
    if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    }
}

impl SessionManager {
    pub fn new(
        config: BotConfig,
        history: Arc<dyn HistorySource>,
        mood_store: MoodStore,
        running: bool,
        live: bool,
    ) -> Self {
        let regex_rules = build_regex_rules(&config);
        let safety_filter = build_safety_filter(&config);
        let default_rules = Arc::new(RuleSet::new(&config));
        Self {
            config,
            history,
            mood_store,
            running,
            live,
            gate: RuntimeGate::default(),
            stats: SessionStats::default(),
            last_context: None,
            next_job_id: 1,
            sessions: HashMap::new(),
            overrides_revision: 0,
            tracked_llm: HashMap::new(),
            deliver_index: HashMap::new(),
            regex_rules,
            safety_filter,
            default_rules,
            session_rules: HashMap::new(),
            rng_state: initial_rng_seed(),
            approved_queue: VecDeque::new(),
            approved_current: None,
            approved_in_flight: None,
            approved_next_due: None,
            last_seen_prune: None,
        }
    }

    /// 指定伪随机种子（确定性回放与测试用；不影响白名单、配额或冷却门禁）。
    pub fn set_rng_seed(&mut self, seed: u64) {
        self.rng_state = if seed == 0 { 1 } else { seed };
    }

    pub fn handle_event(&mut self, event: SessionEvent) -> Vec<Effect> {
        match event {
            SessionEvent::Incoming {
                item,
                now,
                now_unix,
            } => self.on_incoming(item, now, now_unix),
            SessionEvent::Tick { now, now_unix } => self.on_tick(now, now_unix),
            SessionEvent::LlmFinished {
                job_id,
                result,
                now,
                now_unix,
            } => self.on_llm_finished(job_id, result, now, now_unix),
            SessionEvent::DeliverFinished {
                job_id,
                result,
                now,
                now_unix,
            } => self.on_deliver_finished(job_id, result, now, now_unix),
            SessionEvent::SetRunning { running, live } => self.on_set_running(running, live),
            SessionEvent::ConfigUpdated { config } => self.on_config_updated(config),
            SessionEvent::ApprovedSegments {
                session_key,
                target,
                source_code,
                segments,
                is_group,
                now,
            } => {
                self.on_approved_segments(session_key, target, source_code, segments, is_group, now)
            }
        }
    }

    pub fn stats(&self) -> SessionStats {
        self.stats
    }

    pub fn last_context(&self) -> Option<ContextPlanStats> {
        self.last_context.clone()
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn live(&self) -> bool {
        self.live
    }

    pub fn config(&self) -> &BotConfig {
        &self.config
    }

    pub fn llm_enabled(&self) -> bool {
        self.config.llm.as_ref().is_some_and(|l| l.enabled)
    }

    pub fn set_muted(&mut self, target: &str, muted: bool) -> bool {
        self.gate.set_muted(target.trim(), muted)
    }

    pub fn muted_targets(&self) -> Vec<String> {
        self.gate.muted_targets()
    }

    pub fn takeovers(&self, now: Instant) -> Vec<(String, u64)> {
        self.gate.peek_takeovers(now)
    }

    pub fn clear_takeover(&mut self, target: &str) -> bool {
        self.gate.clear_takeover(target.trim())
    }

    pub fn mood_store(&self) -> &MoodStore {
        &self.mood_store
    }

    pub fn mood_store_mut(&mut self) -> &mut MoodStore {
        &mut self.mood_store
    }

    /// 查询某个投递 `job_id` 对应的源会话与触发批次元信息（宿主处理 `DeliverCandidate` 时调用，
    /// 用于把 `Draft.msg_key`/`trigger_texts`/`source_conversation`/`account_id` 一起落盘）。
    pub fn delivery_info_for(&self, job_id: u64) -> Option<DeliveryInfo> {
        let key = self.deliver_index.get(&job_id)?;
        let session = self.sessions.get(key)?;
        let meta = session
            .active_delivery
            .as_ref()
            .filter(|m| m.job_id == job_id)?;
        Some(DeliveryInfo {
            account_id: meta.base.session_key.account_id.clone(),
            source_conversation: meta.base.source_conversation.clone(),
            source_is_group: meta.base.is_group,
            table: meta.base.table.clone(),
            incoming_text: meta.base.incoming_text.clone(),
            msg_key: meta.base.msg_key.clone(),
            trigger_keys: meta.base.trigger_keys.clone(),
            trigger_texts: meta.base.trigger_texts.clone(),
            speaker_label: meta.base.speaker_label.clone(),
            llm_ms: meta.cand.llm_ms,
            segments: if meta.cand.segments.len() > 1 {
                meta.cand.segments.clone()
            } else {
                Vec::new()
            },
        })
    }

    /// 草稿被人工批准并真实发送成功后调用（宿主负责执行真发成功后调用）：产生心情/记忆判断 `CallLlm` 指令。
    /// 返回的 `Effect` 由宿主照常执行（通常是 `CallLlm` 给 judge），结果经 `LlmFinished` 喂回由状态机落账。
    ///
    /// # 宿主接线契约
    ///
    /// 本方法**已经**调用了 `gate.record_bot_send`（登记回声与群冷却，防自消息被误判人工接管），
    /// 宿主在调用本方法后**不要再重复调用旧的 `record_sent` / `record_bot_send`**，否则回声队列会重复入队。
    /// 与旧 engine 一致，审批发出不重复累加 `stats.sent`（草稿产生时已计 `drafted`）。
    #[allow(clippy::too_many_arguments)]
    pub fn note_approved_reply_sent(
        &mut self,
        account_id: &str,
        source_conversation: &str,
        is_group: bool,
        speaker_label: &str,
        user_texts: Vec<String>,
        sent_text: &str,
        now: Instant,
        now_unix: i64,
    ) -> Vec<Effect> {
        let send_target = resolve_reply_target_for(&self.config, source_conversation, is_group);
        self.record_bot_send_both(&send_target, source_conversation, sent_text, now, is_group);
        // 分段批准时每个气泡在数据库里是独立一条 is_self 消息：除整段外把每个气泡文本也登记进回声表，
        // 否则只有合并文本命中、单个气泡回库会被误判成主人手动发言而触发 human_takeover。
        if self.config.segmented_reply.enable && sent_text.contains('\n') {
            for bubble in sent_text.lines().map(str::trim).filter(|s| !s.is_empty()) {
                self.record_bot_send_both(&send_target, source_conversation, bubble, now, is_group);
            }
        }

        let skey = SessionKey::new(account_id, source_conversation);
        let persona_name = self.persona_name_for(&skey);
        match self.make_mood_judge_effect(MoodJudgeInput {
            session_key: skey,
            is_group,
            source_conversation: source_conversation.to_string(),
            persona_name,
            speaker_label: speaker_label.to_string(),
            user_texts,
            reply_text: sent_text.to_string(),
            now_unix,
        }) {
            Some(effect) => vec![effect],
            None => Vec::new(),
        }
    }

    // -----------------------------------------------------------------------
    // 事件处理内部实现
    // -----------------------------------------------------------------------

    fn alloc_job_id(&mut self) -> u64 {
        loop {
            let id = self.next_job_id.max(1);
            self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
            if !self.tracked_llm.contains_key(&id) && !self.deliver_index.contains_key(&id) {
                return id;
            }
        }
    }

    fn on_set_running(&mut self, running: bool, live: Option<bool>) -> Vec<Effect> {
        if let Some(l) = live {
            self.live = l;
        }
        self.running = running;
        if running {
            return Vec::new();
        }

        // 停止时只取消「等模型的回复任务」并清掉未触发批次；
        // 已交给宿主的 `active_delivery`、后台心情判断、`gate`、`stats` 全部保留。
        // 未发出的后续多气泡与待批后续分段全部取消（停止即不再继续往微信发新气泡）。
        self.approved_queue.clear();
        self.approved_current = None;
        self.approved_next_due = None;
        let mut keys: Vec<SessionKey> = self.sessions.keys().cloned().collect();
        keys.sort();
        let mut effects = Vec::new();
        for key in keys {
            if let Some(session) = self.sessions.get_mut(&key) {
                session.pending_burst.clear();
                session.pending_since = None;
                session.pending_due = None;
                session.segment_plan = None;
                session.next_segment_due = None;
                session.pending_immediate.clear();
                if let Some(job_id) = session.active_reply_job.take() {
                    bump_epoch(session);
                    let _ = self.tracked_llm.remove(&job_id);
                    effects.push(Effect::CancelLlm { job_id });
                }
            }
        }
        effects
    }

    /// 当前覆盖修订号（仅在影响持久化字段时变化，普通消息/模型回执不会触发落盘）。
    pub fn overrides_revision(&self) -> u64 {
        self.overrides_revision
    }

    fn override_triplet(&self, key: &SessionKey) -> (i64, Option<String>, Option<String>) {
        self.sessions
            .get(key)
            .map(|s| {
                (
                    s.context_since_unix,
                    s.persona_choice.clone(),
                    s.model_override.clone(),
                )
            })
            .unwrap_or((0, None, None))
    }

    /// 导出非默认的会话斜杠覆盖（排序保证确定性落盘内容，不推进任何轮换状态）。
    pub fn export_session_overrides(&self) -> Vec<crate::session_overrides::SessionOverrideEntry> {
        let mut out: Vec<crate::session_overrides::SessionOverrideEntry> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.context_since_unix != 0
                    || s.persona_choice.is_some()
                    || s.model_override.is_some()
            })
            .map(|(k, s)| crate::session_overrides::SessionOverrideEntry {
                account_id: k.account_id.clone(),
                conversation_id: k.conversation_id.clone(),
                context_since_unix: s.context_since_unix,
                persona_choice: s.persona_choice.clone(),
                model_override: s.model_override.clone(),
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.account_id, &a.conversation_id).cmp(&(&b.account_id, &b.conversation_id))
        });
        out
    }

    /// 启动时从持久化恢复覆盖：已删除的人设预设或不在可选列表内的模型立即清成 `None`（不恢复悬空引用）。
    pub fn restore_session_overrides(
        &mut self,
        entries: &[crate::session_overrides::SessionOverrideEntry],
    ) {
        let valid_models = self.model_choices();
        for e in entries {
            if e.conversation_id.trim().is_empty() {
                continue;
            }
            let persona = e
                .persona_choice
                .as_ref()
                .filter(|p| self.config.personas.contains_key(p.as_str()))
                .cloned();
            let model = e
                .model_override
                .as_ref()
                .filter(|m| valid_models.iter().any(|v| v == m.as_str()))
                .cloned();
            let key = SessionKey::new(e.account_id.clone(), e.conversation_id.clone());
            let st = self.sessions.entry(key).or_default();
            st.context_since_unix = e.context_since_unix;
            st.persona_choice = persona;
            st.model_override = model;
        }
        if !entries.is_empty() {
            self.overrides_revision = self.overrides_revision.saturating_add(1);
        }
    }

    fn on_config_updated(&mut self, config: BotConfig) -> Vec<Effect> {
        // 缓存失效按实际参与编译的字段分开判断：mtime 抖动或改展示开关不再重编正则/重建规则表。
        if rules_cache_inputs_changed(&self.config, &config) {
            self.default_rules = Arc::new(RuleSet::new(&config));
            self.session_rules.clear();
        }
        if self.config.regex != config.regex {
            self.regex_rules = build_regex_rules(&config);
        }
        if self.config.safety != config.safety {
            self.safety_filter = build_safety_filter(&config);
        }
        let cancel_inflight = affects_inflight_work(&self.config, &config);
        self.config = config;
        // 热更新删除了人设预设或调整了可选模型列表时，清掉悬空的会话级选择（保留 context_since_unix 游标）。
        // 该清理每次 ConfigUpdated 都照常执行，不受是否取消在飞任务影响。
        let valid_models = self.model_choices();
        let mut overrides_cleaned = false;
        for s in self.sessions.values_mut() {
            if let Some(p) = &s.persona_choice {
                if !self.config.personas.contains_key(p.as_str()) {
                    s.persona_choice = None;
                    overrides_cleaned = true;
                }
            }
            if let Some(m) = &s.model_override {
                if !valid_models.iter().any(|v| v == m.as_str()) {
                    s.model_override = None;
                    overrides_cleaned = true;
                }
            }
        }
        if overrides_cleaned {
            self.overrides_revision = self.overrides_revision.saturating_add(1);
        }
        if !cancel_inflight {
            return Vec::new();
        }
        // 人设/规则/模型配置变了，尚未投递的在飞 LLM 回复作废（bump epoch + 物理取消双保险）；
        // 已发出的 `active_delivery` 不撤回，未触发的 `pending_burst` 留给新配置评估；
        // 多气泡链若还没发完剩余段，剩余段取消，防止换人设后还接着旧人设的话。
        let mut keys: Vec<SessionKey> = self.sessions.keys().cloned().collect();
        keys.sort();
        let mut effects = Vec::new();
        for key in keys {
            if let Some(session) = self.sessions.get_mut(&key) {
                session.segment_plan = None;
                session.next_segment_due = None;
                if let Some(job_id) = session.active_reply_job.take() {
                    bump_epoch(session);
                    let _ = self.tracked_llm.remove(&job_id);
                    effects.push(Effect::CancelLlm { job_id });
                }
            }
        }
        effects
    }

    fn finish_skip(&mut self, meta: SkipMeta, reason: String) -> Vec<Effect> {
        self.stats.skipped += 1;
        vec![Effect::EmitDecision(SessionDecision {
            action: "skipped".to_string(),
            source: "none".to_string(),
            target: meta.target,
            table: meta.table,
            text: meta.text,
            reply: None,
            reason: Some(reason),
            llm_ms: None,
            seq: None,
            msg_key: meta.msg_key,
            trigger_keys: meta.trigger_keys,
            job_id: None,
            draft_id: None,
            context: meta.context,
            failure: meta.failure,
            agent_steps: None,
            tools_used: Vec::new(),
        })]
    }

    fn on_incoming(&mut self, item: InboundItem, now: Instant, now_unix: i64) -> Vec<Effect> {
        // bot 未运行时不处理也不计 received（与「停了就不该计收到处理量」对齐）。
        if !self.running {
            return Vec::new();
        }

        let session_key = item.session_key.clone();
        let source_conversation = session_key.conversation_id.clone();
        let is_group = item.is_group;
        let msg = item.msg;

        let (key, key_string) = {
            let session = self.sessions.entry(session_key.clone()).or_default();
            // 这里不做 TTL 全表 retain（去重查询自带 TTL 判断，过期项不会误判命中），
            // TTL 扫描由 on_tick 每 5s 节流执行；容量硬上限在插入后超限时立即裁剪。
            let mkey = build_message_key(session, &source_conversation, &msg);
            let ks = mkey.as_key_string();
            if session
                .seen_keys
                .get(&ks)
                .is_some_and(|prev| now.saturating_duration_since(*prev) < SEEN_KEYS_TTL)
            {
                // 同一条消息行重复投递：静默忽略，不重复计 received/skipped，不进批次。
                return Vec::new();
            }
            session.seen_keys.insert(ks.clone(), now);
            if session.seen_keys.len() > SEEN_KEYS_CAPACITY {
                prune_seen_keys(&mut session.seen_keys, now);
            }
            (mkey, ks)
        };
        self.stats.received += 1;

        let reply_target = resolve_reply_target_for(&self.config, &source_conversation, is_group);

        // is_self 必须在类型门禁之前处理，保证接管与回声去重不遗漏。
        if msg.is_self {
            if msg.kind != "system" {
                let secs = self.config.human_takeover_secs_for(&source_conversation);
                if secs > 0
                    && self
                        .gate
                        .on_self_message(&source_conversation, &msg.text, now, secs)
                {
                    tracing::info!(target = %source_conversation, secs, "检测到人工发送消息，暂停自动回复");
                }
            }
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string),
                    trigger_keys: vec![key.as_key_string()],
                    context: None,
                    failure: None,
                },
                "自己发的消息（防死循环）".to_string(),
            );
        }

        if msg.kind != "text" && msg.kind != "quote" {
            let is_mm_image = msg.kind == "image"
                && self.config.multimodal.enable
                && self.config.multimodal.trigger_on_image;
            if !is_mm_image {
                return self.finish_skip(
                    SkipMeta {
                        target: Some(reply_target),
                        table: msg.table.clone(),
                        text: msg.text.clone(),
                        msg_key: Some(key_string.clone()),
                        trigger_keys: vec![key_string],
                        context: None,
                        failure: None,
                    },
                    format!("非文本消息（{}）", msg.kind),
                );
            }
        }

        let is_image_msg = msg.kind == "image";
        let image_body = format!(
            "（对方发来一张图片{}）",
            if self.config.multimodal.image_only_prompt.trim().is_empty() {
                String::new()
            } else {
                format!("，{}", self.config.multimodal.image_only_prompt.trim())
            }
        );

        let raw_body_owned: String = if is_image_msg {
            image_body.clone()
        } else if msg.kind == "quote" {
            extract_quote_reply_body(&msg.text).trim().to_string()
        } else {
            msg.text.trim().to_string()
        };
        let raw_body = raw_body_owned.as_str();

        let speaker_label = display_label_from_name(msg.sender_name.as_deref());
        let speaker_wxid = clean_wxid_candidate(msg.sender_wxid.as_deref())
            .or_else(|| clean_wxid_candidate(msg.group_sender.as_deref()));

        // 斜杠指令本地立即执行（不进连发合并窗口、不调模型、不受群冷却/仅@门禁拦截），
        // 但**绝不绕过 allow 发送白名单**：allow 未覆盖的目标指令也不会发出去。
        if let Some(cmd) = parse_command(raw_body, &self.config.command_prefix) {
            return self.on_command(
                CommandContext {
                    key,
                    key_string,
                    session_key: session_key.clone(),
                    source_conversation: source_conversation.clone(),
                    reply_target: reply_target.clone(),
                    is_group,
                    table: msg.table.clone(),
                    raw_text: raw_body.to_string(),
                    speaker_label: speaker_label.clone(),
                    speaker_wxid,
                    now_unix,
                },
                cmd,
            );
        }

        if self.safety_filter.input_block_hit(raw_body).is_some() {
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string),
                    trigger_keys: vec![key.as_key_string()],
                    context: None,
                    failure: None,
                },
                "命中入站屏蔽词（safety.input_block_words），本轮保持沉默".to_string(),
            );
        }

        if let Err(g) = check_config_gates(
            &self.config,
            &source_conversation,
            &reply_target,
            is_group,
            &msg,
            true,
        ) {
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string.clone()),
                    trigger_keys: vec![key_string],
                    context: None,
                    failure: None,
                },
                g.reason,
            );
        }

        // 图片消息无法携带文字唤醒前缀；仅在非图片消息上检查 wake_prefixes（规则走缓存不重建）。
        if self.skip_by_wake_prefix(&source_conversation, is_image_msg, raw_body) {
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string.clone()),
                    trigger_keys: vec![key_string],
                    context: None,
                    failure: None,
                },
                "未以唤醒前缀开头（已启用 wake_prefixes）".to_string(),
            );
        }

        // 运行时门禁（静音/人工接管/群冷却）按源会话判定。
        let runtime_reject: Option<String> = if self.gate.is_muted(&source_conversation) {
            Some(format!("会话 {source_conversation} 已手动暂停回复"))
        } else if let Some(rem) = self.gate.takeover_remaining_secs(&source_conversation, now) {
            Some(format!("人工介入暂停中（剩余 {rem} 秒）"))
        } else if is_group {
            self.gate
                .group_cooldown_remaining_secs(
                    &source_conversation,
                    self.config.group_cooldown_secs_for(&source_conversation),
                    now,
                )
                .map(|rem| format!("群聊冷却中（剩余 {rem} 秒）"))
        } else {
            None
        };
        if let Some(reason) = runtime_reject {
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string.clone()),
                    trigger_keys: vec![key_string],
                    context: None,
                    failure: None,
                },
                reason,
            );
        }

        let body = self.config.strip_wake_prefix(raw_body);
        if body.is_empty() || !is_readable(body) {
            return self.finish_skip(
                SkipMeta {
                    target: Some(reply_target),
                    table: msg.table.clone(),
                    text: msg.text.clone(),
                    msg_key: Some(key_string.clone()),
                    trigger_keys: vec![key_string],
                    context: None,
                    failure: None,
                },
                "消息正文为空或不可读，本轮已跳过".to_string(),
            );
        }

        let mentioned_me =
            mentions_me_filtered(&msg, self.config.ignore_at_all_for(&source_conversation))
                || msg.quotes_me();
        let direct_triggered =
            !is_group || group_message_triggered_for(&self.config, &source_conversation, &msg);
        let mut item_ctx = ContextItem::new(
            key,
            Speaker::new(speaker_wxid, speaker_label.clone()),
            false,
            body.to_string(),
            msg.create_time,
        )
        .with_mentioned_me(mentioned_me);
        if let Some(q) = msg
            .quote_text
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            item_ctx = item_ctx.with_quote(q.to_string());
        }

        let key_string_for_meta = item_ctx.key.as_key_string();
        let table_for_entry = msg.table.trim().to_string();
        let entry = BurstEntry {
            item: item_ctx,
            is_group,
            table: table_for_entry,
            key_string: key_string_for_meta,
            speaker_label,
            direct_triggered,
            image_local_id: if is_image_msg {
                Some(msg.local_id.clone())
            } else {
                None
            },
        };

        // steer 插话模式：模型还在生成时来了新消息，取消旧生成、把它正在答的消息并回批次一起重算。
        // 把旧 job 直接从 tracked_llm 摘除，迟到的旧回执回来时会因找不到 job_id 被直接丢弃。
        let steer_cancel: Option<(u64, Vec<BurstEntry>)> = {
            let session = self.sessions.entry(session_key.clone()).or_default();
            if self.config.follow_up_mode == "steer" && session.active_delivery.is_none() {
                if let Some(old_job_id) = session.active_reply_job.take() {
                    bump_epoch(session);
                    let old_entries = match self.tracked_llm.remove(&old_job_id) {
                        Some(TrackedLlmJob::Reply(old)) => old.batch_entries,
                        _ => Vec::new(),
                    };
                    Some((old_job_id, old_entries))
                } else {
                    None
                }
            } else {
                None
            }
        };

        let mut steer_effects = Vec::new();
        let should_flush_now = {
            let session = self.sessions.entry(session_key.clone()).or_default();
            if let Some((old_job_id, old_entries)) = steer_cancel {
                // 把旧在飞批次并回新批最前面（去重 key_string），保证重算时两个问题都在上下文里
                let mut merged: Vec<BurstEntry> =
                    Vec::with_capacity(old_entries.len() + session.pending_burst.len() + 1);
                merged.push(entry);
                merged.extend(old_entries);
                merged.extend(std::mem::take(&mut session.pending_burst));
                let mut seen = std::collections::HashSet::new();
                session.pending_burst = merged
                    .into_iter()
                    .filter(|e| seen.insert(e.key_string.clone()))
                    .collect();
                session.pending_since.get_or_insert(now);
                session.pending_due = Some(now + Duration::from_millis(300));
                steer_effects.push(Effect::CancelLlm { job_id: old_job_id });
                false
            } else {
                session.pending_burst.push(entry);
                // 前一批还在等模型/投递或多气泡分段尚未发完：并入下一批并标记待触发，串行接续。
                if session.active_delivery.is_some()
                    || session.active_reply_job.is_some()
                    || session.segment_plan.is_some()
                {
                    if session.pending_since.is_none() {
                        session.pending_since = Some(now);
                    }
                    session.pending_due = Some(now);
                    false
                } else {
                    if session.pending_since.is_none() {
                        session.pending_since = Some(now);
                    }
                    let start = session.pending_since.unwrap_or(now);
                    let base_due = now + Duration::from_millis(DEFAULT_BURST_WINDOW_MS);
                    let cap_due = start + Duration::from_millis(MAX_BURST_WINDOW_MS);
                    let due = base_due.min(cap_due);
                    // 若队列里已有更早的到期时间（例如 steer 刚设置的 300ms 合并窗口），取 min 保留，
                    // 不能被本条普通消息的 1500ms 窗口往后推迟覆盖。
                    let effective_due = session.pending_due.map_or(due, |old| old.min(due));
                    if now >= effective_due {
                        true
                    } else {
                        session.pending_due = Some(effective_due);
                        false
                    }
                }
            }
        };

        if should_flush_now {
            let mut out = steer_effects;
            out.extend(self.flush_session(&session_key, now, now_unix));
            out
        } else {
            steer_effects
        }
    }

    fn on_tick(&mut self, now: Instant, now_unix: i64) -> Vec<Effect> {
        // 已批准人工分段不受 bot running 开关约束（用户手动点批准时 bot 可能处于停止态）：
        // 但 `SetRunning(false)` 已清空 approved 队列，所以不会把已停止 bot 的自动回复重新拉起来。
        let mut out = self.pump_approved_segments(now);
        if !self.running {
            return out;
        }
        // TTL 清理节流为每 5s 一次：seen_keys 查询自身带 TTL 判断，晚扫不会延长去重有效期。
        let due_seen_prune = self
            .last_seen_prune
            .is_none_or(|last| now.saturating_duration_since(last) >= SEEN_KEYS_PRUNE_INTERVAL);
        if due_seen_prune {
            for session in self.sessions.values_mut() {
                prune_seen_keys(&mut session.seen_keys, now);
            }
            self.last_seen_prune = Some(now);
        }

        // 1) 多气泡下一条到点：优先推进（分段未结束前不开新批次）
        let mut seg_keys: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.segment_plan.is_some()
                    && s.active_delivery.is_none()
                    && s.next_segment_due.is_some_and(|d| now >= d)
            })
            .map(|(k, _)| k.clone())
            .collect();
        seg_keys.sort();
        for k in seg_keys {
            out.extend(self.dispatch_next_segment(&k));
        }

        // 2) 排队中的指令即时回复：投递槽空出来就按序发出
        let mut cmd_keys: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.active_delivery.is_none()
                    && s.segment_plan.is_none()
                    && !s.pending_immediate.is_empty()
            })
            .map(|(k, _)| k.clone())
            .collect();
        cmd_keys.sort();
        for k in cmd_keys {
            let next_item = self.sessions.get_mut(&k).and_then(|s| {
                if s.active_delivery.is_some() || s.segment_plan.is_some() {
                    None
                } else {
                    s.pending_immediate
                        .pop_front()
                        .map(|(b, c)| (s.epoch, b, c))
                }
            });
            if let Some((epoch, b, c)) = next_item {
                out.extend(self.make_deliver_effect(&k, epoch, b, c));
            }
        }

        // 3) 普通连发批次到点触发
        let mut due_keys: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                !s.pending_burst.is_empty()
                    && s.active_delivery.is_none()
                    && s.segment_plan.is_none()
                    && s.active_reply_job.is_none()
                    && s.pending_due.is_some_and(|d| now >= d)
            })
            .map(|(k, _)| k.clone())
            .collect();
        due_keys.sort();

        for key in due_keys {
            out.extend(self.flush_session(&key, now, now_unix));
        }
        out
    }

    /// 只借用字符串切片复刻生效 system_prompt 的覆盖链（基础 llm → 默认 persona 预设 → 会话覆盖 → /persona 临时预设），
    /// 返回其 trim 后是否为空；config.llm 不存在时恒 false（与旧 persona_name_for 的 None 分支一致）。
    /// 这样热路径取人设名不必为判一个空串而克隆整份含 system_prompt/fallback_models 的 LlmSettings。
    fn effective_system_prompt_is_empty(&self, skey: &SessionKey) -> bool {
        let Some(base) = self.config.llm.as_ref() else {
            return false;
        };
        let mut prompt: &str = base.system_prompt.as_str();
        if let Some(def_name) = self
            .config
            .persona
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(preset) = self.config.personas.get(def_name) {
                prompt = preset.system_prompt.as_str();
            }
        }
        if let Some(session) = self.config.session(skey.conversation_id.as_str()) {
            if let Some(p) = session.system_prompt.as_deref() {
                prompt = p;
            }
        }
        if let Some(choice_name) = self
            .sessions
            .get(skey)
            .and_then(|s| s.persona_choice.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(preset) = self.config.personas.get(choice_name) {
                prompt = preset.system_prompt.as_str();
            }
        }
        prompt.trim().is_empty()
    }

    /// 取消某会话当前在飞的回复模型任务（若存在），返回对应的 `CancelLlm` 副作用。
    fn cancel_session_reply_job(&mut self, skey: &SessionKey) -> Vec<Effect> {
        let job_id = self.sessions.get_mut(skey).and_then(|s| {
            let id = s.active_reply_job.take()?;
            bump_epoch(s);
            Some(id)
        });
        if let Some(job_id) = job_id {
            self.tracked_llm.remove(&job_id);
            vec![Effect::CancelLlm { job_id }]
        } else {
            Vec::new()
        }
    }

    fn active_persona_label(&self, skey: &SessionKey) -> String {
        let session = self.sessions.get(skey);
        if let Some(choice) = session
            .and_then(|s| s.persona_choice.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            return format!("{choice}（本会话临时切换）");
        }
        if let Some(def) = self
            .config
            .persona
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("{def}（默认预设）");
        }
        if self
            .config
            .session(&skey.conversation_id)
            .and_then(|s| s.system_prompt.as_deref())
            .is_some_and(|p| !p.trim().is_empty())
        {
            return "会话专属 system_prompt".to_string();
        }
        if self
            .config
            .llm
            .as_ref()
            .is_some_and(|l| !l.system_prompt.trim().is_empty())
        {
            return "自定义 system_prompt".to_string();
        }
        format!("内置「{}」活人设", crate::persona::NAME)
    }

    fn model_choices(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(l) = &self.config.llm {
            if !l.model.trim().is_empty() {
                out.push(l.model.trim().to_string());
            }
            for fb in &l.fallback_models {
                let m = fb.model.trim();
                if !m.is_empty() && !out.iter().any(|x| x == m) {
                    out.push(m.to_string());
                }
            }
        }
        out
    }

    fn on_command(&mut self, c: CommandContext, cmd: CommandRequest) -> Vec<Effect> {
        let allow_ok = self
            .config
            .allow
            .iter()
            .any(|a| a == "*" || a == &c.reply_target);
        if !allow_ok {
            return self.finish_skip(
                SkipMeta {
                    target: Some(c.reply_target.clone()),
                    table: c.table.clone(),
                    text: c.raw_text.clone(),
                    msg_key: Some(c.key_string.clone()),
                    trigger_keys: vec![c.key.as_key_string()],
                    context: None,
                    failure: None,
                },
                format!(
                    "指令目标 {} 不在发送白名单（allow）中，已拒绝发送",
                    c.reply_target
                ),
            );
        }

        let override_before = self.override_triplet(&c.session_key);
        let is_admin = self.config.is_admin(c.speaker_wxid.as_deref());
        let prefix = if self.config.command_prefix.trim().is_empty() {
            "/".to_string()
        } else {
            self.config.command_prefix.clone()
        };
        let scope = memory_scope_for(
            &c.session_key.account_id,
            &c.source_conversation,
            c.is_group,
        );
        let scope_key = scope.key();
        let mut side_effects: Vec<Effect> = Vec::new();

        let reply_text: String = match cmd {
            CommandRequest::Help => help_text(&prefix, is_admin),
            CommandRequest::Sid => {
                let wxid_disp = c
                    .speaker_wxid
                    .as_deref()
                    .unwrap_or("未知（未能解析发送者 wxid）");
                let role = if is_admin {
                    "管理员"
                } else {
                    "普通成员"
                };
                format!(
                    "会话 ID：{}\n投递目标：{}\n你的 wxid：{}\n身份：{role}\n是否在发送白名单：是",
                    c.source_conversation, c.reply_target, wxid_disp
                )
            }
            CommandRequest::Status => {
                let mode_desc = if !self.running {
                    "已停止"
                } else if self.config.draft_mode_for(&c.source_conversation) {
                    "运行中 · draft（待审批草稿模式）"
                } else if self.live {
                    "运行中 · live（真发消息）"
                } else {
                    "运行中 · dry-run（只记录不发送）"
                };
                let model_name = self
                    .sessions
                    .get(&c.session_key)
                    .and_then(|s| s.model_override.clone())
                    .filter(|m| !m.trim().is_empty())
                    .or_else(|| self.config.llm.as_ref().map(|l| l.model.clone()))
                    .unwrap_or_else(|| "未配置 LLM".to_string());
                let persona_label = self.active_persona_label(&c.session_key);
                let ctx_desc = self
                    .last_context
                    .as_ref()
                    .map(|st| format!("{} / {} tokens（{}%）", st.tokens, st.budget, st.percent()))
                    .unwrap_or_else(|| "尚未组装上下文".to_string());
                let view = self.mood_store.get(&scope_key);
                let (facts, _) = self.mood_store.facts_and_nickname(&scope);
                let st = self.stats;
                let agent_desc = if self.config.agent.enabled {
                    format!(
                        "已启用（max_steps={}，memory={}，mood={}，history={}，group={}，moments={}，favorites={}）",
                        self.config.agent.max_steps,
                        if self.config.agent.allow_memory_write { "开" } else { "关" },
                        if self.config.agent.allow_mood_adjust { "开" } else { "关" },
                        if self.config.agent.allow_history_search { "开" } else { "关" },
                        if self.config.agent.allow_group_info { "开" } else { "关" },
                        if self.config.agent.allow_moments { "开" } else { "关" },
                        if self.config.agent.allow_favorites { "开" } else { "关" },
                    )
                } else {
                    "关闭".to_string()
                };
                format!(
                    "运行状态：{mode_desc}\n当前模型：{model_name}\n当前人设：{persona_label}\n智能体工具：{agent_desc}\n上下文占用：{ctx_desc}\n当前心情：{}/100（{}） · 长期记忆 {} 条\n本次统计：收到 {} · 已发 {} · 入草稿 {} · dry-run {} · 跳过 {} · 失败 {}",
                    view.mood,
                    view.tone,
                    facts.len(),
                    st.received,
                    st.sent,
                    st.drafted,
                    st.dry_runs,
                    st.skipped,
                    st.failed
                )
            }
            CommandRequest::NewChat => {
                if c.is_group && !is_admin {
                    format!(
                        "群聊里执行 {prefix}new 需要管理员权限（普通成员可用 {prefix}help / {prefix}status）。"
                    )
                } else {
                    side_effects.extend(self.cancel_session_reply_job(&c.session_key));
                    let epoch_now = self
                        .sessions
                        .get(&c.session_key)
                        .map(|s| s.epoch)
                        .unwrap_or(1);
                    if let Some(s) = self.sessions.get_mut(&c.session_key) {
                        s.context_since_unix = c.now_unix;
                        s.pending_burst.clear();
                        s.pending_since = None;
                        s.pending_due = None;
                        s.segment_plan = None;
                        s.next_segment_due = None;
                        s.epoch = epoch_now.max(1);
                    }
                    "已开启新话题：短期聊天上下文已清空（长期记忆、心情与微信聊天记录均保留）"
                        .to_string()
                }
            }
            CommandRequest::PersonaList => {
                let cur = self.active_persona_label(&c.session_key);
                let names: Vec<&str> = self.config.personas.keys().map(String::as_str).collect();
                if names.is_empty() {
                    format!(
                        "当前人设：{cur}\n尚未配置 [personas.\"名字\"] 预设；可在配置表单「人设与分段」添加后，用 {prefix}persona <名字> 切换。"
                    )
                } else {
                    format!(
                        "当前人设：{cur}\n可用预设：{}\n切换：{prefix}persona <预设名>；恢复默认：{prefix}persona default",
                        names.join("、")
                    )
                }
            }
            CommandRequest::PersonaSwitch(arg) => {
                let arg = arg.trim();
                if arg == "default" || arg == "默认" {
                    if let Some(s) = self.sessions.get_mut(&c.session_key) {
                        s.persona_choice = None;
                    }
                    side_effects.extend(self.cancel_session_reply_job(&c.session_key));
                    "已恢复默认人设（下条消息生效）".to_string()
                } else if let Some(p) = self.config.personas.get(arg) {
                    let _ = p;
                    if let Some(s) = self.sessions.get_mut(&c.session_key) {
                        s.persona_choice = Some(arg.to_string());
                        s.segment_plan = None;
                        s.next_segment_due = None;
                    }
                    side_effects.extend(self.cancel_session_reply_job(&c.session_key));
                    format!("本会话人设已切换为预设「{arg}」（下条消息生效）")
                } else if self.config.personas.is_empty() {
                    "还没有配置任何 [personas] 人设预设，暂时无法切换。".to_string()
                } else {
                    let names: Vec<&str> =
                        self.config.personas.keys().map(String::as_str).collect();
                    format!(
                        "没有找到人设预设「{arg}」。可用：{}（发 {prefix}persona 查看）",
                        names.join("、")
                    )
                }
            }
            CommandRequest::ModelList => {
                let cur = self
                    .sessions
                    .get(&c.session_key)
                    .and_then(|s| s.model_override.clone())
                    .or_else(|| self.config.llm.as_ref().map(|l| l.model.clone()))
                    .unwrap_or_else(|| "未配置".to_string());
                let choices = self.model_choices();
                let list_text = if choices.is_empty() {
                    "（未配置可选模型）".to_string()
                } else {
                    choices
                        .iter()
                        .enumerate()
                        .map(|(i, m)| format!("{}. {}", i + 1, m))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                format!(
                    "当前回复模型：{cur}\n可切换模型列表：\n{list_text}\n切换：{prefix}model <序号或名称>（仅管理员）；恢复默认：{prefix}model default"
                )
            }
            CommandRequest::ModelSwitch(arg) => {
                if !is_admin {
                    format!(
                        "切换模型仅限管理员操作（你的 wxid 可发 {prefix}sid 查看）。普通成员可用 {prefix}model 查看当前模型。"
                    )
                } else {
                    let arg = arg.trim();
                    if arg == "default" || arg == "默认" {
                        if let Some(s) = self.sessions.get_mut(&c.session_key) {
                            s.model_override = None;
                            s.segment_plan = None;
                            s.next_segment_due = None;
                        }
                        side_effects.extend(self.cancel_session_reply_job(&c.session_key));
                        let def = self
                            .config
                            .llm
                            .as_ref()
                            .map(|l| l.model.clone())
                            .unwrap_or_else(|| "默认模型".to_string());
                        format!("本会话已恢复默认模型：{def}")
                    } else {
                        let choices = self.model_choices();
                        let picked: Option<String> = if let Ok(n) = arg.parse::<usize>() {
                            if n >= 1 {
                                choices.get(n - 1).cloned()
                            } else {
                                None
                            }
                        } else {
                            choices.iter().find(|m| m.as_str() == arg).cloned()
                        };
                        match picked {
                            Some(m) => {
                                if let Some(s) = self.sessions.get_mut(&c.session_key) {
                                    s.model_override = Some(m.clone());
                                    s.segment_plan = None;
                                    s.next_segment_due = None;
                                }
                                side_effects.extend(
                                    self.cancel_session_reply_job(&c.session_key),
                                );
                                format!("本会话后续回复模型已切换为：{m}")
                            }
                            None => format!(
                                "模型「{arg}」不在配置的可选模型列表内，已拒绝（避免误指定高费用模型）。可用 {prefix}model 查看列表。"
                            ),
                        }
                    }
                }
            }
            CommandRequest::MemoryList => {
                let (facts, nickname) = self.mood_store.facts_and_nickname(&scope);
                if facts.is_empty() {
                    let hint = if is_admin {
                        format!(" 可发 {prefix}memory add <内容> 添加一条（至少 4 字）。")
                    } else {
                        String::new()
                    };
                    format!("当前会话还没有长期记忆。{hint}")
                } else {
                    let start = facts.len().saturating_sub(10);
                    let mut lines = Vec::new();
                    if !nickname.trim().is_empty() {
                        lines.push(format!("对方称呼：{nickname}"));
                    }
                    lines.push(format!("长期记忆（共 {} 条，展示最近）：", facts.len()));
                    for (i, f) in facts.iter().enumerate().skip(start) {
                        lines.push(format!("{}. {}", i + 1, f));
                    }
                    if is_admin {
                        lines.push(format!(
                            "删除：{prefix}memory del <序号>；添加：{prefix}memory add <内容>"
                        ));
                    }
                    lines.join("\n")
                }
            }
            CommandRequest::MemoryAdd(text) => {
                if !is_admin {
                    format!("修改长期记忆仅限管理员操作（你的 wxid 可发 {prefix}sid 查看）。")
                } else {
                    match self.mood_store.add_fact(&scope_key, &text) {
                        Ok(_) => {
                            let (facts, _) = self.mood_store.facts_and_nickname(&scope);
                            format!("已记住（当前共 {} 条长期记忆）。", facts.len())
                        }
                        Err(e) => {
                            if e.contains("字符") {
                                format!("添加失败：{e}")
                            } else {
                                format!("已记入内存，但写入记忆文件失败：{e}")
                            }
                        }
                    }
                }
            }
            CommandRequest::MemoryRemove(n) => {
                if !is_admin {
                    format!("修改长期记忆仅限管理员操作（你的 wxid 可发 {prefix}sid 查看）。")
                } else if n == 0 {
                    "序号从 1 开始，请用 /memory 查看序号。".to_string()
                } else {
                    match self.mood_store.remove_fact(&scope_key, n - 1) {
                        Ok(_) => {
                            let (facts, _) = self.mood_store.facts_and_nickname(&scope);
                            format!("已删除第 {n} 条记忆，剩余 {} 条。", facts.len())
                        }
                        Err(e) => e,
                    }
                }
            }
            CommandRequest::Unknown(head) => {
                // 群里非管理员的未知 `/xxx` 静默忽略，避免群友讨论代码命令行时 bot 刷屏插嘴。
                if c.is_group && !is_admin {
                    return self.finish_skip(
                        SkipMeta {
                            target: Some(c.reply_target.clone()),
                            table: c.table.clone(),
                            text: c.raw_text.clone(),
                            msg_key: Some(c.key_string.clone()),
                            trigger_keys: vec![c.key.as_key_string()],
                            context: None,
                            failure: None,
                        },
                        format!("未知斜杠指令 /{head} 已忽略（群内非管理员不提示）"),
                    );
                }
                format!("未知指令 {prefix}{head}，发 {prefix}help 查看支持的指令。")
            }
            CommandRequest::Usage(msg) => msg,
        };

        if self.override_triplet(&c.session_key) != override_before {
            self.overrides_revision = self.overrides_revision.saturating_add(1);
        }
        side_effects.extend(self.queue_command_reply(&c, reply_text));
        side_effects
    }

    /// 指令回复投递：走与规则回复一致的 `draft_mode` / `live` / dry-run 管道，不覆盖在飞投递槽。
    fn queue_command_reply(&mut self, c: &CommandContext, text: String) -> Vec<Effect> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let base = DeliveryBase {
            session_key: c.session_key.clone(),
            source_conversation: c.source_conversation.clone(),
            target: c.reply_target.clone(),
            is_group: c.is_group,
            table: c.table.clone(),
            incoming_text: c.raw_text.clone(),
            msg_key: Some(c.key_string.clone()),
            trigger_keys: vec![c.key.as_key_string()],
            speaker_label: c.speaker_label.clone(),
            trigger_texts: vec![c.raw_text.clone()],
            persona_name: self.persona_name_for(&c.session_key),
            context: self.last_context.clone(),
            agent_steps: None,
            tools_used: Vec::new(),
        };
        let cand = CandidateText::single(text, ReplySource::Command, None, None);
        let slot_busy = self.sessions.get(&c.session_key).is_some_and(|s| {
            s.active_delivery.is_some()
                || s.segment_plan.is_some()
                || !s.pending_immediate.is_empty()
        });
        if slot_busy {
            if let Some(s) = self.sessions.get_mut(&c.session_key) {
                s.pending_immediate.push_back((base, cand));
            }
            Vec::new()
        } else {
            let epoch = self
                .sessions
                .get(&c.session_key)
                .map(|s| s.epoch)
                .unwrap_or(1);
            self.make_deliver_effect(&c.session_key, epoch, base, cand)
        }
    }

    fn flush_session(&mut self, key: &SessionKey, now: Instant, now_unix: i64) -> Vec<Effect> {
        if !self.running {
            return Vec::new();
        }
        let (batch, epoch, context_since, persona_choice, model_override) = {
            let Some(session) = self.sessions.get_mut(key) else {
                return Vec::new();
            };
            if session.active_delivery.is_some()
                || session.active_reply_job.is_some()
                || session.segment_plan.is_some()
            {
                if !session.pending_burst.is_empty() {
                    session.pending_due = Some(now);
                }
                return Vec::new();
            }
            if session.pending_burst.is_empty() {
                return Vec::new();
            }
            let batch = std::mem::take(&mut session.pending_burst);
            session.pending_since = None;
            session.pending_due = None;
            (
                batch,
                session.epoch,
                session.context_since_unix,
                session.persona_choice.clone(),
                session.model_override.clone(),
            )
        };

        let account_id = key.account_id.clone();
        let source_conversation = key.conversation_id.clone();
        let is_group = batch.first().is_some_and(|b| b.is_group);
        let any_direct_in_batch = batch.iter().any(|b| b.direct_triggered);
        let reply_target = resolve_reply_target_for(&self.config, &source_conversation, is_group);
        // 历史行本身不带 table 字段，同一源会话的表名以本批首条非空 `msg.table` 为准最可靠。
        let batch_table = batch
            .iter()
            .map(|b| b.table.as_str())
            .find(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fallback_table_name("", &source_conversation));

        // 每个触发批次只读一次历史快照；读失败宁可本轮跳过也绝不拿空历史硬答。
        let rows =
            match self
                .history
                .read_history(&account_id, &source_conversation, HISTORY_WINDOW)
            {
                Ok(rows) => rows,
                Err(e) => {
                    return self.finish_skip(
                        SkipMeta {
                            target: Some(reply_target),
                            table: batch_table,
                            text: batch
                                .iter()
                                .map(|b| b.item.text.as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                            msg_key: batch.first().map(|b| b.key_string.clone()),
                            trigger_keys: batch.iter().map(|b| b.key_string.clone()).collect(),
                            context: None,
                            failure: None,
                        },
                        format!("历史读取失败，本轮已跳过（避免零历史误回）: {e}"),
                    );
                }
            };

        let mut history_items: Vec<ContextItem> = rows
            .iter()
            .filter_map(|r| ContextItem::from_row(r, &batch_table, None))
            .collect();
        // `/new` 只清 bot 脑内短期背景游标，绝不修改微信数据库，也不清长期记忆/心情。
        if context_since > 0 {
            history_items.retain(|it| it.time > context_since);
        }
        let batch_items: Vec<ContextItem> = batch.iter().map(|b| b.item.clone()).collect();
        let mm_enabled = self.config.multimodal.enable;
        let scope = memory_scope_for(&account_id, &source_conversation, is_group);
        let state_input = self
            .mood_store
            .state_block_for(&scope, now_unix.saturating_mul(1000))
            .map(StateBlockInput::from);

        let eff_base = effective_llm_settings_for(&self.config, &source_conversation)
            .map(|e| apply_runtime_persona_choice(e, persona_choice.as_deref(), &self.config));
        let (persona, builder_cfg, identity_name) =
            persona_and_builder_cfg(&self.config, eff_base.as_ref(), Some(now_unix));
        let title = self
            .history
            .conversation_title(&account_id, &source_conversation, is_group)
            .unwrap_or_default();
        let plan = build_context(&ContextRequest {
            persona: &persona,
            is_group,
            group_title: if is_group { title.as_str() } else { "" },
            peer_title: if is_group { "" } else { title.as_str() },
            history: &history_items,
            batch: &batch_items,
            state: state_input.as_ref(),
            cfg: &builder_cfg,
        });
        self.last_context = Some(plan.stats.clone());

        // judge 用的发言人标签取本批最后一个非匿名显示名，多人连发时也能落到具体发言人。
        let speaker_label = batch
            .iter()
            .rev()
            .map(|b| b.speaker_label.as_str())
            .find(|s| !s.is_empty() && *s != ANONYMOUS)
            .or_else(|| batch.last().map(|b| b.speaker_label.as_str()))
            .unwrap_or(ANONYMOUS)
            .to_string();

        let base = DeliveryBase {
            session_key: key.clone(),
            source_conversation: source_conversation.clone(),
            target: reply_target,
            is_group,
            table: batch_table,
            incoming_text: plan.current_text.clone(),
            msg_key: batch.first().map(|b| b.key_string.clone()),
            trigger_keys: batch.iter().map(|b| b.key_string.clone()).collect(),
            speaker_label,
            trigger_texts: plan.trigger_texts.clone(),
            persona_name: identity_name,
            context: Some(plan.stats.clone()),
            agent_steps: None,
            tools_used: Vec::new(),
        };

        let use_llm = self.llm_enabled();
        let rules = self.rules_for(&source_conversation);
        // 规则优先：即使 LLM 启用也先匹配确定性规则，命中就不调模型。
        if let Some((text, source)) = match_rule_text_compiled(
            &rules,
            &self.regex_rules,
            &plan.current_text,
            &base.speaker_label,
            &base.target,
            now_unix,
            use_llm,
        ) {
            let segments =
                if self.config.segmented_reply.enable && !self.config.segmented_reply.only_llm {
                    split_rule_segments(&text, &self.config.segmented_reply)
                } else {
                    vec![text.clone()]
                };
            let cand = CandidateText::segmented(text, segments, source, None, None);
            return self.make_deliver_effect(key, epoch, base, cand);
        }

        // 主动插话（看气氛说话）：只对群里未被 @/点名/引用且未命中规则的批次掷概率；
        // 被 @ 或直接唤醒永远照常回复，不受概率影响。每个合并批次只掷一次，避免连发几句掷好几次。
        let direct_trigger = !is_group
            || self.config.reply_in_group_only_at_for(&source_conversation)
            || any_direct_in_batch;
        if !direct_trigger && self.config.active_reply_for(&source_conversation) {
            if !use_llm {
                return self.skip_for_base(
                    &base,
                    "主动插话已开启，但 LLM 未启用（概率接话只走模型，不用静态兜底打扰群友）"
                        .into(),
                );
            }
            let ar = &self.config.active_reply;
            if let Some(rem) = self.gate.active_cooldown_remaining_secs(
                &source_conversation,
                ar.cooldown_secs,
                now,
            ) {
                return self.skip_for_base(&base, format!("主动插话冷却中（剩余 {rem} 秒）"));
            }
            if !self
                .gate
                .active_hourly_allowed(&source_conversation, ar.hourly_limit, now)
            {
                return self.skip_for_base(&base, "主动插话已达每小时上限（本轮保持安静）".into());
            }
            let text_lower = plan.current_text.to_lowercase();
            let hit_interest = ar.interest_keywords.iter().any(|k| {
                let k = k.trim();
                !k.is_empty() && text_lower.contains(&k.to_lowercase())
            });
            let p = if hit_interest {
                ar.interest_probability
            } else {
                ar.probability
            };
            let roll = next_random_unit(&mut self.rng_state);
            if roll >= p {
                return self.skip_for_base(
                    &base,
                    format!(
                        "主动插话概率未命中（本次概率 {:.0}%，随机数 {:.2}，本轮潜水）",
                        p * 100.0,
                        roll
                    ),
                );
            }
            // 放行即预留冷却与小时名额，防止模型在飞期间连续放行多轮主动插话。
            self.gate.record_active_reply(&source_conversation, now);
        }

        if use_llm {
            if let Some(mut s) = eff_base {
                if s.enabled {
                    if let Some(mo) = model_override
                        .as_deref()
                        .map(str::trim)
                        .filter(|m| !m.is_empty())
                    {
                        s.model = mo.to_string();
                    }
                    let mut turn_urls: Vec<String> = Vec::new();
                    // 多模态只在规则与主动插话都未拦截、确定调 LLM 时才读像素（规则命中零读图零 SQL）。
                    // 此时规则匹配已完成，改写图片提示文本用于编号绝不会影响规则匹配。
                    // 编号严格按 load_turn_images 实际成功的 urls 列表编排（跳过失败图顺位递补），并在
                    // build_context 之前写入，完整纳入 token 预算收口。
                    let mut items_now = batch_items;
                    let mut base_now = base;
                    let mut plan_now = plan;
                    if mm_enabled {
                        let (urls, pos_map, extra_bg) =
                            self.load_turn_images(&account_id, &source_conversation, &rows, &batch);
                        let mut text_changed = false;
                        for (i, b) in batch.iter().enumerate() {
                            if let Some(lid) = b.image_local_id.as_deref() {
                                text_changed = true;
                                if let Some(&pos) = pos_map.get(lid) {
                                    items_now[i].text = format!(
                                        "（对方发来一张图片，像素已真实附在本轮消息末尾的第 {pos} 张图，请直接看图回答）"
                                    );
                                } else {
                                    items_now[i].text =
                                        "（对方发来一张图片，但本次未附上像素：图片暂未读取成功或尚未下载到本机，你并未看到这张图的画面，请勿编造画面内容；可简短告知对方图片暂未加载出来，请稍后再发一次）".to_string();
                                }
                            }
                        }
                        if extra_bg > 0 {
                            if let Some(last_item) = items_now.last_mut() {
                                last_item.text.push_str(&format!(
                                    "\n（本条消息末尾还附带了最近对方发来的 {extra_bg} 张图片供你参考，可直接看图）"
                                ));
                                text_changed = true;
                            }
                        }
                        // 纯文字提问且未附带背景图时 items_now 未变，直接复用前面已算好的 plan，
                        // 不白跑一次完整的上下文构建。
                        if text_changed {
                            plan_now = build_context(&ContextRequest {
                                persona: &persona,
                                is_group,
                                group_title: if is_group { title.as_str() } else { "" },
                                peer_title: if is_group { "" } else { title.as_str() },
                                history: &history_items,
                                batch: &items_now,
                                state: state_input.as_ref(),
                                cfg: &builder_cfg,
                            });
                            self.last_context = Some(plan_now.stats.clone());
                            base_now.context = Some(plan_now.stats.clone());
                        }
                        turn_urls = urls;
                    }
                    let job_id = self.alloc_job_id();
                    let mut req_messages = plan_now.messages;
                    if !turn_urls.is_empty() {
                        if let Some(last_user) =
                            req_messages.iter_mut().rev().find(|m| m.role == "user")
                        {
                            last_user.images = turn_urls.clone();
                        }
                    }
                    let agent_tools = crate::agent::tool_definitions(&self.config.agent, is_group);
                    let agent_state = if !agent_tools.is_empty() {
                        let guide =
                            crate::agent::agent_system_guideline(&self.config.agent, is_group);
                        if let Some(sys) = req_messages.iter_mut().find(|m| m.role == "system") {
                            sys.content.push_str(&guide);
                        }
                        Some(AgentLoopState {
                            messages: req_messages.clone(),
                            steps: 0,
                            tool_calls_count: 0,
                            tools_used: Vec::new(),
                            seen_calls: std::collections::BTreeSet::new(),
                            elapsed_ms_total: 0,
                            forced_synthesis: false,
                        })
                    } else {
                        None
                    };
                    let request =
                        build_reply_completion_request_with_tools(&s, req_messages, agent_tools);
                    let pending = PendingReply {
                        epoch,
                        attempt: 0,
                        reply_ctx: ReplyContextSnapshot {
                            persona,
                            title,
                            is_group,
                            history_items,
                            batch_items: items_now,
                            state_input,
                            builder_cfg,
                            images: turn_urls.clone(),
                        },
                        base: base_now,
                        llm_settings: s,
                        batch_entries: batch,
                        agent: agent_state,
                    };
                    self.tracked_llm
                        .insert(job_id, TrackedLlmJob::Reply(Box::new(pending)));
                    if let Some(session) = self.sessions.get_mut(key) {
                        session.active_reply_job = Some(job_id);
                    }
                    return vec![Effect::CallLlm {
                        session_key: key.clone(),
                        job_id,
                        epoch,
                        purpose: LlmPurpose::Reply,
                        request,
                    }];
                }
            }
        }

        if let Some(text) = self.pick_fallback(key, &source_conversation) {
            let segments =
                if self.config.segmented_reply.enable && !self.config.segmented_reply.only_llm {
                    split_rule_segments(&text, &self.config.segmented_reply)
                } else {
                    vec![text.clone()]
                };
            return self.make_deliver_effect(
                key,
                epoch,
                base,
                CandidateText::segmented(text, segments, ReplySource::Fallback, None, None),
            );
        }

        self.finish_skip(
            SkipMeta {
                target: Some(base.target.clone()),
                table: base.table.clone(),
                text: base.incoming_text.clone(),
                msg_key: base.msg_key.clone(),
                trigger_keys: base.trigger_keys.clone(),
                context: base.context.clone(),
                failure: None,
            },
            "规则没命中，且没有兜底/LLM".to_string(),
        )
    }

    /// 按需读取本轮要发给模型的图片 data URL（最多 `max_images_per_turn` 张）。
    ///
    /// 返回 `(按成功顺序排列的 urls, 本轮 batch 内 local_id -> 1-based 附图序号, 额外补充的背景图张数)`。
    /// 单张读取失败只记警告并跳过该张，且不占附图序号（后续成功图顺位递补），保证文本编号与 urls 严格一致。
    fn load_turn_images(
        &self,
        account_id: &str,
        source_conversation: &str,
        rows: &[MessageRow],
        batch: &[BurstEntry],
    ) -> (Vec<String>, HashMap<String, usize>, usize) {
        let mm = &self.config.multimodal;
        let max_n = mm.max_images_per_turn.clamp(1, 4);
        let mut picked: Vec<(&MessageRow, bool)> = Vec::new();
        let mut seen_local_ids: Vec<String> = Vec::new();

        for b in batch {
            if picked.len() >= max_n {
                break;
            }
            let Some(lid) = b.image_local_id.as_deref() else {
                continue;
            };
            let found = rows
                .iter()
                .find(|r| r.local_id == lid && r.db == b.item.key.db)
                .or_else(|| rows.iter().find(|r| r.local_id == lid));
            if let Some(r) = found {
                picked.push((r, true));
                seen_local_ids.push(r.local_id.clone());
            }
        }

        // 可选：本轮新图不足上限时顺带最近背景里对方刚发的图片（默认关闭以免翻旧图费钱）
        if mm.include_recent_images && picked.len() < max_n {
            for r in rows.iter().rev() {
                if picked.len() >= max_n {
                    break;
                }
                if r.kind != "image" || r.is_self || seen_local_ids.contains(&r.local_id) {
                    continue;
                }
                seen_local_ids.push(r.local_id.clone());
                picked.push((r, false));
            }
        }

        let mut urls: Vec<String> = Vec::with_capacity(picked.len());
        let mut pos_map: HashMap<String, usize> = HashMap::new();
        let mut extra_bg = 0usize;
        for (r, from_batch) in picked {
            let req = ImageFetchRequest {
                account_id,
                conversation_id: source_conversation,
                row: r,
                max_edge: mm.max_image_edge,
                jpeg_quality: mm.jpeg_quality,
            };
            match self.history.read_image_data_url(&req) {
                Ok(Some(url)) if !url.trim().is_empty() => {
                    if urls.contains(&url) {
                        // 同一像素 URL 不重复附给模型（防止多张图变「两张一模一样」）
                        continue;
                    }
                    urls.push(url);
                    if from_batch {
                        pos_map.insert(r.local_id.clone(), urls.len());
                    } else {
                        extra_bg += 1;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        local_id = %r.local_id,
                        "多模态读取图片失败，跳过该图继续文本回复：{e}"
                    );
                }
            }
        }
        (urls, pos_map, extra_bg)
    }
    /// 规则表缓存查询：无规则覆盖的会话直接复用默认表（`Arc` 引用计数 +1），
    /// 有 `keywords`/`contains`/`fallback` 覆盖的会话按 target 懒构建一次缓存，避免每条消息重建 HashMap。
    fn rules_for(&mut self, source_conversation: &str) -> Arc<RuleSet> {
        let has_rule_override = self.config.session(source_conversation).is_some_and(|s| {
            !s.keywords.is_empty() || !s.contains.is_empty() || s.fallback.is_some()
        });
        if !has_rule_override {
            return Arc::clone(&self.default_rules);
        }
        if let Some(cached) = self.session_rules.get(source_conversation) {
            return Arc::clone(cached);
        }
        let built = Arc::new(RuleSet::for_target(&self.config, source_conversation));
        self.session_rules
            .insert(source_conversation.to_string(), Arc::clone(&built));
        built
    }

    fn skip_by_wake_prefix(
        &mut self,
        source_conversation: &str,
        is_image: bool,
        raw_body: &str,
    ) -> bool {
        if is_image
            || !self
                .config
                .wake_prefixes
                .iter()
                .any(|w| !w.trim().is_empty())
        {
            return false;
        }
        let rules = self.rules_for(source_conversation);
        !wake_gate_pass(&self.config, &self.regex_rules, &rules, raw_body)
    }

    fn skip_for_base(&mut self, base: &DeliveryBase, reason: String) -> Vec<Effect> {
        self.finish_skip(
            SkipMeta {
                target: Some(base.target.clone()),
                table: base.table.clone(),
                text: base.incoming_text.clone(),
                msg_key: base.msg_key.clone(),
                trigger_keys: base.trigger_keys.clone(),
                context: base.context.clone(),
                failure: None,
            },
            reason,
        )
    }

    fn make_deliver_effect(
        &mut self,
        key: &SessionKey,
        epoch: u64,
        base: DeliveryBase,
        cand: CandidateText,
    ) -> Vec<Effect> {
        // 出站内容安全过滤：命中时不真发、不入草稿、不模拟，统一产出 skipped 说明拦截原因。
        if let Some(block_reason) = self.safety_filter.output_block_reason(&cand.text) {
            return self.finish_skip(
                SkipMeta {
                    target: Some(base.target.clone()),
                    table: base.table.clone(),
                    text: base.incoming_text.clone(),
                    msg_key: base.msg_key.clone(),
                    trigger_keys: base.trigger_keys.clone(),
                    context: base.context.clone(),
                    failure: cand.failure.clone(),
                },
                format!("内容安全过滤已拦截（未发送）：{block_reason}"),
            );
        }

        // 草稿模式优先于 live：源会话开了 draft_mode 时即使全局 live=true 也只入草稿待审。
        let mode = if self.config.draft_mode_for(&base.source_conversation) {
            CandidateMode::Draft
        } else if self.live {
            CandidateMode::Live
        } else {
            CandidateMode::DryRun
        };

        // Live 多气泡：先发第 1 个气泡，剩余段存进 `segment_plan` 由 Tick 定时器逐条推进。
        if mode == CandidateMode::Live && cand.segments.len() > 1 {
            let first_text = cand.segments[0].clone();
            let source_code = cand.source.code().to_string();
            let bubble_cand = CandidateText::single(
                first_text.clone(),
                cand.source,
                cand.llm_ms,
                cand.failure.clone(),
            );
            let plan = SegmentPlan {
                segments: cand.segments.clone(),
                next_idx: 1,
                base: base.clone(),
                source: cand.source,
                llm_ms: cand.llm_ms,
                failure: cand.failure.clone(),
            };
            let job_id = self.alloc_job_id();
            let target = base.target.clone();
            let meta = DeliveryMeta {
                job_id,
                base,
                cand: bubble_cand,
                mode,
            };
            let session = self.sessions.entry(key.clone()).or_default();
            if session.epoch < epoch {
                session.epoch = epoch;
            }
            let cur_epoch = session.epoch;
            session.segment_plan = Some(plan);
            session.next_segment_due = None;
            session.active_delivery = Some(meta);
            self.deliver_index.insert(job_id, key.clone());

            return vec![Effect::DeliverCandidate {
                session_key: key.clone(),
                job_id,
                epoch: cur_epoch,
                target,
                text: first_text,
                source_code,
                mode,
            }];
        }

        // 单气泡 Live，或 Draft/DryRun：只投递一次（Draft 只生成一条草稿，正文为多段换行拼接）。
        let mut meta = DeliveryMeta {
            job_id: 0,
            base,
            cand,
            mode,
        };
        if mode != CandidateMode::Live && meta.cand.segments.len() > 1 {
            meta.cand.text = meta.cand.segments.join("\n");
        }
        let job_id = self.alloc_job_id();
        meta.job_id = job_id;
        let target = meta.base.target.clone();
        let text = meta.cand.text.clone();
        let source_code = meta.cand.source.code().to_string();
        let session = self.sessions.entry(key.clone()).or_default();
        if session.epoch < epoch {
            session.epoch = epoch;
        }
        let cur_epoch = session.epoch;
        session.active_delivery = Some(meta);
        self.deliver_index.insert(job_id, key.clone());

        vec![Effect::DeliverCandidate {
            session_key: key.clone(),
            job_id,
            epoch: cur_epoch,
            target,
            text,
            source_code,
            mode,
        }]
    }

    /// 多气泡定时器推进：发送 `segment_plan` 里的下一个气泡。
    fn dispatch_next_segment(&mut self, key: &SessionKey) -> Vec<Effect> {
        let next = {
            let Some(session) = self.sessions.get_mut(key) else {
                return Vec::new();
            };
            if session.active_delivery.is_some() {
                return Vec::new();
            }
            let plan = match session.segment_plan.as_mut() {
                Some(p) => p,
                None => return Vec::new(),
            };
            if plan.next_idx >= plan.segments.len() {
                session.segment_plan = None;
                session.next_segment_due = None;
                return Vec::new();
            }
            let text = plan.segments[plan.next_idx].clone();
            plan.next_idx += 1;
            (
                text,
                plan.base.clone(),
                plan.source,
                plan.llm_ms,
                plan.failure.clone(),
            )
        };
        if let Some(s) = self.sessions.get_mut(key) {
            s.next_segment_due = None;
        }
        let (text, base, source, llm_ms, failure) = next;
        let job_id = self.alloc_job_id();
        let source_code = source.code().to_string();
        let cand = CandidateText::single(text.clone(), source, llm_ms, failure);
        let meta = DeliveryMeta {
            job_id,
            base,
            cand,
            mode: CandidateMode::Live,
        };
        let target = meta.base.target.clone();
        let session = self.sessions.entry(key.clone()).or_default();
        let epoch = session.epoch;
        session.active_delivery = Some(meta);
        self.deliver_index.insert(job_id, key.clone());
        vec![Effect::DeliverCandidate {
            session_key: key.clone(),
            job_id,
            epoch,
            target,
            text,
            source_code,
            mode: CandidateMode::Live,
        }]
    }

    fn on_llm_finished(
        &mut self,
        job_id: u64,
        result: Result<CompletionResponse, SessionFailure>,
        now: Instant,
        now_unix: i64,
    ) -> Vec<Effect> {
        // 不在 tracked_llm 里的 job（已取消、已移除、重复回执或未知 id）一律静默忽略，绝不污染统计或投递。
        let Some(tracked) = self.tracked_llm.remove(&job_id) else {
            return Vec::new();
        };

        match tracked {
            TrackedLlmJob::MoodJudge { scope, generation } => {
                self.apply_mood_judge_result(job_id, result, &scope, generation, now_unix);
                Vec::new()
            }
            TrackedLlmJob::Reply(job) => {
                let job = *job;
                let valid = self.running
                    && self.sessions.get(&job.base.session_key).is_some_and(|s| {
                        s.epoch == job.epoch && s.active_reply_job == Some(job_id)
                    });
                if !valid {
                    // 会话 epoch 已变（停止/热重载）或本槽已被新任务取代：旧结果直接丢弃。
                    return Vec::new();
                }
                if let Some(session) = self.sessions.get_mut(&job.base.session_key) {
                    session.active_reply_job = None;
                }

                let skey = job.base.session_key.clone();
                let out = self.resolve_reply_result(job, result, now_unix);
                // 若本轮以「沉默跳过」收场（没有 active_delivery 也没有新 active_reply_job），
                // 而模型在飞期间又积压了新批次，立即接着处理下一批，不额外干等。
                let need_next = self.running
                    && self.sessions.get(&skey).is_some_and(|s| {
                        s.active_delivery.is_none()
                            && s.active_reply_job.is_none()
                            && s.segment_plan.is_none()
                            && !s.pending_burst.is_empty()
                    });
                if need_next {
                    let mut all = out;
                    all.extend(self.flush_session(&skey, now, now_unix));
                    return all;
                }
                out
            }
        }
    }

    fn resolve_reply_result(
        &mut self,
        mut job: PendingReply,
        result: Result<CompletionResponse, SessionFailure>,
        now_unix: i64,
    ) -> Vec<Effect> {
        match result {
            Ok(resp) if self.llm_enabled() => {
                // 现代化智能体工具循环：模型发出 tool_calls 时在受控作用域内执行工具并回灌结果续推。
                if !resp.tool_calls.is_empty() && self.config.agent.enabled {
                    if let Some(mut ag) = job.agent.take() {
                        ag.steps += 1;
                        ag.elapsed_ms_total = ag.elapsed_ms_total.saturating_add(resp.elapsed_ms);

                        let max_steps = self.config.agent.max_steps.clamp(1, 8);
                        let max_calls = self.config.agent.max_tool_calls_per_turn.clamp(1, 16);

                        let scope = if job.base.is_group {
                            MemoryScope::group(
                                &job.base.session_key.account_id,
                                &job.base.source_conversation,
                            )
                        } else {
                            MemoryScope::private(
                                &job.base.session_key.account_id,
                                &job.base.source_conversation,
                            )
                        };
                        let scope_key = scope.key();
                        let mood_view = self.mood_store.get(&scope_key);
                        let (facts_now, _) = self.mood_store.facts_and_nickname(&scope);
                        let tool_ctx = crate::agent::AgentToolContext {
                            account_id: job.base.session_key.account_id.clone(),
                            source_conversation: job.base.source_conversation.clone(),
                            is_group: job.base.is_group,
                            model_name: job.llm_settings.model.clone(),
                            mood_summary: format!("{}/100（{}）", mood_view.mood, mood_view.tone),
                            memory_count: facts_now.len(),
                            now_unix,
                        };

                        let mut tool_msgs = Vec::with_capacity(resp.tool_calls.len());
                        struct SessionToolProvider<'a> {
                            history: &'a dyn HistorySource,
                            mood_store: &'a mut MoodStore,
                            scope: &'a MemoryScope,
                            scope_key: &'a str,
                            account_id: &'a str,
                            conversation_id: &'a str,
                            now_unix: i64,
                        }
                        impl crate::agent::AgentToolProvider for SessionToolProvider<'_> {
                            fn search_history(
                                &self,
                                query: &str,
                                limit: usize,
                            ) -> Result<String, String> {
                                let rows = self.history.read_history(
                                    self.account_id,
                                    self.conversation_id,
                                    HISTORY_WINDOW,
                                )?;
                                let q = query.trim().to_lowercase();
                                let mut hits = Vec::new();
                                for r in rows.iter().rev() {
                                    let txt = r.text.trim();
                                    if txt.is_empty() {
                                        continue;
                                    }
                                    if !q.is_empty() && !txt.to_lowercase().contains(&q) {
                                        continue;
                                    }
                                    let who = if r.is_self {
                                        "我"
                                    } else if !r.sender_display.trim().is_empty() {
                                        r.sender_display.trim()
                                    } else {
                                        "对方"
                                    };
                                    let ts_txt = wxlink_common::time::format_unix_ts(r.create_time);
                                    hits.push(format!("[{ts_txt}] {who}: {txt}"));
                                    if hits.len() >= limit {
                                        break;
                                    }
                                }
                                hits.reverse();
                                if hits.is_empty() {
                                    Ok("当前会话历史中未找到匹配消息。".to_string())
                                } else {
                                    Ok(hits.join("\n"))
                                }
                            }
                            fn get_memory(&self) -> Result<String, String> {
                                let (facts, nick) = self.mood_store.facts_and_nickname(self.scope);
                                Ok(serde_json::json!({
                                    "nickname": nick,
                                    "facts": facts,
                                })
                                .to_string())
                            }
                            fn remember_fact(&mut self, fact: &str) -> Result<String, String> {
                                let trimmed = fact.trim();
                                if trimmed.chars().count() < 4 || trimmed.chars().count() > 200 {
                                    return Err("记忆内容长度需在 4~200 个字符之间".into());
                                }
                                self.mood_store.add_fact(self.scope_key, trimmed)?;
                                Ok(format!("已记入当前会话长期记忆：{trimmed}"))
                            }
                            fn adjust_mood(
                                &mut self,
                                mood_delta: i32,
                                dims: &std::collections::BTreeMap<String, i32>,
                                reason: &str,
                            ) -> Result<String, String> {
                                let jr = crate::mood::JudgeResult {
                                    mood_delta,
                                    dims: dims.clone(),
                                    reason: reason.to_string(),
                                    memory_fact: String::new(),
                                    nickname: String::new(),
                                };
                                let now_ms = self.now_unix.saturating_mul(1000);
                                let _ = self.mood_store.apply_judged(self.scope, &jr, now_ms, None);
                                let view = self.mood_store.get(self.scope_key);
                                Ok(format!(
                                    "心情已更新：{}/100（{}），原因：{reason}",
                                    view.mood, view.tone
                                ))
                            }
                            fn group_members(&self, limit: usize) -> Result<String, String> {
                                self.history.group_members_summary(
                                    self.account_id,
                                    self.conversation_id,
                                    limit,
                                )
                            }
                            fn search_moments(
                                &self,
                                query: &str,
                                limit: usize,
                            ) -> Result<String, String> {
                                self.history
                                    .search_moments_summary(self.account_id, query, limit)
                            }
                            fn search_favorites(
                                &self,
                                query: &str,
                                limit: usize,
                            ) -> Result<String, String> {
                                self.history
                                    .search_favorites_summary(self.account_id, query, limit)
                            }
                        }

                        let mut provider = SessionToolProvider {
                            history: self.history.as_ref(),
                            mood_store: &mut self.mood_store,
                            scope: &scope,
                            scope_key: &scope_key,
                            account_id: &job.base.session_key.account_id,
                            conversation_id: &job.base.source_conversation,
                            now_unix,
                        };

                        for tc in &resp.tool_calls {
                            let content = if ag.tool_calls_count >= max_calls {
                                "已达单轮工具调用上限，请基于已有结果作答。".to_string()
                            } else {
                                let sig = crate::agent::canonical_call_key(
                                    &tc.function.name,
                                    &tc.function.arguments,
                                );
                                if !ag.seen_calls.insert(sig) {
                                    "重复调用：本轮已执行过相同参数的工具请求，请直接复用先前返回的结果。".to_string()
                                } else {
                                    ag.tool_calls_count += 1;
                                    let out = crate::agent::execute_tool(
                                        &tc.function.name,
                                        &tc.function.arguments,
                                        &self.config.agent,
                                        &tool_ctx,
                                        &mut provider,
                                    );
                                    if !ag.tools_used.iter().any(|n| n == &out.tool_name) {
                                        ag.tools_used.push(out.tool_name);
                                    }
                                    out.content
                                }
                            };
                            tool_msgs.push(ChatMessage::tool_result(
                                tc.id.clone(),
                                tc.function.name.clone(),
                                content,
                            ));
                        }

                        ag.messages.push(ChatMessage::assistant_tool_calls(
                            resp.text.clone(),
                            resp.tool_calls.clone(),
                        ));
                        ag.messages.extend(tool_msgs);

                        // 若步数或调用总数已耗尽，强制摘掉 tools 做最后一轮自然语言汇总。
                        let hit_limit = ag.steps >= max_steps || ag.tool_calls_count >= max_calls;
                        let next_tools = if hit_limit {
                            ag.forced_synthesis = true;
                            ag.messages
                                .push(ChatMessage::user(crate::agent::SYNTHESIS_NUDGE));
                            Vec::new()
                        } else {
                            crate::agent::tool_definitions(&self.config.agent, job.base.is_group)
                        };

                        let new_job_id = self.alloc_job_id();
                        let s =
                            effective_llm_settings_for(&self.config, &job.base.source_conversation)
                                .unwrap_or_else(|| job.llm_settings.clone());
                        let request = build_reply_completion_request_with_tools(
                            &s,
                            ag.messages.clone(),
                            next_tools,
                        );
                        job.base.agent_steps = Some(ag.steps as u32);
                        job.base.tools_used = ag.tools_used.clone();
                        let skey = job.base.session_key.clone();
                        let epoch = job.epoch;
                        job.llm_settings = s;
                        job.agent = Some(ag);
                        self.tracked_llm
                            .insert(new_job_id, TrackedLlmJob::Reply(Box::new(job)));
                        if let Some(session) = self.sessions.get_mut(&skey) {
                            session.active_reply_job = Some(new_job_id);
                        }
                        return vec![Effect::CallLlm {
                            session_key: skey,
                            job_id: new_job_id,
                            epoch,
                            purpose: LlmPurpose::Reply,
                            request,
                        }];
                    }
                }

                // 记录智能体步数与工具名轨迹（仅含工具名，绝不泄露参数/结果）。
                let total_elapsed = if let Some(ag) = &job.agent {
                    if ag.steps > 0 {
                        job.base.agent_steps = Some(ag.steps as u32);
                        job.base.tools_used = ag.tools_used.clone();
                    }
                    ag.elapsed_ms_total.saturating_add(resp.elapsed_ms)
                } else {
                    resp.elapsed_ms
                };

                // 各层人设覆盖只改 system_prompt/persona_extra，不碰 max_reply_chars：
                // 直接读 config.llm 的标量（缺省回退任务快照值），去掉整份 LlmSettings 克隆。
                let max_reply_chars = self
                    .config
                    .llm
                    .as_ref()
                    .map_or(job.llm_settings.max_reply_chars, |l| l.max_reply_chars);
                // 统一走 prepare_llm_segments：剥离 <think> 思考链、清洗前缀与乱码，开启分段时拆气泡。
                let (display, segments) =
                    prepare_llm_segments(&resp.text, max_reply_chars, &self.config.segmented_reply);
                if !display.is_empty() && !segments.is_empty() {
                    let skey = job.base.session_key.clone();
                    return self.make_deliver_effect(
                        &skey,
                        job.epoch,
                        job.base,
                        CandidateText::segmented(
                            display,
                            segments,
                            ReplySource::Llm,
                            Some(total_elapsed),
                            None,
                        ),
                    );
                }
                self.finish_reply_with_fallback(
                    job,
                    SessionFailure::new("invalid_response", "模型返回为空或清洗后为空"),
                )
            }
            Ok(_) => self.finish_reply_with_fallback(
                job,
                SessionFailure::new("disabled", "LLM 在回复返回前已停用"),
            ),
            Err(failure) => {
                // context_length 只自动紧预算重试一次；用新 job_id 避免外部执行器旧 CancelFlag 串号。
                if failure.kind == "context_length"
                    && job.attempt == 0
                    && self.running
                    && self.llm_enabled()
                {
                    let mut s =
                        effective_llm_settings_for(&self.config, &job.base.source_conversation)
                            .unwrap_or_else(|| job.llm_settings.clone());
                    // 紧预算重试沿用本会话生效的模型（含 `/model` 切换），不被默认配置拉回主模型。
                    s.model = job.llm_settings.model.clone();
                    let mut tight_cfg = job.reply_ctx.builder_cfg.clone();
                    tight_cfg.max_tokens = (tight_cfg.max_tokens.saturating_mul(3) / 5).max(1_000);
                    tight_cfg.max_message_chars = 200;
                    tight_cfg.recent_full /= 2;
                    tight_cfg.now_unix = Some(now_unix);
                    let plan2 = build_context(&ContextRequest {
                        persona: &job.reply_ctx.persona,
                        is_group: job.reply_ctx.is_group,
                        group_title: if job.reply_ctx.is_group {
                            job.reply_ctx.title.as_str()
                        } else {
                            ""
                        },
                        peer_title: if job.reply_ctx.is_group {
                            ""
                        } else {
                            job.reply_ctx.title.as_str()
                        },
                        history: &job.reply_ctx.history_items,
                        batch: &job.reply_ctx.batch_items,
                        state: job.reply_ctx.state_input.as_ref(),
                        cfg: &tight_cfg,
                    });
                    self.last_context = Some(plan2.stats.clone());
                    let new_job_id = self.alloc_job_id();
                    let mut next_base = job.base.clone();
                    next_base.context = Some(plan2.stats.clone());
                    next_base.trigger_texts = plan2.trigger_texts.clone();
                    let mut msgs2 = plan2.messages;
                    if !job.reply_ctx.images.is_empty() {
                        if let Some(lu) = msgs2.iter_mut().rev().find(|m| m.role == "user") {
                            lu.images = job.reply_ctx.images.clone();
                        }
                    }
                    let request = build_reply_completion_request(&s, msgs2);
                    let next_job = PendingReply {
                        epoch: job.epoch,
                        attempt: job.attempt + 1,
                        reply_ctx: job.reply_ctx,
                        base: next_base,
                        llm_settings: s,
                        batch_entries: job.batch_entries,
                        agent: None,
                    };
                    self.tracked_llm
                        .insert(new_job_id, TrackedLlmJob::Reply(Box::new(next_job)));
                    if let Some(session) = self.sessions.get_mut(&job.base.session_key) {
                        session.active_reply_job = Some(new_job_id);
                    }
                    return vec![Effect::CallLlm {
                        session_key: job.base.session_key,
                        job_id: new_job_id,
                        epoch: job.epoch,
                        purpose: LlmPurpose::Reply,
                        request,
                    }];
                }
                self.finish_reply_with_fallback(job, failure)
            }
        }
    }

    fn finish_reply_with_fallback(
        &mut self,
        job: PendingReply,
        failure: SessionFailure,
    ) -> Vec<Effect> {
        if let Some(text) = self.pick_fallback(&job.base.session_key, &job.base.source_conversation)
        {
            let skey = job.base.session_key.clone();
            let segments =
                if self.config.segmented_reply.enable && !self.config.segmented_reply.only_llm {
                    split_rule_segments(&text, &self.config.segmented_reply)
                } else {
                    vec![text.clone()]
                };
            return self.make_deliver_effect(
                &skey,
                job.epoch,
                job.base,
                CandidateText::segmented(
                    text,
                    segments,
                    ReplySource::Fallback,
                    None,
                    Some(failure),
                ),
            );
        }

        let reason = format!(
            "模型调用失败（{}：{}），未配置兜底，本轮保持沉默",
            failure_kind_label(&failure.kind),
            failure.message
        );
        self.finish_skip(
            SkipMeta {
                target: Some(job.base.target),
                table: job.base.table,
                text: job.base.incoming_text,
                msg_key: job.base.msg_key,
                trigger_keys: job.base.trigger_keys,
                context: job.base.context,
                failure: Some(failure),
            },
            reason,
        )
    }

    fn on_deliver_finished(
        &mut self,
        job_id: u64,
        result: Result<DeliverReceipt, String>,
        now: Instant,
        now_unix: i64,
    ) -> Vec<Effect> {
        let Some(skey) = self.deliver_index.remove(&job_id) else {
            // 重复回执或未知 job_id：不重复计统计、不重复发 decision。
            return Vec::new();
        };
        if self
            .approved_in_flight
            .as_ref()
            .is_some_and(|f| f.job_id == job_id)
        {
            return self.on_approved_bubble_finished(result, now);
        }
        let meta = self.sessions.get_mut(&skey).and_then(|s| {
            if s.active_delivery
                .as_ref()
                .is_some_and(|m| m.job_id == job_id)
            {
                s.active_delivery.take()
            } else {
                None
            }
        });
        let Some(meta) = meta else {
            return Vec::new();
        };

        // 多气泡链中的一条气泡回执：交给专门的分段收尾逻辑（不打断剩余气泡节奏）。
        if self
            .sessions
            .get(&skey)
            .is_some_and(|s| s.segment_plan.is_some())
        {
            return self.on_segment_bubble_finished(skey, meta, result, now, now_unix);
        }

        // 即使收到回执时 bot 已停止（停止前已发给宿主的投递），也要如实记账并登记回声，
        // 否则刚发出去的文本回库后会被误判成人工介入。
        let base = &meta.base;
        let mut out = Vec::new();
        match result {
            Ok(receipt) => match meta.mode {
                CandidateMode::Live => {
                    self.stats.sent += 1;
                    self.record_bot_send_both(
                        &base.target,
                        &base.source_conversation,
                        &meta.cand.text,
                        now,
                        base.is_group,
                    );
                    out.push(Effect::EmitDecision(SessionDecision {
                        action: "replied".to_string(),
                        source: meta.cand.source.code().to_string(),
                        target: Some(base.target.clone()),
                        table: base.table.clone(),
                        text: base.incoming_text.clone(),
                        reply: Some(meta.cand.text.clone()),
                        reason: None,
                        llm_ms: meta.cand.llm_ms,
                        seq: receipt.seq,
                        msg_key: base.msg_key.clone(),
                        trigger_keys: base.trigger_keys.clone(),
                        job_id: Some(job_id),
                        draft_id: None,
                        context: base.context.clone(),
                        failure: meta.cand.failure.clone(),
                        agent_steps: base.agent_steps,
                        tools_used: base.tools_used.clone(),
                    }));
                    // 先让宿主广播已回复决策，再追加后台心情 judge 调用（若本轮智能体已调 adjust_mood 则跳过防双重调整）。
                    let mood_already_adjusted = base.tools_used.iter().any(|t| t == "adjust_mood");
                    if !mood_already_adjusted {
                        if let Some(judge) = self.make_mood_judge_effect(MoodJudgeInput {
                            session_key: base.session_key.clone(),
                            is_group: base.is_group,
                            source_conversation: base.source_conversation.clone(),
                            persona_name: base.persona_name.clone(),
                            speaker_label: base.speaker_label.clone(),
                            user_texts: base.trigger_texts.clone(),
                            reply_text: meta.cand.text.clone(),
                            now_unix,
                        }) {
                            out.push(judge);
                        }
                    }
                }
                CandidateMode::Draft => {
                    self.stats.drafted += 1;
                    out.push(Effect::EmitDecision(SessionDecision {
                        action: "drafted".to_string(),
                        source: meta.cand.source.code().to_string(),
                        target: Some(base.target.clone()),
                        table: base.table.clone(),
                        text: base.incoming_text.clone(),
                        reply: Some(meta.cand.text.clone()),
                        reason: None,
                        llm_ms: meta.cand.llm_ms,
                        seq: None,
                        msg_key: base.msg_key.clone(),
                        trigger_keys: base.trigger_keys.clone(),
                        job_id: Some(job_id),
                        draft_id: receipt.draft_id,
                        context: base.context.clone(),
                        failure: meta.cand.failure.clone(),
                        agent_steps: base.agent_steps,
                        tools_used: base.tools_used.clone(),
                    }));
                }
                CandidateMode::DryRun => {
                    self.stats.dry_runs += 1;
                    out.push(Effect::EmitDecision(SessionDecision {
                        action: "dry_run".to_string(),
                        source: meta.cand.source.code().to_string(),
                        target: Some(base.target.clone()),
                        table: base.table.clone(),
                        text: base.incoming_text.clone(),
                        reply: Some(meta.cand.text.clone()),
                        reason: None,
                        llm_ms: meta.cand.llm_ms,
                        seq: None,
                        msg_key: base.msg_key.clone(),
                        trigger_keys: base.trigger_keys.clone(),
                        job_id: Some(job_id),
                        draft_id: None,
                        context: base.context.clone(),
                        failure: meta.cand.failure.clone(),
                        agent_steps: base.agent_steps,
                        tools_used: base.tools_used.clone(),
                    }));
                }
            },
            Err(err_msg) => {
                self.stats.failed += 1;
                let reason = if err_msg.trim().is_empty() {
                    "发送失败".to_string()
                } else if err_msg.starts_with("发送") {
                    err_msg
                } else {
                    format!("发送失败: {err_msg}")
                };
                out.push(Effect::EmitDecision(SessionDecision {
                    action: "failed".to_string(),
                    source: "none".to_string(),
                    target: Some(base.target.clone()),
                    table: base.table.clone(),
                    text: base.incoming_text.clone(),
                    reply: None,
                    reason: Some(reason),
                    llm_ms: None,
                    seq: None,
                    msg_key: base.msg_key.clone(),
                    trigger_keys: base.trigger_keys.clone(),
                    job_id: Some(job_id),
                    draft_id: None,
                    context: base.context.clone(),
                    failure: meta.cand.failure.clone(),
                    agent_steps: base.agent_steps,
                    tools_used: base.tools_used.clone(),
                }));
            }
        }

        // 投递槽已释放：优先派发排队中的指令即时回复，若仍有积压批次则立即串行处理。
        out.extend(self.flush_after_slot_release(&skey, now, now_unix));
        out
    }

    /// 普通投递槽释放后的统一收尾：先发排队指令回复，再处理积压连发批次。
    fn flush_after_slot_release(
        &mut self,
        skey: &SessionKey,
        now: Instant,
        now_unix: i64,
    ) -> Vec<Effect> {
        if !self.running {
            return Vec::new();
        }
        let mut out = Vec::new();
        let next_cmd = self.sessions.get_mut(skey).and_then(|s| {
            if s.active_delivery.is_some() || s.segment_plan.is_some() {
                None
            } else {
                s.pending_immediate
                    .pop_front()
                    .map(|(b, c)| (s.epoch, b, c))
            }
        });
        if let Some((epoch, b, c)) = next_cmd {
            out.extend(self.make_deliver_effect(skey, epoch, b, c));
            return out;
        }

        let has_next = self
            .sessions
            .get(skey)
            .is_some_and(|s| !s.pending_burst.is_empty());
        if has_next {
            if let Some(s) = self.sessions.get_mut(skey) {
                s.pending_due = Some(now);
            }
            out.extend(self.flush_session(skey, now, now_unix));
        }
        out
    }

    /// 多气泡链中单个气泡的发送回执。
    ///
    /// 设计要点：
    /// - 每发出一个气泡都立刻登记回声（`record_bot_send_both`），防止这条气泡回库后被误判成主人手动发言；
    /// - 非最后一个气泡回执后不释放整轮回复的互斥（`segment_plan` 保持 Some），只安排下一次发送时刻；
    /// - 最后一个气泡回执后才 `sent += 1`、广播一条完整的 `replied` decision 并触发一次心情 judge。
    fn on_segment_bubble_finished(
        &mut self,
        skey: SessionKey,
        meta: DeliveryMeta,
        result: Result<DeliverReceipt, String>,
        now: Instant,
        now_unix: i64,
    ) -> Vec<Effect> {
        match result {
            Err(err_msg) => {
                self.stats.failed += 1;
                let (done_count, total_count) = self
                    .sessions
                    .get(&skey)
                    .and_then(|s| s.segment_plan.as_ref())
                    .map(|p| (p.next_idx.saturating_sub(1), p.segments.len()))
                    .unwrap_or((0, 1));
                if let Some(s) = self.sessions.get_mut(&skey) {
                    s.segment_plan = None;
                    s.next_segment_due = None;
                }
                let reason = if err_msg.trim().is_empty() {
                    "发送失败".to_string()
                } else {
                    format!("发送失败: {err_msg}")
                };
                let mut out = vec![Effect::EmitDecision(SessionDecision {
                    action: "failed".to_string(),
                    source: "none".to_string(),
                    target: Some(meta.base.target.clone()),
                    table: meta.base.table.clone(),
                    text: meta.base.incoming_text.clone(),
                    reply: None,
                    reason: Some(format!(
                        "多气泡分段发送中断（{done_count}/{total_count} 个气泡已发出，本条失败）：{reason}"
                    )),
                    llm_ms: meta.cand.llm_ms,
                    seq: None,
                    msg_key: meta.base.msg_key.clone(),
                    trigger_keys: meta.base.trigger_keys.clone(),
                    job_id: Some(meta.job_id),
                    draft_id: None,
                    context: meta.base.context.clone(),
                    failure: meta.cand.failure.clone(),
                    agent_steps: meta.base.agent_steps,
                    tools_used: meta.base.tools_used.clone(),
                })];
                out.extend(self.flush_after_slot_release(&skey, now, now_unix));
                out
            }
            Ok(receipt) => {
                self.record_bot_send_both(
                    &meta.base.target,
                    &meta.base.source_conversation,
                    &meta.cand.text,
                    now,
                    meta.base.is_group,
                );

                let seg_cfg = self.config.segmented_reply.clone();
                let mut next_due_ms: Option<u64> = None;
                let finished_plan: Option<SegmentPlan> = {
                    let Some(s) = self.sessions.get_mut(&skey) else {
                        return Vec::new();
                    };
                    let Some(plan) = s.segment_plan.as_ref() else {
                        return Vec::new();
                    };
                    if plan.next_idx < plan.segments.len() {
                        let next_len = plan.segments[plan.next_idx].chars().count();
                        let full_len: usize = plan.segments.iter().map(|x| x.chars().count()).sum();
                        next_due_ms = Some(segment_delay_ms(
                            next_len,
                            full_len,
                            &mut self.rng_state,
                            &seg_cfg,
                        ));
                        None
                    } else {
                        s.segment_plan.take()
                    }
                };

                if let Some(delay_ms) = next_due_ms {
                    if let Some(s) = self.sessions.get_mut(&skey) {
                        s.next_segment_due = Some(now + Duration::from_millis(delay_ms));
                    }
                    return Vec::new();
                }

                let Some(plan) = finished_plan else {
                    return Vec::new();
                };
                if let Some(s) = self.sessions.get_mut(&skey) {
                    s.next_segment_due = None;
                }
                self.stats.sent += 1;
                let display = plan.segments.join("\n");
                let base = &plan.base;
                let mut out = vec![Effect::EmitDecision(SessionDecision {
                    action: "replied".to_string(),
                    source: plan.source.code().to_string(),
                    target: Some(base.target.clone()),
                    table: base.table.clone(),
                    text: base.incoming_text.clone(),
                    reply: Some(display.clone()),
                    reason: None,
                    llm_ms: plan.llm_ms,
                    seq: receipt.seq,
                    msg_key: base.msg_key.clone(),
                    trigger_keys: base.trigger_keys.clone(),
                    job_id: Some(meta.job_id),
                    draft_id: None,
                    context: base.context.clone(),
                    failure: plan.failure.clone(),
                    agent_steps: base.agent_steps,
                    tools_used: base.tools_used.clone(),
                })];
                if let Some(judge) = self.make_mood_judge_effect(MoodJudgeInput {
                    session_key: base.session_key.clone(),
                    is_group: base.is_group,
                    source_conversation: base.source_conversation.clone(),
                    persona_name: base.persona_name.clone(),
                    speaker_label: base.speaker_label.clone(),
                    user_texts: base.trigger_texts.clone(),
                    reply_text: display,
                    now_unix,
                }) {
                    out.push(judge);
                }
                out.extend(self.flush_after_slot_release(&skey, now, now_unix));
                out
            }
        }
    }

    fn on_approved_segments(
        &mut self,
        session_key: SessionKey,
        target: String,
        source_code: String,
        segments: Vec<String>,
        is_group: bool,
        now: Instant,
    ) -> Vec<Effect> {
        let clean: Vec<String> = segments
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if clean.is_empty() {
            return Vec::new();
        }
        self.approved_queue.push_back(ApprovedBatch {
            session_key,
            target,
            source_code,
            segments: clean,
            next_idx: 0,
            is_group,
        });
        if self.approved_next_due.is_none() && self.approved_in_flight.is_none() {
            self.approved_next_due = Some(now);
        }
        self.pump_approved_segments(now)
    }

    /// 已批准草稿的后续分段气泡定时器推进（不依赖 bot `running` 状态）。
    fn pump_approved_segments(&mut self, now: Instant) -> Vec<Effect> {
        if self.approved_in_flight.is_some() {
            return Vec::new();
        }
        if self.approved_next_due.is_some_and(|d| now < d) {
            return Vec::new();
        }
        if self.approved_current.is_none() {
            self.approved_current = self.approved_queue.pop_front();
        }
        let next_info = {
            let Some(cur) = self.approved_current.as_mut() else {
                self.approved_next_due = None;
                return Vec::new();
            };
            if cur.next_idx >= cur.segments.len() {
                None
            } else {
                let text = cur.segments[cur.next_idx].clone();
                cur.next_idx += 1;
                Some((
                    cur.session_key.clone(),
                    cur.target.clone(),
                    cur.source_code.clone(),
                    cur.is_group,
                    text,
                ))
            }
        };
        let Some((session_key, target, source_code, is_group, text)) = next_info else {
            self.approved_current = None;
            self.approved_next_due = None;
            return Vec::new();
        };
        self.approved_next_due = None;
        let job_id = self.alloc_job_id();
        let epoch = self
            .sessions
            .get(&session_key)
            .map(|s| s.epoch)
            .unwrap_or(1);
        self.approved_in_flight = Some(ApprovedInflight {
            job_id,
            session_key: session_key.clone(),
            target: target.clone(),
            is_group,
            text: text.clone(),
        });
        self.deliver_index.insert(job_id, session_key.clone());
        vec![Effect::DeliverCandidate {
            session_key,
            job_id,
            epoch,
            target,
            text,
            source_code,
            mode: CandidateMode::Live,
        }]
    }

    fn on_approved_bubble_finished(
        &mut self,
        result: Result<DeliverReceipt, String>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(in_flight) = self.approved_in_flight.take() else {
            return Vec::new();
        };
        let Some((has_more, next_len, full_len)) = self.approved_current.as_ref().map(|cur| {
            let more = cur.next_idx < cur.segments.len();
            let next_len = if more {
                cur.segments[cur.next_idx].chars().count()
            } else {
                0
            };
            let full_len: usize = cur.segments.iter().map(|x| x.chars().count()).sum();
            (more, next_len, full_len)
        }) else {
            // bot 已停止导致批次被取消：本气泡即使已发出也只登记回声，不再排后续。
            if result.is_ok() {
                self.record_bot_send_both(
                    &in_flight.target,
                    &in_flight.session_key.conversation_id,
                    &in_flight.text,
                    now,
                    in_flight.is_group,
                );
            }
            return Vec::new();
        };

        match result {
            Ok(_) => {
                self.record_bot_send_both(
                    &in_flight.target,
                    &in_flight.session_key.conversation_id,
                    &in_flight.text,
                    now,
                    in_flight.is_group,
                );
                let seg_cfg = self.config.segmented_reply.clone();
                if has_more {
                    let delay = segment_delay_ms(next_len, full_len, &mut self.rng_state, &seg_cfg);
                    self.approved_next_due = Some(now + Duration::from_millis(delay));
                } else {
                    self.approved_current = None;
                    if !self.approved_queue.is_empty() {
                        self.approved_next_due = Some(now + Duration::from_millis(200));
                    }
                }
                self.pump_approved_segments(now)
            }
            Err(err_msg) => {
                // 一条失败即中止本份草稿的剩余气泡（避免后半句没头没尾），继续处理队列里其它已批准草稿。
                self.approved_current = None;
                self.approved_next_due = Some(now);
                let mut out = vec![Effect::EmitDecision(SessionDecision {
                    action: "failed".to_string(),
                    source: "none".to_string(),
                    target: Some(in_flight.target.clone()),
                    table: String::new(),
                    text: String::new(),
                    reply: None,
                    reason: Some(format!(
                        "已批准草稿的后续分段气泡发送失败，本份剩余分段已停止：{err_msg}"
                    )),
                    llm_ms: None,
                    seq: None,
                    msg_key: None,
                    trigger_keys: Vec::new(),
                    job_id: Some(in_flight.job_id),
                    draft_id: None,
                    context: None,
                    failure: None,
                    agent_steps: None,
                    tools_used: Vec::new(),
                })];
                out.extend(self.pump_approved_segments(now));
                out
            }
        }
    }

    // -----------------------------------------------------------------------
    // 兜底与心情 judge 内部 helper
    // -----------------------------------------------------------------------

    fn persona_name_for(&self, skey: &SessionKey) -> String {
        if self.effective_system_prompt_is_empty(skey) {
            crate::persona::NAME.to_string()
        } else {
            String::new()
        }
    }

    fn record_bot_send_both(
        &mut self,
        send_target: &str,
        source_conversation: &str,
        text: &str,
        now: Instant,
        is_group: bool,
    ) {
        // 回声按「实际发送目标」回来，因此 send_target 必须记；
        // 群冷却与静音一样按源会话查询，若有 group_target 重定向导致两者不同，源会话也补记一次冷却/回声。
        self.gate.record_bot_send(send_target, text, now, is_group);
        if send_target != source_conversation {
            self.gate
                .record_bot_send(source_conversation, text, now, is_group);
        }
    }

    fn pick_fallback(&mut self, key: &SessionKey, source_conversation: &str) -> Option<String> {
        // 会话只写了 `fallback` 时不能沿用全局 `fallbacks` 轮换列表（与 `Profile::build` 一致）。
        let session_cfg = self.config.session(source_conversation);
        let single = session_cfg
            .and_then(|s| s.fallback.clone())
            .or_else(|| self.config.fallback.clone());
        let list: &[String] = match session_cfg {
            Some(s) => match &s.fallbacks {
                Some(l) => l.as_slice(),
                None if s.fallback.is_some() => &[],
                None => self.config.fallbacks.as_slice(),
            },
            None => self.config.fallbacks.as_slice(),
        };

        // 仅当列表存在非空白项时才推进轮换游标（与旧 clean_fallback_list 非空判断一致）；
        // state 只借 sessions 字段（与 list 借的 config 字段不冲突），递增后不再借用 state。
        if list.iter().any(|s| !s.trim().is_empty()) {
            let state = self.sessions.entry(key.clone()).or_default();
            let idx = state.fallback_idx;
            state.fallback_idx = state.fallback_idx.wrapping_add(1);
            return pick_trimmed_fallback(list, idx);
        }
        single.filter(|s| !s.trim().is_empty())
    }

    fn make_mood_judge_effect(&mut self, input: MoodJudgeInput) -> Option<Effect> {
        // 只拷出 judge 需要的 model/top_p/presence_penalty/timeout_secs 四个字段，
        // 在块结束即释放对 self.config 的借用，避免整份克隆含 fallback_models 的配置。
        let (model, top_p, presence_penalty, timeout_secs) = {
            let l = self.config.llm.as_ref().filter(|l| l.enabled)?;
            (
                l.model.clone(),
                l.top_p,
                l.presence_penalty,
                l.timeout_secs
                    .clamp(MOOD_JUDGE_TIMEOUT_MIN_SECS, MOOD_JUDGE_TIMEOUT_MAX_SECS),
            )
        };
        let scope = memory_scope_for(
            &input.session_key.account_id,
            &input.source_conversation,
            input.is_group,
        );
        let generation = self.mood_store.generation();
        let messages = self.mood_store.judge_messages(
            &scope,
            &input.persona_name,
            &input.speaker_label,
            &input.user_texts,
            &input.reply_text,
            input.now_unix.saturating_mul(1000),
        );
        let request = CompletionRequest {
            model,
            messages,
            max_tokens: MOOD_JUDGE_MAX_TOKENS,
            temperature: None,
            stream: true,
            json_mode: true,
            include_usage: true,
            strip_images_on_reject: false,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p,
            presence_penalty,
            timeout_total: Duration::from_secs(timeout_secs),
        };
        let job_id = self.alloc_job_id();
        let epoch = self
            .sessions
            .get(&input.session_key)
            .map(|s| s.epoch)
            .unwrap_or(1);
        self.tracked_llm.insert(
            job_id,
            TrackedLlmJob::MoodJudge {
                scope: scope.clone(),
                generation,
            },
        );
        Some(Effect::CallLlm {
            session_key: input.session_key,
            job_id,
            epoch,
            purpose: LlmPurpose::MoodJudge { scope, generation },
            request,
        })
    }

    fn apply_mood_judge_result(
        &mut self,
        job_id: u64,
        result: Result<CompletionResponse, SessionFailure>,
        scope: &MemoryScope,
        generation: u64,
        now_unix: i64,
    ) {
        match result {
            Ok(resp) => {
                if resp.text.trim().is_empty() {
                    tracing::debug!(job_id, "心情判断返回空文本，已跳过");
                    return;
                }
                // judge 输出是 JSON，必须直接 parse_judge_raw 解析原始文本，绝不先 clean_reply 截断。
                let Some(jr) = parse_judge_raw(&resp.text) else {
                    tracing::debug!(job_id, "心情判断 JSON 解析失败，已跳过");
                    return;
                };
                match self.mood_store.apply_judged(
                    scope,
                    &jr,
                    now_unix.saturating_mul(1000),
                    Some(generation),
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(
                            job_id,
                            "心情账本代数已变化（期间发生 reset/reload），丢弃旧 judge 结果"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(job_id, error = %e, "心情判断写盘失败（内存已更新）");
                    }
                }
            }
            Err(f) => {
                tracing::debug!(job_id, kind = %f.kind, "心情判断模型调用失败，已跳过");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    include!("session/tests.rs");
}

#[cfg(test)]
mod f10_override_tests {
    use super::*;
    use crate::session_overrides::SessionOverrideEntry;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct EmptyHistory;
    impl HistorySource for EmptyHistory {
        fn read_history(&self, _: &str, _: &str, _: usize) -> Result<Vec<MessageRow>, String> {
            Ok(Vec::new())
        }
        fn conversation_title(&self, _: &str, _: &str, _: bool) -> Option<String> {
            None
        }
    }

    fn test_cfg() -> BotConfig {
        toml::from_str(
            r#"
targets = ["wxid_peer"]
allow = ["*"]
admins = ["wxid_admin"]
fallback = "兜底"
[llm]
enabled = false
base_url = "http://127.0.0.1:9/v1"
api_key = "k"
model = "m-main"
system_prompt = ""
max_tokens = 128
temperature = 0.2
timeout_secs = 5
context_tokens = 4000
context_recent = 8
fallback_models = [{ model = "m2" }]
[personas."预设甲"]
system_prompt = "人设甲正文"
"#,
        )
        .expect("测试 TOML 配置合法")
    }

    fn cmd_event(conv: &str, text: &str, now_unix: i64, seq: u64) -> SessionEvent {
        SessionEvent::Incoming {
            item: InboundItem {
                session_key: SessionKey::new("", conv),
                is_group: false,
                msg: WatchedMessage {
                    db: "preview".into(),
                    table: "Msg_peer".into(),
                    local_id: format!("c{seq}"),
                    sender_id: "wxid_admin".into(),
                    is_self: false,
                    local_type: 1,
                    create_time: now_unix,
                    kind: "text".into(),
                    text: text.to_string(),
                    group_sender: None,
                    sender_name: Some("管理员".into()),
                    at_users: Vec::new(),
                    own_wxid: None,
                    sender_wxid: Some("wxid_admin".to_string()),
                    quote_sender: None,
                    quote_text: None,
                    server_id: None,
                    revoke_target_id: None,
                },
            },
            now: Instant::now(),
            now_unix,
        }
    }

    fn make_mgr(cfg: BotConfig, tag: &str) -> SessionManager {
        let p = std::env::temp_dir().join(format!(
            "wxlink-f10-mgr-{tag}-{}-{}.json",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        SessionManager::new(cfg, Arc::new(EmptyHistory), MoodStore::open(p), true, false)
    }

    #[test]
    fn slash_overrides_export_restore_and_config_cleanup_work() {
        let mut m1 = make_mgr(test_cfg(), "a");
        assert_eq!(m1.overrides_revision(), 0);
        m1.handle_event(cmd_event("wxid_peer", "/persona 预设甲", 10_000, 1));
        m1.handle_event(cmd_event("wxid_peer", "/model m2", 10_100, 2));
        m1.handle_event(cmd_event("wxid_peer", "/new", 10_200, 3));
        assert_eq!(m1.overrides_revision(), 3, "三次有效覆盖各递增一次");

        let entries = m1.export_session_overrides();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].persona_choice.as_deref(), Some("预设甲"));
        assert_eq!(entries[0].model_override.as_deref(), Some("m2"));
        assert_eq!(entries[0].context_since_unix, 10_200);

        // 重启恢复（manager2 全新内存）
        let mut m2 = make_mgr(test_cfg(), "b");
        m2.restore_session_overrides(&entries);
        assert_eq!(
            m2.export_session_overrides(),
            entries,
            "重启恢复后导出完全一致"
        );

        // 热更新删除人设预设甲、并从模型列表去掉 m2：悬空选择被清理，context_since_unix 保留
        let mut cfg2 = test_cfg();
        cfg2.personas.clear();
        if let Some(l) = cfg2.llm.as_mut() {
            l.fallback_models.clear();
        }
        let rev_before = m2.overrides_revision();
        m2.handle_event(SessionEvent::ConfigUpdated { config: cfg2 });
        assert_eq!(m2.overrides_revision(), rev_before + 1);
        let cleaned = m2.export_session_overrides();
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].persona_choice, None, "已删预设不能继续悬空");
        assert_eq!(
            cleaned[0].model_override, None,
            "不在可选列表的模型覆盖被清掉"
        );
        assert_eq!(
            cleaned[0].context_since_unix, 10_200,
            "上下文游标不受清理影响"
        );
    }

    #[test]
    fn restore_drops_unknown_preset_and_model_up_front() {
        let mut m = make_mgr(test_cfg(), "c");
        let raw = vec![SessionOverrideEntry {
            account_id: "".into(),
            conversation_id: "wxid_peer".into(),
            context_since_unix: 777,
            persona_choice: Some("不存在的预设".into()),
            model_override: Some("未列出的模型".into()),
        }];
        m.restore_session_overrides(&raw);
        let out = m.export_session_overrides();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].persona_choice, None);
        assert_eq!(out[0].model_override, None);
        assert_eq!(out[0].context_since_unix, 777);
    }
}

#[cfg(test)]
mod perf_preview_tests {
    use super::*;
    use std::hint::black_box;

    const PREVIEW_T_UNIX: i64 = 1_800_000_000;

    fn preview_base_cfg() -> BotConfig {
        let mut cfg = BotConfig {
            targets: vec!["*".to_string()],
            allow: vec!["*".to_string()],
            reply_in_group: true,
            ..Default::default()
        };
        cfg.keywords.insert("ping".to_string(), "pong".to_string());
        cfg.keywords
            .insert("状态".to_string(), "状态很好".to_string());
        cfg.contains
            .insert("天气".to_string(), "今天天气不错".to_string());
        cfg.contains
            .insert("有点长的包含词".to_string(), "长包含命中".to_string());
        cfg.regex
            .insert("^编号(\\d+)$".to_string(), "收到编号{{1}}".to_string());
        cfg.fallback = Some("兜底回复".to_string());
        cfg.safety.input_block_words = vec!["屏蔽词甲".to_string()];

        let mut sc = crate::config::SessionConfig::default();
        sc.keywords
            .insert("ping".to_string(), "覆盖后的pong".to_string());
        sc.keywords
            .insert("专属词".to_string(), "专属回复".to_string());
        sc.contains
            .insert("会话包含".to_string(), "会话包含回复".to_string());
        sc.fallback = Some("会话兜底".to_string());
        cfg.sessions.insert("wxid_override".to_string(), sc);
        cfg
    }

    fn preview_llm_config() -> LlmSettings {
        toml::from_str(
            "enabled = true\n\
             base_url = \"http://127.0.0.1:9/v1\"\n\
             api_key = \"synthetic-test-key\"\n\
             model = \"synthetic-model\"\n\
             system_prompt = \"\"\n\
             max_tokens = 200\n\
             temperature = 0.7\n\
             timeout_secs = 20\n\
             context_tokens = 150000\n\
             context_recent = 8\n\
             max_reply_chars = 500\n",
        )
        .expect("合成 LlmSettings TOML 合法")
    }

    fn preview_row(local_id: &str, is_self: bool, text: &str, create_time: i64) -> MessageRow {
        MessageRow {
            db: "message_0.db".to_string(),
            local_id: local_id.to_string(),
            sender_id: if is_self { "1".into() } else { "2".into() },
            sender_name: if is_self {
                "我".into()
            } else {
                "wxid_aze".into()
            },
            is_self,
            local_type: 1,
            create_time,
            body: text.to_string(),
            group_sender: None,
            kind: "text".to_string(),
            text: text.to_string(),
            error: None,
            sender_display: if is_self {
                "我".into()
            } else {
                "阿哲".into()
            },
            sender_wxid: if is_self {
                String::new()
            } else {
                "wxid_aze".into()
            },
            quote_text: None,
        }
    }

    /// 优化前 `build_preview` 的逐行参考实现（保留原两次 `RuleSet::for_target` 构建位置）。
    #[allow(clippy::too_many_arguments)]
    fn ref_build_preview(
        config: &BotConfig,
        target: &str,
        sender_wxid: Option<&str>,
        sender_name: Option<&str>,
        text: &str,
        is_group: bool,
        history_rows: &[MessageRow],
        state: Option<StateBlockInput>,
        now_unix: i64,
    ) -> PreviewBundle {
        let target_trimmed = target.trim();
        let lookup_target = if target_trimmed.is_empty() {
            "preview"
        } else {
            target_trimmed
        };
        let reply_target = resolve_reply_target_for(config, target_trimmed, is_group);

        let preview_table = if target_trimmed.is_empty() {
            wxlink_message::table_of("preview")
        } else {
            fallback_table_name("", target_trimmed)
        };

        let synth_msg = WatchedMessage {
            db: "preview".to_string(),
            table: preview_table.clone(),
            local_id: "__preview_current__".to_string(),
            sender_id: "preview".to_string(),
            is_self: false,
            local_type: 1,
            create_time: now_unix,
            kind: "text".to_string(),
            text: text.to_string(),
            group_sender: if is_group {
                sender_wxid.map(str::to_string)
            } else {
                None
            },
            sender_name: sender_name.map(str::to_string),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: sender_wxid.map(str::to_string),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        };

        let regex_rules = build_regex_rules(config);
        let safety = SafetyFilter::new(&config.safety).ok();
        let cmd_req = parse_command(text, &config.command_prefix);
        let body_for_match = config.strip_wake_prefix(text);

        let gate = if let Some(cmd) = &cmd_req {
            let allow_ok = target_trimmed.is_empty()
                || config.allow.iter().any(|a| a == "*" || a == &reply_target);
            if !allow_ok {
                PreviewGate {
                    would_trigger: false,
                    blocked_by: Some("allow".to_string()),
                    reason: Some(format!(
                        "{reply_target} 不在发送白名单里（指令同样受 allow 约束）"
                    )),
                }
            } else {
                let extra = match cmd {
                    CommandRequest::Help | CommandRequest::Sid => "",
                    _ => "；该指令依赖运行中会话状态，线上才会执行，预览不修改会话/记忆",
                };
                PreviewGate {
                    would_trigger: true,
                    blocked_by: None,
                    reason: Some(format!("斜杠指令本地执行（不调用模型、不耗配额）{extra}")),
                }
            }
        } else {
            match check_config_gates(
                config,
                lookup_target,
                &reply_target,
                is_group,
                &synth_msg,
                !target_trimmed.is_empty(),
            ) {
                Ok(()) => {
                    let preview_rules = RuleSet::for_target(config, lookup_target);
                    if !wake_gate_pass(config, &regex_rules, &preview_rules, text) {
                        PreviewGate {
                            would_trigger: false,
                            blocked_by: Some("wake_prefix".to_string()),
                            reason: Some("未以唤醒前缀开头（wake_prefixes 已启用）".to_string()),
                        }
                    } else if safety
                        .as_ref()
                        .is_some_and(|f| f.input_block_hit(text).is_some())
                    {
                        PreviewGate {
                            would_trigger: false,
                            blocked_by: Some("input_block".to_string()),
                            reason: Some("命中入站屏蔽词（safety.input_block_words）".to_string()),
                        }
                    } else {
                        let reason = if target_trimmed.is_empty() {
                            "沙盒预览（未指定 target）：已跳过 allow 白名单；运行时静音/人工接管/群冷却请查看 bot_status"
                                .to_string()
                        } else {
                            "配置层门禁通过（预览不检查运行时静音/人工接管/群冷却，请结合 bot_status 查看）"
                                .to_string()
                        };
                        PreviewGate {
                            would_trigger: true,
                            blocked_by: None,
                            reason: Some(reason),
                        }
                    }
                }
                Err(g) => PreviewGate {
                    would_trigger: false,
                    blocked_by: Some(g.code.to_string()),
                    reason: Some(g.reason),
                },
            }
        };

        let history_items: Vec<ContextItem> = history_rows
            .iter()
            .filter_map(|r| ContextItem::from_row(r, &preview_table, None))
            .collect();
        let cur_item = ContextItem::new(
            MessageKey::new("preview", &preview_table, "__preview_current__"),
            Speaker::new(
                clean_wxid_candidate(sender_wxid),
                display_label_from_name(sender_name),
            ),
            false,
            body_for_match.to_string(),
            now_unix,
        );
        let batch = vec![cur_item];

        let eff_llm = effective_llm_settings_for(config, lookup_target);
        let (persona, builder_cfg, _identity_name) =
            persona_and_builder_cfg(config, eff_llm.as_ref(), Some(now_unix));
        let plan = build_context(&ContextRequest {
            persona: &persona,
            is_group,
            group_title: "",
            peer_title: "",
            history: &history_items,
            batch: &batch,
            state: state.as_ref(),
            cfg: &builder_cfg,
        });

        let rules = RuleSet::for_target(config, lookup_target);
        let use_llm = config.llm.as_ref().is_some_and(|l| l.enabled);
        let speaker_disp = display_label_from_name(sender_name);
        let rule_hit = match cmd_req {
            Some(CommandRequest::Help) => Some((
                help_text(&config.command_prefix, config.is_admin(sender_wxid)),
                "command",
            )),
            Some(CommandRequest::Sid) => Some((
                format!("会话 ID：{lookup_target}\n投递目标：{reply_target}"),
                "command",
            )),
            Some(_) => None,
            None => match_rule_text_compiled(
                &rules,
                &regex_rules,
                &plan.current_text,
                &speaker_disp,
                &reply_target,
                now_unix,
                use_llm,
            )
            .map(|(t, src)| (t, src.code())),
        };

        PreviewBundle {
            gate,
            plan,
            rule_hit,
        }
    }

    fn assert_bundle_eq(actual: &PreviewBundle, expected: &PreviewBundle, ctx: &str) {
        assert_eq!(actual.gate, expected.gate, "{ctx}: gate 不一致");
        assert_eq!(actual.rule_hit, expected.rule_hit, "{ctx}: rule_hit 不一致");
        let pa = &actual.plan;
        let pe = &expected.plan;
        assert_eq!(
            serde_json::to_value(&pa.messages).unwrap(),
            serde_json::to_value(&pe.messages).unwrap(),
            "{ctx}: plan.messages 不一致"
        );
        assert_eq!(
            pa.system_prompt, pe.system_prompt,
            "{ctx}: system_prompt 不一致"
        );
        assert_eq!(
            pa.current_text, pe.current_text,
            "{ctx}: current_text 不一致"
        );
        assert_eq!(
            pa.trigger_texts, pe.trigger_texts,
            "{ctx}: trigger_texts 不一致"
        );
        assert_eq!(
            pa.included_keys, pe.included_keys,
            "{ctx}: included_keys 不一致"
        );
        assert_eq!(pa.stats, pe.stats, "{ctx}: stats 不一致");
    }

    #[test]
    fn build_preview_matches_reference_matrix() {
        let base = preview_base_cfg();
        let wake_cases: Vec<Vec<&str>> =
            vec![vec![], vec!["  ", ""], vec!["问：", "ai"], vec!["  ", "ai"]];
        let targets: [(&str, bool, Option<&str>); 4] = [
            ("wxid_allowed", false, Some("阿哲")),
            ("wxid_override", false, Some("wxid_aze")),
            ("", false, None),
            ("123@chatroom", true, Some("群友小甲")),
        ];
        let texts = [
            "/help",
            "/sid",
            "/new 新话题",
            "ping",
            "专属词",
            "今天天气不错",
            "编号12345",
            "ai 今天想聊聊",
            "问：ping",
            "  问： 天气如何",
            "屏蔽词甲",
            "ai 屏蔽词甲",
            "普通闲聊完全没有命中",
            "  ping  ",
        ];
        let rows = vec![
            preview_row("h1", false, "历史第一条", PREVIEW_T_UNIX - 30),
            preview_row("h2", true, "历史回复", PREVIEW_T_UNIX - 20),
            preview_row("h3", false, "历史第二条", PREVIEW_T_UNIX - 10),
        ];
        let state_sample = StateBlockInput {
            mood: "当前心情底色：心情松弛".to_string(),
            memories: vec!["对方喜欢露营".to_string()],
            intimacy: "常聊熟人".to_string(),
            nickname: "阿哲".to_string(),
        };

        let mut case_count = 0usize;
        for wake in &wake_cases {
            for variant in 0..4 {
                let mut cfg = base.clone();
                cfg.wake_prefixes = wake.iter().map(|s| (*s).to_string()).collect();
                match variant {
                    0 => {}
                    1 => {
                        // 收紧 allow 覆盖指令与普通文本的 allow 拦截分支
                        cfg.allow = vec!["wxid_allowed".to_string()];
                    }
                    2 => {
                        cfg.llm = Some(preview_llm_config());
                        cfg.reply_in_group_only_at = true;
                        cfg.group_target = Some("投递目标群".to_string());
                    }
                    _ => {
                        cfg.command_prefix = "!".to_string();
                        cfg.wake_prefixes = if wake.is_empty() {
                            vec!["!唤醒".to_string()]
                        } else {
                            cfg.wake_prefixes.clone()
                        };
                    }
                }

                for (ti, &(target, is_group, sender_name)) in targets.iter().enumerate() {
                    let sender_wxid = if is_group {
                        Some("wxid_member_1")
                    } else {
                        Some("wxid_aze")
                    };
                    for (xi, &text) in texts.iter().enumerate() {
                        // variant 3 用 ! 前缀时也补测 / 前缀原样文本，避免漏掉普通文本路径。
                        let use_text = if variant == 3 && text.starts_with('/') {
                            text.replacen('/', "!", 1)
                        } else {
                            text.to_string()
                        };
                        let st = if (ti + xi) % 2 == 0 {
                            Some(state_sample.clone())
                        } else {
                            None
                        };
                        let expected = ref_build_preview(
                            &cfg,
                            target,
                            sender_wxid,
                            sender_name,
                            &use_text,
                            is_group,
                            &rows,
                            st.clone(),
                            PREVIEW_T_UNIX,
                        );
                        let actual = build_preview(
                            &cfg,
                            target,
                            sender_wxid,
                            sender_name,
                            &use_text,
                            is_group,
                            &rows,
                            st,
                            PREVIEW_T_UNIX,
                        );
                        assert_bundle_eq(
                            &actual,
                            &expected,
                            &format!(
                                "wake={wake:?} variant={variant} target={target} text={use_text}"
                            ),
                        );
                        case_count += 1;
                    }
                }
            }
        }
        assert!(case_count >= 800, "矩阵覆盖样本数 {case_count}");
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn build_preview_rules_dedup_bench_100_rounds() {
        let mut cfg = preview_base_cfg();
        cfg.wake_prefixes = Vec::new();
        cfg.keywords.clear();
        cfg.contains.clear();
        cfg.regex.clear();
        cfg.sessions.clear();
        cfg.safety.input_block_words.clear();
        for i in 0..500 {
            cfg.keywords
                .insert(format!("关键词_{i}"), format!("精确回复_{i}"));
            cfg.contains
                .insert(format!("包含短语_{i}"), format!("包含回复_{i}"));
        }

        let now_unix = PREVIEW_T_UNIX;
        for (label, text) in [
            ("普通文本未命中规则", "今天心情不错出来散散步"),
            ("精确规则命中", "关键词_499"),
            ("斜杠指令分支", "/help"),
        ] {
            let target = "wxid_bench";
            let ref_one = || {
                ref_build_preview(
                    black_box(&cfg),
                    black_box(target),
                    None,
                    None,
                    black_box(text),
                    false,
                    &[],
                    None,
                    black_box(now_unix),
                )
            };
            let new_one = || {
                build_preview(
                    black_box(&cfg),
                    black_box(target),
                    None,
                    None,
                    black_box(text),
                    false,
                    &[],
                    None,
                    black_box(now_unix),
                )
            };
            let before_ref = ref_one();
            let before_new = new_one();
            assert_bundle_eq(&before_new, &before_ref, label);

            for _ in 0..10 {
                black_box(ref_one());
                black_box(new_one());
            }

            let t_old = Instant::now();
            for _ in 0..100 {
                black_box(ref_one());
            }
            let old_dur = t_old.elapsed();

            let t_new = Instant::now();
            for _ in 0..100 {
                black_box(new_one());
            }
            let new_dur = t_new.elapsed();

            let old_us = old_dur.as_secs_f64() * 10_000.0;
            let new_us = new_dur.as_secs_f64() * 10_000.0;
            let speedup = old_dur.as_secs_f64() / new_dur.as_secs_f64().max(f64::MIN_POSITIVE);
            println!(
                "build_preview(500+500, wake_prefixes 空) [{label}] 100 轮：\
                 旧 {old_us:.1}us/次（共 {old_dur:?}），\
                 新 {new_us:.1}us/次（共 {new_dur:?}），约 {speedup:.2}x"
            );
        }
    }
}
