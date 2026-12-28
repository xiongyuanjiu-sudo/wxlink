//! 独立 `wxlink-bot` 进程的控制管道服务端（仅在 `host` feature 下编译）。
//!
//! # 为什么独立 bot 需要自己的控制端点
//!
//! CLI（`wxlink drafts`）和 MCP 草稿工具原本只连 engine 控制管道。当用户关掉 engine、
//! 改跑独立 `wxlink-bot` 审批草稿时，bot 持有跨进程运行租约（`BotRunnerLease`），
//! engine 不在运行，审批请求必须能安全地到达独立 bot 进程。
//!
//! # 线上协议与 engine 字节级一致
//!
//! - 帧编码复用 [`wxlink_ipc::pipe::Connection`]（4 字节小端长度前缀 + UTF-8 JSON）。
//! - 请求用 `serde_json::from_str::<Request>` 解析扁平 JSON；
//! - 响应用 `serde_json::to_string(&Response)` 直接序列化后 `conn.send`（与 engine
//!   `main.rs` 的 `send_one` 完全一致，`ServerMsg::parse` 与 `call_once_labeled` 直接认）。
//! - JSON 信封解析失败时回 `id = 0` 的 `bad_params` 错误响应但**不断开连接**，
//!   与 engine `client_loop` 的处理方式一致。
//!
//! # 安全边界：只放行 5 个白名单操作
//!
//! 只支持 `Ping` / `BotStatus` / `BotDrafts` / `BotApprove` / `BotReject`。
//! `Send`、`BotSet`、`ConfigSet`、`BotMood` 等其它所有操作一律在到达
//! [`BotControlHandler`] 之前以 `bad_params` 拒绝——这条管道绝不能成为绕过
//! engine 写权限治理、任意向微信会话发消息的后门。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use wxlink_ipc::pipe::{connect_named, Connection, PipeError, PipeServer};
use wxlink_ipc::{ErrorInfo, Op, Request, Response, PROTO_VERSION};

/// worker 单次限时收一帧的超时预算。
///
/// 用 `recv_timeout` 替代旧的 `has_data()` + 15ms sleep + 阻塞 `recv()`：
/// - 空闲客户端连接不再每 15ms 空醒一次（消除每连接 66 次/秒的空轮询），只在 200ms 到期或断线时醒来；
/// - 对端只发半截帧（如 1~2 字节长度前缀）时最多 200ms 就返回查一次 `stop`，
///   不会像阻塞 `recv()` 那样永久卡死 worker 并拖死 `stop()`。
///   超时返回 `Ok(None)` 时半帧字节由连接内部缓冲保留，下轮继续拼同一帧。
const FRAME_RECV_TIMEOUT: Duration = Duration::from_millis(200);

/// 同时在跑的客户端连接 worker 数上限：防慢连接/扫描器无界堆线程耗尽进程句柄与内存。
const MAX_CLIENT_WORKERS: usize = 32;

/// 停机时等待 worker 或协调线程退出的总预算（超时 detach 句柄，绝不无限期卡停机）。
const STOP_JOIN_BUDGET: Duration = Duration::from_secs(2);

/// 连接数超限拒绝新连接时的告警节流间隔（避免连接洪水时日志刷屏反成新的卡顿源）。
const REJECT_WARN_INTERVAL: Duration = Duration::from_secs(5);

/// 协调线程等待新连接的 channel 超时。
///
/// 即使自连唤醒失败或 channel 迟迟没关闭，协调线程最迟 50ms 也会检查一次 `stop`。
const ACCEPT_POLL_MS: u64 = 50;

/// 独立 bot 控制端点错误。
///
/// 字段与 [`ErrorInfo`] 一一对应，方便 handler 不依赖 IPC 序列化细节也能返回
/// 带重试时间提示的结构化错误（如限流、审批冲突）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotControlError {
    /// 机器可读错误码（`bad_params` / `internal` / `rate_limited` 等）。
    pub code: String,
    /// 面向用户的中文错误原因。
    pub message: String,
    /// 建议多少毫秒后重试；`None` 表示不附带重试提示（对应 `ErrorInfo` 省略该字段）。
    pub retry_after_ms: Option<u64>,
}

impl BotControlError {
    /// 用指定错误码和中文原因构造错误（默认不带 `retry_after_ms`）。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retry_after_ms: None,
        }
    }

    /// 参数错误：`code = "bad_params"`，与 engine `dispatch.rs` 的参数错误码一致。
    pub fn bad_params(message: impl Into<String>) -> Self {
        Self::new("bad_params", message)
    }

    /// 内部/业务失败：`code = "internal"`。
    ///
    /// # 为什么草稿不存在也是 `internal`
    ///
    /// engine `dispatch.rs` 的 `map_error` 对 `WxError::Other` 走兜底分支
    /// `other => ErrorInfo::new("internal", other.to_string())`，而 engine 的
    /// `bot_approve` / `bot_reject` 草稿不存在时正是返回 `WxError::Other`。
    /// 这里对齐 `"internal"`，CLI / MCP 在 engine 与独立 bot 之间切换时无需分叉错误处理。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }

    /// 附上建议重试等待毫秒数（透传到 `ErrorInfo.retry_after_ms`）。
    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }
}

