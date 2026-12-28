//! 统一的模型调用执行器：把 `wxlink-ai` 的 [`ChatModel`] 与 `wxlink-state` 配额、
//! 鉴权熔断、限流冷却和可取消重试退避组合起来。
//!
//! # 为什么单独一个 `LlmRunner`
//!
//! - **心情判断 / 旁路分类（judge）不再免费偷跑配额**：`complete_chat` 与
//!   `complete_judge` 走同一条配额检查、记账和熔断管线，只在内存 `stats` 里
//!   分项计数，供状态页区分主回复与判断调用次数。
//! - **不包含微信发送逻辑、不读 `BotConfig`、不碰全局心情**：它只管「按什么策略调模型」，
//!   调用方负责消息组装、返回文本解析与后续动作。
//! - **429 不在 worker 里死等**：长 `Retry-After` 立即写冷却窗口并返回，让上层马上走
//!   fallback，避免一个 worker 槽位睡几十秒导致其它会话全部排队。
//!
//! # 配额记账原则（先原子预占，成功才实记账）
//!
//! 在发起模型请求前通过 `quota::reserve_at` 在状态文件锁内原子登记调用次数与预估成本上限，
//! 消除并发请求同时穿透 `check_at` 的 TOCTOU；只有模型返回 `Ok(CompletionResponse)` 才提交实记账，
//! 失败（含 `InvalidResponse`、超时、取消）由 RAII 句柄释放预占，不扣次数也不扣花费。

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use wxlink_ai::model::{CancelFlag, ChatModel, CompletionRequest, CompletionResponse, LlmError};
use wxlink_state::quota::{self, QuotaConfig, QuotaExceeded};

/// 上层可直接判断分支的失败类别（覆盖模型错误 + 本地配额与熔断状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 模型密钥无效或无权限（会触发 auth 熔断）
    Auth,
    /// 限流（429）或限流冷却窗口内
    RateLimit,
    /// 本地配额超限
    Quota,
    /// 请求超时
    Timeout,
    /// 网络连接 / 传输错误
    Network,
    /// 上下文长度超限
    ContextLength,
    /// 内容被安全审核拦截
    ContentFilter,
    /// 请求参数错误（非瞬态）
    BadRequest,
    /// 服务端错误（5xx 等）或服务异常冷却窗口内
    Server,
    /// 调用被 `CancelFlag` 取消
    Cancelled,
    /// 模型响应为空或格式无效
    InvalidResponse,
    /// auth 熔断已触发，本次调用在发起 HTTP 前被熔断器直接拒绝
    CircuitOpen,
}

impl FailureKind {
    /// 稳定的机器可读小写代码（与 `LlmError::failure_kind` 对齐，新增 `quota` / `circuit_open`）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::Quota => "quota",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::ContextLength => "context_length",
            Self::ContentFilter => "content_filter",
            Self::BadRequest => "bad_request",
            Self::Server => "server",
            Self::Cancelled => "cancelled",
            Self::InvalidResponse => "invalid_response",
            Self::CircuitOpen => "circuit_open",
        }
    }
}

/// 返回给上层（最终可直接展示给用户）的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerError {
    /// 失败类别
    pub kind: FailureKind,
    /// 中文可读说明，可直接展示给用户或写入日志
    pub message: String,
    /// 建议多少秒后重试（限流/冷却窗口剩余秒数向上取整；不适用时为 `None`）
    pub retry_after_secs: Option<u64>,
}

impl RunnerError {
    fn new(kind: FailureKind, message: impl Into<String>, retry_after_secs: Option<u64>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_secs,
        }
    }
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RunnerError {}

/// 当前进程内自 runner 创建（或计数清零）以来的成功调用分项计数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunnerStats {
    /// 主回复成功次数
    pub chat_calls: u64,
    /// 判断 / 旁路任务成功次数
    pub judge_calls: u64,
    /// 非取消失败次数（网络/超时/限流/配额/熔断/鉴权等）。
    pub failures: u64,
    /// 累计输入 prompt tokens（服务端返回 usage 时累加，未给 usage 不计）。
    pub prompt_tokens: u64,
    /// 累计输出 completion tokens。
    pub completion_tokens: u64,
    /// 累计缓存命中 tokens（`prompt_cache_hit_tokens`）。
    pub cache_hit_tokens: u64,
    /// 最近一次成功调用的端到端耗时（毫秒，含自适应参数重试）。
    pub last_latency_ms: u64,
}

/// 暴露给 `bot_status` / GUI / 状态面板的模型运行指标快照。
///
/// 主模型与所有备选模型的 token/次数汇总计入同一组统计，配额也共享同一份 `QuotaConfig`，
/// 保证「切到备选模型」不会绕过用户设定的账单与调用次数上限。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LlmMetrics {
    pub chat_calls: u64,
    pub judge_calls: u64,
    pub failures: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
    pub last_latency_ms: u64,
    /// 主模型失败后自动切换到备选模型并成功返回的次数。
    pub failover_count: u64,
    /// 最近一次主备切换的中文说明（便于界面提示用户「刚才是备用模型在答」）。
    pub last_failover: Option<String>,
    /// 当前配置的备选模型名列表。
    pub fallback_models: Vec<String>,
}

struct CircuitState {
    /// auth 熔断原因；`Some` 期间所有请求在 HTTP 前直接返回 `CircuitOpen`。
    auth_reason: Option<String>,
    /// 冷却截止时间（429 限流冷却或连续网络/服务端失败后的短冷却）。
    backoff_until: Option<Instant>,
    /// 冷却窗口内拒绝请求时返回的失败类别（429 为 `RateLimit`，服务异常冷却为 `Server`）。
    cooldown_kind: FailureKind,
}

