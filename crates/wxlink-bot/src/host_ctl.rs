//! 独立 `wxlink-bot.exe` 的控制端点业务处理与本地真发内核（仅编入 host 二进制，不进离线 lib）。
//!
//! # 线程与停机契约（为什么这样切分）
//!
//! - `BotControlServer` 为每个管道连接派生一个 `wxlink-bot-ctl-conn` worker 线程，多个客户端
//!   可能**并发**调用 [`StandaloneControlHandler`]。handler 本身**不碰** `DraftStore`、`Service`
//!   或微信发送，只把请求包装成 [`HostCmd`] 发往主循环，并限时 `recv_timeout` 等 oneshot 回包。
//! - 所有草稿读写、认领、真发、`ReplyJob` 投递与回执都只在主循环线程串行执行（无锁、不交错）。
//! - 停机互等防护（三道保险）：
//!   1. 主循环一开始停机就先置 `shutting_down = true`，此后 handler 直接返回 `not_running` 拒绝新请求，
//!      不再往 channel 里塞新 `HostCmd`；
//!   2. 主循环停机退出时**不再 drain `host_cmd_rx`**，而是直接 `drop(host_cmd_rx)`——channel 缓冲里
//!      尚未处理的 `HostCmd` 连同其 `reply: SyncSender` 一起被 drop，正在等待回包的 worker 立刻收到
//!      `RecvTimeoutError::Disconnected` 并返回中文错误，**绝不**干等超时；
//!   3. handler 自身的 `recv_timeout` 也有硬上限（status/drafts/reject 8s、approve 45s），即使主循环
//!      卡在单笔物理发送上，worker 也绝不会永久挂死，从而保证随后 `BotControlServer::stop()` 的
//!      worker join 有界完成。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use wxlink_assistant::context_builder::ContextPlanStats;
use wxlink_assistant::draft::{compute_stale, Draft, DraftStore, NewDraft};
use wxlink_assistant::session::CandidateMode;
use wxlink_core::service::Service;
use wxlink_message::MessageRow;

use wxlink_bot::control_server::{BotControlError, BotControlHandler};
use wxlink_bot::supervisor::{
    ApprovedReplyInfo, BotSupervisorHandle, DeliverReceipt, DeliverRequest, ReplyJob,
};
use wxlink_bot::BotConfig;

/// status / drafts / reject 等待主循环回包的硬超时。
const CTL_FAST_TIMEOUT: Duration = Duration::from_secs(8);
/// approve 真发可能等待注入锁或底层 90s 超时窗口中的一部分，给 45s 上限但绝不永久等待。
const CTL_APPROVE_TIMEOUT: Duration = Duration::from_secs(45);

#[cfg(test)]
type GuardHook = Box<dyn Fn() -> Result<(), String> + Send>;
#[cfg(test)]
type PhysicalSendHook = Box<dyn FnMut(&str, &str) -> Result<Option<u64>, String> + Send>;
#[cfg(test)]
type ResolveWxidHook = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
#[cfg(test)]
type ExpandAllowHook = Box<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

/// 草稿新鲜度读取器：生产默认走 `Service::read_messages`（只读快照），测试注入内存行，绝不碰真实微信库。
type HistoryReaderFn = Box<dyn Fn(&Service, &str, usize) -> Result<Vec<MessageRow>, String> + Send>;

/// 主循环处理一条发给宿主主循环的控制命令（由管道 worker 经 channel 发来）。
#[derive(Debug)]
pub(crate) enum HostCmd {
    Status {
        reply: SyncSender<Result<Value, BotControlError>>,
    },
    Drafts {
        reply: SyncSender<Result<Value, BotControlError>>,
    },
    Approve {
        draft_id: u64,
        edited_text: Option<String>,
        reply: SyncSender<Result<Value, BotControlError>>,
    },
    Reject {
        draft_id: u64,
        reply: SyncSender<Result<Value, BotControlError>>,
    },
}

impl HostCmd {
    /// 在主循环线程执行命令并通过 oneshot 回包。停机时主循环直接 drop 未消费的命令即可让等待方立即醒来。
    pub(crate) fn run_on_main(self, host: &mut StandaloneHost) {
        match self {
            Self::Status { reply } => {
                let _ = reply.send(Ok(host.status_json()));
            }
            Self::Drafts { reply } => {
                let _ = reply.send(host.drafts_json());
            }
            Self::Approve {
                draft_id,
                edited_text,
                reply,
            } => {
                let _ = reply.send(host.approve(draft_id, edited_text));
            }
            Self::Reject { draft_id, reply } => {
                let _ = reply.send(host.reject(draft_id));
            }
        }
    }
}

/// 管道 worker 侧的控制端 handler：只做参数防御与 channel 转发，不直接读写业务状态。
pub(crate) struct StandaloneControlHandler {
    cmd_tx: mpsc::Sender<HostCmd>,
    shutting_down: Arc<AtomicBool>,
    label: String,
}

