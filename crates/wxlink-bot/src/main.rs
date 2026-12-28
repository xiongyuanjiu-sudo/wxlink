//! wxlink-bot —— 微信自动回复守护进程（独立运行形态）。
//!
//! # 这个 bin 和 engine 的关系
//!
//! 决策状态机与投递调度核心复用 `wxlink_bot::supervisor::BotSupervisor`
//! （内部串行驱动 `SessionManager`，与 engine 共用同一套会话策略、上下文、门禁与模型调度）。
//! 这个文件只负责独立宿主接线：CLI 参数、启动租约防线、只读监控来源、主线程统一真发/写草稿、
//! 独立 bot 控制管道服务端、终端输出与 Ctrl+C 停机顺序。
//!
//! # 线程架构（三条角色清晰的线）
//!
//! ```text
//! ┌────────────────────┐   watch_tx / watch_rx    ┌─────────────────────────────────────┐
//! │ 只读监视线程        │ ──────────────────────> │ 主循环线程（run 所在线程）             │
//! │ (spawn_watch)      │                         │ - BotSupervisor 本体 + handle        │
//! └────────────────────┘                         │ - BotRunnerLease（!Send，最后 drop）  │
//!                                                │ - DraftStore / Service / 配置热重载    │
//! ┌────────────────────┐   ReplyJob 回执          │ - 执行 ReplyJob 并 100% 回执           │
//! │ BotSupervisor 线程  │ ──────────────────────> │ - 执行 HostCmd 并回 oneshot           │
//! │ + 有界模型/投递worker│ <── Incoming/incoming ─ │ - 消费 SessionDecision 打印中文日志   │
//! └────────────────────┘   on_decision -> channel└───────▲─────────────────────┬─────────┘
//!                                                        │ HostCmd             │ BotControlServer
//! ┌────────────────────┐   HostCmd (带 oneshot reply)    │ (start_default 监听  │ (Drop 时先
//! │ 管道连接 worker 线程 │ ───────────────────────────────┘  bot_pipe_name())  │  join worker)
//! │ (BotControlServer)  │ <── SyncSender 回包（限时等） ──────────────────────┘
//! └────────────────────┘
//! ```
//!
//! 主线程绝不直接同步跑模型（模型调用在 supervisor 的有界 worker 上跑）；
//! 主线程只执行非阻塞投递与物理投递/写草稿/草稿审批，保证三条线职责互不嵌套。

#[cfg(feature = "host")]
mod host_ctl;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wxlink_assistant::mood_store::{MemoryScope, MoodStore};
use wxlink_assistant::session::{HistorySource, InboundItem, SessionDecision, SessionKey};
use wxlink_core::discover::ReverseMap;
use wxlink_core::service::{Config, Service};
use wxlink_core::watch::{spawn_watch, WatchSession};
use wxlink_message::WatchedMessage;

use wxlink_bot::control_server::BotControlServer;
use wxlink_bot::draft::DraftStore;
use wxlink_bot::history_source::WechatHistorySource;
use wxlink_bot::model_exec::SwappableModelExecutor;
use wxlink_bot::supervisor::{channel_reply_port, BotSupervisor, ModelExecutor, ReplyJob};
use wxlink_bot::{BotConfig, ConfigWatcher, Responder};

use host_ctl::{HostCmd, StandaloneControlHandler, StandaloneHost};