/// 模型调用执行器：线程安全，可多工作线程共享同一 `Arc<LlmRunner>`。
pub struct LlmRunner {
    model: Arc<dyn ChatModel>,
    quota: QuotaConfig,
    state: Mutex<CircuitState>,
    chat_calls: AtomicU64,
    judge_calls: AtomicU64,
    failures: AtomicU64,
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
    cache_hit_tokens: AtomicU64,
    last_latency_ms: AtomicU64,
    /// 配额状态文件覆盖项：`None` 走 `quota::state_path()` 默认路径（正式运行）；
    /// `Some` 用于测试/多实例隔离到独立临时文件，避免并行测试互相抢配额或碰用户真实文件。
    quota_state_path: Option<PathBuf>,
    /// 本 runner 对应模型的计费上下文（单价、计费模式与价格来源模型名）。
    billing: RunnerBilling,
}

/// 模型计费方式（runner 内记账分支用）。
#[derive(Debug, Clone)]
pub enum RunnerBillingMode {
    /// 按量计费：按实际 usage（含缓存命中 token）× 模型单价记现金成本。
    Metered,
    /// 本地/免费模型：现金成本记 0，token 与调用次数照实记账。
    Free,
    /// 包月订阅模型：现金 token 账单记 0（避免已付月费再按 token 重复扣费），token 与次数照记，不做本地窗口额度估算。
    Subscription,
}

/// 单个 `LlmRunner` 的计费配置（由 `llm_bridge` 在构建主/备 runner 时按各自模型解析注入）。
#[derive(Debug, Clone)]
pub struct RunnerBilling {
    /// 用于按模型统计的模型名（空串时退回 `req.model`）。
    pub model_name: String,
    /// 该模型单价（元/百万 tokens）。
    pub price: wxlink_state::pricing::ModelPrice,
    pub mode: RunnerBillingMode,
}

impl LlmRunner {
    /// 构造正式运行用的 runner，配额读写走 `wxlink_state::quota` 的默认状态路径。
    pub fn new(model: Arc<dyn ChatModel>, quota: QuotaConfig) -> Self {
        Self {
            model,
            quota,
            state: Mutex::new(CircuitState {
                auth_reason: None,
                backoff_until: None,
                cooldown_kind: FailureKind::RateLimit,
            }),
            chat_calls: AtomicU64::new(0),
            judge_calls: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            prompt_tokens: AtomicU64::new(0),
            completion_tokens: AtomicU64::new(0),
            cache_hit_tokens: AtomicU64::new(0),
            last_latency_ms: AtomicU64::new(0),
            billing: RunnerBilling::default(),
            quota_state_path: None,
        }
    }

    /// 指定独立的配额状态文件路径（测试或多实例隔离用；文件采用原子替换与旁路锁）。
    ///
    /// 构造时只保存路径，**不会立即创建或读取文件**；首次检查/记账时才按需访问。
    /// 注入模型计费上下文（模型名、单价、按量/包月订阅/免费模式）。
    pub fn with_billing(mut self, billing: RunnerBilling) -> Self {
        self.billing = billing;
        self
    }

    pub fn with_quota_state_path(mut self, path: PathBuf) -> Self {
        self.quota_state_path = Some(path);
        self
    }

    /// 主回复调用：与 `complete_judge` 共用配额、熔断、冷却与重试策略，成功计入 `chat_calls`。
    pub fn complete_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, RunnerError> {
        self.run(&req, cancel, false)
    }

    /// 判断 / 旁路调用：与主回复走**同一配额与熔断管线**（不免费偷跑），成功计入 `judge_calls`。
    ///
    /// JSON system 提示词与返回文本解析由调用方负责；本函数只透传 `req` 参数并返回模型原始文本。
    pub fn complete_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, RunnerError> {
        self.run(&req, cancel, true)
    }