impl StandaloneControlHandler {
    pub(crate) fn new(
        cmd_tx: mpsc::Sender<HostCmd>,
        shutting_down: Arc<AtomicBool>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            cmd_tx,
            shutting_down,
            label: label.into(),
        }
    }

    fn request(
        &self,
        timeout: Duration,
        build: impl FnOnce(SyncSender<Result<Value, BotControlError>>) -> HostCmd,
    ) -> Result<Value, BotControlError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(BotControlError::new(
                "not_running",
                "独立 bot 正在停止，请稍后再试",
            ));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx.send(build(reply_tx)).map_err(|_| {
            let label = &self.label;
            BotControlError::internal(format!("独立 bot 主循环已退出（{label}）"))
        })?;
        match reply_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                let label = &self.label;
                let secs = timeout.as_secs();
                Err(BotControlError::internal(format!(
                    "等待独立 bot 主循环处理超时（{label}，{secs} 秒），请稍后查看状态"
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(BotControlError::internal("独立 bot 主循环已停止处理请求"))
            }
        }
    }
}

impl BotControlHandler for StandaloneControlHandler {
    // ping 使用 trait 默认实现 `{"ok": true}`：探活不排队等主循环，主循环忙于单次发送时也能立刻探到端点存活。

    fn status(&self) -> Result<Value, BotControlError> {
        self.request(CTL_FAST_TIMEOUT, |reply| HostCmd::Status { reply })
    }

    fn drafts(&self) -> Result<Value, BotControlError> {
        self.request(CTL_FAST_TIMEOUT, |reply| HostCmd::Drafts { reply })
    }

    fn approve(
        &self,
        draft_id: u64,
        edited_text: Option<String>,
    ) -> Result<Value, BotControlError> {
        // 服务端已校验过非空白并 trim，这里再做一层防御，保证空白文本绝不进入主循环 claim。
        let cleaned = match edited_text {
            Some(t) => {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    return Err(BotControlError::bad_params(
                        "edited_text 不能为空字符串；不改字请省略该参数",
                    ));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        self.request(CTL_APPROVE_TIMEOUT, |reply| HostCmd::Approve {
            draft_id,
            edited_text: cleaned,
            reply,
        })
    }

    fn reject(&self, draft_id: u64) -> Result<Value, BotControlError> {
        self.request(CTL_FAST_TIMEOUT, |reply| HostCmd::Reject {
            draft_id,
            reply,
        })
    }
}

/// 本地真发内核错误：同时携带机器可读 `code`（对齐 engine `dispatch::map_error`）与中文 `message`。
#[derive(Debug, Clone)]
pub(crate) struct LiveSendError {
    pub code: String,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

impl LiveSendError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retry_after_ms: None,
        }
    }

    fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    fn into_control_error(self) -> BotControlError {
        let err = BotControlError::new(self.code, self.message);
        match self.retry_after_ms {
            Some(ms) if ms > 0 => err.with_retry_after_ms(ms),
            _ => err,
        }
    }
}