fn main() {
    // 崩溃留痕。bot 常驻跑，崩了之后如果没盯着终端，
    // 只能看到「它不见了」。文件能留下原因。
    wxlink_ipc::crash::install_panic_hook("bot");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
        return;
    }

    let live = args.iter().any(|a| a == "--live");
    let cfg_path = wxlink_bot::paths::startup_config(&args).unwrap_or_else(|e| {
        eprintln!("配置路径错误：{e}");
        std::process::exit(2);
    });

    // --test-llm：走与 engine BotTest 一致的 build_preview + ModelExecutor(LlmRunner) 管线。
    // 用 load_host 读沙盒配置（允许 targets/allow 尚未配完），绝不碰微信发送、不写心情账本。
    if args.iter().any(|a| a == "--test-llm") {
        let parsed = match wxlink_bot::llm_probe::parse_test_llm_args(&args) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("参数错误：{e}");
                std::process::exit(2);
            }
        };
        let bot_cfg = match BotConfig::load_host(&cfg_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("读取配置失败: {e}");
                eprintln!("配置文件: {}", cfg_path.display());
                std::process::exit(2);
            }
        };

        println!();
        println!("=== LLM 链路测试（不碰微信发送、不修改心情账本）===");
        println!("配置文件: {}", cfg_path.display());
        println!(
            "目标: {}",
            if parsed.target.trim().is_empty() {
                "<沙盒人设测试（未指定 --target）>".into()
            } else {
                parsed.target.clone()
            }
        );
        println!("输入: {:?}", parsed.text);

        // 只读准备历史与心情状态块；失败降级为零历史并在 notes 明确提示，绝不注入微信。
        let svc = Service::new(Config::default().with_allow(bot_cfg.allow.clone()));
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let target_trim = parsed.target.trim();
        let mut notes = Vec::new();
        let history_rows = if !target_trim.is_empty() {
            match svc.read_messages(target_trim, 200) {
                Ok(rows) => rows,
                Err(e) => {
                    notes.push(format!("只读历史读取失败（本次按零历史测试）：{e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let is_group_flag = parsed
            .is_group
            .unwrap_or_else(|| target_trim.ends_with("@chatroom"));
        let state_input = if target_trim.is_empty() {
            None
        } else {
            let scope = if is_group_flag {
                MemoryScope::group("", target_trim)
            } else {
                MemoryScope::private("", target_trim)
            };
            let store = MoodStore::open(wxlink_assistant::paths::mood_state_path(&cfg_path));
            if let Some(w) = store.load_warning() {
                notes.push(format!("心情账本读取告警（本次未使用其状态）：{w}"));
            }
            store
                .state_block_for(&scope, now_unix.saturating_mul(1000))
                .as_ref()
                .map(wxlink_assistant::context_builder::StateBlockInput::from)
        };

        let model_exec = SwappableModelExecutor::new(None, None);
        model_exec.update_from_llm(bot_cfg.llm.as_ref());
        let exec: &dyn ModelExecutor = &model_exec;
        let rep = wxlink_bot::llm_probe::run_llm_test(
            &bot_cfg,
            &wxlink_bot::llm_probe::LlmTestOptions {
                target: parsed.target,
                text: parsed.text,
                sender: parsed.sender,
                is_group: parsed.is_group,
                context_only: parsed.context_only,
            },
            &history_rows,
            state_input,
            now_unix,
            exec,
        );

        println!(
            "上下文: {} token / 上限 {}（{}%），背景共 {} 条：原文 {} / 压缩 {} / 未带入 {}（截短 {}）",
            rep.context_tokens,
            rep.context_budget,
            rep.context_percent,
            rep.history_total,
            rep.history_full,
            rep.history_compressed,
            rep.history_folded,
            rep.history_truncated,
        );
        let gate_desc = match (&rep.gate_blocked_by, &rep.gate_reason) {
            (Some(code), Some(reason)) => format!("不触发（{code}：{reason}）"),
            _ => format!(
                "可触发（{}）",
                rep.gate_reason.as_deref().unwrap_or("配置层门禁通过")
            ),
        };
        println!("门禁: {gate_desc}");
        for n in notes.iter().chain(rep.notes.iter()) {
            println!("提示: {n}");
        }
        if rep.source == "context_only" {
            println!("--- system prompt ---\n{}", rep.system_prompt);
            return;
        }
        if let Some(ms) = rep.llm_ms {
            println!("模型耗时: {ms} ms");
        }
        if let Some(err) = &rep.model_error {
            eprintln!("模型链路错误: {err}");
        }
        match &rep.reply {
            Some(text) => {
                println!("来源: {}", rep.source);
                println!("回复: {text}");
                if rep.model_error.is_some() {
                    std::process::exit(1);
                }
            }
            None => {
                eprintln!("没有产出回复（来源 {}）", rep.source);
                std::process::exit(1);
            }
        }
        return;
    }

    let cfg = match BotConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("错误: {e}");
            eprintln!();
            eprintln!("配置文件: {}", cfg_path.display());
            eprintln!("提示: 改完配置后无需其他操作，直接重新启动即可。");
            std::process::exit(2);
        }
    };
    // 注入方式与 engine 走同一入口：校验通过的配置写入 core 进程级设置，
    // 环境变量 WXLINK_INJECT_MODE 仍然优先（见 core::wechat::inject_mode_with_source）。
    wxlink_core::wechat::apply_config_inject_mode(&cfg.inject_mode);

    banner(&cfg, &cfg_path, live);

    // --dump-context <wxid> [条数]：用真实聊天记录离线验证上下文组装（不调模型、不发消息）。
    if let Some(i) = args.iter().position(|a| a == "--dump-context") {
        let Some(target) = args.get(i + 1) else {
            eprintln!("用法: wxlink-bot --config bot-config.toml --dump-context <wxid> [条数]");
            std::process::exit(2);
        };
        let limit: usize = args.get(i + 2).and_then(|s| s.parse().ok()).unwrap_or(200);
        if let Err(e) = dump_context(&cfg, &cfg_path, target, limit) {
            eprintln!("错误: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run(cfg, live, cfg_path) {
        eprintln!("致命错误: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    println!("wxlink-bot —— 微信自动回复守护进程");
    println!();
    println!("用法: wxlink-bot [--live] [--config <路径> | --use-runtime | --data-dir <目录>]");
    println!();
    println!("默认 DRY-RUN（只打印不发送），加 --live 才真发。");
    println!("配置里 draft_mode = true 时只写入待审批队列，不直接发送。");
    println!();
    println!("  --test-llm [文本]  走正式 build_preview + LlmRunner 管线测 LLM（不碰微信发送）");
    println!("                    可选 --target <会话> --sender <名字> --group/--no-group --context-only");
    println!("  --config <路径>    指定配置文件");
    println!();
    println!("提示: 想要图形界面请用 wxlink-gui + wxlink-engine。");
}

fn banner(cfg: &BotConfig, path: &std::path::Path, live: bool) {
    println!("=== wxlink-bot ===");
    println!("配置:   {}", path.display());
    // draft_mode 优先于 --live：打开了草稿模式就必须让人先看到再决定发不发。
    println!(
        "模式:   {}",
        if cfg.draft_mode {
            "DRAFT（只进待审批队列，不直接发送）"
        } else if live {
            "LIVE（真的发送）"
        } else {
            "DRY-RUN（只打印）"
        }
    );
    println!("监控:   {}", cfg.targets.join(", "));
    println!("白名单: {}", cfg.allow.join(", "));

    let (n_exact, n_contains, has_fallback) = wxlink_bot::RuleSet::new(cfg).stats();
    println!(
        "规则:   精确 {} / 包含 {} / 兜底 {}",
        n_exact,
        n_contains,
        if has_fallback {
            "有"
        } else {
            "无（没命中就沉默）"
        }
    );
    if !cfg.sessions.is_empty() {
        let targets: Vec<&str> = cfg.sessions.keys().map(String::as_str).collect();
        println!("会话覆盖: {} 个（{}）", targets.len(), targets.join(", "));
    }

    match &cfg.llm {
        None => println!("LLM:    未配置（纯规则模式）"),
        Some(l) if !l.enabled => println!("LLM:    已配置但 enabled = false（纯规则模式）"),
        Some(l) => match wxlink_bot::llm_enabled_of(cfg) {
            true => {
                println!(
                    "LLM:    已启用  模型={} 上下文上限={} token",
                    l.model,
                    l.context_tokens.min(wxlink_core::llm::MAX_CONTEXT_TOKENS)
                );
                if wxlink_core::http::is_insecure_remote_http(&l.base_url) {
                    println!("⚠ 安全警告: llm.base_url 使用明文 http:// 连接远程服务，API Key 与对话未加密，建议改为 https://");
                }
            }
            false => println!("LLM:    ⚠ 配置有误，已退化为纯规则模式"),
        },
    }

    let rl = Config::default().rate_limit;
    if let Some(err) = &rl.load_error {
        println!();
        println!("⚠⚠⚠ 限流配置解析失败，当前【完全不限流】⚠⚠⚠");
        for line in err.lines() {
            let t = line.trim();
            if t.is_empty() || t == "|" || t.starts_with('|') {
                continue;
            }
            println!("    {t}");
        }
        println!("    修正 rate-limit.toml 后重启；不修也不会崩，但没有节流保护。");
    }
    println!();
}

struct TargetRouting {
    /// 消息表名（`Msg_<md5>`）-> 真实会话 username（`wxid_*` 或 `*@chatroom`）。
    table_to_conv: HashMap<String, String>,
    /// 成功规范化且去重后的目标 username 列表（传给 `spawn_watch`）。
    resolved_targets: Vec<String>,
    /// 未能解析成真实会话 username 的原始 target（保留给 `source.unresolved_tables` 诊断）。
    unresolved_tables: Vec<String>,
}

fn run(cfg: BotConfig, live: bool, cfg_path: std::path::PathBuf) -> Result<(), String> {
    if wxlink_ipc::pipe::probe_existing() {
        return Err(
            "检测到 wxlink-engine 正在运行，请通过 GUI / MCP / wxlink-engine 管理机器人，\
             不要同时启动独立 wxlink-bot 进程（遵守单注入器互斥约束）"
                .into(),
        );
    }

    // 先抢跨进程租约再建反查表/拉监视线程：已有其它 bot 实例时直接退出，不做无谓读取。
    // BotRunnerLease 带 PhantomData<Rc<()>>（!Send），必须留在 run 主线程栈上，绝不 move 进闭包/线程。
    // 声明在所有监督器/监视线程/控制服务端之前，逆序 Drop 保证租约最后释放（末尾还显式 drop）。
    let runner_lease = wxlink_core::bot_lease::BotRunnerLease::try_acquire_default("standalone")
        .map_err(|e| format!("获取自动回复跨进程租约失败: {e}"))?
        .ok_or_else(|| {
            let holder = wxlink_core::bot_lease::describe_default_holder();
            format!(
                "检测到另一个自动回复实例正在运行（{holder}），独立 wxlink-bot 退出以免重复回复。\
                 请先关闭对方实例（或在 GUI / MCP 中改用 engine 管理机器人）"
            )
        })?;

    // 草稿队列与 engine 共用同一份文件。拿到租约后、启动 supervisor 与 BotControlServer **之前**
    // 只做一次孤儿认领恢复：把上次进程在发送途中退出残留的 Approving 退回 Pending（之后绝不反复调）。
    let mut drafts = DraftStore::new(wxlink_bot::draft::default_path(&cfg_path));
    match drafts.recover_orphaned_claims() {
        Ok(n) if n > 0 => {
            println!(
                "⚠ 上次运行有 {n} 条草稿在审批发送中中断，已退回待审批；发送结果未知，重试前请先核对微信聊天记录"
            );
        }
        Ok(_) => {}
        Err(e) => {
            println!("⚠ 孤儿草稿恢复检查失败（保持磁盘原状继续启动）: {e}");
        }
    }

    // 主线程只读快照 Service（只读历史/反查不注入；真发在 execute_live_send 内按磁盘实时白名单处理）。
    let mut svc = Service::new(Config::default().with_allow(cfg.allow.clone()));
    svc.config.allow = svc.expand_allow(&cfg.allow);
    let initial_routing = resolve_bot_targets(&svc, &cfg.targets);

    // 实例化心情账本：显式绑定当前配置对应的 bot-state.json，运行期不再用全局 mood::with_book。
    let mood_path = wxlink_assistant::paths::mood_state_path(&cfg_path);
    let mood_store = MoodStore::open(&mood_path);
    if let Some(w) = mood_store.load_warning() {
        println!("⚠ 心情账本加载警告: {w}");
    }

    // 可热替换模型执行器：热重载换模型配置时 update_from_llm 即可，不重启 supervisor。
    let model_exec = Arc::new(SwappableModelExecutor::new(None, None));
    let _ = model_exec.update_from_llm(cfg.llm.as_ref());
    let model_port: Arc<dyn ModelExecutor> = model_exec.clone();

    let (watch_tx, watch_rx) = mpsc::channel::<WatchedMessage>();
    let (bot_reply_tx, bot_reply_rx) = mpsc::channel::<ReplyJob>();
    let (decision_tx, decision_rx) = mpsc::channel::<SessionDecision>();
    let (host_cmd_tx, host_cmd_rx) = mpsc::channel::<HostCmd>();

    let history: Arc<dyn HistorySource> = Arc::new(WechatHistorySource::new(svc.clone()));
    let reply_port = channel_reply_port(bot_reply_tx);
    let on_decision: Arc<dyn Fn(SessionDecision) + Send + Sync> = Arc::new(move |d| {
        // 回调跑在监督线程：只往 channel 丢决策，绝不打印或做耗时 IO。
        let _ = decision_tx.send(d);
    });

    // 监督器先起来：此时还没有任何消息源向它喂消息（入站消息全部由主循环统一过滤并 incoming）。
    let mut sm_init_cfg = cfg.clone();
    sm_init_cfg.allow = svc.expand_allow(&cfg.allow);
    let mut bot_supervisor = BotSupervisor::start_with_overrides(
        sm_init_cfg,
        history,
        mood_store,
        model_port,
        reply_port,
        on_decision,
        true,
        live,
        Some(wxlink_assistant::session_overrides::default_overrides_path_for_mood(&mood_path)),
    )
    .map_err(|e| format!("启动 BotSupervisor 失败: {e}"))?;
    let bot_handle = bot_supervisor.handle();

    // 只读监控来源线程。若全部 targets 都没能规范化成会话 username，则不拉监视线程，
    // 但仍启动控制端点供审批草稿和查 source.unresolved_tables（修好配置热重载会自动拉起监控）。
    let mut watch_session: Option<WatchSession> = if initial_routing.resolved_targets.is_empty() {
        None
    } else {
        match start_watch(&initial_routing.resolved_targets, watch_tx.clone()) {
            Ok(s) => Some(s),
            Err(e) => {
                let _ = bot_supervisor.shutdown(Duration::from_secs(3));
                return Err(e);
            }
        }
    };

    let watch_alive = watch_session
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), |s| s.alive_flag());
    let watched_targets: Vec<String> = if watch_session.is_some() {
        initial_routing.resolved_targets.clone()
    } else {
        Vec::new()
    };
    let mut table_to_conv = initial_routing.table_to_conv.clone();

    // StandaloneHost 只在主线程上被调用（无锁串行访问 DraftStore / 真发 / 状态快照）。
    let mut host = StandaloneHost {
        drafts,
        bot_handle: bot_handle.clone(),
        svc: svc.clone(),
        cfg: cfg.clone(),
        cfg_path: cfg_path.clone(),
        watch_alive,
        watched_targets,
        unresolved_tables: initial_routing.unresolved_tables.clone(),
        last_event_at: None,
        history_reader: Box::new(|svc, conv, limit| {
            svc.read_messages(conv, limit).map_err(|e| e.to_string())
        }),
        resident_claimed: false,
        resident_prewarmed: false,
        #[cfg(test)]
        send_hooks: host_ctl::TestSendHooks::default(),
    };

    // 拿到租约、状态与 supervisor 全部初始化完成后，再启动默认控制管道服务端（bot_pipe_name()）。
    let shutting_down = Arc::new(AtomicBool::new(false));
    let ctl_handler = Arc::new(StandaloneControlHandler::new(
        host_cmd_tx,
        shutting_down.clone(),
        "独立 bot 控制端点",
    ));
    let mut control_server = match BotControlServer::start_default(ctl_handler) {
        Ok(s) => Some(s),
        Err(e) => {
            // 启动失败回滚顺序：先停监控来源 → 停 supervisor → 最后随栈释放租约。
            if let Some(s) = watch_session.take() {
                let _ = s.stop(Duration::from_secs(5));
            }
            let _ = bot_supervisor.shutdown(Duration::from_secs(3));
            return Err(format!("启动独立 bot 控制端点失败: {e}"));
        }
    };

    println!(
        "已加载 {} 个规范化监控目标（表反查映射 {} 张表）",
        host.watched_targets.len(),
        table_to_conv.len()
    );
    if !host.unresolved_tables.is_empty() {
        println!(
            "⚠ 以下 targets 未能解析成会话 username，暂不喂给 bot: {}",
            host.unresolved_tables.join(", ")
        );
    }
    println!(
        "独立 bot 控制端点已监听 {}",
        wxlink_ipc::pipe::bot_pipe_name()
    );
    println!("提示：草稿审批可在另一终端执行 wxlink drafts approve <id> / wxlink drafts reject <id>，或用 MCP wx_bot_* 工具");
    if initial_routing.resolved_targets.is_empty() {
        println!("警告：当前没有可监控的规范化目标，仅运行草稿审批与状态端点（修好配置保存后自动拉起监控）");
    } else {
        println!("监控已启动，等待消息... (Ctrl+C 退出)");
    }
    println!("配置热重载: 已启用（改 {} 保存即生效）", cfg_path.display());
    println!();

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = running.clone();
        std::thread::spawn(move || {
            wait_for_ctrlc();
            r.store(false, Ordering::SeqCst);
        });
    }

    let mut watcher = ConfigWatcher::new(cfg_path.clone());
    let mut last_heartbeat = Instant::now();
    let mut last_cfg_poll = Instant::now();

    loop {
        if !running.load(Ordering::SeqCst) || shutting_down.load(Ordering::SeqCst) {
            break;
        }

        // 配置热重载：每 150ms 查一次文件指纹（不在每 20ms 主循环里反复读盘哈希）。
        if last_cfg_poll.elapsed() >= Duration::from_millis(150) {
            last_cfg_poll = Instant::now();
            if watcher.poll() {
                match BotConfig::load(&cfg_path) {
                    Ok(new_cfg) => {
                        'apply: {
                            let changes = wxlink_bot::config_watch::diff(&host.cfg, &new_cfg);
                            let new_routing = resolve_bot_targets(&host.svc, &new_cfg.targets);

                            // 规范化后的监控目标变化才重建监视线程；重建失败保留旧监控与旧配置，不打断服务。
                            if new_routing.resolved_targets != host.watched_targets {
                                if new_routing.resolved_targets.is_empty() {
                                    if let Some(old) = watch_session.take() {
                                        let clean = old.stop(Duration::from_secs(5));
                                        if !clean {
                                            println!("[热重载] 警告: 旧监视线程未在 5 秒内退出");
                                        }
                                    }
                                    host.watch_alive = Arc::new(AtomicBool::new(false));
                                    host.watched_targets.clear();
                                    table_to_conv.clear();
                                    println!("[热重载] 警告: 新 targets 均未解析出可监控会话，已暂停消息监控");
                                } else {
                                    match start_watch(
                                        &new_routing.resolved_targets,
                                        watch_tx.clone(),
                                    ) {
                                        Ok(s) => {
                                            let new_alive = s.alive_flag();
                                            if let Some(old) = watch_session.replace(s) {
                                                let clean = old.stop(Duration::from_secs(5));
                                                if !clean {
                                                    println!(
                                                        "[热重载] 警告: 旧监视线程未在 5 秒内退出"
                                                    );
                                                }
                                            }
                                            host.watch_alive = new_alive;
                                            host.watched_targets =
                                                new_routing.resolved_targets.clone();
                                            table_to_conv = new_routing.table_to_conv.clone();
                                            println!(
                                                "[热重载] 监控会话已更新: {}",
                                                host.watched_targets.join(", ")
                                            );
                                        }
                                        Err(e) => {
                                            println!(
                                                "[热重载] ✗ 重建监视线程失败，继续用旧监控与旧配置: {e}"
                                            );
                                            break 'apply;
                                        }
                                    }
                                }
                            }
                            host.unresolved_tables = new_routing.unresolved_tables;

                            let _ = model_exec.update_from_llm(new_cfg.llm.as_ref());
                            let expanded_allow = host.expand_allow_for_host(&new_cfg.allow);
                            let mut sm_cfg = new_cfg.clone();
                            sm_cfg.allow = expanded_allow.clone();
                            if let Err(e) = bot_handle.config_updated(sm_cfg) {
                                tracing::warn!("推送热重载配置给监督器失败: {e}");
                            }
                            host.svc.config.allow = expanded_allow;
                            // 注入方式热切换：按「实际生效值」（含 WXLINK_INJECT_MODE 环境变量覆盖）比对，
                            // 避免环境变量固定了模式时改配置还无谓停掉并重注常驻泵。
                            let prev_effective = wxlink_core::wechat::inject_mode();
                            wxlink_core::wechat::apply_config_inject_mode(&new_cfg.inject_mode);
                            let next_effective = wxlink_core::wechat::inject_mode();
                            if prev_effective != next_effective {
                                if let Ok(m) = wxlink_core::wechat::main_process() {
                                    if wxlink_core::wechat::resident_module_present(m.pid) {
                                        if let Err(e) = wxlink_core::wechat::shutdown_resident(
                                            m.pid,
                                            Duration::from_secs(3),
                                        ) {
                                            println!(
                                                "[热重载] 警告: 切换注入方式前停止旧常驻实例失败: {e}"
                                            );
                                        }
                                    }
                                }
                                host.resident_prewarmed = false;
                            }
                            host.cfg = new_cfg;

                            println!("[热重载] ✓ 配置已生效:");
                            if changes.is_empty() {
                                println!("    （内容与原来一致）");
                            } else {
                                for c in &changes {
                                    println!("    - {c}");
                                }
                            }
                            if !host.unresolved_tables.is_empty() {
                                println!(
                                    "    ⚠ 未解析的 targets（暂不喂给 bot）: {}",
                                    host.unresolved_tables.join(", ")
                                );
                            }
                        }
                    }
                    Err(e) => {
                        println!("[热重载] ✗ 配置有错，继续用旧配置运行:");
                        for line in e.lines() {
                            println!("    {line}");
                        }
                    }
                }
                // 无论成功失败都 ack，避免每轮重复报同一个错。
                watcher.ack();
            }
        }

        // a) 排空只读来源消息（每轮上限 64 条防饿死控制与回执），包装成 InboundItem 非阻塞交给监督器。
        //    主线程绝不直接调 rt.handle 同步跑模型；解析不出目标会话 username 的表绝不误喂。
        for _ in 0..64 {
            match watch_rx.try_recv() {
                Ok(msg) => match build_inbound_item(msg, &table_to_conv) {
                    Some(item) => {
                        host.last_event_at = Some(host_ctl::unix_now_ms());
                        if let Err(e) = bot_handle.incoming(item) {
                            tracing::warn!("投递入站消息给监督器失败: {e}");
                        }
                    }
                    None => {
                        tracing::warn!("收到未能映射到目标会话 username 的监控消息，已跳过");
                    }
                },
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }

        // b) 排空 ReplyJob（状态机每笔 DeliverCandidate 都在等回执，含 DryRun 也必须回执）。
        for _ in 0..16 {
            match bot_reply_rx.try_recv() {
                Ok(job) => host.handle_reply_job(job),
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }

        // c) 排空控制端点发来的宿主命令，在主线程串行执行并回 oneshot。
        for cmd in host_cmd_rx.try_iter().take(32) {
            cmd.run_on_main(&mut host);
        }

        // d) 排空监督器回调投递过来的终态决策，用中文可读格式输出到终端。
        for d in decision_rx.try_iter().take(64) {
            print_session_decision(&d);
        }

        if last_heartbeat.elapsed() >= Duration::from_secs(60) {
            last_heartbeat = Instant::now();
            let s = bot_handle.with_snapshot(|snap| snap.stats);
            println!(
                "[心跳] 收到 {} / 已发 {} / 草稿 {} / 试运行 {} / 跳过 {} / 失败 {}",
                s.received, s.sent, s.drafted, s.dry_runs, s.skipped, s.failed
            );
        }

        // 空闲时最多睡 20ms（有控制命令到达会立即被 recv_timeout 唤醒处理）。
        match host_cmd_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(cmd) => cmd.run_on_main(&mut host),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    println!();
    println!("正在停止...");
    // 停机顺序铁律（杜绝互等、杜绝「释放租约后还在发消息」）：
    // 1. 先置 shutting_down = true：控制 handler 立即拒绝新请求（not_running），不再往 channel 塞新 HostCmd。
    shutting_down.store(true, Ordering::SeqCst);

    // 2. 停输入监控来源，不再进新消息。
    if let Some(s) = watch_session.take() {
        let clean = s.stop(Duration::from_secs(5));
        if !clean {
            println!("警告: 监视线程未在 5 秒内退出（可能卡在一次扫描里）");
        }
    }

    // 3. 主循环停止后再不处理新 HostCmd / ReplyJob：直接 drop 接收端。
    //    - 队列里未处理的 HostCmd 连同其 reply SyncSender 一起 drop，控制 worker 的 recv_timeout
    //      立刻收到 Disconnected 返回中文错误，绝不出现「主循环停机等审批、审批等主循环」互等；
    //    - 队列里未处理的 ReplyJob 的 SyncSender 同时断开，在飞投递 worker 立即拿到 Disconnected
    //      并回传投递失败回执给监督器，使下一步 supervisor shutdown 的落账等待在毫秒级完成。
    drop(host_cmd_rx);
    drop(bot_reply_rx);
    drop(watch_rx);

    // 4. 关闭 BotSupervisor：取消在飞模型、有界等待在飞物理投递回执落账（最多 min(3s, 2s)）。
    let _ = bot_supervisor.shutdown(Duration::from_secs(3));

    // 5. 停控制管道服务端：worker 均已脱离对主循环的等待，正常毫秒级退出；
    //    srv.stop() 内部对 worker 与协调线程均设有界预算，极端慢客户端也只 detach 不卡死，
    //    不持有 runner_lease 也不阻塞下一步 release_resident 与租约释放。
    if let Some(mut srv) = control_server.take() {
        srv.stop();
    }
    drop(control_server);

    let s = bot_handle.with_snapshot(|snap| snap.stats);
    println!(
        "退出。统计：收到 {} / 已发 {} / 草稿 {} / 试运行 {} / 跳过 {} / 失败 {}",
        s.received, s.sent, s.drafted, s.dry_runs, s.skipped, s.failed
    );

    // 6. 所有发消息路径全部停止后，先卸载本进程认领的常驻泵，再释放跨进程租约。
    host.release_resident();
    drop(runner_lease);
    Ok(())
}

/// 离线打印一次真实的上下文组装结果（不调模型、不发消息，只读库 + 实例化 MoodStore 心情账本）。
fn dump_context(
    cfg: &BotConfig,
    cfg_path: &std::path::Path,
    target: &str,
    limit: usize,
) -> Result<(), String> {
    if wxlink_ipc::pipe::probe_existing() {
        return Err(
            "检测到 wxlink-engine 正在运行，请先停掉 engine 再执行独立上下文调试命令（避免双进程注入微信）"
                .into(),
        );
    }

    let responder = Responder::new(cfg);
    let svc = Service::new(Config::default().with_allow(cfg.allow.clone()));

    println!();
    println!("=== 上下文组装预览（不调模型、不发消息）===");
    println!("目标:   {target}");
    println!("读取:   最多 {limit} 条历史");
    println!();

    let rows = svc
        .read_messages(target, limit)
        .map_err(|e| e.to_string())?;
    println!("读到 {} 条消息", rows.len());

    let turns = wxlink_bot::context::turns_from_rows(&rows);
    println!("转成 {} 条有效对话（跳过系统消息和空文本）", turns.len());
    println!();

    let current = wxlink_bot::context::Turn::new("对方", false, "（这是一条模拟的本轮消息）");

    // 用实例化 MoodStore 只读状态块（带时间衰减视图，不插入默认项、不改内存账本、不写盘、不碰全局 mood）。
    let is_group = target.ends_with("@chatroom");
    let mood_store = MoodStore::open(wxlink_assistant::paths::mood_state_path(cfg_path));
    if let Some(w) = mood_store.load_warning() {
        println!("⚠ 心情账本加载警告: {w}");
    }
    let state_block = if is_group {
        None
    } else {
        mood_store.state_block_for(&MemoryScope::private("", target), host_ctl::unix_now_ms())
    };

    let ctx = wxlink_bot::context::prepare_with_state(
        responder.persona_for(target),
        is_group,
        &turns,
        &current,
        responder.context_config_for(target),
        state_block.as_ref(),
    );

    if let Some(st) = &state_block {
        println!("--- 状态（心情 / 记忆）---");
        println!("心情:     {}", st.mood.replace('\n', " "));
        println!("关系:     {}", st.intimacy);
        println!("长期记忆: {} 条", st.memories.len());
        for m in &st.memories {
            println!("   - {m}");
        }
        println!();
    }

    println!("--- 统计 ---");
    println!(
        "估算 token:   {} / 上限 {}（{}%）",
        ctx.stats.tokens,
        ctx.stats.budget,
        ctx.stats.percent()
    );
    println!("候选历史:     {} 条", ctx.stats.history_total);
    println!("原文带上:     {} 条", ctx.stats.history_full);
    println!(
        "压缩后带上:   {} 条（其中 {} 条真的被截短）",
        ctx.stats.history_compressed, ctx.stats.history_truncated
    );
    println!("折叠没带上:   {} 条", ctx.stats.history_folded);
    println!();

    println!("--- system ---");
    if let Some(sys) = ctx.messages.first() {
        for line in sys.content.lines() {
            println!("  {line}");
        }
    }
    println!();

    println!("--- messages（{} 条）---", ctx.messages.len());
    for (i, m) in ctx.messages.iter().enumerate() {
        let body: String = m.content.chars().take(200).collect();
        let more = if m.content.chars().count() > 200 {
            " ..."
        } else {
            ""
        };
        println!("[{i}] {}: {}{}", m.role, body.replace('\n', " | "), more);
    }
    println!();
    Ok(())
}

/// 把规范化后的 targets 解析成真实会话 username 与表名映射。
///
/// - 已是 `wxid_*` / `*@chatroom`：本身就是 username，直接采用；
/// - `Msg_<md5>` 表名：通过 `ReverseMap`（只读快照后端 `DumpTable`，不注入）反查 username；
/// - 昵称/备注/微信号：用 `Service::resolve`（只读快照 SQL，不注入）解析成 `username`。
///
/// 传给 `spawn_watch` 的一律是解析后的 `resolved_targets`（真实 username），这样 `watch.rs`
/// 内部 `table_of(target)` 算出的表名才是会话真正的消息表；解析不出的 target 进 `unresolved_tables`，
/// 对应表上的消息绝不会误喂给 bot。
fn resolve_bot_targets(svc: &Service, raw_targets: &[String]) -> TargetRouting {
    let mut table_to_conv = HashMap::new();
    let mut resolved_targets = Vec::new();
    let mut unresolved_tables = Vec::new();
    let mut reverse_map: Option<ReverseMap> = None;

    for raw in raw_targets {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let username = if wxlink_message::session::is_msg_table(t) {
            if reverse_map.is_none() {
                reverse_map = ReverseMap::build(svc).ok();
            }
            reverse_map
                .as_ref()
                .and_then(|r| r.resolve(t))
                .map(str::to_string)
        } else {
            normalize_target_to_username(t, |name| svc.resolve(name).ok().map(|c| c.username))
        };

        match username.filter(|u| is_real_conversation_id(u)) {
            Some(u) => {
                let table = wxlink_message::table_of(&u);
                table_to_conv.entry(table).or_insert_with(|| u.clone());
                if !resolved_targets.contains(&u) {
                    resolved_targets.push(u);
                }
            }
            None => {
                if !unresolved_tables.iter().any(|x| x == t) {
                    unresolved_tables.push(t.to_string());
                }
            }
        }
    }

    TargetRouting {
        table_to_conv,
        resolved_targets,
        unresolved_tables,
    }
}

fn is_real_conversation_id(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.starts_with("Msg_") && !t.contains(char::is_whitespace)
}

/// 把单个非 `Msg_` 表名的原始 target 规范化为真实会话 username（纯逻辑，便于单测）。
fn normalize_target_to_username(
    raw: &str,
    resolve_name: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.starts_with("Msg_") {
        return None;
    }
    if wxlink_message::looks_like_wxid(t) {
        return Some(t.to_string());
    }
    resolve_name(t).filter(|u| is_real_conversation_id(u))
}

/// 把一条只读监控消息包装成喂给 `BotSupervisor` 的 `InboundItem`。
///
/// `session_key.conversation_id` 一律用映射表里的真实会话 username（源会话 wxid 或群 id），
/// 绝不用 `Msg_` 表名，也不拿群成员的 `sender_wxid` 冒充群会话；映射表查不到则返回 `None` 不喂。
fn build_inbound_item(
    msg: WatchedMessage,
    table_to_conv: &HashMap<String, String>,
) -> Option<InboundItem> {
    let conv = table_to_conv.get(&msg.table)?;
    if !is_real_conversation_id(conv) {
        return None;
    }
    let conversation_id = conv.trim().to_string();
    let is_group = conversation_id.ends_with("@chatroom");
    let account_id = msg.own_wxid.clone().unwrap_or_default();
    Some(InboundItem {
        session_key: SessionKey::new(account_id, conversation_id),
        msg,
        is_group,
    })
}

/// 把 `SessionDecision` 打印成独立 bot 终端用户能看懂的中文日志行。
fn print_session_decision(d: &SessionDecision) {
    let target = d.target.as_deref().unwrap_or("-");
    match d.action.as_str() {
        "replied" => {
            println!("自动回复 -> {target}（{}）seq={:?}", d.source, d.seq);
            if let Some(reply) = &d.reply {
                println!("  回复内容: {:?}", truncate(reply, 80));
            }
            if let Some(ms) = d.llm_ms {
                println!("  模型耗时: {ms} ms");
            }
        }
        "drafted" => match d.draft_id {
            Some(id) => {
                println!(
                    "已入草稿 #{id} -> {target}（{}）｜另一终端执行 wxlink drafts approve {id} 批准发送",
                    d.source
                );
                if let Some(reply) = &d.reply {
                    println!("  草稿内容: {:?}", truncate(reply, 80));
                }
            }
            None => println!("已入草稿 -> {target}（{}，未拿到草稿编号）", d.source),
        },
        "dry_run" => {
            println!(
                "dry-run 本来要回 -> {target}（{}）: {:?}",
                d.source,
                truncate(d.reply.as_deref().unwrap_or(&d.text), 80)
            );
        }
        "skipped" => {
            println!("跳过：{}", d.reason.as_deref().unwrap_or("未说明原因"));
        }
        "failed" => {
            let base = d.reason.as_deref().unwrap_or("发送失败");
            match &d.failure {
                Some(f) if !base.contains(&f.message) => {
                    println!("失败：{base}（{}: {}）", f.kind, f.message);
                }
                _ => println!("失败：{base}"),
            }
        }
        other => {
            println!(
                "[{other}] -> {target} reason={:?} reply={:?}",
                d.reason, d.reply
            );
        }
    }
}

/// 启动只读监视线程（targets 已规范化为真实会话 username）。
///
/// 抽成函数是因为热重载时 targets 变了要重建一次 ——
/// `WatchSession` 在创建时就把要监控的表定死了，中途改不了。
fn start_watch(
    targets: &[String],
    tx: mpsc::Sender<WatchedMessage>,
) -> Result<WatchSession, String> {
    if targets.is_empty() {
        return Err("启动监控失败: 规范化后的监控目标为空".to_string());
    }
    let watch_svc = Service::new(Config::default());
    spawn_watch(watch_svc, targets.to_vec(), move |m| {
        // 回调跑在监视线程：只往 channel 丢消息，不阻塞本轮扫描。
        let _ = tx.send(m.clone());
    })
    .map_err(|e| format!("启动监控失败: {e}"))
}

fn truncate(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        format!("{}…", chars[..n].iter().collect::<String>())
    }
}

/// 等待 Ctrl+C。
///
/// 直接用 `SetConsoleCtrlHandler` 不引第三方 crate。关键点：handler 里**只设标志/发信号**，
/// 不能做耗时操作 —— Windows 只给控制台 handler 5 秒，超时会被强杀。
#[cfg(windows)]
fn wait_for_ctrlc() {
    use std::sync::mpsc;
    use windows::Win32::Foundation::{BOOL, TRUE};
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    static TX: std::sync::OnceLock<mpsc::Sender<()>> = std::sync::OnceLock::new();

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
mod tests {
    use wxlink_assistant::session::SessionFailure;

    use super::*;

    #[test]
    fn truncate_short_string_unchanged() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_long_string_cut() {
        let r = truncate("abcdefghij", 3);
        assert!(r.starts_with("abc"));
        assert!(r.ends_with("…"));
    }

    #[test]
    fn truncate_counts_chars_not_bytes() {
        let r = truncate("你好世界", 2);
        assert!(r.starts_with("你好"));
        assert!(!r.contains(char::REPLACEMENT_CHARACTER));
    }

    #[test]
    fn normalize_target_handles_wxid_room_nickname_and_msg_table() {
        assert_eq!(
            normalize_target_to_username(" wxid_abc ", |_| None).as_deref(),
            Some("wxid_abc")
        );
        assert_eq!(
            normalize_target_to_username("12345@chatroom", |_| None).as_deref(),
            Some("12345@chatroom")
        );
        assert_eq!(
            normalize_target_to_username("小林", |name| {
                assert_eq!(name, "小林");
                Some("wxid_xl_real".to_string())
            })
            .as_deref(),
            Some("wxid_xl_real")
        );
        // 昵称解析不到或返回表名都不伪造 username。
        assert_eq!(normalize_target_to_username("陌生昵称", |_| None), None);
        assert_eq!(
            normalize_target_to_username("怪名字", |_| Some(
                "Msg_0123456789abcdef0123456789abcdef".into()
            )),
            None
        );
        // Msg_ 表名不走昵称解析分支（应由 ReverseMap 处理）。
        assert_eq!(
            normalize_target_to_username("Msg_0123456789abcdef0123456789abcdef", |_| {
                panic!("Msg_ 表名不应调用昵称解析闭包")
            }),
            None
        );
    }

    fn sample_watched(table: &str, local_id: &str) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: table.to_string(),
            local_id: local_id.to_string(),
            sender_id: "2".into(),
            is_self: false,
            local_type: 1,
            create_time: 1_700_000_000,
            kind: "text".into(),
            text: "你好".into(),
            group_sender: None,
            sender_name: Some("小林".into()),
            at_users: Vec::new(),
            own_wxid: Some("wxid_own".into()),
            sender_wxid: Some("wxid_member".into()),
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    #[test]
    fn build_inbound_item_uses_real_conversation_username_never_table_name() {
        let friend_table = wxlink_message::table_of("wxid_friend");
        let group_table = wxlink_message::table_of("99999@chatroom");
        let mut map = HashMap::new();
        map.insert(friend_table.clone(), "wxid_friend".to_string());
        map.insert(group_table.clone(), "99999@chatroom".to_string());
        // 防御：即使表里误塞了表名作为 value 也不放行。
        map.insert("Msg_bad".into(), "Msg_bad".to_string());

        // 私聊：conversation_id 是对方 wxid，account_id 用消息里的本机 own_wxid。
        let item = build_inbound_item(sample_watched(&friend_table, "1"), &map).unwrap();
        assert_eq!(item.session_key.conversation_id, "wxid_friend");
        assert_ne!(item.session_key.conversation_id, item.msg.table);
        assert_eq!(item.session_key.account_id, "wxid_own");
        assert!(!item.is_group);

        // 群聊：conversation_id 必须是群 room id，绝不能拿发言群成员 sender_wxid 或 Msg_ 表名。
        let mut gmsg = sample_watched(&group_table, "2");
        gmsg.group_sender = Some("wxid_member".into());
        let g_item = build_inbound_item(gmsg, &map).unwrap();
        assert_eq!(g_item.session_key.conversation_id, "99999@chatroom");
        assert!(g_item.is_group);

        // 未在目标映射里的表（解析不出会话）不喂给 bot。
        assert!(build_inbound_item(sample_watched("Msg_unknown", "3"), &map).is_none());
        assert!(build_inbound_item(sample_watched("Msg_bad", "4"), &map).is_none());
    }

    #[test]
    fn print_session_decision_handles_all_terminal_kinds() {
        let base = SessionDecision {
            action: "replied".to_string(),
            source: "llm".to_string(),
            target: Some("wxid_a".to_string()),
            table: "Msg_a".to_string(),
            text: "在吗".to_string(),
            reply: Some("在的".to_string()),
            reason: None,
            llm_ms: Some(120),
            seq: Some(9),
            msg_key: Some("message_0.db|Msg_a|1".to_string()),
            trigger_keys: Vec::new(),
            job_id: Some(1),
            draft_id: None,
            context: None,
            failure: None,
            agent_steps: None,
            tools_used: Vec::new(),
        };
        for action in [
            "replied", "drafted", "dry_run", "skipped", "failed", "unknown",
        ] {
            let mut d = base.clone();
            d.action = action.to_string();
            if action == "drafted" {
                d.draft_id = Some(7);
            }
            if action == "skipped" || action == "failed" {
                d.reason = Some("示例原因".to_string());
            }
            if action == "failed" {
                d.failure = Some(SessionFailure::new("rate_limit", "模型端点限流，稍后重试"));
            }
            print_session_decision(&d);
        }
        // draft_id 缺失、target 缺失分支也不 panic。
        let mut d2 = base;
        d2.action = "drafted".to_string();
        d2.draft_id = None;
        d2.target = None;
        print_session_decision(&d2);
    }
}