impl std::fmt::Display for BotControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after_ms {
            Some(ms) => write!(f, "{}: {}（{ms}ms 后可重试）", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for BotControlError {}

impl From<BotControlError> for ErrorInfo {
    fn from(e: BotControlError) -> Self {
        // 直接填结构体而不是只用 ErrorInfo::new，否则 retry_after_ms 会被丢成 None。
        Self {
            code: e.code,
            message: e.message,
            retry_after_ms: e.retry_after_ms,
        }
    }
}

/// 独立 bot 控制请求的业务处理端口。
///
/// 把管道协议层与具体的 `BotSupervisor` / `BotRuntime` / `DraftStore` 解耦：
/// 服务端只负责帧收发、版本校验、操作白名单与参数形状检查，具体怎么读状态、
/// 怎么审批发送由宿主实现本 trait 注入。
///
/// # 线程安全约定
///
/// 每个客户端连接在独立的 `wxlink-bot-ctl-conn` 线程上处理，多个客户端可能
/// **并发**调用同一实例的方法。实现方必须用 `Mutex` 或命令 channel 串行化对
/// 草稿队列和发送通道的访问（尤其 `approve` 的「认领 → 发送 → 出队」整体不能交错，
/// 否则两个并发批准可能重复发送同一条草稿）。
pub trait BotControlHandler: Send + Sync {
    /// 健康检查（默认返回 `{"ok": true}`，不碰微信、不需要注入）。
    fn ping(&self) -> Result<Value, BotControlError> {
        Ok(serde_json::json!({ "ok": true }))
    }

    /// 自动回复运行状态，返回 JSON 直接作为 `Response.data`。
    fn status(&self) -> Result<Value, BotControlError>;

    /// 待审批草稿列表，返回 JSON 直接作为 `Response.data`。
    fn drafts(&self) -> Result<Value, BotControlError>;

    /// 批准并发送草稿。
    ///
    /// `edited_text` 为 `Some` 时是已经 trim 且保证非空白的替换文本；为 `None` 时发送草稿原文。
    /// 宿主仍需走与 engine 相同的发送护栏（实时白名单、版本护栏、限流），并且只在发送
    /// 确认成功后出队；发送失败返回 `Err` 保留草稿供重试或拒绝。
    fn approve(&self, draft_id: u64, edited_text: Option<String>)
        -> Result<Value, BotControlError>;

    /// 丢弃草稿（不发送微信消息）。
    fn reject(&self, draft_id: u64) -> Result<Value, BotControlError>;
}

/// 纯逻辑请求分派：版本检查 → 操作解析 → 严格白名单 → 参数校验 → 调 handler。
///
/// 不碰管道和线程，便于直接单测，也供连接 worker 处理每条解析成功的请求。
/// 与 engine `dispatch` 一样**始终返回 `Response`（绝不因业务错误返回 Err 断连）**。
pub fn handle_request(handler: &dyn BotControlHandler, req: &Request) -> Response {
    let id = req.id;

    // 版本校验放最前：版本不一致时参数含义可能已变，继续解释参数更危险。
    // 文案与 engine dispatch.rs 保持一致。
    if req.v != PROTO_VERSION {
        return Response::err(
            id,
            ErrorInfo::new(
                "proto_mismatch",
                format!(
                    "协议版本不一致（你 {}.{}，我 {}.{}）。请更新到同一版本的程序。",
                    req.v, 0, PROTO_VERSION, 0
                ),
            ),
        );
    }

    let Some(op) = Op::parse(&req.op) else {
        return Response::err(
            id,
            ErrorInfo::new("bad_params", format!("未知操作: {}", req.op)),
        );
    };

    let result: Result<Value, BotControlError> = match op {
        Op::Ping => handler.ping(),
        Op::BotStatus => handler.status(),
        Op::BotDrafts => handler.drafts(),
        Op::BotApprove => match approve_params(&req.params) {
            Ok((draft_id, edited_text)) => handler.approve(draft_id, edited_text),
            Err(e) => Err(e),
        },
        Op::BotReject => match draft_id_param(&req.params) {
            Ok(draft_id) => handler.reject(draft_id),
            Err(e) => Err(e),
        },
        // 安全红线：白名单外的已知操作（Send / BotSet / ConfigSet / BotMood 等）
        // 在这里直接短路，绝不调用 handler。
        _ => {
            return Response::err(
                id,
                ErrorInfo::new(
                    "bad_params",
                    format!("独立 wxlink-bot 控制端点不支持操作 {}", op.as_str()),
                ),
            );
        }
    };

    match result {
        Ok(data) => Response::ok(id, data),
        Err(e) => Response::err(id, e.into()),
    }
}

/// 从 `req.params` 提取 `draft_id`。
///
/// 与 engine `dispatch::get_u64` 完全对齐：只接受 `as_u64()` 的 JSON 非负整数，
/// 拒绝字符串 `"7"`、负数、浮点数、布尔；也不在这里额外拒 `0`（engine `get_u64` 不拒 0），
/// `0` 交给 handler 按「草稿不存在」处理。
fn draft_id_param(p: &Map<String, Value>) -> Result<u64, BotControlError> {
    p.get("draft_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| BotControlError::bad_params("参数 draft_id 缺失或不是非负整数"))
}

/// 提取 `BotApprove` 的 `(draft_id, edited_text)`。
///
/// `edited_text` 缺失或为 `null` 视为不改字（`None`）；为字符串时必须 trim 后非空；
/// 其它 JSON 类型一律 `bad_params`。任何校验失败都在调 handler 之前返回，
/// 保证空白文本绝不可能进入发送流程。
fn approve_params(p: &Map<String, Value>) -> Result<(u64, Option<String>), BotControlError> {
    let draft_id = draft_id_param(p)?;
    let edited_text = match p.get("edited_text") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Err(BotControlError::bad_params(
                    "edited_text 不能为空字符串；不改字请省略该参数",
                ));
            }
            Some(t.to_string())
        }
        Some(_) => return Err(BotControlError::bad_params("edited_text 必须是字符串")),
    };
    Ok((draft_id, edited_text))
}

/// 处理一条原始文本帧，产出要发回的 `Response`。
///
/// JSON 解析失败时与 engine `client_loop` 一致：回 `id = 0` 的 `bad_params`
/// 且不断开连接（信封已损坏时无法可靠得知请求 `id`；`ServerMsg::parse` 看到没有
/// `event` 字段仍会按 `Response` 解析它）。
fn handle_raw_line(handler: &dyn BotControlHandler, raw_text: &str) -> Response {
    match serde_json::from_str::<Request>(raw_text) {
        Ok(req) => handle_request(handler, &req),
        Err(e) => Response::err(
            0,
            ErrorInfo::new("bad_params", format!("请求格式错误: {e}")),
        ),
    }
}

