//! 可取消、带结构化错误与用量统计的模型端口（增量层）。
//!
//! # 与旧 `llm::Client` 的关系
//!
//! 旧入口（`reply` / `complete` / `complete_with_limit`）签名与行为保持不动，继续供
//! 现有 `wxlink-assistant` 使用。本模块新增 [`ChatModel`] 端口：请求参数显式给出，
//! 返回**未经 `clean_reply` 截断**的原始聚合文本、`finish_reason` 与 `TokenUsage`，
//! 并支持 [`CancelFlag`] 取消、总时间预算和端点参数自适应。
//!
//! # 为什么 `ChatModel::complete` 是同步阻塞 trait
//!
//! 项目不引入 tokio 运行时；调用方（`wxlink-assistant` 的 `LlmRunner` / bot worker）
//! 本来就在自己的工作线程里跑，同步阻塞 + `CancelFlag` 协作取消最简单，也不会
//! 因为跨线程关闭 WinHTTP 句柄触发微软文档明确警告的同步请求竞态。

use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{self, HttpError, HttpErrorKind};
use crate::llm::{ChatMessage, Client, ToolCall, ToolDefinition, ToolFunctionCall};

/// 协作式取消标志：原子位负责无锁快速查询，互斥锁 + 条件变量负责立即唤醒退避等待。
///
/// # 为什么需要条件变量
///
/// 退避等待（如 429 短等待、重试前退避）若用 `thread::sleep` 睡几十秒，
/// 用户点了停止也得干等。用 `Condvar::wait_timeout` 睡眠时，`cancel()` 里
/// `notify_all()` 能立刻把它叫醒。
#[derive(Debug, Clone)]
pub struct CancelFlag {
    inner: Arc<CancelInner>,
}

#[derive(Debug)]
struct CancelInner {
    cancelled: AtomicBool,
    lock: Mutex<()>,
    cv: Condvar,
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelFlag {
    /// 新建一个未取消的标志。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                lock: Mutex::new(()),
                cv: Condvar::new(),
            }),
        }
    }

    /// 置位取消标志并唤醒所有正在 `wait_timeout` 的线程（幂等）。
    pub fn cancel(&self) {
        // 置位放在持锁区间内，防止「检查谓词通过后、进入 wait 前」取消恰好发生而错过唤醒。
        let guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.cv.notify_all();
        drop(guard);
    }

    /// 当前是否已被取消（不阻塞，供网络读取循环轮询）。
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// 最多阻塞等待 `dur`；若被取消立即唤醒并返回 `true`，超时未被取消返回 `false`。
    ///
    /// 能处理虚假唤醒：每次醒来都重新检查取消标志与真实经过时间。
    pub fn wait_timeout(&self, dur: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let start = Instant::now();
        let mut guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.inner.cancelled.load(Ordering::SeqCst) {
                return true;
            }
            let elapsed = start.elapsed();
            if elapsed >= dur {
                return false;
            }
            let remaining = dur - elapsed;
            let (g, _) = self
                .inner
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }
}

/// 模型调用 token 用量（含可选缓存命中/未命中字段）。
///
/// 所有字段都容忍缺失：上游没给 `usage` 时上层按 `None` 处理，
/// 给了 `usage` 但少某个字段时按 `0` / `None` 填充而不是解析失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    /// 缓存命中 token（兼容 DeepSeek 的 `prompt_cache_hit_tokens` 命名）。
    #[serde(default, alias = "prompt_cache_hit_tokens")]
    pub cache_hit_tokens: Option<u64>,
    /// 缓存未命中 token（兼容 DeepSeek 的 `prompt_cache_miss_tokens` 命名）。
    #[serde(default, alias = "prompt_cache_miss_tokens")]
    pub cache_miss_tokens: Option<u64>,
}

/// 一次模型调用的显式请求参数。
///
/// `timeout_total` 是本次逻辑调用的总预算（含参数自适应重试），调用侧会夹到最小 1 秒。
/// 不直接 derive `Serialize`：`Duration` 的 serde 表示不是 OpenAI 协议格式，
/// 请求体由引擎显式组装成 JSON 对象，保证字段名与省略规则精确可控。
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    /// 模型名（空串时 `Client` 用配置里的默认模型兜底）。
    pub model: String,
    /// 已组装好的消息列表（调用方负责上下文与首条 system 约束）。
    pub messages: Vec<ChatMessage>,
    /// 最大生成 token 数。
    pub max_tokens: u32,
    /// 采样温度；`None` 时请求体**完全不带** `temperature` 字段。
    pub temperature: Option<f32>,
    /// 是否流式（代理通常硬性要求 `true`；非流式被拒时引擎会自动改回 `true` 重发）。
    pub stream: bool,
    /// JSON 输出模式：为 `true` 时带 `"response_format":{"type":"json_object"}`。
    pub json_mode: bool,
    /// 流式下是否请求末包返回 `usage`（带 `stream_options.include_usage`）。
    pub include_usage: bool,
    /// 核采样 `top_p`；`None` 时请求体完全不带该字段（兼容不支持 `top_p` 的端点默认行为）。
    pub top_p: Option<f32>,
    /// 话题重复惩罚 `presence_penalty`（-2.0~2.0）；`None` 时不带该字段。
    pub presence_penalty: Option<f32>,
    /// 端点返回 400 明确不支持图片输入时，是否自动剥离消息里的图片降级纯文本重试一次。
    pub strip_images_on_reject: bool,
    /// OpenAI 兼容工具定义（为空时不发送 `tools` 字段，与纯文本请求字节一致）。
    pub tools: Vec<ToolDefinition>,
    /// 工具选择策略（如 `Some("auto")`；`None` 或 `tools` 为空时不发送）。
    pub tool_choice: Option<String>,
    /// 端点返回 400 明确不支持 `tools` / function calling 时，是否自动剥离工具降级纯文本重试一次。
    pub strip_tools_on_reject: bool,
    /// 总时间预算。
    pub timeout_total: Duration,
}

/// 一次成功的模型调用结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResponse {
    /// 未经 `clean_reply` 截断或剥前缀的原始聚合文本（`reasoning_content` 不混入）。
    pub text: String,
    /// 模型给出的最后一个非 null `finish_reason`（如 `"stop"` / `"length"` / `"tool_calls"`）。
    pub finish_reason: Option<String>,
    /// 模型发起的工具调用列表（普通文本回复时为空）。
    pub tool_calls: Vec<ToolCall>,
    /// 服务端返回的 token 用量；未提供时为 `None`。
    pub usage: Option<TokenUsage>,
    /// 从进入本次逻辑调用到返回的耗时（毫秒，含自适应重试）。
    pub elapsed_ms: u64,
    /// 携带正文内容的流式分片数（非流式成功时为 1）。
    pub chunks: usize,
}

/// 结构化的模型调用错误。
///
/// 所有携带文本的变体在引擎内构造时都已去掉 API key 与 `Bearer` 凭证，且把服务端
/// 响应片段限制在 200 字符以内，避免上游回显请求头时把密钥写进日志或 UI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    /// 401 / 403：密钥无效、过期或无权限。
    Auth,
    /// 429：限流，附带可选的服务端建议等待时间。
    RateLimited {
        /// `Retry-After` 解析出的秒数；没有则 `None`。
        retry_after: Option<Duration>,
    },
    /// 上下文超出模型窗口。
    ContextLengthExceeded,
    /// 内容被安全审核策略拦截。
    ContentFiltered,
    /// 参数错误（非瞬态，不应盲目重试）。
    BadRequest {
        /// 脱敏并截断后的错误说明。
        message: String,
    },
    /// 超过总时间预算或读超时。
    Timeout,
    /// 连接阶段失败或网络读写错误。
    Transport {
        /// 脱敏后的网络错误说明。
        message: String,
    },
    /// 服务端非 2xx 错误（无法归入上述具体类别时）。
    Server {
        /// HTTP 状态码。
        status: u16,
        /// 脱敏并截断后的错误说明。
        message: String,
    },
    /// 被调用方通过 `CancelFlag` 取消。
    Cancelled,
    /// 响应不是可解析的模型输出（如 200 但非 JSON、缺少 choices、正文为空）。
    InvalidResponse {
        /// 脱敏后的说明。
        message: String,
    },
}

impl LlmError {
    /// 稳定的机器可读失败代码（日志、指标与上层 `FailureKind` 对齐用，不随文案修改而变）。
    pub fn failure_kind(&self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimited { .. } => "rate_limit",
            Self::ContextLengthExceeded => "context_length",
            Self::ContentFiltered => "content_filter",
            Self::BadRequest { .. } => "bad_request",
            Self::Timeout => "timeout",
            Self::Transport { .. } => "network",
            Self::Server { .. } => "server",
            Self::Cancelled => "cancelled",
            Self::InvalidResponse { .. } => "invalid_response",
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth => write!(f, "模型密钥无效或无权限（401/403），请检查 api_key 配置"),
            Self::RateLimited {
                retry_after: Some(d),
            } => write!(f, "模型请求过于频繁（429），请约 {} 秒后重试", d.as_secs()),
            Self::RateLimited { retry_after: None } => {
                write!(f, "模型请求过于频繁（429），请稍后重试")
            }
            Self::ContextLengthExceeded => {
                write!(f, "上下文长度超出模型窗口限制，请缩短历史消息后重试")
            }
            Self::ContentFiltered => write!(f, "内容被模型安全审核策略拦截"),
            Self::BadRequest { message } => write!(f, "模型请求参数错误：{message}"),
            Self::Timeout => write!(f, "模型请求超时，请稍后重试"),
            Self::Transport { message } => write!(f, "模型网络连接失败：{message}"),
            Self::Server { status, message } if *status == 0 => {
                write!(f, "模型服务端返回错误：{message}")
            }
            Self::Server { status, message } => {
                write!(f, "模型服务端错误（HTTP {status}）：{message}")
            }
            Self::Cancelled => write!(f, "模型请求已取消"),
            Self::InvalidResponse { message } => write!(f, "模型响应格式无效：{message}"),
        }
    }
}

