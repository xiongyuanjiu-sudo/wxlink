//! Engine：进程内唯一的「注入发起方 + 状态持有者」。
//!
//! # 为什么必须只有一个
//!
//! 实测：一次注入 150~1300 毫秒，Host 侧有全局 INJECT_LOCK，
//! **同一时刻只允许一个注入在飞**。
//!
//! 如果 GUI 和 MCP 各自注入：
//!
//! 1. 注入次数翻倍（每次都重新 LoadLibrary 一个 DLL 副本）
//! 2. 两边各维护一份会话缓存，数据不一致
//! 3. **两边各跑一个监视线程，同一条消息被处理两次 → bot 重复回复**
//!
//! 第 3 条是致命的。所以注入能力必须收敛到这一个进程。
//!
//! # 状态划分
//!
//! | 状态 | 谁改 | 并发保护 |
//! |---|---|---|
//! | Service（注入入口） | 任何 handle 调用 | core 内部有 INJECT_LOCK |
//! | 会话缓存 | sessions 调用 / 后台只读 worker | Arc<Mutex<SessionCache>> 短锁保护 |
//! | BotRuntime | bot_set / 热重载 | 持有 &mut self |
//! | 连接表（事件广播） | accept / 断开 | Mutex |

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use wxlink_ai::model::{CancelFlag, CompletionRequest, CompletionResponse};
use wxlink_assistant::context_builder::{ContextPlanStats, StateBlockInput};
use wxlink_assistant::draft::{compute_stale, NewDraft};
use wxlink_assistant::mood_store::{MemoryScope, MoodStore};
use wxlink_assistant::session::{
    build_preview, HistorySource, ImageFetchRequest, InboundItem, SessionDecision, SessionFailure,
    SessionKey, HISTORY_WINDOW,
};
use wxlink_assistant::{BotConfig, Draft, DraftStore};
#[cfg(not(test))]
use wxlink_bot::history_source::WechatHistorySource;
use wxlink_bot::model_exec::SwappableModelExecutor;
use wxlink_bot::supervisor::{
    channel_reply_port, ApprovedReplyInfo, BotSupervisor, BotSupervisorHandle, CandidateMode,
    DeliverReceipt, DeliverRequest, ModelExecutor, MoodCommand, MoodResponse, ReplyJob,
};
use wxlink_core::discover::discover_sessions;
use wxlink_core::error::WxError;
use wxlink_core::export::{export_with_service, ExportFormat, ExportJobReport, ExportOptions};
#[cfg(not(test))]
use wxlink_core::media::ImageKeyCache;
use wxlink_core::service::{Config, Service, TurnStamp};
use wxlink_ipc::{event, ErrorInfo, Event, PROTO_VERSION};

use wxlink_engine::cache::SessionCache;
use wxlink_engine::dll_guard::{DllGuard, DllSnapshot, GuardEvent, LookupResult, ProfileMatch};

/// 引擎启动时刻（算 uptime）。
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// 一个已连接客户端的写句柄。
///
/// # 为什么要包一层 struct
///
/// 广播失败时要知道是哪个连接失败了，才能把它从表里摘掉。
/// 广播通道只传已序列化的 Arc<str>（有界 SyncSender），满队列直接摘除不阻塞发送方。
pub struct ClientHandle {
    pub id: u64,
    pub tx: mpsc::SyncSender<Arc<str>>,
}

/// 监控控制的命令（Engine -> main 的监视线程管理器）。
///
/// # 为什么要有这条通道
///
/// 监视线程必须在 main.rs 里管理（它要和事件广播、配置热重载协同），
/// 但**启动/停止的意图**来自协议请求。Engine 不持有监视线程，
/// 所以它发命令出去，main 在循环里执行。
///
/// # 为什么不在 Engine 里直接持有 WatchSession
///
/// 那样 Engine 就要在持有 `&mut self` 的方法里 stop 一个线程，
/// 而 stop 要等最多 3 秒 —— 整个 engine 会卡住。
/// 发命令给 main 是非阻塞的。
#[derive(Debug, Clone)]
pub enum WatchCmd {
    /// 用这组 targets 重启监视线程。空 = 停止。
    Restart(Vec<String>),
}

/// bot 的 live 开关落盘路径。
///
/// # 为什么要落盘
///
/// engine 崩溃会被 GUI 自动重拉（见 gui/net.rs 的 relaunch_delay），
/// 但重拉回来的是**干净的**进程。如果 live 不落盘，
/// 用户切过的 live 会在崩溃后丢失，bot 变成不真发的状态 ——
/// 表面「运行中」，实际一条都不发。
///
/// 启用独立运行目录后按目录隔离，旧模式仍用临时目录。
fn runtime_live_path() -> std::path::PathBuf {
    wxlink_core::runtime::RuntimePaths::bot_runtime_file()
}

/// `wxlink-bot-runtime.json` 的持久化状态：`enabled` 记录显式启停意图，`live` 记录真发开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BotRuntimeState {
    /// `None` 表示旧版只有 `"live"` 字段（或字段缺失/非 bool）的文件。
    pub enabled: Option<bool>,
    pub live: bool,
}

fn parse_bot_runtime_state(text: &str) -> Option<BotRuntimeState> {
    let v: Value = serde_json::from_str(text).ok()?;
    if !v.is_object() {
        return None;
    }
    Some(BotRuntimeState {
        enabled: v.get("enabled").and_then(Value::as_bool),
        live: v.get("live").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn read_runtime_bot_state_from(path: &std::path::Path) -> BotRuntimeState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| parse_bot_runtime_state(&t))
        .unwrap_or_default()
}

/// 原子写运行时状态（临时文件 + rename）：避免进程中断留下半截 JSON 被误读成默认状态。
fn write_runtime_bot_state_to(path: &std::path::Path, state: BotRuntimeState) {
    let body = match state.enabled {
        Some(enabled) => serde_json::json!({ "enabled": enabled, "live": state.live }).to_string(),
        None => serde_json::json!({ "live": state.live }).to_string(),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    if std::fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
    if let Err(e) = std::fs::write(path, body) {
        tracing::warn!(path = %path.display(), "写 bot 运行状态文件失败: {e}");
    }
}

/// 是否应自动恢复 bot：`enabled == Some(false)`（用户手动停过）绝不自动拉起；
/// `None`（旧格式无 enabled 字段）在 `targets` 非空时沿用一次旧兼容恢复。
fn should_auto_restore(state: &BotRuntimeState, targets_empty: bool) -> bool {
    !targets_empty && state.enabled != Some(false)
}

#[cfg(test)]
fn read_live_flag_from(path: &std::path::Path) -> bool {
    read_runtime_bot_state_from(path).live
}

#[cfg(test)]
fn write_live_flag_to(path: &std::path::Path, live: bool) {
    write_runtime_bot_state_to(
        path,
        BotRuntimeState {
            enabled: None,
            live,
        },
    );
}

/// 监视状态。
#[derive(Debug, Default)]
pub struct WatchState {
    /// 「应该」在跑（用户意图）。
    ///
    /// ⚠️ **不要直接把它当状态报给客户端** —— 线程可能已经死了。
    /// 对外一律走 [`Engine::watch_status`]，那里会和 [`Self::alive`] 求与。
    pub running: bool,
    pub targets: Vec<String>,
    /// 累计看到多少条消息
    pub seen: u64,
    /// 监视线程的**真实**存活标志，由 `main.rs` 在建线程时交进来。
    ///
    /// # 为什么需要这个（这是 2026-11-12 事故的根因）
    ///
    /// 之前 `running` 只是个 bool，由 `apply_watch` 写 true、
    /// 由 `apply_watch` 写 false。**监视线程自己退出时没有任何人改它** ——
    /// 线程死在 `main.rs` 里，`Engine` 完全不知道。
    ///
    /// 实测：11:40 日志写「监控连续失败 60 轮，退出」，
    /// 而 `watch_status` 一直报 `running: true`。引擎空跑 7 小时，
    /// bot 没有消息来源，界面全绿、一条消息都不回。
    ///
    /// `None` = 没接过标志（单元测试里的 Engine 不连 main）。
    /// 那种情况下只能退回看 `running`，但要记日志说明这不精确。
    pub alive: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 是否接入了主循环监控管理器；未接入（如纯单元测试）时才在 `alive == None` 下沿用意图。
    pub manager_attached: bool,
}

impl WatchState {
    /// 线程是不是真的活着。
    ///
    /// 有标志就问标志（唯一事实源）；若接了主循环管理器却标志为 `None`（上次启停失败），
    /// 说明实际没有存活线程，返回 `false` 以允许自动重建触发。
    fn truly_running(&self) -> bool {
        if !self.running {
            return false;
        }
        match &self.alive {
            Some(flag) => flag.load(std::sync::atomic::Ordering::SeqCst),
            None => !self.manager_attached,
        }
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 统一的上下文统计 JSON（`bot_status` / `bot_test` / `decision` 三处共用，避免键名漂移）。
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
        "output_reserve": c.output_reserve,
        "compressed": c.compressed(),
    })
}

/// 解析 `db|table|local_id` 三段稳定键（与 GUI `parse_msg_key` 判据完全一致：三段非空且无第四段）。
fn parse_msg_key_parts(s: &str) -> Option<(&str, &str, &str)> {
    let mut it = s.split('|');
    let db = it.next()?;
    let table = it.next()?;
    let local_id = it.next()?;
    if it.next().is_some() || db.is_empty() || table.is_empty() || local_id.is_empty() {
        return None;
    }
    Some((db, table, local_id))
}

/// 把状态机 `SessionDecision` 序列化成 GUI 认识的 `decision` 事件。
///
/// `text` 保持与 `events::decision_event` 一致的语义（触发原文），回复正文放 `reply`；
/// `db`/`local_id` 从 `msg_key`（或首个 `trigger_keys`）拆出成字符串，GUI 靠它们把「待审批」
/// 精确覆盖为「已回复」，拆不出来时才给 `null`，绝不拿空串冒充身份键。
fn session_decision_value(d: &SessionDecision) -> Value {
    let msg_key = d
        .msg_key
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            d.trigger_keys
                .iter()
                .find(|s| !s.trim().is_empty())
                .cloned()
        });
    let parsed = msg_key.as_deref().and_then(parse_msg_key_parts);
    let table = if !d.table.trim().is_empty() {
        json!(d.table)
    } else if let Some((_, t, _)) = parsed {
        json!(t)
    } else {
        json!("")
    };
    json!({
        "action": d.action,
        "source": d.source,
        "target": d.target,
        "table": table,
        "text": d.text,
        "reply": d.reply,
        "reason": d.reason,
        "llm_ms": d.llm_ms,
        "seq": d.seq,
        "db": parsed.map(|p| json!(p.0)).unwrap_or(Value::Null),
        "local_id": parsed.map(|p| json!(p.2)).unwrap_or(Value::Null),
        "msg_key": msg_key,
        "trigger_keys": d.trigger_keys,
        "job_id": d.job_id,
        "draft_id": d.draft_id,
        "context": d.context.as_ref().map(context_stats_json).unwrap_or(Value::Null),
        "failure": d.failure.as_ref().map(|f| json!({"kind": f.kind, "message": f.message})).unwrap_or(Value::Null),
    })
}

/// 单条记录是否属于「草稿之后的对方新消息」。
/// 正文行与轻量游标行必须共用这一条分支链，避免同秒同库 / 跨库 / 非数字 local_id 计数分叉。
fn is_newer_incoming(
    db: &str,
    local_id: &str,
    create_time: i64,
    is_self: bool,
    cursor: Option<(&str, &str, &str)>,
    created: i64,
) -> bool {
    if is_self {
        return false;
    }
    match cursor {
        Some((d_db, _d_table, d_lid)) => {
            // 与草稿源消息完全同一行（同库同 local_id）不算「新消息」。
            if db == d_db && local_id == d_lid {
                return false;
            }
            if create_time > created {
                return true;
            }
            // 同秒多条消息 create_time 相等，只能靠同分库内递增 local_id 判先后；
            // 跨分库 local_id 各自从 1 计数，绝不能跨库比数字大小。
            if create_time == created && db == d_db {
                let row_num = local_id.trim().parse::<u64>().unwrap_or(0);
                let d_num = d_lid.trim().parse::<u64>().unwrap_or(0);
                return row_num > d_num;
            }
            false
        }
        None => create_time > created,
    }
}

/// 草稿之后该源会话新来的对方消息数（纯函数，便于单测游标与同秒 local_id 次序边界）。
#[cfg_attr(not(test), allow(dead_code))]
fn newer_incoming_from_rows(rows: &[wxlink_message::MessageRow], d: &Draft) -> u64 {
    let cursor = d.msg_key.as_deref().and_then(parse_msg_key_parts);
    let created = d.created_at as i64;
    rows.iter()
        .filter(|row| {
            is_newer_incoming(
                &row.db,
                &row.local_id,
                row.create_time,
                row.is_self,
                cursor,
                created,
            )
        })
        .count() as u64
}

/// `newer_incoming_from_rows` 的轻量游标版：只读四个字段，不触碰 `message_content` 解析产物。
fn newer_incoming_from_stamps(rows: &[TurnStamp], d: &Draft) -> u64 {
    let cursor = d.msg_key.as_deref().and_then(parse_msg_key_parts);
    let created = d.created_at as i64;
    rows.iter()
        .filter(|row| {
            is_newer_incoming(
                &row.db,
                &row.local_id,
                row.create_time,
                row.is_self,
                cursor,
                created,
            )
        })
        .count() as u64
}

/// 取静态兜底回复但不推进轮换下标（沙盒 `bot_test` 专用，不影响线上兜底轮换位置）。
fn static_fallback_for(cfg: &BotConfig, source_conversation: &str) -> Option<String> {
    fn clean_list(list: &[String]) -> Vec<String> {
        list.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }
    // 与 SessionManager::pick_fallback 的非轮换选择顺序一致。
    let session_cfg = cfg.session(source_conversation);
    let single = session_cfg
        .and_then(|s| s.fallback.clone())
        .or_else(|| cfg.fallback.clone());
    let list: Vec<String> = match session_cfg {
        Some(s) => match &s.fallbacks {
            Some(l) => clean_list(l),
            None if s.fallback.is_some() => Vec::new(),
            None => clean_list(&cfg.fallbacks),
        },
        None => clean_list(&cfg.fallbacks),
    };
    list.into_iter()
        .next()
        .or_else(|| single.filter(|s| !s.trim().is_empty()))
}

fn push_note(obj: &mut serde_json::Map<String, Value>, extra: &str) {
    let merged = match obj.get("note").and_then(Value::as_str) {
        Some(prev) if !prev.trim().is_empty() => format!("{prev}；{extra}"),
        _ => extra.to_string(),
    };
    obj.insert("note".into(), json!(merged));
}

fn apply_test_failure(
    obj: &mut serde_json::Map<String, Value>,
    kind: &str,
    message: &str,
    static_fallback: &Option<String>,
) {
    obj.insert("failure".into(), json!({"kind": kind, "message": message}));
    obj.insert("llm_ms".into(), Value::Null);
    match static_fallback {
        Some(fb) if !fb.trim().is_empty() => {
            obj.insert("reply".into(), json!(fb));
            obj.insert("source".into(), json!("fallback"));
        }
        _ => {
            obj.insert("reply".into(), Value::Null);
            obj.insert("source".into(), json!("none"));
        }
    }
    push_note(
        obj,
        &format!("模型调用失败（{kind}）：{message}，本次结果未当作模型成功生成"),
    );
}

/// `bot_test` 预计算后的两种形态：无需模型的即时结果，或可移交后台线程执行的模型任务。
pub enum BotTestPrepared {
    Immediate(Result<Value, ErrorInfo>),
    Async(Box<BotTestJob>),
}

/// 已组装好全部只读输入的 `bot_test` 模型任务：不持有 `&Engine`/`&mut Engine`，可安全 `Send` 到
/// 短期 worker 线程执行慢模型调用，主线程发完 worker 立刻继续处理协议与 bot 投递泵。
/// 模型目录拉取 / 账户余额查询任务（全 owned 字段，交给短期 worker 线程执行 HTTP，绝不阻塞 engine 主线程）。
pub struct BotModelsJob {
    pub action: String,
    pub base_url: String,
    pub api_key: String,
    pub timeout_secs: u64,
}

impl BotModelsJob {
    /// 从配置路径与请求参数组装 owned 任务（含配置读盘/TOML 解析，供只读池 worker 内部调用）。
    pub fn prepare(
        cfg_path: &std::path::Path,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Self, wxlink_ipc::ErrorInfo> {
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("list_models");
        if action != "list_models" && action != "balance" {
            return Err(wxlink_ipc::ErrorInfo::new(
                "bad_params",
                format!("action 只能是 \"list_models\"（拉取模型列表）或 \"balance\"（查询账户余额），实际为 {action:?}"),
            ));
        }

        let cfg_llm = BotConfig::load_host(cfg_path).ok().and_then(|c| c.llm);
        let base_url = params
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| cfg_llm.as_ref().map(|l| l.base_url.trim().to_string()))
            .ok_or_else(|| {
                wxlink_ipc::ErrorInfo::new(
                    "bad_params",
                    "尚未配置模型接口地址：请先保存 [llm].base_url 或在请求里传入 base_url",
                )
            })?;
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(wxlink_ipc::ErrorInfo::new(
                "bad_params",
                format!("base_url 必须以 http:// 或 https:// 开头（当前：{base_url}）"),
            ));
        }

        let raw_key = match params.get("api_key").and_then(Value::as_str) {
            Some(k) => k.trim().to_string(),
            None => cfg_llm
                .as_ref()
                .map(|l| l.api_key.trim().to_string())
                .unwrap_or_default(),
        };
        let api_key =
            if let Some(var) = raw_key.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                std::env::var(var).map_err(|_| {
                    wxlink_ipc::ErrorInfo::new(
                        "bad_params",
                        format!("api_key 引用的环境变量 {var} 未设置，无法请求模型接口"),
                    )
                })?
            } else {
                raw_key
            };
        if action == "balance" && api_key.is_empty() {
            return Err(wxlink_ipc::ErrorInfo::new(
                "bad_params",
                "查询账户余额需要填写 api_key",
            ));
        }

        let timeout_secs = params
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(2, 30);

        Ok(Self {
            action: action.to_string(),
            base_url,
            api_key,
            timeout_secs,
        })
    }

    pub fn run(self) -> Result<Value, String> {
        self.run_with_cancel(CancelFlag::new())
    }

    pub fn run_with_cancel(self, cancel: CancelFlag) -> Result<Value, String> {
        match self.action.as_str() {
            "balance" => wxlink_assistant::billing::fetch_balance_json(
                &self.base_url,
                &self.api_key,
                self.timeout_secs,
                &cancel,
            ),
            _ => wxlink_assistant::billing::fetch_catalog_enriched_json(
                &self.base_url,
                &self.api_key,
                self.timeout_secs,
                &cancel,
            ),
        }
    }

    pub fn run_response_with_cancel(self, req_id: u64, cancel: CancelFlag) -> wxlink_ipc::Response {
        match self.run_with_cancel(cancel) {
            Ok(v) => wxlink_ipc::Response::ok(req_id, v),
            Err(msg) => wxlink_ipc::Response::err(
                req_id,
                wxlink_ipc::ErrorInfo::new("model_query_failed", msg),
            ),
        }
    }
}

pub struct BotTestJob {
    base: serde_json::Map<String, Value>,
    request: CompletionRequest,
    max_reply_chars: usize,
    segmented_reply: wxlink_assistant::SegmentedReplyConfig,
    static_fallback: Option<String>,
    executor: Arc<dyn ModelExecutor>,
}

impl BotTestJob {
    pub fn run(self) -> Value {
        self.run_with_cancel(CancelFlag::new())
    }

    pub fn run_with_cancel(self, cancel: CancelFlag) -> Value {
        let mut obj = self.base;
        match self.executor.execute_chat(self.request, cancel) {
            Ok(resp) => {
                let (cleaned, _) = wxlink_assistant::reply_style::prepare_llm_segments(
                    &resp.text,
                    self.max_reply_chars,
                    &self.segmented_reply,
                );
                if !cleaned.is_empty() {
                    obj.insert("reply".into(), json!(cleaned));
                    obj.insert("source".into(), json!("llm"));
                    obj.insert("llm_ms".into(), json!(resp.elapsed_ms));
                    obj.insert("failure".into(), Value::Null);
                } else {
                    apply_test_failure(
                        &mut obj,
                        "invalid_response",
                        "模型返回为空或清洗后为空",
                        &self.static_fallback,
                    );
                }
            }
            Err(f) => {
                apply_test_failure(&mut obj, &f.kind, &f.message, &self.static_fallback);
            }
        }
        Value::Object(obj)
    }

    #[cfg(test)]
    pub fn run_response(self, req_id: u64) -> wxlink_ipc::Response {
        self.run_response_with_cancel(req_id, CancelFlag::new())
    }

    pub fn run_response_with_cancel(self, req_id: u64, cancel: CancelFlag) -> wxlink_ipc::Response {
        wxlink_ipc::Response::ok(req_id, self.run_with_cancel(cancel))
    }
}

/// `bot_test` 沙盒试算的可 Send 上下文：把历史/图片只读 I/O 与模型执行一起放到后台 worker，主线程零阻塞。
#[derive(Clone)]
pub struct BotTestRunner {
    /// 生产路径的历史 SQL 与图片像素只读来源；单测路径改读内存 `test_history`，故测试编译下允许未读。
    #[cfg_attr(test, allow(dead_code))]
    svc: Service,
    cfg_path: PathBuf,
    mood_path: PathBuf,
    model_exec: Arc<SwappableModelExecutor>,
    model_hook: Arc<RwLock<Option<Arc<dyn ModelExecutor>>>>,
    #[cfg(not(test))]
    image_key_cache: Arc<ImageKeyCache>,
    #[cfg(test)]
    test_history: Arc<RwLock<TestHistoryData>>,
}

impl BotTestRunner {
    fn read_history_rows(
        &self,
        conv: &str,
        limit: usize,
    ) -> Result<Vec<wxlink_message::MessageRow>, String> {
        #[cfg(test)]
        {
            let guard = self.test_history.read().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.errors.get(conv) {
                return Err(err.clone());
            }
            let rows = guard.rows.get(conv).cloned().unwrap_or_default();
            let start = rows.len().saturating_sub(limit);
            Ok(rows[start..].to_vec())
        }
        #[cfg(not(test))]
        self.svc
            .read_messages(conv, limit)
            .map_err(|e| e.to_string())
    }

    fn read_image_url_for_bot_test(
        &self,
        conv: &str,
        row: &wxlink_message::MessageRow,
        max_edge: u32,
        quality: u8,
    ) -> Result<Option<String>, String> {
        #[cfg(not(test))]
        {
            wxlink_core::media::read_message_image_for_llm(
                &self.svc,
                conv,
                row,
                max_edge,
                quality,
                &self.image_key_cache,
            )
        }
        #[cfg(test)]
        {
            let _ = (conv, max_edge, quality);
            Ok(self
                .test_history
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .images
                .get(&row.local_id)
                .cloned())
        }
    }

