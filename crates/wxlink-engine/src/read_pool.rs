//! 只读查询与沙盒试算的后台工作池（有界队列 + 立即背压）。
//!
//! 为什么要把 `Read`/`Search`/`Tables`/`Sessions`/`Backup`/`BotTest` 从主线程搬走：
//! 冷启动 `LiveReadBackend` 扫密钥与复制解密可耗时数秒，全量备份与沙盒图片解密同理。
//! 若放在唯一持有 `Engine` 的主线程上同步执行，会连带卡死每秒一次的状态心跳、bot 投递泵、
//! 监控消费与版本护栏检查。
//!
//! 背压契约：
//! - 每条通道都是有界 `sync_channel`（交互读 32、批量/刷新 2、沙盒试算 4）。
//! - 主线程与连接线程一律只 `try_send`：队列满立即回 `server_busy`（带 `retry_after_ms`），
//!   绝不把阻塞从工作线程转移回主线程或连接线程。
//! - 工作线程只持 `Service`（克隆）、共享 `Arc<Mutex<SessionCache>>` 与 `BotTestRunner`，
//!   不碰 `Engine` 可变状态；慢 SQL 扫描期间不持有会话缓存锁。
//! - 若 worker 线程全部未起来或异常退出导致通道断开（`Disconnected`），池接管 op 一律立即回
//!   `server_busy`（带 `retry_after_ms`）并返回已处理，绝不回落主线程同步跑慢读或裸 spawn 模型线程。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use wxlink_ai::CancelFlag;
use wxlink_core::service::Service;
use wxlink_engine::cache::SessionCache;
use wxlink_ipc::{ErrorInfo, Op, Response, PROTO_VERSION};

use crate::dispatch;
use crate::engine::{BotModelsJob, BotTestRunner, Engine};
use crate::Pending;

pub(crate) const INTERACTIVE_QUEUE_CAP: usize = 32;
pub(crate) const BULK_QUEUE_CAP: usize = 2;
pub(crate) const BOT_TEST_QUEUE_CAP: usize = 4;
pub(crate) const BOT_MODELS_QUEUE_CAP: usize = 4;
const INTERACTIVE_WORKERS: usize = 2;
const BOT_TEST_WORKERS: usize = 2;
const BOT_MODELS_WORKERS: usize = 2;

struct BotTestTask {
    params: serde_json::Map<String, Value>,
    req_id: u64,
    reply: mpsc::Sender<Response>,
}

struct BotModelsTask {
    params: serde_json::Map<String, Value>,
    req_id: u64,
    reply: mpsc::Sender<Response>,
}

pub(crate) struct ReadPools {
    interactive_tx: Option<SyncSender<Pending>>,
    bulk_tx: Option<SyncSender<Pending>>,
    bot_test_tx: Option<SyncSender<BotTestTask>>,
    bot_models_tx: Option<SyncSender<BotModelsTask>>,
    cancel: CancelFlag,
    handles: Vec<JoinHandle<()>>,
}

impl ReadPools {
    pub(crate) fn from_engine(engine: &Engine) -> Self {
        Self::new(
            engine.read_service(),
            engine.shared_cache(),
            engine.shared_image_key_cache(),
            engine.bot_test_runner(),
            engine.config_path().to_path_buf(),
        )
    }