impl std::error::Error for LlmError {}

/// 模型同步调用端口：由调用方工作线程执行，实现方必须响应 `cancel`。
///
/// 请求按借用传入：历史消息与 base64 图片体积大，调用方重试与主备切换不应整份深拷贝。
pub trait ChatModel: Send + Sync {
    /// 执行一次模型调用；成功返回原始聚合文本与用量，失败返回结构化 [`LlmError`]。
    fn complete(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, LlmError>;
}

/// 把字符串中的 API key 与 `Bearer <token>` 凭证全部替换为占位符。
///
/// 为什么既要替换已知 key 又要扫 `Bearer`：上游网关报错时有时回显请求头，
/// 可能回显我们发的 key，也可能回显它自己上游的 Bearer token，两种都不能进错误文本。
fn redact_secrets(text: &str, secret: &str) -> String {
    let mut s = text.to_string();
    let trimmed = secret.trim();
    if trimmed.len() >= 4 {
        s = s.replace(trimmed, "[REDACTED]");
    }
    if secret.len() >= 4 && secret != trimmed {
        s = s.replace(secret, "[REDACTED]");
    }

    // ASCII 小写化不改变字节偏移，所以可以在 lower 里找位置、回原文切片。
    let lower = s.to_ascii_lowercase();
    let needle = "bearer";
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    let bytes = s.as_bytes();
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        // 避免误伤 "remember..." 之类含 bearer 子串的词：前一个字符不能是字母数字。
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            out.push_str(&s[cursor..start + needle.len()]);
            cursor = start + needle.len();
            continue;
        }
        let after_word = start + needle.len();
        let mut p = after_word;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p == after_word || p >= bytes.len() {
            // 不是 "Bearer <token>" 形式，原样保留该词继续往后扫。
            out.push_str(&s[cursor..after_word]);
            cursor = after_word;
            continue;
        }
        let token_start = p;
        while p < bytes.len()
            && (bytes[p].is_ascii_alphanumeric()
                || matches!(bytes[p], b'.' | b'-' | b'_' | b'~' | b'+' | b'/' | b'='))
        {
            p += 1;
        }
        if p > token_start {
            out.push_str(&s[cursor..start]);
            out.push_str("Bearer [REDACTED]");
            cursor = p;
        } else {
            out.push_str(&s[cursor..after_word]);
            cursor = after_word;
        }
    }
    out.push_str(&s[cursor..]);
    out
}

/// 单行化 + 脱敏 + 按字符截断到最多 200 字符。
fn clean_excerpt(raw: &str, secret: &str) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_secrets(&flat, secret);
    redacted.chars().take(200).collect()
}

fn error_value_detail(err: &Value) -> String {
    if let Some(s) = err.as_str() {
        return s.to_string();
    }
    if let Some(obj) = err.as_object() {
        if let Some(m) = obj.get("message").and_then(|v| v.as_str()) {
            return m.to_string();
        }
        if let Some(c) = obj.get("code") {
            if let Some(s) = c.as_str() {
                return s.to_string();
            }
            if !c.is_null() {
                return c.to_string();
            }
        }
        if let Some(t) = obj.get("type").and_then(|v| v.as_str()) {
            return t.to_string();
        }
    }
    err.to_string()
}

fn append_stream_delta(acc: &mut String, delta: &str, max_bytes: usize) -> bool {
    if acc.len().saturating_add(delta.len()) > max_bytes {
        return false;
    }
    acc.push_str(delta);
    true
}

fn is_error_present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(false)) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

fn body_excerpt(body: &str, secret: &str) -> String {
    let raw = match serde_json::from_str::<Value>(body) {
        Ok(v) => {
            if is_error_present(v.get("error")) {
                v.get("error")
                    .map(error_value_detail)
                    .unwrap_or_else(|| v.to_string())
            } else if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
                m.to_string()
            } else {
                v.to_string()
            }
        }
        Err(_) => body.to_string(),
    };
    clean_excerpt(&raw, secret)
}

fn has_context_keyword(lower: &str) -> bool {
    lower.contains("context_length")
        || lower.contains("maximum context")
        || lower.contains("too many tokens")
        || lower.contains("context window")
}

/// 审核关键字保守匹配：不把普通的 `bad_request` 误判成内容审核。
fn has_filter_keyword(lower: &str) -> bool {
    lower.contains("content_filter")
        || lower.contains("content management policy")
        || lower.contains("content_policy_violation")
}

fn is_max_tokens_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && lower.contains("max_tokens")
        && (lower.contains("unsupported")
            || lower.contains("max_completion_tokens")
            || lower.contains("does not support")
            || lower.contains("not support"))
}

fn is_temperature_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && lower.contains("temperature")
        && (lower.contains("unsupported")
            || lower.contains("only default")
            || lower.contains("not support"))
}

fn is_image_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && !lower.contains("context_length")
        && !lower.contains("context length")
        && (lower.contains("image")
            || lower.contains("vision")
            || lower.contains("multimodal")
            || lower.contains("modalit"))
        && (lower.contains("not support")
            || lower.contains("unsupported")
            || lower.contains("does not support")
            || lower.contains("not allowed")
            || lower.contains("invalid")
            || lower.contains("unknown")
            || lower.contains("only text")
            || lower.contains("text only"))
}

fn is_top_p_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && lower.contains("top_p")
        && (lower.contains("unsupported")
            || lower.contains("not support")
            || lower.contains("unknown")
            || lower.contains("extra")
            || lower.contains("not allowed"))
}

fn is_presence_penalty_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && lower.contains("presence_penalty")
        && (lower.contains("unsupported")
            || lower.contains("not support")
            || lower.contains("unknown")
            || lower.contains("extra")
            || lower.contains("not allowed"))
}

fn is_non_stream_rejection(status: u16, lower: &str) -> bool {
    (400..500).contains(&status)
        && (lower.contains("non-stream")
            || lower.contains("non stream")
            || lower.contains("stream is required")
            || lower.contains("streaming is required"))
}

/// 非 2xx HTTP 响应的错误分类（HTTP 状态码优先，响应体关键字辅助）。
fn classify_http_error(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
    secret: &str,
) -> LlmError {
    if status == 401 || status == 403 {
        return LlmError::Auth;
    }
    if status == 429 {
        return LlmError::RateLimited { retry_after };
    }
    let lower = body.to_ascii_lowercase();
    if has_context_keyword(&lower) {
        return LlmError::ContextLengthExceeded;
    }
    if has_filter_keyword(&lower) {
        return LlmError::ContentFiltered;
    }
    if status == 400
        && (lower.contains("response_format")
            || is_max_tokens_rejection(status, &lower)
            || is_temperature_rejection(status, &lower))
    {
        // 自适应已经调整过仍被拒的参数错误，按 BadRequest 交还上层，不再当作 5xx 重试。
        return LlmError::BadRequest {
            message: body_excerpt(body, secret),
        };
    }
    LlmError::Server {
        status,
        message: body_excerpt(body, secret),
    }
}

/// 流内 `error` 对象（或 200 响应体里的 `error` 字段）的错误分类。
fn classify_error_value(err: &Value, secret: &str) -> LlmError {
    let detail_raw = error_value_detail(err);
    let code_text = err
        .get("code")
        .map(|c| {
            c.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| c.to_string())
        })
        .unwrap_or_default();
    let type_text = err
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let hay = format!("{detail_raw} {code_text} {type_text}").to_ascii_lowercase();

    let status_opt = err
        .get("status")
        .and_then(|v| v.as_u64())
        .or_else(|| err.get("status_code").and_then(|v| v.as_u64()))
        .or_else(|| err.get("code").and_then(|v| v.as_u64()))
        .filter(|s| (100..=599).contains(s))
        .map(|s| s as u16);

    if matches!(status_opt, Some(401 | 403)) {
        return LlmError::Auth;
    }
    let retry_after = err
        .get("retry_after")
        .and_then(|v| v.as_u64())
        .map(Duration::from_secs);
    if status_opt == Some(429) {
        return LlmError::RateLimited { retry_after };
    }
    if has_context_keyword(&hay) {
        return LlmError::ContextLengthExceeded;
    }
    if has_filter_keyword(&hay) {
        return LlmError::ContentFiltered;
    }
    if hay.contains("rate_limit") || hay.contains("rate limit") || hay.contains("too many requests")
    {
        return LlmError::RateLimited { retry_after };
    }
    if hay.contains("invalid_api_key")
        || hay.contains("invalid api key")
        || hay.contains("incorrect api key")
        || hay.contains("unauthorized")
    {
        return LlmError::Auth;
    }
    let message = clean_excerpt(&detail_raw, secret);
    if let Some(st) = status_opt {
        if st >= 500 {
            return LlmError::Server {
                status: st,
                message,
            };
        }
    }
    // 流内错误通常代表本次请求被模型侧拒绝（非网络瞬断），交给上层按非重试错误处理，
    // 避免把同一条有问题的请求再发一遍造成二次计费。
    LlmError::BadRequest { message }
}