    pub fn prepare(
        &self,
        target: &str,
        text: &str,
        sender: Option<&str>,
        is_group: Option<bool>,
        mode: Option<&str>,
        include_images: bool,
    ) -> Result<BotTestPrepared, ErrorInfo> {
        let text_trim = text.trim();
        if text_trim.is_empty() {
            return Err(ErrorInfo::new("bad_params", "试算消息 text 不能为空"));
        }
        let mode_norm = mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("reply");
        if mode_norm != "reply" && mode_norm != "context_only" {
            return Err(ErrorInfo::new(
                "bad_params",
                format!("mode 必须是 reply 或 context_only，实际为 {mode_norm}"),
            ));
        }

        // 沙盒用 load_host（parse_host，不跑严格 validate）：即使 targets/allow 还是半成品或目标不在 allow，
        // 也照常组装上下文与 messages_preview，并在 gate 里如实告诉用户会被哪条门禁拦下。
        let bot_cfg = BotConfig::load_host(&self.cfg_path)
            .map_err(|e| ErrorInfo::new("bad_params", format!("读取试算配置失败: {e}")))?;
        let target_trim = target.trim();
        let is_group_flag = is_group.unwrap_or_else(|| {
            target_trim.ends_with("@chatroom") || target_trim.starts_with("Msg_")
        });
        let lookup_target = if target_trim.is_empty() {
            "preview"
        } else {
            target_trim
        };
        let now_unix = unix_now_secs();

        let mut notes: Vec<String> = Vec::new();
        // 给了 target 总是尝试读真实历史（即使 bot 没在运行）；读失败不 panic，在 note 显著提醒并按零历史试算。
        let history_rows = if !target_trim.is_empty() {
            match self.read_history_rows(target_trim, HISTORY_WINDOW) {
                Ok(rows) => rows,
                Err(e) => {
                    notes.push(format!("历史读取失败（已按零历史试算）：{e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        // 沙盒只读心情视图：独立打开同一账本文件，只调 state_block_for（克隆衰减视图、不落盘、不插默认用户），
        // 绝不通过 supervisor mood_command 做写操作，也不改线上心情/记忆账本。
        let state_input = if target_trim.is_empty() {
            None
        } else {
            let scope = if is_group_flag {
                MemoryScope::group("", target_trim)
            } else {
                MemoryScope::private("", target_trim)
            };
            let store = MoodStore::open(&self.mood_path);
            if let Some(w) = store.load_warning() {
                notes.push(format!("心情账本读取告警（本次未使用其状态）：{w}"));
            }
            store
                .state_block_for(&scope, now_unix.saturating_mul(1000))
                .as_ref()
                .map(StateBlockInput::from)
        };

        let sender_t = sender.map(str::trim).filter(|s| !s.is_empty());
        let sender_wxid = sender_t.filter(|s| wxlink_message::is_wechat_username(s));
        let sender_name = sender_t.filter(|s| !wxlink_message::is_opaque_id_label(s));
        let speaker = sender_name
            .or(if target_trim.is_empty() {
                None
            } else {
                Some(target_trim)
            })
            .unwrap_or("对方")
            .to_string();

        let bundle = build_preview(
            &bot_cfg,
            target_trim,
            sender_wxid,
            sender_name,
            text_trim,
            is_group_flag,
            &history_rows,
            state_input,
            now_unix,
        );

        let llm_enabled = bot_cfg.llm.as_ref().is_some_and(|l| l.enabled);
        let llm_disabled_reason = if llm_enabled {
            self.model_exec
                .circuit_reason()
                .map(|s| json!(s))
                .unwrap_or(Value::Null)
        } else {
            json!("enabled=false 或未配置 [llm]")
        };
        let messages_preview: Vec<Value> = bundle
            .plan
            .messages
            .iter()
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();
        let note_val = if notes.is_empty() {
            Value::Null
        } else {
            json!(notes.join("；"))
        };

        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(true));
        obj.insert("target".into(), json!(target_trim));
        obj.insert("is_group".into(), json!(is_group_flag));
        obj.insert("speaker".into(), json!(speaker));
        obj.insert("reply".into(), Value::Null);
        obj.insert("source".into(), Value::Null);
        obj.insert("llm_ms".into(), Value::Null);
        obj.insert("context".into(), context_stats_json(&bundle.plan.stats));
        obj.insert("system_preview".into(), json!(bundle.plan.system_prompt));
        obj.insert("note".into(), note_val);
        obj.insert(
            "gate".into(),
            json!({
                "would_trigger": bundle.gate.would_trigger,
                "blocked_by": bundle.gate.blocked_by,
                "reason": bundle.gate.reason,
            }),
        );
        obj.insert("llm_enabled".into(), json!(llm_enabled));
        obj.insert("llm_disabled_reason".into(), llm_disabled_reason);
        obj.insert("messages_preview".into(), json!(messages_preview));
        obj.insert("images_attached".into(), json!(0u64));
        obj.insert("failure".into(), Value::Null);

        if include_images {
            let will_attach_pixels = mode_norm == "reply"
                && bot_cfg.multimodal.enable
                && llm_enabled
                && bundle.rule_hit.is_none();
            if !will_attach_pixels {
                let why = if mode_norm != "reply" {
                    "「只看上下文」模式不调用模型、不读取图片像素"
                } else if !bot_cfg.multimodal.enable {
                    "多模态总开关 [multimodal].enable 未开启（线上同样不会看图）"
                } else if bundle.rule_hit.is_some() {
                    "命中本地规则直接回复，不调用模型也不读图"
                } else {
                    "模型未启用，未调用模型"
                };
                push_note(
                    &mut obj,
                    &format!("勾选了附带本地图片，但本次未进入多模态模型调用：{why}"),
                );
            }
        }
        if bot_cfg.multimodal.enable && !include_images {
            push_note(
                &mut obj,
                "多模态图片理解已开启：线上收到图片且过门禁时会自动读取像素附图；沙盒未勾选 include_images 时为纯文本组装，不读取本地图片文件",
            );
        }

        if mode_norm == "context_only" {
            let mut n =
                "context_only 模式：只组装上下文与门禁判定，未调用模型、未消耗配额、未修改心情"
                    .to_string();
            if let Some((rule_text, code)) = &bundle.rule_hit {
                n.push_str(&format!(
                    "；若走真实回复当前会命中规则（来源 {code}，回复预览：{rule_text}）"
                ));
            }
            push_note(&mut obj, &n);
            return Ok(BotTestPrepared::Immediate(Ok(Value::Object(obj))));
        }

        if let Some((rule_reply, code)) = bundle.rule_hit {
            obj.insert("reply".into(), json!(rule_reply));
            obj.insert("source".into(), json!(code));
            return Ok(BotTestPrepared::Immediate(Ok(Value::Object(obj))));
        }

        let static_fallback = static_fallback_for(&bot_cfg, lookup_target);
        if !llm_enabled {
            if let Some(fb) = &static_fallback {
                obj.insert("reply".into(), json!(fb));
                obj.insert("source".into(), json!("fallback"));
            } else {
                push_note(&mut obj, "未配置 LLM 且未命中规则/兜底");
            }
            return Ok(BotTestPrepared::Immediate(Ok(Value::Object(obj))));
        }

        let Some(l) = bot_cfg.llm.as_ref() else {
            return Ok(BotTestPrepared::Immediate(Ok(Value::Object(obj))));
        };
        // 走到这里确定会调模型才读像素（与线上状态机一致）；图片 base64 只放进请求，不进 IPC 的 messages_preview。
        let mut req_messages = bundle.plan.messages;
        if include_images && bot_cfg.multimodal.enable {
            let mm = &bot_cfg.multimodal;
            let cap = mm.max_images_per_turn.clamp(1, 4);
            let mut picked: Vec<&wxlink_message::MessageRow> = history_rows
                .iter()
                .rev()
                .filter(|r| r.kind == "image")
                .take(cap)
                .collect();
            picked.reverse();
            let cand_count = picked.len();
            let mut urls: Vec<String> = Vec::with_capacity(cand_count);
            let mut first_err: Option<String> = None;
            for r in &picked {
                match self.read_image_url_for_bot_test(
                    target_trim,
                    r,
                    mm.max_image_edge,
                    mm.jpeg_quality,
                ) {
                    Ok(Some(u)) if !u.trim().is_empty() => {
                        if !urls.contains(&u) {
                            urls.push(u);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if first_err.is_none() {
                            let short: String = e.chars().take(120).collect();
                            first_err = Some(short);
                        }
                    }
                }
            }
            let images_attached = urls.len();
            if !urls.is_empty() {
                if let Some(last_user) = req_messages.iter_mut().rev().find(|m| m.role == "user") {
                    let attached_line = format!(
                        "\n（沙盒试算：本条已真实附带该会话最近 {} 张本地图片像素，请直接看图回答）",
                        urls.len(),
                    );
                    last_user.content.push_str(&attached_line);
                    last_user.images = urls;
                }
            }
            if images_attached > 0 {
                let missed = cand_count - images_attached;
                let extra = if missed > 0 {
                    format!("，另有 {missed} 张本地暂缺未附上")
                } else {
                    String::new()
                };
                push_note(
                    &mut obj,
                    &format!(
                        "沙盒已真实读取并附带 {images_attached} 张本地图片像素发给模型（仅内存处理，未向微信发送任何消息）{extra}"
                    ),
                );
            } else if cand_count == 0 {
                push_note(
                    &mut obj,
                    "试算请求附带图片，但目标会话历史里未找到图片消息，本次未附图（images_attached=0）",
                );
            } else if let Some(err) = &first_err {
                let friendly = if err.contains("encrypted_v2_key_mismatch") {
                    "本地图片文件与当前解密密钥不匹配（图片可能尚未在电脑下载完成或为特殊来源封包）"
                } else if err.contains("encrypted_v2_key_missing") {
                    "V2 图片密钥尚未就绪"
                } else if err.contains("dat_tail_xor_key_unresolved") {
                    "图片尾部加密格式暂不支持完整解码"
                } else if err.contains("EOI") {
                    "图片文件未完整解密，已拒绝发送残缺画面"
                } else {
                    err.as_str()
                };
                push_note(
                    &mut obj,
                    &format!(
                        "试算找到 {cand_count} 张候选图片但读取失败（{friendly}），本次未附像素（images_attached=0），模型并未看到图片画面"
                    ),
                );
            } else {
                push_note(
                    &mut obj,
                    &format!(
                        "试算找到 {cand_count} 张候选图片但本地暂未读取成功（可能 V2 密钥仍在后台探测或图片尚未下载到本机），本次未附像素（images_attached=0），模型并未看到图片画面"
                    ),
                );
            }
            obj.insert("images_attached".into(), json!(images_attached as u64));
        }
        let executor = self
            .model_hook
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.model_exec) as Arc<dyn ModelExecutor>);
        let request = CompletionRequest {
            model: l.model.clone(),
            messages: req_messages,
            max_tokens: l.max_tokens,
            temperature: Some(l.temperature),
            stream: true,
            json_mode: false,
            include_usage: true,
            strip_images_on_reject: bot_cfg.multimodal.vision_fallback_text_only,
            tools: Vec::new(),
            tool_choice: None,
            strip_tools_on_reject: false,
            top_p: l.top_p,
            presence_penalty: l.presence_penalty,
            timeout_total: Duration::from_secs(l.timeout_secs.clamp(1, 45)),
        };
        Ok(BotTestPrepared::Async(Box::new(BotTestJob {
            base: obj,
            request,
            max_reply_chars: l.max_reply_chars,
            segmented_reply: bot_cfg.segmented_reply.clone(),
            static_fallback,
            executor,
        })))
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestHistoryData {
    rows: std::collections::HashMap<String, Vec<wxlink_message::MessageRow>>,
    errors: std::collections::HashMap<String, String>,
    titles: std::collections::HashMap<String, String>,
    images: std::collections::HashMap<String, String>,
}

/// 历史源：生产委托共享只读快照后端的 `WechatHistorySource`；单测只读合成历史表，
/// 保证即使本机微信正在运行，单测也绝不会扫真实用户数据库。
struct EngineHistorySource {
    #[cfg(not(test))]
    inner: WechatHistorySource,
    #[cfg(not(test))]
    vault_svc: Service,
    #[cfg(test)]
    test_data: Arc<RwLock<TestHistoryData>>,
}

impl HistorySource for EngineHistorySource {
    fn read_history(
        &self,
        account_id: &str,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<wxlink_message::MessageRow>, String> {
        #[cfg(test)]
        {
            let _ = account_id;
            let guard = self.test_data.read().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.errors.get(conversation_id) {
                return Err(err.clone());
            }
            let rows = guard.rows.get(conversation_id).cloned().unwrap_or_default();
            let start = rows.len().saturating_sub(limit);
            Ok(rows[start..].to_vec())
        }
        #[cfg(not(test))]
        self.inner.read_history(account_id, conversation_id, limit)
    }

    fn conversation_title(
        &self,
        account_id: &str,
        conversation_id: &str,
        is_group: bool,
    ) -> Option<String> {
        #[cfg(test)]
        {
            let _ = (account_id, is_group);
            self.test_data
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .titles
                .get(conversation_id)
                .cloned()
        }
        #[cfg(not(test))]
        self.inner
            .conversation_title(account_id, conversation_id, is_group)
    }

    fn read_image_data_url(&self, req: &ImageFetchRequest<'_>) -> Result<Option<String>, String> {
        #[cfg(not(test))]
        {
            self.inner.read_image_data_url(req)
        }
        #[cfg(test)]
        {
            Ok(self
                .test_data
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .images
                .get(&req.row.local_id)
                .cloned())
        }
    }

    fn group_members_summary(
        &self,
        account_id: &str,
        group_id: &str,
        limit: usize,
    ) -> Result<String, String> {
        #[cfg(not(test))]
        {
            crate::ext_read::agent_group_members_summary(
                &self.vault_svc,
                account_id,
                group_id,
                limit,
            )
        }
        #[cfg(test)]
        {
            let _ = (account_id, group_id, limit);
            Ok("群测试摘要（单测替身）".to_string())
        }
    }

    fn search_moments_summary(
        &self,
        account_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<String, String> {
        #[cfg(not(test))]
        {
            crate::ext_read::agent_moments_summary(&self.vault_svc, account_id, query, limit)
        }
        #[cfg(test)]
        {
            let _ = (account_id, query, limit);
            Ok("朋友圈测试摘要（单测替身）".to_string())
        }
    }

    fn search_favorites_summary(
        &self,
        account_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<String, String> {
        #[cfg(not(test))]
        {
            crate::ext_read::agent_favorites_summary(&self.vault_svc, account_id, query, limit)
        }
        #[cfg(test)]
        {
            let _ = (account_id, query, limit);
            Ok("收藏夹测试摘要（单测替身）".to_string())
        }
    }
}

/// 监督器模型执行端口：生产固定委托热替换 `SwappableModelExecutor`；单测可挂内存假模型，
/// 同时接管主回复、心情 judge 与熔断原因，绝不发出真实 HTTP。
struct EngineModelExecutor {
    inner: Arc<SwappableModelExecutor>,
    hook: Arc<RwLock<Option<Arc<dyn ModelExecutor>>>>,
}

impl ModelExecutor for EngineModelExecutor {
    fn execute_chat(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        if let Some(h) = self.hook.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return h.execute_chat(req, cancel);
        }
        self.inner.execute_chat(req, cancel)
    }

    fn execute_judge(
        &self,
        req: CompletionRequest,
        cancel: CancelFlag,
    ) -> Result<CompletionResponse, SessionFailure> {
        if let Some(h) = self.hook.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return h.execute_judge(req, cancel);
        }
        self.inner.execute_judge(req, cancel)
    }

    fn circuit_reason(&self) -> Option<String> {
        if let Some(h) = self.hook.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return h.circuit_reason();
        }
        self.inner.circuit_reason()
    }

    fn runtime_metrics(&self) -> Option<wxlink_assistant::LlmMetrics> {
        if let Some(h) = self.hook.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return h.runtime_metrics();
        }
        self.inner.runtime_metrics()
    }
}

/// 单测物理发送接缝类型（`fn` 指针避免闭包捕获 `self` 引发借用冲突）。
#[cfg(test)]
type TestSendHookFn =
    fn(&mut Engine, &str, &str) -> Result<wxlink_core::service::SendOutcome, WxError>;

/// 按文件 `(len, mtime)` 与短 TTL 失效的内存缓存项（复用时不触发跨进程锁与 JSON 解析）。
struct FileStampCache<T> {
    stamp: Option<(u64, SystemTime)>,
    read_at: Instant,
    value: T,
}

struct DraftCountCache {
    stamp: Option<(u64, SystemTime)>,
    count: usize,
}

fn file_stamp(path: &std::path::Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// 元数据一致且未超 TTL 时直接复用缓存；`write_atomic` 走 rename 必改 mtime，跨进程写入立即失效。
fn cached_file_value<T: Clone>(
    slot: &Mutex<Option<FileStampCache<T>>>,
    path: &std::path::Path,
    max_age: Duration,
    load: impl FnOnce() -> T,
) -> T {
    let stamp = file_stamp(path);
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_ref() {
        if entry.stamp == stamp && entry.read_at.elapsed() < max_age {
            return entry.value.clone();
        }
    }
    let value = load();
    *guard = Some(FileStampCache {
        stamp,
        read_at: Instant::now(),
        value: value.clone(),
    });
    value
}

fn prune_numeric_backups(path: &std::path::Path, keep: usize) {
    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let prefix = format!("{fname}.bak-");
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut numbered: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        // DirEntry::file_type 不跟随符号链接：符号链接的 is_file() 为 false，不会误删链接目标。
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(n) = suffix.parse::<u64>() {
            numbered.push((n, entry.path()));
        }
    }
    // 按数字而非字符串字典序降序，保留最新的 keep 个时间戳备份。
    numbered.sort_by_key(|item| std::cmp::Reverse(item.0));
    for (_, p) in numbered.into_iter().skip(keep) {
        let _ = std::fs::remove_file(p);
    }
}

type ImagePreserveJob = Box<dyn FnOnce() + Send + 'static>;

/// 非阻塞投递图片保全任务：容量满或 worker 不可用时 best-effort 跳过并节流告警，绝不阻塞主线程。
fn enqueue_image_preserve_job(
    tx: &std::sync::mpsc::SyncSender<ImagePreserveJob>,
    job: ImagePreserveJob,
) -> bool {
    match tx.try_send(job) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
            static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
            let mut last = LAST_WARN.lock().unwrap_or_else(|e| e.into_inner());
            if last
                .as_ref()
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
            {
                *last = Some(Instant::now());
                tracing::warn!(
                    "图片保全队列已满或工作线程不可用，本轮 best-effort 跳过（不阻塞主线程）"
                );
            }
            false
        }
    }
}

#[cfg(not(test))]
fn image_preserve_sender() -> &'static std::sync::mpsc::SyncSender<ImagePreserveJob> {
    static SENDER: std::sync::OnceLock<std::sync::mpsc::SyncSender<ImagePreserveJob>> =
        std::sync::OnceLock::new();
    SENDER.get_or_init(|| {
        // 单常驻 worker + 容量 16 队列：替代原先每张图片裸 spawn 一个线程，突发图片洪峰不再撑爆线程数。
        let (tx, rx) = std::sync::mpsc::sync_channel::<ImagePreserveJob>(16);
        let spawned = std::thread::Builder::new()
            .name("wxlink-recall-media".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            });
        if let Err(e) = spawned {
            tracing::error!("启动图片保全常驻工作线程失败，后续图片保全任务将直接丢弃: {e}");
        }
        tx
    })
}

/// 引擎。
pub struct Engine {
    /// 注入入口。无状态，每次调用都新建一个便宜的。
    svc: Service,
    /// 线上 bot 与沙盒 `bot_test` 共享的图片密钥缓存（避免两处重复后台扫内存找 V2 密钥）。
    #[cfg(not(test))]
    image_key_cache: Arc<ImageKeyCache>,
    /// 实时撤回留档与扩展接口（路径 A 内置 `LiveArchiveRecall`，路径 B 预留 `External`）。
    recalls: Arc<wxlink_engine::recall::RecallHub>,
    /// 防撤回通道2 外部桥接运行器（默认关闭，配置 [recall_guard].enabled=true 才启动）。
    recall_guard: wxlink_engine::recall::EngineGuardBridge,
    /// 滑窗差集检测的上一轮完成时间（整轮最多每 15 秒一次，零注入开销）。
    last_recall_diff: Option<std::time::Instant>,
    /// 当前这一轮滑窗差集待查的 `(db, table, session)` 队列。
    ///
    /// 原先一轮在引擎主线程连续同步查完 10 个分库才返回，监控开着时每 15 秒就把
    /// `status` / `config_get` / bot 泵一起卡住。现在按单轮时间预算切片执行，
    /// 本轮没查完的留在队列里下个主循环节拍接着查（每片至少查 1 个库，绝不饿死）。
    recall_diff_queue: std::collections::VecDeque<(String, String, String)>,
    /// 会话缓存（30 秒 TTL）：与后台只读工作池共享，查询过程不持锁。
    cache: Arc<Mutex<SessionCache>>,
    /// 常驻 `BotSupervisor`（进程内只创建一次，`bot_set(false)` 只停 `running` 不销毁它）。
    ///
    /// 字段声明顺序刻意排在 `bot_lease` **之前**：Rust 结构体字段按声明顺序析构，
    /// 即使漏走显式 `Drop` 也先停监督器再释放跨进程租约，杜绝「租约已放给别人、旧实例还在发」。
    bot_supervisor: Option<BotSupervisor>,
    /// 监督器控制句柄（`bot_status`/`bot_mood`/`bot_mute` 在停止态也继续走它）。
    bot_handle: Option<BotSupervisorHandle>,
    /// 监督线程发回主线程的投递请求（Live 真发 / Draft 写草稿 / DryRun 直接回执）。
    bot_reply_rx: std::sync::mpsc::Receiver<ReplyJob>,
    /// `on_decision` 回调只做 `send` 转发的决策事件队列，主线程泵统一序列化与广播。
    bot_decision_rx: std::sync::mpsc::Receiver<SessionDecision>,
    /// 热替换底层 `LlmRunner` 的共享模型执行器（`bot_set` 与热重载更新它，不发网络）。
    model_exec: Arc<SwappableModelExecutor>,
    /// 单测/内部测试接缝可注入的模型执行器覆盖（生产恒为 None）。
    model_hook: Arc<RwLock<Option<Arc<dyn ModelExecutor>>>>,
    /// 非 `process_event` 入口（`bot_approve`/`bot_reject`）暂存、由主循环泵统一广播的事件。
    pending_broadcasts: Vec<wxlink_engine::events::Output>,
    /// 监督器当前生效的 `BotConfig`（供热重载 diff 与保留旧参数判断）。
    last_bot_cfg: BotConfig,
    /// 心情账本路径（生产为 `mood_state_path`，单测为实例私有临时文件）。
    mood_path: PathBuf,
    /// 本进程首次拿到 bot 租约后才做一次孤儿草稿认领恢复（防止误把正在审批的 Approving 退回）。
    orphan_drafts_recovered: bool,
    /// 单测历史合成表（同时供 `BotSupervisor` 的 `HistorySource`、`bot_test`、`bot_drafts` 读取）。
    #[cfg(test)]
    test_history: Arc<RwLock<TestHistoryData>>,
    /// 单测专属草稿/心情目录（每个 `Engine` 实例唯一，互不抢同一 `.lock` 文件）。
    #[cfg(test)]
    test_store_dir: PathBuf,
    /// 单测物理发送接缝（位于白名单与护栏双闸之后、常驻预热与 `svc.send` 之前）：生产不存在该字段，
    /// 单测默认 None 时直接返回错误，保证任何单测都绝不会真实注入或发微信。
    #[cfg(test)]
    test_send_hook: Option<TestSendHookFn>,
    /// 单测记录通过前置安全闸进入物理发送层的 `(target, text)`（断言 edited_text / 自动回复确实走到这里）。
    #[cfg(test)]
    recorded_test_sends: Vec<(String, String)>,
    /// bot 的 live 开关（跨停启与重启保持）。
    bot_live: bool,
    /// engine 启动时要不要自动恢复 bot。
    ///
    /// # 为什么需要它（真实事故）
    ///
    /// 2026-11-12 00:03 engine 自己崩了。GUI 虽然有自动重拉逻辑
    /// （见 gui/net.rs 的 relaunch_delay），但**重拉回来的 engine 是干净的**：
    /// bot 没在跑、监控也没在跑。
    ///
    /// 于是服务进入最迷惑的状态：界面全部正常（engine 已连接、微信运行中），
    /// 就是**一条消息都不回**。没有报错、没有红点，什么都没发生。
    ///
    /// 这个开关让「engine 起来」直接等于「bot 起来」，把恢复做完整。
    auto_start: bool,
    /// 配置文件路径。
    cfg_path: PathBuf,
    /// 所有已连接的客户端（事件广播目标）。
    clients: Arc<Mutex<Vec<ClientHandle>>>,
    /// 监视状态记录。
    watch: WatchState,
    /// 向 main 发监控控制命令。
    watch_cmd: Option<std::sync::mpsc::Sender<WatchCmd>>,
    /// 后台导出任务状态（非阻塞工作线程写入，export_status 只读读取）。
    export_job: Arc<Mutex<ExportJobState>>,
    /// 导出取消标志。
    export_cancel: Arc<AtomicBool>,
    /// Weixin.dll 版本护栏：微信升级/文件变化后暂停发送与自动回复。
    ///
    /// 不放进 core 层：core 的每次注入前校验仍然保留（那是最后一道闸），
    /// 这里负责的是**长驻进程的提前发现 + 状态展示 + 可恢复暂停**。
    dll_guard: DllGuard,
    /// 上次采集到的 Weixin.dll 快照（含 SHA256），用于「签名没变就不重读 12MB」。
    dll_probe: Option<DllSnapshot>,
    /// 待审批草稿队列（draft_mode 入队，engine 重启后仍可继续审批）。
    ///
    /// 和独立运行的 wxlink-bot 共用配置文件同目录的 bot-drafts.json；
    /// 审批发送前仍会重新读白名单、重查版本护栏。
    drafts: DraftStore,
    /// 配额状态短缓存：元数据未变且 1s 内复用已读 QuotaState，跳过跨进程锁与 JSON 解析。
    quota_state_cache: Mutex<Option<FileStampCache<wxlink_assistant::billing::QuotaStateSnapshot>>>,
    /// 限流运行状态短缓存：同上，避免每秒 status 都拿限流文件锁合并 JSON。
    ratelimit_state_cache: Mutex<Option<FileStampCache<Value>>>,
    /// `bot-config.toml` 短缓存：按文件 (len, mtime) 失效，避免每秒 status 重复读盘解析 TOML。
    host_cfg_cache: Mutex<Option<FileStampCache<Option<BotConfig>>>>,
    /// 草稿待审批条数缓存：按草稿文件 (mtime, len) 失效，外部 bot 写草稿立即重读。
    drafts_count_cache: Mutex<Option<DraftCountCache>>,
    /// 单测隔离用配额状态路径覆盖（生产恒无此字段，绝不读写默认线上配额文件）。
    #[cfg(test)]
    quota_path_override: Option<PathBuf>,
    /// 单测记录 ensure_resident_for_send 真发分支触发次数（单测下绝不写盘或注入）。
    #[cfg(test)]
    pub(crate) resident_ensure_calls: usize,
    /// 单测默认 `self.svc` 是真实 `Service::new`（只是不调用），展开备注白名单绝不能因此扫真实 `contact.db`；
    /// 只有测试显式调过 `replace_service_for_tests` 注入受控后端后才在单测里执行真实 `expand_allow`。
    #[cfg(test)]
    has_test_read_backend: bool,
    /// 隔离测试环境（单测或 `WXLINK_TEST_PIPE`）下的常驻开关内存模拟值。
    /// 一旦非 `None` 就只覆盖本 engine 的状态/读取模式判定，绝不读写全局 `resident.on`、owner 或心跳文件。
    resident_test_override: Option<bool>,
    /// 具名监控订阅中心；底层 `watch` 字段记录的始终是它的目标并集。
    watch_hub: wxlink_engine::watch_hub::WatchHub,
    /// 消息表名 -> 规范化会话 username（订阅目标变更时一次解析缓存，避免每条消息查 SQL）。
    table_conversations: std::collections::HashMap<String, String>,
    /// 已知群消息表集合（用于 `is_group` 判定）。
    group_tables: std::collections::HashSet<String>,
    /// bot 订阅解析后允许消费的表集合（MCP/legacy 额外订阅的表不进 bot）。
    bot_tables: std::collections::HashSet<String>,
    /// bot 订阅里未能规范化解析的目标（透传给 `bot_status.source.unresolved_tables`）。
    bot_unresolved: Vec<String>,
    /// 最近一条实际交给 bot 决策的消息时间（unix 毫秒）。
    last_bot_event_at: Option<i64>,
    /// 跨进程 bot 运行租约（持有期间防止独立 wxlink-bot 或其它 engine 双开）。
    bot_lease: Option<wxlink_core::bot_lease::BotRunnerLease>,
    /// 单测隔离用租约 scope（生产恒为 None，绝不碰生产默认互斥名）。
    bot_lease_test_scope: Option<String>,
    /// 单测隔离用 `wxlink-bot-runtime.json` 路径覆盖（生产恒为 None）。
    bot_state_path_override: Option<PathBuf>,
    /// 主循环停机标志（与 PipeServer stop_handle 及 Ctrl+C 共用同一 AtomicBool）。
    shutdown_flag: Option<Arc<AtomicBool>>,
    /// 后台导出工作线程句柄：停机时先置取消标志再有界 join，确保其私有快照后端析构。
    export_handle: Option<std::thread::JoinHandle<()>>,
    cleaned_up: bool,
}

