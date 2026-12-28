//! 跨宿主统一的 bot 线程执行器（engine、独立 `wxlink-bot.exe`、离线测试三方共用）。
//!
//! # 为什么把循环收进这里
//!
//! 旧实现里 engine 主循环与独立 bot 各自维护「收消息 → 调模型 → 发送」循环：
//! 在 engine 主线程里等 LLM 会卡死管道协议处理；各自写一套超时/取消逻辑又容易漏掉
//! 「急停后迟到回复照样发出去」「投递 panic 导致会话永远卡在投递中」这类坑。
//!
//! 本模块把 [`SessionManager`] 收进**唯一一条**监督线程 `wxlink-bot-supervisor` 内顺序驱动：
//!
//! - 所有 `SessionManager` 方法调用与 `Effect` 解释都在监督线程内串行发生，状态机无需内部锁；
//! - 模型调用放到有界 worker 线程（最多 [`MAX_CONCURRENT_LLM`] 个物理并发槽位），慢端点再卡
//!   也只占满自己的槽位，监督线程照常处理 Tick、急停与快照查询；
//! - 物理投递也放到独立 worker 线程，投递回执通过同一个 channel 回传监督线程喂给状态机；
//! - 外部读取状态（`bot_status` 等）只读缓存快照 `Arc<Mutex<SupervisorSnapshot>>`，
//!   绝不排队等监督线程，因此在飞模型卡住时状态查询仍是毫秒级返回。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wxlink_ai::model::{CancelFlag, CompletionRequest, CompletionResponse};
use wxlink_assistant::context_builder::ContextPlanStats;
pub use wxlink_assistant::mood_store::MoodEntryView;
use wxlink_assistant::mood_store::MoodStore;
pub use wxlink_assistant::session::{CandidateMode, DeliverReceipt, SessionDecision};
use wxlink_assistant::session::{
    DeliveryInfo, Effect, HistorySource, InboundItem, LlmPurpose, SessionEvent, SessionFailure,
    SessionManager, SessionStats, TICK_INTERVAL_MS,
};

use wxlink_assistant::llm_runner::{LlmMetrics, LlmRunner, RunnerError};
use wxlink_assistant::BotConfig;

/// 同时在跑的物理模型 worker 线程上限。
///
/// 慢端点或未响应的网关会占住 worker 直到 HTTP 超时；限制并发槽位防止外部高频触发
/// 无界 spawn 线程把内存与句柄耗尽。排队任务不占槽位，取消后在 spawn 前直接剔除。
pub const MAX_CONCURRENT_LLM: usize = 8;

/// 快照里保留的最近决策条数上限（供诊断/状态查询回看，防无界增长）。
const RECENT_DECISIONS_CAP: usize = 50;

/// 控制命令经监督线程 oneshot 确认的超时上限（状态变更、静音、心情账本读写）。
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// `channel_reply_port` 默认等待宿主主线程投递结果的超时（60 秒，防监督 worker 永久挂死）。
const DEFAULT_REPLY_PORT_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// 模型执行端口
// ---------------------------------------------------------------------------

/// 模型调用端口：把具体 `LlmRunner` 与执行器线程调度解耦，方便测试用内存假模型替换。
pub trait ModelExecutor: Send + Sync {
    /// 执行主回复模型调用；实现方应在 `cancel` 置位时尽快退出并返回 `kind = "cancelled"`。
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure>;

    /// 执行心情/记忆判断等旁路模型调用；默认委托 [`Self::execute_chat`]。
    ///
    /// `LlmRunnerExecutor` 会覆盖它改调 `complete_judge`，使主回复与 judge 在统计上分开计数。
    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.execute_chat(req, cancel)
    }

    /// 当前模型熔断原因（如 auth 密钥失效熔断），未熔断返回 `None`。
    fn circuit_reason(&self) -> Option<String> {
        None
    }

    /// 模型运行指标（token 用量、缓存命中、失败与主备切换次数）；不支持统计的执行器返回 `None`。
    fn runtime_metrics(&self) -> Option<LlmMetrics> {
        None
    }
}

fn metrics_from_runner(r: &LlmRunner) -> LlmMetrics {
    let s = r.stats();
    LlmMetrics {
        chat_calls: s.chat_calls,
        judge_calls: s.judge_calls,
        failures: s.failures,
        prompt_tokens: s.prompt_tokens,
        completion_tokens: s.completion_tokens,
        cache_hit_tokens: s.cache_hit_tokens,
        last_latency_ms: s.last_latency_ms,
        ..Default::default()
    }
}

type ChatCallFn = dyn Fn(CompletionRequest, CancelFlag) -> Result<CompletionResponse, SessionFailure>
    + Send
    + Sync;

/// 用闭包快速拼装 [`ModelExecutor`] 的适配器（适合宿主内联包装与测试假模型）。
pub struct FnModelExecutor {
    chat: Arc<ChatCallFn>,
    judge: Option<Arc<ChatCallFn>>,
    circuit: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
}

impl FnModelExecutor {
    /// 只指定主回复闭包；judge 默认复用该闭包，熔断原因默认 `None`。
    pub fn new<F>(chat: F) -> Self
    where
        F: Fn(CompletionRequest, CancelFlag) -> Result<CompletionResponse, SessionFailure>
            + Send
            + Sync
            + 'static,
    {
        Self {
            chat: Arc::new(chat),
            judge: None,
            circuit: None,
        }
    }

    /// 覆盖 judge 调用的闭包（例如改调 `LlmRunner::complete_judge`）。
    pub fn with_judge<J>(mut self, judge: J) -> Self
    where
        J: Fn(CompletionRequest, CancelFlag) -> Result<CompletionResponse, SessionFailure>
            + Send
            + Sync
            + 'static,
    {
        self.judge = Some(Arc::new(judge));
        self
    }

    /// 指定实时熔断原因查询闭包。
    pub fn with_circuit<C>(mut self, circuit: C) -> Self
    where
        C: Fn() -> Option<String> + Send + Sync + 'static,
    {
        self.circuit = Some(Arc::new(circuit));
        self
    }
}

impl ModelExecutor for FnModelExecutor {
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        (self.chat)(req, cancel)
    }

    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        match &self.judge {
            Some(judge) => judge(req, cancel),
            None => (self.chat)(req, cancel),
        }
    }

    fn circuit_reason(&self) -> Option<String> {
        self.circuit.as_ref().and_then(|f| f())
    }
}

impl<F> ModelExecutor for F
where
    F: Fn(CompletionRequest, CancelFlag) -> Result<CompletionResponse, SessionFailure>
        + Send
        + Sync,
{
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self(req, cancel)
    }
}

/// 把 `wxlink-assistant` 的 [`LlmRunner`] 适配成 [`ModelExecutor`]。
///
/// 使用方持有 `Arc<LlmRunner>`：模型 worker 多线程并发调用 `complete_chat`/`complete_judge`
/// 时共享同一份配额与熔断状态。配置热更新换 key/端点后，宿主可调用 `executor.0.reset_circuit()`
/// 清除旧 auth 熔断与冷却窗口。
pub struct LlmRunnerExecutor(pub Arc<LlmRunner>);