fn map_network_http_err(he: &HttpError, cancel: &CancelFlag, secret: &str) -> LlmError {
    if cancel.is_cancelled() || he.kind == HttpErrorKind::Cancelled {
        return LlmError::Cancelled;
    }
    if he.kind == HttpErrorKind::Timeout {
        return LlmError::Timeout;
    }
    let message = clean_excerpt(&he.message, secret);
    LlmError::Transport {
        message: if message.is_empty() {
            "网络请求失败".to_string()
        } else {
            message
        },
    }
}

fn parse_token_usage(v: &Value) -> TokenUsage {
    fn get_u64(v: &Value, key: &str) -> Option<u64> {
        let field = v.get(key)?;
        if let Some(n) = field.as_u64() {
            return Some(n);
        }
        field
            .as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    }

    TokenUsage {
        prompt_tokens: get_u64(v, "prompt_tokens").unwrap_or(0),
        completion_tokens: get_u64(v, "completion_tokens").unwrap_or(0),
        cache_hit_tokens: get_u64(v, "cache_hit_tokens")
            .or_else(|| get_u64(v, "prompt_cache_hit_tokens")),
        cache_miss_tokens: get_u64(v, "cache_miss_tokens")
            .or_else(|| get_u64(v, "prompt_cache_miss_tokens")),
    }
}

fn extract_usage(v: &Value) -> Option<TokenUsage> {
    v.get("usage")
        .filter(|u| u.is_object() && !u.is_null())
        .map(parse_token_usage)
}

/// SSE 单包只反序列化用到的字段：正文与 finish_reason 用 Cow 借用原切片，遇到换行或 Unicode 转义时 serde 自动转为 Owned。
/// `error`/`usage` 只在错误包与末包出现，保留 `Value` 以原样复用现有错误与用量判定规则（`error: null`、`{}` 等语义不变）。
#[derive(Deserialize)]
struct SseChunk<'a> {
    error: Option<Value>,
    usage: Option<Value>,
    #[serde(borrow)]
    choices: Option<Vec<SseChoice<'a>>>,
}

#[derive(Deserialize)]
struct SseChoice<'a> {
    #[serde(borrow)]
    delta: Option<SseDelta<'a>>,
    #[serde(borrow)]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct SseDelta<'a> {
    #[serde(borrow)]
    content: Option<Cow<'a, str>>,
    tool_calls: Option<Vec<SseToolCallDelta>>,
}

#[derive(Deserialize)]
struct SseToolCallDelta {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<SseToolFnDelta>,
}

#[derive(Deserialize)]
struct SseToolFnDelta {
    name: Option<String>,
    arguments: Option<String>,
}

/// 单轮流式工具调用参数总字节上限，防止异常上游无限吐垃圾参数占满内存。
const MAX_TOOL_ARGS_BYTES: usize = 256 * 1024;
/// 单轮最多累积的工具调用槽位数。
const MAX_TOOL_CALL_SLOTS: usize = 16;

fn merge_tool_call_deltas(
    slots: &mut Vec<ToolCall>,
    deltas: &[SseToolCallDelta],
    total_bytes: &mut usize,
) -> Result<(), LlmError> {
    for d in deltas {
        if d.index >= MAX_TOOL_CALL_SLOTS {
            return Err(LlmError::InvalidResponse {
                message: format!("模型单轮工具调用数量超过安全上限 {MAX_TOOL_CALL_SLOTS}"),
            });
        }
        while slots.len() <= d.index {
            slots.push(ToolCall {
                id: String::new(),
                kind: "function".to_string(),
                function: ToolFunctionCall {
                    name: String::new(),
                    arguments: String::new(),
                },
            });
        }
        let slot = &mut slots[d.index];
        if let Some(id) = d.id.as_deref().filter(|s| !s.is_empty()) {
            slot.id.push_str(id);
        }
        if let Some(kind) = d.kind.as_deref().filter(|s| !s.is_empty()) {
            slot.kind = kind.to_string();
        }
        if let Some(f) = &d.function {
            if let Some(name) = f.name.as_deref().filter(|s| !s.is_empty()) {
                slot.function.name.push_str(name);
            }
            if let Some(args) = f.arguments.as_deref() {
                let next = total_bytes.saturating_add(args.len());
                if next > MAX_TOOL_ARGS_BYTES {
                    return Err(LlmError::InvalidResponse {
                        message: format!(
                            "模型工具调用参数超过 {} KiB 安全上限，已中止",
                            MAX_TOOL_ARGS_BYTES / 1024
                        ),
                    });
                }
                *total_bytes = next;
                slot.function.arguments.push_str(args);
            }
        }
    }
    Ok(())
}

fn finalize_tool_calls(raw: Vec<ToolCall>) -> Vec<ToolCall> {
    raw.into_iter()
        .enumerate()
        .filter(|(_, tc)| !tc.function.name.trim().is_empty())
        .map(|(i, mut tc)| {
            if tc.id.trim().is_empty() {
                tc.id = format!("call_{i}");
            }
            if tc.kind.trim().is_empty() {
                tc.kind = "function".to_string();
            }
            tc
        })
        .collect()
}

fn parse_nonstream_tool_calls(msg: &Value) -> Vec<ToolCall> {
    let Some(arr) = msg.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len().min(MAX_TOOL_CALL_SLOTS));
    for (i, item) in arr.iter().take(MAX_TOOL_CALL_SLOTS).enumerate() {
        let Some(fn_obj) = item.get("function") else {
            continue;
        };
        let Some(name) = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("call_{i}"));
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("function")
            .to_string();
        let arguments = fn_obj
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("{}")
            .to_string();
        out.push(ToolCall {
            id,
            kind,
            function: ToolFunctionCall {
                name: name.to_string(),
                arguments,
            },
        });
    }
    out
}

fn is_tools_rejection(status: u16, lower: &str) -> bool {
    status == 400
        && (lower.contains("tool_choice")
            || lower.contains("tools")
            || lower.contains("function calling")
            || lower.contains("functions"))
        && (lower.contains("unsupported")
            || lower.contains("not support")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("invalid")
            || lower.contains("extra_forbidden"))
}

/// 参数自适应状态：最多做 2 次调整（最多 3 次 HTTP 请求），每项调整各自最多做一次。
struct AdjustState {
    stream: bool,
    use_max_completion_tokens: bool,
    omit_temperature: bool,
    omit_top_p: bool,
    omit_presence_penalty: bool,
    omit_images: bool,
    omit_tools: bool,
    json_mode: bool,
    tried_nonstream: bool,
    tried_max_tokens: bool,
    tried_temperature: bool,
    tried_top_p: bool,
    tried_presence_penalty: bool,
    tried_strip_images: bool,
    tried_strip_tools: bool,
    tried_json_mode: bool,
    count: u8,
}

impl AdjustState {
    fn new(req: &CompletionRequest) -> Self {
        Self {
            stream: req.stream,
            use_max_completion_tokens: false,
            omit_temperature: false,
            omit_top_p: false,
            omit_presence_penalty: false,
            omit_images: false,
            omit_tools: false,
            json_mode: req.json_mode,
            tried_nonstream: false,
            tried_max_tokens: false,
            tried_temperature: false,
            tried_top_p: false,
            tried_presence_penalty: false,
            tried_strip_images: false,
            tried_strip_tools: false,
            tried_json_mode: false,
            count: 0,
        }
    }

    /// 根据本次 4xx 响应判断是否需要做下一项尚未尝试的参数调整；返回 `true` 表示已改参数应重发。
    ///
    /// 调整顺序遵循「平台兼容类优先（流式/token字段），采样参数其次」：
    /// `top_p` / `presence_penalty` 最多各剥离一次，总计仍受 `count < 3` 限制防无限重试。
    fn try_adjust(&mut self, status: u16, lower: &str, req: &CompletionRequest) -> bool {
        if self.count >= 2 {
            return false;
        }
        // ① 非流式不被支持 → 改流式
        if !self.stream && !self.tried_nonstream && is_non_stream_rejection(status, lower) {
            self.stream = true;
            self.tried_nonstream = true;
            self.count += 1;
            return true;
        }
        // ② max_tokens 被拒 → 改 max_completion_tokens
        if !self.use_max_completion_tokens
            && !self.tried_max_tokens
            && is_max_tokens_rejection(status, lower)
        {
            self.use_max_completion_tokens = true;
            self.tried_max_tokens = true;
            self.count += 1;
            return true;
        }
        // ③ temperature 被拒 → 省略 temperature（本来就没传时不做无效重发）
        if !self.omit_temperature
            && !self.tried_temperature
            && req.temperature.is_some()
            && is_temperature_rejection(status, lower)
        {
            self.omit_temperature = true;
            self.tried_temperature = true;
            self.count += 1;
            return true;
        }
        // ③b 部分模型/代理禁传 top_p 或 presence_penalty：剥离后重试（不盲改 temperature 以免复读）
        if !self.omit_top_p
            && !self.tried_top_p
            && req.top_p.is_some()
            && is_top_p_rejection(status, lower)
        {
            self.omit_top_p = true;
            self.tried_top_p = true;
            self.count += 1;
            return true;
        }
        if !self.omit_presence_penalty
            && !self.tried_presence_penalty
            && req.presence_penalty.is_some()
            && is_presence_penalty_rejection(status, lower)
        {
            self.omit_presence_penalty = true;
            self.tried_presence_penalty = true;
            self.count += 1;
            return true;
        }
        // ④ 端点明确不支持图片输入且允许降级：剥离图片只发文本重试一次（不改 system 文本，模型仍知道对方发了图）
        if !self.omit_images
            && !self.tried_strip_images
            && req.strip_images_on_reject
            && req.messages.iter().any(|m| !m.images.is_empty())
            && is_image_rejection(status, lower)
        {
            self.omit_images = true;
            self.tried_strip_images = true;
            self.count += 1;
            return true;
        }
        // ⑤b 端点明确不支持 tools / function calling 且允许降级：剥离工具只发纯对话重试一次
        if !self.omit_tools
            && !self.tried_strip_tools
            && req.strip_tools_on_reject
            && !req.tools.is_empty()
            && is_tools_rejection(status, lower)
        {
            self.omit_tools = true;
            self.tried_strip_tools = true;
            self.count += 1;
            return true;
        }
        // ⑤ json_mode（response_format）被拒 → 关闭 json_mode
        if self.json_mode
            && !self.tried_json_mode
            && status == 400
            && lower.contains("response_format")
        {
            self.json_mode = false;
            self.tried_json_mode = true;
            self.count += 1;
            return true;
        }
        false
    }
}