/// 后台聊天记录导出任务状态快照。
#[derive(Debug, Clone, Default)]
pub struct ExportJobState {
    pub running: bool,
    pub job_id: u64,
    pub stage: String,
    pub target: String,
    pub target_index: usize,
    pub target_total: usize,
    pub rows_done: usize,
    pub rows_total: usize,
    pub message: String,
    pub canceled: bool,
    pub last_report: Option<ExportJobReport>,
    pub last_error: Option<String>,
}

impl ExportJobState {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "running": self.running,
            "job_id": self.job_id,
            "stage": self.stage,
            "target": self.target,
            "target_index": self.target_index,
            "target_total": self.target_total,
            "rows_done": self.rows_done,
            "rows_total": self.rows_total,
            "message": self.message,
            "canceled": self.canceled,
        });
        if let Some(rep) = &self.last_report {
            if let Ok(v) = serde_json::to_value(rep) {
                obj["last_report"] = v;
            }
        }
        if let Some(err) = &self.last_error {
            obj["last_error"] = json!(err);
        }
        obj
    }
}

/// 兼容 `Op::Backup` 的可选扩展参数。
#[derive(Debug, Clone, Default)]
pub struct BackupExtras {
    pub format: Option<ExportFormat>,
    pub include_media: bool,
    pub incremental: bool,
    pub overwrite: bool,
    pub after_time: Option<i64>,
    pub before_time: Option<i64>,
    pub senders: Vec<String>,
    pub kinds: Vec<String>,
    pub img_key: Option<String>,
    pub xwechat_dir: Option<PathBuf>,
}

/// 序列化一次为共享 `Arc<str>`，所有客户端共用同一份字符串内存。
fn serialize_event_arc(event: &Event) -> Option<Arc<str>> {
    match serde_json::to_string(event) {
        Ok(s) => Some(Arc::from(s)),
        Err(e) => {
            tracing::warn!("事件序列化为 JSON 失败，跳过本次广播: {e}");
            None
        }
    }
}

/// 锁内只做非阻塞 `try_send`：队列满（慢消费者）或断开的客户端立即从表中摘除，绝不阻塞 engine。
fn broadcast_serialized(clients: &Mutex<Vec<ClientHandle>>, payload: &Arc<str>) {
    let mut guard = clients.lock().unwrap_or_else(|e| e.into_inner());
    let before = guard.len();
    let mut full_dropped = 0usize;
    let mut dead_dropped = 0usize;
    guard.retain(|c| match c.tx.try_send(Arc::clone(payload)) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            full_dropped += 1;
            false
        }
        Err(TrySendError::Disconnected(_)) => {
            dead_dropped += 1;
            false
        }
    });
    let after = guard.len();
    drop(guard);

    if before != after {
        static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = LAST_WARN.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .as_ref()
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            *last = Some(Instant::now());
            tracing::warn!(
                full_dropped,
                dead_dropped,
                before,
                after,
                "广播摘除慢消费积压或断开的客户端（绝不向慢客户端无界堆积）"
            );
        }
    }
}

fn push_export_event(clients: &Arc<Mutex<Vec<ClientHandle>>>, st: &ExportJobState) {
    let ev = Event::new(event::EXPORT, st.to_json());
    if let Some(payload) = serialize_event_arc(&ev) {
        broadcast_serialized(clients, &payload);
    }
}

/// 常驻状态的一句话描述（给 GUI 直接显示）。
///
/// # 为什么要 engine 生成，而不是 GUI 自己拼
///
/// 四个状态组合（开关 × 存活）的语义只有这里最清楚。
/// 让 GUI 各自拼字符串，下次加一个状态就会有一处漏改 ——
/// 而这个项目已经因为「契约先改、实现没跟上」分叉过一次
/// （见 docs/lessons/protocol-doc-drift.md）。
/// 在 TOML 原文的**顶层区域**确保 `resident = true`，保留全部注释、缩进与换行风格。
///
/// 返回 `None` 表示顶层 `resident` 已是 `true`，无需写盘。
/// 只扫描第一个 `[表头]` 之前的键值对：既不会把 `[llm]` 等子表里的同名键误改掉，
/// 也不会把注释掉的 `# resident = true` 当成已配置。
fn ensure_resident_true_in_toml(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 20);
    let mut in_head = true;
    let mut inserted = false;

    for seg in text.split_inclusive('\n') {
        let line = seg.trim_end_matches(['\r', '\n']);
        let eol = &seg[line.len()..];
        let trimmed = line.trim_start();
        let is_comment = trimmed.starts_with('#');

        if in_head && !is_comment && trimmed.starts_with('[') {
            // 遇到第一个表头但顶层还没写过 resident：插到表头正前方，保持与下方表分隔
            if !inserted {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("resident = true\n\n");
                inserted = true;
            }
            in_head = false;
        }

        if in_head && !is_comment {
            if let Some(rest) = trimmed.strip_prefix("resident") {
                let after_key = rest.trim_start();
                if let Some(after_eq) = after_key.strip_prefix('=') {
                    let val = after_eq.split('#').next().unwrap_or("").trim();
                    if val == "true" {
                        return None;
                    }
                    let indent = &line[..line.len() - trimmed.len()];
                    // 保留用户写在行尾的说明注释（值与 # 之间统一补两个空格分隔）。
                    let comment = after_eq
                        .find('#')
                        .map(|p| format!("  {}", after_eq[p..].trim_end()))
                        .unwrap_or_default();
                    out.push_str(&format!("{indent}resident = true{comment}{eol}"));
                    inserted = true;
                    continue;
                }
            }
        }
        out.push_str(seg);
    }

    if !inserted {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("resident = true\n");
    }
    Some(out)
}

/// 判断 `apply_resident(want)` 是否可以完全幂等零动作返回。
///
/// 对 `want = true`（开启常驻）只有同时满足四条才允许早退不动：
/// 1. 开关文件已在；2. DLL 已在微信里驻留可用；3. **绑定宿主文件里的 PID 就是当前本 engine PID**；
/// 4. 驻留实例的加载方式就是当前配置的注入方式（`resident_mode` 为 `None` 表示
///    进程里没有实例，按可用处理）。配置从 standard 改成 reflective 后，旧的标准
///    模块必须先卸载再按新方式注入，否则会一直复用旧模块、改配置不生效。
fn should_noop_resident(
    want: bool,
    flag_on: bool,
    dll_alive: bool,
    owner_pid: Option<u32>,
    self_pid: u32,
    resident_mode: Option<wxlink_core::wechat::InjectMode>,
    want_mode: wxlink_core::wechat::InjectMode,
) -> bool {
    if want {
        flag_on
            && dll_alive
            && owner_pid == Some(self_pid)
            && resident_mode.is_none_or(|m| m == want_mode)
    } else {
        !flag_on
    }
}

/// 纯函数：计算切换读取模式时应施加的常驻开关变更（`Some(v)` 改开关，`None` 不动）。
///
/// 把切到「常驻关闭的注入读取」这个必然后端报错的状态挡在切换之前，同时让错误码可区分：
/// - `resident_payload` + `Some(false)`：明确拒绝 `resident_disabled`（两个开关互斥，不能一次全写坏）；
/// - 非隔离环境切 `resident_payload`：要求微信主进程在跑（否则 `not_running`），且变更后常驻为开
///   （否则 `resident_disabled`）；
/// - 切回 `readonly_snapshot`：始终允许，`resident=None` 不动常驻开关。
fn plan_resident_flag_for_mode(
    mode: &str,
    resident: Option<bool>,
    resident_now: bool,
    wechat_running: bool,
    isolated: bool,
) -> Result<Option<bool>, wxlink_ipc::ErrorInfo> {
    if mode != wxlink_core::service::READ_MODE_RESIDENT_PAYLOAD {
        return Ok(resident);
    }
    if resident == Some(false) {
        return Err(wxlink_ipc::ErrorInfo::new(
            "resident_disabled",
            "注入读取依赖常驻注入保持开启，不能与「关闭常驻」同时设置；如需关闭常驻请先切回解密读取（本次未修改读取方式与常驻开关）",
        ));
    }
    if isolated {
        return Ok(resident);
    }
    if !wechat_running {
        return Err(wxlink_ipc::ErrorInfo::new(
            "not_running",
            "未检测到运行中的微信主进程，无法启用注入读取；请先启动并登录微信后再切换（本次未修改读取方式与常驻开关）",
        ));
    }
    if !resident.unwrap_or(resident_now) {
        return Err(wxlink_ipc::ErrorInfo::new(
            "resident_disabled",
            "当前常驻注入开关未开启；切到注入读取后查询会被后端拒绝，请同时开启常驻（resident: true）后再切换（本次未修改读取方式与常驻开关）",
        ));
    }
    Ok(resident)
}

fn resident_state_label(enabled: bool, alive: bool, loaded: bool) -> &'static str {
    match (enabled, alive, loaded) {
        (true, true, _) => "常驻中：注入一次持续服务",
        (true, false, false) => "已开启，当前未加载（下次操作按需注入）",
        (true, false, true) => "已开启，模块在但心跳过期（下次操作会探测/降级）",
        (false, false, _) => "单次注入：每次操作注入一次",
        // 开关关着但心跳还新鲜 —— 上一次常驻还没退干净。
        // 这不是错误，DLL 会在下一轮发现开关没了自己走。
        (false, true, _) => "上次常驻正在退出",
    }
}

/// 会话缓存锁（中毒时取回内部值，绝不让缓存锁 panic 变成整个 engine 崩溃）。
pub(crate) fn lock_cache(cache: &Mutex<SessionCache>) -> std::sync::MutexGuard<'_, SessionCache> {
    cache.lock().unwrap_or_else(|p| p.into_inner())
}

/// `Service` 级历史读取（后台只读 worker 与 `Engine::read` 共用）。
pub(crate) fn read_with_service(
    svc: &Service,
    target: &str,
    limit: usize,
) -> Result<Value, WxError> {
    let rows = svc.read_messages(target, limit)?;
    Ok(Engine::read_response(target, &rows))
}

/// `Service` 级联系人搜索（后台只读 worker 与 `Engine::search` 共用）。
pub(crate) fn search_with_service(
    svc: &Service,
    keyword: &str,
    limit: usize,
) -> Result<Value, WxError> {
    let cs = svc.search_contacts(keyword, limit)?;
    let unnamed_rooms: Vec<String> = cs
        .iter()
        .filter(|c| c.is_group() && c.display() == c.username)
        .map(|c| c.username.clone())
        .collect();
    let room_titles = if unnamed_rooms.is_empty() {
        std::collections::HashMap::new()
    } else {
        wxlink_core::group::resolve_unnamed_chatrooms(svc, &unnamed_rooms, None)
    };
    let list: Vec<Value> = cs
        .iter()
        .map(|c| {
            let mut display = c.display();
            if let Some(title) = room_titles.get(&c.username) {
                display = title.clone();
            }
            json!({
                "wxid": c.username,
                "alias": c.alias,
                "nick_name": c.nick_name,
                "remark": c.remark,
                "display": display,
                "is_group": c.is_group(),
            })
        })
        .collect();
    Ok(json!({
        "ok": true,
        "count": list.len(),
        "contacts": list,
    }))
}

/// 共享缓存版会话列表：慢扫描在缓存锁外做，主线程与后台只读 worker 共用同一份缓存。
pub(crate) fn sessions_via_cache(
    svc: &Service,
    cache: &Mutex<SessionCache>,
    limit: usize,
    include_empty: bool,
    refresh: bool,
) -> Result<Value, WxError> {
    let need_scan = refresh || !lock_cache(cache).covers(limit, include_empty);

    if need_scan {
        let t0 = Instant::now();
        let d = discover_sessions(svc, limit, include_empty)?;
        let cost_ms = t0.elapsed().as_millis() as u64;
        tracing::info!("会话扫描完成: {} 个, {} ms", d.sessions.len(), cost_ms);
        lock_cache(cache).store_with_meta(d, cost_ms, limit, include_empty);
    }

    // ★ 不能 expect。
    //
    // 这个函数在处理**用户请求**的主线程路径上，而 release 是
    // `panic = "abort"` —— 这里 panic 一次就是整个 engine 被
    // __fastfail 干掉（GUI、bot、监控全部停摆，且屏幕上毫无提示）。
    //
    // 逻辑上「刚 store 过所以一定有」，但缓存是被多线程共享的，
    // 任何一次意外的失效都不该变成整个服务崩溃。返回错误让调用方
    // 自己重试，代价小得多。
    let cached_snap = lock_cache(cache).get().cloned();
    let Some(snap) = cached_snap else {
        return Err(WxError::Other(
            "会话缓存意外为空（扫描后仍没拿到快照）。再调一次即可。".into(),
        ));
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|x| x.as_secs() as i64)
        .unwrap_or(0);

    let list: Vec<Value> = snap
        .sessions
        .iter()
        .filter(|s| include_empty || s.total > 0)
        .take(limit)
        .map(|s| {
            let idle = s.idle_secs(now);
            json!({
                "username": s.username,
                "display": s.display,
                "is_group": s.is_group,
                "table": s.table,
                "last_time": s.last_time,
                // -1 表示从来没说过话
                "idle_seconds": if idle == i64::MAX { -1 } else { idle },
                "total": s.total,
                "dbs": s.dbs,
            })
        })
        .collect();

    let age_secs = lock_cache(cache).age_secs();
    Ok(json!({
        "ok": true,
        "cached": !need_scan,
        "age_secs": age_secs,
        "cost_ms": snap.cost_ms,
        "count": list.len(),
        "tables_scanned": snap.tables_scanned,
        "resolved": snap.resolved,
        "failed_dbs": snap.failed_dbs,
        "closed_dbs": snap.closed_dbs,
        "sessions": list,
    }))
}

pub(crate) fn read_media_with_service(
    svc: &Service,
    image_key_cache: &Arc<wxlink_core::media::ImageKeyCache>,
    target: &str,
    db: &str,
    local_id: &str,
    limit: usize,
) -> Result<Value, WxError> {
    let rows = svc.read_messages(target, limit.clamp(1, 500))?;
    let found = rows
        .iter()
        .find(|r| r.local_id == local_id && (db.is_empty() || r.db == db))
        .or_else(|| rows.iter().find(|r| r.local_id == local_id))
        .ok_or_else(|| {
            WxError::Other(format!(
                "在最近 {limit} 条消息中未找到 local_id={local_id}（可先点击「加载更多」再试）"
            ))
        })?;
    Ok(wxlink_core::media::read_message_detail_and_media(
        svc,
        target,
        found,
        image_key_cache,
    ))
}

pub(crate) fn tables_with_service(svc: &Service, db: &str) -> Result<Value, WxError> {
    let list = svc.list_tables(db)?;
    let rows: Vec<Value> = list
        .iter()
        .map(|(n, c)| {
            json!({
                "name": n,
                "rows": if *c < 0 { Value::Null } else { json!(c) },
            })
        })
        .collect();
    Ok(json!({
        "ok": true,
        "db": db,
        "table_count": rows.len(),
        "tables": rows,
    }))
}

pub(crate) fn backup_with_service(
    svc: &Service,
    target: Option<String>,
    db: Option<String>,
    table: Option<String>,
    out_path: &str,
    extras: BackupExtras,
) -> Result<Value, WxError> {
    let out = PathBuf::from(out_path);
    let fmt = extras.format.unwrap_or(ExportFormat::Sqlite);
    let use_legacy_raw = fmt == ExportFormat::Sqlite
        && !extras.include_media
        && !extras.incremental
        && !extras.overwrite
        && extras.after_time.is_none()
        && extras.before_time.is_none()
        && extras.senders.is_empty()
        && extras.kinds.is_empty();

    if use_legacy_raw {
        let stats = match (target, db, table) {
            (Some(t), _, _) if !t.is_empty() => svc.export_session(&t, &out),
            (_, Some(d), Some(t)) if !d.is_empty() && !t.is_empty() => {
                svc.export_table(&d, &t, &out)
            }
            _ => {
                return Err(WxError::Other(
                    "必须给 target（整会话），或者 db + table（单表）".into(),
                ))
            }
        }?;

        return Ok(json!({
            "ok": true,
            "format": "sqlite",
            "table": stats.table,
            "rows": stats.rows,
            "shards": stats.shards,
            "bytes": stats.bytes,
            "seconds": (stats.seconds * 10.0).round() / 10.0,
            "out_path": stats.out_path,
        }));
    }

    let target_str = target
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WxError::Other("指定高级导出选项时必须提供 target".into()))?;
    let opts = ExportOptions {
        format: fmt,
        targets: vec![target_str],
        out_path: out,
        after_time: extras.after_time,
        before_time: extras.before_time,
        senders: extras.senders,
        kinds: extras.kinds,
        include_media: extras.include_media,
        incremental: extras.incremental,
        overwrite: extras.overwrite,
        xwechat_dir: extras.xwechat_dir,
        img_key: extras.img_key,
        from_db: None,
    };
    let rep = export_with_service(svc, &opts, None, |_| {})?;
    let first = rep.targets.first().cloned().unwrap_or_default();
    let bytes = std::fs::metadata(&first.out_path)
        .map(|m| m.len())
        .unwrap_or(0);
    Ok(json!({
        "ok": true,
        "format": first.format,
        "table": "",
        "rows": first.rows,
        "new_rows": first.new_rows,
        "shards": first.shards,
        "bytes": bytes,
        "seconds": (rep.seconds * 10.0).round() / 10.0,
        "out_path": first.out_path,
        "media_ok": first.media_ok,
        "media_missing": first.media_missing,
        "media_v2_missing": first.media_v2_missing,
    }))
}