    pub(crate) fn new(
        svc: Service,
        cache: Arc<Mutex<SessionCache>>,
        image_key_cache: Arc<wxlink_core::media::ImageKeyCache>,
        bot_test_runner: BotTestRunner,
        cfg_path: PathBuf,
    ) -> Self {
        let (interactive_tx, interactive_rx) = mpsc::sync_channel::<Pending>(INTERACTIVE_QUEUE_CAP);
        let (bulk_tx, bulk_rx) = mpsc::sync_channel::<Pending>(BULK_QUEUE_CAP);
        let (bot_test_tx, bot_test_rx) = mpsc::sync_channel::<BotTestTask>(BOT_TEST_QUEUE_CAP);
        let (bot_models_tx, bot_models_rx) =
            mpsc::sync_channel::<BotModelsTask>(BOT_MODELS_QUEUE_CAP);
        let cancel = CancelFlag::new();
        let mut handles = Vec::new();

        let interactive_shared = Arc::new(Mutex::new(interactive_rx));
        for idx in 0..INTERACTIVE_WORKERS {
            let rx_arc = interactive_shared.clone();
            let worker_svc = svc.clone();
            let worker_cache = cache.clone();
            let worker_img_cache = image_key_cache.clone();
            let worker_cfg_path = cfg_path.clone();
            let name = format!("wxlink-read-{idx}");
            let spawn_res = std::thread::Builder::new()
                .name(name.clone())
                .spawn(move || loop {
                    let next = {
                        let g = rx_arc.lock().unwrap_or_else(|e| e.into_inner());
                        g.recv()
                    };
                    let Ok(p) = next else { break };
                    let resp = dispatch::dispatch_read_only(
                        &worker_svc,
                        &worker_cache,
                        &worker_img_cache,
                        &worker_cfg_path,
                        &p.req,
                    );
                    let _ = p.reply.send(resp);
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) => tracing::error!("启动交互只读工作线程 {name} 失败: {e}"),
            }
        }

        {
            let worker_svc = svc.clone();
            let worker_cache = cache.clone();
            let worker_img_cache = image_key_cache.clone();
            let worker_cfg_path = cfg_path.clone();
            let spawn_res = std::thread::Builder::new()
                .name("wxlink-bulk-io".to_string())
                .spawn(move || {
                    while let Ok(p) = bulk_rx.recv() {
                        let resp = dispatch::dispatch_read_only(
                            &worker_svc,
                            &worker_cache,
                            &worker_img_cache,
                            &worker_cfg_path,
                            &p.req,
                        );
                        let _ = p.reply.send(resp);
                    }
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) => tracing::error!("启动批量只读工作线程失败: {e}"),
            }
        }

        let bot_test_shared = Arc::new(Mutex::new(bot_test_rx));
        for idx in 0..BOT_TEST_WORKERS {
            let rx_arc = bot_test_shared.clone();
            let runner = bot_test_runner.clone();
            let worker_cfg_path = cfg_path.clone();
            let pool_cancel = cancel.clone();
            let name = format!("wxlink-bottest-{idx}");
            let spawn_res = std::thread::Builder::new()
                .name(name.clone())
                .spawn(move || loop {
                    let next = {
                        let g = rx_arc.lock().unwrap_or_else(|e| e.into_inner());
                        g.recv()
                    };
                    let Ok(task) = next else { break };
                    let resp = run_bot_test_task(
                        &runner,
                        &worker_cfg_path,
                        task.req_id,
                        &task.params,
                        pool_cancel.clone(),
                    );
                    let _ = task.reply.send(resp);
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) => tracing::error!("启动沙盒试算工作线程 {name} 失败: {e}"),
            }
        }

        let bot_models_shared = Arc::new(Mutex::new(bot_models_rx));
        for idx in 0..BOT_MODELS_WORKERS {
            let rx_arc = bot_models_shared.clone();
            let worker_cfg_path = cfg_path.clone();
            let pool_cancel = cancel.clone();
            let name = format!("wxlink-bot-models-{idx}");
            let spawn_res = std::thread::Builder::new()
                .name(name.clone())
                .spawn(move || loop {
                    let next = {
                        let g = rx_arc.lock().unwrap_or_else(|e| e.into_inner());
                        g.recv()
                    };
                    let Ok(task) = next else { break };
                    let resp = run_bot_models_task(
                        &worker_cfg_path,
                        task.req_id,
                        &task.params,
                        pool_cancel.clone(),
                    );
                    let _ = task.reply.send(resp);
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) => tracing::error!("启动模型查询工作线程 {name} 失败: {e}"),
            }
        }

        Self {
            interactive_tx: Some(interactive_tx),
            bulk_tx: Some(bulk_tx),
            bot_test_tx: Some(bot_test_tx),
            bot_models_tx: Some(bot_models_tx),
            cancel,
            handles,
        }
    }