impl std::fmt::Display for LiveSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after_ms.filter(|ms| *ms > 0) {
            Some(ms) => write!(f, "{}（约 {ms}ms 后可重试）", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl From<wxlink_core::error::WxError> for LiveSendError {
    fn from(e: wxlink_core::error::WxError) -> Self {
        use wxlink_core::error::WxError;
        match e {
            WxError::NotRunning => LiveSendError::new(
                "not_running",
                "微信没在运行。请先启动微信并登录，然后重试。",
            ),
            WxError::NotResponding { pid } => LiveSendError::new(
                "not_responding",
                format!("微信进程 (pid {pid}) 无响应。可能需要重启微信。"),
            ),
            WxError::RateLimited {
                message,
                retry_after_ms,
                ..
            } => {
                let err = LiveSendError::new(
                    "rate_limited",
                    format!("发送被限流，请稍后再试：{message}"),
                );
                if retry_after_ms > 0 {
                    err.with_retry_after_ms(retry_after_ms)
                } else {
                    err
                }
            }
            WxError::NotAllowed { target, allow } => LiveSendError::new(
                "not_allowed",
                format!("目标 {target:?} 不在白名单 {allow:?} 内，拒绝发送"),
            ),
            WxError::SendPaused { reason, guidance } => LiveSendError::new(
                "send_paused",
                format!("已暂停真发：{reason}\n处理建议：{guidance}"),
            ),
            other => LiveSendError::new("internal", other.to_string()),
        }
    }
}

#[cfg(test)]
fn classify_send_reason(reason: String) -> LiveSendError {
    if reason.contains("限流") {
        LiveSendError::new("rate_limited", reason)
    } else if reason.contains("已暂停真发") || reason.contains("发送已暂停") {
        LiveSendError::new("send_paused", reason)
    } else if reason.contains("白名单") {
        LiveSendError::new("not_allowed", reason)
    } else {
        LiveSendError::new("internal", reason)
    }
}

/// 独立 bot 的版本护栏前置检查。
///
/// `wxlink-engine` 的 `DllGuard` 住在 engine crate（engine 依赖 bot，bot 不能反向依赖 engine），
/// 这里用 `wxlink-core` 原语做等价护栏：定位 `Weixin.dll` → 按 size+SHA256 精确命中 profile
/// （缓存按 mtime/size 自动失效，微信后台升级立即失效重算）→ 校验 `global.verified` 与
/// `validate_send()` 非零发送偏移。底层 `Service::send` 注入前还会在同一把 `INJECT_LOCK` 内
/// 再查一次 profile 与发送偏移，双保险。
#[cfg(not(test))]
fn check_version_guard(profiles_dir: &Path) -> Result<(), String> {
    let procs = wxlink_core::wechat::list_processes()
        .map_err(|e| format!("枚举微信进程失败：{e}，已暂停真发"))?;
    let Some(main) = procs.first() else {
        return Err("未检测到运行中的微信进程，已暂停真发；请先启动并登录微信".to_string());
    };
    let dll_path = wxlink_core::wechat::weixin_dll_path(main.pid)
        .map_err(|e| format!("定位 Weixin.dll 失败：{e}，已暂停真发"))?;
    let profile = wxlink_core::profile::verify_dll_profile(&dll_path, profiles_dir)
        .map_err(|e| format!("Weixin.dll 未命中已适配 profile：{e}"))?;
    if !profile.global.verified {
        return Err(format!(
            "profile {} 的全局发送偏移未经真机验证（verified=false），已暂停真发",
            profile.meta.weixin_version
        ));
    }
    profile.validate_send().map_err(|e| {
        format!(
            "profile {} 发送偏移不完整：{e}，已暂停真发",
            profile.meta.weixin_version
        )
    })?;
    Ok(())
}

/// 单测默认不探测真实微信进程（测试需要验证护栏拦截时注入 `send_hooks.guard`）。
#[cfg(test)]
fn check_version_guard(_profiles_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// 主循环独占持有的独立 bot 宿主状态（不跨线程共享可变引用，所有方法在主线程调用）。
pub(crate) struct StandaloneHost {
    pub drafts: DraftStore,
    pub bot_handle: BotSupervisorHandle,
    pub svc: Service,
    pub cfg: BotConfig,
    pub cfg_path: PathBuf,
    /// 当前 `WatchSession` 的真实存活标志（无监视线程时指向一个恒 false 的独立标志）。
    pub watch_alive: Arc<AtomicBool>,
    /// 当前监视线程实际订阅的规范化目标（真实会话 username）。
    pub watched_targets: Vec<String>,
    /// 未能解析成真实会话 username 的原始 target 列表。
    pub unresolved_tables: Vec<String>,
    /// 最近一次收到 bot 目标会话消息的 unix 毫秒时间戳（与 engine `last_bot_event_at` 单位一致）。
    pub last_event_at: Option<i64>,
    /// 草稿新鲜度只读历史来源（默认调 `svc.read_messages`，测试替换为内存数据）。
    pub history_reader: HistoryReaderFn,
    /// 本进程是否作为 owner 认领了常驻泵；退出时仅当 owner 仍是本进程才负责卸载。
    pub resident_claimed: bool,
    /// 常驻预热是否已成功完成（或正在复用外部可用泵），多气泡回复不重复预热。
    pub resident_prewarmed: bool,
    #[cfg(test)]
    pub send_hooks: TestSendHooks,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestSendHooks {
    pub guard: Option<GuardHook>,
    pub physical_send: Option<PhysicalSendHook>,
    pub prewarm_resident: Option<Box<dyn FnMut() -> Result<(), String> + Send>>,
    pub prewarm_calls: usize,
    pub resolve_target_wxid: Option<ResolveWxidHook>,
    pub expand_allow: Option<ExpandAllowHook>,
}

impl StandaloneHost {
    /// 与 engine `bot_status` 相同字段名与类型的状态 JSON（含停止态的 `live` 与 `draft_mode` 真值）。
    pub(crate) fn status_json(&self) -> Value {
        // 用 with_snapshot 在锁内只拷出本函数需要的字段，不整份深拷贝含 50 条决策的快照；
        // 草稿读取与熔断查询放到出锁后执行，缩短快照锁占用。返回 JSON 字段与取值保持完全不变。
        let (running, live, stats, llm_enabled_flag, last_context, muted_targets, raw_takeovers) =
            self.bot_handle.with_snapshot(|snap| {
                (
                    snap.running,
                    snap.live,
                    snap.stats,
                    snap.llm_enabled,
                    snap.last_context.clone(),
                    snap.muted_targets.clone(),
                    snap.takeovers.clone(),
                )
            });
        let drafts_pending = self
            .drafts
            .list_fresh()
            .map_or(self.drafts.len(), |v| v.len());
        let context = match &last_context {
            Some(c) => context_stats_json(c),
            None => Value::Null,
        };
        let takeovers: Vec<Value> = raw_takeovers
            .iter()
            .map(|(t, rem)| json!({ "target": t, "remaining_secs": rem }))
            .collect();
        let llm_enabled = if running {
            json!(llm_enabled_flag)
        } else {
            Value::Null
        };
        let llm_disabled_reason = if running && llm_enabled_flag {
            json!(self.bot_handle.llm_circuit_reason())
        } else {
            Value::Null
        };

        json!({
            "ok": true,
            "running": running,
            "live": live,
            "received": stats.received,
            "sent": stats.sent,
            "drafted": stats.drafted,
            "dry_runs": stats.dry_runs,
            "skipped": stats.skipped,
            "failed": stats.failed,
            "drafts_pending": drafts_pending,
            "draft_mode": self.cfg.draft_mode,
            "llm_enabled": llm_enabled,
            "llm_disabled_reason": llm_disabled_reason,
            "context": context,
            "muted_targets": muted_targets,
            "takeovers": takeovers,
            "source": self.source_json(running),
            "llm_metrics": json!(self.bot_handle.llm_metrics()),
        })
    }

    fn source_json(&self, bot_running: bool) -> Value {
        // subscribed_targets 用规范化后的 bot 订阅目标：已解析出会话 username 的用 username，
        // 未解析的保留原始 target 放进 unresolved_tables（同时列入 subscribed 便于看出订阅全集与覆盖差集）。
        // 这样即使配置里写的是昵称或 Msg_ 表名（已解析成 username 被监控），也不会误判 covered 为空。
        let mut bot_targets: Vec<String> = Vec::new();
        for t in self
            .watched_targets
            .iter()
            .chain(self.unresolved_tables.iter())
        {
            let t = t.trim();
            if !t.is_empty() && !bot_targets.iter().any(|x| x == t) {
                bot_targets.push(t.to_string());
            }
        }
        let watch_set: HashSet<&str> = self.watched_targets.iter().map(String::as_str).collect();
        let covered_targets: Vec<String> = bot_targets
            .iter()
            .filter(|t| watch_set.contains(t.as_str()))
            .cloned()
            .collect();
        let watching = bot_running
            && !bot_targets.is_empty()
            && self.watch_alive.load(Ordering::SeqCst)
            && bot_targets.len() == covered_targets.len();
        json!({
            "watching": watching,
            "subscribed_targets": bot_targets,
            "covered_targets": covered_targets,
            "unresolved_tables": self.unresolved_tables,
            "last_event_at": self.last_event_at,
        })
    }

    /// `bot_drafts`：返回磁盘最新草稿并附带 `newer_incoming_count` / `stale`（每个源会话最多读一次历史）。
    pub(crate) fn drafts_json(&self) -> Result<Value, BotControlError> {
        let list = self
            .drafts
            .list_fresh()
            .map_err(|e| BotControlError::internal(format!("读取草稿队列失败：{e}")))?;
        let now_secs = unix_now_secs();
        let mut rows_by_conv: HashMap<String, Option<Vec<MessageRow>>> = HashMap::new();
        let mut out = Vec::with_capacity(list.len());

        for d in &list {
            let conv = d
                .source_conversation
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&d.target)
                .to_string();
            let rows_opt = rows_by_conv.entry(conv.clone()).or_insert_with(|| {
                if conv.is_empty() {
                    return None;
                }
                match (self.history_reader)(&self.svc, &conv, 100) {
                    Ok(rows) => Some(rows),
                    Err(e) => {
                        tracing::debug!(conv = %conv, "草稿新鲜度历史读取失败，newer 按 0 处理: {e}");
                        None
                    }
                }
            });
            let newer = rows_opt
                .as_deref()
                .map_or(0, |rows| newer_incoming_from_rows(d, rows));
            let stale = compute_stale(newer, now_secs.saturating_sub(d.created_at));

            let mut v = serde_json::to_value(d)
                .map_err(|e| BotControlError::internal(format!("草稿序列化失败：{e}")))?;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("newer_incoming_count".into(), json!(newer));
                obj.insert("stale".into(), json!(stale));
            }
            out.push(v);
        }

        Ok(json!({
            "ok": true,
            "draft_mode": self.cfg.draft_mode,
            "count": out.len(),
            "drafts": out,
        }))
    }

    /// `bot_approve`：先落盘认领 `Approving`（防并发双批准）→ 统一真发内核 → 成功出队并通知监督器 /
    /// 失败退回 `Pending` 记 `last_error`。
    pub(crate) fn approve(
        &mut self,
        draft_id: u64,
        edited_text: Option<String>,
    ) -> Result<Value, BotControlError> {
        if let Some(t) = edited_text.as_deref() {
            if t.trim().is_empty() {
                return Err(BotControlError::bad_params(
                    "edited_text 不能为空字符串；不改字请省略该参数",
                ));
            }
        }
        let draft = self
            .drafts
            .claim_for_approve(draft_id)
            .map_err(BotControlError::internal)?;
        let is_edited = edited_text.is_some();
        let text = edited_text
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| draft.reply.clone());
        let live_cfg = BotConfig::load_host(&self.cfg_path).unwrap_or_else(|_| self.cfg.clone());
        let seg_cfg = live_cfg.segmented_reply.clone();
        let max_reply_chars = live_cfg
            .llm
            .as_ref()
            .map(|l| l.max_reply_chars)
            .unwrap_or(500);
        let approve_segments = wxlink_assistant::reply_style::approve_bubbles_for_draft(
            &text,
            &draft.segments,
            &draft.source,
            is_edited,
            max_reply_chars,
            &seg_cfg,
        );
        let first_bubble = approve_segments
            .first()
            .cloned()
            .unwrap_or_else(|| text.clone());

        match self.execute_live_send(&draft.target, &first_bubble) {
            Ok(seq) => {
                // 后续气泡交给监督器按打字间隔非阻塞补发；监督器不可用时在主循环内兜底发完，绝不漏发。
                if approve_segments.len() > 1 {
                    let rest: Vec<String> = approve_segments[1..].to_vec();
                    let source_conversation = draft
                        .source_conversation
                        .clone()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| draft.target.clone());
                    let is_group = draft
                        .source_conversation
                        .as_deref()
                        .unwrap_or(&draft.target)
                        .ends_with("@chatroom");
                    let ev = wxlink_assistant::session::SessionEvent::ApprovedSegments {
                        session_key: wxlink_assistant::session::SessionKey::new(
                            draft.account_id.clone().unwrap_or_default(),
                            source_conversation,
                        ),
                        target: draft.target.clone(),
                        source_code: draft.source.clone(),
                        segments: rest,
                        is_group,
                        now: std::time::Instant::now(),
                    };
                    let send_rest_inline = self.bot_handle.post_event(ev).is_err();
                    if send_rest_inline {
                        for seg in &approve_segments[1..] {
                            if let Err(e) = self.execute_live_send(&draft.target, seg) {
                                tracing::warn!(
                                    "批准草稿后续分段发送失败（前段已发出）：{}",
                                    e.message
                                );
                                break;
                            }
                        }
                    }
                }

                if let Err(e) = self.drafts.complete_approve_remove(draft_id) {
                    // 消息已经发出，绝不能退回 Pending 诱发人工或重试重发；磁盘上仍是 Approving，
                    // 其它实例也不会把它当 Pending 盲批。仍然触发一次防回声与心情更新。
                    self.notify_approved(&draft, &text);
                    return Err(BotControlError::internal(format!(
                        "消息已发出，但草稿出队失败：{e}；请勿重复发送，请刷新草稿列表"
                    )));
                }
                self.notify_approved(&draft, &text);
                let remaining = self
                    .drafts
                    .list_fresh()
                    .map_or(self.drafts.len(), |v| v.len());
                Ok(json!({
                    "ok": true,
                    "id": draft_id,
                    "target": &draft.target,
                    "wxid": &draft.target,
                    "seq": seq,
                    "text": text,
                    "remaining": remaining,
                }))
            }
            Err(mut le) => {
                if (le.message.contains("超时") || le.message.contains("结果未知"))
                    && !le.message.contains("核对微信聊天记录")
                {
                    le.message
                        .push_str("（结果未知，重试前请先核对微信聊天记录，避免重复发送）");
                }
                let reason = le.to_string();
                if let Err(rb_err) = self.drafts.rollback_approve(draft_id, &reason) {
                    tracing::warn!(draft_id, "草稿审批失败回滚写盘失败: {rb_err}");
                }
                Err(le.into_control_error())
            }
        }
    }