impl Engine {
    /// 建引擎。
    pub fn new(cfg_path: PathBuf, clients: Arc<Mutex<Vec<ClientHandle>>>) -> Self {
        let _ = START.set(Instant::now());
        #[cfg(test)]
        let test_store_dir = {
            static STORE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let seq = STORE_SEQ.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "wxlink-engine-unit-store-{}-{seq}",
                std::process::id()
            ))
        };
        // 单测的草稿与心情文件按 Engine 实例放进独立临时目录：
        // 既避开真实用户数据目录（%LOCALAPPDATA%\WxLink 或 RuntimePaths data_dir），
        // 也避免同一进程内并行单测共享 default_path 文件锁互相串数据。
        #[cfg(test)]
        let drafts = DraftStore::new(test_store_dir.join("bot-drafts.json"));
        #[cfg(not(test))]
        let drafts = DraftStore::new(wxlink_assistant::draft::default_path(&cfg_path));
        #[cfg(test)]
        let mood_path = test_store_dir.join("bot-state.json");
        #[cfg(not(test))]
        let mood_path = wxlink_assistant::paths::mood_state_path(&cfg_path);
        #[cfg(test)]
        let test_history = Arc::new(RwLock::new(TestHistoryData::default()));

        let mut svc = Service::new(Config::default());
        // 实验性 opt-in：只有显式设置精确值才切换；默认、拼错都保持零注入快照。
        if wxlink_core::resident_read::selected_by_env() {
            svc = svc.with_resident_payload_reads();
        }

        // 宿主配置允许半成品（空 targets/allow），故用 load_host 解析；语法都坏时兜底空配置，
        // 且 initial_running 恒为 false（非 running 状态机忽略一切 Incoming/Tick，空配置启动安全）。
        // 注入方式（standard/reflective）是进程级设置：只有真的读到配置文件才写入 core，
        // 读不到/语法坏时保持「未配置」让状态来源显示 default，而不是假装用户写了 standard。
        // 之后热重载改配置也走 apply_config_runtime_effects 同步；环境变量
        // WXLINK_INJECT_MODE 仍然优先（见 core::wechat::inject_mode_with_source）。
        let init_cfg = match BotConfig::load_host(&cfg_path) {
            Ok(cfg) => {
                wxlink_core::wechat::apply_config_inject_mode(&cfg.inject_mode);
                cfg
            }
            Err(_) => BotConfig::default(),
        };
        let model_exec = Arc::new(SwappableModelExecutor::new(None, None));
        model_exec.update_from_llm(init_cfg.llm.as_ref());
        let model_hook: Arc<RwLock<Option<Arc<dyn ModelExecutor>>>> = Arc::new(RwLock::new(None));

        let recalls = Arc::new(if cfg!(test) {
            wxlink_engine::recall::RecallHub::in_memory()
        } else {
            let recall_path = mood_path
                .parent()
                .map(|dir| dir.join("live-recalls.json"))
                .unwrap_or_else(|| PathBuf::from("live-recalls.json"));
            wxlink_engine::recall::RecallHub::open(recall_path)
        });
        let initial_guard_profile =
            wxlink_core::recall_guard::resolve_current_profile_file(&svc.config.profiles_dir).ok();
        let recall_guard = wxlink_engine::recall::EngineGuardBridge::start(
            Arc::clone(&recalls),
            svc.clone(),
            initial_guard_profile,
            init_cfg.inject_mode.clone(),
        );
        #[cfg(not(test))]
        let image_key_cache = Arc::new(ImageKeyCache::default());
        let (reply_tx, bot_reply_rx) = std::sync::mpsc::channel::<ReplyJob>();
        let (decision_tx, bot_decision_rx) = std::sync::mpsc::channel::<SessionDecision>();
        let history_source: Arc<dyn HistorySource> = Arc::new(EngineHistorySource {
            #[cfg(not(test))]
            inner: WechatHistorySource::new(svc.clone())
                .with_image_key_cache(Arc::clone(&image_key_cache)),
            #[cfg(not(test))]
            vault_svc: svc.clone(),
            #[cfg(test)]
            test_data: Arc::clone(&test_history),
        });
        let model_executor: Arc<dyn ModelExecutor> = Arc::new(EngineModelExecutor {
            inner: Arc::clone(&model_exec),
            hook: Arc::clone(&model_hook),
        });
        let mood_store = MoodStore::open(&mood_path);
        if let Some(w) = mood_store.load_warning() {
            tracing::warn!(path = %mood_path.display(), "心情账本加载告警: {w}");
        }
        // 回调跑在监督线程上，只做无界 channel send（绝不在这里做磁盘 IO 或锁 Engine）。
        let on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync> =
            Arc::new(move |d: SessionDecision| {
                let _ = decision_tx.send(d);
            });
        #[cfg(not(test))]
        let init_sm_cfg = {
            let mut c = init_cfg.clone();
            c.allow = svc.expand_allow(&init_cfg.allow);
            c
        };
        #[cfg(test)]
        let init_sm_cfg = init_cfg.clone();
        let session_overrides_path =
            Some(wxlink_assistant::session_overrides::default_overrides_path_for_mood(&mood_path));
        let (bot_supervisor, bot_handle) = match BotSupervisor::start_with_overrides(
            init_sm_cfg,
            history_source,
            mood_store,
            model_executor,
            channel_reply_port(reply_tx),
            on_decision,
            false,
            false,
            session_overrides_path,
        ) {
            Ok(sup) => {
                let h = sup.handle();
                (Some(sup), Some(h))
            }
            Err(e) => {
                tracing::error!("创建常驻 BotSupervisor 失败（engine 其它功能照常服务）: {e}");
                (None, None)
            }
        };

        Self {
            svc,
            #[cfg(not(test))]
            image_key_cache,
            cache: Arc::new(Mutex::new(SessionCache::new())),
            bot_supervisor,
            bot_handle,
            bot_reply_rx,
            bot_decision_rx,
            model_exec,
            model_hook,
            pending_broadcasts: Vec::new(),
            last_bot_cfg: init_cfg,
            mood_path,
            orphan_drafts_recovered: false,
            #[cfg(test)]
            test_history,
            #[cfg(test)]
            test_store_dir,
            #[cfg(test)]
            test_send_hook: None,
            #[cfg(test)]
            recorded_test_sends: Vec::new(),
            bot_live: false,
            // 默认自动恢复：用户的期望是「服务在跑」，不是「进程在跑」。
            // 想要空白启动（比如测试）就把它关掉。
            auto_start: true,
            cfg_path,
            clients,
            watch: WatchState::default(),
            watch_cmd: None,
            export_job: Arc::new(Mutex::new(ExportJobState::default())),
            export_cancel: Arc::new(AtomicBool::new(false)),
            dll_guard: DllGuard::new(),
            dll_probe: None,
            drafts,
            quota_state_cache: Mutex::new(None),
            ratelimit_state_cache: Mutex::new(None),
            host_cfg_cache: Mutex::new(None),
            drafts_count_cache: Mutex::new(None),
            #[cfg(test)]
            quota_path_override: None,
            recalls,
            recall_guard,
            last_recall_diff: None,
            recall_diff_queue: std::collections::VecDeque::new(),
            #[cfg(test)]
            resident_ensure_calls: 0,
            #[cfg(test)]
            has_test_read_backend: false,
            resident_test_override: None,
            watch_hub: wxlink_engine::watch_hub::WatchHub::new(),
            table_conversations: std::collections::HashMap::new(),
            group_tables: std::collections::HashSet::new(),
            bot_tables: std::collections::HashSet::new(),
            bot_unresolved: Vec::new(),
            last_bot_event_at: None,
            bot_lease: None,
            bot_lease_test_scope: None,
            bot_state_path_override: None,
            shutdown_flag: None,
            export_handle: None,
            cleaned_up: false,
        }
    }

    /// 给同进程的监视线程复用只读后端；写操作仍按各自白名单配置发送。
    pub fn read_service(&self) -> Service {
        self.svc.clone()
    }

    /// 当前 bot 配置文件路径（只读引用，供常驻模型查询 worker 加载同一配置）。
    pub(crate) fn config_path(&self) -> &std::path::Path {
        &self.cfg_path
    }

    /// 共享给后台只读 worker 的会话缓存句柄（与主线程 Engine 是同一份缓存）。
    pub(crate) fn shared_cache(&self) -> Arc<Mutex<SessionCache>> {
        self.cache.clone()
    }

    /// 刷新 Weixin.dll 版本护栏。
    ///
    /// # 频率与成本
    ///
    /// 主循环每秒调一次。先只做 `stat`（pid/路径/大小/mtime），
    /// 只有签名变了才重新计算 SHA256 并读 profiles ——
    /// 稳定运行时每秒的开销只有一次文件元数据查询。
    ///
    /// 发送/自动回复路径也会调用它：不能等最多 1 秒的定时轮询，
    /// 否则变化后的第一条消息仍可能发出去（写进错误偏移 = 微信崩）。
    pub fn refresh_dll_guard(&mut self) {
        Self::refresh_guard(&mut self.dll_guard, &mut self.dll_probe);
    }

    fn refresh_guard(guard: &mut DllGuard, probe: &mut Option<DllSnapshot>) {
        // 审批拒绝路径曾因刷新清掉模拟暂停而真正发出消息。单测必须在探测前失败。
        if cfg!(test) {
            panic!("单元测试禁止探测真实微信，请使用模拟护栏状态");
        }
        let procs = match wxlink_core::wechat::list_processes() {
            Ok(list) if list.is_empty() => {
                // 微信重启间隙：保持原状态，不要误报「版本不匹配」。
                guard.observe_no_wechat();
                return;
            }
            Ok(list) => list,
            Err(_) => {
                guard.observe_no_wechat();
                return;
            }
        };
        let main = &procs[0];
        let path = match wxlink_core::wechat::weixin_dll_path(main.pid) {
            Ok(p) => p,
            Err(e) => {
                let ev = guard.observe_missing(format!("定位 Weixin.dll 失败: {e}"));
                Self::report_guard_event(ev);
                return;
            }
        };
        let md = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                let ev = guard.observe_missing(format!(
                    "读取 Weixin.dll 元数据失败（{}）: {e}",
                    path.display()
                ));
                Self::report_guard_event(ev);
                return;
            }
        };
        let size = md.len();
        let modified = md.modified().ok();
        // 签名一致时复用上次 SHA256，避免每秒读一遍 12MB 的 DLL。
        let sha256 = match probe.as_ref() {
            Some(p)
                if p.pid == main.pid
                    && p.path == path
                    && p.size == size
                    && p.modified == modified =>
            {
                p.sha256.clone()
            }
            _ => match wxlink_core::profile::sha256_of_file(&path) {
                Ok(s) => s,
                Err(e) => {
                    let ev = guard.observe_missing(format!(
                        "计算 Weixin.dll SHA256 失败（{}）: {e}",
                        path.display()
                    ));
                    Self::report_guard_event(ev);
                    return;
                }
            },
        };
        let snap = DllSnapshot {
            pid: main.pid,
            path,
            size,
            modified,
            sha256,
        };
        *probe = Some(snap.clone());
        if !guard.needs_check(&snap) {
            return;
        }

        let profiles_dir = wxlink_core::service::default_profiles_dir();
        let lookup = match wxlink_core::profile::ProfileSet::load_dir(&profiles_dir) {
            Ok(set) => match set.find(snap.size, &snap.sha256) {
                Some(p) => LookupResult::Found(ProfileMatch {
                    version: p.meta.weixin_version.clone(),
                    verified: p.global.verified,
                    send_ready: p.validate_send().is_ok(),
                }),
                None => LookupResult::NotFound {
                    known: set.known_versions(),
                },
            },
            Err(e) => LookupResult::Unavailable(e.to_string()),
        };
        let ev = guard.observe(snap, lookup);
        Self::report_guard_event(ev);
    }

    /// 把护栏状态变化写到日志/控制台（只在状态切换时调用，避免刷屏）。
    fn report_guard_event(ev: Option<GuardEvent>) {
        match ev {
            None => {}
            Some(GuardEvent::Ready { version }) => {
                tracing::info!("版本护栏：当前 Weixin.dll 命中已验证 profile {version}");
            }
            Some(GuardEvent::Paused {
                code,
                reason,
                guidance,
            }) => {
                tracing::error!("版本护栏触发暂停 [{code}]：{reason} 建议：{guidance}");
                println!("[版本护栏] 发送与自动回复已暂停：{reason}");
                println!("[版本护栏] 处理建议：{guidance}");
            }
            Some(GuardEvent::Resumed { from, to }) => {
                tracing::info!(
                    "版本护栏恢复：{} → {to}",
                    from.unwrap_or_else(|| "未验证版本".into())
                );
                println!("[版本护栏] 已恢复发送与自动回复（当前 profile {to}）");
            }
            Some(GuardEvent::Missing { reason }) => {
                tracing::error!("版本护栏：{reason}");
                println!("[版本护栏] 发送与自动回复已暂停：{reason}");
            }
        }
    }

    /// 发送/启动 bot 共用的版本护栏闸门。
    fn send_gate(&self) -> Result<(), WxError> {
        match self.dll_guard.pause() {
            Some(p) => Err(WxError::SendPaused {
                reason: p.reason.clone(),
                guidance: p.guidance.clone(),
            }),
            None => Ok(()),
        }
    }

    /// 接上监控命令通道。
    ///
    /// 建 Engine 时还不知道 main 的通道（顺序问题），所以用 setter。
    pub fn attach_watch_cmd(&mut self, tx: std::sync::mpsc::Sender<WatchCmd>) {
        self.watch_cmd = Some(tx);
        self.watch.manager_attached = true;
    }

    /// 健康检查。不注入、不碰微信。
    pub fn ping(&self) -> Value {
        json!({
            "ok": true,
            "pong": true,
            "version": env!("CARGO_PKG_VERSION"),
            "proto": PROTO_VERSION,
            "uptime_secs": START.get().map(|t| t.elapsed().as_secs()).unwrap_or(0),
        })
    }

    pub fn matches_paths(&self, config: Option<&str>, root: Option<&str>) -> bool {
        use std::path::Path;
        match (config, root, wxlink_core::runtime::RuntimePaths::active()) {
            (Some(file), None, None) => {
                std::path::absolute(&self.cfg_path).is_ok_and(|p| p == Path::new(file))
            }
            (None, Some(dir), Some(active)) => active.root == Path::new(dir),
            _ => false,
        }
    }

    pub fn attach_shutdown(&mut self, flag: Arc<AtomicBool>) {
        self.shutdown_flag = Some(flag);
    }

    pub fn request_shutdown(
        &mut self,
        p: &serde_json::Map<String, Value>,
    ) -> Result<Value, ErrorInfo> {
        if let Some(v) = p.get("expected_pid") {
            let pid = v
                .as_u64()
                .ok_or_else(|| ErrorInfo::new("bad_params", "expected_pid 应为非负整数"))?;
            if pid != u64::from(std::process::id()) {
                return Err(ErrorInfo::new(
                    "pid_mismatch",
                    format!(
                        "当前 engine PID={}，与 expected_pid={pid} 不符，拒绝停止其它实例",
                        std::process::id()
                    ),
                ));
            }
        }
        let expected_config = p
            .get("expected_config")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(c) = expected_config {
            if norm_cmp_path(std::path::Path::new(c)) != norm_cmp_path(&self.cfg_path) {
                return Err(ErrorInfo::new(
                    "paths_mismatch",
                    "请求指定的配置文件与当前 engine 不一致，拒绝停止",
                ));
            }
        }
        let expected_root = p
            .get("expected_root")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(r) = expected_root {
            let ok = wxlink_core::runtime::RuntimePaths::active().is_some_and(|rt| {
                norm_cmp_path(&rt.root) == norm_cmp_path(std::path::Path::new(r))
            });
            if !ok {
                return Err(ErrorInfo::new(
                    "paths_mismatch",
                    "请求指定的运行根目录与当前 engine 不一致，拒绝停止",
                ));
            }
        }
        let reason = p
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(64).collect::<String>())
            .unwrap_or_else(|| "client_request".to_string());
        let Some(flag) = &self.shutdown_flag else {
            return Err(ErrorInfo::new("internal", "engine 停机通道尚未初始化"));
        };
        flag.store(true, Ordering::SeqCst);
        tracing::info!(reason = %reason, "收到 shutdown 请求，完成响应后退出主循环");
        Ok(json!({
            "ok": true,
            "stopping": true,
            "pid": std::process::id(),
            "reason": reason,
        }))
    }

    pub fn shutdown_cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.recall_guard.shutdown_now();
        self.export_cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = self.export_handle.take() {
            let _ = join_thread_bounded(handle, Duration::from_secs(10));
        }
        if let Some(mut sup) = self.bot_supervisor.take() {
            let _ = sup.shutdown(Duration::from_secs(3));
        }
        while let Ok(job) = self.bot_reply_rx.try_recv() {
            let _ = job
                .reply
                .send(Err("engine 正在退出，本次投递已取消".to_string()));
        }
        self.svc.cleanup_disk_snapshots();
    }

    fn quota_state_path(&self) -> PathBuf {
        #[cfg(test)]
        {
            if let Some(p) = &self.quota_path_override {
                return p.clone();
            }
        }
        wxlink_core::quota::state_path()
    }

    fn cached_quota_snapshot(&self) -> (PathBuf, wxlink_assistant::billing::QuotaStateSnapshot) {
        let path = self.quota_state_path();
        let snap = cached_file_value(
            &self.quota_state_cache,
            &path,
            Duration::from_secs(1),
            || wxlink_assistant::billing::read_quota_state_snapshot(&path),
        );
        (path, snap)
    }

    fn drafts_pending_count(&self) -> usize {
        let path = self.drafts.path();
        let stamp = file_stamp(path);
        let mut cache = self
            .drafts_count_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.as_ref() {
            if entry.stamp == stamp {
                return entry.count;
            }
        }
        match self.drafts.list_fresh() {
            Ok(v) => {
                let count = v.len();
                *cache = Some(DraftCountCache { stamp, count });
                count
            }
            // 磁盘损坏时沿用原回退语义（内存草稿数），且不写缓存以免内存变化被旧 mtime 掩盖。
            Err(_) => self.drafts.len(),
        }
    }

    /// 整体状态。
    ///
    /// # 为什么不查数据库
    ///
    /// 这个方法会被 GUI 高频调用（每秒刷新状态灯）。
    /// 如果它去注入微信（0.4 秒），界面就会一直卡。
    /// 所以：只读进程信息和内存里的状态，**不注入**。
    pub fn status(&self) -> Result<Value, WxError> {
        let (sessions_cached, sessions_age_secs) = {
            let g = lock_cache(&self.cache);
            (g.get().is_some(), g.age_secs())
        };
        let procs = wxlink_core::wechat::list_processes();
        let (wechat, wechat_err) = match procs {
            Ok(list) if list.is_empty() => (Value::Null, Some("微信没在运行".to_string())),
            Ok(list) => {
                let main = &list[0];
                let version_dir = wxlink_core::wechat::weixin_dll_path(main.pid)
                    .ok()
                    .and_then(|p| {
                        p.parent()
                            .and_then(|d| d.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                    });
                (
                    json!({
                        "running": true,
                        "pid": main.pid,
                        "responding": main.responding,
                        "threads": main.threads,
                        "memory_mb": (main.memory_mb * 10.0).round() / 10.0,
                        "process_count": list.len(),
                        "version_dir": version_dir,
                    }),
                    None,
                )
            }
            Err(e) => (Value::Null, Some(e.to_string())),
        };

        let payload = wxlink_core::service::default_payload_dll();
        let injector = wxlink_core::service::default_injector();
        // 直接加载限流配置缓存，绕开 Config::default() 每次对 DLL/injector/profiles 的路径探测。
        let rl = wxlink_core::ratelimit::RateLimit::load_cached_or_default(
            &wxlink_core::service::default_rate_limit_path(),
        );
        let rl_path = wxlink_core::ratelimit::state_path();
        let rl_state = cached_file_value(
            &self.ratelimit_state_cache,
            &rl_path,
            Duration::from_secs(1),
            wxlink_core::ratelimit::snapshot,
        );

        // 单次 status 只解析一次 BotConfig（按文件 stamp 短缓存避免 1Hz 重复读盘），
        // 配额快照经同一缓存复用，draft_mode/billing/llm_quota 同源。
        let host_cfg = cached_file_value(
            &self.host_cfg_cache,
            &self.cfg_path,
            Duration::from_secs(1),
            || BotConfig::load_host(&self.cfg_path).ok(),
        );
        let bot_json = self.bot_status_with(host_cfg.as_ref());
        let qcfg = host_cfg
            .as_ref()
            .and_then(|c| c.llm.as_ref())
            .map(|l| l.quota.clone())
            .unwrap_or_default();
        let (quota_path, qstate) = self.cached_quota_snapshot();
        let llm_quota = qstate.quota_json(&qcfg, &quota_path);

        // 常驻注入的实时状态。
        //
        // # 为什么只读文件，不注入
        //
        // `status()` 被 GUI 每秒调用一次（刷新状态灯）。
        // 查模块列表要 `CreateToolhelp32Snapshot`，约 1ms —— 可以接受，
        // 但**绝不能**在这里注入（那会卡住界面 120ms+）。
        //
        // 所以这里读三个便宜的事实：
        // - 开关文件在不在（用户意图）
        // - 心跳新不新鲜（DLL 活着没）
        // - 模块是否真的在进程里（区分空闲自动卸载与泵线程卡死）
        let resident_on = self.effective_resident_enabled();
        let resident_pid = wechat.get("pid").and_then(|p| p.as_u64()).map(|p| p as u32);
        let resident_alive = resident_pid
            .map(wxlink_core::wechat::resident_alive)
            .unwrap_or(false);
        // 单次探测同时得到「是否在场」和「实例加载方式」，避免每秒 status 轮询做 2 次 ToolHelp32 快照。
        let resident_probe = resident_pid.map(wxlink_core::wechat::probe_resident_instances);
        let resident_loaded = resident_probe.is_some_and(|p| p.module_present());
        let (inject_mode, inject_mode_source) = wxlink_core::wechat::inject_mode_with_source();
        let resident_instance_mode = resident_probe
            .and_then(|p| p.instance_mode())
            .map(|m| m.as_str());

        Ok(json!({
            "ok": true,
            "wechat": wechat,
            "wechat_error": wechat_err,
            "payload": {
                "path": payload.display().to_string(),
                "ready": payload.is_file(),
            },
            "read": {
                "mode": self.svc.read_mode(),
                "injects": self.svc.read_injects(),
                // 快照后端为 null；实验后端返回进程内计数，不在这里触发读取/注入。
                "stats": self.svc.read_stats(),
                "available_modes": [
                    wxlink_core::service::READ_MODE_SNAPSHOT,
                    wxlink_core::service::READ_MODE_RESIDENT_PAYLOAD,
                ],
                "resident_enabled": resident_on,
            },
            "injector": {
                "path": injector.display().to_string(),
                "ready": injector.is_file(),
                // 当前生效的注入方式：standard（LoadLibrary）/ reflective（手工映射）；
                // source 说明值来自环境变量、配置还是默认。
                "mode": inject_mode.as_str(),
                "mode_source": inject_mode_source.as_str(),
            },
            // ★ 形状稳定：不管开没开，字段都在。
            //
            // 项目里踩过这个坑（见 bot_status 的注释）：没跑时只回
            // `{"running": false}`，客户端的非 Option 字段解析失败，
            // 界面那一栏永远是空的而且没有报错。
            "resident": {
                "enabled": resident_on,
                "alive": resident_alive,
                "loaded": resident_loaded,
                // 驻留实例实际用的加载方式（standard/reflective/null=无实例）。
                "instance_mode": resident_instance_mode,
                // 一句话结论，GUI 直接显示，不用自己推理
                "state": if self.resident_test_override.is_some() {
                    "隔离测试模式：常驻开关为内存模拟值（未写真实标志文件）"
                } else {
                    resident_state_label(resident_on, resident_alive, resident_loaded)
                },
            },
            "bot": bot_json,
            "watch": self.watch_status(),
            // ★ Weixin.dll 版本护栏。形状固定（暂停时为字符串，未暂停时为 null），
            // 见 docs/GUI-PROTOCOL.md 的 status 一节。
            "dll_guard": self.dll_guard.to_json(),
            "rate_limit": {
                "enabled": !rl.is_disabled(),
                // ★ 这些字段是**给人看的**，所以转成整数。
                //
                // 底层是 f64（配置里允许写 2.5 秒这种值），
                // 但 GUI 显示「2 秒」不需要小数，而序列化 f64 会变成
                // 2.0 这种 JSON 浮点数 —— 客户端按整数解析就会失败。
                //
                // 这是真实踩到的协议不一致：文档写 u64，engine 发 f64，
                // GUI 严格解析直接报 invalid type: floating point。
                "min_interval_secs": rl.min_interval_secs.map(|v| v.round() as i64),
                "per_target_max": rl.per_target_max,
                "global_max": rl.global_max,
                "per_secs": rl.per_secs.round() as i64,
                "quiet_hours": rl.quiet_hours,
                // 非 null 表示 rate-limit.toml 解析失败，当前完全不限流。
                // GUI 必须显示这个警告 —— 用户以为有保护、实际没有，
                // 等账号被判成机器人就晚了。
                "load_error": rl.load_error,
                // 运行时计数**平铺**在这里，不藏在一个 state 子对象里。
                //
                // 理由：GUI 要显示的是「这个限流器现在什么状态」，
                // 和配置是同一件事的两面。分两层只会让客户端多写一处解包，
                // 而且文档和实现容易分叉（已经分叉过一次）。
                // 必须转成整数，和上面 min_interval_secs / per_secs 一样的理由。
                //
                // 这个字段底层是 f64（「31.87 秒前」），直接透传会让客户端
                // 按整数解析时整块失败。实测症状极具误导性：
                //
                // ```text
                // 状态数据解析失败: invalid type: floating point `340.85`, expected u64
                // ```
                //
                // 而 GUI 的 StatusData 是**整体解析**的 —— 一个字段失败，
                // 整个 status 报废，顶栏全变成默认值（微信未运行、注入未就绪、
                // 限流关闭），界面看起来像「程序坏了」。
                //
                // 更阴险的是它**平时不出现**：从没发过消息时这个字段是 null，
                // Option<u64> 能接受；一旦发过一条消息就变成浮点数，立刻炸。
                // 所以这个 bug 只在「用了一阵之后」才暴露，第一次跑永远碰不到。
                "last_send_ago_secs": rl_state["last_send_ago_secs"]
                    .as_f64()
                    .map(|v| v.round() as i64),
                "global_recent": rl_state["global_recent"].clone(),
                "targets_tracked": rl_state["targets_tracked"].clone(),
                "state_path": rl_state["state_path"].clone(),
            },
            // LLM 调用配额用量。
            //
            // # 为什么要在 status 里
            //
            // 用户需要看到「今天用了多少、还剩多少」。
            // 藏在日志里等于看不见 —— 等到账单出来才发现就晚了。
            "llm_quota": llm_quota,
            "sessions_cached": sessions_cached,
            "sessions_age_secs": sessions_age_secs,
            "clients": self.client_count(),
        }))
    }

    fn client_count(&self) -> usize {
        match self.clients.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        }
    }

    /// 重新读取进程与护栏状态、使解密快照与会话缓存失效。
    ///
    /// 全程只枚举系统进程列表和文件元数据，**不执行 SQL、不注入**。
    pub fn engine_refresh(&mut self) -> Result<Value, WxError> {
        let started = Instant::now();
        // 与 refresh_guard 一致：单测禁止探测真实微信进程文件，用模拟护栏状态测试。
        if !cfg!(test) {
            self.refresh_dll_guard();
        }
        let snapshot_cache_invalidated = self.svc.invalidate_read_snapshots();
        lock_cache(&self.cache).clear();
        let procs = wxlink_core::wechat::list_processes().unwrap_or_default();
        let pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
        Ok(json!({
            "ok": true,
            "wechat_count": pids.len(),
            "wechat_pids": pids,
            "snapshot_cache_invalidated": snapshot_cache_invalidated,
            "sessions_cache_cleared": true,
            "cost_ms": started.elapsed().as_millis() as u64,
            "status": self.status()?,
        }))
    }

    fn effective_resident_enabled(&self) -> bool {
        self.resident_test_override
            .unwrap_or_else(wxlink_core::wechat::resident_enabled)
    }

    /// 运行时切换实时读取后端（`readonly_snapshot` / `resident_payload`）。
    ///
    /// 只切换后端引用和可选常驻开关，**不发起 SQL、不预热注入**。
    /// 切到 `resident_payload` 前置条件不满足（缺 DLL/inject.exe、微信未运行、常驻开关将被关闭或未开）
    /// 时直接拒绝并返回具体错误码，绝不先写入常驻开关再把后端留在「每次查询必报错」的状态。
    pub fn read_mode_set(
        &mut self,
        mode: &str,
        resident: Option<bool>,
    ) -> Result<Value, wxlink_ipc::ErrorInfo> {
        let isolated = cfg!(test) || std::env::var_os("WXLINK_TEST_PIPE").is_some();
        match mode {
            wxlink_core::service::READ_MODE_SNAPSHOT => {}
            wxlink_core::service::READ_MODE_RESIDENT_PAYLOAD => {
                let dll = &self.svc.config.payload_dll;
                let injector = &self.svc.config.injector;
                if !dll.is_file() || !injector.is_file() {
                    return Err(wxlink_ipc::ErrorInfo::new(
                        "payload_unavailable",
                        format!(
                            "无法启用注入读取：找不到 payload DLL（{}）或 inject.exe（{}）；已保持原读取方式与常驻开关",
                            dll.display(),
                            injector.display()
                        ),
                    ));
                }
            }
            other => {
                return Err(wxlink_ipc::ErrorInfo::new(
                    "bad_params",
                    format!("未知读取方式: {other}"),
                ));
            }
        }

        let resident_now = self.effective_resident_enabled();
        let wechat_running =
            if mode == wxlink_core::service::READ_MODE_RESIDENT_PAYLOAD && !isolated {
                wxlink_core::wechat::main_process().is_ok()
            } else {
                true
            };
        let resident_change =
            plan_resident_flag_for_mode(mode, resident, resident_now, wechat_running, isolated)?;

        if let Some(on) = resident_change {
            if isolated {
                // 测试管道/单测绝不写全局 resident.on、owner 或删真实心跳文件（AGENTS 隔离红线）。
                self.resident_test_override = Some(on);
            } else {
                wxlink_core::wechat::set_resident_with_owner(
                    on,
                    if on { Some(std::process::id()) } else { None },
                )
                .map_err(|e| {
                    wxlink_ipc::ErrorInfo::new(
                        "internal",
                        format!("修改常驻开关失败，读取方式未切换：{e}"),
                    )
                })?;
            }
        }

        let previous = self
            .svc
            .set_read_mode(mode)
            .map_err(|e| wxlink_ipc::ErrorInfo::new("bad_params", e.to_string()))?;
        let now_mode = self.svc.read_mode();
        let status = self
            .status()
            .map_err(|e| wxlink_ipc::ErrorInfo::new("internal", e.to_string()))?;
        let resident_json = status.get("resident").cloned().unwrap_or(Value::Null);
        Ok(json!({
            "ok": true,
            "mode": now_mode,
            "previous_mode": previous,
            "changed": previous != now_mode,
            "injects": self.svc.read_injects(),
            "resident": resident_json,
            "status": status,
        }))
    }

    /// 测试专用：注入带受控路径/后端的 Service，验证 read_mode_set 的文件检查分支。
    #[cfg(test)]
    pub(crate) fn replace_service_for_tests(&mut self, svc: Service) {
        self.svc = svc;
        self.has_test_read_backend = true;
    }

    // ───────────── search ─────────────

    /// 搜联系人/群。
    ///
    /// # 为什么这个也要走 engine
    ///
    /// 它**会注入**（要读 contact.db）。既然注入能力收敛到 engine，
    /// MCP/GUI 就不能自己注入 —— 否则又回到「多份注入」的老问题。
    pub fn search(&self, keyword: &str, limit: usize) -> Result<Value, WxError> {
        search_with_service(&self.svc, keyword, limit)
    }

    // ───────────── sessions ─────────────

    /// 会话列表。带 30 秒缓存。
    ///
    /// # 为什么缓存是必须的
    ///
    /// 一次扫描 2.3 秒 / 5 次注入。GUI 每次切会话都重扫的话，
    /// 用户体验是「每隔几秒卡 2 秒」。
    pub fn sessions(
        &self,
        limit: usize,
        include_empty: bool,
        refresh: bool,
    ) -> Result<Value, WxError> {
        sessions_via_cache(&self.svc, &self.cache, limit, include_empty, refresh)
    }

    // ───────────── read ─────────────

    /// 读会话消息。
    pub fn read(&self, target: &str, limit: usize) -> Result<Value, WxError> {
        read_with_service(&self.svc, target, limit)
    }

    /// 拉取后台防撤回桥接已入库的新捕获记录，包装为 `message` 事件供 GUI 实时内联与弹窗刷新。
    pub fn run_recall_guard_tick(&mut self) -> Vec<wxlink_engine::events::Output> {
        self.recall_guard.tick(&self.last_bot_cfg.inject_mode);
        let pending = self.recall_guard.drain_pending();
        let mut out = Vec::with_capacity(pending.len());
        for entry in pending {
            out.push(wxlink_engine::events::Output::Message(serde_json::json!({
                "db": entry.orig_db,
                "table": "",
                "local_id": format!("guard-{}", entry.server_id),
                "time": entry.recalled_at,
                "type": 10_002,
                "kind": "revoke",
                "text": entry.tip_text,
                "is_self": false,
                "sender_id": "",
                "conversation_id": entry.session,
                "recalled_original": entry.to_json(),
            })));
        }
        out
    }

    /// 按需读取单条消息的完整解析详情与本地媒体预览/路径（图片解密、文件/视频定位）。
    /// 定期执行轻量滑窗差集检测（最多每 15 秒一次、仅零注入只读后端、最多 10 个活跃表）。
    pub fn run_recall_diff_tick(&mut self) -> Vec<wxlink_engine::events::Output> {
        const DIFF_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
        // 主线程单片时间预算：超时即让出主循环处理请求/心跳/bot 泵，剩余分库下一片再查。
        const DIFF_TICK_BUDGET: std::time::Duration = std::time::Duration::from_millis(15);
        if self.svc.read_injects() || !self.watch.running {
            self.recall_diff_queue.clear();
            return Vec::new();
        }
        if self.recall_diff_queue.is_empty() {
            if self
                .last_recall_diff
                .is_some_and(|t| t.elapsed() < DIFF_INTERVAL)
            {
                return Vec::new();
            }
            let tables = self.recalls.active_tables(10);
            if tables.is_empty() {
                self.last_recall_diff = Some(std::time::Instant::now());
                return Vec::new();
            }
            self.recall_diff_queue.extend(tables);
        }

        let started = std::time::Instant::now();
        let mut processed = 0usize;
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut outputs = Vec::new();
        while let Some((db, table, session)) = self.recall_diff_queue.pop_front() {
            let Some(rows) =
                wxlink_core::watch::fetch_recent_server_ids(&self.svc, &db, &table, 100)
            else {
                processed += 1;
                if recall_diff_budget_reached(started.elapsed(), DIFF_TICK_BUDGET, processed) {
                    break;
                }
                continue;
            };
            let cands: Vec<wxlink_engine::recall::DiffCandidate> = rows
                .into_iter()
                .map(
                    |(local_id, server_id, created_at)| wxlink_engine::recall::DiffCandidate {
                        db: db.clone(),
                        local_id,
                        server_id,
                        created_at,
                    },
                )
                .collect();
            for entry in self.recalls.observe_window(&session, &cands, now_ts) {
                outputs.push(wxlink_engine::events::Output::Message(serde_json::json!({
                    "db": entry.orig_db,
                    "table": table,
                    "local_id": entry.tip_local_id,
                    "time": entry.recalled_at,
                    "type": 10_002,
                    "kind": "revoke",
                    "text": entry.tip_text,
                    "is_self": false,
                    "sender_id": "",
                    "conversation_id": session,
                    "recalled_original": entry.to_json(),
                })));
            }
            processed += 1;
            if recall_diff_budget_reached(started.elapsed(), DIFF_TICK_BUDGET, processed) {
                break;
            }
        }
        if self.recall_diff_queue.is_empty() {
            self.last_recall_diff = Some(std::time::Instant::now());
        }
        outputs
    }

    /// 查询实时撤回留档记录（`mode=archive` 为路径 A；`mode=external` 为路径 B 预留入口）。
    pub fn list_recalls(
        &self,
        session: Option<&str>,
        limit: usize,
        mode: wxlink_engine::recall::RecallMode,
    ) -> Result<serde_json::Value, String> {
        let items = self
            .recalls
            .list(mode, session, limit)
            .map_err(|code| code.to_string())?;
        let json_items: Vec<serde_json::Value> = items
            .iter()
            .map(wxlink_engine::recall::RecallEntry::to_json)
            .collect();
        Ok(serde_json::json!({
            "ok": true,
            "mode": mode.as_str(),
            "external_available": self.recalls.has_external(),
            "recall_guard": self.recall_guard.status_json(),
            "ui_enhance": self.recall_guard.enhance_status_json(),
            "count": json_items.len(),
            "items": json_items,
        }))
    }

    /// 读取当前 profile `[recall]` 通道2 配置文本与实时状态（只读文件，不注入）。
    pub fn profile_recall_get(&self) -> Result<Value, ErrorInfo> {
        let path =
            wxlink_core::recall_guard::resolve_current_profile_file(&self.svc.config.profiles_dir)
                .map_err(|e| ErrorInfo::new("profile_not_found", e.to_string()))?;
        let mut v =
            wxlink_engine::recall::profile_recall_get_json(&path, self.recall_guard.status_json())?;
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "ui_enhance_status".into(),
                self.recall_guard.enhance_status_json(),
            );
        }
        Ok(v)
    }

    /// 校验/保存 profile `[recall]` 与 `[ui_enhance]` 策略；`save=true` 落盘后立即触发桥接非阻塞热重配（必要时重新武装）。
    pub fn profile_recall_set(
        &mut self,
        text: &str,
        save: bool,
        base_rev: Option<&str>,
    ) -> Result<Value, ErrorInfo> {
        let path =
            wxlink_core::recall_guard::resolve_current_profile_file(&self.svc.config.profiles_dir)
                .map_err(|e| ErrorInfo::new("profile_not_found", e.to_string()))?;
        let (mut resp, saved_policy) =
            wxlink_engine::recall::profile_recall_save_json(&path, text, save, base_rev)?;
        if let Some((gs, uie)) = saved_policy {
            self.recall_guard.reconfigure_from_profile(
                gs,
                uie,
                path,
                &self.last_bot_cfg.inject_mode,
                true,
            );
        }
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("guard_status".into(), self.recall_guard.status_json());
            obj.insert(
                "ui_enhance_status".into(),
                self.recall_guard.enhance_status_json(),
            );
        }
        Ok(resp)
    }

    pub(crate) fn shared_image_key_cache(&self) -> Arc<wxlink_core::media::ImageKeyCache> {
        #[cfg(not(test))]
        {
            self.image_key_cache.clone()
        }
        #[cfg(test)]
        {
            Arc::new(wxlink_core::media::ImageKeyCache::default())
        }
    }

    pub fn read_media(
        &self,
        target: &str,
        db: &str,
        local_id: &str,
        limit: usize,
    ) -> Result<Value, WxError> {
        let cache = self.shared_image_key_cache();
        read_media_with_service(&self.svc, &cache, target, db, local_id, limit)
    }

    pub(crate) fn read_response(target: &str, rows: &[wxlink_core::service::MessageRow]) -> Value {
        let msgs: Vec<Value> = rows
            .iter()
            .map(|m| {
                let sender = if m.is_self {
                    "我".to_string()
                } else if !m.sender_display.is_empty() {
                    m.sender_display.clone()
                } else {
                    m.sender_name.clone()
                };
                json!({
                    "id": m.local_id,
                    "time": m.create_time,
                    "type": m.local_type,
                    "type_name": wxlink_core::parse::type_name(m.local_type),
                    "kind": m.kind,
                    "text": m.text,
                    "is_self": m.is_self,
                    "sender_id": m.sender_id,
                    "sender": sender,
                    "sender_wxid": m.sender_wxid,
                    "group_sender": m.group_sender,
                    "db": m.db,
                    "quote_text": m.quote_text,
                    "parse_error": m.error,
                })
            })
            .collect();

        json!({
            "ok": true,
            "target": target,
            "count": msgs.len(),
            "messages": msgs,
        })
    }
    // ───────────── send ─────────────

    /// 发消息。
    ///
    /// # 为什么 dry_run 单独走一条路
    ///
    /// dry-run 只解析目标、不注入。这样用户可以在界面里先确认
    /// 「我要发给的这个人对不对」，再点真发 —— 免得发错人。
    pub fn send(&mut self, target: &str, text: &str, dry_run: bool) -> Result<Value, WxError> {
        // dry_run=true 是手动发送预检：只查白名单并解析回显，不调模型、不注入、不看版本护栏。
        if dry_run {
            let dry_result: Result<Value, WxError> = (|| {
                let allow = self.load_allow();
                if allow.is_empty() {
                    return Err(WxError::NotAllowed {
                        target: target.to_string(),
                        allow: vec![],
                    });
                }
                let svc = self.svc.clone();
                match svc.resolve(target) {
                    Ok(c) => {
                        let allowed = allow
                            .iter()
                            .any(|a| a == "*" || a == target || a == &c.username);
                        if !allowed {
                            return Err(WxError::NotAllowed {
                                target: c.username,
                                allow,
                            });
                        }
                        Ok(json!({
                            "ok": true,
                            "dry_run": true,
                            "target": target,
                            "wxid": c.username,
                            "display": c.display(),
                            "text": text,
                        }))
                    }
                    Err(e) => Err(e),
                }
            })();
            let (ok, code, wxid) = match &dry_result {
                Ok(v) => (
                    true,
                    "ok",
                    v.get("wxid").and_then(Value::as_str).map(str::to_string),
                ),
                Err(e) => (false, e.code(), None),
            };
            wxlink_core::send_audit::record(&wxlink_core::send_audit::SendAuditInput {
                source: "engine_dry_run_send",
                route: "engine_preview",
                target,
                resolved_wxid: wxid.as_deref(),
                text,
                dry_run: true,
                ok,
                sent: false,
                code,
            });
            return dry_result;
        }

        let o = self.execute_send(target, text)?;
        Ok(json!({
            "ok": o.ok,
            "target": o.target,
            "wxid": o.wxid,
            "seq": o.seq,
            "text": o.text,
        }))
    }

    /// 统一真发内核：`send`（非 dry-run）、`bot_approve`、bot 自动 live 三条路径共用。
    ///
    /// 安全顺序铁律：实时磁盘白名单 → `send_gate()` 前置检查（已暂停时先失败返回，
    /// 单测里绝不触发 `refresh_dll_guard` 的探测 panic）→ `refresh_dll_guard()` 覆盖刚升级窗口
    /// → 再次 `send_gate()` 双保险 → 常驻预热 → `Service::send`（含 core 侧白名单与限流闸门）。
    pub(crate) fn execute_send(
        &mut self,
        target: &str,
        text: &str,
    ) -> Result<wxlink_core::service::SendOutcome, WxError> {
        let res = self.execute_send_inner(target, text);
        let (ok, sent, code, wxid) = match &res {
            Ok(o) => (
                o.ok,
                o.ok,
                if o.ok { "ok" } else { "send_failed" },
                Some(o.wxid.clone()),
            ),
            Err(e) => (false, false, e.code(), None),
        };
        wxlink_core::send_audit::record(&wxlink_core::send_audit::SendAuditInput {
            source: "engine_execute_send",
            route: "engine_payload",
            target,
            resolved_wxid: wxid.as_deref(),
            text,
            dry_run: false,
            ok,
            sent,
            code,
        });
        res
    }

    fn execute_send_inner(
        &mut self,
        target: &str,
        text: &str,
    ) -> Result<wxlink_core::service::SendOutcome, WxError> {
        if text.trim().is_empty() {
            return Err(WxError::SendFailed("消息内容不能为空".into()));
        }
        let allow = self.load_allow();
        if allow.is_empty() {
            return Err(WxError::NotAllowed {
                target: target.to_string(),
                allow: vec![],
            });
        }
        self.svc.config.allow = allow.clone();
        self.send_gate()?;
        // 单测在「实时白名单 + send_gate 前置检查」通过之后拦截物理发送：
        // 既真实覆盖白名单拒绝与 send_paused 分支，又绝不进入 refresh_dll_guard 探测或 svc.send 真实注入。
        #[cfg(test)]
        {
            self.ensure_resident_for_send();
            self.recorded_test_sends
                .push((target.to_string(), text.to_string()));
            match self.test_send_hook {
                Some(hook) => hook(self, target, text),
                None => Err(WxError::SendFailed(
                    "单测未配置 test_send_hook，已拦截真实物理发送".into(),
                )),
            }
        }
        #[cfg(not(test))]
        {
            self.refresh_dll_guard();
            self.send_gate()?;
            self.ensure_resident_for_send();

            let svc = self.svc.clone();
            svc.send(target, text)
        }
    }

    /// 真发消息前强制保证常驻注入已开启且泵线程就绪（首次预热注入一次，后续持续复用不空闲卸载）。
    ///
    /// # 为什么必须在 engine 侧同步预热，而不是只让 GUI 改配置
    ///
    /// 若 GUI 先写 `resident = true` 再异步发消息，engine 配置热重载轮询最多有 500ms 延迟，
    /// 第一条消息会在 `wxlink-resident.on` 生效前按旧的单次模式执行：LoadLibrary → 发一条 →
    /// 立即 FreeLibrary 卸载 —— 恰恰漏掉了最需要消除的那次「单次注入+卸载」。
    /// 在这里同步持久化 `resident = true` 并立即调 `apply_resident(true)` 完成预热后，
    /// 第一条 `svc.send` 就会命中 `resident_usable` 直接写请求唤醒泵线程，不再走注入器。
    ///
    /// # 安全闸门顺序
    ///
    /// 调用点严格放在 `allow` 白名单校验和 `send_gate` 版本护栏**之后**：白名单为空、
    /// 目标不在白名单或护栏暂停时，绝不会为了发不出去的请求提前往微信注入常驻 DLL。
    #[cfg(not(test))]
    fn ensure_resident_for_send(&mut self) {
        // 1. 持久化顶层 resident = true（保留注释与其他字段，仅值未为 true 时才写一次文件，
        //    走正式 config_set 自带解析校验、.bak 备份和热重载，避免每次发送产生备份垃圾）。
        if let Ok(text) = std::fs::read_to_string(&self.cfg_path) {
            if let Some(next) = ensure_resident_true_in_toml(&text) {
                if let Err(e) = self.config_set(&next, true) {
                    tracing::warn!(
                        "自动开启常驻注入时保存 bot-config.toml 失败（本次仍强制常驻）：{e:?}"
                    );
                }
            }
        }

        // 2. 立即写标志并确保预热注入一次进入常驻泵（apply_resident 幂等：开关对且 DLL 已在跑时零动作）。
        let _ = self.apply_resident(true);

        // 兜底：非隔离模式下（无 WXLINK_TEST_PIPE），即使外部条件变化也要保证标志文件在，
        // 这样即便本次仍需 inject 一次，payload 加载后读到的也是常驻标志、进入常驻泵而非单次自卸载。
        // 隔离测试管道绝不触碰宿主机全局 %TEMP%\wxlink-resident.on 与 owner 文件。
        if std::env::var_os("WXLINK_TEST_PIPE").is_none()
            && (!wxlink_core::wechat::resident_enabled()
                || wxlink_core::wechat::resident_owner_pid() != Some(std::process::id()))
        {
            let _ = wxlink_core::wechat::set_resident_with_owner(true, Some(std::process::id()));
        }
    }

    /// 单测替身：只记录触发次数，绝不写配置、绝不碰全局常驻标志、绝不注入。
    #[cfg(test)]
    fn ensure_resident_for_send(&mut self) {
        self.resident_ensure_calls += 1;
    }

    /// 从配置文件读白名单。
    ///
    /// # 读不到就当空（= 拒绝一切发送）
    ///
    /// 这是安全默认：配置文件坏了、被删了，宁可发不出去，
    /// 也不要在不知道白名单的情况下乱发。
    fn load_allow(&self) -> Vec<String> {
        match BotConfig::load_host(&self.cfg_path) {
            Ok(c) => self.expand_allow_for_runtime(&c.allow),
            Err(e) => {
                tracing::warn!("读配置失败，白名单按空处理（拒绝一切发送）: {e}");
                Vec::new()
            }
        }
    }

    fn expand_allow_for_runtime(&self, allow: &[String]) -> Vec<String> {
        #[cfg(not(test))]
        {
            self.svc.expand_allow(allow)
        }
        #[cfg(test)]
        {
            if self.has_test_read_backend {
                self.svc.expand_allow(allow)
            } else {
                allow.to_vec()
            }
        }
    }

    fn config_with_expanded_allow(&self, cfg: &BotConfig) -> BotConfig {
        let mut c = cfg.clone();
        c.allow = self.expand_allow_for_runtime(&cfg.allow);
        c
    }

    // ───────────── bot ─────────────

    /// 启停自动回复。
    ///
    /// # live 的语义
    ///
    /// - Some(true)  -> 真发
    /// - Some(false) -> dry-run（只推 decision 事件，不发送）
    /// - None        -> 保持当前设置不变
    ///
    /// 为什么 None 有用：GUI 只想暂停/恢复 bot，不想动 live 开关。
    pub fn bot_set(&mut self, running: bool, live: Option<bool>) -> Result<Value, WxError> {
        if !running {
            if let Some(l) = live {
                self.bot_live = l;
            }
            // 先同步停状态机（发出取消、阻止新批次触发），再改 WatchHub，最后释放跨进程租约。
            // 只停 running、不销毁常驻 supervisor：停止态下 bot_mood/bot_mute/静音/接管/stats 仍可用。
            if let Some(h) = &self.bot_handle {
                if let Err(e) = h.set_running(false, Some(self.bot_live)) {
                    // 停止是安全动作：即使监督器通信异常也要继续撤订阅与放租约，不能留半边运行态。
                    tracing::warn!("停止 bot 时通知监督器失败（继续撤订阅与放租约）: {e}");
                }
            }
            write_runtime_bot_state_to(
                &self.bot_state_path(),
                BotRuntimeState {
                    enabled: Some(false),
                    live: self.bot_live,
                },
            );
            // 停 bot 只撤 WatchHub 里的 "bot" 订阅：若还有 legacy/MCP 订阅底层监控继续为它们跑，
            // 没有任何订阅时并集为空监控自然停止。watch 管理器异常不影响 bot 停止本身。
            let prev_hub = self.watch_hub.clone();
            self.watch_hub.set_bot(Vec::new());
            if let Err(e) = self.sync_watch_from_hub() {
                self.watch_hub = prev_hub;
                self.rebuild_route_cache();
                self.watch.targets = self.watch_hub.union_targets();
                self.watch.running = !self.watch.targets.is_empty();
                tracing::warn!("停止 bot 时同步底层监控失败（bot 本身已停止）: {e}");
            }
            self.bot_lease = None;
            return Ok(json!({ "ok": true, "running": false, "live": self.bot_live }));
        }

        let Some(handle) = self.bot_handle.clone() else {
            return Err(WxError::Other(
                "自动回复监督器未启动（线程创建失败），请重启 engine".into(),
            ));
        };
        // 严格 bot 语义校验：空 targets / 空 allow / 无回复来源等半成品配置直接拒绝启动。
        // 在抢租约前做，配置不合法时不会占用互斥锁也不会写 enabled=true 状态文件。
        let cfg = BotConfig::load(&self.cfg_path)
            .map_err(|e| WxError::Other(format!("启动自动回复失败: {e}")))?;
        let target_live = live.unwrap_or(self.bot_live);

        // 先抢跨进程租约（纯命名互斥锁，不碰微信）再做护栏探测与建运行时：
        // 1) 独立 bot 占着租约时直接返回 bot_runner_busy，单测也不会触发护栏探测 panic；
        // 2) 已在跑且本进程已持租约时复用，不重复抢锁；局部租约先拿在手里，全部成功后再赋给 self.bot_lease。
        let mut acquired_lease = None;
        let already_holding = self.bot_lease.is_some() && handle.is_running();
        if !already_holding {
            match self.try_acquire_bot_lease() {
                Ok(Some(l)) => acquired_lease = Some(l),
                Ok(None) => {
                    let holder = self.describe_bot_lease_holder();
                    return Err(WxError::BotRunnerBusy { holder });
                }
                Err(e) => return Err(WxError::Other(format!("获取自动回复租约失败: {e}"))),
            }
        }

        // send_paused 不阻止 bot_set 启动（dry-run 与草稿仍可工作，只有真发被 execute_send 拦截）。
        // 单测下 refresh_dll_guard 有防真实探测 panic 护栏，跳过探测。
        if !cfg!(test) {
            self.refresh_dll_guard();
        }

        self.model_exec.update_from_llm(cfg.llm.as_ref());
        // config_updated 与 set_running 走同一 cmd_tx：FIFO 保证状态机先应用新配置再切 running。
        // config_updated 同时作废旧的在飞模型回复并保留 RuntimeGate 静音/接管/冷却与累计 stats。
        let mut sm_cfg = cfg.clone();
        sm_cfg.allow = self.expand_allow_for_runtime(&cfg.allow);
        handle
            .config_updated(sm_cfg)
            .map_err(|e| WxError::Other(format!("下发自动回复配置失败: {e}")))?;
        if let Err(e) = handle.set_running(true, Some(target_live)) {
            return Err(WxError::Other(format!("启动自动回复失败: {e}")));
        }

        // 只设置 WatchHub 的 "bot" 订阅并同步并集（绝不覆盖 legacy / MCP 订阅）；
        // 若底层监控命令发送失败则回滚状态机 running、WatchHub 并释放局部租约，不留半边状态。
        if let Err(e) = self.ensure_bot_watch(cfg.targets.clone()) {
            let _ = handle.set_running(false, None);
            return Err(e);
        }

        self.bot_live = target_live;
        self.last_bot_cfg = cfg;
        self.bot_lease = acquired_lease.or_else(|| self.bot_lease.take());
        write_runtime_bot_state_to(
            &self.bot_state_path(),
            BotRuntimeState {
                enabled: Some(true),
                live: target_live,
            },
        );

        // 孤儿草稿认领恢复：只在本进程首次成功拿到租约时做一次。
        // 若每次 bot_set(true) 都恢复，会把本进程正在发送途中的 Approving 草稿误判成孤儿退回 Pending，导致双发。
        if !self.orphan_drafts_recovered {
            self.orphan_drafts_recovered = true;
            match self.drafts.recover_orphaned_claims() {
                Ok(n) if n > 0 => {
                    tracing::warn!(
                        "已把 {n} 条上次中断的审批草稿退回待审；发送结果未知，重试前请先核对微信聊天记录"
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("恢复孤儿审批草稿失败（不影响本次启动）: {e}"),
            }
        }

        Ok(json!({
            "ok": true,
            "running": true,
            "live": self.bot_live,
            "watch": self.watch_status(),
        }))
    }

    fn bot_state_path(&self) -> PathBuf {
        if let Some(p) = &self.bot_state_path_override {
            return p.clone();
        }
        // RuntimePaths::bot_runtime_file() 不感知测试管道，激活 Runtime 根后会指向真实用户 data 目录。
        // 因此单测强制落在本测试 cfg_path 旁，子进程/集成测试设置 WXLINK_TEST_PIPE 时按管道哈希隔离到 %TEMP%。
        if cfg!(test) {
            return self.cfg_path.with_file_name("wxlink-bot-runtime-test.json");
        }
        if let Ok(pipe) = std::env::var("WXLINK_TEST_PIPE") {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            pipe.hash(&mut h);
            return std::env::temp_dir()
                .join(format!("wxlink-bot-runtime-test-{:016x}.json", h.finish()));
        }
        runtime_live_path()
    }

    /// 当前生效的测试租约 scope：显式覆盖优先；单测未显式指定时按进程+线程隔离，绝不碰生产默认互斥名。
    fn effective_lease_scope(&self) -> Option<String> {
        if let Some(scope) = &self.bot_lease_test_scope {
            return Some(scope.clone());
        }
        if cfg!(test) {
            return Some(format!(
                "unit-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
        }
        None
    }

    fn try_acquire_bot_lease(
        &self,
    ) -> Result<Option<wxlink_core::bot_lease::BotRunnerLease>, String> {
        match self.effective_lease_scope() {
            Some(scope) => wxlink_core::bot_lease::BotRunnerLease::try_acquire_scoped(
                "engine",
                &scope,
                &std::env::temp_dir(),
            ),
            None => wxlink_core::bot_lease::BotRunnerLease::try_acquire_default("engine"),
        }
    }

    fn describe_bot_lease_holder(&self) -> String {
        match self.effective_lease_scope() {
            Some(scope) => {
                wxlink_core::bot_lease::describe_scoped_holder(&scope, &std::env::temp_dir())
            }
            None => wxlink_core::bot_lease::describe_default_holder(),
        }
    }

    fn ensure_bot_watch(&mut self, targets: Vec<String>) -> Result<(), WxError> {
        let prev_hub = self.watch_hub.clone();
        self.watch_hub.set_bot(targets);
        if let Err(e) = self.sync_watch_from_hub() {
            self.watch_hub = prev_hub;
            self.rebuild_route_cache();
            return Err(e);
        }
        Ok(())
    }

    /// engine 启动时自动恢复 bot：按持久化的 `{enabled, live}` 与配置 `targets` 决定。
    ///
    /// 手动停过（`enabled=false`）的 bot 不会在 engine 被 GUI 自动重拉后悄悄回到 live；
    /// 租约被独立 bot 占用时只记警告返回 false，engine 继续正常提供 GUI/读/手动发送服务。
    pub fn auto_restore(&mut self) -> bool {
        if !self.auto_start {
            return false;
        }
        if std::env::var("WXLINK_TEST_PIPE").is_ok() {
            tracing::debug!("测试环境（WXLINK_TEST_PIPE 已设置），跳过自动恢复");
            return false;
        }

        let Ok(cfg) = BotConfig::load_host(&self.cfg_path) else {
            tracing::warn!("自动恢复跳过：读配置失败");
            return false;
        };
        let state = read_runtime_bot_state_from(&self.bot_state_path());
        // 即使本次不自动拉起（例如手动停过 enabled=false），也把持久化的 live 开关反映到停止态 bot_status。
        self.bot_live = state.live;
        if !should_auto_restore(&state, cfg.targets.is_empty()) {
            if state.enabled == Some(false) {
                tracing::info!("上次已手动停止自动回复（enabled=false），本次不自动恢复");
            }
            return false;
        }

        let live = state.live;
        match self.bot_set(true, Some(live)) {
            Ok(_) => {
                tracing::info!(
                    "已自动恢复自动回复（{} 个会话，live={}）",
                    cfg.targets.len(),
                    live
                );
                true
            }
            Err(e) => {
                if matches!(e, WxError::BotRunnerBusy { .. }) {
                    tracing::warn!(
                        "自动恢复跳过：已有其它自动回复实例持有跨进程租约（{e}）。engine 继续运行，不双开 bot。"
                    );
                } else {
                    tracing::warn!("自动恢复自动回复失败: {e}");
                }
                false
            }
        }
    }

    /// 按配置打开/关闭常驻注入模式。
    ///
    /// # 为什么跟着 engine 生命周期走
    ///
    /// engine 是这个项目里**唯一的注入方**（见 main.rs 文件头的进程拓扑）。
    /// 常驻 DLL 住在微信进程里，如果不由 engine 负责开关，
    /// 就会出现「engine 都退出了、微信里还留着我们的泵线程」——
    /// 用户看不见但它在每 120ms 扫一次目录。
    ///
    /// 所以：engine 启动时按配置打开，退出时关掉并**验证模块真的没了**。
    ///
    /// # 打开 = 预注入一次
    ///
    /// 只写开关文件是不够的 —— 开关只在**下一次注入**时生效。
    /// 而常驻的收益是「从第一次操作起就不再注入」，所以这里主动
    /// 发一次轻量请求把 DLL 注入并让它进泵循环。
    ///
    /// 用 `SELECT 1` 而不是 `Discover`：只要注入成功、泵线程起来就行，
    /// 不需要真的扫一遍内存（那要 400ms）。查询本身失败也无所谓。
    ///
    /// # 返回
    ///
    /// `Some(true)` = 已打开；`Some(false)` = 已关闭；`None` = 没动。
    pub fn apply_resident(&mut self, want: bool) -> Option<bool> {
        // ★ 测试环境不碰常驻状态。
        //
        // # 为什么必须挡（这是真踩到的）
        //
        // 真机契约测试（`tests/engine_live.rs`）会 spawn **真实的 engine 子进程**
        // 来验证管道协议。那个子进程启动时会走这里、退出时会走
        // `apply_resident(false)` 卸载。
        //
        // 但 `%TEMP%\wxlink-resident.on` 和心跳文件是**全局共享**的 ——
        // 于是跑一次测试就会把用户正在跑的 engine 的常驻状态删掉。
        //
        // 实测：测试前「常驻运行中」，跑完测试变「单次注入模式」。
        // 用户完全看不出为什么，只会觉得「这功能时好时坏」。
        //
        // 判据用 `WXLINK_TEST_PIPE` —— 它本来就是测试专用的隔离开关
        // （和 `auto_restore` 里用的是同一个，见那里的注释）。
        // 正常运行时绝不会设置。
        if cfg!(test) || std::env::var("WXLINK_TEST_PIPE").is_ok() {
            tracing::debug!("测试环境（cfg(test) 或 WXLINK_TEST_PIPE），不碰常驻状态");
            return None;
        }

        // 非本 engine 绑定的旧驻留（旧 engine 遗留孤儿泵、CLI 非托管泵等）必须先收掉重绑，
        // 确保当前运行的常驻泵句柄看门狗指向的是当前这个 engine 进程。
        // 单次 probe 同时覆盖在场、可用性与加载方式，把原先 3 次 ToolHelp32 快照合并为 1 次。
        let flag_on = wxlink_core::wechat::resident_enabled();
        let main_pid = wxlink_core::wechat::main_process().ok().map(|m| m.pid);
        let probe = main_pid.map(wxlink_core::wechat::probe_resident_instances);
        let alive = main_pid
            .map(wxlink_core::wechat::resident_alive)
            .unwrap_or(false);
        let want_mode = wxlink_core::wechat::inject_mode();
        let module_present = probe.is_some_and(|p| p.module_present());
        let dll_alive = probe.is_some_and(|p| p.usable_with(flag_on, alive, want_mode));
        let owner_pid = wxlink_core::wechat::resident_owner_pid();
        let resident_mode = probe.and_then(|p| p.instance_mode());

        if should_noop_resident(
            want,
            flag_on,
            dll_alive,
            owner_pid,
            std::process::id(),
            resident_mode,
            want_mode,
        ) {
            return None;
        }

        // 走到这里的 !want 必然是开关仍开着（flag_on=true），继续走下方显式卸载清理干净。

        if want {
            // 若微信里已有旧泵在跑（无论 owner 是不是已死的旧 engine，或没绑 owner），先显式停掉它，
            // 避免旧泵持有死句柄自卸与新泵预热抢请求目录或出现 3 秒心跳降级窗口。
            if module_present {
                if let Some(pid) = main_pid {
                    if let Err(e) = wxlink_core::wechat::shutdown_resident(
                        pid,
                        std::time::Duration::from_secs(3),
                    ) {
                        tracing::warn!("重绑托管常驻前停止旧泵返回错误: {e}");
                    }
                }
            }
            // 先写开关与 owner（本 engine PID），再预热注入——新加载的 payload 进 run_resident 时读到的就是本 PID。
            if let Err(e) =
                wxlink_core::wechat::set_resident_with_owner(true, Some(std::process::id()))
            {
                tracing::warn!("打开常驻注入失败: {e}");
                return None;
            }
            // 预热：让 DLL 立刻注入并进泵循环。
            //
            // 失败不算致命 —— 开关已经写好了，下一次真实操作照样会注入。
            // 必须直接调用 payload；只读 Service::sql 已被分流到快照，不会预热 DLL。
            match self.svc.prewarm_resident() {
                Ok(_) => tracing::info!("常驻注入已启用（已预热注入一次）"),
                Err(e) => tracing::warn!("常驻注入已启用，但预热失败（不影响后续）: {e}"),
            }
            Some(true)
        } else {
            // 先仅移除开关与 owner 标志（防止退出期间监控/并发逻辑看到 resident.on 重注），
            // 保留心跳与反射存活标记给 shutdown_resident 真实等待退出校验，结束后再清残留心跳。
            wxlink_core::wechat::clear_resident_flag();
            match wxlink_core::wechat::main_process() {
                Ok(m) => {
                    match wxlink_core::wechat::shutdown_resident(
                        m.pid,
                        std::time::Duration::from_secs(5),
                    ) {
                        Ok(r) => {
                            if r.modules_left == 0 {
                                tracing::info!(
                                    "常驻注入已关闭，微信进程已干净（{}ms）",
                                    r.waited.as_millis()
                                );
                            } else {
                                tracing::warn!(
                                    "常驻注入已关闭，但还有 {} 份模块没卸掉",
                                    r.modules_left
                                );
                            }
                        }
                        Err(e) => tracing::warn!("卸载常驻 DLL 失败: {e}"),
                    }
                }
                Err(e) => tracing::warn!("取微信进程失败，跳过卸载: {e}"),
            }
            let _ = wxlink_core::wechat::set_resident(false);
            Some(false)
        }
    }

    /// 自动回复状态。
    ///
    /// # 为什么停止时也返回全字段
    ///
    /// 原来没跑时只回 `{"running": false}`，客户端的反序列化结构体
    /// 如果要求 `live` 是 bool（非 Option），就整个解析失败 ——
    /// 表现是「GUI 上 bot 状态那一栏永远是空的」，而且没有任何报错。
    ///
    /// 形状稳定比省几个字节重要得多。
    /// 解析 `bot_models` 参数为 owned 任务（委托 `BotModelsJob::prepare`，供同步 dispatch 与单测使用）。
    pub fn prepare_bot_models(
        &self,
        params: &serde_json::Map<String, Value>,
    ) -> Result<BotModelsJob, wxlink_ipc::ErrorInfo> {
        BotModelsJob::prepare(&self.cfg_path, params)
    }

    /// 同步执行版本（供 `dispatch` 同步分发与单测使用；线上主循环由常驻读池 worker 执行）。
    pub fn bot_models(
        &self,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Value, wxlink_ipc::ErrorInfo> {
        self.prepare_bot_models(params)?
            .run()
            .map_err(|e| wxlink_ipc::ErrorInfo::new("model_query_failed", e))
    }

    pub fn bot_status(&self) -> Value {
        self.bot_status_with(None)
    }

    fn bot_status_with(&self, cfg: Option<&BotConfig>) -> Value {
        // cfg 为 None 时自己 load_host 一次；status 传入已读配置则复用同一版本。
        let owned_cfg = match cfg {
            Some(_) => None,
            None => BotConfig::load_host(&self.cfg_path).ok(),
        };
        let cfg = cfg.or(owned_cfg.as_ref());
        // 只借快照拷贝小字段，绝不克隆 50 条 recent_decisions 做无用功。
        let (running, live, stats, cfg_llm_enabled, context, muted_targets, takeovers_raw) =
            match self.bot_handle.as_ref() {
                Some(h) => h.with_snapshot(|snap| {
                    (
                        snap.running,
                        snap.live,
                        snap.stats,
                        snap.llm_enabled,
                        snap.last_context
                            .as_ref()
                            .map(context_stats_json)
                            .unwrap_or(Value::Null),
                        snap.muted_targets.clone(),
                        snap.takeovers.clone(),
                    )
                }),
                None => (
                    false,
                    self.bot_live,
                    Default::default(),
                    false,
                    Value::Null,
                    Vec::new(),
                    Vec::new(),
                ),
            };
        // draft_mode 始终读当前配置文件，停止态也不拿陈旧 bot 内存冒充。
        let draft_mode = cfg.map(|c| c.draft_mode).unwrap_or(false);
        let qcfg = cfg
            .and_then(|c| c.llm.as_ref())
            .map(|l| l.quota.clone())
            .unwrap_or_default();
        let (quota_path, qstate) = self.cached_quota_snapshot();
        let billing = qstate.billing_json(&qcfg, &quota_path);
        let drafts_pending = self.drafts_pending_count();
        // 停止态 llm_enabled 必须为 null（GUI 注释明确「bot 没在跑时 LLM 状态是 null 未知不能误判坏了」）。
        let llm_enabled = if running {
            json!(cfg_llm_enabled)
        } else {
            Value::Null
        };
        // GUI `llm_broken()` 只看 llm_disabled_reason 是否非空：用户主动关 LLM（enabled=false）不算「模型坏了」，
        // 只有配置启用但 runner 构建失败（如缺 key）或密钥熔断时才给原因。
        let llm_disabled_reason = if running && cfg_llm_enabled {
            self.bot_handle
                .as_ref()
                .and_then(|h| h.llm_circuit_reason())
                .map(|s| json!(s))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let takeovers: Vec<Value> = takeovers_raw
            .into_iter()
            .map(|(target, remaining_secs)| {
                json!({ "target": target, "remaining_secs": remaining_secs })
            })
            .collect();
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
            "draft_mode": draft_mode,
            "llm_enabled": llm_enabled,
            "llm_disabled_reason": llm_disabled_reason,
            "context": context,
            "muted_targets": muted_targets,
            "takeovers": takeovers,
            "source": self.bot_source_json(running),
            // 模型运行指标（token、缓存命中、延迟与主备切换）本进程内累计，停止 bot 后仍可读。
            "llm_metrics": json!(self.model_exec.runtime_metrics()),
            "billing": billing,
        })
    }

    fn bot_source_json(&self, running: bool) -> Value {
        let bot_targets: Vec<String> = self.watch_hub.bot_targets().into_iter().collect();
        let watch_set: std::collections::HashSet<&str> =
            self.watch.targets.iter().map(String::as_str).collect();
        let covered_targets: Vec<String> = bot_targets
            .iter()
            .filter(|t| watch_set.contains(t.as_str()))
            .cloned()
            .collect();
        let watching = running
            && !bot_targets.is_empty()
            && self.watch.truly_running()
            && bot_targets.len() == covered_targets.len();
        json!({
            "watching": watching,
            "subscribed_targets": bot_targets,
            "covered_targets": covered_targets,
            "unresolved_tables": self.bot_unresolved,
            "last_event_at": self.last_bot_event_at,
        })
    }

    /// 切换/查询单会话静音暂停，或提前解除人工介入退避（停止态也可设置，跨停启保留）。
    pub fn bot_mute(
        &mut self,
        target: &str,
        muted: Option<bool>,
        clear_takeover: bool,
    ) -> Result<Value, WxError> {
        let target = target.trim();
        if target.is_empty() {
            return Err(WxError::Other("参数 target 不能为空".into()));
        }
        let h = self.bot_handle.as_ref().ok_or_else(|| {
            WxError::Other("自动回复监督器未就绪（创建失败），请重启 engine".into())
        })?;
        if let Some(m) = muted {
            h.set_muted(target, m).map_err(WxError::Other)?;
        }
        if clear_takeover {
            h.clear_takeover(target).map_err(WxError::Other)?;
        }
        // set_muted / clear_takeover 在监督器内同步 ack 且已刷新快照，这里读到的即最新值。
        let snap = h.snapshot();
        let takeovers: Vec<Value> = snap
            .takeovers
            .into_iter()
            .map(|(t, rem)| json!({ "target": t, "remaining_secs": rem }))
            .collect();
        let is_muted = snap.muted_targets.iter().any(|x| x == target);
        Ok(json!({
            "ok": true,
            "target": target,
            "muted": is_muted,
            "muted_targets": snap.muted_targets,
            "takeovers": takeovers,
        }))
    }

    /// 沙盒试算（默认 `mode="reply"`，同步执行版本；线上 `main.rs` 会把模型任务移交 worker 不阻塞主线程）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bot_test(
        &self,
        target: &str,
        text: &str,
        sender: Option<&str>,
        is_group: Option<bool>,
    ) -> Result<Value, WxError> {
        self.bot_test_with_mode(target, text, sender, is_group, None)
    }

    /// 沙盒试算统一入口：`mode` 支持 `"context_only"` 或 `"reply"`（None 等同 `"reply"`）。
    ///
    /// 同步版本供直接调用方与单测使用；线上管道入口走 [`Engine::prepare_bot_test`] 把 `Async` 任务放 worker。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bot_test_with_mode(
        &self,
        target: &str,
        text: &str,
        sender: Option<&str>,
        is_group: Option<bool>,
        mode: Option<&str>,
    ) -> Result<Value, WxError> {
        match self.prepare_bot_test(target, text, sender, is_group, mode, false) {
            Ok(BotTestPrepared::Immediate(Ok(v))) => Ok(v),
            Ok(BotTestPrepared::Immediate(Err(e))) => Err(WxError::Other(e.message)),
            Ok(BotTestPrepared::Async(job)) => Ok(job.run()),
            Err(e) => Err(WxError::Other(e.message)),
        }
    }

    /// 构建可跨线程移动的沙盒试算上下文（后台 worker 专用；字段全为 Arc/Service 克隆，不碰 Engine 本体）。
    pub fn bot_test_runner(&self) -> BotTestRunner {
        BotTestRunner {
            svc: self.svc.clone(),
            cfg_path: self.cfg_path.clone(),
            mood_path: self.mood_path.clone(),
            model_exec: self.model_exec.clone(),
            model_hook: self.model_hook.clone(),
            #[cfg(not(test))]
            image_key_cache: self.image_key_cache.clone(),
            #[cfg(test)]
            test_history: self.test_history.clone(),
        }
    }

    /// 沙盒试算准备（同步路径供单测与 `dispatch_from` 使用；线上 `main.rs` 走后台 `read_pool` worker）。
    pub fn prepare_bot_test(
        &self,
        target: &str,
        text: &str,
        sender: Option<&str>,
        is_group: Option<bool>,
        mode: Option<&str>,
        include_images: bool,
    ) -> Result<BotTestPrepared, ErrorInfo> {
        self.bot_test_runner()
            .prepare(target, text, sender, is_group, mode, include_images)
    }

    /// 读取或维护好友心情与长期记忆账本（统一走常驻监督器的实例化 `MoodStore`）。
    pub fn bot_mood(
        &self,
        action: &str,
        target: &str,
        nickname: Option<&str>,
        mood: Option<i32>,
        fact: Option<&str>,
        index: Option<usize>,
    ) -> Result<Value, WxError> {
        let act = if action.trim().is_empty() {
            "get"
        } else {
            action.trim()
        };
        let h = self.bot_handle.as_ref().ok_or_else(|| {
            WxError::Other("自动回复监督器未就绪（创建失败），无法访问心情账本".into())
        })?;

        if act == "list" || (act == "get" && target.trim().is_empty()) {
            let resp = h.mood_command(MoodCommand::List).map_err(WxError::Other)?;
            let entries = match resp {
                MoodResponse::List(list) => list,
                MoodResponse::One(one) => vec![one],
            };
            let users: Vec<Value> = entries
                .into_iter()
                .map(|e| {
                    json!({
                        "target": e.target,
                        "mood": e.mood,
                        "tone": e.tone,
                        "nickname": e.nickname,
                        "facts_count": e.facts.len(),
                        "updated_at": e.updated_at,
                    })
                })
                .collect();
            return Ok(json!({ "ok": true, "users": users }));
        }

        let target = target.trim();
        if target.is_empty() {
            return Err(WxError::Other("参数 target 不能为空".into()));
        }
        let cmd = match act {
            "get" => MoodCommand::Get(target.to_string()),
            "set_nickname" => {
                let nick = nickname.ok_or_else(|| WxError::Other("缺少 nickname 参数".into()))?;
                MoodCommand::SetNickname(target.to_string(), nick.to_string())
            }
            "set_mood" => {
                let m = mood.ok_or_else(|| WxError::Other("缺少 mood 参数".into()))?;
                MoodCommand::SetMood(target.to_string(), m)
            }
            "add_fact" => {
                let f = fact
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| WxError::Other("缺少 fact 参数".into()))?;
                if f.chars().count() < 4 {
                    return Err(WxError::Other("长期记忆至少需要 4 个字符".into()));
                }
                MoodCommand::AddFact(target.to_string(), f.to_string())
            }
            "remove_fact" => {
                let idx = index.ok_or_else(|| WxError::Other("缺少 index 参数".into()))?;
                MoodCommand::RemoveFact(target.to_string(), idx)
            }
            "reset" => MoodCommand::Reset(target.to_string()),
            other => return Err(WxError::Other(format!("不支持的 bot_mood action: {other}"))),
        };
        let resp = h.mood_command(cmd).map_err(WxError::Other)?;
        match resp {
            MoodResponse::One(e) => {
                let mut v = serde_json::to_value(&e)
                    .map_err(|err| WxError::Other(format!("序列化心情视图失败: {err}")))?;
                if let Some(map) = v.as_object_mut() {
                    map.insert("ok".into(), json!(true));
                }
                Ok(v)
            }
            MoodResponse::List(list) => Ok(json!({ "ok": true, "count": list.len() })),
        }
    }

    /// 列出待审批草稿（最新磁盘视图 + 上下文过时提示 `newer_incoming_count` / `stale`）。
    pub fn bot_drafts(&self) -> Value {
        let draft_mode = BotConfig::load_host(&self.cfg_path)
            .map(|c| c.draft_mode)
            .unwrap_or(false);
        let drafts = self.drafts.list_fresh().unwrap_or_else(|e| {
            tracing::warn!("读取最新待审批草稿失败（退回本进程内存视图）: {e}");
            self.drafts.list()
        });
        let now_unix = unix_now_secs().max(0) as u64;

        fn draft_conv(d: &Draft) -> String {
            d.source_conversation
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(d.target.as_str())
                .to_string()
        }

        // 按源会话去重后每组最多读一次轻量游标（上限 100 条足够判断 ≥3 条新消息），
        // 避免 200 条草稿逐条扫库把主线程卡死；不读正文列，消除每拍重复的 hex/zstd/XML 解析放大。
        // 读失败按 0 条计，但年龄过期仍照常判定。
        let convs: std::collections::BTreeSet<String> = drafts
            .iter()
            .map(draft_conv)
            .filter(|c| !c.is_empty())
            .collect();
        let mut rows_by_conv: std::collections::HashMap<String, Vec<TurnStamp>> =
            std::collections::HashMap::new();
        for conv in convs {
            let rows = self.read_turn_stamps(&conv, 100).unwrap_or_default();
            rows_by_conv.insert(conv, rows);
        }

        let items: Vec<Value> = drafts
            .iter()
            .map(|d| {
                let conv = draft_conv(d);
                let newer = if conv.is_empty() {
                    0
                } else {
                    rows_by_conv
                        .get(&conv)
                        .map(|rows| newer_incoming_from_stamps(rows, d))
                        .unwrap_or(0)
                };
                let stale = compute_stale(newer, now_unix.saturating_sub(d.created_at));
                let mut v = serde_json::to_value(d).unwrap_or_else(
                    |_| json!({ "id": d.id, "target": d.target, "reply": d.reply }),
                );
                if let Some(m) = v.as_object_mut() {
                    m.insert("newer_incoming_count".into(), json!(newer));
                    m.insert("stale".into(), json!(stale));
                }
                v
            })
            .collect();
        json!({
            "ok": true,
            "draft_mode": draft_mode,
            "count": items.len(),
            "drafts": items,
        })
    }

    /// 轻量读取会话游标行（生产走只读快照 `Service::read_turn_stamps`，单测从 `test_history` 合成表映射四字段）。
    fn read_turn_stamps(&self, conv: &str, limit: usize) -> Result<Vec<TurnStamp>, String> {
        #[cfg(test)]
        {
            let guard = self.test_history.read().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.errors.get(conv) {
                return Err(err.clone());
            }
            let rows = guard.rows.get(conv).map(Vec::as_slice).unwrap_or(&[]);
            let start = rows.len().saturating_sub(limit);
            Ok(rows[start..]
                .iter()
                .map(|row| TurnStamp {
                    db: row.db.clone(),
                    local_id: row.local_id.clone(),
                    create_time: row.create_time,
                    is_self: row.is_self,
                })
                .collect())
        }
        #[cfg(not(test))]
        self.svc
            .read_turn_stamps(conv, limit)
            .map_err(|e| e.to_string())
    }

    /// 批准并发送一条待审批草稿（未改字版本，兼容既有调用方）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bot_approve(&mut self, id: u64) -> Result<Value, WxError> {
        self.bot_approve_with(id, None)
    }

    /// 批准并（可选改字后）发送草稿：严格 `claim(落盘 Approving) → execute_send → complete / rollback`。
    pub fn bot_approve_with(
        &mut self,
        id: u64,
        edited_text: Option<String>,
    ) -> Result<Value, WxError> {
        // 空白 edited_text 在 claim_for_approve 之前就拒绝，绝不改变草稿 Pending 状态。
        let edited = match edited_text {
            Some(raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    return Err(WxError::Other(
                        "edited_text 不能为空字符串；不改字请省略该参数".into(),
                    ));
                }
                Some(t.to_string())
            }
            None => None,
        };

        // 1. 锁内重读磁盘并原子认领为 Approving（已是 Approving 或不存在返回中文 Err，绝不发送）。
        let draft = self.drafts.claim_for_approve(id).map_err(WxError::Other)?;
        let is_edited = edited.is_some();
        let text = edited.unwrap_or_else(|| draft.reply.clone());
        let host_cfg = BotConfig::load_host(&self.cfg_path).ok();
        let seg_cfg = host_cfg
            .as_ref()
            .map(|c| c.segmented_reply.clone())
            .unwrap_or_default();
        let max_reply_chars = host_cfg
            .as_ref()
            .and_then(|c| c.llm.as_ref())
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

        // 2. 统一真发内核（实时白名单 → 版本护栏双闸 → 常驻预热 → 限流发送）先发第一个气泡。
        let send_res = self.execute_send(&draft.target, &first_bubble);
        // 后续气泡不在主线程 sleep（会卡住 GUI IPC），交给监督器 50ms Tick 按打字间隔逐条发。
        let send_remaining_approved = |this: &mut Self| {
            if approve_segments.len() <= 1 {
                return;
            }
            let rest: Vec<String> = approve_segments[1..].to_vec();
            let account_id = draft.account_id.clone().unwrap_or_default();
            let source_conversation = draft
                .source_conversation
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| draft.target.clone());
            let is_group = draft
                .source_conversation
                .as_deref()
                .unwrap_or(&draft.target)
                .ends_with("@chatroom");
            let mut delivered_by_state_machine = false;
            if let Some(h) = &this.bot_handle {
                let ev = wxlink_assistant::session::SessionEvent::ApprovedSegments {
                    session_key: wxlink_assistant::session::SessionKey::new(
                        account_id,
                        source_conversation,
                    ),
                    target: draft.target.clone(),
                    source_code: draft.source.clone(),
                    segments: rest.clone(),
                    is_group,
                    now: std::time::Instant::now(),
                };
                if h.post_event(ev).is_ok() {
                    delivered_by_state_machine = true;
                }
            }
            // 兜底：监督器句柄不可用时同步发完剩余气泡，绝不把「批准了却没发全」悄悄吞掉。
            if !delivered_by_state_machine {
                for seg in &rest {
                    if let Err(e) = this.execute_send(&draft.target, seg) {
                        tracing::warn!("批准草稿后续分段发送失败（前段已发出）：{e}");
                        this.pending_broadcasts
                            .push(wxlink_engine::events::Output::Decision(serde_json::json!({
                                "action": "failed",
                                "source": "none",
                                "target": draft.target,
                                "table": draft.table,
                                "text": "",
                                "reply": null,
                                "reason": format!("批准草稿后续分段发送失败：{e}"),
                            })));
                        break;
                    }
                }
            }
        };

        let build_replied_decision = |seq: Option<u64>| -> Value {
            let table = if !draft.table.trim().is_empty() {
                draft.table.clone()
            } else {
                draft
                    .msg_key
                    .as_deref()
                    .and_then(parse_msg_key_parts)
                    .map(|p| p.1.to_string())
                    .unwrap_or_default()
            };
            let trigger_keys: Vec<String> = draft
                .msg_key
                .clone()
                .filter(|s| !s.trim().is_empty())
                .into_iter()
                .collect();
            session_decision_value(&SessionDecision {
                action: "replied".to_string(),
                source: if draft.source.trim().is_empty() {
                    "none".to_string()
                } else {
                    draft.source.clone()
                },
                target: Some(draft.target.clone()),
                table,
                text: draft.incoming_text.clone(),
                reply: Some(text.clone()),
                reason: None,
                llm_ms: draft.llm_ms,
                seq,
                msg_key: draft.msg_key.clone(),
                trigger_keys,
                job_id: None,
                draft_id: Some(id),
                context: None,
                failure: None,
                agent_steps: None,
                tools_used: Vec::new(),
            })
        };
        let build_approve_info = || ApprovedReplyInfo {
            account_id: draft.account_id.clone().unwrap_or_default(),
            source_conversation: draft
                .source_conversation
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| draft.target.clone()),
            is_group: draft
                .source_conversation
                .as_deref()
                .unwrap_or(&draft.target)
                .ends_with("@chatroom"),
            speaker_label: draft
                .speaker_name
                .clone()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "对方".to_string()),
            user_texts: draft.trigger_texts_or_legacy(),
            sent_text: text.clone(),
        };

        match send_res {
            Ok(o) if o.ok => {
                // 3a. 只有发送成功才出队删除草稿。
                match self.drafts.complete_approve_remove(id) {
                    Ok(_) => {
                        if let Some(h) = &self.bot_handle {
                            // 内部已登记 record_bot_send 防回声并触发后台心情 judge，绝不再调旧的 record_sent。
                            if let Err(e) = h.note_approved_reply_sent(build_approve_info()) {
                                tracing::warn!(
                                    "记录人工批准回复到状态机失败（消息已发出，不回滚）: {e}"
                                );
                            }
                        }
                        self.pending_broadcasts
                            .push(wxlink_engine::events::Output::Decision(
                                build_replied_decision(o.seq),
                            ));
                        send_remaining_approved(self);
                        let remaining = self
                            .drafts
                            .list_fresh()
                            .map(|v| v.len())
                            .unwrap_or_else(|_| self.drafts.len());
                        Ok(json!({
                            "ok": true,
                            "id": id,
                            "target": draft.target,
                            "wxid": draft.target,
                            "seq": o.seq,
                            "text": text,
                            "remaining": remaining,
                        }))
                    }
                    Err(e) => {
                        // 消息已真实发出但出队写盘失败：磁盘草稿仍是 Approving 不会被盲批重发；
                        // 如实告知「已发出、请勿重复批准」，并照常推 replied 事件与回声/心情记录。
                        if let Some(h) = &self.bot_handle {
                            let _ = h.note_approved_reply_sent(build_approve_info());
                        }
                        self.pending_broadcasts
                            .push(wxlink_engine::events::Output::Decision(
                                build_replied_decision(o.seq),
                            ));
                        send_remaining_approved(self);
                        Err(WxError::Other(format!(
                            "消息已发出（seq={:?}），但草稿 #{id} 出队写盘失败：{e}；请勿重复批准，请先刷新草稿列表核对",
                            o.seq
                        )))
                    }
                }
            }
            other => {
                // 3b. 明确发送失败：退回 Pending 并记 last_error 可重试；原 WxError 透传保住 send_paused 等错误码。
                let (mut reason, ret_err) = match other {
                    Ok(o) => {
                        let r = format!("发送未成功（返回 ok=false，seq={:?}），未确认送达", o.seq);
                        (
                            r.clone(),
                            WxError::Other(format!("发送未成功，草稿 #{id} 仍保留在队列中：{r}")),
                        )
                    }
                    Err(e) => (e.to_string(), e),
                };
                let lower = reason.to_ascii_lowercase();
                if lower.contains("超时")
                    || lower.contains("timeout")
                    || lower.contains("timed out")
                {
                    reason.push_str("（若超时未确认送达，请先到微信核对是否已收到，避免重发）");
                }
                self.rollback_approve_safely(id, &reason);
                Err(ret_err)
            }
        }
    }

    fn rollback_approve_safely(&mut self, id: u64, reason: &str) {
        if let Err(e) = self.drafts.rollback_approve(id, reason) {
            tracing::error!(
                "草稿 #{id} 发送失败后回滚为 pending 失败（保持 approving 防盲批）: {e}"
            );
        }
    }

    /// 丢弃一条待审批草稿，不发送（Approving 发送途中拒绝并保护）。
    pub fn bot_reject(&mut self, id: u64) -> Result<Value, WxError> {
        let removed = self
            .drafts
            .reject_checked(id)
            .map_err(WxError::Other)?
            .ok_or_else(|| {
                WxError::Other(format!("待审批草稿 #{id} 不存在（可能已被批准或拒绝）"))
            })?;
        let remaining = self
            .drafts
            .list_fresh()
            .map(|v| v.len())
            .unwrap_or_else(|_| self.drafts.len());

        let msg_key = removed.msg_key.clone().filter(|s| !s.trim().is_empty());
        let table = if !removed.table.trim().is_empty() {
            removed.table.clone()
        } else {
            msg_key
                .as_deref()
                .and_then(parse_msg_key_parts)
                .map(|p| p.1.to_string())
                .unwrap_or_default()
        };
        let trigger_keys: Vec<String> = msg_key.clone().into_iter().collect();
        let decision = session_decision_value(&SessionDecision {
            action: "rejected".to_string(),
            source: if removed.source.trim().is_empty() {
                "none".to_string()
            } else {
                removed.source.clone()
            },
            target: Some(removed.target.clone()),
            table,
            text: removed.incoming_text.clone(),
            reply: None,
            reason: Some(format!("草稿 #{id} 已被人工拒绝")),
            llm_ms: None,
            seq: None,
            msg_key,
            trigger_keys,
            job_id: None,
            draft_id: Some(id),
            context: None,
            failure: None,
            agent_steps: None,
            tools_used: Vec::new(),
        });
        self.pending_broadcasts
            .push(wxlink_engine::events::Output::Decision(decision));

        Ok(json!({
            "ok": true,
            "id": removed.id,
            "rejected": true,
            "remaining": remaining,
        }))
    }

    pub fn process_event(
        &mut self,
        msg: &wxlink_message::WatchedMessage,
        mut emit: impl FnMut(wxlink_engine::events::Output),
    ) {
        let conv_id = self.table_conversations.get(&msg.table).cloned();
        let is_group = conv_id.as_deref().is_some_and(|c| c.ends_with("@chatroom"))
            || msg.group_sender.is_some()
            || self.group_tables.contains(&msg.table);

        // 所有被监控到的消息先更新撤回留档（路径 A 精确捕获 10002/revokemsg 对应原文）。
        let session_key = conv_id.as_deref().unwrap_or(&msg.table);
        let recalled_original = self.recalls.observe(msg, session_key);

        // 收到新图片时后台即时保全副本（零注入，复用 kvcomm + wxgf 解码），避免撤回后附件被删。
        #[cfg(not(test))]
        if msg.kind == "image" && !self.svc.read_injects() {
            if let Some(sid) = msg.server_id.clone().filter(|s| !s.is_empty()) {
                let svc = self.svc.clone();
                let recalls = Arc::clone(&self.recalls);
                let key_cache = Arc::clone(&self.image_key_cache);
                let sess = session_key.to_string();
                let db = msg.db.clone();
                let local_id = msg.local_id.clone();
                let create_time = msg.create_time;
                let _ = enqueue_image_preserve_job(
                    image_preserve_sender(),
                    Box::new(move || {
                        let Ok(rows) = svc.read_messages(&sess, 40) else {
                            return;
                        };
                        let Some(row) = rows
                            .into_iter()
                            .find(|r| r.local_id == local_id && (db.is_empty() || r.db == db))
                        else {
                            return;
                        };
                        let Some(root) = svc
                            .read_account_root()
                            .or_else(|| wxlink_core::media::find_account_dir(None))
                        else {
                            return;
                        };
                        let (v2_key, xor_hint) = match key_cache.get_key_and_xor_for(&root) {
                            (Some(k), x) => (Some(k), x),
                            (None, _) => match key_cache.try_derive_offline(&root) {
                                Some((k, x)) => (Some(k), x),
                                None => (None, None),
                            },
                        };
                        let raw_body = wxlink_core::parse::decode_hex(&row.body)
                            .unwrap_or_else(|| row.body.as_bytes().to_vec());
                        let parsed = wxlink_message::parse_message(row.local_type, &raw_body);
                        let md5 = parsed
                            .detail
                            .get("md5")
                            .or_else(|| parsed.detail.get("cdnthumbmd5"))
                            .cloned()
                            .unwrap_or_default();
                        let mut idx = wxlink_core::media::MediaIndex::for_exact_lookup(
                            Some(&root),
                            &sess,
                            v2_key,
                        );
                        if !md5.is_empty() {
                            idx.enrich_for_md5s(&svc, std::slice::from_ref(&md5));
                        }
                        if let Ok((bytes, mime, _)) =
                            idx.read_image_best_bytes(&parsed, create_time, xor_hint)
                        {
                            let ext = match mime {
                                "image/png" => "png",
                                "image/gif" => "gif",
                                "image/webp" => "webp",
                                "image/bmp" => "bmp",
                                _ => "jpg",
                            };
                            recalls.save_media_bytes(&sess, &sid, ext, &bytes);
                        }
                    }),
                );
            }
        }

        // 所有被监控到的消息立刻共享 ingest 并广播 message（GUI/MCP 零延迟看到新消息）。
        {
            let mut cg = lock_cache(&self.cache);
            let mut out = wxlink_engine::events::ingest_message(
                &mut self.watch.seen,
                &mut cg,
                msg,
                conv_id.as_deref(),
                is_group,
            );
            if let (Some(entry), wxlink_engine::events::Output::Message(ref mut v)) =
                (recalled_original, &mut out)
            {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("recalled_original".into(), entry.to_json());
                }
            }
            emit(out);
        }

        let running = self.bot_handle.as_ref().is_some_and(|h| h.is_running());
        if !running || !self.bot_tables.contains(&msg.table) {
            // 只属于 MCP/legacy 订阅的表绝不喂给 bot；bot 停止态也不喂。
            return;
        }

        // source_conversation 必须是真实会话 username（wxid / 群 id），不能把 Msg_ 表名喂进状态机，
        // 否则 table_of、@chatroom 判定、历史查询与记忆作用域全部错位。
        let source_conversation = conv_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("Msg_"))
            .map(str::to_string)
            .or_else(|| {
                let g = lock_cache(&self.cache);
                g.get().and_then(|snap| {
                    snap.sessions
                        .iter()
                        .find(|s| s.table == msg.table && !s.username.trim().is_empty())
                        .map(|s| s.username.trim().to_string())
                })
            });
        let Some(source_conversation) = source_conversation else {
            if !self.bot_unresolved.iter().any(|t| t == &msg.table) {
                self.bot_unresolved.push(msg.table.clone());
            }
            tracing::debug!(table = %msg.table, "bot 目标表的会话 username 尚未解析，本条暂不喂入 bot");
            return;
        };

        self.last_bot_event_at = Some(unix_now_millis());
        if let Some(h) = &self.bot_handle {
            let item = InboundItem {
                session_key: SessionKey::new(
                    msg.own_wxid.clone().unwrap_or_default(),
                    source_conversation,
                ),
                msg: msg.clone(),
                is_group,
            };
            // 非阻塞投递：模型调用、历史读取、上下文组装全在监督线程/worker 池，主线程立即返回。
            if let Err(e) = h.incoming(item) {
                tracing::warn!("投递消息到 bot 监督器失败: {e}");
            }
        }
    }

    /// 主线程 bot I/O 泵（`main.rs` 每轮主循环、每次请求后、每次监控消息后调用）：
    /// 1. 执行监督 worker 发来的投递请求（Live 走 `execute_send`、Draft 入草稿库、DryRun 直接回执）并回执；
    /// 2. 把状态机发来的 `SessionDecision` 转成统一 `decision` 事件 JSON；
    /// 3. 带上 `bot_approve`/`bot_reject` 暂存的 `pending_broadcasts`。
    pub fn drain_bot_io(&mut self) -> Vec<wxlink_engine::events::Output> {
        use wxlink_engine::events::Output;
        let mut out = Vec::new();
        // 每轮最多 16 笔防极端积压占满主循环；剩余的下轮（≤20ms）继续，投递 worker 本身有界超时等待。
        for _ in 0..16 {
            match self.bot_reply_rx.try_recv() {
                Ok(job) => {
                    let result = self.execute_reply_request(&job.request);
                    // 状态机只在收到回执后才释放会话投递槽并更新 sent/drafted/dry_runs/failed，
                    // 因此三种 mode（含 DryRun）都必须 send；对端超时后 send 失败忽略即可。
                    let _ = job.reply.send(result);
                }
                Err(_) => break,
            }
        }
        for d in self.bot_decision_rx.try_iter() {
            out.push(Output::Decision(session_decision_value(&d)));
        }
        out.append(&mut self.pending_broadcasts);
        out
    }

    fn execute_reply_request(&mut self, req: &DeliverRequest) -> Result<DeliverReceipt, String> {
        match req.mode {
            CandidateMode::Live => match self.execute_send(&req.target, &req.text) {
                Ok(o) if o.ok => Ok(DeliverReceipt {
                    seq: o.seq,
                    draft_id: None,
                }),
                Ok(_) => Err("发送返回未成功（未确认送达）".into()),
                Err(e) => Err(e.to_string()),
            },
            CandidateMode::Draft => {
                let info = &req.delivery_info;
                // req.text 已由状态机清洗完毕，这里绝不能二次 clean_reply。
                let input = NewDraft {
                    target: req.target.clone(),
                    table: info.table.clone(),
                    incoming_text: info.incoming_text.clone(),
                    reply: req.text.clone(),
                    source: req.source_code.clone(),
                    llm_ms: info.llm_ms,
                    msg_key: info.msg_key.clone(),
                    source_conversation: Some(if info.source_conversation.trim().is_empty() {
                        req.source_conversation.clone()
                    } else {
                        info.source_conversation.clone()
                    }),
                    account_id: if info.account_id.trim().is_empty() {
                        None
                    } else {
                        Some(info.account_id.clone())
                    },
                    speaker_id: None,
                    speaker_name: if info.speaker_label.trim().is_empty() {
                        None
                    } else {
                        Some(info.speaker_label.clone())
                    },
                    trigger_texts: info.trigger_texts.clone(),
                    segments: info.segments.clone(),
                };
                self.drafts.push_rich(input).map(|d| DeliverReceipt {
                    seq: None,
                    draft_id: Some(d.id),
                })
            }
            CandidateMode::DryRun => Ok(DeliverReceipt::default()),
        }
    }

    /// 配置热重载（只读一次 TOML，同时返回变更描述、targets 和常驻开关）。
    ///
    /// bot 运行中且新配置通过严格 `validate()` 时下发 `config_updated`（保留 `RuntimeGate` 静音/接管与累计 `stats`）；
    /// 校验失败时保持原运行参数不动，但宿主级 `resident` 与停止态下的模型执行器仍按新文件更新。
    pub fn reload_config_with_meta(&mut self) -> Result<(Vec<String>, Vec<String>, bool), String> {
        let new = BotConfig::load_host(&self.cfg_path)?;
        // 注入方式是进程级设置：热重载时先同步到 core，后面的 apply_resident 才能
        // 看出「配置换了注入方式 → 旧常驻实例不能幂等复用，要先卸载再按新方式重注」。
        wxlink_core::wechat::apply_config_inject_mode(&new.inject_mode);
        let targets = new.targets.clone();
        let resident = new.resident;
        let running = self.bot_handle.as_ref().is_some_and(|h| h.is_running());
        let changes = if running {
            if let Err(problem) = new.validate() {
                // 配置已由 config_set 落盘时不能因为 bot 字段不完整让运行中的 bot 崩掉或带着错参数重启；
                // 保持原运行参数并明确告诉界面原因。resident 是宿主级开关，不随 bot 校验失败连坐。
                let keep_targets: Vec<String> = self.watch_hub.bot_targets().into_iter().collect();
                return Ok((
                    vec![format!(
                        "配置已保存，但未应用到正在运行的自动回复（保持原参数）：{problem}"
                    )],
                    if keep_targets.is_empty() {
                        targets.clone()
                    } else {
                        keep_targets
                    },
                    resident,
                ));
            }
            self.model_exec.update_from_llm(new.llm.as_ref());
            let c = wxlink_assistant::config_watch::diff(&self.last_bot_cfg, &new);
            let sm_cfg = self.config_with_expanded_allow(&new);
            if let Some(h) = &self.bot_handle {
                h.config_updated(sm_cfg)
                    .map_err(|e| format!("bot 热重载配置下发失败: {e}"))?;
            }
            self.last_bot_cfg = new;
            c
        } else {
            self.model_exec.update_from_llm(new.llm.as_ref());
            let sm_cfg = self.config_with_expanded_allow(&new);
            if let Some(h) = &self.bot_handle {
                if let Err(e) = h.config_updated(sm_cfg) {
                    tracing::debug!("bot 停止态同步配置到监督器失败: {e}");
                }
            }
            self.last_bot_cfg = new;
            vec!["配置已重新读取（自动回复没在跑，模型配置已更新，下次启动生效）".into()]
        };
        Ok((changes, targets, resident))
    }

    /// 热重载后的宿主副作用统一入口（`config_set` 与 `main.rs` 文件监听热重载共用）：
    /// 应用常驻开关，并在 bot 运行时只更新 WatchHub 的 `"bot"` 订阅（并集没变不重启监控）。
    pub fn apply_config_runtime_effects(
        &mut self,
        bot_targets: Vec<String>,
        want_resident: bool,
    ) -> Option<bool> {
        // 若通道2 正在运行（持有 standard 常驻泵），bot 配置热重载不得把进程注入方式/常驻抢回 reflective；
        // 否则恢复 bot 自己的 inject_mode 与 resident。两者都不改 bot-config.toml 文本本身。
        let guard_standard = self.recall_guard.wants_standard_pump();
        let eff_mode = if guard_standard {
            "standard"
        } else {
            self.last_bot_cfg.inject_mode.as_str()
        };
        wxlink_core::wechat::apply_config_inject_mode(eff_mode);
        let resident_result =
            self.apply_resident(if guard_standard { true } else { want_resident });
        if self.bot_handle.as_ref().is_some_and(|h| h.is_running()) {
            if let Err(e) = self.ensure_bot_watch(bot_targets) {
                tracing::warn!("热重载同步 bot 监控订阅失败: {e}");
            }
        }
        self.recall_guard
            .set_base_inject_mode(&self.last_bot_cfg.inject_mode);
        self.recall_guard.reconcile();
        resident_result
    }

    // ───────────── config ─────────────

    /// 读配置原文 + 校验结果。
    ///
    /// # 为什么同时返回原文和校验结果
    ///
    /// GUI 的配置编辑器要显示原文让用户改，同时显示「哪里不对」。
    /// 分两次请求的话中间可能有竞态（用户改了文件），
    /// 一次返回保证两者对应同一份内容。
    /// 为配置里的 wxid 补充可读显示名（优先命中会话缓存；`allow_db` 时批量补查一次 contact.db）。
    fn resolve_config_names(
        &self,
        cfg: &BotConfig,
        allow_db: bool,
    ) -> std::collections::HashMap<String, String> {
        let mut wanted: Vec<String> = Vec::new();
        for item in cfg
            .targets
            .iter()
            .chain(cfg.allow.iter())
            .chain(cfg.ignore_senders.iter())
            .chain(cfg.group_target.iter())
        {
            let trimmed = item.trim();
            if wxlink_core::service::looks_like_wxid(trimmed)
                && !wanted.iter().any(|x| x == trimmed)
            {
                wanted.push(trimmed.to_string());
            }
        }
        let mut names = std::collections::HashMap::new();
        if wanted.is_empty() {
            return names;
        }
        // 只在缓存锁内借用快照填充名称，释放锁后再走 allow_db SQL，锁绝不跨 SQL。
        {
            let g = lock_cache(&self.cache);
            if let Some(snap) = g.get() {
                for s in &snap.sessions {
                    if !s.display.is_empty()
                        && s.display != s.username
                        && wanted.iter().any(|w| w == &s.username)
                    {
                        names.insert(s.username.clone(), s.display.clone());
                    }
                }
            }
        }
        if allow_db {
            let missing: Vec<String> = wanted
                .into_iter()
                .filter(|w| !names.contains_key(w))
                .collect();
            if !missing.is_empty() {
                let (resolved, _) = wxlink_core::group::try_resolve_wxids(&self.svc, &missing);
                for (k, v) in resolved {
                    if !v.is_empty() && v != k {
                        names.insert(k, v);
                    }
                }
                let unnamed_rooms: Vec<String> = missing
                    .into_iter()
                    .filter(|w| w.ends_with("@chatroom") && !names.contains_key(w))
                    .collect();
                if !unnamed_rooms.is_empty() {
                    let titles = wxlink_core::group::resolve_unnamed_chatrooms(
                        &self.svc,
                        &unnamed_rooms,
                        None,
                    );
                    names.extend(titles);
                }
            }
        }
        names
    }

    pub fn config_get(&self) -> Result<Value, ErrorInfo> {
        let text = std::fs::read_to_string(&self.cfg_path).map_err(|e| {
            ErrorInfo::new(
                "internal",
                format!("读配置失败 {}: {e}", self.cfg_path.display()),
            )
        })?;

        match BotConfig::parse_host(&text) {
            Ok(cfg) => {
                let names = self.resolve_config_names(&cfg, true);
                let rev = config_rev(&text);
                let (bot_valid, bot_problems) = match cfg.validate() {
                    Ok(()) => (true, Vec::new()),
                    Err(e) => (false, split_problems(&e)),
                };
                Ok(json!({
                    "ok": true,
                    "path": self.cfg_path.display().to_string(),
                    "text": text,
                    "valid": true,
                    "syntax_valid": true,
                    "bot_valid": bot_valid,
                    "bot_problems": bot_problems,
                    "rev": rev,
                    "problems": [],
                    "targets": cfg.targets,
                    "allow": cfg.allow,
                    "names": names,
                    "llm": {
                        "configured": cfg.llm.is_some(),
                        "enabled": cfg.llm.as_ref().map(|l| l.enabled).unwrap_or(false),
                        "model": cfg.llm.as_ref().map(|l| l.model.clone()),
                    },
                }))
            }
            Err(e) => {
                let rev = config_rev(&text);
                Ok(json!({
                    "ok": true,
                    "path": self.cfg_path.display().to_string(),
                    "text": text,
                    "valid": false,
                    "syntax_valid": false,
                    "bot_valid": false,
                    "bot_problems": [],
                    "rev": rev,
                    "problems": e.lines().map(|s| s.trim().to_string()).collect::<Vec<_>>(),
                }))
            }
        }
    }

    /// 写配置。
    ///
    /// # 校验失败绝不落盘
    ///
    /// 这是硬要求。GUI 允许用户在半成品状态下点保存，
    /// 如果落盘了，下次 engine 重启就会因为配置非法而起不来 ——
    /// 用户只能手写文件才能救回来。
    ///
    /// # 为什么先备份
    ///
    /// 用户可能改出一个「能解析但语义完全不对」的配置
    /// （比如 targets 全删了）。有备份就能一键回退。
    pub fn config_set(&mut self, text: &str, save: bool) -> Result<Value, ErrorInfo> {
        self.config_set_with_base_rev(text, save, None)
    }

    /// 带可选乐观并发基线 `base_rev` 的写配置入口。
    ///
    /// 只有 `save == true` 且 `base_rev` 非空、磁盘当前内容版本与之不一致时才判冲突返回
    /// `conflict: true`（不写文件、不写备份）；`save == false` 纯校验永远不做冲突判断。
    pub fn config_set_with_base_rev(
        &mut self,
        text: &str,
        save: bool,
        base_rev: Option<&str>,
    ) -> Result<Value, ErrorInfo> {
        match BotConfig::parse_host(text) {
            Ok(cfg) => {
                let (bot_valid, bot_problems) = match cfg.validate() {
                    Ok(()) => (true, Vec::new()),
                    Err(e) => (false, split_problems(&e)),
                };
                let new_rev = config_rev(text);
                if !save {
                    let names = self.resolve_config_names(&cfg, false);
                    // 只校验不保存（GUI 边打字边校验用）
                    return Ok(json!({
                        "ok": true,
                        "saved": false,
                        "valid": true,
                        "syntax_valid": true,
                        "bot_valid": bot_valid,
                        "bot_problems": bot_problems,
                        "rev": new_rev,
                        "targets": cfg.targets,
                        "allow": cfg.allow,
                        "names": names,
                    }));
                }

                if let Some(base) = base_rev.map(str::trim).filter(|s| !s.is_empty()) {
                    let current_text = match std::fs::read_to_string(&self.cfg_path) {
                        Ok(t) => t,
                        Err(e) => {
                            return Ok(json!({
                                "ok": true,
                                "saved": false,
                                "conflict": true,
                                "valid": true,
                                "syntax_valid": true,
                                "bot_valid": bot_valid,
                                "problems": [format!("读取当前配置文件失败，无法校验并发版本：{e}")],
                            }));
                        }
                    };
                    let current_rev = config_rev(&current_text);
                    if current_rev != base {
                        return Ok(json!({
                            "ok": true,
                            "saved": false,
                            "conflict": true,
                            "valid": true,
                            "syntax_valid": true,
                            "bot_valid": bot_valid,
                            "current_rev": current_rev,
                            "rev": current_rev,
                        }));
                    }
                }

                // 备份现有文件（毫秒级时间戳，防止同一秒内连续保存互相覆盖备份）
                if self.cfg_path.is_file() {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let bak = self.cfg_path.with_extension(format!("toml.bak-{stamp}"));
                    let _ = std::fs::copy(&self.cfg_path, &bak);
                }
                // 原子写：先写同目录临时文件再 rename，避免 ConfigWatcher 读到半截 TOML 误报语法错误。
                let tmp_cfg = self
                    .cfg_path
                    .with_extension(format!("toml.tmp-{}", std::process::id()));
                let write_result = std::fs::write(&tmp_cfg, text)
                    .and_then(|()| std::fs::rename(&tmp_cfg, &self.cfg_path));
                if let Err(e) = write_result {
                    let _ = std::fs::remove_file(&tmp_cfg);
                    return Err(ErrorInfo::new("internal", format!("写配置失败: {e}")));
                }
                // 保持先备份再原子替换顺序，保存成功后只裁剪纯数字时间戳备份。
                prune_numeric_backups(&self.cfg_path, 20);

                let names = self.resolve_config_names(&cfg, true);
                // 落盘后立刻热重载并同步宿主运行时副作用，不用等下一轮 poll（主循环随后会 watcher.ack()）。
                let (changes, bot_targets, want_resident) =
                    self.reload_config_with_meta().map_err(|e| {
                        ErrorInfo::new("internal", format!("配置已写入但重载失败: {e}"))
                    })?;
                let _ = self.apply_config_runtime_effects(bot_targets, want_resident);
                Ok(json!({
                    "ok": true,
                    "saved": true,
                    "valid": true,
                    "syntax_valid": true,
                    "bot_valid": bot_valid,
                    "bot_problems": bot_problems,
                    "rev": new_rev,
                    "changes": changes,
                    "names": names,
                }))
            }
            // ★ 校验失败**不是**协议错误，所以返回 ok:true + valid:false。
            //
            // # 为什么不返回 Err
            //
            // 从协议角度看「我提交的配置有语法/语义问题」是一次**成功的校验**，
            // 结论是「不合法」。用 Err 表达会有两个实际后果：
            //
            // 1. GUI 的通用错误分支只拿到一句 message，拿不到 problems 数组，
            //    没法逐条显示「第 2 条：allow 不能为空」——只能显示一整段文字。
            // 2. MCP 那边会把「用户配置写错了」当成工具调用失败，
            //    AI 会以为是自己调用方式不对而去重试。
            //
            // config_get 早就是这个形状（ok:true + valid:false + problems[]），
            // 两个 op 保持一致，客户端只需要一套解析逻辑。
            Err(e) => Ok(json!({
                "ok": true,
                "saved": false,
                "valid": false,
                "syntax_valid": false,
                "bot_valid": false,
                "bot_problems": [],
                "problems": split_problems(&e),
                "path": self.cfg_path.display().to_string(),
            })),
        }
    }

    // ───────────── watch ─────────────

    /// 更新监控状态记录。
    ///
    /// # 实际启动在 main.rs 里
    ///
    /// 因为监视线程需要拿到事件广播通道，而那些在 main 里。
    /// 这里只记录「用户想要监控什么」，真正的线程管理由 main 做。
    /// 带 `subscriber` 与发起连接 `client_id` 的 `watch_set` 实现。
    ///
    /// 省略/空串 `subscriber` 只改 `"legacy"` 订阅；`running=false` 只撤指定订阅；
    /// 所有变更只通过 `WatchHub` 并集驱动底层监控，绝不覆盖其它订阅方的目标。
    pub fn watch_set_for(
        &mut self,
        running: bool,
        targets: Vec<String>,
        subscriber: Option<&str>,
        client_id: Option<u64>,
    ) -> Result<Value, WxError> {
        let sub_raw = subscriber.unwrap_or("");
        if wxlink_engine::watch_hub::WatchHub::normalize_id(sub_raw)
            == wxlink_engine::watch_hub::BOT_SUBSCRIBER
        {
            return Err(WxError::Other(
                "subscriber \"bot\" 为自动回复内部保留，外部不能设置".into(),
            ));
        }
        let prev_hub = self.watch_hub.clone();
        self.watch_hub
            .set_subscriber(sub_raw, running, targets, client_id)
            .map_err(WxError::Other)?;
        if let Err(e) = self.sync_watch_from_hub() {
            self.watch_hub = prev_hub;
            self.rebuild_route_cache();
            return Err(e);
        }
        Ok(json!({
            "ok": true,
            "running": self.watch.truly_running(),
            "targets": self.watch.targets,
        }))
    }

    /// 启停监控的**唯一实现**（`watch_set_for` 和 bot 订阅同步共用）。
    ///
    /// # 为什么抽出来
    ///
    /// 原来只有 watch_set 会更新 self.watch，而 main 的热重载分支
    /// 直接调 restart_watch() 绕过了 Engine —— 于是出现：
    ///
    /// ```text
    /// watch_status -> {"running": true, "targets": []}   ← 两个字段互相矛盾
    /// ```
    ///
    /// 真实状态是「线程在跑，但 Engine 不知道它在盯谁」。
    /// 这个矛盾有两个实际后果：
    ///
    /// 1. GUI/MCP 读 watch_status 判断「监控是否在跑」，读到的是错的
    /// 2. 热重载比较 watch.targets != targets 时永远为真，
    ///    **每次存配置都重建监视线程**（有空窗期，会漏消息）
    ///
    /// 所以状态更新必须只有一处 —— 谁启停了线程，谁就在这里记账。
    fn apply_watch(&mut self, running: bool, targets: Vec<String>) -> Result<(), WxError> {
        let effective = if running { targets } else { Vec::new() };

        // 真的去启停监视线程。
        //
        // # 为什么不能只改状态
        //
        // 第一版就是这样：只更新 self.watch，然后返回 running:true。
        // 客户端以为监控启动了，实际根本没线程在跑 ——
        // **界面显示得完全正常，但一条消息都收不到**。
        // 这种「报告成功但什么都没做」是最难查的 bug。
        //
        // 现在把意图发给 main，由它真正 spawn/stop 线程。
        match &self.watch_cmd {
            Some(tx) => {
                tx.send(WatchCmd::Restart(effective.clone()))
                    .map_err(|_| WxError::Other("监控管理器已退出，无法启停监控".into()))?;
            }
            None => {
                // 没有命令通道 = 这是个不接 main 的 Engine（单元测试里常见）。
                // 那种情况下只记状态是对的，但不能静默 —— 记一条日志。
                tracing::debug!("Engine 没接监控通道，只更新状态不启停线程");
            }
        }

        self.watch.running = running;
        self.watch.targets = effective;
        Ok(())
    }

    /// 把 `WatchHub` 的目标并集同步到底层监控：只在并集变化（或目标非空但运行意图已关）时
    /// 才发 `WatchCmd::Restart`，并集没变绝不重启监视线程。
    fn sync_watch_from_hub(&mut self) -> Result<(), WxError> {
        self.rebuild_route_cache();
        let union = self.watch_hub.union_targets();
        let want_running = !union.is_empty();
        let need_restart = union != self.watch.targets || (want_running && !self.watch.running);
        if !need_restart {
            return Ok(());
        }
        self.apply_watch(want_running, union)
    }

    /// 仅在订阅目标集合变化时重算路由映射（table -> conversation_id、群表集合、bot 允许表集合）。
    fn rebuild_route_cache(&mut self) {
        let mut table_conversations = std::collections::HashMap::new();
        let mut group_tables = std::collections::HashSet::new();
        let mut bot_tables = std::collections::HashSet::new();
        let mut bot_unresolved = Vec::new();

        let cached_snap = lock_cache(&self.cache).get().cloned();
        if let Some(snap) = cached_snap {
            for s in &snap.sessions {
                if !s.username.is_empty() {
                    table_conversations
                        .entry(s.table.clone())
                        .or_insert_with(|| s.username.clone());
                }
                if s.is_group {
                    group_tables.insert(s.table.clone());
                }
            }
        }

        let bot_targets = self.watch_hub.bot_targets();
        for (_id, targets) in self.watch_hub.subscriptions() {
            for raw in targets {
                let is_bot_target = bot_targets.contains(&raw);
                if raw.starts_with("Msg_") {
                    // 表名目标直接映射表名；conversation_id 若会话缓存里已知则已有映射，否则给 null。
                    if is_bot_target {
                        bot_tables.insert(raw);
                    }
                    continue;
                }
                // 已是标准 wxid/群 id 时直接命中（WHERE username=raw 即使查到也只会返回同一 username），
                // 省去一次 contact.db SQL 查询，也避免单测里不必要地打开真实联系人快照。
                let resolved_username = if wxlink_message::is_wechat_username(&raw) {
                    Some(raw.clone())
                } else {
                    self.svc
                        .resolve(&raw)
                        .ok()
                        .map(|c| c.username)
                        .filter(|u| !u.is_empty())
                };

                match resolved_username {
                    Some(username) => {
                        let table = wxlink_core::session::table_of(&username);
                        if username.ends_with("@chatroom") {
                            group_tables.insert(table.clone());
                        }
                        table_conversations.insert(table.clone(), username);
                        if is_bot_target {
                            bot_tables.insert(table);
                        }
                    }
                    None => {
                        if is_bot_target {
                            bot_unresolved.push(raw);
                        }
                    }
                }
            }
        }
        bot_unresolved.sort();
        bot_unresolved.dedup();
        self.table_conversations = table_conversations;
        self.group_tables = group_tables;
        self.bot_tables = bot_tables;
        self.bot_unresolved = bot_unresolved;
    }

    /// 按当前活跃连接集合清理具名订阅（只检查订阅**当前**记录的 `owner_client`）。
    pub fn prune_disconnected_watch_clients(&mut self, active_client_ids: &[u64]) {
        if self.watch_hub.prune_disconnected_clients(active_client_ids) {
            if let Err(e) = self.sync_watch_from_hub() {
                tracing::warn!("客户端断开后同步监控订阅失败: {e}");
            }
        }
    }

    /// 自动重建连续失败放弃时只关掉重建意图，不清空 WatchHub 订阅表。
    pub fn give_up_watch_revive(&mut self) {
        self.watch.running = false;
        self.watch.alive = None;
    }

    /// 记下「监控实际在盯哪些会话」，**不重启线程**（兼容旧测试记账接口）。
    #[cfg(test)]
    pub fn note_watch_restarted(&mut self, targets: Vec<String>) {
        self.watch.running = !targets.is_empty();
        self.watch.targets = targets;
    }

    /// 交接监视线程的**存活标志**（由 `main.rs` 在建/重启线程时调用）。
    ///
    /// # 为什么必须交接
    ///
    /// `WatchState::running` 是「意图」，不是「事实」。线程崩了以后
    /// 没有任何人会来改它 —— 2026-11-12 就是这样空跑了 7 小时。
    ///
    /// 把线程自己的原子标志交给 Engine，`watch_status` 就能报真话。
    ///
    /// 传 `None` 表示「当前没有线程」（比如 stop 之后），
    /// 这时 `truly_running` 会因 `running == false` 直接返回 false。
    pub fn set_watch_alive_flag(&mut self, flag: Option<Arc<std::sync::atomic::AtomicBool>>) {
        self.watch.alive = flag;
    }

    /// 监控状态。
    /// 监视线程是否需要重建。
    ///
    /// # 判据
    ///
    /// `running`（用户意图）为 true，但线程已经不活了。
    ///
    /// # 为什么不让 Engine 自己重建
    ///
    /// 线程归 `main.rs` 管（见 `WatchCmd::Restart` 的注释）——
    /// Engine 只能发命令。这里只负责**判断**，重建由主循环做，
    /// 判据和动作分开放，是因为主循环还要管退避和放弃策略。
    pub fn watch_should_restart(&self) -> bool {
        self.watch.running && !self.watch.truly_running()
    }

    /// 当前「应该」盯哪些会话（供重建时使用）。
    pub fn watch_targets(&self) -> Vec<String> {
        self.watch.targets.clone()
    }

    /// 监控状态。
    pub fn watch_status(&self) -> Value {
        // 报「真的活着」而不是「我以为活着」；targets 始终是 WatchHub 所有订阅的并集。
        let subs: Vec<Value> = self
            .watch_hub
            .subscriptions()
            .into_iter()
            .map(|(id, targets)| json!({ "id": id, "targets": targets }))
            .collect();
        json!({
            "ok": true,
            "running": self.watch.truly_running(),
            "targets": self.watch.targets,
            "seen": self.watch.seen,
            "subscriptions": subs,
        })
    }

    // ───────────── tables / backup ─────────────

    /// 列库里的表。
    pub fn tables(&self, db: &str) -> Result<Value, WxError> {
        tables_with_service(&self.svc, db)
    }

    /// 导出聊天记录或明文库（兼容旧版 SQLite + 支持多格式/过滤/媒体扩展参数）。
    pub fn backup(
        &self,
        target: Option<String>,
        db: Option<String>,
        table: Option<String>,
        out_path: &str,
        extras: BackupExtras,
    ) -> Result<Value, WxError> {
        backup_with_service(&self.svc, target, db, table, out_path, extras)
    }

    /// 启动后台批量/多格式导出任务（非阻塞，通过 `event::EXPORT` 与 `export_status` 跟踪进度）。
    pub fn export_start(&mut self, opts: ExportOptions) -> Result<Value, WxError> {
        if opts.from_db.is_none() && opts.targets.is_empty() {
            return Err(WxError::Other(
                "必须提供 targets（至少一个会话）或 from_db（离线导出源）".into(),
            ));
        }
        let job_id = {
            let mut st = self
                .export_job
                .lock()
                .map_err(|_| WxError::Other("export_job 锁异常".into()))?;
            if st.running {
                return Err(WxError::Other(
                    "已有导出任务正在运行，请等待完成或先取消".into(),
                ));
            }
            st.running = true;
            st.job_id += 1;
            st.stage = "starting".into();
            st.target = opts
                .targets
                .first()
                .cloned()
                .or_else(|| opts.from_db.as_ref().map(|p| p.display().to_string()))
                .unwrap_or_default();
            st.target_index = 0;
            st.target_total = opts.targets.len().max(1);
            st.rows_done = 0;
            st.rows_total = 0;
            st.message = "正在启动导出任务...".into();
            st.canceled = false;
            st.last_report = None;
            st.last_error = None;
            push_export_event(&self.clients, &st);
            st.job_id
        };

        self.export_cancel.store(false, Ordering::Relaxed);
        let svc_cfg = self.svc.config.clone();
        let clients = self.clients.clone();
        let state_arc = self.export_job.clone();
        let cancel_arc = self.export_cancel.clone();

        if let Some(prev) = self.export_handle.take() {
            let _ = prev.join();
        }
        let spawn_res = std::thread::Builder::new()
            .name("wxlink-export".into())
            .spawn(move || {
                // RAII 兜底：即使导出线程异常 unwind 也保证释放 st.running，防后续所有导出永久报“已有导出任务在运行”。
                struct RunningGuard {
                    state: Arc<Mutex<ExportJobState>>,
                    clients: Arc<Mutex<Vec<ClientHandle>>>,
                    armed: bool,
                }
                impl Drop for RunningGuard {
                    fn drop(&mut self) {
                        if !self.armed {
                            return;
                        }
                        let snap = {
                            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.running = false;
                            st.stage = "error".into();
                            st.message = "导出线程异常中止".into();
                            st.last_error = Some("导出线程异常中止".into());
                            st.clone()
                        };
                        push_export_event(&self.clients, &snap);
                    }
                }
                let mut guard = RunningGuard {
                    state: state_arc.clone(),
                    clients: clients.clone(),
                    armed: true,
                };
                let svc = Service::new(svc_cfg);
                let mut last_emit = Instant::now();
                let mut last_stage = String::new();
                let res = export_with_service(&svc, &opts, Some(&cancel_arc), |prog| {
                    let stage_changed = prog.stage != last_stage;
                    last_stage = prog.stage.clone();
                    let snapshot = {
                        let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                        st.stage = prog.stage;
                        st.target = prog.target;
                        st.target_index = prog.target_index;
                        st.target_total = prog.target_total;
                        st.rows_done = prog.rows_done;
                        st.rows_total = prog.rows_total;
                        st.message = prog.message;
                        st.clone()
                    };
                    if stage_changed || last_emit.elapsed().as_millis() >= 250 {
                        last_emit = Instant::now();
                        push_export_event(&clients, &snapshot);
                    }
                });

                let final_snap = {
                    let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                    st.running = false;
                    match res {
                        Ok(rep) => {
                            st.canceled = rep.canceled;
                            st.stage = if rep.canceled { "canceled" } else { "done" }.into();
                            st.rows_done = rep.total_rows;
                            st.rows_total = rep.total_rows;
                            st.message = if rep.canceled {
                                "导出已取消".into()
                            } else {
                                format!(
                                    "导出完成：{} 个会话，共 {} 条（耗时 {:.1}s）",
                                    rep.targets.len(),
                                    rep.total_rows,
                                    rep.seconds
                                )
                            };
                            st.last_report = Some(rep);
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            st.stage = "error".into();
                            st.message = format!("导出失败：{msg}");
                            st.last_error = Some(msg);
                        }
                    }
                    st.clone()
                };
                guard.armed = false;
                push_export_event(&clients, &final_snap);
            });
        let handle = match spawn_res {
            Ok(h) => h,
            Err(e) => {
                let msg = format!("启动导出线程失败: {e}");
                let snap = {
                    let mut st = self.export_job.lock().unwrap_or_else(|p| p.into_inner());
                    st.running = false;
                    st.stage = "error".into();
                    st.message = msg.clone();
                    st.last_error = Some(msg.clone());
                    st.clone()
                };
                push_export_event(&self.clients, &snap);
                return Err(WxError::Other(msg));
            }
        };
        self.export_handle = Some(handle);

        Ok(json!({
            "ok": true,
            "running": true,
            "job_id": job_id,
        }))
    }

    /// 查询后台导出任务状态。
    pub fn export_status(&self) -> Value {
        self.export_job
            .lock()
            .map(|g| g.to_json())
            .unwrap_or_else(|_| json!({ "running": false }))
    }

    /// 请求取消当前后台导出任务。
    pub fn export_cancel(&mut self) -> Value {
        self.export_cancel.store(true, Ordering::Relaxed);
        let running = self
            .export_job
            .lock()
            .map(|mut g| {
                if g.running {
                    g.canceled = true;
                    g.message = "正在取消导出...".into();
                }
                g.running
            })
            .unwrap_or(false);
        json!({
            "ok": true,
            "canceling": running,
        })
    }
}