fn build_request_body(
    fallback_model: &str,
    req: &CompletionRequest,
    adj: &AdjustState,
) -> Result<String, LlmError> {
    use serde::ser::{SerializeSeq, SerializeStruct};
    use serde::Serialize;

    const STRIPPED_IMAGE_NOTE: &str = "\n（系统提示：模型接口不支持图片输入，本条原本附带的图片已被移除；你当前看不到任何图片画面，请勿描述或编造图片内容。）";

    struct PlainMsg<'a> {
        msg: &'a ChatMessage,
        images_stripped: bool,
    }
    impl Serialize for PlainMsg<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut st = serializer.serialize_struct("ChatMessage", 2)?;
            st.serialize_field("role", &self.msg.role)?;
            if self.images_stripped {
                let content = format!("{}{STRIPPED_IMAGE_NOTE}", self.msg.content);
                st.serialize_field("content", &content)?;
            } else {
                st.serialize_field("content", &self.msg.content)?;
            }
            st.end()
        }
    }

    struct MsgsSer<'a> {
        list: &'a [ChatMessage],
        strip: bool,
    }
    impl Serialize for MsgsSer<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.list.len()))?;
            for m in self.list {
                if self.strip {
                    seq.serialize_element(&PlainMsg {
                        msg: m,
                        images_stripped: !m.images.is_empty(),
                    })?;
                } else {
                    seq.serialize_element(m)?;
                }
            }
            seq.end()
        }
    }

    #[derive(Serialize)]
    struct JsonObjFormat {
        #[serde(rename = "type")]
        kind: &'static str,
    }
    #[derive(Serialize)]
    struct StreamOpts {
        include_usage: bool,
    }

    let model = if req.model.trim().is_empty() {
        fallback_model
    } else {
        req.model.as_str()
    };

    let max_completion_tokens = if adj.use_max_completion_tokens {
        Some(req.max_tokens)
    } else {
        None
    };
    let max_tokens = if adj.use_max_completion_tokens {
        None
    } else {
        Some(req.max_tokens)
    };
    let temperature = if !adj.omit_temperature {
        req.temperature.filter(|t| t.is_finite())
    } else {
        None
    };
    let top_p = if !adj.omit_top_p {
        req.top_p.filter(|t| t.is_finite())
    } else {
        None
    };
    let presence_penalty = if !adj.omit_presence_penalty {
        req.presence_penalty.filter(|p| p.is_finite())
    } else {
        None
    };
    let response_format = if adj.json_mode {
        Some(JsonObjFormat {
            kind: "json_object",
        })
    } else {
        None
    };
    let stream_options = if req.include_usage && adj.stream {
        Some(StreamOpts {
            include_usage: true,
        })
    } else {
        None
    };

    let tools = if !adj.omit_tools && !req.tools.is_empty() {
        Some(req.tools.as_slice())
    } else {
        None
    };
    let tool_choice = if tools.is_some() {
        req.tool_choice.as_deref()
    } else {
        None
    };

    #[derive(Serialize)]
    struct Body<'a> {
        model: &'a str,
        messages: MsgsSer<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_completion_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        top_p: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        presence_penalty: Option<f32>,
        stream: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        response_format: Option<JsonObjFormat>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream_options: Option<StreamOpts>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tools: Option<&'a [ToolDefinition]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<&'a str>,
    }

    serde_json::to_string(&Body {
        model,
        messages: MsgsSer {
            list: &req.messages,
            strip: adj.omit_images,
        },
        max_completion_tokens,
        max_tokens,
        temperature,
        top_p,
        presence_penalty,
        stream: adj.stream,
        response_format,
        stream_options,
        tools,
        tool_choice,
    })
    .map_err(|e| LlmError::InvalidResponse {
        message: format!("请求体序列化失败: {e}"),
    })
}
impl Client {
    /// 新引擎的统一入口：支持取消、总预算、SSE/非流式解析与参数自适应。
    pub(crate) fn complete_model(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        // 总预算在调用侧夹到最小 1 秒（协议与 runner 约定）。
        let total_budget = req.timeout_total.max(Duration::from_secs(1));
        let started = Instant::now();
        let endpoint = self.chat_endpoint();
        let key = self.resolved_api_key();
        let token = if key.trim().is_empty() {
            None
        } else {
            Some(key)
        };
        let mut adj = AdjustState::new(req);

        loop {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let remaining = total_budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(LlmError::Timeout);
            }
            let body = build_request_body(self.default_model_name(), req, &adj)?;

            if adj.stream {
                let mut acc = String::new();
                let mut chunks = 0usize;
                let mut finish_reason: Option<String> = None;
                let mut usage: Option<TokenUsage> = None;
                let mut stream_err: Option<LlmError> = None;
                let mut tool_slots: Vec<ToolCall> = Vec::new();
                let mut tool_args_bytes = 0usize;

                let res = http::post_sse(&endpoint, token, &body, remaining, &cancel, |data| {
                    // 非 JSON 行（心跳等）忽略，不中断流。
                    let Ok(chunk) = serde_json::from_str::<SseChunk<'_>>(data) else {
                        return Ok(true);
                    };
                    if is_error_present(chunk.error.as_ref()) {
                        let err_val = chunk.error.as_ref().unwrap_or(&Value::Null);
                        stream_err = Some(classify_error_value(err_val, key));
                        return Ok(false);
                    }
                    // usage 必须在 choices 检查之前读：OpenAI 末包 usage 的 choices 是空数组 []。
                    if let Some(u) = chunk
                        .usage
                        .as_ref()
                        .filter(|u| u.is_object() && !u.is_null())
                        .map(parse_token_usage)
                    {
                        usage = Some(u);
                    }
                    if let Some(c0) = chunk.choices.as_ref().and_then(|c| c.first()) {
                        if let Some(fr) = c0.finish_reason.as_deref() {
                            finish_reason = Some(fr.to_string());
                        }
                        if let Some(delta) = c0.delta.as_ref() {
                            // 只拼 delta.content 字符串；reasoning_content 属于思考链，不混入回复正文。
                            if let Some(text) = delta.content.as_deref() {
                                if !append_stream_delta(&mut acc, text, http::MAX_STREAM_TEXT_BYTES)
                                {
                                    stream_err = Some(LlmError::InvalidResponse {
                                        message: format!(
                                            "模型流式输出超过 {} MiB 安全上限，已中止且不会发送截断内容",
                                            http::MAX_STREAM_TEXT_BYTES / 1024 / 1024
                                        ),
                                    });
                                    return Ok(false);
                                }
                                chunks += 1;
                            }
                            if let Some(tcs) = delta.tool_calls.as_deref() {
                                if let Err(e) = merge_tool_call_deltas(
                                    &mut tool_slots,
                                    tcs,
                                    &mut tool_args_bytes,
                                ) {
                                    stream_err = Some(e);
                                    return Ok(false);
                                }
                            }
                        }
                    }
                    Ok(true)
                });

                if let Err(he) = res {
                    if cancel.is_cancelled() || he.kind == HttpErrorKind::Cancelled {
                        return Err(LlmError::Cancelled);
                    }
                    if let Some(status) = he.status {
                        let lower = he.body.to_ascii_lowercase();
                        if adj.try_adjust(status, &lower, req) {
                            continue;
                        }
                        return Err(classify_http_error(status, &he.body, he.retry_after, key));
                    }
                    return Err(map_network_http_err(&he, &cancel, key));
                }

                if cancel.is_cancelled() {
                    return Err(LlmError::Cancelled);
                }
                if let Some(e) = stream_err {
                    return Err(e);
                }
                let tool_calls = finalize_tool_calls(tool_slots);
                if acc.trim().is_empty() && tool_calls.is_empty() {
                    return Err(LlmError::InvalidResponse {
                        message: "模型返回了空回复".to_string(),
                    });
                }
                return Ok(CompletionResponse {
                    text: acc,
                    finish_reason,
                    tool_calls,
                    usage,
                    elapsed_ms: elapsed_ms_of(started),
                    chunks,
                });
            }