    /// 批准后只做一次：把上下文交给监督器，由状态机内部登记回声/冷却并触发心情 judge。
    /// 绝不在这里再调旧的 `record_sent` / `record_bot_send`（会重复入队回声导致误判人工接管）。
    fn notify_approved(&self, draft: &Draft, text: &str) {
        let source_conversation = draft
            .source_conversation
            .clone()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| draft.target.clone());
        let is_group = source_conversation.ends_with("@chatroom");
        let info = ApprovedReplyInfo {
            account_id: draft.account_id.clone().unwrap_or_default(),
            source_conversation,
            is_group,
            speaker_label: draft
                .speaker_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "对方".to_string()),
            user_texts: draft.trigger_texts_or_legacy(),
            sent_text: text.to_string(),
        };
        if let Err(e) = self.bot_handle.note_approved_reply_sent(info) {
            tracing::warn!("转发批准回复给监督器失败（消息已发出）: {e}");
        }
    }

    /// `bot_reject`：拒绝待审批草稿（`Approving` 中的草稿由 `reject_checked` 原子拒绝）。
    pub(crate) fn reject(&mut self, draft_id: u64) -> Result<Value, BotControlError> {
        match self.drafts.reject_checked(draft_id) {
            Ok(Some(removed)) => {
                let remaining = self
                    .drafts
                    .list_fresh()
                    .map_or(self.drafts.len(), |v| v.len());
                Ok(json!({
                    "ok": true,
                    "id": removed.id,
                    "rejected": true,
                    "remaining": remaining,
                }))
            }
            Ok(None) => Err(BotControlError::internal(format!(
                "待审批草稿 #{draft_id} 不存在（可能已被批准或拒绝）"
            ))),
            Err(e) => Err(BotControlError::internal(e)),
        }
    }

    /// 执行一笔 `ReplyJob` 的投递内核（不含回执发送，方便单测直接断言返回值）。
    ///
    /// 注意：`req.text` 已由状态机 `clean_reply` 清洗完毕，这里**绝不二次清洗**。
    pub(crate) fn execute_delivery(
        &mut self,
        req: DeliverRequest,
    ) -> Result<DeliverReceipt, String> {
        let DeliverRequest {
            target,
            text,
            source_code,
            mode,
            delivery_info: info,
            ..
        } = req;
        match mode {
            CandidateMode::Live => self
                .execute_live_send(&target, &text)
                .map(|seq| DeliverReceipt {
                    seq,
                    draft_id: None,
                })
                .map_err(|e| e.to_string()),
            CandidateMode::Draft => {
                let source_conversation = non_empty_opt(&info.source_conversation);
                let account_id = non_empty_opt(&info.account_id);
                let speaker_name = non_empty_opt(&info.speaker_label);
                let input = NewDraft {
                    target,
                    table: info.table,
                    incoming_text: info.incoming_text,
                    reply: text,
                    source: source_code,
                    llm_ms: info.llm_ms,
                    msg_key: info.msg_key.filter(|s| !s.trim().is_empty()),
                    source_conversation,
                    account_id,
                    speaker_id: None,
                    speaker_name,
                    trigger_texts: info.trigger_texts,
                    segments: info.segments,
                };
                self.drafts
                    .push_rich(input)
                    .map(|d| DeliverReceipt {
                        seq: None,
                        draft_id: Some(d.id),
                    })
                    .map_err(|e| format!("草稿入队失败：{e}"))
            }
            // DryRun 也必须返回 Ok 回执：状态机只有收到 DeliverFinished 才会计 dry_runs 并释放会话投递槽。
            CandidateMode::DryRun => Ok(DeliverReceipt::default()),
        }
    }

    /// 处理一笔 `channel_reply_port` 发来的投递任务：**无论如何都必须回执一次**。
    pub(crate) fn handle_reply_job(&mut self, job: ReplyJob) {
        let result = self.execute_delivery(job.request);
        let _ = job.reply.send(result);
    }

    /// 独立 bot 唯一真发内核：自动回复 `Live` 投递与人工批准草稿 `approve` 共用这一条路径。
    ///
    /// 安全顺序与 engine `execute_send` 对齐：
    /// 1. 实时从磁盘 `bot-config.toml` 重读 `allow`（fail-closed：文件读不到或 `allow` 为空一律拒绝；
    ///    即便热重载因其它字段校验失败未应用新配置，发送闸门也立即尊重新白名单）；
    /// 2. 版本护栏前置检查（单测默认不探测真实微信）；
    /// 3. 调 `Service::send`（core 内部再次 `assert_allowed` 白名单校验、限流闸门、`INJECT_LOCK`
    ///    全局注入串行锁与 payload profile 精确校验），检查返回 `ok`。
    pub(crate) fn execute_live_send(
        &mut self,
        target: &str,
        text: &str,
    ) -> Result<Option<u64>, LiveSendError> {
        let target = target.trim();
        if target.is_empty() {
            return Err(LiveSendError::new("bad_params", "发送目标不能为空"));
        }
        if text.trim().is_empty() {
            return Err(LiveSendError::new("bad_params", "消息内容不能为空"));
        }

        let raw_allow = match BotConfig::load_host(&self.cfg_path) {
            Ok(c) => c.allow,
            Err(e) => {
                return Err(LiveSendError::new(
                    "not_allowed",
                    format!("白名单为空或配置不可读，拒绝发送（读配置失败：{e}）"),
                ))
            }
        };
        if raw_allow.is_empty() {
            return Err(LiveSendError::new(
                "not_allowed",
                "白名单为空或配置不可读，拒绝发送（allow 为空）",
            ));
        }
        // 与 engine 同一语义：把备注/群名/微信号唯一解析出的 username 并入 allow（歧义不展开），
        // 再对 target 原文与解析出的 wxid 双向核对。调用方传 wxid、allow 写备注也能命中。
        let allow = self.expand_allow_for_host(&raw_allow);
        if !self.target_allowed_by(target, &allow) {
            return Err(LiveSendError::new(
                "not_allowed",
                format!("目标 {target} 不在发送白名单 {raw_allow:?} 内，拒绝发送"),
            ));
        }

        if let Err(reason) = self.guard_check() {
            let msg = if reason.contains("已暂停真发") || reason.contains("发送已暂停") {
                reason
            } else {
                format!("版本护栏已暂停真发：{reason}")
            };
            return Err(LiveSendError::new("send_paused", msg));
        }

        // 白名单与版本护栏全部通过后才预热常驻泵（与 engine execute_send_inner 的安全顺序一致）：
        // 未授权目标或护栏暂停绝不为了发不出去的请求往微信注入 DLL。
        self.ensure_resident_for_live_send();

        #[cfg(test)]
        {
            // 单测硬保险：未显式注入假发送闭包时绝不触碰真实 Service::send。
            match self.send_hooks.physical_send.as_mut() {
                Some(hook) => hook(target, text).map_err(classify_send_reason),
                None => Err(LiveSendError::new(
                    "internal",
                    "单测未注入假发送闭包，禁止真实发送",
                )),
            }
        }

        #[cfg(not(test))]
        {
            let mut svc = self.svc.clone();
            svc.config.allow = allow;
            // 限流规则支持改 rate-limit.toml 后免重启生效（按 mtime/size 缓存自动重读）。
            svc.config.rate_limit = wxlink_core::ratelimit::RateLimit::load_cached_or_default(
                &wxlink_core::service::default_rate_limit_path(),
            );
            match svc.send(target, text) {
                Ok(outcome) if outcome.ok => Ok(outcome.seq),
                Ok(outcome) => Err(LiveSendError::new(
                    "internal",
                    format!(
                        "发送接口返回未成功（target={}），结果未知，重试前请先核对微信聊天记录，避免重复发送",
                        outcome.target
                    ),
                )),
                Err(e) => {
                    let mut le = LiveSendError::from(e);
                    if le.retry_after_ms.is_none()
                        && (le.message.contains("超时") || le.message.contains("结果未知"))
                        && !le.message.contains("核对微信聊天记录")
                    {
                        le.message
                            .push_str("（结果未知，重试前请先核对微信聊天记录，避免重复发送）");
                    }
                    Err(le)
                }
            }
        }
    }

    /// 展开 `allow` 备注/昵称/微信号条目（原文件内容不改，只展开内存值）。
    pub(crate) fn expand_allow_for_host(&self, raw: &[String]) -> Vec<String> {
        #[cfg(test)]
        {
            if let Some(hook) = &self.send_hooks.expand_allow {
                return hook(raw);
            }
            raw.to_vec()
        }
        #[cfg(not(test))]
        {
            self.svc.expand_allow(raw)
        }
    }

    fn target_allowed_by(&self, target: &str, expanded_allow: &[String]) -> bool {
        if expanded_allow
            .iter()
            .any(|a| a == "*" || a.trim() == target)
        {
            return true;
        }
        if wxlink_core::service::looks_like_wxid(target) {
            return false;
        }
        let Some(wxid) = self.resolve_target_wxid_for_gate(target) else {
            return false;
        };
        expanded_allow.iter().any(|a| a.trim() == wxid)
    }

    fn resolve_target_wxid_for_gate(&self, target: &str) -> Option<String> {
        #[cfg(test)]
        {
            self.send_hooks
                .resolve_target_wxid
                .as_ref()
                .and_then(|f| f(target))
                .filter(|u| !u.trim().is_empty())
        }
        #[cfg(not(test))]
        {
            self.svc
                .resolve(target)
                .ok()
                .map(|c| c.username)
                .filter(|u| !u.trim().is_empty())
        }
    }

    /// 幂等常驻预热：本进程接管时绑定自身 PID 看门狗；复用外部可用泵时不改 owner、退出不卸载。
    /// 刻意不修改用户 `bot-config.toml` 的 `resident` 字段（避免写 `.bak` 与热重载串改用户配置）。
    fn ensure_resident_for_live_send(&mut self) {
        #[cfg(test)]
        {
            if self.resident_prewarmed {
                return;
            }
            self.send_hooks.prewarm_calls += 1;
            let res = match self.send_hooks.prewarm_resident.as_mut() {
                Some(hook) => hook(),
                None => Ok(()),
            };
            if res.is_ok() {
                self.resident_prewarmed = true;
                self.resident_claimed = true;
            }
        }
        #[cfg(not(test))]
        {
            if std::env::var("WXLINK_TEST_PIPE").is_ok() {
                return;
            }
            use wxlink_core::wechat::{self, ResidentHostPlan};
            let self_pid = std::process::id();
            let flag_on = wechat::resident_enabled();
            let main_pid = wechat::main_process().ok().map(|m| m.pid);
            let probe = main_pid.map(wechat::probe_resident_instances);
            let alive = main_pid.map(wechat::resident_alive).unwrap_or(false);
            let want_mode = wechat::inject_mode();
            let pump_usable = probe.is_some_and(|p| p.usable_with(flag_on, alive, want_mode));
            let module_present = probe.is_some_and(|p| p.module_present());
            let owner_pid = wechat::resident_owner_pid();
            let owner_running = owner_pid.map(wechat::process_running).unwrap_or(false);

            match wechat::plan_resident_host(
                flag_on,
                pump_usable,
                owner_pid,
                owner_running,
                self_pid,
            ) {
                ResidentHostPlan::ReuseExternalPump => {
                    self.resident_prewarmed = true;
                }
                ResidentHostPlan::AlreadyOwnedUsable => {
                    if !self.resident_prewarmed {
                        match self.svc.prewarm_resident() {
                            Ok(()) => self.resident_prewarmed = true,
                            Err(e) => {
                                tracing::warn!(
                                    "独立 bot 常驻泵已就绪但预热失败（本次发送按需处理）: {e}"
                                );
                            }
                        }
                    }
                }
                ResidentHostPlan::ClaimAndPrewarm => {
                    // 已有旧泵（例如 owner 已死的残留泵）先显式停掉再绑自身 PID：
                    // payload 泵在启动时捕获一次 owner 句柄，光改磁盘 owner.json 改不了旧泵的看门狗。
                    if module_present {
                        if let Some(pid) = main_pid {
                            if let Err(e) = wechat::shutdown_resident(pid, Duration::from_secs(3)) {
                                tracing::warn!("独立 bot 重绑常驻前停止旧泵返回错误: {e}");
                            }
                        }
                    }
                    if let Err(e) = wechat::set_resident_with_owner(true, Some(self_pid)) {
                        tracing::warn!("独立 bot 开启常驻开关失败（本次回退按需注入）: {e}");
                        return;
                    }
                    self.resident_claimed = true;
                    if !self.resident_prewarmed {
                        match self.svc.prewarm_resident() {
                            Ok(()) => {
                                self.resident_prewarmed = true;
                                tracing::info!("独立 bot 常驻注入已预热并绑定本进程看门狗");
                            }
                            Err(e) => {
                                tracing::warn!("独立 bot 常驻预热失败（不阻断本次发送）: {e}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// 退出回收：只有本进程认领过且磁盘 owner 仍是本进程时才关开关并卸载常驻泵。
    pub(crate) fn release_resident(&mut self) {
        #[cfg(test)]
        {
            self.resident_claimed = false;
        }
        #[cfg(not(test))]
        {
            if std::env::var("WXLINK_TEST_PIPE").is_ok() {
                return;
            }
            use wxlink_core::wechat as w;
            if w::should_release_owned_resident(
                self.resident_claimed,
                w::resident_owner_pid(),
                std::process::id(),
            ) {
                self.resident_claimed = false;
                w::clear_resident_flag();
                if let Ok(m) = w::main_process() {
                    match w::shutdown_resident(m.pid, Duration::from_secs(5)) {
                        Ok(r) => {
                            tracing::info!(
                                modules_left = r.modules_left,
                                waited_ms = r.waited.as_millis(),
                                "独立 bot 退出：已卸载自身持有的常驻泵"
                            );
                        }
                        Err(e) => tracing::warn!("独立 bot 退出卸载常驻泵失败: {e}"),
                    }
                }
                let _ = w::set_resident(false);
            }
        }
    }

    fn guard_check(&self) -> Result<(), String> {
        #[cfg(test)]
        if let Some(g) = &self.send_hooks.guard {
            return g();
        }
        check_version_guard(&self.svc.config.profiles_dir)
    }
}

impl Drop for StandaloneHost {
    fn drop(&mut self) {
        self.release_resident();
    }
}

fn non_empty_opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn context_stats_json(c: &ContextPlanStats) -> Value {
    json!({
        "tokens": c.tokens,
        "budget": c.budget,
        "percent": c.percent(),
        "history_total": c.history_total,
        "history_full": c.history_full,
        "history_compressed": c.history_compressed,
        "history_folded": c.history_folded,
        "history_truncated": c.history_truncated,
        "compressed": c.compressed(),
        "output_reserve": c.output_reserve,
    })
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn parse_msg_key_cursor(msg_key: Option<&str>) -> Option<(&str, &str, u64)> {
    let mut parts = msg_key?.split('|');
    let db = parts.next()?;
    let _table = parts.next()?;
    let local_raw = parts.next()?;
    if parts.next().is_some() || db.is_empty() || local_raw.trim().is_empty() {
        return None;
    }
    let local_num = local_raw.trim().parse::<u64>().ok()?;
    Some((db, local_raw.trim(), local_num))
}

/// 纯函数：统计草稿产生后对方新发来的消息条数（`bot_drafts` 的 `newer_incoming_count`）。
///
/// 规则（与协议约定一致，简单可测）：
/// - 永远排除 `is_self`（自己/bot 发出的消息不算对方新消息）；
/// - `msg_key` 可解析出 `(db, local_id)` 时：排除草稿源消息本身（同库且同 local_id）；
///   计入 `create_time > created_at`（跨分库按秒比较），或同秒 `create_time == created_at` 且
///   **同分库**且数字 `local_id` 更大（不同分库 local_id 各自编号，跨库同秒不猜先后）；
/// - `msg_key` 缺失/格式非法的老草稿：只按 `create_time > created_at && !is_self` 计数。
pub(crate) fn newer_incoming_from_rows(draft: &Draft, rows: &[MessageRow]) -> u64 {
    let cursor = parse_msg_key_cursor(draft.msg_key.as_deref());
    let mut count = 0u64;
    for row in rows {
        if row.is_self {
            continue;
        }
        let ct = row.create_time.max(0) as u64;
        let row_lid_trimmed = row.local_id.trim();
        let is_newer = match cursor {
            Some((db, raw_lid, num)) => {
                if row.db == db
                    && (row_lid_trimmed == raw_lid
                        || row_lid_trimmed.parse::<u64>().ok() == Some(num))
                {
                    continue;
                }
                ct > draft.created_at
                    || (ct == draft.created_at
                        && row.db == db
                        && row_lid_trimmed.parse::<u64>().is_ok_and(|rl| rl > num))
            }
            None => ct > draft.created_at,
        };
        if is_newer {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    include!("host_ctl/tests.rs");
}