/// 把 `BotConfig` 返回的整段错误文本拆成逐条问题。
///
/// # 为什么要拆
///
/// `BotConfig::parse` 失败时给的是这样一段人类可读文本：
///
/// ```text
/// 配置有问题：
///   1. targets 不能为空（至少要盯一个会话）
///   2. allow 不能为空 —— 发送白名单是硬性要求
/// ```
///
/// GUI 要照着一条一条改，MCP 那边的 AI 也要能逐条处理。
/// 靠客户端切字符串太脆（文案一改就全乱），所以在 engine 侧拆好再发出去。
///
/// # 边界情况
///
/// - 结构检查产生的错误（标题「配置结构有问题：」下面跟项目符号）用
///   U+2022 而不是数字序号，这里两种都认。
/// - 拆不出任何条目时，返回整段文本作为唯一一条 —— 保证 `problems` 永不为空，
///   客户端不需要处理「失败但没原因」这种情况。
fn split_problems(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // 「1. xxx」这种
        let stripped = t.strip_prefix("• ").map(str::to_string).or_else(|| {
            let (num, rest) = t.split_once(". ")?;
            num.chars()
                .all(|c| c.is_ascii_digit())
                .then(|| rest.to_string())
        });
        match stripped {
            Some(s) if !s.is_empty() => out.push(s),
            // 不是条目行：跳过「配置有问题：」这类标题
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(text.trim().to_string());
    }
    out
}