/// 独立 bot 控制命名管道服务端。
///
/// 内部结构分三层，正常负载下 `stop()` 毫秒级退出，异常慢连接下也有硬时间上限：
///
/// 1. `wxlink_ipc::pipe` 的 `pipe-accept` 线程阻塞在 `ConnectNamedPipe`，
///    通过 channel 把连接送出来（它的 `stop` 与本结构共享同一个 `Arc<AtomicBool>`）；
/// 2. 本结构持有的**协调线程**（`wxlink-bot-ctl-accept`）从 channel 收连接，
///    上限 `MAX_CLIENT_WORKERS` 个 `wxlink-bot-ctl-conn` worker 并发处理，并跟踪 worker 句柄；
/// 3. 每个 **worker** 用 `recv_timeout(200ms)` 限时收帧，空闲低唤醒、残帧到点查 `stop`。
///
/// 停止顺序：置 `stop = true` → 自连一次叫醒 `ConnectNamedPipe` → 有界等待协调线程；
/// 协调线程退出前对全部 worker 共享一份总预算做有界 join。对端停读导致 `send` 卡住、
/// 或 handler 内审批仍在等主循环回包时，超时直接 detach 句柄，绝不把停机永久卡死。
pub struct BotControlServer {
    pipe_name: String,
    stop: Arc<AtomicBool>,
    coordinator: Option<JoinHandle<()>>,
}

impl BotControlServer {
    /// 在指定完整管道名（形如 `\\.\pipe\...`）上启动控制服务端。
    ///
    /// 宿主生产环境用 [`Self::start_default`]；测试或自定义隔离环境传自己的管道名。
    pub fn start_on_pipe(
        pipe_name: &str,
        handler: Arc<dyn BotControlHandler>,
    ) -> Result<Self, String> {
        if pipe_name.trim().is_empty() {
            return Err("独立 bot 控制管道名不能为空".to_string());
        }

        let srv = PipeServer::bind_named(pipe_name)
            .map_err(|e| format!("创建独立 bot 控制管道失败: {e}"))?;
        // 必须与 accept_loop 内部线程共享同一个 stop Arc：stop_handle() 克隆出来的正是它。
        let stop = srv.stop_handle();
        let conn_rx = srv.accept_loop();
        // accept_loop 内部线程已把 name 和 stop 克隆进自建的 PipeServer（pipe.rs:607-617），
        // 外层 srv 本体不持有管道句柄，这里 drop 掉不影响后台 accept。
        drop(srv);

        // connect_named 现在对「管道不存在(code 2)」立即返回 NotRunning 不再内部重试，
        // 而首个内核实例由后台 accept_loop 线程首次 accept 时才 CreateNamedPipeW。
        // 返回前用不占连接的 probe 等首个实例就绪，消除调用方紧接着连接撞上启动窗口的竞态。
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !wxlink_ipc::pipe::probe_existing_named(pipe_name) {
            if std::time::Instant::now() >= ready_deadline {
                stop.store(true, Ordering::SeqCst);
                let _ = connect_named(pipe_name, 50);
                return Err(format!("独立 bot 控制管道未能在 5 秒内就绪: {pipe_name}"));
            }
            thread::sleep(Duration::from_millis(2));
        }

        let coordinator_stop = Arc::clone(&stop);
        let coordinator = thread::Builder::new()
            .name("wxlink-bot-ctl-accept".to_string())
            .spawn(move || run_coordinator(conn_rx, handler, coordinator_stop))
            .map_err(|e| {
                // 极端情况下协调线程没起来：也要置 stop 并自连一次，把已经拉起的
                // pipe-accept 线程从阻塞 accept 中叫醒退出，不留下孤儿监听线程。
                stop.store(true, Ordering::SeqCst);
                let _ = connect_named(pipe_name, 200);
                format!("启动独立 bot 控制协调线程失败: {e}")
            })?;

        Ok(Self {
            pipe_name: pipe_name.to_string(),
            stop,
            coordinator: Some(coordinator),
        })
    }

    /// 在默认独立 bot 控制管道（[`wxlink_ipc::pipe::bot_pipe_name`]）上启动服务端。
    ///
    /// # 调用前提（必须遵守）
    ///
    /// 调用方**必须先持有跨进程自动回复运行租约**（`BotRunnerLease::try_acquire_default`），
    /// 确认 engine 未在运行 / 未持有 bot 租约后再调本函数。否则两个进程会同时处理
    /// 自动回复或抢审批队列，造成重复发送。
    pub fn start_default(handler: Arc<dyn BotControlHandler>) -> Result<Self, String> {
        Self::start_on_pipe(&wxlink_ipc::pipe::bot_pipe_name(), handler)
    }

    /// 停止服务端并在有界预算内等待内部线程退出（幂等，可重复调用）。
    ///
    /// 协调线程退出前自己也会对 worker 做一次共享总预算的有界 join；这里再对协调线程本身
    /// 设一份独立硬上限，保证即使协调线程被意外拖住，`stop()` 也最多阻塞约 2 秒。
    pub fn stop(&mut self) {
        if self.coordinator.is_none() {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);

        // accept() 里的 ConnectNamedPipe 是同步阻塞且没有超时参数（注释里说的
        // 「100ms 轮询」与实现不符），必须主动自连一次把它叫醒。
        // accept() 醒来后检查 stop==true 会自己 CloseHandle 并返回 Interrupted，
        // pipe-accept 循环看到 stop 随即退出并 drop channel 发送端；
        // 即使这次自连没赶上（accept 正处于间隙），协调线程也有 50ms recv_timeout 兜底。
        let _ = connect_named(&self.pipe_name, 200);

        if let Some(handle) = self.coordinator.take() {
            // 先 take 再等待：无论正常 join 还是超时 detach，self.coordinator 都已是 None，
            // 后续重复 stop 与 Drop 里的再次 stop 立即返回，幂等安全。
            join_bounded(vec![handle], STOP_JOIN_BUDGET);
        }
    }
}