            let resp = match http::post_collect(&endpoint, token, &body, remaining, &cancel) {
                Ok(r) => r,
                Err(he) => return Err(map_network_http_err(&he, &cancel, key)),
            };
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            if !(200..300).contains(&resp.status) {
                let lower = resp.body.to_ascii_lowercase();
                if adj.try_adjust(resp.status, &lower, req) {
                    continue;
                }
                return Err(classify_http_error(
                    resp.status,
                    &resp.body,
                    resp.retry_after,
                    key,
                ));
            }

            let v: Value = match serde_json::from_str(&resp.body) {
                Ok(v) => v,
                Err(_) => {
                    return Err(LlmError::InvalidResponse {
                        message: format!(
                            "非流式响应不是合法 JSON：{}",
                            body_excerpt(&resp.body, key)
                        ),
                    });
                }
            };
            if is_error_present(v.get("error")) {
                let err_val = v.get("error").unwrap_or(&Value::Null);
                return Err(classify_error_value(err_val, key));
            }
            let Some(c0) = v.get("choices").and_then(|c| c.get(0)) else {
                return Err(LlmError::InvalidResponse {
                    message: format!("非流式响应缺少 choices：{}", body_excerpt(&resp.body, key)),
                });
            };
            let msg_obj = c0.get("message").unwrap_or(&Value::Null);
            let text = msg_obj
                .get("content")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let tool_calls = parse_nonstream_tool_calls(msg_obj);
            if text.trim().is_empty() && tool_calls.is_empty() {
                return Err(LlmError::InvalidResponse {
                    message: "模型返回了空回复".to_string(),
                });
            }
            let finish_reason = c0
                .get("finish_reason")
                .and_then(|f| f.as_str())
                .map(str::to_string);
            let usage = extract_usage(&v);
            return Ok(CompletionResponse {
                text,
                finish_reason,
                tool_calls,
                usage,
                elapsed_ms: elapsed_ms_of(started),
                chunks: 1,
            });
        }
    }
}