/// 配置文本的内容版本串（FNV-1a 64 位，16 位小写 hex）。
///
/// 零依赖、同字节输入必得同串，只用于 GUI 多窗口保存时的乐观并发标识（CAS），
/// 不是密码学哈希，不能用于防篡改或安全校验。
fn config_rev(text: &str) -> String {
    // FNV-1a 64 offset basis = 0xcbf29ce484222325，prime = 0x100000001b3。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1_099_511_628_211u64);
    }
    format!("{hash:016x}")
}

/// 广播器：给监视线程用的轻量句柄。
///
/// # 为什么要单独一个类型
///
/// 监视线程不属于 Engine（Engine 在 main 里被 &mut 借用），
/// 但它需要发事件。用 Arc<Mutex<Vec<ClientHandle>>> 的克隆即可，
/// 不用把整个 Engine 包进 Mutex —— 那会让每次请求都互相阻塞。
#[cfg(test)]
impl Engine {
    pub(crate) fn set_model_hook(&self, hook: Option<Arc<dyn ModelExecutor>>) {
        *self.model_hook.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    pub(crate) fn set_test_send_hook(&mut self, hook: Option<TestSendHookFn>) {
        self.test_send_hook = hook;
    }

    pub(crate) fn set_test_history(&self, conv: &str, rows: Vec<wxlink_message::MessageRow>) {
        let mut g = self.test_history.write().unwrap_or_else(|e| e.into_inner());
        g.errors.remove(conv);
        g.rows.insert(conv.to_string(), rows);
    }

    pub(crate) fn set_test_history_error(&self, conv: &str, err: &str) {
        let mut g = self.test_history.write().unwrap_or_else(|e| e.into_inner());
        g.errors.insert(conv.to_string(), err.to_string());
    }

    pub(crate) fn set_test_history_title(&self, conv: &str, title: &str) {
        self.test_history
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .titles
            .insert(conv.to_string(), title.to_string());
    }

    pub(crate) fn set_test_image_url(&self, local_id: &str, url: &str) {
        self.test_history
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .images
            .insert(local_id.to_string(), url.to_string());
    }
}

fn norm_cmp_path(p: &std::path::Path) -> String {
    let path = std::fs::canonicalize(p)
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf());
    let s = path.to_string_lossy().replace('/', "\\");
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_lowercase()
}