impl ModelExecutor for LlmRunnerExecutor {
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.0
            .complete_chat_ref(&req, cancel)
            .map_err(failure_from_runner)
    }

    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.0
            .complete_judge_ref(&req, cancel)
            .map_err(failure_from_runner)
    }

    fn circuit_reason(&self) -> Option<String> {
        self.0.circuit_reason()
    }

    fn runtime_metrics(&self) -> Option<LlmMetrics> {
        Some(metrics_from_runner(&self.0))
    }
}

/// 直接给 [`LlmRunner`] 实现 [`ModelExecutor`]：宿主用 `build_llm_runner` 建好 `Arc<LlmRunner>`
/// 后可直接当 `Arc<dyn ModelExecutor>` 传给 [`BotSupervisor::start`]，无需手动包一层适配器。
impl ModelExecutor for LlmRunner {
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.complete_chat_ref(&req, cancel)
            .map_err(failure_from_runner)
    }

    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        self.complete_judge_ref(&req, cancel)
            .map_err(failure_from_runner)
    }

    fn circuit_reason(&self) -> Option<String> {
        LlmRunner::circuit_reason(self)
    }

    fn runtime_metrics(&self) -> Option<LlmMetrics> {
        Some(metrics_from_runner(self))
    }
}

fn failure_from_runner(err: RunnerError) -> SessionFailure {
    let RunnerError { kind, message, .. } = err;
    SessionFailure::new(kind.code(), message)
}

fn model_circuit_reason(executor: &Arc<dyn ModelExecutor>) -> Option<String> {
    catch_unwind(AssertUnwindSafe(|| executor.circuit_reason()))
        .ok()
        .flatten()
}

// ---------------------------------------------------------------------------
// 投递端口
// ---------------------------------------------------------------------------

/// 一次候选回复投递请求（字段全部由状态机 `Effect::DeliverCandidate` 与 `session_key` 推导）。
///
/// `text` 已由状态机清洗完毕，[`ReplyPort`] 实现方**不要二次清洗**（二次 `clean_reply` 会再次
/// 截断或改写正文，导致 GUI 预览文本与真实发出文本不一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverRequest {
    /// 实际投递目标（`Effect::DeliverCandidate.target`，已考虑群重定向等规则）。
    pub target: String,
    /// 已清洗的候选正文（原样投递，不要二次清洗）。
    pub text: String,
    /// 来源代码：`exact` / `contains` / `llm` / `fallback`。
    pub source_code: String,
    /// 投递方式：Live 真发 / Draft 入待审批库 / DryRun 只记录不真发。
    pub mode: CandidateMode,
    /// 源会话 id（`session_key.conversation_id`，用于心情 judge 的作用域归属）。
    pub source_conversation: String,
    /// 实际投递目标是否为群：按 `target.ends_with("@chatroom")` 判定。
    ///
    /// 源会话是否为群可直接看 `source_conversation.ends_with("@chatroom")`；两者分开是因为
    /// 群消息可能被 `group_target` 重定向到私聊助手或另一个群，投递侧关心的是实际目标形态。
    pub is_group: bool,
    /// 关联本次投递的 job id（与回执 `SessionEvent::DeliverFinished.job_id` 一致）。
    pub job_id: u64,
    /// 源消息身份与本批触发元信息（宿主写 `Draft` 时填 `NewDraft` 来源字段与 `account_id`）。
    pub delivery_info: DeliveryInfo,
}

/// 投递执行端口：Live 由宿主走真发内核，Draft 入草稿库，DryRun 直接返回成功回执。
///
/// 契约要点：状态机为**每一笔** `DeliverCandidate` 都期待一笔对应的 `DeliverFinished` 回执来
/// 释放该会话的投递单槽。因此三种 `mode`（含 `DryRun`）都必须返回 `Result` 而不能「不发回执」：
/// - `Live` 真发成功：返回 `Ok(DeliverReceipt { seq: <真发序号>, draft_id: None })`；
/// - `Draft` 入库成功：返回 `Ok(DeliverReceipt { seq: None, draft_id: Some(<新草稿id>) })`；
/// - `DryRun`：不执行任何外部发送，直接返回 `Ok(DeliverReceipt::default())`。
///
/// 状态机收到回执时会按 `mode` 自己决定加 `sent` / `drafted` / `dry_runs`（传什么 `seq`/`draft_id`
/// 只影响记录展示），并负责 `record_bot_send` 防回声登记，宿主无需再额外调用旧的 `record_sent`。
pub trait ReplyPort: Send + Sync {
    /// 执行一次投递并返回回执（Live 成功给 `seq`，Draft 给 `draft_id`）。
    fn deliver(&self, req: DeliverRequest) -> Result<DeliverReceipt, String>;
}

impl<F> ReplyPort for F
where
    F: Fn(DeliverRequest) -> Result<DeliverReceipt, String> + Send + Sync,
{
    fn deliver(&self, req: DeliverRequest) -> Result<DeliverReceipt, String> {
        self(req)
    }
}

/// 通过 channel 发给宿主主线程执行的一笔投递任务。
///
/// 宿主主线程收到后按 `request.mode` 执行（Live 真发 / Draft 入库 / DryRun 直接给 `Ok(default())`），
/// 再调 `let _ = job.reply.send(...);` 回传结果（通道容量为 1，`send` 不会阻塞主线程）。
#[derive(Debug)]
pub struct ReplyJob {
    /// 投递参数。
    pub request: DeliverRequest,
    /// 回执发送端（宿主执行完后回传一次 `Ok(DeliverReceipt)` 或 `Err(中文原因)`）。
    pub reply: SyncSender<Result<DeliverReceipt, String>>,
}

/// 默认 channel 型 [`ReplyPort`]：把请求转发给宿主主线程并限时等待回执。
///
/// 为什么必须在 worker 里限时等而不是永久 `recv`：若宿主主循环已退出或卡死，
/// 永久等待会让投递 worker 永远不返回回执，状态机也就永远释放不了该投递任务。
struct ChannelReplyPort {
    tx: mpsc::Sender<ReplyJob>,
    timeout: Duration,
}

impl ReplyPort for ChannelReplyPort {
    fn deliver(&self, req: DeliverRequest) -> Result<DeliverReceipt, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(ReplyJob {
                request: req,
                reply: reply_tx,
            })
            .map_err(|_| "宿主投递通道已关闭（主循环可能已退出），本次未投递".to_string())?;
        match reply_rx.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err("等待宿主投递超时".to_string()),
            Err(RecvTimeoutError::Disconnected) => {
                Err("宿主投递回执通道意外断开，投递结果未知".to_string())
            }
        }
    }
}

/// 创建发往宿主主循环的 channel 投递端口（默认 60 秒回执超时）。
///
/// engine 宿主用法：主循环收到 [`ReplyJob`] 后按 `job.request.mode` 处理（Live 调 `execute_send`，
/// Draft 写草稿库，DryRun 直接给 `Ok(DeliverReceipt::default())`），最后务必
/// `let _ = job.reply.send(result);` 回执，切勿在 DryRun 分支只 continue 不回执（会卡住该会话投递槽）。
pub fn channel_reply_port(tx: mpsc::Sender<ReplyJob>) -> Arc<dyn ReplyPort> {
    channel_reply_port_with_timeout(tx, DEFAULT_REPLY_PORT_TIMEOUT)
}