fn elapsed_ms_of(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl ChatModel for Client {
    fn complete(
        &self,
        req: &CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, LlmError> {
        self.complete_model(req, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    fn client_for(base_url: &str, key: &str) -> Client {
        Client::new(crate::llm::LlmConfig {
            base_url: base_url.to_string(),
            api_key: key.to_string(),
            model: "test-model".into(),
            system_prompt: "你是测试助手".into(),
            max_tokens: 512,
            temperature: 0.7,
            timeout_secs: 30,
        })
        .expect("构造测试 Client")
    }

    fn base_req(stream: bool) -> CompletionRequest {
        CompletionRequest {
            model: "test-model".into(),
            messages: vec![ChatMessage::system("sys"), ChatMessage::user("你好")],
            max_tokens: 512,
            temperature: Some(0.7),
            stream,
            json_mode: false,
            include_usage: true,
            strip_images_on_reject: false,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p: None,
            presence_penalty: None,
            timeout_total: Duration::from_secs(10),
        }
    }

    fn accept_one(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).ok();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((s, _)) => {
                    // Windows 下 accept 出来的 socket 会继承监听 socket 的 nonblocking 标志；
                    // 测试读写逻辑按阻塞 + 读超时设计，必须显式切回阻塞模式。
                    s.set_nonblocking(false).ok();
                    s.set_nodelay(true).ok();
                    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                    return s;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "测试服务器 accept 超时");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept 失败: {e}"),
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).expect("读请求头");
            assert!(n > 0, "客户端在请求头完成前关闭连接");
            buf.extend_from_slice(&tmp[..n]);
            assert!(buf.len() < 2 * 1024 * 1024, "请求头异常过大");
        };
        let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut content_len = 0usize;
        for line in head_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let need = header_end + 4 + content_len;
        while buf.len() < need {
            let n = stream.read(&mut tmp).expect("读请求体");
            assert!(n > 0, "客户端在请求体完成前关闭连接");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body_str = String::from_utf8_lossy(&buf[header_end + 4..need]).into_owned();
        (head_str, body_str)
    }

    fn http_response(status_line: &str, extra_headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn sse_ok_response(text: &str) -> Vec<u8> {
        let chunk = serde_json::json!({
            "id": "ok",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
        });
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    type SeenRequests = Arc<Mutex<Vec<(String, String)>>>;

    fn spawn_script_server(
        responses: Vec<Vec<u8>>,
    ) -> (String, SeenRequests, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let addr = listener.local_addr().expect("读取监听地址");
        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            for resp in responses {
                let mut s = accept_one(&listener);
                let req = read_request(&mut s);
                seen_srv.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                s.write_all(&resp).expect("写测试响应");
                let _ = s.flush();
                drop(s);
            }
        });
        (format!("http://{addr}/v1"), seen, handle)
    }

    #[test]
    fn cancel_flag_wait_timeout_and_cross_thread_wakeup() {
        let f = CancelFlag::new();
        assert!(!f.is_cancelled());
        let t0 = Instant::now();
        assert!(!f.wait_timeout(Duration::from_millis(40)));
        assert!(t0.elapsed() >= Duration::from_millis(30));

        let c2 = f.clone();
        c2.cancel();
        assert!(f.is_cancelled());
        let t1 = Instant::now();
        assert!(
            f.wait_timeout(Duration::from_secs(5)),
            "已取消应立即返回 true"
        );
        assert!(t1.elapsed() < Duration::from_millis(200));

        let f3 = CancelFlag::new();
        let f4 = f3.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            f4.cancel();
        });
        let t2 = Instant::now();
        assert!(
            f3.wait_timeout(Duration::from_secs(10)),
            "等待期间取消必须被唤醒"
        );
        assert!(t2.elapsed() < Duration::from_secs(2));
        h.join().expect("取消线程退出");
    }

    #[test]
    fn failure_kind_codes_match_contract() {
        let cases = [
            (LlmError::Auth, "auth"),
            (LlmError::RateLimited { retry_after: None }, "rate_limit"),
            (LlmError::ContextLengthExceeded, "context_length"),
            (LlmError::ContentFiltered, "content_filter"),
            (
                LlmError::BadRequest {
                    message: "x".into(),
                },
                "bad_request",
            ),
            (LlmError::Timeout, "timeout"),
            (
                LlmError::Transport {
                    message: "x".into(),
                },
                "network",
            ),
            (
                LlmError::Server {
                    status: 500,
                    message: "x".into(),
                },
                "server",
            ),
            (LlmError::Cancelled, "cancelled"),
            (
                LlmError::InvalidResponse {
                    message: "x".into(),
                },
                "invalid_response",
            ),
        ];
        for (err, code) in cases {
            assert_eq!(err.failure_kind(), code);
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn redaction_strips_key_and_bearer_tokens() {
        let key = "sk-live-supersecret-999";
        let raw = format!(
            "错误回显 Bearer {key} 和裸 key={key} 以及另一个 Bearer abc.def.ghi 结束 {}",
            "很长".repeat(200)
        );
        let cleaned = clean_excerpt(&raw, key);
        assert!(!cleaned.contains(key), "不能泄露 API key: {cleaned}");
        assert!(
            !cleaned.contains("abc.def.ghi"),
            "不能泄露其它 Bearer token: {cleaned}"
        );
        assert!(
            cleaned.contains("[REDACTED]"),
            "应保留脱敏占位符: {cleaned}"
        );
        assert_eq!(cleaned.chars().count(), 200, "片段最多 200 字符");
    }

    #[test]
    fn sse_cross_packet_utf8_glue_usage_and_no_500_truncation() {
        // 开头故意带 clean_reply 会剥掉的「回复：」，验证 ChatModel 返回原始未截断文本。
        let expected = format!("回复：{}", "鲸鱼慢慢游过珊瑚海。".repeat(120));
        assert_eq!(expected.chars().count(), 1203);

        let chars: Vec<char> = expected.chars().collect();
        let mut sse = String::new();
        for piece in chars.chunks(11) {
            let part: String = piece.iter().collect();
            let line = serde_json::json!({
                "id": "c1",
                "choices": [{
                    "index": 0,
                    "delta": {"reasoning_content": "内部思考绝不能混入正文", "content": part},
                    "finish_reason": null
                }]
            });
            sse.push_str(&format!("data: {line}\r\n\r\n"));
        }
        sse.push_str(": keep-alive 注释心跳行\r\n\r\n");
        sse.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n");
        sse.push_str(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}],\"usage\":null}\n\n",
        );
        sse.push_str(
            "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":57,\"completion_tokens\":1234,\"prompt_cache_hit_tokens\":20,\"prompt_cache_miss_tokens\":37}}\n\n",
        );
        sse.push_str("data: [DONE]\n\n");
        // [DONE] 后的内容绝不应被读进来
        sse.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"DONE之后不应读到\"}}]}\n\n");
        let bytes = sse.into_bytes();

        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            let mut s = accept_one(&listener);
            let (head, body) = read_request(&mut s);
            let body_json: Value = serde_json::from_str(&body).expect("请求体是 JSON");
            tx.send((head, body_json)).ok();

            let headers =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            s.write_all(headers.as_bytes()).expect("写 SSE 响应头");
            s.flush().ok();

            // 混合「极窄切片切在 UTF-8 汉字中间」与「一次粘很多行」两种极端分包。
            let tiny = [1usize, 2, 4, 3, 7, 2, 15, 5];
            let mut pos = 0usize;
            let mut i = 0usize;
            while pos < bytes.len() {
                let step = if i < 120 {
                    tiny[i % tiny.len()]
                } else {
                    2048 // 大块粘包：一次写入包含多条完整 data 行
                };
                let end = (pos + step).min(bytes.len());
                if s.write_all(&bytes[pos..end]).is_err() {
                    break;
                }
                s.flush().ok();
                pos = end;
                i += 1;
                if i <= 120 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // 发完 [DONE] 后不马上关连接，验证客户端见到 [DONE] 即收工而不是干等 EOF。
            thread::sleep(Duration::from_millis(250));
        });

        let client = client_for(&format!("http://{addr}/v1"), "loopback-key");
        let req = base_req(true);
        let t0 = Instant::now();
        let resp = ChatModel::complete(&client, &req, CancelFlag::new()).expect("SSE 调用应成功");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "不应在 [DONE] 后等连接关闭超时"
        );

        assert_eq!(resp.text, expected, "必须完整还原原文且不截断/不剥前缀");
        assert!(
            !resp.text.contains("思考过程"),
            "reasoning_content 不能混入正文"
        );
        assert!(!resp.text.contains("DONE之后不应读到"));
        assert_eq!(
            resp.finish_reason.as_deref(),
            Some("stop"),
            "null finish_reason 不覆盖已记录值"
        );
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                prompt_tokens: 57,
                completion_tokens: 1234,
                cache_hit_tokens: Some(20),
                cache_miss_tokens: Some(37),
            })
        );
        assert!(resp.chunks > 50, "chunks 应记录正文分片数: {}", resp.chunks);

        let (head, body_json) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("收到服务端记录");
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer loopback-key"));
        assert_eq!(body_json["stream"], Value::Bool(true));
        assert_eq!(
            body_json["stream_options"]["include_usage"],
            Value::Bool(true)
        );

        srv.join().expect("服务端线程正常退出");
    }

    #[test]
    fn chunked_sse_handles_utf8_split_across_http_chunks() {
        let piece1 = "前半句：夜色温柔，";
        let piece2 = "后半句：鲸鱼入梦。";
        let expected = format!("{piece1}{piece2}");
        let sse = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices":[{"delta":{"content":piece1},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{"content":piece2},"finish_reason":"stop"}]})
        );
        let raw = sse.as_bytes();
        // 按 7 字节硬切：7 不是 3 的倍数，必切穿汉字 UTF-8 序列与 SSE 行边界。
        let mut encoded = Vec::new();
        let mut pos = 0usize;
        while pos < raw.len() {
            let end = (pos + 7).min(raw.len());
            encoded.extend_from_slice(format!("{:x}\r\n", end - pos).as_bytes());
            encoded.extend_from_slice(&raw[pos..end]);
            encoded.extend_from_slice(b"\r\n");
            pos = end;
        }
        encoded.extend_from_slice(b"0\r\n\r\n");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let mut s = accept_one(&listener);
            let _ = read_request(&mut s);
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            s.write_all(head.as_bytes()).unwrap();
            // 连 chunk 长度行也按 5 字节切片发，测试 chunk 头跨包解析。
            for part in encoded.chunks(5) {
                if s.write_all(part).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        });

        let client = client_for(&format!("http://{addr}/v1"), "k");
        let resp = ChatModel::complete(&client, &base_req(true), CancelFlag::new())
            .expect("chunked SSE 应成功");
        assert_eq!(resp.text, expected);
        assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
        assert!(!resp.text.contains('\u{FFFD}'));
        srv.join().unwrap();
    }

    #[test]
    fn http_error_statuses_classify_and_never_leak_api_key() {
        let key = "sk-super-secret-key-abcdef";
        let leak_body = serde_json::json!({
            "error": {
                "message": format!(
                    "response_format rejected because Authorization: Bearer {key} leaked {}",
                    "填充".repeat(150)
                )
            }
        })
        .to_string();
        let responses = vec![
            http_response(
                "429 Too Many Requests",
                "Retry-After: 7\r\n",
                r#"{"error":{"message":"slow down"}}"#,
            ),
            http_response(
                "401 Unauthorized",
                "",
                r#"{"error":{"message":"invalid api key"}}"#,
            ),
            http_response("403 Forbidden", "", r#"{"error":{"message":"forbidden"}}"#),
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#,
            ),
            http_response("400 Bad Request", "", &leak_body),
            http_response(
                "503 Service Unavailable",
                "",
                r#"{"error":{"message":"upstream busy"}}"#,
            ),
        ];
        let (base_url, _seen, handle) = spawn_script_server(responses);
        let client = client_for(&base_url, key);

        let e1 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(
            e1,
            LlmError::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            },
            "{e1:?}"
        );

        let e2 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(e2, LlmError::Auth);

        let e3 = ChatModel::complete(&client, &base_req(false), CancelFlag::new()).unwrap_err();
        assert_eq!(e3, LlmError::Auth);

        let e4 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(e4, LlmError::ContextLengthExceeded);

        // json_mode=false 时 response_format 不触发参数调整，直接归为 BadRequest 并检查脱敏。
        let mut r5 = base_req(true);
        r5.json_mode = false;
        let e5 = ChatModel::complete(&client, &r5, CancelFlag::new()).unwrap_err();
        match &e5 {
            LlmError::BadRequest { message } => {
                assert!(
                    message.chars().count() <= 200,
                    "message 超长: {}",
                    message.chars().count()
                );
                assert!(!message.contains(key), "message 泄露了 API key: {message}");
                assert!(
                    !message.contains("Bearer sk-"),
                    "message 泄露了 Bearer 凭证: {message}"
                );
            }
            other => panic!("期望 BadRequest，实际 {other:?}"),
        }
        assert!(!e5.to_string().contains(key), "Display 不能含 key: {e5}");

        let e6 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(
            e6,
            LlmError::Server {
                status: 503,
                message: "upstream busy".into()
            }
        );

        handle.join().expect("服务端处理完 6 个请求");
    }

    #[test]
    fn non_stream_rejected_auto_switches_to_stream() {
        let responses = vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"Non-stream chat request is currently not supported"}}"#,
            ),
            sse_ok_response("自动切回流式成功"),
        ];
        let (base_url, seen, handle) = spawn_script_server(responses);
        let client = client_for(&base_url, "k");
        let mut req = base_req(false);
        req.timeout_total = Duration::from_secs(5);
        let resp = ChatModel::complete(&client, &req, CancelFlag::new()).expect("应自适应重发成功");
        assert_eq!(resp.text, "自动切回流式成功");

        handle.join().expect("服务端恰好处理 2 次请求");
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2, "应只重发一次");
        let b1: Value = serde_json::from_str(&reqs[0].1).unwrap();
        let b2: Value = serde_json::from_str(&reqs[1].1).unwrap();
        assert_eq!(
            b1["stream"],
            Value::Bool(false),
            "第一次应发送 stream:false"
        );
        assert_eq!(b2["stream"], Value::Bool(true), "第二次应发送 stream:true");
    }

    #[test]
    fn non_stream_json_response_parses_content_finish_and_usage() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"非流式完整文本"},"finish_reason":"length"}],"usage":{"prompt_tokens":11,"completion_tokens":29}}"#;
        let responses = vec![http_response("200 OK", "", body)];
        let (base_url, seen, handle) = spawn_script_server(responses);
        let client = client_for(&base_url, "k");
        let mut req = base_req(false);
        req.temperature = None;
        let resp = ChatModel::complete(&client, &req, CancelFlag::new()).expect("非流式成功解析");
        assert_eq!(resp.text, "非流式完整文本");
        assert_eq!(resp.finish_reason.as_deref(), Some("length"));
        assert_eq!(
            resp.usage.map(|u| (u.prompt_tokens, u.completion_tokens)),
            Some((11, 29))
        );
        handle.join().unwrap();
        let reqs = seen.lock().unwrap();
        let sent: Value = serde_json::from_str(&reqs[0].1).unwrap();
        assert_eq!(sent["stream"], Value::Bool(false));
        assert!(
            sent.get("temperature").is_none(),
            "temperature 为 None 时请求体不得带该字段"
        );
    }

    #[test]
    fn temperature_max_tokens_and_json_mode_adaptation() {
        // A: temperature 被拒 → 去掉 temperature 重发成功
        let (u1, seen1, h1) = spawn_script_server(vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"Unsupported parameter: temperature is not supported with this model"}}"#,
            ),
            sse_ok_response("温度自适应成功"),
        ]);
        let c1 = client_for(&u1, "k");
        let mut r1 = base_req(true);
        r1.temperature = Some(0.85);
        let out1 = ChatModel::complete(&c1, &r1, CancelFlag::new()).expect("温度降级成功");
        assert_eq!(out1.text, "温度自适应成功");
        h1.join().unwrap();
        {
            let reqs = seen1.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let b1: Value = serde_json::from_str(&reqs[0].1).unwrap();
            let b2: Value = serde_json::from_str(&reqs[1].1).unwrap();
            assert!(b1.get("temperature").is_some());
            assert!(
                b2.get("temperature").is_none(),
                "第二次必须省略 temperature"
            );
        }

        // B: json_mode 请求体带 response_format；被 400 拒后关闭 json_mode 成功
        let (u2, seen2, h2) = spawn_script_server(vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"response_format json_object is unsupported"}}"#,
            ),
            sse_ok_response("{\"ok\":true}"),
        ]);
        let c2 = client_for(&u2, "k");
        let mut r2 = base_req(true);
        r2.json_mode = true;
        let out2 = ChatModel::complete(&c2, &r2, CancelFlag::new()).expect("json_mode 降级成功");
        assert_eq!(out2.text, "{\"ok\":true}");
        h2.join().unwrap();
        {
            let reqs = seen2.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let b1: Value = serde_json::from_str(&reqs[0].1).unwrap();
            let b2: Value = serde_json::from_str(&reqs[1].1).unwrap();
            assert_eq!(
                b1["response_format"]["type"],
                Value::String("json_object".into())
            );
            assert!(b2.get("response_format").is_none());
        }

        // C: max_tokens 被拒 → 改用 max_completion_tokens
        let (u3, seen3, h3) = spawn_script_server(vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"Unsupported parameter: max_tokens. Use max_completion_tokens instead."}}"#,
            ),
            sse_ok_response("切换 token 参数成功"),
        ]);
        let c3 = client_for(&u3, "k");
        let out3 = ChatModel::complete(&c3, &base_req(true), CancelFlag::new())
            .expect("max_completion_tokens 自适应成功");
        assert_eq!(out3.text, "切换 token 参数成功");
        h3.join().unwrap();
        {
            let reqs = seen3.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let b1: Value = serde_json::from_str(&reqs[0].1).unwrap();
            let b2: Value = serde_json::from_str(&reqs[1].1).unwrap();
            assert_eq!(b1["max_tokens"], Value::from(512u32));
            assert!(b2.get("max_tokens").is_none());
            assert_eq!(b2["max_completion_tokens"], Value::from(512u32));
        }
    }

    #[test]
    fn json_mode_accepted_sends_response_format_and_succeeds_first_try() {
        let (base_url, seen, handle) = spawn_script_server(vec![sse_ok_response("{\"a\":1}")]);
        let client = client_for(&base_url, "k");
        let mut req = base_req(true);
        req.json_mode = true;
        let out = ChatModel::complete(&client, &req, CancelFlag::new()).expect("一次成功");
        assert_eq!(out.text, "{\"a\":1}");
        handle.join().unwrap();
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1, "未被拒绝时不应多调");
        let sent: Value = serde_json::from_str(&reqs[0].1).unwrap();
        assert_eq!(
            sent["response_format"]["type"],
            Value::String("json_object".into())
        );
    }

    #[test]
    fn adaptation_stops_after_two_adjustments_without_spinning() {
        // 服务端只准备 3 份响应，发完即关监听；若客户端第 4 次乱重试会立刻连接失败暴露自旋。
        let responses = vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"Non-stream chat request is currently not supported"}}"#,
            ),
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"temperature unsupported"}}"#,
            ),
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"response_format still unsupported"}}"#,
            ),
        ];
        let (base_url, seen, handle) = spawn_script_server(responses);
        let client = client_for(&base_url, "k");
        let mut req = base_req(false);
        req.temperature = Some(0.5);
        req.json_mode = true;
        let err = ChatModel::complete(&client, &req, CancelFlag::new()).unwrap_err();
        assert!(
            matches!(err, LlmError::BadRequest { .. }),
            "调整上限耗尽应返回 BadRequest: {err:?}"
        );
        handle.join().expect("服务端只收 3 次连接即退出");

        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 3, "初始 1 次 + 最多 2 次调整 = 3 次 HTTP 请求");
        let b1: Value = serde_json::from_str(&reqs[0].1).unwrap();
        let b2: Value = serde_json::from_str(&reqs[1].1).unwrap();
        let b3: Value = serde_json::from_str(&reqs[2].1).unwrap();
        assert_eq!(b1["stream"], Value::Bool(false));
        assert_eq!(b2["stream"], Value::Bool(true), "第 1 次调整：改流式");
        assert!(
            b2.get("temperature").is_some(),
            "第 1 次调整后尚未去掉 temperature"
        );
        assert!(
            b3.get("temperature").is_none(),
            "第 2 次调整：去掉 temperature"
        );
        assert!(
            b3.get("response_format").is_some(),
            "已达 2 次调整上限，不得再改 json_mode"
        );

        // 同一类 400 反复出现时也不自旋（温度只去一次，第二次直接失败）。
        let (u2, seen2, h2) = spawn_script_server(vec![
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"temperature unsupported"}}"#,
            ),
            http_response(
                "400 Bad Request",
                "",
                r#"{"error":{"message":"temperature unsupported"}}"#,
            ),
        ]);
        let c2 = client_for(&u2, "k");
        let err2 = ChatModel::complete(&c2, &base_req(true), CancelFlag::new()).unwrap_err();
        assert!(matches!(err2, LlmError::BadRequest { .. }));
        h2.join().unwrap();
        assert_eq!(seen2.lock().unwrap().len(), 2, "同一参数调整不得重复触发");
    }

    #[test]
    fn in_stream_error_payloads_are_classified_and_redacted() {
        let key = "loopback-secret-key";
        let body1 = "data: {\"error\":{\"message\":\"prompt too long\",\"code\":\"context_length_exceeded\"}}\n\ndata: [DONE]\n\n";
        let body2 = "data: {\"error\":\"rate limit exceeded: too many requests\"}\n\n";
        let leak_line =
            serde_json::json!({"error":{"message":format!("upstream rejected Bearer {key}")}})
                .to_string();
        let body3 = format!("data: {leak_line}\n\ndata: [DONE]\n\n");
        let wrap = |sse: &str| -> Vec<u8> {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .into_bytes()
        };
        let (base_url, _seen, handle) =
            spawn_script_server(vec![wrap(body1), wrap(body2), wrap(&body3)]);
        let client = client_for(&base_url, key);

        let e1 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(e1, LlmError::ContextLengthExceeded);

        let e2 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert_eq!(e2, LlmError::RateLimited { retry_after: None });

        let e3 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert!(
            e3.to_string().contains("[REDACTED]"),
            "流内错误也要脱敏: {e3}"
        );
        assert!(!e3.to_string().contains(key), "流内错误不得泄露 key: {e3}");
        handle.join().unwrap();
    }

    #[test]
    fn empty_reply_and_bad_json_return_invalid_response() {
        let empty_sse =
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (base_url, _seen, handle) = spawn_script_server(vec![
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{empty_sse}",
                empty_sse.len()
            )
            .into_bytes(),
            http_response("200 OK", "", "this is not json"),
        ]);
        let client = client_for(&base_url, "k");
        let e1 = ChatModel::complete(&client, &base_req(true), CancelFlag::new()).unwrap_err();
        assert!(matches!(e1, LlmError::InvalidResponse { .. }), "{e1:?}");
        let e2 = ChatModel::complete(&client, &base_req(false), CancelFlag::new()).unwrap_err();
        assert!(matches!(e2, LlmError::InvalidResponse { .. }), "{e2:?}");
        handle.join().unwrap();
    }

    #[test]
    fn sse_borrowed_chunk_parses_escapes_null_error_and_usage() {
        // 手写原始 JSON 转义（换行、引号与 Unicode），分别触发 Cow::Owned 与 Cow::Borrowed 两条路径；
        // 同时覆盖 error:null、error:{} 非错误判定与 choices 为空的末包 usage。
        let sse = concat!(
            "data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"第一行\\n带引号 \\\"hi\\\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"error\":{},\"choices\":[{\"delta\":{\"content\":\"/\\u4e2d\\u6587/\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":9,\"prompt_cache_hit_tokens\":7}}\n\n",
            "data: [DONE]\n\n",
        );
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        )
        .into_bytes();
        let (base_url, _seen, handle) = spawn_script_server(vec![raw]);
        let client = client_for(&base_url, "loopback-key");
        let req = base_req(true);
        let resp = ChatModel::complete(&client, &req, CancelFlag::new()).expect("SSE 调用应成功");
        handle.join().expect("服务端线程正常退出");

        assert_eq!(resp.text, "第一行\n带引号 \"hi\"/中文/");
        assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                prompt_tokens: 42,
                completion_tokens: 9,
                cache_hit_tokens: Some(7),
                cache_miss_tokens: None,
            })
        );
        assert_eq!(resp.chunks, 2, "空 choices 末包不应计入正文分片");
    }

    #[test]
    fn slow_drip_stream_obeys_total_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let mut s = accept_one(&listener);
            let _ = read_request(&mut s);
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            if s.write_all(head.as_bytes()).is_err() {
                return;
            }
            let token = b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe6\xbb\xb4\"}}]}\n\n";
            // 每 150ms 吐一个 token，远超 500ms（被 Client 夹到 1s）总预算；
            // 一旦客户端超时断开，write 报错立刻退出线程，最多循环 14 次（2.1s）硬兜底。
            for _ in 0..14 {
                if s.write_all(token).is_err() || s.flush().is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(150));
            }
        });

        let client = client_for(&format!("http://{addr}/v1"), "k");
        let mut req = base_req(true);
        req.timeout_total = Duration::from_millis(500);
        let t0 = Instant::now();
        let err = ChatModel::complete(&client, &req, CancelFlag::new()).unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(err, LlmError::Timeout, "慢滴流必须撞总预算超时: {err:?}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "总超时被拖太久: {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(800),
            "不应被 150ms 空档误判成短超时: {elapsed:?}"
        );
        srv.join().expect("慢滴服务端线程退出");
    }

    #[test]
    fn cancel_flag_cancels_silent_stream_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let mut s = accept_one(&listener);
            let _ = read_request(&mut s);
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            s.write_all(head.as_bytes()).unwrap();
            s.flush().ok();
            // 静默不发任何 SSE 数据；客户端取消后关闭 socket，这里 read 立即收到 EOF 返回。
            s.set_read_timeout(Some(Duration::from_secs(3))).ok();
            let mut b = [0u8; 32];
            let _ = s.read(&mut b);
        });

        let client = client_for(&format!("http://{addr}/v1"), "k");
        let mut req = base_req(true);
        req.timeout_total = Duration::from_secs(15);
        let cancel = CancelFlag::new();
        let cancel_thread = cancel.clone();
        let h_cancel = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel_thread.cancel();
        });

        let t0 = Instant::now();
        let err = ChatModel::complete(&client, &req, cancel).unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(
            err,
            LlmError::Cancelled,
            "取消必须优先于超时/其它错误: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "取消响应太慢: {elapsed:?}"
        );
        h_cancel.join().unwrap();
        srv.join().expect("服务端在客户端断开后退出");
    }
}

