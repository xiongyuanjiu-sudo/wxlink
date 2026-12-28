//! wxlink-engine —— 常驻服务：唯一的注入发起方。
//!
//! # 为什么需要这个进程
//!
//! 之前的结构里没有它：GUI 自己注入、MCP 自己注入、bot 自己注入。
//! 三者同时跑会出三个问题，第三个是致命的：
//!
//! 1. 注入次数 x3（每次都要重新 LoadLibrary 一个 DLL 副本）
//! 2. 各维护一份会话缓存，界面上的数据互相矛盾
//! 3. **各跑一个监视线程 → 同一条消息被回复三次**
//!
//! 所以把注入能力收敛到一个进程，其他进程通过命名管道向它要数据。
//!
//! # 进程拓扑
//!
//! ```text
//! ┌────────────┐   ┌────────────┐   ┌────────────┐
//! │ wxlink-gui │   │ wxlink-cli │   │ AI 客户端   │
//! └─────┬──────┘   └─────┬──────┘   └─────┬──────┘
//!       │ 命名管道        │ 命名管道        │ stdio
//!       └────────┬───────┘                │ (未来:
//!                ▼                        │  MCP 也接
//!       ┌────────────────┐                │  同一个
//!       │ wxlink-engine  │◄───────────────┘  engine)
//!       │                │
//!       │ ├ Engine 状态   │
//!       │ ├ 监视线程      │
//!       │ ├ 自动回复      │
//!       │ └ 事件广播      │
//!       └───────┬────────┘
//!               │ 注入 (INJECT_LOCK 串行)
//!               ▼
//!         Weixin.exe 里的 wxlink_payload.dll
//! ```
//!
//! # 线程模型
//!
//! | 线程 | 职责 |
//! |---|---|
//! | 主线程 | 持有 Engine；处理有界请求队列（每轮上限 32 条）+ 监控通道 + accept + 串行写门控 |
//! | 交互读 worker x2 | 后台执行 Read / Search / Tables / 普通 Sessions（容量 32 队列） |
//! | 批量读 worker x1 | 后台执行 Backup / refresh=true Sessions（容量 2 队列） |
//! | 试算 worker x2 | 后台执行 BotTest 的历史/图片准备与模型调用（容量 4 队列） |
//! | 模型查询 worker x2 | 后台执行 BotModels 参数读取与 HTTP 拉取（容量 4 队列） |
//! | 连接线程 x N | 只做 recv/send，向容量 256 的主通道 `try_send` 投递 |
//! | 监视线程 | 轮询微信消息表，新消息 -> 通道给主线程 |
//!
//! # 为什么 Engine 只能主线程碰
//!
//! Engine 里有会话缓存和 BotRuntime，都是可变状态。
//! 如果每个连接线程各持一份，就会出现「GUI 看到的会话列表
//! 和实际不一致」「bot 被启动两次」这类问题。
//!
//! 而且注入本来就是串行的（core 里有 INJECT_LOCK），
//! 并发处理请求只会让它们互相排队，还多出一堆锁和竞态。
//!
//! 所以设计成：**主线程独占 Engine 可变状态**；只读重 I/O 用 `Service` 克隆与共享缓存锁放到后台 worker。
//! 连接线程用 `try_send` 塞进容量 256 的有界通道（满则立即回 `server_busy` + `retry_after_ms`，绝不挂死）；
//! 主线程把只读请求 `try_send` 进有界 `read_pool`（满同样立即回 `server_busy`），每轮最多处理 32 个主线程请求，
//! 确保慢查询/洪峰期间监控泵、bot 投递泵、热重载和轻量状态请求照常运转。

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};

use wxlink_engine::{events::Output, Monitor};
use wxlink_ipc::pipe::{Connection, PipeServer};
use wxlink_ipc::{event, Event, Op, Request, Response};

mod access_guard;
mod dispatch;
mod engine;
mod ext_read;
mod read_pool;
mod wechat_source;

use engine::{next_client_id, Broadcaster, ClientHandle, Engine, WatchCmd};

/// 主请求通道容量上限（超过立即回 `server_busy` 背压，不无界吃内存也不挂死连接线程）。
const REQUEST_QUEUE_CAP: usize = 256;
/// 单个客户端广播事件有界队列：慢消费者积压超过该上限立即摘除，绝不无界吃内存。
const CLIENT_EVENT_QUEUE_CAP: usize = 256;
/// 在线客户端连接数硬上限：每个连接需读/事件写/响应写线程，不设上限会被连接洪峰拖垮。
const MAX_CLIENT_CONNECTIONS: usize = 128;
/// 主循环单轮最多处理的主线程请求数（防持续请求洪峰饿死监控/热重载/bot 投递泵）。
const MAX_REQUESTS_PER_TICK: usize = 32;

/// 连接线程 -> 主线程的一个请求（也可被主线程转交只读 worker 后直接回包）。
pub(crate) struct Pending {
    /// 哪个连接发来的（用于日志）
    pub(crate) client_id: u64,
    pub(crate) req: Request,
    /// 处理完后把响应塞回这里（可能是主线程，也可能是后台只读/试算 worker）
    pub(crate) reply: Sender<Response>,
}

/// 带主循环唤醒信号的请求投递器。
///
/// 主循环平时睡在 `wake_rx.recv_timeout(20ms)` 上（20ms 兼任 bot 投递泵与新连接收取节拍）。
/// 没有唤醒信号时，客户端请求到达只能等下一次 20ms 超时，实测 `ping` 纯排队延迟中位数就占掉 10ms。
/// 这里只在 `try_send` 真正入队成功时发一个无界唤醒令牌（`send` 永不阻塞连接线程），让主循环立刻醒。
#[derive(Clone)]
struct RequestTx {
    inner: SyncSender<Pending>,
    wake: Sender<()>,
}