    /// 尝试把只读/试算/模型目录查询交给后台池。
    ///
    /// 返回值语义：
    /// - `true`：主循环**不得**再处理该请求（已交给 worker，或已立即回 `server_busy`）；
    /// - `false`：不属于池接管 op 或协议版本不匹配，交主循环原路径处理。
    ///
    /// worker 断开也返回 `true`：慢读/慢 HTTP 一旦在 worker 故障时回落主线程，就会重新卡死状态心跳。
    pub(crate) fn try_dispatch(&self, p: &Pending) -> bool {
        if p.req.v != PROTO_VERSION {
            return false;
        }
        let Some(op) = Op::parse(&p.req.op) else {
            return false;
        };
        match op {
            Op::Read
            | Op::ReadMedia
            | Op::Search
            | Op::Tables
            | Op::Contacts
            | Op::Moments
            | Op::Favorites
            | Op::GroupMembers => self.try_send_pending(
                self.interactive_tx.as_ref(),
                p,
                "交互只读队列",
                500,
                "交互查询",
            ),
            Op::Sessions => {
                let refresh = p
                    .req
                    .params
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if refresh {
                    self.try_send_pending(
                        self.bulk_tx.as_ref(),
                        p,
                        "批量/会话刷新队列",
                        1000,
                        "会话刷新",
                    )
                } else {
                    self.try_send_pending(
                        self.interactive_tx.as_ref(),
                        p,
                        "交互只读队列",
                        500,
                        "会话查询",
                    )
                }
            }
            Op::Backup => {
                self.try_send_pending(self.bulk_tx.as_ref(), p, "备份导出队列", 1000, "备份导出")
            }
            Op::BotTest => {
                let task = BotTestTask {
                    params: p.req.params.clone(),
                    req_id: p.req.id,
                    reply: p.reply.clone(),
                };
                try_send_pool_task(
                    self.bot_test_tx.as_ref(),
                    task,
                    p.req.id,
                    &p.reply,
                    "沙盒试算队列",
                    1000,
                    "沙盒试算",
                )
            }
            Op::BotModels => {
                let task = BotModelsTask {
                    params: p.req.params.clone(),
                    req_id: p.req.id,
                    reply: p.reply.clone(),
                };
                try_send_pool_task(
                    self.bot_models_tx.as_ref(),
                    task,
                    p.req.id,
                    &p.reply,
                    "模型查询队列",
                    1000,
                    "模型目录查询",
                )
            }
            _ => false,
        }
    }

    fn try_send_pending(
        &self,
        tx: Option<&SyncSender<Pending>>,
        p: &Pending,
        queue_label: &str,
        retry_ms: u64,
        unavailable_label: &str,
    ) -> bool {
        let job = Pending {
            client_id: p.client_id,
            req: p.req.clone(),
            reply: p.reply.clone(),
        };
        try_send_pool_task(
            tx,
            job,
            p.req.id,
            &p.reply,
            queue_label,
            retry_ms,
            unavailable_label,
        )
    }

    /// 停机前主动关闭所有入口并置取消标志，让 worker 尽快中断在飞 HTTP 请求并释放各自持有的 `Service`。
    pub(crate) fn stop(&mut self) {
        self.cancel.cancel();
        self.interactive_tx.take();
        self.bulk_tx.take();
        self.bot_test_tx.take();
        self.bot_models_tx.take();
        self.join_bounded();
    }

    /// 用「接收端已立即 drop」的新通道替换入口，模拟所有 worker 异常消失但发送端仍在。
    #[cfg(test)]
    fn disconnect_receivers_for_tests(&mut self) {
        let (itx, irx) = mpsc::sync_channel::<Pending>(1);
        drop(irx);
        self.interactive_tx = Some(itx);
        let (btx, brx) = mpsc::sync_channel::<Pending>(1);
        drop(brx);
        self.bulk_tx = Some(btx);
        let (ttx, trx) = mpsc::sync_channel::<BotTestTask>(1);
        drop(trx);
        self.bot_test_tx = Some(ttx);
        let (mtx, mrx) = mpsc::sync_channel::<BotModelsTask>(1);
        drop(mrx);
        self.bot_models_tx = Some(mtx);
    }

    fn join_bounded(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut handles = std::mem::take(&mut self.handles);
        for h in handles.drain(..) {
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                // 仍在执行单次慢查询：分离句柄（不阻塞 engine 退出），进程退出时线程自然回收。
                tracing::warn!("后台读 worker 在 3s 停机窗口内未退出，分离句柄继续退出流程");
                drop(h);
            }
        }
    }
}