#[cfg(test)]
mod image_reject_adjust_tests {
    use super::*;
    use crate::llm::ChatMessage;

    #[test]
    fn rejects_images_strips_once_when_enabled_and_respects_context_length() {
        let mut req = CompletionRequest {
            model: "m".into(),
            messages: vec![
                ChatMessage::system("s"),
                ChatMessage::user("看图").with_images(vec!["data:image/png;base64,AAAA".into()]),
            ],
            max_tokens: 100,
            temperature: Some(0.8),
            stream: true,
            json_mode: false,
            include_usage: true,
            top_p: None,
            presence_penalty: None,
            strip_images_on_reject: true,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            timeout_total: Duration::from_secs(5),
        };
        let mut adj = AdjustState::new(&req);
        // context_length 错误即使带 image 字样也绝不能当「不支持图片」剥离
        assert!(!adj.try_adjust(
            400,
            "maximum context length exceeded for image tokens",
            &req
        ));
        assert!(adj.try_adjust(
            400,
            "{\"error\":{\"message\":\"image_url is not supported by this model\"}}",
            &req
        ));
        assert!(adj.omit_images);
        assert!(
            !adj.try_adjust(400, "image is unsupported", &req),
            "同一请求最多剥离图片重试一次"
        );

        // body 中确认图片被剥离，content 回到纯字符串且追加「图片已移除」提示，防模型对着空文本编画面
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body("m", &req, &adj).unwrap()).unwrap();
        assert!(body["messages"][1]["content"].is_string());
        let stripped_content = body["messages"][1]["content"].as_str().unwrap();
        assert!(stripped_content.starts_with("看图"), "{stripped_content}");
        assert!(
            stripped_content.contains("图片已被移除"),
            "{stripped_content}"
        );
        assert_eq!(body["messages"][0]["content"], "s");
        assert!(!body.to_string().contains("image_url"));