impl RequestTx {
    fn try_send(&self, item: Pending) -> Result<(), TrySendError<Pending>> {
        match self.inner.try_send(item) {
            Ok(()) => {
                let _ = self.wake.send(());
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

/// 把 Engine 产出的共享事件统一广播给所有在线客户端（`message` / `decision`）。
fn broadcast_outputs(broadcaster: &Broadcaster, outputs: Vec<Output>) {
    for output in outputs {
        broadcaster.send(match output {
            Output::Message(body) => Event::new(event::MESSAGE, body),
            Output::Decision(body) => Event::new(event::DECISION, body),
        });
    }
}

fn main() {
    // ★ 第一件事：装崩溃 hook。
    //
    // # 为什么必须最先
    //
    // release 是 `panic = "abort"` —— 任何 panic 都是 __fastfail（0xC0000409），
    // 而 engine 被 GUI 拉起时 stdout/stderr 都是 null，
    // **崩溃后一个字节的现场都不留**。
    //
    // 2026-11-12 00:03 就是这样：只知道它崩了，不知道崩在哪。
    // 现在会写 %TEMP%\wxlink-crash-engine-<pid>.txt。
    wxlink_ipc::crash::install_panic_hook("engine");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
        return;
    }

    let cfg_path = wxlink_assistant::paths::startup_config(&args).unwrap_or_else(|e| {
        eprintln!("配置路径错误：{e}");
        std::process::exit(2);
    });

    println!("=== wxlink-engine ===");
    println!("版本:   {}", env!("CARGO_PKG_VERSION"));
    println!("协议:   v{}", wxlink_ipc::PROTO_VERSION);
    println!("配置:   {}", cfg_path.display());
    let pipe_name = wxlink_ipc::pipe::active_pipe_name();
    println!("管道:   {pipe_name}");
    println!();

    if let Err(e) = run(cfg_path) {
        eprintln!("致命错误: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    println!("wxlink-engine —— 微信连接器的常驻服务");
    println!();
    println!("用法: wxlink-engine [--config <路径> | --use-runtime | --data-dir <目录>]");
    println!();
    println!("这个进程是唯一会注入微信的进程。GUI / CLI / AI 客户端");
    println!("都通过命名管道跟它通信，所以它们可以同时开。");
    println!();
    println!("配合使用:");
    println!("  wxlink-gui     桌面界面（会自动拉起本进程）");
    println!("  wxlink-mcp     MCP 服务器");
}

fn run(cfg_path: PathBuf) -> Result<(), String> {
    let _ = wxlink_core::live_read::cleanup_stale_snapshot_dirs_now();
    let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
    let broadcaster = Broadcaster::new(clients.clone());

    // 请求路由：连接线程 -> 主线程。
    let (req_inner_tx, req_rx) = mpsc::sync_channel::<Pending>(REQUEST_QUEUE_CAP);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let req_tx = RequestTx {
        inner: req_inner_tx,
        wake: wake_tx,
    };

    // 监控控制命令：Engine（协议请求）-> 主循环（真正启停线程）。
    let (watch_cmd_tx, watch_cmd_rx) = mpsc::channel::<engine::WatchCmd>();

    let mut engine = Engine::new(cfg_path.clone(), clients.clone());
    let mut read_pools = read_pool::ReadPools::from_engine(&engine);
    let watch_svc = engine.read_service();
    // 跨 Watcher 重建共享的游标表：并集变化重建监视线程时，仍在监控的表不丢空窗消息。
    let shared_cursors = wxlink_core::watch::new_shared_cursors();
    let mut monitor = Monitor::new(move |targets, tx| {
        wechat_source::start_with_cursors(watch_svc.clone(), targets, shared_cursors.clone(), tx)
    });
    engine.attach_watch_cmd(watch_cmd_tx.clone());
    // 启动时先做一次版本护栏检查：如果微信已经被升级到没有 profile 的版本，
    // 在自动恢复 bot 之前就暂停，避免一上来就对着错误 RVA 发消息。
    engine.refresh_dll_guard();

    let mut watcher = wxlink_assistant::ConfigWatcher::new(cfg_path.clone());

    // 监视线程自动重建的退避状态。
    //
    // `attempts` 在重建成功后归零，所以「偶发一次崩溃」不会累积到放弃阈值。
    let mut watch_revive_attempts: u32 = 0;
    let mut watch_revive_delay = std::time::Duration::from_secs(1);
    let mut last_watch_revive = std::time::Instant::now();

    // 单实例保护：已有 engine 在跑时不要重复启动。
    //
    // # 为什么必须查
    //
    // 用户很容易双击两次，或者 GUI 自动拉起一个、用户又手动开一个。
    // 两个 engine 同时跑会导致：
    //
    // - 两个都跑监视线程 → **同一条消息被回复两次**
    // - 两个都注入 → 每次注入重新 LoadLibrary，白耗 1 秒
    // - 两个抢同一个管道名 → 客户端连到哪个不确定
    //
    // 前两条是真正的故障，不只是"浪费"。
    //
    // # 为什么不直接退出
    //
    // 有 GUI 的场景下，用户点「重连」时 engine 可能已经在跑，
    // GUI 又会尝试拉起。直接退出会让用户困惑「我点了没反应」。
    // 所以给明确提示，退出码 0（不是错误，是"已经满足"）。
    if wxlink_ipc::pipe::probe_existing() {
        println!("已有一个 wxlink-engine 在运行，无需重复启动。");
        println!();
        println!("如果要重启或升级，请先用 `wxlink engine stop`（或 `wxlink-ctl shutdown`）正常停止正在运行的 engine。");
        return Ok(());
    }

    // 测试可以用 WXLINK_TEST_PIPE 覆盖管道名。
    //
    // # 为什么需要这个口子
    //
    // 端到端测试要 spawn 真实的 engine 子进程，但默认管道名
    // 由用户名哈希算出来 —— 多个测试会抢同一个名字，
    // 而且会和开发者正在跑的 engine 冲突。
    //
    // 只认环境变量，不认命令行参数：环境变量不会被误传，
    // 也方便测试框架统一设置。
    let pipe_name = wxlink_ipc::pipe::active_pipe_name();
    let srv = PipeServer::bind_named(&pipe_name).map_err(|e| format!("创建管道失败: {e}"))?;
    let stop = srv.stop_handle();
    engine.attach_shutdown(stop.clone());

    // accept 在独立线程里跑，连接从这里出来。
    // 理由见下面主循环第 4 步的注释。
    let conn_rx = srv.accept_loop();

    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            wait_for_ctrlc();
            stop.store(true, Ordering::SeqCst);
        });
    }

    // ★ 常驻注入：按配置在「服务可用」之后立刻建立。
    //
    // # 为什么放在 auto_restore 之前
    //
    // `auto_restore` 会拉起 bot 和监控，而监控每轮都在查库。
    // 如果常驻还没建立，那之前每一轮监控都是一次完整注入（120ms+）。
    // 先建立常驻，后面所有查询就都是「写文件 -> 泵线程处理」。
    //
    // # 为什么读配置失败时按「关闭」处理
    //
    // 安全方向：常驻是一个新机制，配置读不出来时宁可退回单次注入
    // （旧行为，已知可靠），也不要凭猜测打开。
    let want_resident = load_resident_flag(&cfg_path).unwrap_or(false);
    match engine.apply_resident(want_resident) {
        Some(true) => println!("[常驻注入] 已启用，之后的操作不再重复注入"),
        Some(false) => println!("[常驻注入] 已关闭，每次操作注入一次"),
        None => {}
    }

    // ★ 自动恢复自动回复。
    //
    // # 为什么必须在「服务可用」之后立刻做
    //
    // engine 会被 GUI 自动重拉（gui/net.rs 的 relaunch_delay）。
    // 但重拉回来的是干净进程 —— 不做这一步，恢复出来的服务会是
    // 「引擎连上了、微信也在，但一条消息都不回」。
    //
    // 2026-11-12 00:03 的事故就是这个形态：崩溃后所有界面指标正常，
    // 唯独没有任何回复行为，而且不会自己好。
    if engine.auto_restore() {
        println!("[自动恢复] 自动回复已启动（live 状态从上次恢复）");
    }

    println!("等待客户端连接... (Ctrl+C 退出)");
    println!();

    let mut last_config_poll = std::time::Instant::now() - std::time::Duration::from_secs(1);
    // Weixin.dll 版本护栏轮询：每秒最多一次；稳定时只 stat，不重读 12MB。
    let mut last_dll_poll = std::time::Instant::now();

    'main_loop: loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }

        // ─── 1. 把排队的请求全部处理完 ───
        //
        // 这里是 Engine 唯一被可变借用的地方。每轮最多处理 32 条，防请求洪峰饿死监控与 bot 泵。
        for _ in 0..MAX_REQUESTS_PER_TICK {
            let Ok(p) = req_rx.try_recv() else { break };
            // 只读查询/备份/沙盒试算/模型目录查询整体交给后台有界池；
            // 队列满或 worker 断开时池内均已回 server_busy 并返回 true，绝不回落主线程同步执行。
            if read_pools.try_dispatch(&p) {
                broadcast_outputs(&broadcaster, engine.drain_bot_io());
                if stop.load(Ordering::SeqCst) {
                    break 'main_loop;
                }
                continue;
            }
            let is_config_set = p.req.op == Op::ConfigSet.as_str();
            let resp = dispatch::dispatch_from(&mut engine, &p.req, Some(p.client_id));
            if is_config_set
                && resp.ok
                && resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("saved"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            {
                // config_set 内部已经完成热重载并生效；把 watcher 基线推进到当前磁盘指纹，
                // 防止下一次 poll 把同一次修改再重载一遍（含重复重启常驻/监控）。
                watcher.ack();
            }
            if p.reply.send(resp).is_err() {
                tracing::debug!("客户端 #{} 处理期间断开", p.client_id);
            }
            broadcast_outputs(&broadcaster, engine.drain_bot_io());
            if stop.load(Ordering::SeqCst) {
                break 'main_loop;
            }
        }

        // 清理已断开连接名下的具名订阅（检查订阅当前属主，重连夺回属主的订阅不受影响）。
        {
            let active_ids: Vec<u64> = {
                let g = match clients.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                g.iter().map(|c| c.id).collect()
            };
            engine.prune_disconnected_watch_clients(&active_ids);
        }

        // ─── 2. 处理监视线程报上来的消息 ───
        // 监控洪峰单轮最多消费 256 条且限 20ms 预算，剩余消息留在队列下轮继续，防饿死状态与 bot 泵。
        monitor.drain_bounded(256, std::time::Duration::from_millis(20), |msg| {
            engine.process_event(&msg, |output| {
                broadcaster.send(match output {
                    Output::Message(body) => Event::new(event::MESSAGE, body),
                    Output::Decision(body) => Event::new(event::DECISION, body),
                });
            });
        });
        broadcast_outputs(&broadcaster, engine.drain_bot_io());
        broadcast_outputs(&broadcaster, engine.run_recall_diff_tick());
        broadcast_outputs(&broadcaster, engine.run_recall_guard_tick());

        // ─── 2b. 执行协议来的监控控制命令 ───
        //
        // 这里才真正 spawn/stop 监视线程。Engine 只发意图。
        if let Some(targets) = drain_latest_watch_targets(&watch_cmd_rx) {
            let count = targets.len();
            let flag = watch_status(monitor.restart(&targets), count);
            // 把线程的存活标志交给 Engine，否则 Engine 手里的 alive 还是上一代线程的标志。
            engine.set_watch_alive_flag(flag);
        }

        // ─── 2c. 监视线程意外死亡 → 自动重建 ───
        //
        // # 为什么必须有这一步
        //
        // 2026-11-12 的事故：监视线程 11:40 因为连续失败 60 轮退出，
        // 之后引擎空跑 7 小时。**没有这一步的话，线程死了就永远死了** ——
        // 用户得自己发现「怎么不回消息了」再来手动点一次启动。
        //
        // 判据用 Engine 的真实状态（`watch_status().running`），
        // 它已经是「意图 AND 线程活着」。所以这里只处理一种情况：
        // 用户要它跑（running 意图为 true）但线程死了。
        //
        // # 为什么重启有上限
        //
        // 如果微信本身出了问题（比如 SEH 访问违例那个），
        // 线程起来扫描一次就死 —— 无限重启会变成**忙循环**，
        // 每秒注入一次，反而把微信拖死。所以按退避重试，连续失败
        // 到一定次数就放弃并明确报错，让用户看到「监控挂了」。
        if engine.watch_should_restart() {
            let now = std::time::Instant::now();
            if now.duration_since(last_watch_revive) >= watch_revive_delay {
                let targets = engine.watch_targets();
                if watch_revive_attempts == 0 {
                    println!("[监控] 检测到监视线程已退出，正在重建...");
                }
                let flag = watch_status(monitor.restart(&targets), targets.len());
                let ok = monitor.is_running();
                engine.set_watch_alive_flag(flag);

                if ok {
                    println!("[监控] 已自动重建");
                    watch_revive_attempts = 0;
                    last_watch_revive = now;
                } else {
                    watch_revive_attempts += 1;
                    // 1s -> 2s -> 4s -> ... 封顶 60s
                    watch_revive_delay = std::time::Duration::from_secs(
                        (1u64 << watch_revive_attempts.min(6)).min(60),
                    );
                    last_watch_revive = now;
                    if watch_revive_attempts >= MAX_WATCH_REVIVE_ATTEMPTS {
                        tracing::error!(
                            "监控连续 {} 次重建失败，停止尝试。\
                             监控停摆意味着 bot 收不到任何消息 —— \
                             请检查微信是否正常，然后重启 engine。",
                            watch_revive_attempts
                        );
                        println!(
                            "[监控] 重建失败 {} 次，已停止尝试。bot 现在收不到消息！",
                            watch_revive_attempts
                        );
                        // 放弃自动重建意图（不动订阅表），否则 watch_should_restart 会一直为真。
                        engine.give_up_watch_revive();
                        watch_revive_attempts = 0;
                        watch_revive_delay = std::time::Duration::from_secs(1);
                    }
                }
            }
        }

        // ─── 3. 配置热重载（每 500ms 最多轮询一次，减少 50ms 唤醒时的频繁 stat/hash）───
        if last_config_poll.elapsed() >= std::time::Duration::from_millis(500) {
            last_config_poll = std::time::Instant::now();
            if watcher.poll() {
                match engine.reload_config_with_meta() {
                    Ok((changes, targets, want_resident)) => {
                        if !changes.is_empty() {
                            println!("[热重载] 配置已生效:");
                            for c in &changes {
                                println!("    - {c}");
                            }
                        }

                        // 常驻开关与 bot 订阅统一走 Engine（WatchHub 只在并集变化时才重启底层监控，
                        // 且 bot 停止时热重载改 targets 不会把监控拉活）。
                        match engine.apply_config_runtime_effects(targets, want_resident) {
                            Some(true) => println!("[热重载] 常驻注入已启用"),
                            Some(false) => println!("[热重载] 常驻注入已关闭"),
                            None => {}
                        }
                    }
                    // 配置写错绝不停服务（用户可能存了半成品）
                    Err(e) => println!("[热重载] 配置有错，继续用旧配置: {e}"),
                }
                watcher.ack();
            }
        }

        // ─── 3b. Weixin.dll 版本护栏（每秒最多一次）───
        //
        // 微信会自动升级并重启，旧 profile 的 RVA 随即全部失效。
        // 这里只负责「发现并暂停」；真正注入前 core 仍会做一次精确校验。
        if last_dll_poll.elapsed() >= std::time::Duration::from_millis(1000) {
            last_dll_poll = std::time::Instant::now();
            engine.refresh_dll_guard();
        }

        // ─── 4. 收新连接（最多等 20ms）───
        //
        // 20ms 上限同时兼任 bot 投递泵唤醒节拍：BotSupervisor 的投递 worker 把 ReplyJob 发到
        // bot_reply_rx 后最多等 20ms 就能被主线程执行（LLM 本身不在这条线程上跑，主线程绝大多数时间
        // 只是睡在这 20ms 上，空转唤醒 50 次/秒的 CPU 开销可忽略）。
        //
        // ★ 关键：**不能**直接调 srv.accept()。
        //
        // ConnectNamedPipe 是阻塞的，没有客户端时永远不返回。
        // 在主循环里直接调它，上面三步（处理请求、处理消息、热重载）
        // 就永远执行不到了 —— 客户端连上后主线程卡在等第二个连接，
        // 第一个客户端的请求永远得不到响应。
        //
        // 我第一次跑端到端测试就是卡在这里：连上了、发了请求、
        // 没有任何响应、也不报错，测试超时。
        //
        // 正确做法：accept 在独立线程里跑，这里从 channel 取。
        //
        // 睡在 wake_rx 上：任何连接线程把请求放进 req_rx 都会立刻唤醒主循环（<1ms），
        // 不再等满 20ms 超时才看 req_rx。超时后顺带把攒下的新连接一次性收掉（每轮上限 16 个防洪峰）。
        let _ = wake_rx.recv_timeout(std::time::Duration::from_millis(20));
        for _ in 0..16 {
            match conn_rx.try_recv() {
                Ok(Ok(conn)) => {
                    let active = match clients.lock() {
                        Ok(g) => g.len(),
                        Err(p) => p.into_inner().len(),
                    };
                    if active >= MAX_CLIENT_CONNECTIONS {
                        drop(conn);
                        warn_client_limit_throttled(active);
                        continue;
                    }
                    let id = next_client_id();
                    println!("[连接] 客户端 #{id} 已接入");
                    spawn_client(conn, id, clients.clone(), req_tx.clone());
                }
                Ok(Err(e)) => {
                    tracing::warn!("accept 失败: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    tracing::error!("accept 线程已退出，engine 停止");
                    break 'main_loop;
                }
            }
        }

        // 超时唤醒或新连接接入后都顺带泵一次 bot 投递与 decision 事件，确保最坏 20ms 内响应。
        broadcast_outputs(&broadcaster, engine.drain_bot_io());
    }

    println!();
    println!("正在停止...");

    // 先停只读/试算 worker 池（关闭有界队列并有限 join），让它们释放共享的 Service 与快照借用。
    read_pools.stop();

    // 先停监视线程再卸常驻 DLL：防止监视线程下一轮扫到 resident 标志仍然在，
    // 在我们卸载完毕的瞬间又重新注入一遍 payload DLL。
    monitor.stop();
    engine.shutdown_cleanup();

    if let Some(false) = engine.apply_resident(false) {
        println!("[常驻注入] 已卸载")
    }
    Ok(())
}

/// 监视线程重建最多尝试几次就放弃。
///
/// # 为什么要有上限
///
/// 微信环境坏掉时（SEH 访问违例那个事故），线程起来扫一次就死。
/// 无限重建 = 每秒注入一次，**反而会把微信拖死**。
/// 6 次按退避算是 1+2+4+8+16+32 ≈ 63 秒，足够判断是不是暂时性故障。
const MAX_WATCH_REVIVE_ATTEMPTS: u32 = 6;

/// 排空监控控制通道只保留最后一次目标状态：连续改订阅时旧中间态无需逐个停启监视线程。
fn drain_latest_watch_targets(rx: &mpsc::Receiver<WatchCmd>) -> Option<Vec<String>> {
    let mut latest = None;
    while let Ok(cmd) = rx.try_recv() {
        let WatchCmd::Restart(targets) = cmd;
        latest = Some(targets);
    }
    latest
}

/// 连接数触顶时节流告警（10s 最多一条），防恶意/异常连接洪峰把日志盘刷满。
fn warn_client_limit_throttled(active: usize) {
    static LAST_WARN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut g = LAST_WARN.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref()
        .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(10))
    {
        *g = Some(std::time::Instant::now());
        tracing::warn!(
            active_clients = active,
            max_clients = MAX_CLIENT_CONNECTIONS,
            "在线客户端连接数已达上限，丢弃新连接以保护 engine 线程资源"
        );
    }
}

/// 启动失败时清空旧存活标志，主循环按原有退避策略重试。
fn watch_status(
    result: Result<Option<Arc<std::sync::atomic::AtomicBool>>, String>,
    count: usize,
) -> Option<Arc<std::sync::atomic::AtomicBool>> {
    match result {
        Ok(Some(flag)) => {
            println!("[监控] 已启动，监视 {count} 个会话");
            Some(flag)
        }
        Ok(None) => {
            println!("[监控] 配置里没有 targets，不启动监控");
            None
        }
        Err(e) => {
            println!("[监控] 启动失败: {e}");
            None
        }
    }
}

/// 读配置里的 `resident` 开关。
///
/// 读不出来时调用方按 `false`（关闭常驻）处理，这是安全方向。
fn load_resident_flag(path: &std::path::Path) -> Option<bool> {
    wxlink_assistant::BotConfig::load_host(path)
        .ok()
        .map(|c| c.resident)
}

/// 一个客户端连接的处理线程。
///
/// # 职责边界
///
/// 这里**只做 I/O**：recv 请求 -> 塞给主线程 -> 等响应 -> send 回去。
/// 同时把广播来的事件也发出去。
///
/// 不碰 Engine —— 见文件头的说明。
fn spawn_client(
    conn: Connection,
    id: u64,
    clients: Arc<Mutex<Vec<ClientHandle>>>,
    req_tx: RequestTx,
) {
    let (ev_tx, ev_rx) = mpsc::sync_channel::<std::sync::Arc<str>>(CLIENT_EVENT_QUEUE_CAP);

    {
        let mut g = match clients.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.push(ClientHandle { id, tx: ev_tx });
    }

    let thread_clients = clients.clone();
    // ★ 这里**不能 expect**。
    //
    // # 踩过的事故：engine 整个 abort
    //
    // 原来写的是 `.expect("spawn client thread")`。跑在**主线程**上，
    // 而 release 构建是 `panic = "abort"`（见 Cargo.toml）——
    // panic 不是退一层调用栈，是直接 `__fastfail` 干掉整个进程。
    //
    // 实测 00:03:22 engine 崩溃，事件日志：0xc0000409（= __fastfail）。
    // 那一刻只是「某个客户端连接建立时线程没 spaw 出来」（句柄/内存紧张），
    // 结果整套服务——GUI、bot、监控——全部停摆，而且没有任何提示。
    //
    // 正确做法：spawn 失败只影响这一个连接，engine 必须活下去。
    if let Err(e) = std::thread::Builder::new()
        .name(format!("client-{id}"))
        .spawn(move || client_loop(conn, id, ev_rx, req_tx, thread_clients))
    {
        tracing::error!("[{id}] 建连接线程失败: {e} —— 只断开这一个连接，engine 继续跑");
        // 把刚注册进去的客户端记录摘掉，否则广播会朝一个死掉的通道发。
        if let Ok(mut g) = clients.lock() {
            g.retain(|c| c.id != id);
        }
    }
}

/// 连接主循环。
///
/// # 结构：读线程 + 写线程，共享**一个**句柄 + 一把锁
///
/// 这里踩过一个真实的坑：最初用 `conn.try_clone()` 拆出读句柄和写句柄，
/// 让读线程读、写线程写。**那个方案会丢帧。**
///
/// 复现：同一连接上第二个请求永久挂住，客户端侧 engine 根本没收到。
/// 对照实验证明单句柄串行连发 5 个请求全部成功。
/// 详见 `wxlink_ipc::pipe::Connection::try_clone` 的文档和 docs/LESSONS.md。
///
/// 所以改成：`Arc<Mutex<Connection>>`，读写各拿锁。
/// 代价是读写不能真并发 —— 对这个协议完全够用（低频交互）。
///
/// # 为什么读是先 frame_ready_to_recv 探测再拿锁读
///
/// 如果在锁里做阻塞 `recv`，写线程（发推送事件）会**永远拿不到锁**，
/// 事件全部积压。所以读线程用 `frame_ready_to_recv()` 探测整帧到齐：
/// 半帧或没有数据就放锁短睡 1~2ms（客户端发半帧停住也不会持锁卡死写线程），
/// 整帧就绪才拿锁真读。响应由独立 `resp_writer` 线程写出，读循环不 `rx.recv()` 同步等回包。
fn client_loop(
    conn: Connection,
    id: u64,
    ev_rx: Receiver<std::sync::Arc<str>>,
    req_tx: RequestTx,
    clients: Arc<Mutex<Vec<ClientHandle>>>,
) {
    let conn = std::sync::Arc::new(Mutex::new(conn));

    // 写线程：把广播事件发给客户端。
    //
    // 它和读线程抢同一把锁，但每次只持有 send 的那一小会儿。
    let w_conn = conn.clone();
    let writer = std::thread::Builder::new()
        .name(format!("client-{id}-w"))
        .spawn(move || {
            // 广播侧已统一序列化成 Arc<str>，这里直接写字符串，不再每个客户端重复序列化。
            for s in ev_rx {
                let mut g = match w_conn.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if g.send(s.as_ref()).is_err() {
                    break;
                }
                drop(g);
            }
        })
        .ok();

    // 响应写线程：与事件写线程共用 `conn` 互斥锁，每帧 `send` 原子拿锁，字节流不会交错。
    // 读循环只把请求塞进主通道、带上 `resp_tx` 克隆就直接读下一帧；谁先算完谁先回（GUI 按 `id` 对账）。
    let (resp_tx, resp_rx) = mpsc::channel::<Response>();
    let w2_conn = conn.clone();
    let resp_writer = std::thread::Builder::new()
        .name(format!("client-{id}-rw"))
        .spawn(move || {
            for resp in resp_rx {
                let s = match serde_json::to_string(&resp) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("[{id}] 响应序列化失败: {e}");
                        continue;
                    }
                };
                let mut g = match w2_conn.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if g.send(&s).is_err() {
                    break;
                }
            }
        })
        .ok();