fn join_thread_bounded(handle: std::thread::JoinHandle<()>, budget: Duration) -> bool {
    let start = Instant::now();
    while !handle.is_finished() {
        if start.elapsed() >= budget {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    handle.join().is_ok()
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown_cleanup();
        self.bot_lease = None;
        #[cfg(test)]
        {
            let _ = std::fs::remove_dir_all(&self.test_store_dir);
        }
    }
}

#[derive(Clone)]
pub struct Broadcaster {
    clients: Arc<Mutex<Vec<ClientHandle>>>,
}

impl Broadcaster {
    pub fn new(clients: Arc<Mutex<Vec<ClientHandle>>>) -> Self {
        Self { clients }
    }

    /// 广播：单次序列化为 `Arc<str>` 后向各客户端 `try_send`，慢消费/断开的连接立即摘除。
    pub fn send(&self, event: Event) {
        if let Some(payload) = serialize_event_arc(&event) {
            broadcast_serialized(&self.clients, &payload);
        }
    }

    /// 当前连接数。
    ///
    /// 只被测试用 —— 运行时不需要知道连接数。
    #[cfg(test)]
    pub fn count(&self) -> usize {
        match self.clients.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        }
    }
}

/// 连接 id 生成器。
pub fn next_client_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    include!("engine/tests.rs");
}