        // 开关关闭时不剥离
        req.strip_images_on_reject = false;
        let mut adj2 = AdjustState::new(&req);
        assert!(!adj2.try_adjust(400, "image_url is not supported", &req));
    }
}

#[cfg(test)]
mod perf_bench_tests {
    use super::*;

    #[test]
    #[ignore = "性能基准：手动 --ignored 运行"]
    fn bench_build_request_body_large_prompt() {
        let mut messages = vec![ChatMessage::system("你是阿宁，微信聊天伙伴。".repeat(80))];
        for i in 0..800 {
            messages.push(ChatMessage::user(format!(
                "消息 {i}：今天我们讨论一下后端性能优化的事情，把那段慢查询和内存分配好好改一改，争取让每次请求都快一点。"
            )));
        }
        let req = CompletionRequest {
            model: "deepseek-chat".into(),
            messages,
            max_tokens: 300,
            temperature: Some(0.85),
            stream: true,
            json_mode: false,
            include_usage: true,
            top_p: Some(0.9),
            presence_penalty: Some(0.1),
            strip_images_on_reject: true,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            timeout_total: Duration::from_secs(30),
        };
        let adj = AdjustState::new(&req);
        let warm = build_request_body("deepseek-chat", &req, &adj).unwrap();
        let loops = 500usize;
        let t0 = Instant::now();
        let mut total = 0usize;
        for _ in 0..loops {
            total += build_request_body("deepseek-chat", &req, &adj)
                .unwrap()
                .len();
        }
        let el = t0.elapsed();
        println!(
            "[build_request_body] prompt ~{}KB x {}: 总 {:?}，单次 {:?}，吞吐 {:.1} MB/s",
            warm.len() / 1024,
            loops,
            el,
            el / loops as u32,
            (warm.len() * loops) as f64 / el.as_secs_f64() / 1_048_576.0
        );
        assert!(total > 0);
    }
}

#[cfg(test)]
mod stream_delta_cap_tests {
    use super::append_stream_delta;

    #[test]
    fn stream_delta_cap_allows_exact_limit_and_rejects_overrun_without_partial_append() {
        let mut acc = String::from("你好");
        let n = acc.len();
        assert!(append_stream_delta(&mut acc, "abc", n + 3));
        assert!(!append_stream_delta(&mut acc, "d", n + 3));
        assert_eq!(acc, "你好abc");
    }
}

#[cfg(test)]
mod tool_calling_tests {
    use super::*;
    use crate::llm::ToolDefinition;
    use serde_json::json;

    #[test]
    fn chat_message_plain_json_unchanged_and_tool_messages_serialize_correctly() {
        let plain = serde_json::to_value(ChatMessage::user("你好")).unwrap();
        assert_eq!(plain, json!({"role": "user", "content": "你好"}));

        let call = ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: ToolFunctionCall {
                name: "get_current_time".into(),
                arguments: "{}".into(),
            },
        };
        let asst = serde_json::to_value(ChatMessage::assistant_tool_calls("", vec![call])).unwrap();
        assert_eq!(asst["role"], "assistant");
        assert!(asst["content"].is_null());
        assert_eq!(
            asst["tool_calls"][0]["function"]["name"],
            "get_current_time"
        );

        let tr = serde_json::to_value(ChatMessage::tool_result(
            "call_1",
            "get_current_time",
            "2026-12-28",
        ))
        .unwrap();
        assert_eq!(tr["role"], "tool");
        assert_eq!(tr["tool_call_id"], "call_1");
        assert_eq!(tr["name"], "get_current_time");
        assert_eq!(tr["content"], "2026-12-28");
    }

    #[test]
    fn streaming_tool_call_deltas_assemble_by_index_and_enforce_byte_cap() {
        let mut slots = Vec::new();
        let mut bytes = 0usize;
        let d1: Vec<SseToolCallDelta> = serde_json::from_value(json!([
            {"index": 0, "id": "call_a", "type": "function", "function": {"name": "search_", "arguments": "{\"q\":"}}
        ]))
        .unwrap();
        let d2: Vec<SseToolCallDelta> = serde_json::from_value(json!([
            {"index": 0, "function": {"name": "history", "arguments": "\"咖啡\"}"}},
            {"index": 1, "id": "call_b", "function": {"name": "get_current_time", "arguments": "{}"}}
        ]))
        .unwrap();
        merge_tool_call_deltas(&mut slots, &d1, &mut bytes).unwrap();
        merge_tool_call_deltas(&mut slots, &d2, &mut bytes).unwrap();
        let calls = finalize_tool_calls(slots);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].function.name, "search_history");
        assert_eq!(calls[0].function.arguments, r#"{"q":"咖啡"}"#);
        assert_eq!(calls[1].function.name, "get_current_time");

        // 超过字节上限立即报错中止
        let mut big_slots = Vec::new();
        let mut big_bytes = MAX_TOOL_ARGS_BYTES - 2;
        let d_big: Vec<SseToolCallDelta> = serde_json::from_value(json!([
            {"index": 0, "function": {"name": "x", "arguments": "12345"}}
        ]))
        .unwrap();
        assert!(merge_tool_call_deltas(&mut big_slots, &d_big, &mut big_bytes).is_err());
    }

    #[test]
    fn nonstream_tool_calls_parse_and_adjust_strips_tools_on_400() {
        let msg = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "tc_1",
                "type": "function",
                "function": {"name": "get_memory", "arguments": "{}"}
            }]
        });
        let calls = parse_nonstream_tool_calls(&msg);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "tc_1");
        assert_eq!(calls[0].function.name, "get_memory");

        let req = CompletionRequest {
            model: "m".into(),
            messages: vec![ChatMessage::user("hi")],
            max_tokens: 128,
            temperature: Some(0.7),
            stream: true,
            json_mode: false,
            include_usage: false,
            top_p: None,
            presence_penalty: None,
            strip_images_on_reject: false,
            tools: vec![ToolDefinition::function("get_memory", "desc", json!({}))],
            tool_choice: Some("auto".into()),
            strip_tools_on_reject: true,
            timeout_total: Duration::from_secs(5),
        };
        let mut adj = AdjustState::new(&req);
        assert!(adj.try_adjust(400, "unknown field 'tools' is unsupported", &req));
        assert!(adj.omit_tools);
        let body: Value =
            serde_json::from_str(&build_request_body("m", &req, &adj).unwrap()).unwrap();
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }
}