    // 读线程（本线程）：处理请求。空闲时 1ms->2ms 封顶短睡，兼顾低延迟与低 PeekNamedPipe 频率。
    let mut idle_ms = 1u64;
    'outer: loop {
        // ─── 第一阶段：探测整帧是否到齐（不阻塞、不消费，快速放锁）───
        let has = {
            let g = match conn.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            match g.frame_ready_to_recv() {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!("[{id}] 连接探测失败: {e}");
                    break 'outer;
                }
            }
        };

        if !has {
            std::thread::sleep(std::time::Duration::from_millis(idle_ms));
            idle_ms = (idle_ms + 1).min(2);
            continue;
        }
        idle_ms = 1;

        // ─── 第二阶段：拿锁读一帧，读完立刻放锁 ───
        let text = {
            let mut g = match conn.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            match g.recv() {
                Ok(Some(t)) => t,
                Ok(None) => {
                    tracing::info!("[{id}] 客户端正常断开");
                    drop(g);
                    break 'outer;
                }
                Err(e) => {
                    tracing::info!("[{id}] 连接错误: {e}");
                    drop(g);
                    break 'outer;
                }
            }
        };

        let req: Request = match serde_json::from_str(&text) {
            Ok(r) => r,
            Err(e) => {
                // 请求解析失败：回一个错误，但**不断开连接** ——
                // 客户端可能只是发了个坏包，之后还能用。
                send_one(
                    &conn,
                    id,
                    &Response::err(
                        0,
                        wxlink_ipc::ErrorInfo::new("bad_params", format!("请求格式错误: {e}")),
                    ),
                );
                continue;
            }
        };

        // 交给主线程/只读池异步处理，回包由 `resp_writer` 线程写回。
        // 协议帧自带 `req.id` 且响应回显同一 `id`，客户端按 id 匹配即可，无需读循环串行干等。
        match req_tx.try_send(Pending {
            client_id: id,
            req,
            reply: resp_tx.clone(),
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(p)) => {
                // 主循环队列积压满：立即回 server_busy 让客户端按 retry_after_ms 退避，
                // 本连接保持可用，绝不阻塞连接线程或断开连接。
                let resp = dispatch::server_busy_response(p.req.id, "engine 请求队列", 500);
                if !send_one(&conn, id, &resp) {
                    break 'outer;
                }
                continue 'outer;
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::error!("[{id}] 主线程已退出");
                break 'outer;
            }
        }
    }
    drop(resp_tx);

    // 连接结束了：从广播表里摘掉自己，让 ev_tx 被丢弃、写线程退出。
    //
    // 不 join 写线程 —— 它可能正阻塞在 send 上，join 会卡住本线程。
    // 摘掉之后 ev_rx 会关闭，它的 for 循环自然结束。
    {
        let mut g = match clients.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.retain(|c| c.id != id);
    }
    drop(writer);
    drop(resp_writer);
}