/// 同 [`channel_reply_port`]，但允许自定义等待宿主回执的超时（测试或特殊短超时宿主用）。
pub fn channel_reply_port_with_timeout(
    tx: mpsc::Sender<ReplyJob>,
    timeout: Duration,
) -> Arc<dyn ReplyPort> {
    Arc::new(ChannelReplyPort { tx, timeout })
}

// ---------------------------------------------------------------------------
// 心情账本命令、人工批准回复与快照
// ---------------------------------------------------------------------------

/// `bot_mood` 的全部手动维护动作（统一经监督线程串行访问 `MoodStore`，避免与 judge 并发写冲突）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoodCommand {
    /// 列出全部条目。
    List,
    /// 查询单个 `target`（不存在返回默认视图，不插入内存也不写盘）。
    Get(String),
    /// 设置专属昵称（`target`, `nickname`；空昵称表示清除）。
    SetNickname(String, String),
    /// 设置基础心情值（`target`, `mood`，内部夹取 15..=100）。
    SetMood(String, i32),
    /// 追加长期记忆（`target`, `fact`，至少 4 字）。
    AddFact(String, String),
    /// 按下标删除长期记忆（`target`, `index`）。
    RemoveFact(String, usize),
    /// 清空指定 `target` 的心情与记忆并递增重置保护代数。
    Reset(String),
}

/// [`MoodCommand`] 的返回结果。
#[derive(Debug, Clone, PartialEq)]
pub enum MoodResponse {
    /// `List` 的条目列表。
    List(Vec<MoodEntryView>),
    /// 单条视图（`Get` 与所有写操作成功时均返回最新单条视图）。
    One(MoodEntryView),
}

/// 草稿经人工批准并已真实发送成功后，宿主转发给状态机的上下文信息（用于后台心情 judge）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedReplyInfo {
    /// 本机账号 wxid。
    pub account_id: String,
    /// 源会话 id（私聊对方 wxid 或群 id）。
    pub source_conversation: String,
    /// 源会话是否群聊。
    pub is_group: bool,
    /// 对方发言人展示名。
    pub speaker_label: String,
    /// 本轮对方发言列表。
    pub user_texts: Vec<String>,
    /// 人工批准后实际发出的最终文本。
    pub sent_text: String,
}

/// 监督线程发布的只读状态快照（外部直接读缓存副本，不排队等监督线程）。
#[derive(Debug, Clone, Default)]
pub struct SupervisorSnapshot {
    /// 当前是否运行自动回复（`bot_set(false)` 只改它为 false，监督器本身仍常驻）。
    pub running: bool,
    /// 当前是否真发模式（false 为 dry-run）。
    pub live: bool,
    /// 当前配置是否启用模型。
    pub llm_enabled: bool,
    /// 累计统计（跨 bot 停启保留）。
    pub stats: SessionStats,
    /// 最近一次进入模型组装的上下文预算统计。
    pub last_context: Option<ContextPlanStats>,
    /// 当前手动静音的发送目标列表。
    pub muted_targets: Vec<String>,
    /// 当前处于人工介入接管退避中的 `(目标, 剩余秒数)` 列表。
    pub takeovers: Vec<(String, u64)>,
    /// 已 spawn 且尚未收到完成回执的物理模型 worker 数（上限 [`MAX_CONCURRENT_LLM`]）。
    pub active_llm_jobs: usize,
    /// 已 spawn 且尚未收到完成回执的投递 worker 数。
    pub active_deliveries: usize,
    /// 最近一次刷新快照时读到的模型熔断原因。
    pub llm_circuit_reason: Option<String>,
    /// 最近 50 条终态决策（按发生先后升序）。
    pub recent_decisions: Vec<SessionDecision>,
}

// ---------------------------------------------------------------------------
// 监督线程内部实现
// ---------------------------------------------------------------------------

enum SupervisorCmd {
    // Box 消除 large_enum_variant：SessionEvent 含 CompletionRequest/BotConfig 约 480 字节，
    // 而 Mood 的 oneshot 分支只有几十字节；装箱后 channel 里每条命令体积小而统一。
    Event(Box<SessionEvent>),
    SetRunning {
        running: bool,
        live: Option<bool>,
        ack: SyncSender<()>,
    },
    SetMuted {
        target: String,
        muted: bool,
        ack: SyncSender<bool>,
    },
    ClearTakeover {
        target: String,
        ack: SyncSender<bool>,
    },
    Mood {
        cmd: MoodCommand,
        ack: SyncSender<Result<MoodResponse, String>>,
    },
    ApprovedReply(ApprovedReplyInfo),
    Stop {
        timeout: Duration,
        ack: SyncSender<()>,
    },
}

struct PendingLlm {
    job_id: u64,
    purpose: LlmPurpose,
    request: CompletionRequest,
    cancel: CancelFlag,
}

/// 只在监督线程内访问的执行器核心（刻意不加 `Sync` 要求，编译期杜绝跨线程乱碰 `SessionManager`）。
struct SupervisorCore {
    manager: SessionManager,
    model_executor: Arc<dyn ModelExecutor>,
    reply_port: Arc<dyn ReplyPort>,
    on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync>,
    worker_tx: mpsc::Sender<SupervisorCmd>,
    snapshot: Arc<Mutex<SupervisorSnapshot>>,
    stopping: bool,
    /// 尚未 spawn 的排队模型任务（不占物理并发槽位）。
    pending_llm: VecDeque<PendingLlm>,
    /// 所有未完成（含排队与在跑）模型任务的取消令牌注册表。
    in_flight_cancels: HashMap<u64, CancelFlag>,
    /// 已 spawn 且尚未收到 `LlmFinished` 回执的物理 worker `job_id` 集合（`len()` 即已占槽位数）。
    active_llm_jobs: HashSet<u64>,
    in_flight_deliveries: HashSet<u64>,
    recent_decisions: VecDeque<SessionDecision>,
    /// recent_decisions 变更后置 true，避免纯 Tick 每 50ms 深克隆最多 50 条含正文的决策。
    decisions_dirty: bool,
    session_overrides_path: Option<std::path::PathBuf>,
    overrides_revision_seen: u64,
}

impl SupervisorCore {
    /// 喂一个事件给状态机并执行其副作用。完成回执的槽位清理在进入状态机之前完成，
    /// 这样即使状态机因回执又立刻产出新 `CallLlm`，也能马上复用刚空出的槽位。
    fn handle_event(&mut self, ev: SessionEvent) {
        match &ev {
            SessionEvent::LlmFinished { job_id, .. } => {
                self.active_llm_jobs.remove(job_id);
                self.in_flight_cancels.remove(job_id);
            }
            SessionEvent::DeliverFinished { job_id, .. } => {
                self.in_flight_deliveries.remove(job_id);
            }
            _ if self.stopping => {
                // 停机阶段只处理完成回执（让投递结果落账），其余外部输入一律丢弃。
                return;
            }
            _ => {}
        }
        let effects = self.manager.handle_event(ev);
        self.run_effects(effects);
        self.persist_overrides_if_dirty();
    }