    /// 借用版主回复入口：供故障转移链跨多个 runner 复用同一份请求，避免每个备选都深拷贝 messages/images。
    pub fn complete_chat_ref(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, RunnerError> {
        self.run(req, cancel, false)
    }

    /// 借用版判断调用入口：与 `complete_chat_ref` 同理供跨 runner 链式重试借用请求。
    pub fn complete_judge_ref(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, RunnerError> {
        self.run(req, cancel, true)
    }

    /// 读取内存分项成功次数统计（仅计成功返回的调用；配额文件中另存跨重启的配额计数）。
    pub fn stats(&self) -> RunnerStats {
        RunnerStats {
            chat_calls: self.chat_calls.load(Ordering::Relaxed),
            judge_calls: self.judge_calls.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            prompt_tokens: self.prompt_tokens.load(Ordering::Relaxed),
            completion_tokens: self.completion_tokens.load(Ordering::Relaxed),
            cache_hit_tokens: self.cache_hit_tokens.load(Ordering::Relaxed),
            last_latency_ms: self.last_latency_ms.load(Ordering::Relaxed),
        }
    }

    /// 当前 auth 熔断原因；未熔断返回 `None`。
    pub fn circuit_reason(&self) -> Option<String> {
        self.lock_state().auth_reason.clone()
    }

    /// 清除 auth 熔断与冷却窗口（配置热重载后调用，让新 key / 新端点立即重新可用）。
    pub fn reset_circuit(&self) {
        let mut st = self.lock_state();
        st.auth_reason = None;
        st.backoff_until = None;
    }

    fn lock_state(&self) -> MutexGuard<'_, CircuitState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn quota_path(&self) -> PathBuf {
        match &self.quota_state_path {
            Some(p) => p.clone(),
            None => quota::state_path(),
        }
    }

    fn run(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
        is_judge: bool,
    ) -> Result<CompletionResponse, RunnerError> {
        let res = self.run_inner(req, cancel, is_judge);
        if res
            .as_ref()
            .is_err_and(|e| e.kind != FailureKind::Cancelled)
        {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    fn run_inner(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
        is_judge: bool,
    ) -> Result<CompletionResponse, RunnerError> {
        if cancel.is_cancelled() {
            return Err(cancelled_err("模型调用已取消"));
        }

        // 1) 熔断与冷却检查（都在 HTTP 之前，绝不发起网络请求）。
        {
            let mut st = self.lock_state();
            if let Some(reason) = &st.auth_reason {
                let reason = reason.clone();
                drop(st);
                return Err(RunnerError::new(
                    FailureKind::CircuitOpen,
                    format!("模型调用已熔断暂停：{reason}；请检查 api_key 后保存配置或重置熔断"),
                    None,
                ));
            }
            if let Some(until) = st.backoff_until {
                let now = Instant::now();
                if until > now {
                    let rem = until.saturating_duration_since(now);
                    let secs = ceil_secs(rem).max(1);
                    let kind = st.cooldown_kind;
                    drop(st);
                    let msg = if kind == FailureKind::RateLimit {
                        format!("模型限流冷却中，请约 {secs} 秒后重试")
                    } else {
                        format!("模型服务暂不可用，冷却恢复中，请约 {secs} 秒后重试")
                    };
                    return Err(RunnerError::new(kind, msg, Some(secs)));
                }
                st.backoff_until = None;
            }
        }

        // 2) 配额原子预占（预占在文件锁内扣减在飞额度；失败/取消释放，成功转实记账）。
        let quota_path = self.quota_path();
        // 全量 CJK token 估算只在 Metered 预占估价或响应缺 usage 兜底时才需要；一次回复内结果不变，惰性缓存一次即可。
        let mut est_tokens_cache: Option<u64> = None;
        let mut est_prompt_tokens = || -> u64 {
            *est_tokens_cache.get_or_insert_with(|| {
                req.messages
                    .iter()
                    .map(|m| crate::context::estimate_tokens(&m.content) as u64)
                    .sum::<u64>()
                    + u64::from(req.messages.iter().any(|m| !m.images.is_empty())) * 1_200
            })
        };
        let est_out_tokens = u64::from(req.max_tokens.max(256));
        let est_cost = match self.billing.mode {
            RunnerBillingMode::Metered => {
                self.billing
                    .price
                    .cost_tokens(est_prompt_tokens(), est_out_tokens, None, None)
            }
            RunnerBillingMode::Free | RunnerBillingMode::Subscription => 0.0,
        };
        let mut reservation = match quota::reserve_at(&quota_path, &self.quota, est_cost) {
            Ok(r) => Some(r),
            Err(qe) => {
                let retry = match qe {
                    QuotaExceeded::PerHour { .. } | QuotaExceeded::PerDay { .. } => Some(60),
                    QuotaExceeded::Cost { .. } | QuotaExceeded::StateUnavailable(_) => None,
                };
                return Err(RunnerError::new(FailureKind::Quota, qe.to_string(), retry));
            }
        };
        let mut tried_short_429 = false;
        let mut tried_transient = false;

        // 循环上界由 tried_short_429 / tried_transient 两个布尔保证：每个分支最多 continue 一次，
        // 且 continue 前都置位对应布尔，因此最多 3 次 HTTP 尝试后必然退出（绝不死循环）。
        loop {
            if cancel.is_cancelled() {
                return Err(cancelled_err("模型调用已取消"));
            }
            match self.model.complete(req, cancel.clone()) {
                Ok(resp) => {
                    // 按实际应答模型单价与缓存命中 token 精确计费；无 usage 时按估算 token 估算（避免免费漏算）。
                    let (prompt_toks, completion_toks, cache_hit_toks, metered_cost) =
                        if let Some(u) = resp.usage {
                            let hit = u.cache_hit_tokens.unwrap_or(0).min(u.prompt_tokens);
                            (
                                u.prompt_tokens,
                                u.completion_tokens,
                                hit,
                                self.billing.price.cost_tokens(
                                    u.prompt_tokens,
                                    u.completion_tokens,
                                    u.cache_hit_tokens,
                                    u.cache_miss_tokens,
                                ),
                            )
                        } else {
                            let est_out = crate::context::estimate_tokens(&resp.text) as u64;
                            let est_prompt = est_prompt_tokens();
                            (
                                est_prompt,
                                est_out,
                                0,
                                self.billing
                                    .price
                                    .cost_tokens(est_prompt, est_out, None, None),
                            )
                        };
                    let cash_cost = match &self.billing.mode {
                        RunnerBillingMode::Metered => metered_cost,
                        RunnerBillingMode::Free | RunnerBillingMode::Subscription => 0.0,
                    };
                    let ledger_model = if self.billing.model_name.trim().is_empty() {
                        req.model.trim().to_string()
                    } else {
                        self.billing.model_name.trim().to_string()
                    };
                    let rec = quota::CallRecord {
                        model: ledger_model,
                        is_judge,
                        cost: cash_cost,
                        prompt_tokens: prompt_toks,
                        completion_tokens: completion_toks,
                        cache_hit_tokens: cache_hit_toks,
                    };
                    if let Some(res) = reservation.take() {
                        res.commit(&self.quota, &rec);
                    } else {
                        quota::record_call_at(&quota_path, &self.quota, &rec);
                    }
                    if let Some(u) = resp.usage {
                        self.prompt_tokens
                            .fetch_add(u.prompt_tokens, Ordering::Relaxed);
                        self.completion_tokens
                            .fetch_add(u.completion_tokens, Ordering::Relaxed);
                        if let Some(hit) = u.cache_hit_tokens {
                            self.cache_hit_tokens.fetch_add(hit, Ordering::Relaxed);
                        }
                    }
                    self.last_latency_ms
                        .store(resp.elapsed_ms, Ordering::Relaxed);
                    if is_judge {
                        self.judge_calls.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.chat_calls.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    // 取消优先于任何错误类型：即便底层恰好同时回了超时/429，用户取消也按 Cancelled 返回。
                    if cancel.is_cancelled() || matches!(e, LlmError::Cancelled) {
                        return Err(cancelled_err("模型调用已取消"));
                    }
                    match e {
                        LlmError::Auth => {
                            {
                                let mut st = self.lock_state();
                                st.auth_reason =
                                    Some("模型密钥无效或无权限（HTTP 401/403）".to_string());
                            }
                            return Err(RunnerError::new(
                                FailureKind::Auth,
                                "模型密钥无效或无权限，已暂停模型调用；请检查 api_key 或环境变量后保存配置/重试",
                                None,
                            ));
                        }
                        LlmError::RateLimited { retry_after } => {
                            let wait = retry_after.unwrap_or(Duration::from_secs(30));
                            // 短期 429（≤2s）可在原地做一次可立即取消的短等待后重试；
                            // 更长的 Retry-After 不死占 worker 槽位，直接写冷却窗口交上层 fallback。
                            if let Some(d) = retry_after {
                                if d <= Duration::from_secs(2) && !tried_short_429 {
                                    tried_short_429 = true;
                                    if cancel.wait_timeout(d) {
                                        return Err(cancelled_err("限流退避等待中被取消"));
                                    }
                                    continue;
                                }
                            }
                            let cooldown = wait.min(Duration::from_secs(60));
                            let secs = ceil_secs(cooldown).max(1);
                            {
                                let mut st = self.lock_state();
                                st.backoff_until = Instant::now().checked_add(cooldown);
                                st.cooldown_kind = FailureKind::RateLimit;
                            }
                            return Err(RunnerError::new(
                                FailureKind::RateLimit,
                                format!("模型请求过于频繁（限流），已设置约 {secs} 秒冷却窗口，本次先降级处理；请约 {secs} 秒后重试"),
                                Some(secs),
                            ));
                        }
                        LlmError::Timeout
                        | LlmError::Transport { .. }
                        | LlmError::Server { .. } => {
                            if !tried_transient {
                                tried_transient = true;
                                // 300ms 退避用条件变量等待实现：取消一到立刻醒，不用 thread::sleep。
                                if cancel.wait_timeout(Duration::from_millis(300)) {
                                    return Err(cancelled_err("模型重试退避等待中被取消"));
                                }
                                continue;
                            }
                            // 两次尝试仍失败：写 3 秒短冷却防连续雪崩，再把最后一次错误类别交还上层。
                            {
                                let mut st = self.lock_state();
                                st.backoff_until =
                                    Instant::now().checked_add(Duration::from_secs(3));
                                st.cooldown_kind = FailureKind::Server;
                            }
                            let (kind, msg) = describe_transient_failure(&e);
                            return Err(RunnerError::new(kind, msg, Some(3)));
                        }
                        // 以下错误不做盲目原地重试，也不消耗配额（每个分支显式 return，绝不落入下一轮循环）：
                        // - ContextLength：交给上层上下文模块裁剪预算后决定是否重试，runner 盲重试必再超。
                        // - ContentFiltered / BadRequest：请求内容本身被拒，重发同一请求大概率再次失败。
                        LlmError::ContextLengthExceeded => {
                            return Err(RunnerError::new(
                                FailureKind::ContextLength,
                                "上下文超出模型长度限制，未自动重试；请缩短对话上下文后重试",
                                None,
                            ));
                        }
                        LlmError::ContentFiltered => {
                            return Err(RunnerError::new(
                                FailureKind::ContentFilter,
                                "内容被模型安全审核策略拦截，未自动重试",
                                None,
                            ));
                        }
                        LlmError::BadRequest { message } => {
                            return Err(RunnerError::new(
                                FailureKind::BadRequest,
                                format!("模型请求参数错误：{message}"),
                                None,
                            ));
                        }
                        LlmError::Cancelled => {
                            return Err(cancelled_err("模型调用已取消"));
                        }
                        // InvalidResponse 属于「模型回了但内容为空/坏」：按「成功才记账」原则不扣配额次数与花费，
                        // 由上层决定走兜底文案还是换提示重试，避免坏响应白白消耗用户的计费配额。
                        LlmError::InvalidResponse { message } => {
                            return Err(RunnerError::new(
                                FailureKind::InvalidResponse,
                                format!("模型返回内容为空或格式无效：{message}"),
                                None,
                            ));
                        }
                    }
                }
            }
        }
    }
}

fn cancelled_err(message: &str) -> RunnerError {
    RunnerError::new(FailureKind::Cancelled, message, None)
}

fn describe_transient_failure(e: &LlmError) -> (FailureKind, String) {
    match e {
        LlmError::Timeout => (
            FailureKind::Timeout,
            "模型响应超时，重试 1 次后仍失败；请稍后重试".to_string(),
        ),
        LlmError::Transport { message } => (
            FailureKind::Network,
            format!("模型网络连接失败：{message}（重试 1 次后仍失败）"),
        ),
        LlmError::Server { status, message } if *status == 0 => (
            FailureKind::Server,
            format!("模型服务端错误：{message}（重试 1 次后仍失败）"),
        ),
        LlmError::Server { status, message } => (
            FailureKind::Server,
            format!("模型服务端错误（HTTP {status}）：{message}（重试 1 次后仍失败）"),
        ),
        other => (FailureKind::Server, format!("模型调用失败：{other}")),
    }
}

fn ceil_secs(d: Duration) -> u64 {
    let millis = d.as_millis().saturating_add(999) / 1000;
    u64::try_from(millis).unwrap_or(u64::MAX)
}

impl Default for RunnerBilling {
    fn default() -> Self {
        Self {
            model_name: String::new(),
            price: wxlink_state::pricing::DEFAULT_FALLBACK_PRICE,
            mode: RunnerBillingMode::Metered,
        }
    }
}

impl RunnerBilling {
    /// 直接测试用构造：自动按模型名解析内置参考价（或显式单价）。
    pub fn for_model(
        model_name: impl Into<String>,
        price: Option<wxlink_state::pricing::ModelPrice>,
        mode: RunnerBillingMode,
    ) -> Self {
        let mn = model_name.into();
        let price = price.unwrap_or_else(|| {
            wxlink_state::pricing::resolve_price(
                &mn,
                wxlink_state::pricing::PriceOverride::default(),
            )
        });
        Self {
            model_name: mn,
            price,
            mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU64;
    use std::thread;
    use wxlink_ai::llm::ChatMessage;
    use wxlink_ai::model::TokenUsage;

    struct TempQuotaFile(PathBuf);

    impl TempQuotaFile {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "wxlink-llm-runner-test-{}-{tag}-{seq}.json",
                std::process::id()
            ));
            Self(p)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempQuotaFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("lock"));
        }
    }

    struct FakeState {
        script: VecDeque<Result<CompletionResponse, LlmError>>,
        cancel_inside: bool,
    }

    struct FakeModel {
        inner: Mutex<FakeState>,
        calls: Mutex<Vec<CompletionRequest>>,
    }

    impl FakeModel {
        fn scripted(results: Vec<Result<CompletionResponse, LlmError>>) -> Arc<Self> {
            Self::with_mode(results, false)
        }

        fn with_mode(
            results: Vec<Result<CompletionResponse, LlmError>>,
            cancel_inside: bool,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(FakeState {
                    script: VecDeque::from(results),
                    cancel_inside,
                }),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
        }

        fn req_at(&self, idx: usize) -> CompletionRequest {
            self.calls.lock().unwrap_or_else(|e| e.into_inner())[idx].clone()
        }
    }

    impl ChatModel for FakeModel {
        fn complete(
            &self,
            req: &CompletionRequest,
            cancel: CancelFlag,
        ) -> Result<CompletionResponse, LlmError> {
            // 测试替身需要留存历史请求快照供 req_at 断言，仅测试路径克隆一次。
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(req.clone());
            let (next, cancel_inside) = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                (g.script.pop_front(), g.cancel_inside)
            };
            if cancel_inside {
                cancel.cancel();
                return Err(LlmError::Cancelled);
            }
            next.unwrap_or_else(|| Ok(ok_resp("默认兜底成功", None)))
        }
    }

    fn ok_resp(text: &str, usage: Option<TokenUsage>) -> CompletionResponse {
        CompletionResponse {
            text: text.to_string(),
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage,
            elapsed_ms: 3,
            chunks: 1,
        }
    }

    fn sample_req() -> CompletionRequest {
        CompletionRequest {
            model: "judge-model-x".into(),
            messages: vec![
                ChatMessage::system("sys"),
                ChatMessage::user("一二三四五六七八九十"),
            ],
            max_tokens: 77,
            temperature: None,
            stream: true,
            json_mode: true,
            include_usage: true,
            strip_images_on_reject: false,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p: None,
            presence_penalty: None,
            timeout_total: Duration::from_secs(5),
        }
    }

    fn high_limit_cfg(day: u32) -> QuotaConfig {
        QuotaConfig {
            enabled: true,
            calls_per_hour: Some(500),
            calls_per_day: Some(day),
            daily_cost: Some(100.0),
        }
    }

    #[test]
    fn chat_and_judge_share_quota_and_split_stats() {
        let tmp = TempQuotaFile::new("shared-quota");
        let fake = FakeModel::scripted(vec![
            Ok(ok_resp("主回复1", None)),
            Ok(ok_resp("判断1", None)),
            Ok(ok_resp("不该被调到", None)),
            Ok(ok_resp("也不该被调到", None)),
        ]);
        let cfg = high_limit_cfg(2);
        let runner = LlmRunner::new(fake.clone(), cfg.clone()).with_quota_state_path(tmp.path());

        let r1 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(r1.text, "主回复1");
        let r2 = runner
            .complete_judge(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(r2.text, "判断1");
        let st = runner.stats();
        assert_eq!((st.chat_calls, st.judge_calls), (1, 1));
        assert_eq!(fake.call_count(), 2);
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 2);

        // 第 3 次 judge 必须撞配额墙（证明心情/判断不再免费偷跑配额）
        let e1 = runner
            .complete_judge(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e1.kind, FailureKind::Quota, "{e1:?}");
        assert!(
            e1.message.contains("今天"),
            "QuotaExceeded 中文 Display: {}",
            e1.message
        );
        assert_eq!(e1.to_string(), e1.message);

        // 第 4 次主回复同样被拦（共用一份配额）
        let e2 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e2.kind, FailureKind::Quota);

        assert_eq!(fake.call_count(), 2, "超配额后 FakeModel 绝不能再被调用");
        let st = runner.stats();
        assert_eq!((st.chat_calls, st.judge_calls), (1, 1));
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 2);