/// 发一帧出去。返回 false 表示连接已断。
fn send_one(conn: &Arc<Mutex<Connection>>, id: u64, resp: &Response) -> bool {
    let s = match serde_json::to_string(resp) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("[{id}] 响应序列化失败: {e}");
            return true; // 序列化失败不算断线
        }
    };
    let mut g = match conn.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if g.send(&s).is_err() {
        tracing::info!("[{id}] 写响应失败，连接已断");
        return false;
    }
    true
}

/// 等待 Ctrl+C。
#[cfg(windows)]
fn wait_for_ctrlc() {
    use windows::Win32::Foundation::{BOOL, TRUE};
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    static TX: std::sync::OnceLock<Sender<()>> = std::sync::OnceLock::new();

    unsafe extern "system" fn handler(_t: u32) -> BOOL {
        if let Some(tx) = TX.get() {
            let _ = tx.send(());
        }
        TRUE
    }

    let (tx, rx) = mpsc::channel();
    let _ = TX.set(tx);

    unsafe {
        if SetConsoleCtrlHandler(Some(handler), true).is_err() {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
    }

    let _ = rx.recv();
}

#[cfg(not(windows))]
fn wait_for_ctrlc() {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod request_wake_tests {
    #[test]
    fn request_tx_wakes_main_loop_only_on_successful_enqueue() {
        use super::*;
        let (inner_tx, inner_rx) = mpsc::sync_channel::<Pending>(1);
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let rtx = RequestTx {
            inner: inner_tx,
            wake: wake_tx,
        };
        let mk = |id: u64| Pending {
            client_id: 1,
            req: Request {
                id,
                v: wxlink_ipc::PROTO_VERSION,
                op: "ping".to_string(),
                params: serde_json::Map::new(),
            },
            reply: mpsc::channel::<Response>().0,
        };
        rtx.try_send(mk(1)).expect("首次入队应成功");
        assert!(
            wake_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_ok(),
            "入队成功必须立即发唤醒令牌"
        );
        assert!(inner_rx.try_recv().is_ok());
        assert!(
            wake_rx.try_recv().is_err(),
            "未发生新投递时不应有多余唤醒令牌残留"
        );

        rtx.try_send(mk(2)).expect("第二次填满容量 1 队列");
        assert!(matches!(rtx.try_send(mk(3)), Err(TrySendError::Full(_))));
        assert_eq!(
            wake_rx.try_iter().count(),
            1,
            "只有第二次成功入队产生一个令牌，队列满失败不产生令牌"
        );
    }

    #[test]
    fn drain_latest_watch_targets_coalesces_three_restarts_into_last_only() {
        use super::*;
        let (tx, rx) = mpsc::channel::<WatchCmd>();
        assert_eq!(drain_latest_watch_targets(&rx), None);

        tx.send(WatchCmd::Restart(vec!["wxid_first".into()]))
            .unwrap();
        tx.send(WatchCmd::Restart(vec!["wxid_second".into()]))
            .unwrap();
        tx.send(WatchCmd::Restart(vec!["wxid_final".into()]))
            .unwrap();

        let mut executed = 0usize;
        if let Some(targets) = drain_latest_watch_targets(&rx) {
            executed += 1;
            assert_eq!(targets, vec!["wxid_final".to_string()]);
        }
        assert_eq!(executed, 1, "连发 3 个目标只应对最后 1 个执行一次重启");
        assert_eq!(drain_latest_watch_targets(&rx), None, "中间目标必须已排空");

        tx.send(WatchCmd::Restart(Vec::new())).unwrap();
        assert_eq!(drain_latest_watch_targets(&rx), Some(Vec::new()));
    }
}

#[cfg(test)]
mod async_bot_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn bot_test_worker_sends_response_without_blocking_main_thread() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-main-bottest-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let dir = dir.with_file_name(format!(
            "wxlink-main-bottest-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        std::fs::write(
            &cfg,
            "targets = [\"wxid_a\"]\nallow = [\"wxid_a\"]\n[llm]\nenabled = true\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"test-key\"\nmodel = \"m\"\nsystem_prompt = \"\"\n",
        )
        .unwrap();
        let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
        let mut engine = Engine::new(cfg, clients.clone());
        engine.set_model_hook(Some(Arc::new(
            wxlink_bot::supervisor::FnModelExecutor::new(
                |_r: wxlink_ai::model::CompletionRequest, _c: wxlink_ai::model::CancelFlag| {
                    std::thread::sleep(Duration::from_millis(500));
                    Ok(wxlink_ai::model::CompletionResponse {
                        text: "异步试算成功".into(),
                        finish_reason: Some("stop".into()),
                        tool_calls: Vec::new(),
                        usage: None,
                        elapsed_ms: 500,
                        chunks: 1,
                    })
                },
            ),
        )));

        let mut pools = read_pool::ReadPools::from_engine(&engine);
        let mut params = serde_json::Map::new();
        params.insert("text".into(), serde_json::json!("在吗"));
        params.insert("target".into(), serde_json::json!("wxid_a"));
        params.insert("mode".into(), serde_json::json!("reply"));
        let (tx, rx) = mpsc::channel::<Response>();
        assert!(pools.try_dispatch(&Pending {
            client_id: 123,
            req: Request {
                id: 77,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::BotTest.as_str().to_string(),
                params: params.clone(),
            },
            reply: tx,
        }));

        // worker 还在 sleep 500ms 时，主线程照常 dispatch 请求并泵 bot I/O（模拟 run 主循环）
        let t0 = Instant::now();
        for i in 0..5 {
            let req = Request {
                id: 100 + i,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::Ping.as_str().to_string(),
                params: serde_json::Map::new(),
            };
            let r = dispatch::dispatch_from(&mut engine, &req, Some(123));
            assert!(r.ok);
            broadcast_outputs(&Broadcaster::new(clients.clone()), engine.drain_bot_io());
        }
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "慢模型在飞时主线程处理轻量请求与泵 bot I/O 必须在 150ms 内完成，实际 {:?}",
            t0.elapsed()
        );

        let r = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker 必须在超时前把 Response 送回请求的 reply 通道");
        assert_eq!(r.id, 77);
        assert!(r.ok);
        assert_eq!(r.data.unwrap()["reply"], "异步试算成功");

        // context_only 也在池 worker 内走 Immediate 分支回包且不调模型，主线程零同步准备
        let mut co_params = params.clone();
        co_params.insert("mode".into(), serde_json::json!("context_only"));
        let (co_tx, co_rx) = mpsc::channel::<Response>();
        assert!(pools.try_dispatch(&Pending {
            client_id: 123,
            req: Request {
                id: 78,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::BotTest.as_str().to_string(),
                params: co_params,
            },
            reply: co_tx,
        }));
        let co_res = co_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(co_res.ok, "context_only 应在池内成功: {co_res:?}");
        assert!(co_res.data.unwrap()["reply"].is_null());

        pools.stop();
        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broadcast_outputs_delivers_message_and_decision_events() {
        let (tx, rx) = mpsc::sync_channel::<std::sync::Arc<str>>(8);
        let clients = Arc::new(Mutex::new(vec![ClientHandle { id: 1, tx }]));
        let b = Broadcaster::new(clients);
        broadcast_outputs(
            &b,
            vec![
                Output::Message(serde_json::json!({"x": 1})),
                Output::Decision(serde_json::json!({"action": "replied"})),
            ],
        );
        let e1: Event =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(1)).unwrap()).unwrap();
        let e2: Event =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(1)).unwrap()).unwrap();
        assert_eq!(e1.event, event::MESSAGE);
        assert_eq!(e2.event, event::DECISION);
    }

    #[test]
    fn bot_models_worker_fetches_models_over_http_without_blocking_main_thread() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            // 模拟慢远端模型平台 350ms 后才返回模型列表
            std::thread::sleep(Duration::from_millis(350));
            let body = r#"{"data":[{"id":"deepseek-chat"},{"id":"qwen-vl-plus"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            head
        });

        let dir = std::env::temp_dir().join(format!(
            "wxlink-main-botmodels-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        std::fs::write(
            &cfg,
            format!("targets = [\"wxid_a\"]\nallow = [\"wxid_a\"]\n[llm]\nenabled = true\nbase_url = \"http://{addr}/v1\"\napi_key = \"test-key\"\nmodel = \"m\"\nsystem_prompt = \"\"\n"),
        )
        .unwrap();
        let clients: Arc<Mutex<Vec<ClientHandle>>> = Arc::new(Mutex::new(Vec::new()));
        let mut engine = Engine::new(cfg, clients.clone());

        // 空参数默认从已保存的 [llm] 配置读取 base_url 与 api_key（准备与 HTTP 均在常驻池 worker 内）
        let mut pools = read_pool::ReadPools::from_engine(&engine);
        let params = serde_json::Map::new();
        let (tx, rx) = mpsc::channel::<Response>();
        assert!(pools.try_dispatch(&Pending {
            client_id: 123,
            req: Request {
                id: 88,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::BotModels.as_str().to_string(),
                params,
            },
            reply: tx,
        }));

        // worker 还在等慢 HTTP 时，主循环照常处理轻量请求且不被网络阻塞
        let t0 = Instant::now();
        for i in 0..5 {
            let req = Request {
                id: 200 + i,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::Ping.as_str().to_string(),
                params: serde_json::Map::new(),
            };
            let r = dispatch::dispatch_from(&mut engine, &req, Some(123));
            assert!(r.ok);
        }
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "慢 /models 请求在飞时主循环处理 Ping 必须在 150ms 内完成，实际 {:?}",
            t0.elapsed()
        );

        let r = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker 应返回模型列表");
        assert_eq!(r.id, 88);
        assert!(r.ok, "拉取模型应成功: {r:?}");
        let d = r.data.unwrap();
        assert_eq!(d["count"], 2);
        let models = d["models"].as_array().unwrap();
        assert_eq!(models[1]["id"], "qwen-vl-plus");
        assert_eq!(models[1]["supports_vision_hint"], true);

        let req_head = srv.join().unwrap();
        assert!(
            req_head.starts_with("GET /v1/models HTTP/1.1"),
            "{req_head}"
        );

        // 非法 action 在参数预检阶段返回 bad_params（同步 dispatch 分支）
        let mut bad_params = serde_json::Map::new();
        bad_params.insert("action".into(), serde_json::json!("hack_everything"));
        let bad_req = Request {
            id: 300,
            v: wxlink_ipc::PROTO_VERSION,
            op: Op::BotModels.as_str().to_string(),
            params: bad_params.clone(),
        };
        let bad_res = dispatch::dispatch_from(&mut engine, &bad_req, Some(123));
        assert!(!bad_res.ok);
        assert_eq!(
            bad_res.error.as_ref().map(|e| e.code.as_str()),
            Some("bad_params")
        );

        // 池路径对非法 action 同样返回参数错误而非 server_busy
        let (btx, brx) = mpsc::channel::<Response>();
        assert!(pools.try_dispatch(&Pending {
            client_id: 123,
            req: Request {
                id: 301,
                v: wxlink_ipc::PROTO_VERSION,
                op: Op::BotModels.as_str().to_string(),
                params: bad_params,
            },
            reply: btx,
        }));
        let pool_bad = brx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            pool_bad.error.as_ref().map(|e| e.code.as_str()),
            Some("bad_params")
        );

        pools.stop();
        drop(pools);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