    /// 仅在 `overrides_revision` 变化时原子落盘；写失败不推进已存 revision，下轮事件自动重试。
    fn persist_overrides_if_dirty(&mut self) {
        let rev = self.manager.overrides_revision();
        if rev == self.overrides_revision_seen {
            return;
        }
        let Some(path) = self.session_overrides_path.as_ref() else {
            self.overrides_revision_seen = rev;
            return;
        };
        let entries = self.manager.export_session_overrides();
        match wxlink_assistant::session_overrides::save_session_overrides(path, &entries) {
            Ok(()) => self.overrides_revision_seen = rev,
            Err(e) => tracing::warn!(path = %path.display(), "保存会话斜杠覆盖失败: {e}"),
        }
    }

    /// 顺序执行一批 `Effect`，并兜底处理「线程 spawn 失败」这类需要当场回喂状态机的内部事件。
    ///
    /// 用显式队列迭代而不是递归调用 `handle_event`：即使系统句柄耗尽导致连续 spawn 失败，
    /// 也不会因为无限递归爆栈，所有任务最终都会收到确定的失败回执而不会在状态机里悬挂。
    fn run_effects(&mut self, initial: Vec<Effect>) {
        let mut effects: VecDeque<Effect> = initial.into();
        let mut followups: VecDeque<SessionEvent> = VecDeque::new();
        loop {
            while let Some(effect) = effects.pop_front() {
                self.apply_effect(effect, &mut followups);
            }
            self.pump_llm(&mut followups);
            match followups.pop_front() {
                Some(ev) => effects.extend(self.manager.handle_event(ev)),
                None => break,
            }
        }
    }

    fn apply_effect(&mut self, effect: Effect, followups: &mut VecDeque<SessionEvent>) {
        match effect {
            Effect::CallLlm {
                job_id,
                purpose,
                request,
                ..
            } => {
                if self.stopping {
                    // 停机阶段不再产生新物理模型请求（例如投递落账后想补的 judge 也直接跳过）。
                    return;
                }
                if self.active_llm_jobs.contains(&job_id)
                    || self.in_flight_cancels.contains_key(&job_id)
                {
                    tracing::warn!(job_id, "忽略重复 job_id 的 CallLlm 指令");
                    return;
                }
                let cancel = CancelFlag::new();
                self.in_flight_cancels.insert(job_id, cancel.clone());
                self.pending_llm.push_back(PendingLlm {
                    job_id,
                    purpose,
                    request,
                    cancel,
                });
                self.pump_llm(followups);
            }
            Effect::CancelLlm { job_id } => {
                if let Some(flag) = self.in_flight_cancels.get(&job_id) {
                    flag.cancel();
                }
                // 仍在排队的任务直接从队列剔除，永远不会被 spawn。
                self.pending_llm.retain(|t| t.job_id != job_id);
                // 关键区分 pending 与 active：
                // 已 spawn 在跑的任务（在 active_llm_jobs 里）绝不能在取消时立刻从 active_llm_jobs 删除！
                // 否则它的物理 HTTPS 线程其实还没退出，监督器却以为槽位空了又补进新任务，造成并发超卖。
                // 槽位只在收到该 job_id 的 LlmFinished 回执（见 handle_event）时才真正释放。
                if !self.active_llm_jobs.contains(&job_id) {
                    self.in_flight_cancels.remove(&job_id);
                }
            }
            Effect::DeliverCandidate {
                session_key,
                job_id,
                target,
                text,
                source_code,
                mode,
                ..
            } => {
                if self.stopping {
                    // 停机后绝不发起新的物理投递。
                    return;
                }
                if !self.in_flight_deliveries.insert(job_id) {
                    tracing::warn!(job_id, "忽略重复 job_id 的 DeliverCandidate 指令");
                    return;
                }
                let is_group = target.ends_with("@chatroom");
                let delivery_info =
                    self.manager
                        .delivery_info_for(job_id)
                        .unwrap_or_else(|| DeliveryInfo {
                            account_id: session_key.account_id.clone(),
                            source_conversation: session_key.conversation_id.clone(),
                            ..DeliveryInfo::default()
                        });
                let req = DeliverRequest {
                    target,
                    text,
                    source_code,
                    mode,
                    source_conversation: session_key.conversation_id,
                    is_group,
                    job_id,
                    delivery_info,
                };
                let port = Arc::clone(&self.reply_port);
                let tx = self.worker_tx.clone();
                let spawn_result = thread::Builder::new()
                    .name(format!("wxlink-deliver-{job_id}"))
                    .spawn(move || {
                        // 宿主投递实现若 panic，必须转成 Err 回执送回状态机，
                        // 否则状态机的 active_delivery 永远不释放，后续回复全被堵死。
                        let result = catch_unwind(AssertUnwindSafe(|| port.deliver(req)))
                            .unwrap_or_else(|_| {
                                Err("投递执行异常：宿主 ReplyPort 发生 panic".to_string())
                            });
                        let ev = SessionEvent::DeliverFinished {
                            job_id,
                            result,
                            now: Instant::now(),
                            now_unix: unix_now_secs(),
                        };
                        let _ = tx.send(SupervisorCmd::Event(Box::new(ev)));
                    });
                if let Err(e) = spawn_result {
                    self.in_flight_deliveries.remove(&job_id);
                    followups.push_back(SessionEvent::DeliverFinished {
                        job_id,
                        result: Err(format!("无法创建投递工作线程：{e}")),
                        now: Instant::now(),
                        now_unix: unix_now_secs(),
                    });
                }
            }
            Effect::EmitDecision(d) => {
                if self.recent_decisions.len() >= RECENT_DECISIONS_CAP {
                    self.recent_decisions.pop_front();
                }
                self.recent_decisions.push_back(d.clone());
                self.decisions_dirty = true;
                // 宿主回调若 panic（例如 GUI/engine 回调闭包内部出错），绝不能杀掉监督线程。
                if catch_unwind(AssertUnwindSafe(|| (self.on_decision)(d))).is_err() {
                    tracing::warn!("on_decision 回调发生 panic，已捕获并继续运行");
                }
            }
        }
    }