impl Drop for BotControlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// worker 存活计数 RAII 守卫：worker 线程退出或 spawn 失败闭包被丢弃时恰好减回一次计数。
struct ActiveWorkerGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 协调线程主循环：收连接、按上限派生 worker、回收已完成 worker、停止时共享预算有界 join worker。
fn run_coordinator(
    conn_rx: mpsc::Receiver<Result<Connection, PipeError>>,
    handler: Arc<dyn BotControlHandler>,
    stop: Arc<AtomicBool>,
) {
    let mut client_handles: Vec<JoinHandle<()>> = Vec::new();
    let active_workers = Arc::new(AtomicUsize::new(0));
    let mut last_reject_warn: Option<Instant> = None;

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }

        // 顺手回收已结束的 worker 句柄：长跑服务如果连接很多，不清理 JoinHandle 会一直涨。
        // 连接计数不在这里减，而由 worker 闭包里的 ActiveWorkerGuard Drop 统一减：
        // 这样即使 worker 结束与句柄回收不在同一时刻，也绝不会出现重复扣减导致计数下溢。
        let mut i = 0;
        while i < client_handles.len() {
            if client_handles[i].is_finished() {
                let h = client_handles.swap_remove(i);
                let _ = h.join();
            } else {
                i += 1;
            }
        }

        match conn_rx.recv_timeout(Duration::from_millis(ACCEPT_POLL_MS)) {
            Ok(Ok(conn)) => {
                if stop.load(Ordering::SeqCst) {
                    drop(conn);
                    break;
                }
                if active_workers.load(Ordering::SeqCst) >= MAX_CLIENT_WORKERS {
                    // 达到并发上限直接关闭新连接句柄，不排队也不起新线程；告警按时间窗节流。
                    drop(conn);
                    if last_reject_warn.is_none_or(|t| t.elapsed() >= REJECT_WARN_INTERVAL) {
                        tracing::warn!(
                            max = MAX_CLIENT_WORKERS,
                            "独立 bot 控制端连接数已达上限，暂时拒绝新连接"
                        );
                        last_reject_warn = Some(Instant::now());
                    }
                    continue;
                }
                active_workers.fetch_add(1, Ordering::SeqCst);
                let guard = ActiveWorkerGuard {
                    active: Arc::clone(&active_workers),
                };
                let conn_handler = Arc::clone(&handler);
                let conn_stop = Arc::clone(&stop);
                match thread::Builder::new()
                    .name("wxlink-bot-ctl-conn".to_string())
                    .spawn(move || {
                        // guard 随闭包移动：线程正常结束（含 unwind）时 Drop 减一次；
                        // 若 spawn 返回 Err，std 会丢弃未运行的闭包，guard 同样在 Err 路径 Drop 减回，
                        // 因此 Err 分支绝不能再手动减计数。
                        let _guard = guard;
                        connection_worker(conn, conn_handler, conn_stop);
                    }) {
                    Ok(h) => client_handles.push(h),
                    Err(e) => {
                        // spawn 失败时闭包连同 guard 与 conn 一起被 drop（计数已减回、连接已关闭）；
                        // 单连接失败不该拖垮整个控制服务。
                        tracing::warn!("启动独立 bot 控制连接线程失败: {e}");
                    }
                }
            }
            Ok(Err(_)) => {
                // 单次 accept 失败：非停止状态下 accept_loop 自己会短暂等待后重试。
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // 50ms 一轮空转，回到循环顶检查 stop 并顺手回收已结束 worker。
            }
            Err(RecvTimeoutError::Disconnected) => {
                // pipe-accept 线程退出并 drop 了发送端。
                break;
            }
        }
    }

    // 退出循环有两条路：外部 stop（stop 已置位），或 pipe-accept 线程退出导致 channel 断开。
    // 后者也要主动置 stop，确保所有连接 worker 都退出轮询；随后共用一份总预算有界 join，
    // 个别卡死的 worker 分离句柄（detach），绝不逐个各等 2 秒或无限期 join 拖死停机。
    stop.store(true, Ordering::SeqCst);
    join_bounded(client_handles, STOP_JOIN_BUDGET);
}

/// 在统一 `budget` 总预算内 join 一批线程：已结束的立即 join，到期未结束的 drop 句柄分离（detach）。
///
/// 为什么 detach 不会卡住或破坏独立 bot 的租约与常驻泵释放：
/// worker 闭包只捕获 `conn`（自身管道句柄）、`Arc<dyn BotControlHandler>` 与 `Arc<AtomicBool>`；
/// 生产上的 `StandaloneControlHandler` 内部也只有 `cmd_tx` / `shutting_down` / `label`，
/// 协调线程闭包同样只捕获 channel 接收端、handler 与 stop。它们**都不持有** `BotRunnerLease`、
/// `Service` 或 `StandaloneHost`——租约由主线程单独持有并在 `release_resident` 后最后 drop，
/// 不依赖任何 worker 退出才能释放。且主循环停机时已先退出并 drop `host_cmd_rx` 与 `bot_reply_rx`，
/// 残留 worker 即便还在等审批回包或卡在停读客户端的 `send` 上，也只会拿到 Disconnected 或继续阻塞在
/// 自己的管道句柄里，绝不会再触发新的微信发送或触碰常驻泵，最终进程退出时由 OS 统一回收。
fn join_bounded(mut handles: Vec<JoinHandle<()>>, budget: Duration) {
    let deadline = Instant::now() + budget;
    let mut detached = 0usize;
    for h in handles.drain(..) {
        while !h.is_finished() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        if h.is_finished() {
            let _ = h.join();
        } else {
            detached += 1;
            drop(h);
        }
    }
    if detached > 0 {
        // 汇总成一条告警而不是每个残留线程刷一条：停机临界期避免日志锁与磁盘 IO 放大延迟。
        tracing::warn!(
            detached,
            "独立 bot 控制端线程未在停机预算内退出，已分离句柄继续停机流程"
        );
    }
}