        // 请求参数透传给底层，不被 runner 篡改
        let seen_req = fake.req_at(0);
        assert_eq!(seen_req.model, "judge-model-x");
        assert_eq!(seen_req.max_tokens, 77);
        assert!(seen_req.json_mode);
        assert_eq!(seen_req.temperature, None);
    }

    #[test]
    fn judge_only_counts_judge_stat() {
        let tmp = TempQuotaFile::new("judge-only");
        let fake = FakeModel::scripted(vec![Ok(ok_resp("{\"mood\":1}", None))]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());
        let out = runner
            .complete_judge(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(out.text, "{\"mood\":1}");
        let st = runner.stats();
        assert_eq!((st.chat_calls, st.judge_calls), (0, 1));
    }

    #[test]
    fn auth_trips_circuit_blocks_second_call_and_reset_recovers() {
        let tmp = TempQuotaFile::new("auth-circuit");
        let fake = FakeModel::scripted(vec![Err(LlmError::Auth), Ok(ok_resp("重置后恢复", None))]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());

        let e1 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e1.kind, FailureKind::Auth);
        assert!(
            e1.message.contains("api_key"),
            "提示里要给出下一步动作: {}",
            e1.message
        );
        let reason = runner.circuit_reason().expect("auth 后应有熔断原因");
        assert_eq!(fake.call_count(), 1);
        assert_eq!(
            quota::read_state_at(&tmp.path()).calls_today,
            0,
            "失败不消耗配额"
        );

        let e2 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e2.kind, FailureKind::CircuitOpen);
        assert!(
            e2.message.contains(&reason),
            "CircuitOpen message 应带原原因: {}",
            e2.message
        );
        assert_eq!(fake.call_count(), 1, "熔断期间不得再访问模型");

        runner.reset_circuit();
        assert!(runner.circuit_reason().is_none());
        let ok = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(ok.text, "重置后恢复");
        assert_eq!(fake.call_count(), 2);
        assert_eq!(runner.stats().chat_calls, 1);
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 1);
    }

    #[test]
    fn timeout_retries_once_then_succeeds_and_charges_once() {
        let tmp = TempQuotaFile::new("timeout-retry");
        let fake = FakeModel::scripted(vec![
            Err(LlmError::Timeout),
            Ok(ok_resp("重试后成功", None)),
        ]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());

        let t0 = Instant::now();
        let out = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(out.text, "重试后成功");
        assert!(
            t0.elapsed() >= Duration::from_millis(250),
            "应经过 300ms 可取消退避"
        );
        assert_eq!(fake.call_count(), 2, "Timeout 原地重试 1 次共 2 次尝试");
        assert_eq!(runner.stats().chat_calls, 1);
        assert_eq!(
            quota::read_state_at(&tmp.path()).calls_today,
            1,
            "只记一次配额消费"
        );
        assert_eq!(runner.circuit_reason(), None);
    }

    #[test]
    fn double_timeout_sets_short_cooldown_and_stops_calls() {
        let tmp = TempQuotaFile::new("double-timeout");
        let fake = FakeModel::scripted(vec![Err(LlmError::Timeout), Err(LlmError::Timeout)]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());

        let e = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e.kind, FailureKind::Timeout);
        assert_eq!(e.retry_after_secs, Some(3));
        assert_eq!(fake.call_count(), 2);
        assert_eq!(
            quota::read_state_at(&tmp.path()).calls_today,
            0,
            "两次都失败不记配额"
        );

        let e2 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e2.kind, FailureKind::Server, "3 秒冷却窗口内直接拒绝");
        assert_eq!(e2.retry_after_secs, Some(3));
        assert_eq!(fake.call_count(), 2, "冷却期不访问 FakeModel");
    }

    #[test]
    fn long_retry_after_rate_limit_returns_immediately_with_cooldown() {
        let tmp = TempQuotaFile::new("long-429");
        let fake = FakeModel::scripted(vec![Err(LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(45)),
        })]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());

        let t0 = Instant::now();
        let e = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e.kind, FailureKind::RateLimit);
        assert_eq!(e.retry_after_secs, Some(45));
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "长 Retry-After（45s）不得原地死等: {:?}",
            t0.elapsed()
        );

        let e2 = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e2.kind, FailureKind::RateLimit);
        let secs2 = e2.retry_after_secs.unwrap_or(0);
        assert!((1..=45).contains(&secs2), "冷却剩余秒数合理: {secs2}");
        assert_eq!(fake.call_count(), 1, "冷却期第二次直接拒绝不调模型");
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 0);

        // 异常超大的 Retry-After 上限夹到 60s
        let tmp2 = TempQuotaFile::new("huge-429");
        let fake2 = FakeModel::scripted(vec![Err(LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(9999)),
        })]);
        let runner2 = LlmRunner::new(fake2, high_limit_cfg(10)).with_quota_state_path(tmp2.path());
        let e3 = runner2
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(
            e3.retry_after_secs,
            Some(60),
            "超大 Retry-After 上限夹到 60s"
        );
    }

    #[test]
    fn short_429_retries_once_after_cancellable_wait() {
        let tmp = TempQuotaFile::new("short-429-ok");
        let fake = FakeModel::scripted(vec![
            Err(LlmError::RateLimited {
                retry_after: Some(Duration::from_millis(50)),
            }),
            Ok(ok_resp("短限流后成功", None)),
        ]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());
        let out = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap();
        assert_eq!(out.text, "短限流后成功");
        assert_eq!(fake.call_count(), 2);
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 1);
    }

    #[test]
    fn cancellation_interrupts_transient_and_short_429_backoff() {
        // A: 超时后的 300ms 退避中被取消 → <1s 返回 Cancelled，且不发出第二次请求
        let tmp = TempQuotaFile::new("cancel-transient");
        let fake = FakeModel::scripted(vec![Err(LlmError::Timeout), Ok(ok_resp("x", None))]);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());
        let cancel = CancelFlag::new();
        let c2 = cancel.clone();
        let fake_for_wait = fake.clone();
        let h = thread::spawn(move || {
            // 必须等第一次请求真的进入模型（而不是固定睡 50ms）：CPU 繁忙时固定 sleep 可能
            // 在首次请求发出前就置取消，导致 call_count=0 的假失败。300ms 退避窗口足够随后取消。
            let deadline = Instant::now() + Duration::from_secs(5);
            while fake_for_wait.call_count() == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            c2.cancel();
        });
        let t0 = Instant::now();
        let e = runner.complete_chat(sample_req(), cancel).unwrap_err();
        assert_eq!(e.kind, FailureKind::Cancelled);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "取消必须立即打断退避: {:?}",
            t0.elapsed()
        );
        assert_eq!(fake.call_count(), 1, "退避中被取消后不得再发第二次 HTTP");
        assert_eq!(quota::read_state_at(&tmp.path()).calls_today, 0);
        h.join().unwrap();

        // B: 短 429（1.5s ≤ 2s 触发原地等待）退避中 50ms 后取消 → <1s 返回 Cancelled
        let tmp2 = TempQuotaFile::new("cancel-short-429");
        let fake2 = FakeModel::scripted(vec![Err(LlmError::RateLimited {
            retry_after: Some(Duration::from_millis(1500)),
        })]);
        let runner2 =
            LlmRunner::new(fake2.clone(), high_limit_cfg(10)).with_quota_state_path(tmp2.path());
        let cancel_b = CancelFlag::new();
        let cb2 = cancel_b.clone();
        let fake2_for_wait = fake2.clone();
        let hb = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while fake2_for_wait.call_count() == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            cb2.cancel();
        });
        let t1 = Instant::now();
        let eb = runner2.complete_judge(sample_req(), cancel_b).unwrap_err();
        assert_eq!(eb.kind, FailureKind::Cancelled);
        assert!(
            t1.elapsed() < Duration::from_secs(1),
            "短 429 等待也必须可被立即取消: {:?}",
            t1.elapsed()
        );
        assert_eq!(fake2.call_count(), 1);
        hb.join().unwrap();

        // C: 调用前已取消 → 直接 Cancelled，不碰模型也不碰配额
        let pre = CancelFlag::new();
        pre.cancel();
        let e_pre = runner2.complete_chat(sample_req(), pre).unwrap_err();
        assert_eq!(e_pre.kind, FailureKind::Cancelled);
        assert_eq!(fake2.call_count(), 1);
    }

    #[test]
    fn usage_tokens_and_char_fallback_costs() {
        let tmp = TempQuotaFile::new("cost");
        let usage = TokenUsage {
            prompt_tokens: 1000,
            completion_tokens: 1000,
            cache_hit_tokens: None,
            cache_miss_tokens: None,
        };
        let fake = FakeModel::scripted(vec![
            Ok(ok_resp("短", Some(usage))),
            Ok(ok_resp("123456789012345678901234567890", None)), // 无 usage 走 token 估算兜底
        ]);
        let price = wxlink_state::pricing::resolve_price(
            "test-model",
            wxlink_state::pricing::PriceOverride::default(),
        );
        let runner = LlmRunner::new(fake, high_limit_cfg(10)).with_quota_state_path(tmp.path());

        runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap();
        let st1 = quota::read_state_at(&tmp.path());
        let expected_token_cost = price.cost_tokens(1000, 1000, None, None);
        assert!(
            (st1.cost_today - expected_token_cost).abs() < 1e-12,
            "{st1:?}"
        );
        assert_eq!(st1.prompt_tokens_today, 1000);
        assert_eq!(st1.judge_cost_today, 0.0);

        runner
            .complete_judge(sample_req(), CancelFlag::new())
            .unwrap();
        let st2 = quota::read_state_at(&tmp.path());
        // sample_req = system("sys") + user("一二三四五六七八九十")，用 estimate_tokens 求和与 runner 内一致
        let est_in: u64 = sample_req()
            .messages
            .iter()
            .map(|m| crate::context::estimate_tokens(&m.content) as u64)
            .sum();
        let est_out = crate::context::estimate_tokens("123456789012345678901234567890") as u64;
        let expected = expected_token_cost + price.cost_tokens(est_in, est_out, None, None);
        assert!(
            (st2.cost_today - expected).abs() < 1e-9,
            "无 usage 应按估算 token 兜底计费: {st2:?} vs {expected}"
        );
        assert_eq!(st2.calls_today, 2);
        assert_eq!(st2.judge_calls_today, 1);
        assert!((st2.judge_cost_today - (expected - expected_token_cost)).abs() < 1e-9);
    }

    #[test]
    fn non_retryable_errors_map_directly_without_charging_quota() {
        let cases = vec![
            (LlmError::ContextLengthExceeded, FailureKind::ContextLength),
            (LlmError::ContentFiltered, FailureKind::ContentFilter),
            (
                LlmError::BadRequest {
                    message: "bad param".into(),
                },
                FailureKind::BadRequest,
            ),
            (
                LlmError::InvalidResponse {
                    message: "模型返回了空回复".into(),
                },
                FailureKind::InvalidResponse,
            ),
        ];
        for (err, kind) in cases {
            let tmp = TempQuotaFile::new("nonretry");
            let fake = FakeModel::scripted(vec![Err(err)]);
            let runner =
                LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());
            let e = runner
                .complete_judge(sample_req(), CancelFlag::new())
                .unwrap_err();
            assert_eq!(e.kind, kind);
            assert_eq!(fake.call_count(), 1, "{kind:?} 不得自动重试");
            assert_eq!(
                quota::read_state_at(&tmp.path()).calls_today,
                0,
                "{kind:?} 失败不扣配额"
            );
        }

        // 模型内部报告已取消 → Cancelled，不重试不扣配额
        let tmp = TempQuotaFile::new("cancel-inside");
        let fake = FakeModel::with_mode(vec![], true);
        let runner =
            LlmRunner::new(fake.clone(), high_limit_cfg(10)).with_quota_state_path(tmp.path());
        let e = runner
            .complete_chat(sample_req(), CancelFlag::new())
            .unwrap_err();
        assert_eq!(e.kind, FailureKind::Cancelled);
        assert_eq!(fake.call_count(), 1);
    }

    #[test]
    fn failure_kind_codes_are_stable_and_unique() {
        let all = [
            (FailureKind::Auth, "auth"),
            (FailureKind::RateLimit, "rate_limit"),
            (FailureKind::Quota, "quota"),
            (FailureKind::Timeout, "timeout"),
            (FailureKind::Network, "network"),
            (FailureKind::ContextLength, "context_length"),
            (FailureKind::ContentFilter, "content_filter"),
            (FailureKind::BadRequest, "bad_request"),
            (FailureKind::Server, "server"),
            (FailureKind::Cancelled, "cancelled"),
            (FailureKind::InvalidResponse, "invalid_response"),
            (FailureKind::CircuitOpen, "circuit_open"),
        ];
        let mut seen = std::collections::HashSet::new();
        for (k, code) in all {
            assert_eq!(k.code(), code);
            assert!(seen.insert(code), "code 不能重复: {code}");
        }
    }

    use wxlink_state::pricing::ModelPrice;

    #[test]
    fn cache_hit_tokens_billed_at_cache_price_and_free_mode_zero_cash() {
        let tmp = TempQuotaFile::new("cachebill");
        let usage = TokenUsage {
            prompt_tokens: 10_000,
            completion_tokens: 1_000,
            cache_hit_tokens: Some(8_000),
            cache_miss_tokens: Some(2_000),
        };
        let price = ModelPrice {
            input_per_million: 2.0,
            cache_hit_per_million: 0.2,
            output_per_million: 3.0,
        };
        let expected_cost = price.cost_tokens(10_000, 1_000, Some(8_000), Some(2_000));

        // 按量：8000 命中 + 2000 未命中分开计价
        let fake1 = FakeModel::scripted(vec![Ok(ok_resp("ok", Some(usage)))]);
        let r1 = LlmRunner::new(fake1, high_limit_cfg(10))
            .with_quota_state_path(tmp.path())
            .with_billing(RunnerBilling::for_model(
                "deepseek-chat",
                Some(price),
                RunnerBillingMode::Metered,
            ));
        r1.complete_chat(sample_req(), CancelFlag::new()).unwrap();
        let st = quota::read_state_at(&tmp.path());
        assert!((st.cost_today - expected_cost).abs() < 1e-12, "{st:?}");
        assert_eq!(st.cache_hit_tokens_today, 8_000);
        assert_eq!(st.prompt_tokens_today, 10_000);
        assert!(st.by_model.contains_key("deepseek-chat"));

        // 免费模式（本地 Ollama）：现金 0 元，token 照记，不会吃现金预算
        let tmp2 = TempQuotaFile::new("freemode");
        let fake2 = FakeModel::scripted(vec![Ok(ok_resp("ok", Some(usage)))]);
        let r2 = LlmRunner::new(fake2, high_limit_cfg(10))
            .with_quota_state_path(tmp2.path())
            .with_billing(RunnerBilling::for_model(
                "ollama-qwen",
                Some(price),
                RunnerBillingMode::Free,
            ));
        r2.complete_chat(sample_req(), CancelFlag::new()).unwrap();
        let st2 = quota::read_state_at(&tmp2.path());
        assert_eq!(st2.cost_today, 0.0);
        assert_eq!(st2.prompt_tokens_today, 10_000);
        assert_eq!(st2.calls_today, 1);
    }

    #[test]
    fn subscription_mode_bills_zero_cash_and_records_tokens_without_local_plan_gate() {
        let tmp = TempQuotaFile::new("submode");
        let usage = TokenUsage {
            prompt_tokens: 500,
            completion_tokens: 50,
            cache_hit_tokens: Some(200),
            cache_miss_tokens: Some(300),
        };
        let fake = FakeModel::scripted(
            (0..5)
                .map(|i| Ok(ok_resp(&format!("第{}条", i + 1), Some(usage))))
                .collect(),
        );
        let billing = RunnerBilling::for_model("glm-4.5", None, RunnerBillingMode::Subscription);
        let runner = LlmRunner::new(fake.clone(), high_limit_cfg(100))
            .with_quota_state_path(tmp.path())
            .with_billing(billing);

        for _ in 0..5 {
            assert!(runner
                .complete_chat(sample_req(), CancelFlag::new())
                .is_ok());
        }
        assert_eq!(
            fake.call_count(),
            5,
            "包月订阅模式不做本地窗口拦截，调用直达模型"
        );

        let qst = quota::read_state_at(&tmp.path());
        assert_eq!(qst.cost_today, 0.0, "包月订阅模式现金 token 账单必须为 0");
        assert_eq!(qst.calls_today, 5, "成功调用次数照实记");
        assert_eq!(qst.prompt_tokens_today, 2_500);
        assert_eq!(qst.completion_tokens_today, 250);
        assert_eq!(qst.cache_hit_tokens_today, 1_000);
    }
}