    /// 把排队任务补进空闲模型槽位（信号量有界 + 排队取消剔除）。
    fn pump_llm(&mut self, followups: &mut VecDeque<SessionEvent>) {
        if self.stopping {
            return;
        }
        while self.active_llm_jobs.len() < MAX_CONCURRENT_LLM {
            let Some(task) = self.pending_llm.pop_front() else {
                break;
            };
            if task.cancel.is_cancelled() {
                // 排队期间已被作废的任务直接丢弃，不占槽位也不 spawn 线程。
                self.in_flight_cancels.remove(&task.job_id);
                continue;
            }
            let PendingLlm {
                job_id,
                purpose,
                request,
                cancel,
            } = task;
            self.active_llm_jobs.insert(job_id);
            let executor = Arc::clone(&self.model_executor);
            let tx = self.worker_tx.clone();
            let spawn_result = thread::Builder::new()
                .name(format!("wxlink-llm-{job_id}"))
                .spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| match purpose {
                        LlmPurpose::Reply => executor.execute_chat(request, cancel),
                        LlmPurpose::MoodJudge { .. } => executor.execute_judge(request, cancel),
                    }))
                    .unwrap_or_else(|_| {
                        Err(SessionFailure::new(
                            "network",
                            "模型执行器内部发生 panic，已按失败回收任务",
                        ))
                    });
                    // 监督线程若已退出，send 返回 Err 属正常，忽略后 worker 自行结束，不占任何宿主状态。
                    let ev = SessionEvent::LlmFinished {
                        job_id,
                        result,
                        now: Instant::now(),
                        now_unix: unix_now_secs(),
                    };
                    let _ = tx.send(SupervisorCmd::Event(Box::new(ev)));
                });
            if let Err(e) = spawn_result {
                // spawn 失败立即回收槽位并补一条失败回执给状态机，防止状态机悬挂在等模型结果。
                self.active_llm_jobs.remove(&job_id);
                self.in_flight_cancels.remove(&job_id);
                followups.push_back(SessionEvent::LlmFinished {
                    job_id,
                    result: Err(SessionFailure::new(
                        "network",
                        format!("无法创建模型工作线程：{e}"),
                    )),
                    now: Instant::now(),
                    now_unix: unix_now_secs(),
                });
            }
        }
    }

    /// 严格无死锁停机：先停状态机并取消全部模型任务，再有界等在飞投递落账，最后交还主循环退出。
    ///
    /// 绝不在这里 `join` 模型 worker：卡死在对端无响应 HTTPS 读上的线程可能几分钟都不醒，
    /// 它们都是 detached worker，监督线程退出后它们跑完往已关闭的 channel 发消息会静默失败退出。
    fn stop_and_drain(&mut self, cmd_rx: &mpsc::Receiver<SupervisorCmd>, timeout: Duration) {
        self.stopping = true;
        let effects = self.manager.handle_event(SessionEvent::SetRunning {
            running: false,
            live: None,
        });
        self.run_effects(effects);

        for flag in self.in_flight_cancels.values() {
            flag.cancel();
        }
        self.in_flight_cancels.clear();
        self.pending_llm.clear();

        // 有界等待已在飞的物理投递结果落账（最多 min(timeout, 2s)）。
        let budget = timeout.min(Duration::from_secs(2));
        let start = Instant::now();
        while !self.in_flight_deliveries.is_empty() {
            let Some(rem) = budget.checked_sub(start.elapsed()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            match cmd_rx.recv_timeout(rem) {
                Ok(SupervisorCmd::Event(ev)) => self.handle_event(*ev),
                Ok(SupervisorCmd::Mood { ack, .. }) => {
                    let _ = ack.send(Err("bot 监督器正在停止，请稍后重试心情账本操作".to_string()));
                }
                Ok(_) => {
                    // 其余带 ack 的控制命令随 cmd 丢弃后 SyncSender 立即断开，
                    // 调用方 recv_timeout 马上收到 Disconnected 返回中文 Err，不会干等 5 秒。
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn refresh_snapshot(&mut self) {
        // 先在锁外取好各字段，只在最后赋值的一瞬间持锁，绝不跨 manager 调用或回调持锁。
        // 逐字段原地赋值而不是整体新建快照，避免无关字段随之整份重建。
        let running = self.manager.is_running();
        let live = self.manager.live();
        let llm_enabled = self.manager.llm_enabled();
        let stats = self.manager.stats();
        let last_context = self.manager.last_context();
        let muted_targets = self.manager.muted_targets();
        let takeovers = self.manager.takeovers(Instant::now());
        let active_llm_jobs = self.active_llm_jobs.len();
        let active_deliveries = self.in_flight_deliveries.len();
        let llm_circuit_reason = model_circuit_reason(&self.model_executor);
        let mut guard = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        guard.running = running;
        guard.live = live;
        guard.llm_enabled = llm_enabled;
        guard.stats = stats;
        guard.last_context = last_context;
        guard.muted_targets = muted_targets;
        guard.takeovers = takeovers;
        guard.active_llm_jobs = active_llm_jobs;
        guard.active_deliveries = active_deliveries;
        guard.llm_circuit_reason = llm_circuit_reason;
        // 决策含完整回复正文，纯 Tick/心跳刷新不重建 recent_decisions；仅新入决策时同步一次。
        if self.decisions_dirty {
            guard.recent_decisions.clear();
            guard
                .recent_decisions
                .extend(self.recent_decisions.iter().cloned());
            self.decisions_dirty = false;
        }
    }
}

fn run_mood_command(
    manager: &mut SessionManager,
    cmd: MoodCommand,
) -> Result<MoodResponse, String> {
    match cmd {
        MoodCommand::List => Ok(MoodResponse::List(manager.mood_store().list())),
        MoodCommand::Get(target) => Ok(MoodResponse::One(manager.mood_store().get(&target))),
        MoodCommand::SetNickname(target, nick) => manager
            .mood_store_mut()
            .set_nickname(&target, &nick)
            .map(MoodResponse::One),
        MoodCommand::SetMood(target, mood) => manager
            .mood_store_mut()
            .set_mood(&target, mood)
            .map(MoodResponse::One),
        MoodCommand::AddFact(target, fact) => manager
            .mood_store_mut()
            .add_fact(&target, &fact)
            .map(MoodResponse::One),
        MoodCommand::RemoveFact(target, index) => manager
            .mood_store_mut()
            .remove_fact(&target, index)
            .map(MoodResponse::One),
        MoodCommand::Reset(target) => manager
            .mood_store_mut()
            .reset(&target)
            .map(MoodResponse::One),
    }
}

/// 处理非 Stop 命令；若收到 Stop 则把停机参数交回主循环（避免在批量 try_recv 中嵌套停机）。
fn dispatch_cmd(
    core: &mut SupervisorCore,
    cmd: SupervisorCmd,
) -> Option<(Duration, SyncSender<()>)> {
    match cmd {
        SupervisorCmd::Event(ev) => core.handle_event(*ev),
        SupervisorCmd::SetRunning { running, live, ack } => {
            if !core.stopping {
                core.handle_event(SessionEvent::SetRunning { running, live });
                core.refresh_snapshot();
                let _ = ack.send(());
            }
        }
        SupervisorCmd::SetMuted { target, muted, ack } => {
            if !core.stopping {
                let muted_now = core.manager.set_muted(&target, muted);
                core.refresh_snapshot();
                let _ = ack.send(muted_now);
            }
        }
        SupervisorCmd::ClearTakeover { target, ack } => {
            if !core.stopping {
                let cleared = core.manager.clear_takeover(&target);
                core.refresh_snapshot();
                let _ = ack.send(cleared);
            }
        }
        SupervisorCmd::Mood { cmd, ack } => {
            if !core.stopping {
                let res = run_mood_command(&mut core.manager, cmd);
                core.refresh_snapshot();
                let _ = ack.send(res);
            }
        }
        SupervisorCmd::ApprovedReply(info) => {
            if !core.stopping {
                let effects = core.manager.note_approved_reply_sent(
                    &info.account_id,
                    &info.source_conversation,
                    info.is_group,
                    &info.speaker_label,
                    info.user_texts,
                    &info.sent_text,
                    Instant::now(),
                    unix_now_secs(),
                );
                core.run_effects(effects);
            }
        }
        SupervisorCmd::Stop { timeout, ack } => return Some((timeout, ack)),
    }
    None
}

struct SupervisorBootstrap {
    manager: SessionManager,
    model_executor: Arc<dyn ModelExecutor>,
    reply_port: Arc<dyn ReplyPort>,
    on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync>,
    cmd_rx: mpsc::Receiver<SupervisorCmd>,
    worker_tx: mpsc::Sender<SupervisorCmd>,
    snapshot: Arc<Mutex<SupervisorSnapshot>>,
    stopped: Arc<AtomicBool>,
    session_overrides_path: Option<std::path::PathBuf>,
}

fn supervisor_main(boot: SupervisorBootstrap) {
    let SupervisorBootstrap {
        manager,
        model_executor,
        reply_port,
        on_decision,
        cmd_rx,
        worker_tx,
        snapshot,
        stopped,
        session_overrides_path,
    } = boot;
    let overrides_revision_seen = manager.overrides_revision();

    let mut core = SupervisorCore {
        manager,
        model_executor,
        reply_port,
        on_decision,
        worker_tx,
        snapshot,
        stopping: false,
        pending_llm: VecDeque::new(),
        in_flight_cancels: HashMap::new(),
        active_llm_jobs: HashSet::new(),
        in_flight_deliveries: HashSet::new(),
        recent_decisions: VecDeque::new(),
        decisions_dirty: false,
        session_overrides_path,
        overrides_revision_seen,
    };
    core.refresh_snapshot();

    loop {
        let first = match cmd_rx.recv_timeout(Duration::from_millis(TICK_INTERVAL_MS)) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => {
                // 外部无需手动周期 tick：监督线程自己按 TICK_INTERVAL_MS 驱动连发窗口超时。
                core.handle_event(SessionEvent::Tick {
                    now: Instant::now(),
                    now_unix: unix_now_secs(),
                });
                core.refresh_snapshot();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };

        let mut stop_req = first.and_then(|cmd| dispatch_cmd(&mut core, cmd));
        if stop_req.is_none() {
            // 把当前已积压在 channel 里的命令顺次排空（最多一批 255 条），减少重复唤醒与锁竞争；
            // 留有上限保证突发消息洪水下周期 Tick 与 Stop 仍能及时得到处理。
            for _ in 0..255 {
                match cmd_rx.try_recv() {
                    Ok(next) => {
                        stop_req = dispatch_cmd(&mut core, next);
                        if stop_req.is_some() {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }

        if let Some((timeout, ack)) = stop_req {
            core.stop_and_drain(&cmd_rx, timeout);
            core.refresh_snapshot();
            let _ = ack.send(());
            break;
        }
        core.refresh_snapshot();
    }

    // 监督线程退出（含异常断开兜底退出）后立刻标记 stopped，外部句柄后续 post/incoming 立即报错，
    // 而不是把消息堆进再无消费者的 channel。
    stopped.store(true, Ordering::SeqCst);
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn roundtrip<T>(
    cmd_tx: &mpsc::Sender<SupervisorCmd>,
    stopped: &AtomicBool,
    build: impl FnOnce(SyncSender<T>) -> SupervisorCmd,
) -> Result<T, String> {
    if stopped.load(Ordering::SeqCst) {
        return Err("bot 监督器已停止，请重新启动后再操作".to_string());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    cmd_tx
        .send(build(tx))
        .map_err(|_| "bot 监督线程已退出，控制命令未送达".to_string())?;
    rx.recv_timeout(CONTROL_ACK_TIMEOUT).map_err(|e| match e {
        RecvTimeoutError::Timeout => "等待 bot 监督线程确认超时（5 秒）".to_string(),
        RecvTimeoutError::Disconnected => "bot 监督线程未确认命令（已退出或正在停机）".to_string(),
    })
}

// ---------------------------------------------------------------------------
// 公开句柄与监督器所有权
// ---------------------------------------------------------------------------

/// 可 `Clone`、可跨线程分发的 `BotSupervisor` 控制句柄。
///
/// 供 engine 协议处理线程、MCP 查询、独立 bot 主循环共同持有。所有方法要么是非阻塞 channel
/// 投递，要么是带 5 秒超时的 oneshot 确认，绝不永久阻塞调用方；[`Self::snapshot`] 只读内存缓存，
/// 即使模型 worker 全部卡死也能毫秒级返回。
#[derive(Clone)]
pub struct BotSupervisorHandle {
    cmd_tx: mpsc::Sender<SupervisorCmd>,
    snapshot: Arc<Mutex<SupervisorSnapshot>>,
    model_executor: Arc<dyn ModelExecutor>,
    stopped: Arc<AtomicBool>,
}

impl fmt::Debug for BotSupervisorHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BotSupervisorHandle")
            .field("stopped", &self.stopped.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl BotSupervisorHandle {
    /// 非阻塞投递任意状态机事件（`Incoming` / `Tick` / `ConfigUpdated` / 确定性 `SetRunning` 等）。
    ///
    /// 若监督器已进入停机或线程已退出，立即返回 `Err`。
    pub fn post_event(&self, ev: SessionEvent) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("bot 监督器已停止，不再接收新事件".to_string());
        }
        self.cmd_tx
            .send(SupervisorCmd::Event(Box::new(ev)))
            .map_err(|_| "bot 监督线程已退出，事件未送达".to_string())
    }

    /// 便捷投递一条入站消息（自动填当前 `Instant::now()` 与 unix 秒时间戳）。
    pub fn incoming(&self, item: InboundItem) -> Result<(), String> {
        self.post_event(SessionEvent::Incoming {
            item,
            now: Instant::now(),
            now_unix: unix_now_secs(),
        })
    }

    /// 非阻塞热更新配置（发送 `SessionEvent::ConfigUpdated`，具体重载由状态机处理）。
    pub fn config_updated(&self, cfg: BotConfig) -> Result<(), String> {
        self.post_event(SessionEvent::ConfigUpdated { config: cfg })
    }

    /// 同步切换运行开关与可选的 live 模式，等待监督线程执行完取消副作用并刷新快照后返回。
    ///
    /// 返回 `Ok(())` 时，状态机的旧批次/旧任务取消效果已经全部发出执行，`snapshot().running`
    /// 也已是新值；5 秒内未确认或监督器已停止返回 `Err(中文原因)`。
    /// 注意：这里只把 `running` 设为 false，**不销毁监督器**，因此停机期间 `mood_command`、
    /// `set_muted` 与后续重新 `set_running(true, ...)` 都照常可用。
    pub fn set_running(&self, running: bool, live: Option<bool>) -> Result<(), String> {
        roundtrip(&self.cmd_tx, &self.stopped, |ack| {
            SupervisorCmd::SetRunning { running, live, ack }
        })
    }

    /// 只读 `running` 标志（零堆分配，不拷贝 `recent_decisions`）。
    pub fn is_running(&self) -> bool {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running
    }

    /// 在快照缓存锁内借用 `&SupervisorSnapshot` 执行 `f`，`f` 返回后立即放锁。
    ///
    /// 供只读少数字段的调用方避免 [`Self::snapshot`] 的整份深拷贝；闭包应保持简短，
    /// 且**不要**在闭包内回调本句柄的快照/状态方法（同一把非可重入锁会自死锁）。
    pub fn with_snapshot<R>(&self, f: impl FnOnce(&SupervisorSnapshot) -> R) -> R {
        let guard = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// 读取最新状态快照（只读缓存锁，不排队等监督线程）。
    ///
    /// 只需要 `running` 或少量字段时请优先用 [`Self::is_running`] / [`Self::with_snapshot`]，
    /// 避免连最多 50 条 `recent_decisions` 一起深拷贝。
    pub fn snapshot(&self) -> SupervisorSnapshot {
        self.with_snapshot(|s| s.clone())
    }

    /// 实时查询模型执行器的熔断原因（直接调 `ModelExecutor::circuit_reason`，绕过快照缓存）。
    pub fn llm_circuit_reason(&self) -> Option<String> {
        model_circuit_reason(&self.model_executor)
    }

    /// 实时查询模型运行指标（token/缓存命中/延迟/故障切换次数），不依赖监督线程快照刷新。
    pub fn llm_metrics(&self) -> Option<LlmMetrics> {
        self.model_executor.runtime_metrics()
    }

    /// 设置或解除某个发送目标的手动静音。返回设置后是否处于静音（`true` = 静音中）。
    pub fn set_muted(&self, target: &str, muted: bool) -> Result<bool, String> {
        roundtrip(&self.cmd_tx, &self.stopped, |ack| SupervisorCmd::SetMuted {
            target: target.to_string(),
            muted,
            ack,
        })
    }

    /// 清除某个目标的「人工介入退避」。返回是否原本存在并移除了退避状态。
    pub fn clear_takeover(&self, target: &str) -> Result<bool, String> {
        roundtrip(&self.cmd_tx, &self.stopped, |ack| {
            SupervisorCmd::ClearTakeover {
                target: target.to_string(),
                ack,
            }
        })
    }

    /// 在监督线程内串行执行 `bot_mood` 心情/记忆维护动作并落盘（与后台 judge 不并发踩文件）。
    pub fn mood_command(&self, req: MoodCommand) -> Result<MoodResponse, String> {
        roundtrip(&self.cmd_tx, &self.stopped, |ack| SupervisorCmd::Mood {
            cmd: req,
            ack,
        })
        .and_then(|inner| inner)
    }

    /// 非阻塞转发「草稿经人工批准并已真发成功」，由监督线程触发后台心情 judge `CallLlm`。
    pub fn note_approved_reply_sent(&self, info: ApprovedReplyInfo) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("bot 监督器已停止，无法记录人工批准回复".to_string());
        }
        self.cmd_tx
            .send(SupervisorCmd::ApprovedReply(info))
            .map_err(|_| "bot 监督线程已退出，批准回复记录未送达".to_string())
    }
}

/// 跨宿主统一的 bot 监督器本体（持有监督线程 `JoinHandle`，本身不 `Clone`）。
///
/// 生命周期建议：宿主进程启动时创建一次并常驻；`bot_set(false)` 只调
/// `handle().set_running(false, None)`，不要销毁 `BotSupervisor`——这样停止自动回复期间
/// `bot_mood`、静音、接管查询与状态快照仍然全部可用，与 v2「状态与 running 解耦」一致。
pub struct BotSupervisor {
    handle: BotSupervisorHandle,
    join_handle: Option<JoinHandle<()>>,
    stop_sent: bool,
    finished: Arc<AtomicBool>,
}

impl BotSupervisor {
    /// 启动 `wxlink-bot-supervisor` 监督线程并立即返回（不阻塞等待任何模型调用）。
    ///
    /// - `config` / `history` / `mood_store` / `initial_running` / `initial_live` 原样交给
    ///   [`SessionManager::new`]；
    /// - `model_executor` 执行所有 `CallLlm`（`Reply` 走 `execute_chat`，`MoodJudge` 走 `execute_judge`）；
    /// - `reply_port` 执行所有 `DeliverCandidate`（在独立投递 worker 中调用并 `catch_unwind`）；
    /// - `on_decision` 在每条 `EmitDecision` 时同步回调（调用方若在回调里做耗时 IO，请自行转发到
    ///   自己的发送队列，避免拖住监督线程）。
    ///
    /// 线程创建失败返回 `Err`；返回 `Ok` 时初始快照已与 `SessionManager` 初始状态对齐。
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        config: BotConfig,
        history: Arc<dyn HistorySource>,
        mood_store: MoodStore,
        model_executor: Arc<dyn ModelExecutor>,
        reply_port: Arc<dyn ReplyPort>,
        on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync>,
        initial_running: bool,
        initial_live: bool,
    ) -> Result<BotSupervisor, String> {
        Self::start_with_overrides(
            config,
            history,
            mood_store,
            model_executor,
            reply_port,
            on_decision,
            initial_running,
            initial_live,
            None,
        )
    }

    /// 带会话斜杠覆盖持久化的启动入口：启动时从 `session_overrides_path` 恢复，运行中变更原子落盘。
    /// `session_overrides_path = None` 时纯内存运行（默认单测走这条，绝不碰真实用户文件）。
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_overrides(
        config: BotConfig,
        history: Arc<dyn HistorySource>,
        mood_store: MoodStore,
        model_executor: Arc<dyn ModelExecutor>,
        reply_port: Arc<dyn ReplyPort>,
        on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync>,
        initial_running: bool,
        initial_live: bool,
        session_overrides_path: Option<std::path::PathBuf>,
    ) -> Result<BotSupervisor, String> {
        let mut manager =
            SessionManager::new(config, history, mood_store, initial_running, initial_live);
        if let Some(p) = session_overrides_path.as_ref() {
            let loaded = wxlink_assistant::session_overrides::load_session_overrides(p);
            if !loaded.is_empty() {
                manager.restore_session_overrides(&loaded);
            }
        }
        let initial_snapshot = SupervisorSnapshot {
            running: manager.is_running(),
            live: manager.live(),
            llm_enabled: manager.llm_enabled(),
            stats: manager.stats(),
            last_context: manager.last_context(),
            muted_targets: manager.muted_targets(),
            takeovers: manager.takeovers(Instant::now()),
            active_llm_jobs: 0,
            active_deliveries: 0,
            llm_circuit_reason: model_circuit_reason(&model_executor),
            recent_decisions: Vec::new(),
        };

        // 外部控制命令与 worker 完成回执共用同一条无界 mpsc channel：监督线程是唯一接收者，
        // 所有 SessionManager 调用与 Effect 调度严格在监督线程内顺序汇合，且 send 端永不阻塞。
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let worker_tx = mpsc::Sender::clone(&cmd_tx);

        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let stopped = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));

        let boot = SupervisorBootstrap {
            manager,
            model_executor: Arc::clone(&model_executor),
            reply_port,
            on_decision,
            cmd_rx,
            worker_tx,
            snapshot: Arc::clone(&snapshot),
            stopped: Arc::clone(&stopped),
            session_overrides_path,
        };
        let join = thread::Builder::new()
            .name("wxlink-bot-supervisor".to_string())
            .spawn(move || supervisor_main(boot))
            .map_err(|e| format!("无法创建 bot 监督线程 wxlink-bot-supervisor：{e}"))?;

        Ok(Self {
            handle: BotSupervisorHandle {
                cmd_tx,
                snapshot,
                model_executor,
                stopped,
            },
            join_handle: Some(join),
            stop_sent: false,
            finished,
        })
    }

    /// 获取可克隆、可跨线程分发的控制句柄。
    pub fn handle(&self) -> BotSupervisorHandle {
        self.handle.clone()
    }

    /// 直接读取当前快照（等价于 `self.handle().snapshot()`）。
    pub fn snapshot(&self) -> SupervisorSnapshot {
        self.handle.snapshot()
    }

    /// 有界优雅停机，返回是否超时前干净退出。
    ///
    /// 停机顺序（幂等，重复调用安全）：
    /// 1. 标记外部句柄停止接收新事件，发送 `Stop` 给监督线程；
    /// 2. 监督线程内先 `SetRunning(false)` 并 `cancel()` 全部剩余 `CancelFlag`、清空排队模型任务，
    ///    再有界（最多 `min(timeout, 2s)`）等待在飞投递回执落账，最后刷新快照、回 ack 并退出线程；
    /// 3. 外层在 `timeout` 剩余预算内通过辅助 join 线程等待 `JoinHandle`（标准库无 `join_timeout`，
    ///    这样写保证即使极端异常下监督线程未能退出，调用方也绝不会被永久卡死），超时未退出返回 `false`
    ///    并 detach 线程句柄（模型 worker 本就 detached，绝不阻塞宿主进程退出）。
    pub fn shutdown(&mut self, timeout: Duration) -> bool {
        if self.finished.load(Ordering::SeqCst) {
            return true;
        }
        let deadline = Instant::now().checked_add(timeout);

        if !self.stop_sent {
            self.stop_sent = true;
            self.handle.stopped.store(true, Ordering::SeqCst);
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if self
                .handle
                .cmd_tx
                .send(SupervisorCmd::Stop {
                    timeout,
                    ack: ack_tx,
                })
                .is_ok()
            {
                let _ = ack_rx.recv_timeout(remaining_until(deadline));
            }
        }

        if self.finished.load(Ordering::SeqCst) {
            return true;
        }
        let Some(join_handle) = self.join_handle.take() else {
            // 上一次 shutdown 已超时并把 JoinHandle 托管给后台辅助 join 线程；再看一次完成标志。
            return self.finished.load(Ordering::SeqCst);
        };

        let finished = Arc::clone(&self.finished);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let helper = thread::Builder::new()
            .name("wxlink-bot-join".to_string())
            .spawn(move || {
                let _ = join_handle.join();
                finished.store(true, Ordering::SeqCst);
                let _ = done_tx.send(());
            });
        if helper.is_err() {
            // 连辅助 join 线程都建不出来时 JoinHandle 随闭包 drop 自动 detach，绝不阻塞调用方。
            return false;
        }
        done_rx.recv_timeout(remaining_until(deadline)).is_ok()
    }
}

impl Drop for BotSupervisor {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(3));
    }
}

fn remaining_until(deadline: Option<Instant>) -> Duration {
    match deadline {
        Some(d) => d.saturating_duration_since(Instant::now()),
        None => Duration::from_secs(3),
    }
}

#[cfg(test)]
mod tests {
    include!("supervisor/tests.rs");
}

#[cfg(test)]
mod f10_supervisor_persist_tests {
    use super::*;
    use std::path::PathBuf;
    use wxlink_assistant::mood_store::MoodStore;
    use wxlink_message::WatchedMessage;

    struct NullHist;
    impl HistorySource for NullHist {
        fn read_history(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<Vec<wxlink_message::MessageRow>, String> {
            Ok(Vec::new())
        }
        fn conversation_title(&self, _: &str, _: &str, _: bool) -> Option<String> {
            None
        }
    }

    fn msg(text: &str, lid: &str) -> InboundItem {
        InboundItem {
            session_key: wxlink_assistant::session::SessionKey::new("", "wxid_peer"),
            is_group: false,
            msg: WatchedMessage {
                db: "d".into(),
                table: "Msg_peer".into(),
                local_id: lid.into(),
                sender_id: "wxid_admin".into(),
                is_self: false,
                local_type: 1,
                create_time: 1_700_000_000,
                kind: "text".into(),
                text: text.into(),
                group_sender: None,
                sender_name: Some("管理员".into()),
                at_users: Vec::new(),
                own_wxid: None,
                sender_wxid: Some("wxid_admin".into()),
                quote_sender: None,
                quote_text: None,
                server_id: None,
                revoke_target_id: None,
            },
        }
    }

    #[test]
    fn supervisor_persists_slash_overrides_and_recovers_from_corrupt_file() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-f10-sup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ov_path: PathBuf = dir.join("session-overrides.json");
        let mood_path = dir.join("mood.json");

        let mut cfg = BotConfig {
            targets: vec!["wxid_peer".into()],
            allow: vec!["*".into()],
            admins: vec!["wxid_admin".into()],
            ..Default::default()
        };
        cfg.personas.insert(
            "夜猫".to_string(),
            wxlink_assistant::config::PersonaPreset {
                system_prompt: "夜猫人设".into(),
                persona_extra: String::new(),
            },
        );

        let exec = || -> Arc<dyn ModelExecutor> {
            Arc::new(FnModelExecutor::new(|_r, _c| {
                Err(wxlink_assistant::session::SessionFailure::new(
                    "none",
                    "本测试不应调模型",
                ))
            }))
        };
        {
            let mut sup = BotSupervisor::start_with_overrides(
                cfg.clone(),
                Arc::new(NullHist),
                MoodStore::open(&mood_path),
                exec(),
                Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
                Arc::new(|_| {}),
                true,
                false,
                Some(ov_path.clone()),
            )
            .unwrap();
            let h = sup.handle();
            h.incoming(msg("/persona 夜猫", "m1")).unwrap();
            h.set_running(true, Some(false)).unwrap();
            let text = std::fs::read_to_string(&ov_path).expect("斜杠覆盖应已落盘");
            assert!(text.contains("夜猫"), "落盘内容应含人设选择: {text}");
            assert!(text.contains("wxid_peer"));

            h.incoming(msg("/new", "m2")).unwrap();
            h.set_running(true, Some(false)).unwrap();
            let text2 = std::fs::read_to_string(&ov_path).unwrap();
            assert!(text2.contains("context_since_unix"));
            assert!(!text2.contains("\"context_since_unix\": 0"));

            assert!(sup.shutdown(Duration::from_secs(3)), "sup1 应在限时内停机");
        }

        {
            let mut sup2 = BotSupervisor::start_with_overrides(
                cfg.clone(),
                Arc::new(NullHist),
                MoodStore::open(&mood_path),
                exec(),
                Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
                Arc::new(|_| {}),
                true,
                false,
                Some(ov_path.clone()),
            )
            .unwrap();
            assert!(sup2.handle().snapshot().running);
            assert!(sup2.shutdown(Duration::from_secs(3)));
        }

        std::fs::write(&ov_path, "{not json").unwrap();
        {
            let mut sup3 = BotSupervisor::start_with_overrides(
                cfg,
                Arc::new(NullHist),
                MoodStore::open(&mood_path),
                exec(),
                Arc::new(|_r: DeliverRequest| Ok(DeliverReceipt::default())),
                Arc::new(|_| {}),
                true,
                false,
                Some(ov_path.clone()),
            )
            .expect("损坏覆盖文件不应导致监督器启动失败");
            assert!(sup3.handle().set_running(true, Some(false)).is_ok());
            assert!(sup3.shutdown(Duration::from_secs(3)));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