fn run_bot_test_task(
    runner: &BotTestRunner,
    cfg_path: &Path,
    req_id: u64,
    params: &serde_json::Map<String, Value>,
    cancel: CancelFlag,
) -> Response {
    // BotTest/BotModels 在池内走专用任务通道，不经过 dispatch_from 或 dispatch_read_only，
    // 门禁放在 worker 真正执行前，保证与主线程同一策略且每条请求只检查一次。
    if let Err(e) = crate::access_guard::check_op_access(cfg_path, Op::BotTest, params) {
        return Response::err(req_id, e);
    }
    let business_params = dispatch::params_without_client_origin(params);
    let bp = match dispatch::parse_bot_test_params(business_params.as_ref()) {
        Ok(bp) => bp,
        Err(e) => return Response::err(req_id, e),
    };
    match runner.prepare(
        &bp.target,
        &bp.text,
        bp.sender.as_deref(),
        bp.is_group,
        bp.mode.as_deref(),
        bp.include_images,
    ) {
        Ok(crate::engine::BotTestPrepared::Immediate(Ok(v))) => Response::ok(req_id, v),
        Ok(crate::engine::BotTestPrepared::Immediate(Err(e))) => Response::err(req_id, e),
        Ok(crate::engine::BotTestPrepared::Async(job)) => {
            job.run_response_with_cancel(req_id, cancel)
        }
        Err(e) => Response::err(req_id, e),
    }
}

fn try_send_pool_task<T>(
    tx: Option<&SyncSender<T>>,
    task: T,
    req_id: u64,
    reply: &mpsc::Sender<Response>,
    queue_label: &str,
    retry_ms: u64,
    unavailable_label: &str,
) -> bool {
    let Some(tx) = tx else {
        let _ = reply.send(worker_unavailable_response(req_id, unavailable_label));
        return true;
    };
    match tx.try_send(task) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            let _ = reply.send(dispatch::server_busy_response(
                req_id,
                queue_label,
                retry_ms,
            ));
            true
        }
        Err(TrySendError::Disconnected(_)) => {
            let _ = reply.send(worker_unavailable_response(req_id, unavailable_label));
            true
        }
    }
}

fn worker_unavailable_response(req_id: u64, what: &str) -> Response {
    let mut err = ErrorInfo::new(
        "server_busy",
        format!("{what}只读工作线程当前不可用，请稍后重试"),
    );
    err.retry_after_ms = Some(1000);
    Response::err(req_id, err)
}

fn run_bot_models_task(
    cfg_path: &Path,
    req_id: u64,
    params: &serde_json::Map<String, Value>,
    cancel: CancelFlag,
) -> Response {
    if let Err(e) = crate::access_guard::check_op_access(cfg_path, Op::BotModels, params) {
        return Response::err(req_id, e);
    }
    let business_params = dispatch::params_without_client_origin(params);
    match BotModelsJob::prepare(cfg_path, business_params.as_ref()) {
        Ok(job) => job.run_response_with_cancel(req_id, cancel),
        Err(e) => Response::err(req_id, e),
    }
}

impl Drop for ReadPools {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;
    use wxlink_core::error::{Result as CoreResult, WxError};
    use wxlink_core::service::ReadBackend;
    use wxlink_ipc::{ErrorInfo, Request};

    struct GatedBackend {
        gate: Arc<(Mutex<bool>, Condvar)>,
        entered_tx: mpsc::Sender<()>,
    }

    impl ReadBackend for GatedBackend {
        fn call(&self, _op: &wxlink_core::payload_ipc::Op) -> CoreResult<Value> {
            let _ = self.entered_tx.send(());
            let (lock, cv) = &*self.gate;
            let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(8);
            while !*open {
                let now = Instant::now();
                if now >= deadline {
                    return Err(WxError::Other("测试闸门等待超时".into()));
                }
                let (g, _) = cv
                    .wait_timeout(open, deadline - now)
                    .map_err(|e| WxError::Other(format!("condvar: {e}")))?;
                open = g;
            }
            Ok(serde_json::json!({"results": [], "batch": []}))
        }