/// 单连接 worker：与 engine `client_loop` 相同的帧格式与白名单错误恢复策略。
fn connection_worker(
    mut conn: Connection,
    handler: Arc<dyn BotControlHandler>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match conn.recv_timeout(FRAME_RECV_TIMEOUT) {
            Ok(Some(text)) => {
                // 若收帧期间已收到停止信号，不再启动新的审批发送（发送可能耗时秒级），
                // 直接断开让进程尽快退出。
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let resp = handle_raw_line(handler.as_ref(), &text);
                // 与 engine send_one 完全一致：直接序列化 Response，不包 ServerMsg 外层标签。
                let out = match serde_json::to_string(&resp) {
                    Ok(s) => s,
                    Err(_) => break,
                };
                if conn.send(&out).is_err() {
                    break;
                }
            }
            // Ok(None)：200ms 内未收满整帧（半帧字节留在 conn 私有缓冲，下轮接着拼）或干净 EOF；
            // 停机时立即退出，否则回到循环顶部继续限时等下一帧，不空睡也不忙转。
            Ok(None) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
            // Err = 对端断线/管道错误/帧过大/截断/UTF-8 错误：与 engine 一样直接结束本连接。
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::{Mutex, MutexGuard};
    use wxlink_ipc::pipe::call_once_labeled;
    use wxlink_ipc::ServerMsg;

    /// 生成测试专用唯一管道名。
    ///
    /// 绝不使用生产 `bot_pipe_name()` 或默认 engine 管道名：本机可能有正在运行的
    /// engine / bot 实例，测试绑定它们的名字会抢占或干扰真实服务。
    fn unique_pipe(tag: &str) -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        format!(
            r"\\.\pipe\wxlink-test-botctl-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// 把 `json!({...})` 转成 `Map<String, Value>` 参数表。
    fn params(v: Value) -> Map<String, Value> {
        v.as_object().cloned().expect("测试参数必须是 JSON 对象")
    }

    /// 用 `call_once_labeled` 走真实命名管道发一次请求（返回的是 `Response.data`）。
    fn call_op(
        pipe: &str,
        id: u64,
        op: Op,
        p: Value,
    ) -> Result<Value, wxlink_ipc::pipe::BotCallError> {
        call_once_labeled(
            pipe,
            "测试独立bot",
            id,
            op,
            params(p),
            1500,
            Some(Duration::from_secs(5)),
            None,
        )
    }

    struct TestHandler {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl TestHandler {
        fn new() -> (Arc<Self>, Arc<Mutex<Vec<String>>>) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            (
                Arc::new(Self {
                    calls: Arc::clone(&calls),
                }),
                calls,
            )
        }

        fn lock_calls(&self) -> MutexGuard<'_, Vec<String>> {
            self.calls.lock().unwrap_or_else(|p| p.into_inner())
        }

        fn record(&self, entry: String) {
            self.lock_calls().push(entry);
        }
    }

    impl BotControlHandler for TestHandler {
        // 故意不重写 ping()：同时验证 trait 默认 ping 实现返回 {"ok": true} 且不写业务状态。

        fn status(&self) -> Result<Value, BotControlError> {
            self.record("status".to_string());
            Ok(json!({ "running": true, "host": "standalone" }))
        }

        fn drafts(&self) -> Result<Value, BotControlError> {
            self.record("drafts".to_string());
            Ok(json!({ "ok": true, "count": 1, "drafts": [] }))
        }

        fn approve(
            &self,
            draft_id: u64,
            edited_text: Option<String>,
        ) -> Result<Value, BotControlError> {
            let edited_desc = match &edited_text {
                Some(t) => format!("Some({t})"),
                None => "None".to_string(),
            };
            self.record(format!("approve:{draft_id}:{edited_desc}"));

            if draft_id == 99 {
                return Err(
                    BotControlError::internal("草稿 #99 正在审批发送中，请勿重复批准")
                        .with_retry_after_ms(1500),
                );
            }
            if draft_id == 98 {
                return Err(BotControlError::new(
                    "rate_limited",
                    "发送太快：距上条消息仅 800 毫秒",
                )
                .with_retry_after_ms(800));
            }
            // 0 和非存在编号模拟 engine 的「草稿不存在」：走 WxError::Other -> internal 语义。
            if draft_id == 0 || draft_id == 404 {
                return Err(BotControlError::internal(format!(
                    "待审批草稿 #{draft_id} 不存在（可能已被批准或拒绝）"
                )));
            }

            Ok(json!({
                "ok": true,
                "id": draft_id,
                "target": "wxid_demo",
                "text": edited_text.unwrap_or_else(|| "原文".to_string()),
                "remaining": 0,
            }))
        }

        fn reject(&self, draft_id: u64) -> Result<Value, BotControlError> {
            self.record(format!("reject:{draft_id}"));
            if draft_id == 404 || draft_id == 0 {
                return Err(BotControlError::internal(format!(
                    "待审批草稿 #{draft_id} 不存在（可能已被批准或拒绝）"
                )));
            }
            Ok(json!({
                "ok": true,
                "id": draft_id,
                "rejected": true,
                "remaining": 0,
            }))
        }
    }

    /// 带 5 秒超时的读一帧响应（内部仍是 has_data 轮询 + recv，测试断言不会永久挂死）。
    fn read_response_frame(conn: &mut Connection) -> Response {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match conn.has_data() {
                Ok(true) => break,
                Ok(false) => {
                    assert!(Instant::now() < deadline, "5 秒内未收到服务端响应");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("探测响应管道失败: {e}"),
            }
        }
        let text = conn
            .recv()
            .expect("读取响应帧失败")
            .expect("服务端在响应前关闭了连接");
        match ServerMsg::parse(&text).expect("响应不是合法协议报文") {
            ServerMsg::Response(r) => r,
            ServerMsg::Event(e) => panic!("控制请求响应不应是推送事件: {}", e.event),
        }
    }

    fn assert_bad_params(err: &wxlink_ipc::pipe::BotCallError, context: &str) {
        assert!(
            !err.unreachable,
            "{context}: 业务错误不能被标成 unreachable 触发 fallback"
        );
        let remote = err
            .remote
            .as_ref()
            .unwrap_or_else(|| panic!("{context}: 应返回远端结构化错误，实际为 {err:?}"));
        assert_eq!(remote.code, "bad_params", "{context}: 错误码不对");
    }

    #[test]
    fn ping_status_and_drafts_roundtrip_over_real_pipe() {
        let pipe = unique_pipe("roundtrip");
        let (handler, _calls) = TestHandler::new();
        let mut server =
            BotControlServer::start_on_pipe(&pipe, handler).expect("启动测试控制服务端失败");

        let pong = call_op(&pipe, 11, Op::Ping, json!({})).expect("ping 往返失败");
        assert_eq!(pong, json!({ "ok": true }));

        let status = call_op(&pipe, 12, Op::BotStatus, json!({ "ignored_extra": 1 }))
            .expect("bot_status 往返失败");
        assert_eq!(status, json!({ "running": true, "host": "standalone" }));

        let drafts = call_op(&pipe, 13, Op::BotDrafts, json!({})).expect("bot_drafts 往返失败");
        assert_eq!(drafts, json!({ "ok": true, "count": 1, "drafts": [] }));

        // reject 也在白名单内，顺带做一次真实管道往返确认。
        let rejected = call_op(&pipe, 14, Op::BotReject, json!({ "draft_id": 5 }))
            .expect("bot_reject 往返失败");
        assert_eq!(
            rejected,
            json!({ "ok": true, "id": 5, "rejected": true, "remaining": 0 })
        );

        server.stop();
        server.stop(); // 幂等：重复 stop 立即返回、不 panic。
    }

    #[test]
    fn approve_with_edited_text_trims_and_blank_edited_text_never_calls_handler() {
        let pipe = unique_pipe("approve-edit");
        let (handler, calls) = TestHandler::new();
        let mut server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();

        // 1. 带首尾空白的改后文本：trim 后传给 handler，响应里是改后文本。
        let v = call_op(
            &pipe,
            1,
            Op::BotApprove,
            json!({ "draft_id": 7, "edited_text": "  改后的回复  " }),
        )
        .expect("带 edited_text 审批失败");
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["text"], json!("改后的回复"));

        // 2. 省略 edited_text → None（发原文）。
        let v =
            call_op(&pipe, 2, Op::BotApprove, json!({ "draft_id": 7 })).expect("省略改字审批失败");
        assert_eq!(v["text"], json!("原文"));

        // 3. edited_text 为 null → 同样视为不改字（与 engine 可选参数惯例一致）。
        let v = call_op(
            &pipe,
            3,
            Op::BotApprove,
            json!({ "draft_id": 7, "edited_text": null }),
        )
        .expect("edited_text=null 审批失败");
        assert_eq!(v["text"], json!("原文"));

        {
            let log = calls.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(
                log.as_slice(),
                [
                    "approve:7:Some(改后的回复)".to_string(),
                    "approve:7:None".to_string(),
                    "approve:7:None".to_string(),
                ]
            );
        }

        // 4. 之后所有坏参数都必须在分派层拦截：返回远端 bad_params 且 handler 调用次数不变。
        let baseline = calls.lock().unwrap_or_else(|p| p.into_inner()).len();
        let bad_cases = [
            ("纯空白改字", json!({ "draft_id": 7, "edited_text": "   " })),
            (
                "制表换行空白改字",
                json!({ "draft_id": 7, "edited_text": "\t\n " }),
            ),
            ("数字改字", json!({ "draft_id": 7, "edited_text": 123 })),
            ("布尔改字", json!({ "draft_id": 7, "edited_text": true })),
            (
                "对象改字",
                json!({ "draft_id": 7, "edited_text": { "t": "x" } }),
            ),
            ("draft_id 字符串", json!({ "draft_id": "7" })),
            ("draft_id 负数", json!({ "draft_id": -1 })),
            ("draft_id 浮点", json!({ "draft_id": 7.5 })),
            ("draft_id 布尔", json!({ "draft_id": true })),
        ];
        for (idx, (label, p)) in bad_cases.into_iter().enumerate() {
            let err = call_op(&pipe, 100 + idx as u64, Op::BotApprove, p)
                .expect_err(&format!("{label} 必须失败"));
            assert_bad_params(&err, label);
            let now = calls.lock().unwrap_or_else(|p| p.into_inner()).len();
            assert_eq!(now, baseline, "{label} 失败后绝不能再调用 handler.approve");
        }

        // 「错误参数名 id」不能走 call_once_labeled(params={"id":7})：
        // Request 的 #[serde(flatten)] 会把 params 的 "id" 平铺到顶层，与信封 "id" 撞成重复键，
        // 服务端会按信封损坏回 id=0 错误，而 call_once_labeled 会跳过 id 不匹配的帧直到超时。
        // 用原始 Connection 分别测两种真实线报文，断言都不调用 handler.approve：
        let mut conn = connect_named(&pipe, 1500).unwrap();
        // (a) 调用方只传顶层 "id" 当草稿编号、没传 draft_id：
        //     解析为 req.id=7、params 为空 → bad_params(id=7)。
        conn.send(r#"{"id":7,"v":1,"op":"bot_approve"}"#).unwrap();
        let r = read_response_frame(&mut conn);
        assert!(!r.ok);
        assert_eq!(r.id, 7);
        assert_eq!(r.error.unwrap().code, "bad_params");

        // (b) 手写报文里出现两个 "id" 键：信封反序列化失败 → 回 id=0 的 bad_params（与 engine 一致）。
        conn.send(r#"{"id":7002,"id":7,"v":1,"op":"bot_approve"}"#)
            .unwrap();
        let r = read_response_frame(&mut conn);
        assert!(!r.ok);
        assert_eq!(r.id, 0);
        assert_eq!(r.error.unwrap().code, "bad_params");
        drop(conn);

        let after = calls.lock().unwrap_or_else(|p| p.into_inner()).len();
        assert_eq!(
            after, baseline,
            "传错参数名 id 也绝不允许触达 handler.approve"
        );

        server.stop();
    }

    #[test]
    fn non_whitelisted_ops_and_unknown_ops_are_rejected_without_handler_calls() {
        let pipe = unique_pipe("whitelist");
        let (handler, calls) = TestHandler::new();
        let mut server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();

        // 已知但非白名单的 Op：尤其是 Send（任意发消息）和 BotSet / ConfigSet / BotMood。
        let forbidden: [(Op, Value); 7] = [
            (Op::Send, json!({ "target": "wxid_x", "text": "hi" })),
            (Op::BotSet, json!({ "running": false, "live": false })),
            (Op::ConfigSet, json!({ "text": "[bot]\n", "save": true })),
            (
                Op::BotMood,
                json!({ "action": "reset", "target": "wxid_x" }),
            ),
            (Op::Status, json!({})),
            (Op::Read, json!({ "target": "wxid_x" })),
            (Op::BotMute, json!({ "target": "wxid_x", "muted": true })),
        ];
        for (idx, (op, p)) in forbidden.into_iter().enumerate() {
            let err = call_op(&pipe, 200 + idx as u64, op, p)
                .expect_err(&format!("{} 必须被拒绝", op.as_str()));
            assert_bad_params(&err, op.as_str());
            assert!(err
                .remote
                .as_ref()
                .unwrap()
                .message
                .contains("独立 wxlink-bot 控制端点不支持操作"));
        }

        // 完全未知的 op 字符串：通过原始 Connection 发手动 JSON 信封。
        let mut conn = connect_named(&pipe, 1500).expect("连接测试管道失败");
        let raw_req = json!({
            "id": 9001,
            "v": PROTO_VERSION,
            "op": "made_up_op",
            "target": "wxid_x",
            "text": "hi",
        })
        .to_string();
        conn.send(&raw_req).unwrap();
        let r = read_response_frame(&mut conn);
        assert!(!r.ok);
        assert_eq!(r.id, 9001);
        let e = r.error.unwrap();
        assert_eq!(e.code, "bad_params");
        assert!(e.message.contains("未知操作: made_up_op"));
        drop(conn);

        assert!(
            calls.lock().unwrap_or_else(|p| p.into_inner()).is_empty(),
            "任何非白名单/未知操作都绝不允许触达 handler 产生业务调用记录"
        );

        server.stop();
    }

    #[test]
    fn approving_conflict_and_retry_after_fields_propagate_to_client() {
        let pipe = unique_pipe("retry-after");
        let (handler, _calls) = TestHandler::new();
        let mut server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();

        let err = call_op(&pipe, 301, Op::BotApprove, json!({ "draft_id": 99 }))
            .expect_err("审批冲突应返回错误");
        assert!(
            !err.unreachable,
            "审批冲突是远端业务拒绝，绝不能触发 fallback 重发到别的管道"
        );
        let remote = err
            .remote
            .expect("冲突必须保留远端 ErrorInfo 而不是变成断连错误");
        assert_eq!(remote.code, "internal");
        assert!(
            remote.message.contains("正在审批发送中"),
            "原中文原因被吞: {}",
            remote.message
        );
        assert_eq!(remote.retry_after_ms, Some(1500));
        assert!(err.message.contains("正在审批发送中"));

        // 自定义错误码（如限流 rate_limited）与 retry_after_ms 同样原样透传。
        let err = call_op(&pipe, 302, Op::BotApprove, json!({ "draft_id": 98 }))
            .expect_err("限流应返回错误");
        let remote = err.remote.expect("限流错误应保留 ErrorInfo");
        assert_eq!(remote.code, "rate_limited");
        assert_eq!(remote.retry_after_ms, Some(800));

        // 草稿不存在与 engine `WxError::Other` -> `map_error` 的 `"internal"` 一致。
        let err = call_op(&pipe, 303, Op::BotReject, json!({ "draft_id": 404 }))
            .expect_err("不存在草稿拒绝应失败");
        let remote = err.remote.expect("草稿不存在应返回 ErrorInfo");
        assert_eq!(remote.code, "internal");
        assert_eq!(remote.retry_after_ms, None);
        assert!(remote.message.contains("待审批草稿 #404 不存在"));

        server.stop();
    }

    #[test]
    fn protocol_version_mismatch_returns_error_response() {
        let pipe = unique_pipe("proto-ver");
        let (handler, calls) = TestHandler::new();
        let mut server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();

        let mut conn = connect_named(&pipe, 1500).expect("连接测试管道失败");
        let req = Request {
            id: 42,
            v: 999,
            op: "ping".to_string(),
            params: Map::new(),
        };
        conn.send(&serde_json::to_string(&req).unwrap()).unwrap();

        let r = read_response_frame(&mut conn);
        assert!(!r.ok, "版本不匹配必须 ok=false");
        assert_eq!(r.id, 42, "响应 id 必须与请求 id 一致");
        let e = r.error.unwrap();
        assert_eq!(e.code, "proto_mismatch");
        assert!(e.message.contains("999") && e.message.contains(&PROTO_VERSION.to_string()));

        // 坏 JSON 不断连：回 id=0 的 bad_params，随后同一条连接发合法请求仍能正常响应。
        conn.send("{not-valid-json").unwrap();
        let bad = read_response_frame(&mut conn);
        assert!(!bad.ok);
        assert_eq!(bad.id, 0);
        assert_eq!(bad.error.unwrap().code, "bad_params");

        let ping = Request {
            id: 43,
            v: PROTO_VERSION,
            op: "ping".to_string(),
            params: Map::new(),
        };
        conn.send(&serde_json::to_string(&ping).unwrap()).unwrap();
        let pong = read_response_frame(&mut conn);
        assert!(pong.ok);
        assert_eq!(pong.id, 43);
        assert_eq!(pong.data.unwrap(), json!({ "ok": true }));

        // 版本不匹配和坏包都不应调用业务 handler。
        assert!(calls.lock().unwrap_or_else(|p| p.into_inner()).is_empty());
        drop(conn);
        server.stop();
    }

    #[test]
    fn concurrent_clients_get_matching_ids_and_stop_is_fast_with_idle_client() {
        let pipe = unique_pipe("concurrent-stop");
        let (handler, _calls) = TestHandler::new();
        let mut server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();

        // 先挂一条闲置连接（一直不发任何字节，一直占着一条 worker 线程）。
        let idle_conn = connect_named(&pipe, 1500).expect("建立闲置连接失败");

        let mut workers = Vec::new();
        for t in 0..4u64 {
            let p = pipe.clone();
            workers.push(thread::spawn(move || {
                let mut conn = connect_named(&p, 1500).expect("并发客户端连接失败");
                for i in 1..=5u64 {
                    let req_id = (t + 1) * 10_000 + i;
                    let req = Request {
                        id: req_id,
                        v: PROTO_VERSION,
                        op: Op::BotStatus.as_str().to_string(),
                        params: Map::new(),
                    };
                    conn.send(&serde_json::to_string(&req).unwrap())
                        .expect("发送 bot_status 失败");
                    let r = read_response_frame(&mut conn);
                    assert_eq!(r.id, req_id, "响应 id 必须与请求 id 一一对应");
                    assert!(r.ok, "bot_status 应成功: {:?}", r.error);
                    assert_eq!(
                        r.data.unwrap(),
                        json!({ "running": true, "host": "standalone" })
                    );
                }
            }));
        }
        for w in workers {
            w.join().expect("并发客户端线程不应 panic");
        }

        // 闲置连接还开着、别的连接刚跑完，此时 stop 必须秒级完成（实证不卡 accept、不卡 recv）。
        let t0 = Instant::now();
        server.stop();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "stop 耗时 {elapsed:?} 超过 2 秒上限（可能卡在 ConnectNamedPipe 或闲置 recv）"
        );

        // 停止后原闲置客户端管道的对端已被服务端关闭（写/读最终报错或 EOF，不再被服务）。
        drop(idle_conn);
    }

    #[test]
    fn partial_frame_client_does_not_block_stop() {
        let pipe = unique_pipe("partial-frame-stop");
        let (handler, _calls) = TestHandler::new();
        let mut server =
            BotControlServer::start_on_pipe(&pipe, handler).expect("启动测试控制服务端失败");

        let mut partial_conn = connect_named(&pipe, 1500).expect("建立残帧测试连接失败");
        // 只写 4 字节长度前缀里的前 2 个字节（声明长度 64）就停住，保持连接不断开：
        // 旧实现 has_data()==true 后阻塞 recv() 会永久等剩余 2 字节与载荷，srv.stop() 跟着永久卡死。
        partial_conn
            .write_all(&64u32.to_le_bytes()[..2])
            .expect("写入半截长度前缀失败");
        // 给协调线程与 worker 留出接手连接并进入 recv_timeout 的时间，确保旧版真的会卡进阻塞 recv。
        thread::sleep(Duration::from_millis(50));

        let t0 = Instant::now();
        server.stop();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(2500),
            "半截帧客户端导致 srv.stop() 耗时 {elapsed:?}（要求 < 2.5 秒）"
        );

        // 测试结束关闭客户端句柄；随后重复 stop 与 Drop 清理路径正常返回。
        drop(partial_conn);
        server.stop();
    }

    #[test]
    fn pure_handle_request_edge_cases_match_engine_param_rules() {
        let (handler, calls) = TestHandler::new();
        let h = handler.as_ref();

        // draft_id == 0 与 engine get_u64 一样通过整数类型校验、交给 handler 报不存在（internal）。
        let zero = handle_request(
            h,
            &Request {
                id: 1,
                v: PROTO_VERSION,
                op: "bot_approve".to_string(),
                params: params(json!({ "draft_id": 0 })),
            },
        );
        assert!(!zero.ok);
        assert_eq!(zero.error.as_ref().unwrap().code, "internal");
        assert!(calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&"approve:0:None".to_string()));

        // 纯结构体层面 params 里带 "id"（与 engine dispatch.rs:862 测试同构）也是 bad_params 且不调 approve。
        let wrong_key = handle_request(
            h,
            &Request {
                id: 21,
                v: PROTO_VERSION,
                op: "bot_approve".to_string(),
                params: params(json!({ "id": 7 })),
            },
        );
        assert!(!wrong_key.ok);
        assert_eq!(wrong_key.id, 21);
        assert_eq!(wrong_key.error.unwrap().code, "bad_params");
        assert!(!calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|c| c.starts_with("approve:7:")));

        // 白名单内 op 的 handler 错误直接转 ErrorInfo，id 保持请求的 id。
        let conflict = handle_request(
            h,
            &Request {
                id: 777,
                v: PROTO_VERSION,
                op: "bot_approve".to_string(),
                params: params(json!({ "draft_id": 99 })),
            },
        );
        assert_eq!(conflict.id, 777);
        assert!(!conflict.ok);
        let info = conflict.error.unwrap();
        assert_eq!(info.retry_after_ms, Some(1500));

        // BotControlError 的构造器与 Display / From<ErrorInfo> 契约。
        let e = BotControlError::bad_params("参数 x 错");
        assert_eq!(e.code, "bad_params");
        assert_eq!(e.retry_after_ms, None);
        let info: ErrorInfo = e.into();
        assert_eq!(info.code, "bad_params");
        assert_eq!(info.retry_after_ms, None);
    }

    #[test]
    fn repeated_start_stop_and_drop_releases_pipe_cleanly() {
        // 同一个测试管道名连续 start -> stop -> 再 start（不冲突、不残留监听线程）；
        // 并验证忘记显式 stop 直接 drop 时 Drop 也会完成清理。
        let pipe = unique_pipe("restart");
        for round in 0..3u32 {
            let (handler, _calls) = TestHandler::new();
            {
                let server = BotControlServer::start_on_pipe(&pipe, handler).unwrap();
                let v = call_op(&pipe, 500 + u64::from(round), Op::Ping, json!({})).unwrap();
                assert_eq!(v["ok"], json!(true));
                drop(server); // 依赖 Drop 自动 stop + join
            }
            // Drop 返回后所有句柄已关闭，立刻能在同名管道上重新绑定成功。
        }
    }
}