/// 单片至少完成 1 个库后才允许因超预算让出主线程，避免慢库导致队列永久原地打转。
fn recall_diff_budget_reached(
    elapsed: std::time::Duration,
    budget: std::time::Duration,
    processed: usize,
) -> bool {
    processed >= 1 && elapsed >= budget
}

#[cfg(test)]
mod shutdown_unit_tests {
    use super::*;

    #[test]
    fn recall_diff_budget_always_runs_first_table_then_yields() {
        let budget = std::time::Duration::from_millis(15);
        assert!(!recall_diff_budget_reached(budget * 10, budget, 0));
        assert!(recall_diff_budget_reached(
            std::time::Duration::from_millis(16),
            budget,
            1
        ));
        assert!(!recall_diff_budget_reached(
            std::time::Duration::from_millis(5),
            budget,
            2
        ));
        assert!(recall_diff_budget_reached(budget, budget, 1));
    }

    fn test_engine() -> (Engine, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-shutdown-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("bot-config.toml");
        std::fs::write(&cfg, "targets=[]\nallow=[]\nresident=false\n").unwrap();
        let e = Engine::new(cfg.clone(), Arc::new(Mutex::new(Vec::new())));
        (e, dir)
    }

    #[test]
    fn shutdown_validates_pid_and_paths_before_setting_flag_and_matches_dto() {
        let (mut e, dir) = test_engine();
        let flag = Arc::new(AtomicBool::new(false));
        e.attach_shutdown(flag.clone());

        let mut wrong_pid = serde_json::Map::new();
        wrong_pid.insert("expected_pid".into(), json!(std::process::id() as u64 + 1));
        let err = e.request_shutdown(&wrong_pid).unwrap_err();
        assert_eq!(err.code, "pid_mismatch");
        assert!(!flag.load(Ordering::SeqCst));

        let mut wrong_cfg = serde_json::Map::new();
        wrong_cfg.insert(
            "expected_config".into(),
            json!(dir.join("other.toml").to_string_lossy()),
        );
        let err = e.request_shutdown(&wrong_cfg).unwrap_err();
        assert_eq!(err.code, "paths_mismatch");
        assert!(!flag.load(Ordering::SeqCst));

        let mut wrong_root = serde_json::Map::new();
        wrong_root.insert("expected_root".into(), json!(dir.to_string_lossy()));
        let err = e.request_shutdown(&wrong_root).unwrap_err();
        assert_eq!(err.code, "paths_mismatch");
        assert!(!flag.load(Ordering::SeqCst));

        let mut ok_params = serde_json::Map::new();
        ok_params.insert("expected_pid".into(), json!(std::process::id()));
        ok_params.insert("reason".into(), json!("upgrade"));
        let v = e.request_shutdown(&ok_params).unwrap();
        assert!(flag.load(Ordering::SeqCst));
        let data: wxlink_ipc::dto::ShutdownData = serde_json::from_value(v).unwrap();
        assert!(data.ok && data.stopping);
        assert_eq!(data.reason, "upgrade");

        e.shutdown_cleanup();
        e.shutdown_cleanup();
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_thread_join_distinguishes_done_and_still_running() {
        let done = std::thread::spawn(|| {});
        assert!(join_thread_bounded(done, Duration::from_millis(50)));

        let slow = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(300)));
        let t0 = Instant::now();
        assert!(!join_thread_bounded(slow, Duration::from_millis(20)));
        assert!(t0.elapsed() < Duration::from_millis(200));
    }
}

#[cfg(test)]
mod read_mode_guard_plan_tests {
    use super::plan_resident_flag_for_mode;
    use wxlink_ipc::ErrorInfo;

    fn code(r: Result<Option<bool>, ErrorInfo>) -> String {
        r.unwrap_err().code
    }

    #[test]
    fn resident_payload_rejects_explicit_resident_off_everywhere() {
        for isolated in [false, true] {
            for wechat_running in [false, true] {
                for now in [false, true] {
                    assert_eq!(
                        code(plan_resident_flag_for_mode(
                            "resident_payload",
                            Some(false),
                            now,
                            wechat_running,
                            isolated,
                        )),
                        "resident_disabled",
                        "显式关常驻切注入读取必须拒绝且不改动文件"
                    );
                }
            }
        }
    }

    #[test]
    fn resident_payload_non_isolated_requires_wechat_and_enabled_resident() {
        assert_eq!(
            code(plan_resident_flag_for_mode(
                "resident_payload",
                Some(true),
                false,
                false,
                false
            )),
            "not_running",
            "微信未运行时即使想开常驻也必须明确 not_running，不能先写标志文件"
        );
        assert_eq!(
            code(plan_resident_flag_for_mode(
                "resident_payload",
                None,
                false,
                true,
                false
            )),
            "resident_disabled",
            "常驻未开且未要求开启时拒绝进入必报错的注入后端"
        );
        assert_eq!(
            plan_resident_flag_for_mode("resident_payload", None, true, true, false).unwrap(),
            None,
            "常驻已开且要求保持现状时返回 None 不重复写开关"
        );
        assert_eq!(
            plan_resident_flag_for_mode("resident_payload", Some(true), true, true, false).unwrap(),
            Some(true)
        );
    }

    #[test]
    fn isolated_env_allows_simulated_switch_and_snapshot_always_allowed() {
        assert_eq!(
            plan_resident_flag_for_mode("resident_payload", Some(true), false, false, true)
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            plan_resident_flag_for_mode("resident_payload", None, false, false, true).unwrap(),
            None
        );
        for resident in [None, Some(true), Some(false)] {
            assert_eq!(
                plan_resident_flag_for_mode("readonly_snapshot", resident, false, false, false)
                    .unwrap(),
                resident
            );
        }
    }
}