        fn mode(&self) -> &'static str {
            "test_gated_read"
        }
    }

    fn make_engine(tag: &str) -> (Engine, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-readpool-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("bot-config.toml");
        std::fs::write(&cfg, "targets = []\nallow = []\n").unwrap();
        let clients = Arc::new(Mutex::new(Vec::new()));
        (Engine::new(cfg, clients), dir)
    }

    fn make_pending(
        id: u64,
        op: Op,
        params: serde_json::Map<String, Value>,
    ) -> (Pending, mpsc::Receiver<Response>) {
        let (tx, rx) = mpsc::channel::<Response>();
        (
            Pending {
                client_id: 1,
                req: Request {
                    id,
                    v: PROTO_VERSION,
                    op: op.as_str().to_string(),
                    params,
                },
                reply: tx,
            },
            rx,
        )
    }

    fn open_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
        let (lock, cv) = &**gate;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }

    #[test]
    fn search_runs_on_worker_and_main_ping_stays_fast_while_backend_blocked() {
        let (mut engine, dir) = make_engine("offload");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let svc = Service::new(wxlink_core::service::Config::default()).with_read_backend(
            Arc::new(GatedBackend {
                gate: gate.clone(),
                entered_tx,
            }),
        );
        let mut pools = ReadPools::new(
            svc,
            engine.shared_cache(),
            engine.shared_image_key_cache(),
            engine.bot_test_runner(),
            engine.config_path().to_path_buf(),
        );

        let mut sp = serde_json::Map::new();
        sp.insert("keyword".into(), Value::String("abc".into()));
        let (p1, rx1) = make_pending(11, Op::Search, sp);
        let t0 = Instant::now();
        assert!(pools.try_dispatch(&p1));
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "投递本身必须非阻塞"
        );

        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("后台 worker 应在 3s 内进入慢查询（证明确实在 worker 而非调用线程执行）");
        assert!(rx1.try_recv().is_err(), "闸门未放行前不应有响应");

        // 后端被慢查询卡住时，主线程照常处理 Ping
        let ping = Request {
            id: 12,
            v: PROTO_VERSION,
            op: Op::Ping.as_str().to_string(),
            params: serde_json::Map::new(),
        };
        let tp = Instant::now();
        let r = dispatch::dispatch_from(&mut engine, &ping, None);
        assert!(r.ok);
        assert!(tp.elapsed() < Duration::from_millis(100));

        open_gate(&gate);
        let r1 = rx1
            .recv_timeout(Duration::from_secs(3))
            .expect("闸门放行后 worker 应回包");
        assert_eq!(r1.id, 11);
        assert!(r1.ok, "Search 空结果应成功: {r1:?}");

        pools.stop();
        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_queue_saturation_returns_server_busy_immediately_with_retry_after() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-readpool-busy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("bot-config.toml");
        std::fs::write(&cfg, "targets = []\nallow = []\n").unwrap();
        let engine = Engine::new(cfg, Arc::new(Mutex::new(Vec::new())));

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let svc = Service::new(wxlink_core::service::Config::default()).with_read_backend(
            Arc::new(GatedBackend {
                gate: gate.clone(),
                entered_tx,
            }),
        );
        let mut pools = ReadPools::new(
            svc,
            engine.shared_cache(),
            engine.shared_image_key_cache(),
            engine.bot_test_runner(),
            engine.config_path().to_path_buf(),
        );

        let mut rp = serde_json::Map::new();
        rp.insert("refresh".into(), Value::Bool(true));
        // 第 1 个占住唯一的批量 worker
        let (p1, _rx1) = make_pending(101, Op::Sessions, rp.clone());
        assert!(pools.try_dispatch(&p1));
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("批量 worker 应进入慢查询并停在闸门上");
        // 填满容量 2 的批量队列
        let (p2, _rx2) = make_pending(102, Op::Sessions, rp.clone());
        let (p3, _rx3) = make_pending(103, Op::Sessions, rp.clone());
        assert!(pools.try_dispatch(&p2));
        assert!(pools.try_dispatch(&p3));

        // 第 4 个必须立即收到 server_busy，不得阻塞也不得入队
        let (p4, rx4) = make_pending(104, Op::Sessions, rp.clone());
        let t0 = Instant::now();
        assert!(pools.try_dispatch(&p4));
        let r4 = rx4
            .recv_timeout(Duration::from_millis(500))
            .expect("队列满必须立即收到 server_busy 响应");
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(!r4.ok);
        let err: &ErrorInfo = r4.error.as_ref().expect("server_busy 错误体");
        assert_eq!(err.code, "server_busy");
        assert_eq!(err.retry_after_ms, Some(1000));

        open_gate(&gate);
        let t_stop = Instant::now();
        pools.stop();
        assert!(t_stop.elapsed() < Duration::from_secs(5), "停机必须有界");
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bot_test_validation_and_context_only_execute_on_worker() {
        let (engine, dir) = make_engine("bottest");
        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let (entered_tx, _entered_rx) = mpsc::channel();
        let svc = Service::new(wxlink_core::service::Config::default())
            .with_read_backend(Arc::new(GatedBackend { gate, entered_tx }));
        let mut pools = ReadPools::new(
            svc,
            engine.shared_cache(),
            engine.shared_image_key_cache(),
            engine.bot_test_runner(),
            engine.config_path().to_path_buf(),
        );

        let mut bad = serde_json::Map::new();
        bad.insert("text".into(), Value::String("hi".into()));
        bad.insert("mode".into(), Value::String("invalid_mode".into()));
        let (pb, rxb) = make_pending(201, Op::BotTest, bad);
        assert!(pools.try_dispatch(&pb));
        let rb = rxb.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!rb.ok);
        assert_eq!(
            rb.error.as_ref().map(|e| e.code.as_str()),
            Some("bad_params")
        );

        let mut co = serde_json::Map::new();
        co.insert("text".into(), Value::String("你好呀".into()));
        co.insert("mode".into(), Value::String("context_only".into()));
        let (pc, rxc) = make_pending(202, Op::BotTest, co);
        assert!(pools.try_dispatch(&pc));
        let rc = rxc.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(rc.ok, "context_only 应在 worker 正常完成: {rc:?}");
        let d = rc.data.unwrap();
        assert!(d["context"].is_object());
        assert!(d["messages_preview"].is_array());
        assert!(d["reply"].is_null());

        pools.stop();
        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disconnected_pool_workers_return_server_busy_without_main_thread_fallback() {
        let (engine, dir) = make_engine("disconnected");
        let mut pools = ReadPools::from_engine(&engine);
        pools.disconnect_receivers_for_tests();

        for (idx, op) in [
            Op::Read,
            Op::Search,
            Op::Tables,
            Op::Contacts,
            Op::Moments,
            Op::Favorites,
            Op::GroupMembers,
            Op::Sessions,
            Op::Backup,
            Op::BotTest,
            Op::BotModels,
        ]
        .into_iter()
        .enumerate()
        {
            let (p, rx) = make_pending(500 + idx as u64, op, serde_json::Map::new());
            let t0 = Instant::now();
            assert!(
                pools.try_dispatch(&p),
                "{op:?} 属于池接管 op，worker 全灭也必须视为已处理"
            );
            assert!(t0.elapsed() < Duration::from_millis(100), "投递不得阻塞");
            let r = rx
                .recv_timeout(Duration::from_millis(500))
                .expect("worker 断开必须立即回 server_busy");
            assert!(!r.ok);
            let err = r.error.expect("server_busy 错误体");
            assert_eq!(err.code, "server_busy");
            assert_eq!(err.retry_after_ms, Some(1000));
            assert!(
                err.message.contains("不可用"),
                "中文原因需说明线程不可用: {err:?}"
            );
        }

        // stop() 后发送端为 None 的未启动/已停机分支同样不得回落主线程。
        pools.stop();
        for op in [Op::Read, Op::BotTest, Op::BotModels] {
            let (p, rx) = make_pending(600, op, serde_json::Map::new());
            assert!(pools.try_dispatch(&p));
            let r = rx.recv_timeout(Duration::from_millis(500)).unwrap();
            assert_eq!(
                r.error.as_ref().map(|e| e.code.as_str()),
                Some("server_busy")
            );
        }

        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bot_models_queue_saturation_returns_server_busy_with_retry_1000() {
        let (tx, _rx_keep) = mpsc::sync_channel::<BotModelsTask>(1);
        assert!(tx
            .try_send(BotModelsTask {
                params: serde_json::Map::new(),
                req_id: 1,
                reply: mpsc::channel().0,
            })
            .is_ok());

        let (reply_tx, reply_rx) = mpsc::channel::<Response>();
        let dummy = BotModelsTask {
            params: serde_json::Map::new(),
            req_id: 901,
            reply: reply_tx.clone(),
        };
        let t0 = Instant::now();
        assert!(try_send_pool_task(
            Some(&tx),
            dummy,
            901,
            &reply_tx,
            "模型查询队列",
            1000,
            "模型目录查询",
        ));
        assert!(t0.elapsed() < Duration::from_millis(50));
        let r = reply_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        let err = r.error.expect("队列满错误体");
        assert_eq!(err.code, "server_busy");
        assert_eq!(err.retry_after_ms, Some(1000));
    }

    #[test]
    fn pool_workers_enforce_access_gate_once_without_bypass() {
        assert!(std::env::var_os("WXLINK_ACCESS_POLICY").is_none());
        assert!(std::env::var_os("WXLINK_ACCESS_AUDIT").is_none());
        let (engine, dir) = make_engine("gate");
        let policy_path = dir.join("access-policy.toml");
        let audit_path = wxlink_paths::access::access_audit_path(&policy_path);
        std::fs::write(
            &policy_path,
            "enabled = true\naudit_enabled = true\n[mcp]\nmanage_config = false\nread_contacts = false\n",
        )
        .unwrap();
        let mut pools = ReadPools::from_engine(&engine);

        let mut search_params = serde_json::Map::new();
        search_params.insert("keyword".into(), Value::String("secret_kw".into()));
        search_params.insert("client_origin".into(), Value::String("mcp".into()));
        let (p1, rx1) = make_pending(9001, Op::Search, search_params);
        assert!(pools.try_dispatch(&p1));
        let r1 = rx1.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!r1.ok);
        assert_eq!(
            r1.error.as_ref().map(|e| e.code.as_str()),
            Some("access_denied")
        );

        // BotTest 走池内专用任务通道：若漏 gate，缺 target 也会走参数/业务错误而非 access_denied
        let mut bt_params = serde_json::Map::new();
        bt_params.insert("text".into(), Value::String("ping".into()));
        bt_params.insert("client_origin".into(), Value::String("mcp".into()));
        let (p2, rx2) = make_pending(9002, Op::BotTest, bt_params);
        assert!(pools.try_dispatch(&p2));
        let r2 = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!r2.ok);
        assert_eq!(
            r2.error.as_ref().map(|e| e.code.as_str()),
            Some("access_denied")
        );

        // BotModels 同理（若漏 gate 会返回 action 非法的 bad_params）
        let mut bm_params = serde_json::Map::new();
        bm_params.insert("action".into(), Value::String("hack_everything".into()));
        bm_params.insert("client_origin".into(), Value::String("mcp".into()));
        let (p3, rx3) = make_pending(9003, Op::BotModels, bm_params);
        assert!(pools.try_dispatch(&p3));
        let r3 = rx3.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!r3.ok);
        assert_eq!(
            r3.error.as_ref().map(|e| e.code.as_str()),
            Some("access_denied")
        );

        // gui 未被禁 manage_config：带 client_origin="gui" 的 BotTest context_only 正常执行且参数解析不受干扰
        let mut gui_bt = serde_json::Map::new();
        gui_bt.insert("target".into(), Value::String("wxid_a".into()));
        gui_bt.insert("text".into(), Value::String("hi".into()));
        gui_bt.insert("mode".into(), Value::String("context_only".into()));
        gui_bt.insert("client_origin".into(), Value::String("gui".into()));
        let (p4, rx4) = make_pending(9004, Op::BotTest, gui_bt);
        assert!(pools.try_dispatch(&p4));
        let r4 = rx4.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            r4.ok,
            "gui 的 BotTest context_only 应正常通过 gate 并在 worker 完成: {r4:?}"
        );

        pools.stop();

        let entries = wxlink_paths::access::read_recent_audit(&audit_path, 20);
        assert_eq!(
            entries.len(),
            4,
            "每次池内请求恰好检查一次、写一条审计，不双写"
        );
        assert_eq!(entries[0].entry, "op:search");
        assert_eq!(entries[0].capability, "read_contacts");
        assert!(!entries[0].allowed && entries[0].code == "access_denied");
        assert_eq!(entries[1].entry, "op:bot_test");
        assert_eq!(entries[1].capability, "manage_config");
        assert!(!entries[1].allowed);
        assert_eq!(entries[2].entry, "op:bot_models");
        assert!(!entries[2].allowed);
        assert_eq!(entries[3].entry, "op:bot_test");
        assert_eq!(entries[3].principal, "gui");
        assert!(entries[3].allowed && entries[3].code == "ok");

        let raw = std::fs::read_to_string(&audit_path).unwrap();
        assert!(!raw.contains("secret_kw"), "审计不得记录搜索关键词");

        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
