//! 应用主体：把四个区域拼起来，并把用户动作翻译成请求。
//!
//! # UI 线程纪律
//!
//! 这里**只能**做三件事：取 channel（try_recv）、改内存里的状态、画界面。
//! 凡是会注入微信的操作（读消息、发消息、扫会话）全部变成一条命令丢给
//! 工作线程 —— 一次注入 150~1300ms，在 UI 线程上做就是窗口假死。
//!
//! 唯一的例外是启动时的连接探测：它已经在工作线程里了
//! （wxlink_ipc::ensure_engine 最长阻塞 8 秒），所以这里只发命令不等结果。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::net::{self, Cmd, NetEvent, NetHandle};
use crate::state::{AppPage, AppState, ArchivePreview, CatalogState, PrunePreviewState};
use crate::theme;
use crate::view::catalog::CatalogAction;
use crate::view::chat::ChatAction;
use crate::view::config::ConfigAction;
use crate::view::logs::LogAction;
use crate::view::recall_settings::RecallAction;
use crate::view::sessions::SessionAction;
use crate::view::topbar::TopAction;
use wxlink_catalog::external::{import_file_with_mode, ExternalOptions, ImportFormat};
use wxlink_catalog::wechat::ingest_wechat_with_mode;
use wxlink_catalog::{
    discover_chats, AttachmentGcReport, Catalog, ChatInfo, ImportReport, Rule, SyncMode,
    WechatSnapshot,
};
use wxlink_vault::repository::{
    self as repo_store, MediaBackupOptions, MediaBackupReport, PruneOptions, PruneReport,
};

enum CatalogEvent {
    Discovered(std::result::Result<Vec<ChatInfo>, String>),
    Ingested(std::result::Result<ImportReport, String>),
    Imported(std::result::Result<ImportReport, String>),
    SiteExported(std::result::Result<wxlink_catalog::site::SiteReport, String>),
    OrphanPreviewed(std::result::Result<AttachmentGcReport, String>),
    OrphansApplied(std::result::Result<AttachmentGcReport, String>),
    MediaBackedUp(std::result::Result<MediaBackupReport, String>),
    PrunePreviewed(std::result::Result<PruneReport, String>),
    PruneApplied(std::result::Result<PruneReport, String>),
}

enum CatalogJob {
    Discover {
        vault: PathBuf,
        account_dir: Option<PathBuf>,
    },
    Ingest {
        db: PathBuf,
        vault: PathBuf,
        account_dir: Option<PathBuf>,
        rule: Rule,
        mode: SyncMode,
    },
    Import {
        db: PathBuf,
        path: PathBuf,
        format: ImportFormat,
        conversation: Option<String>,
        mode: SyncMode,
    },
    ExportSite {
        db: PathBuf,
        out: PathBuf,
        options: wxlink_catalog::site::SiteOptions,
    },
    PreviewOrphans {
        db: PathBuf,
    },
    ApplyOrphans {
        db: PathBuf,
    },
    BackupMedia {
        repo: PathBuf,
        account_dir: PathBuf,
        options: MediaBackupOptions,
    },
    PrunePreview {
        repo: PathBuf,
        options: PruneOptions,
    },
    PruneApply {
        repo: PathBuf,
        options: PruneOptions,
    },
}

/// 后台档案库视图加载结果（纯内存数据，回 UI 线程后再落进 `CatalogState`）。
struct CatalogReloadResult {
    full: bool,
    conversations: Vec<wxlink_catalog::ConversationView>,
    sources: Vec<wxlink_catalog::SourceView>,
    stats: Option<wxlink_catalog::CatalogStats>,
    rules: Vec<Rule>,
    known_kinds: Vec<String>,
    messages: Vec<wxlink_catalog::MessageView>,
    view_note: String,
    error: Option<String>,
}

impl CatalogReloadResult {
    fn failed(full: bool, msg: String) -> Self {
        Self {
            full,
            conversations: Vec::new(),
            sources: Vec::new(),
            stats: None,
            rules: Vec::new(),
            known_kinds: Vec::new(),
            messages: Vec::new(),
            view_note: String::new(),
            error: Some(msg),
        }
    }
}

/// 后台线程离线图片解码产物（不跨线程持有 GPU `TextureHandle`，回 UI 线程再 `load_texture`）。
struct CatalogPreviewDecoded {
    message_id: i64,
    title: String,
    result: std::result::Result<(String, egui::ColorImage), String>,
}

/// 纯后台线程执行的档案库查询（只读 Catalog 文件，不碰微信、不触碰 `AppState`）。
fn load_catalog_view(
    db: &Path,
    query: &wxlink_catalog::MessageQuery,
    full: bool,
) -> CatalogReloadResult {
    let cat = match Catalog::open(db) {
        Ok(c) => c,
        Err(e) => return CatalogReloadResult::failed(full, format!("打开档案库失败: {e}")),
    };
    let (conversations, sources, stats, rules, known_kinds) = if full {
        (
            cat.list_conversations().unwrap_or_default(),
            cat.list_sources().unwrap_or_default(),
            cat.stats().ok(),
            cat.list_rules().unwrap_or_default(),
            cat.distinct_kinds().unwrap_or_default(),
        )
    } else {
        (Vec::new(), Vec::new(), None, Vec::new(), Vec::new())
    };
    let messages = match cat.query_messages(query) {
        Ok(m) => m,
        Err(e) => return CatalogReloadResult::failed(full, format!("查询档案库失败: {e}")),
    };
    let view_note = format!(
        "当前显示 {} 条（单次最多 {} 条；筛选条件改变后点“查询”）",
        messages.len(),
        wxlink_catalog::MessageQuery::MAX_LIMIT
    );
    CatalogReloadResult {
        full,
        conversations,
        sources,
        stats,
        rules,
        known_kinds,
        messages,
        view_note,
        error: None,
    }
}

/// 状态轮询间隔。
///
/// status 不注入（只读进程信息），1 秒一次足够让状态灯看起来是实时的，
/// 又不会给 engine 制造无谓的流量。
const STATUS_POLL: Duration = Duration::from_secs(1);

/// 会话列表自动刷新间隔。
///
/// 30 秒对齐 engine 的缓存 TTL：比它更快只会拿到缓存，
/// 更慢则列表会明显滞后。
const SESSIONS_POLL: Duration = Duration::from_secs(30);

/// 活跃等待期重绘间隔。
const ACTIVE_REPAINT_INTERVAL: Duration = Duration::from_millis(100);
/// 窗口可见且无待处理请求时的空闲重绘间隔（事件到达会通过 on_event_wake 立即唤醒）。
const IDLE_REPAINT_INTERVAL: Duration = Duration::from_millis(500);
/// 窗口最小化/隐藏时的重绘间隔（只需按 1s 周期触发 status 轮询）。
const MINIMIZED_REPAINT_INTERVAL: Duration = Duration::from_secs(1);

pub struct GuiApp {
    state: AppState,
    /// None 只在 shutdown 之后出现，正常流程里一直是 Some。
    net: Option<NetHandle>,
    events: Receiver<NetEvent>,
    /// 截图构建用：自动选中第一个会话。
    #[cfg(feature = "screenshot")]
    pub autopick: bool,
    /// 消息区需要滚到底部的标记。
    ///
    /// 读出新会话、或者有新消息追加时需要；单纯每帧都滚会把用户
    /// 往上翻的动作冲掉。
    scroll_to_bottom: bool,
    /// 系统托盘。None = 托盘没起来（环境不支持），界面照常工作。
    ///
    /// 为什么允许 None 而不是直接失败：托盘只是便利功能，
    /// 没有它照样能收发消息。为了托盘起不来就拒绝启动，得不偿失。
    tray: Option<crate::tray::Tray>,
    /// 上次同步给托盘的 bot 状态 (running, live)。
    ///
    /// 用来判断「要不要再发一次 set_bot_state」——每帧无条件发
    /// 会让托盘线程不停被唤醒，纯属浪费。
    last_tray_bot: Option<(bool, bool)>,
    /// 选择器选中的结果要写进哪个字段（"targets" / "allow"）。
    ///
    /// 存成 &'static str 而不是枚举：字段名本身就是配置里的键名，
    /// 用字符串能直接对得上，也方便日志里打印。
    picker_target: Option<&'static str>,
    /// 选中快捷添加操作：如果配置还没拉回来，先记住待加联系人等 ConfigGet 到达后再填。
    pending_quick_add: Option<(String, String)>,
    /// 发送后计划重读的时刻（None = 没有待执行的）。
    pending_reload_at: Option<Instant>,
    /// 离线 Catalog 后台任务（扫描/解析/导入）的接收端。
    catalog_rx: Option<Receiver<CatalogEvent>>,
    /// 后台档案列表/消息重载接收端（替代原先在 UI 线程同步跑多条 SQL 的做法）。
    catalog_reload_rx: Option<Receiver<CatalogReloadResult>>,
    /// 重载在飞时又收到新筛选/刷新请求：合并为完成后最多再跑一次最新查询。
    catalog_reload_dirty: bool,
    catalog_reload_full: bool,
    /// 后台离线图片解码接收端与当前最新请求的消息 id（防止快速连点旧结果盖新结果）。
    catalog_preview_rx: Option<Receiver<CatalogPreviewDecoded>>,
    catalog_preview_req_id: i64,
    /// 数据浏览页本地 Vault 后台只读任务；每个任务携带自己的查询，回包时忽略已被新查询取代的旧结果。
    browse_vault_jobs: Vec<(
        crate::state::BrowseQuery,
        Receiver<std::result::Result<crate::state::BrowseData, String>>,
    )>,
}

impl GuiApp {
    /// 建应用。
    ///
    /// fonts 是 setup() 返回的实际载入字体名列表。空列表时把警告写进
    /// 日志区 —— release 构建是 windows_subsystem="windows"，没有 stderr，
    /// 只打 eprintln 用户永远看不到。
    pub fn new(receiver: Receiver<NetEvent>, handle: NetHandle, fonts: &[&'static str]) -> Self {
        let mut app = Self {
            state: AppState::default(),
            net: Some(handle),
            events: receiver,
            scroll_to_bottom: false,
            tray: None,
            last_tray_bot: None,
            picker_target: None,
            pending_quick_add: None,
            pending_reload_at: None,
            catalog_rx: None,
            catalog_reload_rx: None,
            catalog_reload_dirty: false,
            catalog_reload_full: false,
            catalog_preview_rx: None,
            catalog_preview_req_id: 0,
            browse_vault_jobs: Vec::new(),
            #[cfg(feature = "screenshot")]
            autopick: false,
        };
        app.state.browse = crate::state::BrowseState::new(
            app.state.catalog.vault_path.clone(),
            app.state.offline_mode,
        );
        if fonts.is_empty() {
            app.state.log(
                "error",
                "没找到任何中文字体（msyh.ttc / simhei.ttf），界面文字会显示成方块",
            );
        }
        app.state.log("info", "正在连接 engine…");
        // 把连接状态的变化也写进日志：用户反馈「连不上」时，
        // 日志里能看到每一轮尝试的结论，而不是只有最后那句错误。

        // 截图模式（cargo build --features screenshot）下注入一份固定数据。
        // 截图时通常没有 engine 在跑，四个区域都是空的 —— 那样只能证明
        // 「没崩」，证明不了气泡不重叠、左栏不被撑爆、标签不被截断。
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            crate::demo::fill(&mut app.state);
        }
        // 截图构建里允许自动选中第一个会话并读消息，用于连真 engine 时
        // 截出「有真实消息」的界面。正式构建没有这段。
        #[cfg(feature = "screenshot")]
        if std::env::var("WXLINK_GUI_AUTOPICK").is_ok() {
            app.autopick = true;
        }
        if std::env::var_os("WXLINK_GUI_START_PAGE").is_some()
            && matches!(app.state.catalog.page, AppPage::Backup | AppPage::Records)
        {
            app.reload_catalog();
            app.state.catalog.status = "正在后台加载档案库…".to_string();
        }

        // 起托盘。
        //
        // # 为什么托盘失败不阻止启动
        //
        // 托盘只是便利功能。起不来（比如在没有桌面会话的环境里跑）
        // 只该少一个图标，不该让整个界面用不了。
        // 但要**明确写进日志**——否则用户会以为「程序没做好这个功能」，
        // 而不是「我的环境不支持」。
        match crate::tray::Tray::spawn("wxlink — 微信连接器") {
            Ok(t) => app.tray = Some(t),
            Err(e) => app
                .state
                .log("warn", format!("托盘不可用（界面功能不受影响）：{e}")),
        }

        app
    }

    /// 纯离线实例：绝不创建网络线程或托盘后台服务，只跑本地档案任务。
    fn new_offline(receiver: Receiver<NetEvent>, fonts: &[&'static str]) -> Self {
        let mut state = AppState {
            offline_mode: true,
            conn: crate::state::ConnState::Failed {
                reason: "纯离线模式（不连接 engine）".into(),
            },
            catalog: crate::state::CatalogState {
                page: AppPage::Records,
                ..crate::state::CatalogState::default()
            },
            ..Default::default()
        };
        if fonts.is_empty() {
            state.log(
                "error",
                "没找到任何中文字体（msyh.ttc / simhei.ttf），界面文字会显示成方块",
            );
        }
        state.browse = crate::state::BrowseState::new(state.catalog.vault_path.clone(), true);
        state.log(
            "info",
            "纯离线模式已锁定：未启动网络线程，不会启动或连接 engine，不读取微信进程或内存",
        );
        Self {
            state,
            net: None,
            events: receiver,
            scroll_to_bottom: false,
            tray: None,
            last_tray_bot: None,
            picker_target: None,
            pending_quick_add: None,
            pending_reload_at: None,
            catalog_rx: None,
            catalog_reload_rx: None,
            catalog_reload_dirty: false,
            catalog_reload_full: false,
            catalog_preview_rx: None,
            catalog_preview_req_id: 0,
            browse_vault_jobs: Vec::new(),
            #[cfg(feature = "screenshot")]
            autopick: false,
        }
    }

    /// 把工作线程这一帧攒下的消息全部吃掉。
    ///
    /// 用 while + try_recv 而不是只取一条：一帧里可能到了十几条事件
    /// （一条消息 + 一条决策 + 几行日志），分十几帧显示会闪。
    fn drain_events(&mut self) {
        let mut got_message = false;
        let mut just_connected = false;
        while let Ok(event) = self.events.try_recv() {
            let is_message_event =
                matches!(&event, NetEvent::Event { name, .. } if name == "message");
            if matches!(&event, NetEvent::Connected { .. }) {
                just_connected = true;
            }
            if self.state.apply(event) && is_message_event {
                got_message = true;
            }
        }
        if let Some((id, cmd)) = self.state.allow_add_outgoing.take() {
            self.dispatch_existing(id, cmd);
        }
        let follow_ups = std::mem::take(&mut self.state.engine_follow_up);
        for cmd in follow_ups {
            self.request(cmd);
        }
        // 连上立刻拉状态和会话列表，避免启动/重连后空白等 30 秒；
        // 若当前没有未保存的配置编辑，也预拉一次配置原文用于显示白名单/监控标识。
        if just_connected {
            let now = Instant::now();
            self.state.last_poll_at = now;
            self.state.last_sessions_at = now;
            self.request(Cmd::Status);
            self.request(Cmd::Sessions {
                limit: 200,
                refresh: false,
            });
            if !self.state.config.dirty {
                self.request(Cmd::ConfigGet);
            }
        }
        if !self.state.config.loading && !self.state.config.text.is_empty() {
            if let Some((wxid, display)) = self.pending_quick_add.take() {
                self.apply_contact_to_config_field("targets", wxid, display);
            }
        }
        // 有新消息时把视图拉到底部，否则用户看不到刚来的那条
        if got_message {
            self.scroll_to_bottom = true;
        }
    }

    /// 返回请求是否真正交给了网络工作线程（非 `#[must_use]`，现有只发不管结果的调用方无需逐个改）。
    fn request(&mut self, cmd: Cmd) -> bool {
        self.request_with_id(cmd).0
    }

    fn request_with_id(&mut self, cmd: Cmd) -> (bool, u64) {
        if self.state.offline_mode || self.net.is_none() {
            // 纯离线模式下任何实时请求都不能发出（双保险：状态锁 + 无 NetHandle）。
            // net 意外缺失时清掉调用方预先置上的 saving/loading，防按钮永久灰死。
            if !self.state.offline_mode {
                self.state.fail_unsent_request(&cmd);
            }
            self.state
                .log("warn", format!("纯离线模式拒绝实时请求 {}", cmd.op()));
            return (false, 0);
        }
        let id = self.state.begin_request(cmd.clone());
        let sent = self.dispatch_existing(id, cmd);
        (sent, id)
    }

    /// 发送已在 `AppState` 里用 `begin_request` 登记过的请求（供一键加白名单状态机排后续步骤用）。
    fn dispatch_existing(&mut self, id: u64, cmd: Cmd) -> bool {
        let sent = self
            .net
            .as_ref()
            .map(|n| n.send(id, cmd.clone()))
            .unwrap_or(false);
        if sent {
            return true;
        }
        // 工作线程已经没了（比如 panic）：把请求撤掉并报出来，
        // 否则 pending 里堆着永远等不到响应的 id。
        self.state.take_pending(id);
        self.state.fail_unsent_request(&cmd);
        self.state.reset_engine_panel_busy_on_send_failure(&cmd);
        if self
            .state
            .allow_add
            .as_ref()
            .is_some_and(|f| f.req_id == id)
        {
            self.state.allow_add = None;
            self.state
                .log("error", "工作线程已停止，加入发送白名单未完成（未保存）");
            return false;
        }
        self.state.log(
            "error",
            format!("无法提交请求 {}：工作线程已停止", cmd.op()),
        );
        false
    }

    /// 周期性拉状态和会话列表。
    ///
    /// 断线时不发：请求会在工作线程里直接回 not_connected，
    /// 白白往日志里刷错误。
    /// 发送成功后延时重读当前会话。
    ///
    /// # 为什么延时而不是立刻读
    ///
    /// 发送响应回来时微信可能还没把消息落进 SQLite（异步写 WAL）。
    /// 立刻读有可能读不到刚发的那条，导致本地气泡被"读空"——界面看起来
    /// 像消息丢了。等 600ms 再读，落库基本完成。
    ///
    /// 600ms 的依据：实测 send 返回后到消息出现在表里通常在 100~300ms。
    /// 多等一点比读空了好。
    fn maybe_reload_after_send(&mut self, now: Instant) {
        if !self.state.needs_reload_after_send {
            return;
        }
        match self.pending_reload_at {
            None => {
                self.pending_reload_at = Some(now + Duration::from_millis(600));
            }
            Some(at) if now >= at => {
                self.pending_reload_at = None;
                self.state.needs_reload_after_send = false;
                if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                    let limit = self.state.chat_limit;
                    self.request(Cmd::Read { target, limit });
                }
            }
            Some(_) => {}
        }
    }

    fn poll(&mut self, now: Instant) {
        // 放在连通性早退之前：断线/engine 假死期间的超龄 pending 也必须能回收。
        self.state.expire_stale_pending(now);
        if self.net.is_none() || !self.state.conn.is_connected() {
            return;
        }
        if now.duration_since(self.state.last_poll_at) >= STATUS_POLL {
            self.state.last_poll_at = now;
            self.request(Cmd::Status);
            // 外部工具/手动改了 bot-config.toml 时，在编辑区干净的前提下自动跟上最新已保存配置，
            // 避免标题栏白名单徽标一直停留在旧快照；有未保存草稿时绝不动编辑区。
            if self.state.allow_add.is_none()
                && !self.state.config.dirty
                && !self.state.config.saving
                && !self.state.config.loading
                && !self.state.config.path.is_empty()
            {
                let disk_mtime = std::fs::metadata(&self.state.config.path)
                    .and_then(|m| m.modified())
                    .ok();
                if disk_mtime.is_some() && disk_mtime != self.state.config.saved_mtime {
                    self.state.config.saved_mtime = disk_mtime;
                    self.request(Cmd::ConfigGet);
                }
            }
        }
        if now.duration_since(self.state.last_sessions_at) >= SESSIONS_POLL {
            self.state.last_sessions_at = now;
            // 注入读取实验模式下不做 30 秒自动后台查询：否则切换时承诺的「不点测试/手动查询就不注入」
            // 会被定时器打破（自动把 SQL 投给 payload）。用户手动「刷新」/「执行一次读取测试」不受此限。
            if !self.state.status_or_default().read.injects {
                self.request(Cmd::Sessions {
                    limit: 200,
                    refresh: false,
                });

                if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                    let limit = self.state.chat_limit;
                    self.request(Cmd::Read { target, limit });
                }
            }
        }

        // 截图构建：会话列表到手后自动选第一个，让截图里能看到真实消息。
        // 正式构建没有这一段（用户自己点）。
        #[cfg(feature = "screenshot")]
        if self.autopick && self.state.selected.is_none() && !self.state.sessions.is_empty() {
            self.autopick = false;
            let target = self.state.sessions[0].username.clone();
            self.state.selected = Some(0);
            self.state.messages_target = target.clone();
            self.request(Cmd::Read { target, limit: 40 });
        }
    }

    fn account_dir_opt(&self) -> Option<PathBuf> {
        let raw = self.state.catalog.account_dir.trim();
        (!raw.is_empty()).then(|| PathBuf::from(raw))
    }

    fn spawn_catalog_job(&mut self, ctx: &egui::Context, job: CatalogJob) {
        if self.catalog_rx.is_some() {
            self.state.catalog.error = Some("已有后台任务在运行，请稍候".into());
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.catalog_rx = Some(rx);
        self.state.catalog.busy = true;
        self.state.catalog.error = None;
        self.state.catalog.last_report.clear();
        self.state.catalog.status = "后台处理中…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let event = match job {
                CatalogJob::Discover { vault, account_dir } => {
                    let result = load_snapshot_any(&vault, account_dir)
                        .and_then(|snap| discover_chats(&snap).map_err(|e| e.to_string()));
                    CatalogEvent::Discovered(result)
                }
                CatalogJob::Ingest {
                    db,
                    vault,
                    account_dir,
                    rule,
                    mode,
                } => {
                    let result = (|| -> std::result::Result<ImportReport, String> {
                        let mut cat = Catalog::open(&db).map_err(|e| e.to_string())?;
                        let snap = load_snapshot_any(&vault, account_dir)?;
                        ingest_wechat_with_mode(&mut cat, &snap, &rule, mode, &mut |_| {})
                            .map_err(|e| e.to_string())
                    })();
                    CatalogEvent::Ingested(result)
                }
                CatalogJob::Import {
                    db,
                    path,
                    format,
                    conversation,
                    mode,
                } => {
                    let result = (|| -> std::result::Result<ImportReport, String> {
                        let mut cat = Catalog::open(&db).map_err(|e| e.to_string())?;
                        import_file_with_mode(
                            &mut cat,
                            &path,
                            format,
                            &ExternalOptions {
                                conversation,
                                label: None,
                            },
                            mode,
                        )
                        .map_err(|e| e.to_string())
                    })();
                    CatalogEvent::Imported(result)
                }
                CatalogJob::ExportSite { db, out, options } => {
                    let result =
                        (|| -> std::result::Result<wxlink_catalog::site::SiteReport, String> {
                            let catalog = Catalog::open_read_only(&db)
                                .map_err(|e| format!("只读打开档案库失败：{e}"))?;
                            wxlink_catalog::site::export_site(&catalog, &out, &options)
                                .map_err(|e| e.to_string())
                        })();
                    CatalogEvent::SiteExported(result)
                }
                CatalogJob::PreviewOrphans { db } => {
                    let result = Catalog::open_read_only(&db)
                        .map_err(|e| format!("只读打开档案库失败：{e}"))
                        .and_then(|cat| {
                            cat.preview_unreferenced_attachments()
                                .map_err(|e| e.to_string())
                        });
                    CatalogEvent::OrphanPreviewed(result)
                }
                CatalogJob::ApplyOrphans { db } => {
                    let result = Catalog::open(&db)
                        .map_err(|e| format!("打开档案库失败：{e}"))
                        .and_then(|cat| {
                            cat.gc_unreferenced_attachments(true)
                                .map_err(|e| e.to_string())
                        });
                    CatalogEvent::OrphansApplied(result)
                }
                CatalogJob::BackupMedia {
                    repo,
                    account_dir,
                    options,
                } => {
                    let repaint_ctx = ctx.clone();
                    let result =
                        repo_store::backup_media(&repo, &account_dir, &options, &mut |msg| {
                            let _ = msg;
                            repaint_ctx.request_repaint();
                        })
                        .map_err(|e| e.to_string());
                    CatalogEvent::MediaBackedUp(result)
                }
                CatalogJob::PrunePreview { repo, options } => {
                    let result = repo_store::prune_repository(&repo, &options, false)
                        .map_err(|e| e.to_string());
                    CatalogEvent::PrunePreviewed(result)
                }
                CatalogJob::PruneApply { repo, options } => {
                    let result = repo_store::prune_repository(&repo, &options, true)
                        .map_err(|e| e.to_string());
                    CatalogEvent::PruneApplied(result)
                }
            };
            let _ = tx.send(event);
            ctx.request_repaint();
        });
    }

    fn poll_catalog(&mut self) {
        let Some(rx) = self.catalog_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(event) => {
                self.catalog_rx = None;
                self.state.catalog.busy = false;
                match event {
                    CatalogEvent::Discovered(Ok(chats)) => {
                        self.state.catalog.chats = chats;
                        self.state.catalog.selected_chats.clear();
                        self.state.catalog.status = format!(
                            "扫描到 {} 个候选会话；勾选后设置范围并解析。",
                            self.state.catalog.chats.len()
                        );
                    }
                    CatalogEvent::Discovered(Err(e)) => {
                        self.state.catalog.error = Some(e);
                    }
                    CatalogEvent::Ingested(Ok(rep)) => {
                        self.state.catalog.last_report = report_line("解析", &rep);
                        self.state.catalog.status = "解析完成，已刷新档案库".into();
                        self.reload_catalog();
                    }
                    CatalogEvent::Ingested(Err(e)) => {
                        self.state.catalog.error = Some(e);
                    }
                    CatalogEvent::Imported(Ok(rep)) => {
                        self.state.catalog.last_report = report_line("导入", &rep);
                        self.state.catalog.status = "外部记录已导入，已刷新档案库".into();
                        self.reload_catalog();
                    }
                    CatalogEvent::Imported(Err(e)) => {
                        self.state.catalog.error = Some(e);
                    }
                    CatalogEvent::SiteExported(Ok(report)) => {
                        self.state.catalog.suggest_next_site_dir();
                        let note = if report.images_need_key > 0
                            || report.attachments_missing > 0
                            || report.images_skipped > 0
                        {
                            format!(
                                "；未发布：缺密钥图片 {}，源文件缺失 {}，暂不可预览图片 {}",
                                report.images_need_key,
                                report.attachments_missing,
                                report.images_skipped
                            )
                        } else {
                            String::new()
                        };
                        self.state.catalog.last_report = format!(
                            "静态站点：{} 个会话 / {} 条消息 / {} 个附件 / {:.1} KiB{}",
                            report.conversations,
                            report.messages,
                            report.media_files,
                            report.bytes_written as f64 / 1024.0,
                            note
                        );
                        self.state.catalog.status = format!(
                            "静态站点已生成：{}；用浏览器打开目录里的 index.html（不联网）",
                            report.output
                        );
                    }
                    CatalogEvent::SiteExported(Err(e)) => {
                        self.state.catalog.error = Some(format!("生成静态站点失败：{e}"));
                    }
                    CatalogEvent::OrphanPreviewed(Ok(rep)) => {
                        self.state.catalog.status = format!(
                            "无主附件预览完成：{} 个 / {} 字节（未做任何修改）",
                            rep.candidates, rep.total_bytes
                        );
                        self.state.catalog.gc_preview = Some(rep);
                    }
                    CatalogEvent::OrphanPreviewed(Err(e)) => {
                        self.state.catalog.error = Some(format!("无主附件预览失败：{e}"));
                    }
                    CatalogEvent::OrphansApplied(Ok(rep)) => {
                        self.state.catalog.gc_preview = None;
                        self.reload_catalog();
                        self.state.catalog.status = format!(
                            "无主附件清理完成：移除记录 {} 行、删除文件 {} 个，释放 {} 字节{}",
                            rep.removed_rows,
                            rep.removed_files,
                            rep.total_bytes,
                            if rep.warnings.is_empty() {
                                String::new()
                            } else {
                                format!(
                                    "（{} 条路径保护提示，部分文件保留未删）",
                                    rep.warnings.len()
                                )
                            }
                        );
                    }
                    CatalogEvent::OrphansApplied(Err(e)) => {
                        self.state.catalog.error = Some(format!("清理无主附件失败：{e}"));
                    }
                    CatalogEvent::MediaBackedUp(Ok(rep)) => {
                        self.state.catalog.last_report = format!(
                            "媒体备份：扫描 {}，新入库 {}，未变 {}，超限跳过 {}，失败 {}；新增 {} 字节",
                            rep.scanned, rep.stored, rep.unchanged, rep.oversize, rep.errors, rep.bytes_added
                        );
                        self.state.catalog.status = if rep.errors > 0 {
                            format!(
                                "媒体备份部分完成：{} 个文件失败，重跑会自动跳过未变项",
                                rep.errors
                            )
                        } else {
                            "附件媒体备份完成（已归档到备份仓库 media/，微信清理源文件不影响已备份内容）".into()
                        };
                    }
                    CatalogEvent::MediaBackedUp(Err(e)) => {
                        self.state.catalog.error = Some(format!("附件媒体备份失败：{e}"));
                    }
                    CatalogEvent::PrunePreviewed(Ok(rep)) => {
                        let options = PruneOptions {
                            keep_db_versions: rep.keep_db_versions,
                            keep_media_versions: rep.keep_media_versions,
                            min_object_age_hours: rep.min_object_age_hours,
                        };
                        self.state.catalog.status =
                            "旧备份预览已生成（未修改任何文件），核对清单后可确认清理".into();
                        self.state.catalog.prune_preview = Some(PrunePreviewState {
                            vault_input: self.state.catalog.vault_path.trim().to_string(),
                            options,
                            report: rep,
                        });
                    }
                    CatalogEvent::PrunePreviewed(Err(e)) => {
                        self.state.catalog.error = Some(format!("旧备份预览失败：{e}"));
                    }
                    CatalogEvent::PruneApplied(Ok(rep)) => {
                        self.state.catalog.prune_preview = None;
                        self.state.catalog.status = format!(
                            "旧备份清理完成：移除历史条目 {} 条，删除未引用对象文件 {} 个，实际释放 {} 字节{}",
                            rep.history_entries_to_remove,
                            rep.object_files_deleted,
                            rep.bytes_freed,
                            if rep.warnings.is_empty() {
                                String::new()
                            } else {
                                format!("（{} 条清理警告）", rep.warnings.len())
                            }
                        );
                    }
                    CatalogEvent::PruneApplied(Err(e)) => {
                        self.state.catalog.error = Some(format!("旧备份清理失败：{e}"));
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.catalog_rx = None;
                self.state.catalog.busy = false;
                self.state.catalog.error = Some("后台任务意外退出".into());
            }
        }
    }

    fn reload_catalog(&mut self) {
        self.request_catalog_load(true);
    }

    fn reload_messages(&mut self) {
        self.state.catalog.preview = None;
        self.request_catalog_load(false);
    }

    /// 把档案库 SQL 查询放到后台线程执行，UI 线程立即返回（修「切档案页/查询卡死界面」）。
    fn request_catalog_load(&mut self, full: bool) {
        if full {
            self.state.catalog.gc_preview = None;
        }
        let raw = self.state.catalog.db_path.trim().to_string();
        if raw.is_empty() {
            self.state.catalog.error = Some("档案库文件路径为空".into());
            return;
        }
        if self.catalog_reload_rx.is_some() {
            self.catalog_reload_dirty = true;
            self.catalog_reload_full |= full;
            return;
        }
        let db = PathBuf::from(&raw);
        let query = self.state.catalog.view_query();
        let (tx, rx) = mpsc::channel::<CatalogReloadResult>();
        self.catalog_reload_rx = Some(rx);
        let spawned = std::thread::Builder::new()
            .name("wxlink-catalog-load".into())
            .spawn(move || {
                let res = load_catalog_view(&db, &query, full);
                let _ = tx.send(res);
            });
        if let Err(e) = spawned {
            self.catalog_reload_rx = None;
            self.state.catalog.error = Some(format!("启动后台档案读取线程失败: {e}"));
        }
    }

    fn apply_catalog_reload(&mut self, r: CatalogReloadResult) {
        if let Some(e) = r.error {
            self.state.catalog.error = Some(e);
            return;
        }
        self.state.catalog.error = None;
        if r.full {
            self.state.catalog.conversations = r.conversations;
            self.state.catalog.sources = r.sources;
            self.state.catalog.stats = r.stats;
            self.state.catalog.rules = r.rules;
            self.state.catalog.known_kinds = r.known_kinds;
            if let Some(id) = self.state.catalog.selected_conversation {
                if !self.state.catalog.conversations.iter().any(|c| c.id == id) {
                    self.state.catalog.selected_conversation = None;
                }
            }
        }
        self.state.catalog.messages = r.messages;
        self.state.catalog.view_note = r.view_note;

        let status = &self.state.catalog.status;
        if status == "正在刷新档案库…" || status == "正在后台加载档案库…" {
            self.state.catalog.status = format!(
                "档案库已刷新：{} 个会话，{} 条消息",
                self.state
                    .catalog
                    .stats
                    .as_ref()
                    .map(|s| s.conversations)
                    .unwrap_or(0),
                self.state
                    .catalog
                    .stats
                    .as_ref()
                    .map(|s| s.messages)
                    .unwrap_or(0)
            );
        } else if status.starts_with("正在后台打开本地档案库") {
            self.state.catalog.status = format!(
                "已打开本地档案库（{} 个会话）；可继续导入外部记录、预览图片或导出静态站点。",
                self.state.catalog.conversations.len()
            );
        }
    }

    /// 收取后台档案重载与图片解码结果；只在 UI 线程做轻量赋值与纹理上传。
    fn poll_async_ui_work(&mut self, ctx: &egui::Context) {
        let mut retry_full: Option<bool> = None;
        if let Some(rx) = self.catalog_reload_rx.as_ref() {
            match rx.try_recv() {
                Ok(res) => {
                    self.catalog_reload_rx = None;
                    self.apply_catalog_reload(res);
                    if self.catalog_reload_dirty {
                        let full = self.catalog_reload_full;
                        self.catalog_reload_dirty = false;
                        self.catalog_reload_full = false;
                        retry_full = Some(full);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.catalog_reload_rx = None;
                    self.catalog_reload_dirty = false;
                    self.state.catalog.error = Some("后台档案加载任务意外退出".into());
                }
            }
        }
        if let Some(full) = retry_full {
            self.request_catalog_load(full);
        }

        let preview_ev = self
            .catalog_preview_rx
            .as_ref()
            .and_then(|rx| match rx.try_recv() {
                Ok(d) => Some(Some(d)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(None),
            });
        if let Some(done) = preview_ev {
            self.catalog_preview_rx = None;
            match done {
                Some(d) if d.message_id == self.catalog_preview_req_id => {
                    let next = match d.result {
                        Ok((info, img)) => {
                            let texture = ctx.load_texture(
                                format!("wxlink-archive-preview-{}", d.message_id),
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            ArchivePreview {
                                message_id: d.message_id,
                                title: d.title,
                                info,
                                texture: Some(texture),
                                error: None,
                            }
                        }
                        Err(e) => ArchivePreview {
                            message_id: d.message_id,
                            title: d.title,
                            info: String::new(),
                            texture: None,
                            error: Some(e),
                        },
                    };
                    self.state.catalog.preview = Some(next);
                }
                Some(_) => {
                    // 过期请求（用户已改看另一张图）：忽略，结果由最新请求自己的回调写。
                }
                None => {
                    self.state.catalog.error = Some("后台图片解码任务意外退出".into());
                }
            }
        }
    }

    fn handle_browse_action(
        &mut self,
        ctx: &egui::Context,
        action: crate::view::browse::BrowseAction,
    ) {
        use crate::state::BrowseTab;
        use crate::view::browse::BrowseAction as A;
        match action {
            A::ChangeTab(tab) => {
                self.state.browse.switch_tab(tab);
                if self.state.browse.tab_needs_auto_query(tab) {
                    self.start_browse_tab(ctx, tab);
                }
            }
            A::ChangeSource(source) => {
                let prev = self.state.browse.source;
                self.state
                    .browse
                    .set_source(source, self.state.offline_mode);
                if self.state.browse.source != prev {
                    let tab = self.state.browse.tab;
                    self.start_browse_tab(ctx, tab);
                }
            }
            A::QueryTab(tab) => {
                self.state.browse.set_offset(tab, 0);
                self.start_browse_tab(ctx, tab);
            }
            A::SetOffset { tab, offset } => {
                self.state.browse.set_offset(tab, offset);
                self.start_browse_tab(ctx, tab);
            }
            A::JumpToGroupMembers(group) => {
                self.state.browse.jump_to_group_members(&group);
                self.state.browse.auto_load_done = true;
                self.start_browse_tab(ctx, BrowseTab::GroupMembers);
            }
            A::OpenUrl(url) => {
                if url.starts_with("https://") || url.starts_with("http://") {
                    #[cfg(windows)]
                    if let Err(e) = std::process::Command::new("explorer.exe").arg(&url).spawn() {
                        self.state.browse.notice = format!("打开链接失败：{e}");
                    }
                } else {
                    self.state.browse.notice = "链接格式不受支持（仅打开 http/https 链接）".into();
                }
            }
        }
    }

    fn start_browse_tab(&mut self, ctx: &egui::Context, tab: crate::state::BrowseTab) {
        use crate::state::BrowseSource;
        if tab == crate::state::BrowseTab::GroupMembers
            && self
                .state
                .browse
                .group_members
                .group_input
                .trim()
                .is_empty()
        {
            self.state.browse.group_members.error = None;
            self.state.browse.clear_loading_for_tab(tab);
            self.state.browse.notice =
                "输入群 wxid 或唯一精确群名后点「查询」，或在「通讯录/好友」标签点群右侧「成员」"
                    .into();
            return;
        }
        self.state.browse.notice.clear();
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0);
        let q = match self.state.browse.build_tab_query(tab, now_unix) {
            Ok(q) => q,
            Err(msg) => {
                self.state.browse.mark_local_error(tab, msg);
                return;
            }
        };

        let source = if self.state.offline_mode {
            self.state.browse.set_source(BrowseSource::Vault, true);
            BrowseSource::Vault
        } else {
            self.state.browse.source
        };

        match source {
            BrowseSource::Live => {
                self.state.browse.mark_loading(&q);
                if !self.request(Cmd::Browse { query: q.clone() }) {
                    self.state.browse.apply_result(
                        &q,
                        Err("实时查询未发出（未连接 engine 或处于离线模式）；可点「刷新」重试或切到「离线仓库」"
                            .into()),
                    );
                }
            }
            BrowseSource::Vault => {
                let vault_path = self.state.browse.vault_path.trim().to_string();
                if vault_path.is_empty() {
                    self.state
                        .browse
                        .mark_local_error(tab, "请先填写离线仓库/快照目录路径".into());
                    return;
                }
                if self.browse_vault_jobs.len() >= 8 {
                    self.state
                        .browse
                        .mark_local_error(tab, "本地仓库读取任务较多，请稍候再试".into());
                    return;
                }
                self.state.browse.mark_loading(&q);
                let (tx, rx) = mpsc::channel();
                let ctx_wake = ctx.clone();
                let q_thread = q.clone();
                let spawned = std::thread::Builder::new()
                    .name("wxlink-browse-vault".into())
                    .spawn(move || {
                        let res = (|| -> std::result::Result<crate::state::BrowseData, String> {
                            let vault =
                                wxlink_vault::Vault::open(std::path::Path::new(&vault_path))
                                    .map_err(|e| e.to_string())?;
                            q_thread.run_vault(&vault).map_err(|e| e.to_string())
                        })();
                        let _ = tx.send(res);
                        ctx_wake.request_repaint();
                    });
                match spawned {
                    Ok(h) => {
                        drop(h);
                        self.browse_vault_jobs.push((q, rx));
                    }
                    Err(e) => {
                        self.state
                            .browse
                            .apply_result(&q, Err(format!("启动本地读取线程失败：{e}")));
                    }
                }
            }
        }
    }

    fn poll_browse_vault_jobs(&mut self) {
        if self.browse_vault_jobs.is_empty() {
            return;
        }
        let mut old = std::mem::take(&mut self.browse_vault_jobs);
        let mut keep = Vec::with_capacity(old.len());
        for (q, rx) in old.drain(..) {
            match rx.try_recv() {
                Ok(res) => {
                    self.state.browse.apply_result(&q, res);
                }
                Err(TryRecvError::Empty) => keep.push((q, rx)),
                Err(TryRecvError::Disconnected) => {
                    self.state
                        .browse
                        .apply_result(&q, Err("本地仓库读取线程意外退出".into()));
                }
            }
        }
        self.browse_vault_jobs = keep;
    }

    fn handle_catalog_action(&mut self, ctx: &egui::Context, action: CatalogAction) {
        self.state.catalog.error = None;
        match action {
            CatalogAction::Refresh => {
                self.reload_catalog();
                self.state.catalog.status = "正在刷新档案库…".to_string();
            }
            CatalogAction::Discover => {
                let vault = PathBuf::from(self.state.catalog.vault_path.trim());
                if self.state.catalog.vault_path.trim().is_empty() {
                    self.state.catalog.error = Some("请先填写备份仓库路径".into());
                    return;
                }
                let account_dir = self.account_dir_opt();
                self.spawn_catalog_job(ctx, CatalogJob::Discover { vault, account_dir });
            }
            CatalogAction::SaveRule => {
                let mut rule = match self.state.catalog.build_rule() {
                    Ok(rule) => rule,
                    Err(e) => {
                        self.state.catalog.error = Some(e);
                        return;
                    }
                };
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                match Catalog::open(&db).and_then(|mut cat| cat.save_rule(&mut rule)) {
                    Ok(id) => {
                        self.state.catalog.status = format!("已保存规则：{}（id={id}）", rule.name);
                        self.reload_catalog();
                    }
                    Err(e) => self.state.catalog.error = Some(format!("保存规则失败: {e}")),
                }
            }
            CatalogAction::RunIngest => {
                let rule = match self.state.catalog.build_rule() {
                    Ok(rule) => rule,
                    Err(e) => {
                        self.state.catalog.error = Some(e);
                        return;
                    }
                };
                if self.state.catalog.chats.is_empty() {
                    self.state.catalog.error =
                        Some("还没有扫描聊天列表；先点“扫描聊天列表”，否则可能解析全部会话".into());
                    return;
                }
                let vault = PathBuf::from(self.state.catalog.vault_path.trim());
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                let account_dir = self.account_dir_opt();
                self.spawn_catalog_job(
                    ctx,
                    CatalogJob::Ingest {
                        db,
                        vault,
                        account_dir,
                        rule,
                        mode: self.state.catalog.rule_mode,
                    },
                );
            }
            CatalogAction::LoadRule(index) => {
                if let Some(rule) = self.state.catalog.rules.get(index).cloned() {
                    self.state.catalog.apply_rule(&rule);
                    self.state.catalog.status =
                        format!("已载入规则「{}」，点“按当前范围解析入库”执行", rule.name);
                }
            }
            CatalogAction::DeleteRule(id) => {
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                match Catalog::open(&db).and_then(|mut cat| cat.delete_rule(id)) {
                    Ok(_) => {
                        self.state.catalog.status = "规则已删除".into();
                        self.reload_catalog();
                    }
                    Err(e) => self.state.catalog.error = Some(format!("删除规则失败: {e}")),
                }
            }
            CatalogAction::SelectConversation(id) => {
                self.state.catalog.selected_conversation = id;
                self.state.catalog.messages.clear();
                self.reload_messages();
            }
            CatalogAction::ApplyFilter => {
                if !self.state.catalog.view_days.trim().is_empty()
                    && self
                        .state
                        .catalog
                        .view_days
                        .trim()
                        .parse::<i64>()
                        .map(|n| n <= 0)
                        .unwrap_or(true)
                {
                    self.state.catalog.error = Some("最近天数需要正整数或留空".into());
                    return;
                }
                self.reload_messages();
            }
            CatalogAction::Import => {
                let raw = self.state.catalog.import_path.trim();
                if raw.is_empty() {
                    self.state.catalog.error = Some("请填写要导入的外部文件路径".into());
                    return;
                }
                let format = match ImportFormat::parse(&self.state.catalog.import_format) {
                    Ok(f) => f,
                    Err(e) => {
                        self.state.catalog.error = Some(e.to_string());
                        return;
                    }
                };
                let conversation = {
                    let c = self.state.catalog.import_conversation.trim();
                    (!c.is_empty()).then(|| c.to_string())
                };
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                self.spawn_catalog_job(
                    ctx,
                    CatalogJob::Import {
                        db,
                        path: PathBuf::from(raw),
                        format,
                        conversation,
                        mode: self.state.catalog.import_mode,
                    },
                );
            }
            CatalogAction::PreviewAttachment(message_id) => {
                self.preview_catalog_image(ctx, message_id);
            }
            CatalogAction::OpenAttachment(message_id) => {
                self.open_catalog_attachment(message_id);
            }
            CatalogAction::ClosePreview => {
                self.state.catalog.preview = None;
            }
            CatalogAction::ExportSite => {
                let Some(raw_out) = (!self.state.catalog.site_out.trim().is_empty())
                    .then(|| self.state.catalog.site_out.trim().to_string())
                else {
                    self.state.catalog.error = Some("请填写静态站点的输出目录".into());
                    return;
                };
                let key_raw = self.state.catalog.media_key.trimmed().map(str::to_string);
                let v2_image_key = match key_raw {
                    Some(raw) => match wxlink_catalog::assets::parse_aes16_key(&raw) {
                        Ok(key) => Some(key),
                        Err(e) => {
                            self.state.catalog.error = Some(format!("V2 图片密钥格式无效：{e}"));
                            return;
                        }
                    },
                    None => None,
                };
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                self.spawn_catalog_job(
                    ctx,
                    CatalogJob::ExportSite {
                        db,
                        out: PathBuf::from(raw_out),
                        options: wxlink_catalog::site::SiteOptions {
                            title: "WxLink 离线聊天档案".into(),
                            v2_image_key,
                        },
                    },
                );
            }
            CatalogAction::PreviewOrphans => {
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                if !db.is_file() {
                    self.state.catalog.error =
                        Some("档案库文件不存在；请先点“打开/新建”创建档案库".into());
                    return;
                }
                self.spawn_catalog_job(ctx, CatalogJob::PreviewOrphans { db });
            }
            CatalogAction::ApplyOrphans => {
                let db = PathBuf::from(self.state.catalog.db_path.trim());
                if !db.is_file() {
                    self.state.catalog.error = Some("档案库文件不存在".into());
                    return;
                }
                self.spawn_catalog_job(ctx, CatalogJob::ApplyOrphans { db });
            }
            CatalogAction::DismissOrphans => {
                self.state.catalog.gc_preview = None;
            }
            CatalogAction::BackupMedia => {
                let repo = self.state.catalog.vault_path.trim().to_string();
                let account = self.state.catalog.account_dir.trim().to_string();
                if repo.is_empty() || account.is_empty() {
                    self.state.catalog.error = Some(
                        "媒体备份需要同时填写“备份仓库”和“原账号目录”（纯文件复制，不读进程内存）"
                            .into(),
                    );
                    return;
                }
                let options = match self.state.catalog.media_options() {
                    Ok(o) => o,
                    Err(e) => {
                        self.state.catalog.error = Some(e);
                        return;
                    }
                };
                self.spawn_catalog_job(
                    ctx,
                    CatalogJob::BackupMedia {
                        repo: PathBuf::from(repo),
                        account_dir: PathBuf::from(account),
                        options,
                    },
                );
            }
            CatalogAction::PreviewPrune => {
                let repo = self.state.catalog.vault_path.trim().to_string();
                if repo.is_empty() || !Path::new(&repo).is_dir() {
                    self.state.catalog.error =
                        Some("备份仓库目录不存在；请先填写正确的备份仓库路径".into());
                    return;
                }
                let options = match self.state.catalog.current_prune_options() {
                    Ok(o) => o,
                    Err(e) => {
                        self.state.catalog.error = Some(e);
                        return;
                    }
                };
                self.spawn_catalog_job(
                    ctx,
                    CatalogJob::PrunePreview {
                        repo: PathBuf::from(repo),
                        options,
                    },
                );
            }
            CatalogAction::ApplyPrune => {
                if !self.state.catalog.prune_preview_matches() {
                    self.state.catalog.error =
                        Some("备份仓库路径或保留参数已修改，请重新预览后再确认清理".into());
                    return;
                }
                let (repo, options) = match self.state.catalog.prune_preview.as_ref() {
                    Some(p) => (PathBuf::from(&p.vault_input), p.options),
                    None => {
                        self.state.catalog.error = Some("还没有旧备份预览结果".into());
                        return;
                    }
                };
                self.spawn_catalog_job(ctx, CatalogJob::PruneApply { repo, options });
            }
            CatalogAction::DismissPrune => {
                self.state.catalog.prune_preview = None;
            }
        }
    }

    /// 离线图片预览只读 Catalog 和归档附件；明文/解密像素直接上传成内存纹理，
    /// 不生成临时图片，也不改写数据库或原件。只有用户显式点开时才做。
    fn preview_catalog_image(&mut self, ctx: &egui::Context, message_id: i64) {
        let Some((title, stored_path)) = self
            .state
            .catalog
            .messages
            .iter()
            .find(|message| message.id == message_id)
            .and_then(|message| message.attachment.as_ref())
            .map(|att| (att.original_name.clone(), att.stored_path.clone()))
        else {
            self.state.catalog.error = Some("找不到这条消息对应的已归档附件".into());
            return;
        };
        let key = match self.state.catalog.media_key.trimmed() {
            Some(raw) => match wxlink_catalog::assets::parse_aes16_key(raw) {
                Ok(key) => Some(key),
                Err(e) => {
                    self.state.catalog.preview = Some(ArchivePreview {
                        message_id,
                        title,
                        info: String::new(),
                        texture: None,
                        error: Some(format!("V2 图片密钥格式无效：{e}")),
                    });
                    return;
                }
            },
            None => None,
        };
        let db = PathBuf::from(self.state.catalog.db_path.trim());
        self.catalog_preview_req_id = message_id;
        self.state.catalog.preview = Some(ArchivePreview {
            message_id,
            title: title.clone(),
            info: "正在后台读取并解码图片…".to_string(),
            texture: None,
            error: None,
        });
        let (tx, rx) = mpsc::channel::<CatalogPreviewDecoded>();
        let wake_ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("wxlink-archive-preview".into())
            .spawn(move || {
                let result = (|| -> std::result::Result<(String, egui::ColorImage), String> {
                    let catalog = Catalog::open_read_only(&db)
                        .map_err(|e| format!("只读打开档案库失败：{e}"))?;
                    let path = wxlink_catalog::attachment_abs_path(&catalog, &stored_path);
                    let image = wxlink_catalog::assets::load_offline_image(&path, key)
                        .map_err(|e| e.to_string())?;
                    let (width, height, rgba) = decode_archive_preview(&image.bytes, image.mime)?;
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let origin = if image.was_decrypted() {
                        format!("离线解密 {}", image.version)
                    } else {
                        "未加密图片".to_string()
                    };
                    let info = format!(
                        "{} · {} × {} · {} · {:.1} KiB · 仅内存预览，原件未改动",
                        image.mime,
                        width,
                        height,
                        origin,
                        image.bytes.len() as f64 / 1024.0
                    );
                    Ok((info, pixels))
                })();
                let _ = tx.send(CatalogPreviewDecoded {
                    message_id,
                    title,
                    result,
                });
                wake_ctx.request_repaint();
            });
        if let Err(e) = spawned {
            self.state.catalog.preview = Some(ArchivePreview {
                message_id,
                title: "图片预览".into(),
                info: String::new(),
                texture: None,
                error: Some(format!("启动后台图片解码线程失败: {e}")),
            });
            return;
        }
        self.catalog_preview_rx = Some(rx);
    }

    /// 未加密的普通附件交给系统默认程序；密文 `.dat` 不直接外发。
    fn open_catalog_attachment(&mut self, message_id: i64) {
        let Some(att) = self
            .state
            .catalog
            .messages
            .iter()
            .find(|message| message.id == message_id)
            .and_then(|message| message.attachment.as_ref())
            .cloned()
        else {
            self.state.catalog.error = Some("找不到这条消息对应的已归档附件".into());
            return;
        };
        if att.ext.eq_ignore_ascii_case("dat")
            || att.original_name.to_ascii_lowercase().ends_with(".dat")
        {
            self.state.catalog.error =
                Some("加密的 .dat 原件不能直接交给系统程序；请用“离线预览图片”".into());
            return;
        }
        let opened = (|| -> std::result::Result<PathBuf, String> {
            let db = PathBuf::from(self.state.catalog.db_path.trim());
            let catalog =
                Catalog::open_read_only(&db).map_err(|e| format!("只读打开档案库失败：{e}"))?;
            let path = wxlink_catalog::attachment_abs_path(&catalog, &att.stored_path);
            if !path.is_file() {
                return Err(format!("归档附件文件缺失：{}", path.display()));
            }
            #[cfg(windows)]
            std::process::Command::new("explorer.exe")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("无法请求系统打开附件：{e}"))?;
            #[cfg(not(windows))]
            return Err("当前桌面预览只支持 Windows 系统关联程序".into());
            Ok(path)
        })();
        match opened {
            Ok(_) => {
                self.state.catalog.status =
                    format!("已请求系统默认程序打开：{}", att.original_name);
            }
            Err(e) => self.state.catalog.error = Some(format!("打开附件失败：{e}")),
        }
    }

    fn handle_top(&mut self, ctx: &egui::Context, action: TopAction) {
        // 窗口自身的最小化/最大化/关闭/拖拽，以及纯本地日志浮层的开合在纯离线模式下同样可用，
        // 所以放在 offline_mode 提前返回之前处理。
        match action {
            TopAction::ToggleLogPanel => {
                self.state.toggle_log_panel();
                return;
            }
            TopAction::CloseLogPanel => {
                self.state.close_log_panel();
                return;
            }
            TopAction::WindowDragStart => {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                return;
            }
            TopAction::WindowMinimize => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                return;
            }
            TopAction::WindowToggleMaximize => {
                let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                return;
            }
            TopAction::WindowClose => {
                // 与系统原生关闭键走同一条路径：下一帧 close_requested()=true，
                // 由 ui() 开头的逻辑决定收进托盘（在线）还是直接退出（离线或无托盘）。
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            TopAction::OpenAccessControl => {
                self.state.config.form_section = crate::view::config::FormSection::AccessControl;
                self.state.config.tab = crate::state::ConfigTab::Form;
                self.state.config.sidebar_filter.clear();
                self.open_config();
                return;
            }
            _ => {}
        }
        if self.state.offline_mode {
            return;
        }
        match action {
            TopAction::Reconnect => {
                self.state.engine_panel.stop_busy = false;
                self.state.engine_panel.confirm_stop = false;
                self.state.conn = crate::state::ConnState::Connecting;
                self.state.log("info", "用户请求重连");
                if let Some(net) = self.net.as_ref() {
                    net.reconnect();
                }
            }
            TopAction::OpenConfig => self.open_config(),
            TopAction::OpenAccessControl => {
                unreachable!("访问控制入口已在 offline_mode 判断前统一处理")
            }
            TopAction::OpenConfigBasic => {
                self.state.config.form_section = crate::view::config::FormSection::Basic;
                self.open_config();
            }
            TopAction::OpenRecallSettings => self.open_recall_settings(),
            TopAction::OpenDrafts => self.open_drafts_window(),
            TopAction::ToggleBot(running) => {
                let live = self.state.status_or_default().bot.live;
                self.request(Cmd::BotSet { running, live });
            }
            TopAction::ToggleLive(live) => {
                let running = self.state.status_or_default().bot.running;
                // 只切 live 而不动 running：用户想改的是「发不发真消息」，
                // 不是「启不启动」。把 running 一起改掉会让人以为误关了。
                self.request(Cmd::BotSet { running, live });
            }
            TopAction::ToggleWatch(running) => {
                let targets = self.watch_targets_for_control(false);
                if running && targets.is_empty() {
                    self.state.log(
                        "warn",
                        "无法启动监控：配置里 targets 为空，请先添加要监控的会话",
                    );
                    self.open_config();
                } else {
                    self.request(Cmd::WatchSet { running, targets });
                }
            }
            TopAction::RestartWatch => {
                let targets = self.watch_targets_for_control(true);
                if targets.is_empty() {
                    self.state
                        .log("warn", "无法重启监控：未找到任何 targets，请先检查配置");
                    self.open_config();
                } else {
                    self.request(Cmd::WatchSet {
                        running: true,
                        targets,
                    });
                }
            }
            TopAction::ToggleEnginePanel => {
                self.state.engine_panel.open = !self.state.engine_panel.open;
                if self.state.engine_panel.open {
                    // 每次重新展开时收起上一次未完成的二次确认，避免隔了半天误点确认。
                    self.state.engine_panel.confirm_inject = false;
                    self.state.engine_panel.confirm_stop = false;
                    // 与日志浮层双向互斥：两个浮层默认都靠右展开，同时开着会互相遮挡。
                    self.state.close_log_panel();
                    if self.state.conn.is_connected()
                        && self.state.config.path.is_empty()
                        && !self.state.config.loading
                    {
                        self.state.config.loading = true;
                        self.request(Cmd::ConfigGet);
                    }
                }
            }
            TopAction::EngineRefresh => {
                if self.state.conn.is_connected() {
                    self.state.start_engine_refresh();
                    self.request(Cmd::EngineRefresh);
                }
            }
            TopAction::RefreshSessionsNow => {
                if self.state.conn.is_connected() {
                    self.state
                        .log("info", "手动强制刷新会话列表（绕过 30 秒缓存）");
                    self.request(Cmd::Sessions {
                        limit: 200,
                        refresh: true,
                    });
                }
            }
            TopAction::ReadOnceNow => {
                // 仅用户显式点击「执行一次读取测试（会注入）」时到达这里：
                // 在当前读取模式下主动发起一次真实查询（注入模式下会触发按需注入），并把结果汇总回面板通知栏。
                if self.state.conn.is_connected() {
                    self.state.log(
                        "warn",
                        "按用户要求执行一次当前读取模式的读取测试（注入模式下将按需加载 payload）",
                    );
                    let (s1, id1) = self.request_with_id(Cmd::Sessions {
                        limit: 200,
                        refresh: true,
                    });
                    let mut sent_ids = Vec::with_capacity(2);
                    let mut unsent = 0usize;
                    if s1 {
                        sent_ids.push(id1);
                    } else {
                        unsent += 1;
                    }
                    if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                        let (s2, id2) = self.request_with_id(Cmd::Read {
                            target,
                            limit: self.state.chat_limit,
                        });
                        if s2 {
                            sent_ids.push(id2);
                        } else {
                            unsent += 1;
                        }
                    }
                    self.state.begin_read_test(sent_ids, unsent);
                }
            }
            TopAction::ReadModeSet { mode, resident } => {
                if self.state.conn.is_connected() {
                    self.state.start_read_mode_set(&mode);
                    self.request(Cmd::ReadModeSet { mode, resident });
                }
            }
            TopAction::AskInjectMode => {
                self.state.engine_panel.confirm_inject = true;
            }
            TopAction::CancelInjectMode => {
                self.state.engine_panel.confirm_inject = false;
            }
            TopAction::ToggleInjectResidentFlag => {
                self.state.engine_panel.enable_resident_with_inject =
                    !self.state.engine_panel.enable_resident_with_inject;
            }
            TopAction::ReloadEngineConfig => {
                if self.state.conn.is_connected() && !self.state.config.loading {
                    self.state.config.loading = true;
                    self.state.config.server_error = None;
                    self.request(Cmd::ConfigGet);
                }
            }
            TopAction::SetInjectConfig {
                resident,
                inject_mode,
            } => {
                if !self.state.conn.is_connected() {
                    self.state
                        .engine_panel
                        .set_notice(false, "尚未连接 engine，无法保存注入设置");
                } else if self.state.config.saving {
                    self.state
                        .engine_panel
                        .set_notice(false, "配置正在保存中，请稍候");
                } else if self.state.config.path.is_empty() {
                    if !self.state.config.loading {
                        self.state.config.loading = true;
                        self.request(Cmd::ConfigGet);
                    }
                    self.state
                        .engine_panel
                        .set_notice(false, "配置尚未加载完成，已发起读取，请稍后重试");
                } else if self.state.config.dirty {
                    self.state.engine_panel.set_notice(
                        false,
                        "配置窗口有未保存编辑，请先在「配置」中保存或重新加载",
                    );
                } else {
                    let base_text = self.state.config.text.clone();
                    match crate::view::config::model::from_toml(&base_text).and_then(|mut form| {
                        form.resident = resident;
                        form.inject_mode = inject_mode.clone();
                        crate::view::config::model::apply(&form, &base_text)
                            .map(|text| (form, text))
                    }) {
                        Ok((form, text)) => {
                            let base_rev = self.state.config.rev.clone();
                            self.state.config.form = form;
                            self.state.config.text = text.clone();
                            self.state.config.saving = true;
                            self.state.config.conflict = None;
                            self.state.engine_panel.begin_inject_cfg_save();
                            self.state.log(
                                "info",
                                format!(
                                    "引擎面板提交注入设置：resident={resident} inject_mode={inject_mode}"
                                ),
                            );
                            let sent = self.request(Cmd::ConfigSave { text, base_rev });
                            if !sent {
                                self.state.engine_panel.inject_cfg_saving = false;
                                self.state.engine_panel.set_notice(
                                    false,
                                    "注入设置请求未能发出（网络工作线程不可用），磁盘配置未改动",
                                );
                            }
                        }
                        Err(e) => {
                            self.state
                                .engine_panel
                                .set_notice(false, format!("更新配置失败：{e}"));
                        }
                    }
                }
            }
            TopAction::AskStopEngine => {
                self.state.ask_stop_engine();
            }
            TopAction::CancelStopEngine => {
                self.state.cancel_stop_engine();
            }
            TopAction::ConfirmStopEngine => {
                if self.state.conn.is_connected() && !self.state.engine_panel.stop_busy {
                    self.state.start_stop_engine();
                    self.request(Cmd::Shutdown);
                }
            }
            TopAction::WindowDragStart
            | TopAction::WindowMinimize
            | TopAction::WindowToggleMaximize
            | TopAction::WindowClose => unreachable!("window actions handled above"),
            TopAction::ToggleLogPanel | TopAction::CloseLogPanel => {
                unreachable!("日志浮层开合已在 offline_mode 判断前统一处理")
            }
        }
    }

    fn watch_targets_for_control(&self, prefer_config: bool) -> Vec<String> {
        let status_targets = &self.state.status_or_default().watch.targets;
        let cfg_targets = &self.state.config.form.targets;
        if prefer_config {
            if !cfg_targets.is_empty() {
                return cfg_targets.clone();
            }
            return status_targets.clone();
        }
        if !status_targets.is_empty() {
            status_targets.clone()
        } else {
            cfg_targets.clone()
        }
    }

    fn handle_sessions(&mut self, action: SessionAction) {
        if self.state.offline_mode {
            return;
        }
        match action {
            SessionAction::Select { index, target } => {
                if self.state.selected == Some(index) {
                    return;
                }
                self.state.selected = Some(index);
                self.state.bubbles.clear();
                self.state.chat_limit = crate::state::DEFAULT_CHAT_LIMIT;
                self.state.last_send_feedback = None;
                self.state.backup_prompt = None;
                self.state.messages_target = self
                    .state
                    .resolve_display_name(&target)
                    .map(str::to_string)
                    .unwrap_or_else(|| target.clone());
                self.state.messages_note = "正在读取…".to_string();
                self.state.bot_panel.test_result = None;
                let limit = self.state.chat_limit;
                self.request(Cmd::Read {
                    target: target.clone(),
                    limit,
                });
                if self.state.bot_panel.open && self.state.conn.is_connected() {
                    self.state.bot_panel.mood_busy = true;
                    self.request(Cmd::BotMood {
                        action: "get".into(),
                        target,
                        nickname: None,
                        mood: None,
                        fact: None,
                        index: None,
                    });
                }
            }
            SessionAction::Refresh => {
                self.state
                    .log("info", "手动刷新会话列表（会重新扫描，约 2 秒）");
                self.state.last_sessions_at = Instant::now();
                self.request(Cmd::Sessions {
                    limit: 200,
                    refresh: true,
                });
            }
            SessionAction::AddToConfig { wxid, display } => {
                self.quick_add_contact_to_config(wxid, display);
            }
        }
    }

    fn handle_chat(&mut self, action: ChatAction) {
        if self.state.offline_mode {
            return;
        }
        match action {
            ChatAction::Send {
                target,
                text,
                dry_run,
            } => {
                self.state.last_send_feedback = None;
                // 先本地追加一条自己发的气泡，等 engine 回读时再被真实数据替换。
                // 为什么不等 read 回来再显示：发送要 350~1300ms，
                // 用户按下发送后屏幕没反应会以为没发出去，然后连点。
                if !dry_run {
                    let now = crate::fmt::now_unix();
                    let msg = crate::dto::MessageItem {
                        time: now,
                        type_id: 1,
                        type_name: "文本".into(),
                        kind: "text".into(),
                        text: text.clone(),
                        is_self: true,
                        sender: "我".into(),
                        ..Default::default()
                    };
                    let side = crate::state::Side::Mine;
                    self.state.bubbles.push(crate::state::Bubble {
                        message: msg,
                        decision: None,
                        show_header: true,
                        side,
                        // ★ 标记成待确认：engine 稍后会把同一条消息推回来，
                        //   那时要替换这一条而不是再追加一条。
                        pending_self: true,
                    });
                    self.scroll_to_bottom = true;
                }
                self.request(Cmd::Send {
                    target,
                    text,
                    dry_run,
                });
            }
            ChatAction::Reload => {
                if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                    let limit = self.state.chat_limit;
                    self.state.messages_note = "正在读取…".to_string();
                    self.request(Cmd::Read { target, limit });
                }
            }
            ChatAction::LoadMore => {
                if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                    self.state.chat_limit =
                        (self.state.chat_limit + 60).min(crate::state::MAX_CHAT_LIMIT);
                    let limit = self.state.chat_limit;
                    self.state.messages_note = format!("正在加载更多（最多 {limit} 条）…");
                    self.request(Cmd::Read { target, limit });
                }
            }
            ChatAction::OpenRecalls => {
                self.state.recalls_open = true;
                self.state.recalls_note = "正在读取撤回留档…".into();
                self.request(Cmd::Recalls {
                    session: None,
                    limit: 100,
                    mode: Some("archive".into()),
                });
            }
            ChatAction::OpenMedia {
                db,
                local_id,
                title,
            } => {
                if let Some(s) = self.state.current_session() {
                    let target = s.username.clone();
                    let limit = self.state.chat_limit.max(200);
                    self.state.media_preview = Some(crate::state::MediaPreviewState::loading(
                        local_id.clone(),
                        db.clone(),
                        title,
                    ));
                    self.request(Cmd::ReadMedia {
                        target,
                        db,
                        local_id,
                        limit,
                    });
                }
            }
            ChatAction::OpenBackup => {
                if let Some(s) = self.state.current_session().cloned() {
                    let safe_name: String = s
                        .username
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let ts = crate::fmt::now_unix();
                    let ext = match self.state.export_panel.format.as_str() {
                        "html" => "html",
                        "markdown" => "md",
                        "json" => "json",
                        "csv" => "csv",
                        _ => "db",
                    };
                    let filename = format!("wxlink_{safe_name}_{ts}.{ext}");
                    let base_dir = if !self.state.config.path.is_empty() {
                        std::path::Path::new(&self.state.config.path)
                            .parent()
                            .map(|p| p.join("backups"))
                            .unwrap_or_else(|| std::path::PathBuf::from("backups"))
                    } else {
                        std::path::PathBuf::from("backups")
                    };
                    let out_path = if self.state.export_panel.batch_mode {
                        base_dir
                    } else {
                        base_dir.join(&filename)
                    };
                    self.state.export_panel.selected_targets.clear();
                    self.state
                        .export_panel
                        .selected_targets
                        .insert(s.username.clone());
                    self.state.export_panel.last_out_path.clear();
                    self.state.export_panel.media_summary.clear();
                    let title = s.title().to_string();
                    self.state.backup_prompt = Some(crate::state::BackupPrompt {
                        target: s.username,
                        title,
                        out_path: out_path.display().to_string(),
                        running: false,
                        last_result: None,
                    });
                    if self.state.conn.is_connected() {
                        self.request(Cmd::ExportStatus);
                    }
                }
            }
            ChatAction::StartExport => {
                if let Some(prompt) = self.state.backup_prompt.as_mut() {
                    let raw_out = prompt.out_path.trim().to_string();
                    let p = std::path::Path::new(&raw_out);
                    let abs_out = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            .join(p)
                    };
                    if self.state.export_panel.batch_mode {
                        let _ = std::fs::create_dir_all(&abs_out);
                    } else if let Some(parent) = abs_out.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let targets: Vec<String> = if self.state.export_panel.batch_mode {
                        self.state
                            .export_panel
                            .selected_targets
                            .iter()
                            .cloned()
                            .collect()
                    } else {
                        vec![prompt.target.clone()]
                    };
                    prompt.running = true;
                    prompt.last_result = None;
                    self.state.export_panel.canceling = false;
                    self.state.export_panel.stage = "starting".into();
                    self.state.export_panel.progress_msg = "正在提交导出任务…".into();
                    let out_str = abs_out.display().to_string();
                    let fmt = self.state.export_panel.format.clone();
                    let include_media = self.state.export_panel.include_media;
                    let incremental = self.state.export_panel.incremental;
                    let overwrite = self.state.export_panel.overwrite;
                    let after_time = (!self.state.export_panel.after_text.trim().is_empty())
                        .then(|| self.state.export_panel.after_text.trim().to_string());
                    let before_time = (!self.state.export_panel.before_text.trim().is_empty())
                        .then(|| self.state.export_panel.before_text.trim().to_string());
                    let img_key = (!self.state.export_panel.img_key.trim().is_empty())
                        .then(|| self.state.export_panel.img_key.trim().to_string());
                    let from_db = (!self.state.export_panel.from_db.trim().is_empty())
                        .then(|| self.state.export_panel.from_db.trim().to_string());
                    let use_quick_backup = !self.state.export_panel.batch_mode
                        && fmt == "sqlite"
                        && !include_media
                        && !incremental
                        && !overwrite
                        && after_time.is_none()
                        && before_time.is_none()
                        && img_key.is_none()
                        && from_db.is_none();
                    if use_quick_backup {
                        let target = prompt.target.clone();
                        self.state
                            .log("info", format!("正在快速备份会话「{target}」→ {out_str}"));
                        self.request(Cmd::Backup {
                            target,
                            out_path: out_str,
                        });
                    } else {
                        self.state.log(
                            "info",
                            format!(
                                "正在后台导出 {} 个会话 [{}] → {out_str}",
                                targets.len(),
                                fmt
                            ),
                        );
                        self.request(Cmd::ExportStart {
                            targets,
                            out_path: out_str,
                            format: fmt,
                            include_media,
                            incremental,
                            overwrite,
                            after_time,
                            before_time,
                            img_key,
                            from_db,
                        });
                    }
                }
            }
            ChatAction::CancelExport => {
                self.state.export_panel.canceling = true;
                self.request(Cmd::ExportCancel);
            }
            ChatAction::AddToConfig { wxid, display } => {
                // 发送失败条上的「加入白名单」：只加 allow 并立即保存生效，不碰 targets 也不留未保存草稿。
                if let Some((id, cmd)) = self.state.begin_allow_add(wxid, display) {
                    self.dispatch_existing(id, cmd);
                }
            }
            ChatAction::ToggleMute { target, muted } => {
                self.request(Cmd::BotMute {
                    target,
                    muted: Some(muted),
                    clear_takeover: false,
                });
            }
            ChatAction::ClearTakeover { target } => {
                self.request(Cmd::BotMute {
                    target,
                    muted: None,
                    clear_takeover: true,
                });
            }
            ChatAction::ToggleBotPanel => {
                self.state.bot_panel.open = !self.state.bot_panel.open;
                if self.state.bot_panel.open && self.state.conn.is_connected() {
                    if let Some(target) = self.state.current_session().map(|s| s.username.clone()) {
                        self.state.bot_panel.mood_busy = true;
                        self.request(Cmd::BotMood {
                            action: "get".into(),
                            target,
                            nickname: None,
                            mood: None,
                            fact: None,
                            index: None,
                        });
                    }
                }
            }
            ChatAction::MoodRefresh { target } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "get".into(),
                    target,
                    nickname: None,
                    mood: None,
                    fact: None,
                    index: None,
                });
            }
            ChatAction::MoodSetNickname { target, nickname } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "set_nickname".into(),
                    target,
                    nickname: Some(nickname),
                    mood: None,
                    fact: None,
                    index: None,
                });
            }
            ChatAction::MoodSetValue { target, mood } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "set_mood".into(),
                    target,
                    nickname: None,
                    mood: Some(mood),
                    fact: None,
                    index: None,
                });
            }
            ChatAction::MoodAddFact { target, fact } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "add_fact".into(),
                    target,
                    nickname: None,
                    mood: None,
                    fact: Some(fact),
                    index: None,
                });
            }
            ChatAction::MoodRemoveFact { target, index } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "remove_fact".into(),
                    target,
                    nickname: None,
                    mood: None,
                    fact: None,
                    index: Some(index),
                });
            }
            ChatAction::MoodReset { target } => {
                self.state.bot_panel.mood_busy = true;
                self.request(Cmd::BotMood {
                    action: "reset".into(),
                    target,
                    nickname: None,
                    mood: None,
                    fact: None,
                    index: None,
                });
            }
            ChatAction::TestPreview {
                target,
                text,
                sender,
                mode,
                include_images,
            } => {
                self.state.bot_panel.test_busy = true;
                self.state.bot_panel.test_result = None;
                self.state.bot_panel.test_result_mode = None;
                self.request(Cmd::BotTest {
                    target,
                    text,
                    sender: if sender.is_empty() {
                        None
                    } else {
                        Some(sender)
                    },
                    is_group: None,
                    mode: if mode.trim().is_empty() {
                        None
                    } else {
                        Some(mode)
                    },
                    include_images,
                });
            }
        }
    }

    fn handle_logs(&mut self, ctx: &egui::Context, action: LogAction) {
        match action {
            LogAction::Clear => self.state.logs.clear(),
            // 统一收口到 TopAction::CloseLogPanel，保证关闭与清零未读只有 handle_top 一条路径。
            LogAction::Close => self.handle_top(ctx, TopAction::CloseLogPanel),
        }
    }

    // ───────────── 托盘 ─────────────

    /// 把托盘线程攒下的事件全部吃掉。
    ///
    /// # 为什么要同步 bot 状态给托盘
    ///
    /// 托盘菜单里那一项要么是「启动自动回复」要么是「停止自动回复」。
    /// 如果不同步，用户在 GUI 里点了停止、再到托盘里看，菜单仍写着
    /// 「停止自动回复」—— 点了之后什么变化都没有，用户会以为托盘坏了。
    ///
    /// 每帧都同步看似浪费（一次 channel send），但相比「状态不一致」
    /// 的代价可以忽略；而且 set_bot_state 里只改两个 AtomicBool + 一次 send，
    /// 没有系统调用。
    fn pump_tray(&mut self, ctx: &egui::Context) {
        // 先把事件读干净再释放借用。
        //
        // # 为什么不直接在持有 &Tray 的循环里调 self.request
        //
        // self.tray.as_ref() 借了 self 的不可变引用，而 request(&mut self)
        // 要可变借用 —— 编译器不让。先把事件收集到一个 Vec 里，
        // 借用结束之后再处理。代价是一次分配，可以忽略（每帧最多几条）。
        let (events, bot_live) = {
            let Some(tray) = self.tray.as_ref() else {
                return;
            };

            // 状态同步：只在真的变化时发命令，否则每帧都发会让托盘线程空转
            let b = &self.state.status_or_default().bot;
            let bot_running = b.running;
            let bot_live = b.live;
            if self.last_tray_bot != Some((bot_running, bot_live)) {
                self.last_tray_bot = Some((bot_running, bot_live));
                tray.set_bot_state(bot_running, bot_live);
            }

            let mut evs = Vec::new();
            while let Some(ev) = tray.try_recv() {
                evs.push(ev);
            }
            (evs, bot_live)
        };

        for ev in events {
            match ev {
                crate::tray::TrayEvent::Show => {
                    crate::tray::restore_window(ctx);
                }
                crate::tray::TrayEvent::ToggleBot { running } => {
                    self.request(Cmd::BotSet {
                        running,
                        live: bot_live,
                    });
                }
                crate::tray::TrayEvent::ToggleLive { live } => {
                    let bot_running = self.state.status_or_default().bot.running;
                    self.request(Cmd::BotSet {
                        running: bot_running,
                        live,
                    });
                }
                crate::tray::TrayEvent::Quit => {
                    // 退出前先 take 并卸载托盘，否则 on_update 里 `close_requested() && self.tray.is_some()`
                    // 会把关闭拦截并最小化，导致程序既没有托盘又没有窗口。
                    if let Some(t) = self.tray.take() {
                        t.shutdown();
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    // ───────────── 配置编辑器 ─────────────

    /// 打开配置面板。第一次打开才去拉配置，之后保留用户正在编辑的内容。
    fn open_config(&mut self) {
        if self.state.offline_mode {
            // 纯离线模式没有 engine 可给 bot-config 做校验/热载，只打开窗口供本地访问控制页使用。
            self.state.config.open = true;
            return;
        }
        if self.state.config.open_panel() {
            self.state.log("info", "正在读取配置…");
            self.request(Cmd::ConfigGet);
        }
        self.state.config.open = true;
    }

    /// 打开防撤回通道独立原生窗口：拉取配置（未加载过才拉，保留未保存草稿）并拉一次留档/安装状态。
    /// 顶栏「防撤回」入口：防撤回已并入配置窗口「微信本体增强」分类，打开配置窗口并切到防撤回通道2 子页。
    fn open_recall_settings(&mut self) {
        if self.state.offline_mode {
            return;
        }
        self.open_config();
        self.state.config.form_section = crate::view::config::FormSection::WeChatEnhance;
        self.state.config.tab = crate::state::ConfigTab::Form;
        self.state.config.wechat_enhance_sub =
            crate::state::recall_settings::WeChatEnhanceSub::Channel2;
        self.state.recall_settings.last_guard_poll = Some(Instant::now());
        self.state
            .log("info", "打开配置窗口 → 微信本体增强（防撤回与增强绘制）");
        if self.state.recall_settings.text.is_empty() && self.net.is_some() {
            self.state.recall_settings.loading = true;
            self.request(Cmd::ProfileRecallGet);
        }
        self.request_recall_records();
    }

    /// 拉取通道1（archive）与通道2（external）留档记录及 `recall_guard` 状态；纯只读请求。
    fn request_recall_records(&mut self) {
        if self.state.offline_mode || self.net.is_none() || !self.state.conn.is_connected() {
            return;
        }
        if !self.state.recall_settings.archive_loading {
            self.state.recall_settings.archive_loading = true;
            self.request(Cmd::RecallGuardRecords {
                external: false,
                limit: 100,
            });
        }
        if !self.state.recall_settings.external_loading {
            self.state.recall_settings.external_loading = true;
            self.request(Cmd::RecallGuardRecords {
                external: true,
                limit: 100,
            });
        }
    }

    /// 防撤回窗口打开期间每 3 秒轻量同步一次安装状态（`recalls` 只读内存列表），保存后立刻刷新。
    fn maybe_poll_recall_guard(&mut self, now: Instant) {
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            return;
        }
        let pane_visible = self.state.config.open
            && self.state.config.form_section == crate::view::config::FormSection::WeChatEnhance;
        if !pane_visible {
            return;
        }
        if self.state.recall_settings.text.is_empty()
            && !self.state.recall_settings.loading
            && self.net.is_some()
        {
            self.state.recall_settings.loading = true;
            self.request(Cmd::ProfileRecallGet);
        }
        if self.net.is_none() || !self.state.conn.is_connected() {
            return;
        }
        if self.state.recall_settings.need_status_refresh {
            self.state.recall_settings.need_status_refresh = false;
            self.state.recall_settings.last_guard_poll = Some(now);
            self.request_recall_records();
            return;
        }
        let stale = self
            .state
            .recall_settings
            .last_guard_poll
            .map(|at| now.duration_since(at) >= Duration::from_secs(3))
            .unwrap_or(true);
        if stale {
            self.state.recall_settings.last_guard_poll = Some(now);
            self.request_recall_records();
        }
    }

    fn handle_recall_settings(&mut self, ctx: &egui::Context, action: RecallAction) {
        if self.state.offline_mode {
            return;
        }
        match action {
            RecallAction::ReloadConfig => {
                self.state.recall_settings.loading = true;
                self.state.recall_settings.server_error = None;
                self.state.recall_settings.conflict = None;
                let (sent, id) = self.request_with_id(Cmd::ProfileRecallGet);
                if sent {
                    self.state.force_profile_get_ids.insert(id);
                }
            }
            RecallAction::Validate { text } => {
                if !self.state.conn.is_connected() {
                    // 不预标 last_validated_text：推迟 debounce 计时即可避免断线时每帧重发动作。
                    self.state.recall_settings.last_edit_at = Some(Instant::now());
                    return;
                }
                self.state.recall_settings.validating = true;
                self.request(Cmd::ProfileRecallValidate { text });
            }
            RecallAction::Save { text } => {
                if self.state.recall_settings.form.filter_error().is_some()
                    || self
                        .state
                        .recall_settings
                        .enhance_form
                        .local_error()
                        .is_some()
                {
                    self.state.log(
                        "warn",
                        "防撤回通道2 参数未通过本地门禁（检查过滤会话与角标文字）",
                    );
                    return;
                }
                self.state.recall_settings.saving = true;
                self.state.recall_settings.conflict = None;
                self.state.recall_settings.server_error = None;
                let base_rev = self.state.recall_settings.rev.clone();
                self.request(Cmd::ProfileRecallSave { text, base_rev });
            }
            RecallAction::RefreshRecords => {
                self.state.recall_settings.last_guard_poll = Some(Instant::now());
                self.request_recall_records();
            }
            RecallAction::Close => {
                self.state.config.open = false;
            }
            RecallAction::OpenEnginePanel => {
                self.state.engine_panel.open = true;
                self.state.engine_panel.confirm_inject = false;
                self.state.engine_panel.confirm_stop = false;
                self.state.close_log_panel();
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            RecallAction::OpenMediaFile(path) => {
                if Path::new(&path).is_file() {
                    #[cfg(windows)]
                    {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg(&path)
                            .spawn();
                    }
                } else {
                    self.state
                        .log("warn", format!("留档媒体文件已不存在：{path}"));
                }
            }
        }
    }

    // ───────────── 待审批草稿窗口 ─────────────

    fn open_drafts_window(&mut self) {
        if self.state.offline_mode {
            return;
        }
        self.state.show_drafts_window = true;
        // 清空上次拉取时间，让窗口打开时立刻拉一次最新队列（内部仍有 drafts_loading 去重）。
        self.state.drafts_last_fetch = None;
        self.maybe_poll_drafts(Instant::now());
    }

    /// 草稿窗口打开期间的拉取调度：手动刷新/审批后刷新立即拉，平时最多每 3 秒拉一次。
    ///
    /// # 为什么绝不绕过 `request` 的网络与截图隔离
    ///
    /// 截图演示进程 `net` 为 `None` 且 `demo::enabled()` 为 true，这里再显式挡一层，
    /// 保证任何自动轮询/节流刷新逻辑在 screenshot 演示模式下都绝不会连真实 engine。
    fn maybe_poll_drafts(&mut self, now: Instant) {
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            return;
        }
        if self.state.offline_mode || self.net.is_none() || !self.state.show_drafts_window {
            return;
        }
        if !self.state.conn.is_connected() {
            self.state.drafts_loading = false;
            return;
        }
        if self.state.drafts_loading {
            return;
        }
        if self.state.drafts_need_refresh {
            self.state.drafts_need_refresh = false;
            self.fetch_drafts_now();
            return;
        }
        let stale = self
            .state
            .drafts_last_fetch
            .map(|at| now.duration_since(at) >= Duration::from_secs(3))
            .unwrap_or(true);
        if stale {
            self.fetch_drafts_now();
        }
    }

    fn fetch_drafts_now(&mut self) {
        if let Some(cmd) = self.state.begin_drafts_fetch() {
            self.request(cmd);
        }
    }

    fn handle_drafts(&mut self, action: crate::view::drafts::DraftsAction) {
        use crate::view::drafts::DraftsAction;
        if self.state.offline_mode {
            return;
        }
        match action {
            DraftsAction::Refresh => {
                self.fetch_drafts_now();
            }
            DraftsAction::Approve {
                draft_id,
                edited_text,
            } => {
                if let Some(cmd) = self.state.start_draft_approve(draft_id, edited_text) {
                    self.request(cmd);
                }
            }
            DraftsAction::Reject { draft_id } => {
                if let Some(cmd) = self.state.start_draft_reject(draft_id) {
                    self.request(cmd);
                }
            }
        }
    }

    fn handle_config(&mut self, action: ConfigAction) {
        if matches!(action, ConfigAction::Close) {
            // 纯离线模式也能打开配置窗看「访问控制」，关窗清理必须同样生效。
            self.state.config.open = false;
            return;
        }
        if self.state.offline_mode {
            return;
        }
        match action {
            ConfigAction::Reload => {
                self.state.config.loading = true;
                self.state.config.server_error = None;
                let (sent, id) = self.request_with_id(Cmd::ConfigGet);
                if sent {
                    self.state.force_config_get_ids.insert(id);
                }
            }
            ConfigAction::Validate { text } => {
                // 连不上时不该发 —— engine 会回 not_connected，
                // 白白让顶栏闪一下错误
                if !self.state.conn.is_connected() {
                    self.state.config.last_edit_at = Some(Instant::now());
                    return;
                }
                self.state.config.validating = true;
                self.request(Cmd::ConfigValidate { text });
            }
            ConfigAction::Save { text } => {
                self.state.config.saving = true;
                self.state.config.conflict = None;
                self.state.log("info", "正在保存配置…");
                let base_rev = self.state.config.rev.clone();
                self.request(Cmd::ConfigSave { text, base_rev });
            }
            ConfigAction::Close => self.state.config.open = false,
            ConfigAction::OpenEnginePanel => {
                // 独立原生窗口后不再强行关掉配置：引擎面板在主窗口内，用户可并排查看。
                self.state.engine_panel.open = true;
                self.state.engine_panel.confirm_inject = false;
                self.state.engine_panel.confirm_stop = false;
                self.state.close_log_panel();
            }
            ConfigAction::OpenPicker { field } => self.open_picker(field),
            ConfigAction::FetchModels { base_url, api_key } => {
                if !self.state.conn.is_connected() {
                    self.state.config.models_query.error =
                        Some("尚未连接到 engine，无法拉取模型列表".into());
                    return;
                }
                self.state.config.models_query.busy = true;
                self.state.config.models_query.error = None;
                self.request(Cmd::BotModels {
                    action: "list_models".into(),
                    base_url: Some(base_url),
                    api_key: Some(api_key),
                });
            }
            ConfigAction::QueryBalance { base_url, api_key } => {
                if !self.state.conn.is_connected() {
                    self.state.config.balance_query.text =
                        Some("尚未连接到 engine，无法查询账户余额".into());
                    return;
                }
                self.state.config.balance_query.busy = true;
                self.state.config.balance_query.text = None;
                self.request(Cmd::BotModels {
                    action: "balance".into(),
                    base_url: Some(base_url),
                    api_key: Some(api_key),
                });
            }
        }
    }

    fn access_control_online(&self) -> bool {
        !self.state.offline_mode && self.net.is_some() && self.state.conn.is_connected()
    }

    /// 进入配置窗口第 7 分类时自动拉取一次；离开分类后重置标记，下次进入再拉一次最新值。
    /// `auto_load_done` 在发出前就置位：即使本次加载失败，也不会在停留该页期间每帧重发刷爆管道。
    fn maybe_load_access_control(&mut self) {
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            return;
        }
        let on_section = self.state.config.open
            && self.state.config.form_section == crate::view::config::FormSection::AccessControl;
        if !on_section {
            self.state.access_control.auto_load_done = false;
            return;
        }
        if self.state.access_control.auto_load_done || self.state.access_control.loading {
            return;
        }
        self.load_access_control();
    }

    fn load_access_control(&mut self) {
        self.state.access_control.auto_load_done = true;
        if self.access_control_online() {
            if self.state.access_control.loading {
                return;
            }
            self.state.access_control.loading = true;
            self.state.access_control.status_msg = None;
            if !self.request(Cmd::AccessPolicyGet) {
                self.state.access_control.loading = false;
            }
            return;
        }
        // 纯离线 / engine 未连接：策略只有几 KB，本地读 TOML 与尾部审计毫秒级完成，不经过管道。
        self.state.access_control.local_load();
    }

    fn handle_access_control(&mut self, action: crate::state::access_control::AccessAction) {
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            // 截图夹具只展示内存数据：演示进程点击绝不落盘或发管道请求。
            return;
        }
        match action {
            crate::state::access_control::AccessAction::Load => self.load_access_control(),
            crate::state::access_control::AccessAction::Save {
                text,
                base_rev,
                save,
            } => self.save_access_control(text, base_rev, save),
        }
    }

    fn save_access_control(&mut self, text: String, base_rev: Option<String>, save: bool) {
        if !self.access_control_online() {
            self.state
                .access_control
                .local_save(&text, base_rev.as_deref(), save);
            return;
        }
        if let Err(problems) = wxlink_paths::access::validate_policy_text(&text) {
            let detail = if problems.is_empty() {
                "策略字段不符合要求".to_string()
            } else {
                problems.join("\n")
            };
            self.state
                .access_control
                .apply_error(format!("策略校验未通过，未保存：\n{detail}"));
            return;
        }
        // 发送前按当前磁盘策略预检 Gui/change_policy；engine 收到请求后还会再查一次，双保险。
        let policy_path = self.state.access_control.local_policy_path();
        let current = wxlink_paths::access::load_policy(&policy_path);
        if let Some(reason) =
            crate::state::access_control::AccessControlState::change_policy_block_reason(&current)
        {
            self.state.log(
                "warn",
                "访问控制保存被本地预检拦截：GUI 无 change_policy 权限",
            );
            self.state.access_control.apply_error(reason);
            return;
        }

        self.state.access_control.saving = true;
        self.state.access_control.status_msg = None;
        self.state.access_control.pending_save_text = Some(text.clone());
        let cmd = Cmd::AccessPolicySet {
            text,
            base_rev,
            save,
        };
        if !self.request(cmd) {
            self.state.access_control.saving = false;
        }
    }

    fn show_recalls_window(&mut self, ctx: &egui::Context) {
        if !self.state.recalls_open {
            return;
        }
        let mut open = true;
        let mut do_refresh = false;
        egui::Window::new("撤回记录")
            .id(egui::Id::unique("wxlink-recalls-window"))
            .open(&mut open)
            .default_width(520.0)
            .default_height(420.0)
            .resizable(true)
            .collapsible(false)
            .fade_in(!cfg!(feature = "screenshot"))
            .fade_out(!cfg!(feature = "screenshot"))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::caption(
                        "路径 A：只读留档 + 滑窗差集 + 图片保全（已启用）",
                    ));
                    ui.separator();
                    let ext_txt = if self.state.recalls_external_available {
                        "路径 B：外部 Provider（已注册）"
                    } else {
                        "路径 B：RecallProvider 扩展入口（未注册）"
                    };
                    ui.label(theme::caption(ext_txt));
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.state.recalls_only_current, "仅看当前会话");
                    if !self.state.recalls_note.is_empty() {
                        ui.label(theme::caption(&self.state.recalls_note));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::small_btn(ui, "刷新", true).clicked() {
                            do_refresh = true;
                        }
                    });
                });
                ui.separator();
                let current_wxid = self.state.current_session().map(|s| s.username.as_str());
                let filtered: Vec<_> = self
                    .state
                    .recalls
                    .iter()
                    .filter(|r| {
                        !self.state.recalls_only_current
                            || current_wxid.is_none_or(|cs| r.session == cs)
                    })
                    .collect();
                if filtered.is_empty() {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.label(theme::caption(
                            "暂无已留档的撤回消息。仅捕获监控运行期间收到且随后撤回的消息。",
                        ));
                    });
                    return;
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for r in filtered {
                        theme::subtle_box(ui, |ui| {
                            ui.horizontal(|ui| {
                                let sender = if r.sender.is_empty() {
                                    "未知发送者"
                                } else {
                                    &r.sender
                                };
                                ui.label(theme::bold(sender, 12.5));
                                let src_tag = if r.source == "diff" {
                                    "差集"
                                } else {
                                    "精确"
                                };
                                ui.label(theme::caption(format!("[{src_tag}]")));
                                if !r.orig_kind.is_empty() && r.orig_kind != "text" {
                                    ui.label(theme::caption(format!(
                                        "· {}",
                                        crate::dto::kind_zh_label(&r.orig_kind)
                                    )));
                                }
                                if !r.session.is_empty() {
                                    ui.label(theme::caption(format!("· {}", r.session)));
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if r.recalled_at > 0 {
                                            ui.label(theme::caption(crate::fmt::format_clock(
                                                r.recalled_at,
                                                true,
                                            )));
                                        }
                                    },
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&r.orig_text)
                                        .size(13.0)
                                        .color(theme::TEXT),
                                )
                                .wrap(),
                            );
                            ui.horizontal(|ui| {
                                if r.has_media_file
                                    && theme::small_btn(ui, "打开留档图", true).clicked()
                                {
                                    #[cfg(windows)]
                                    let _ = std::process::Command::new("explorer.exe")
                                        .arg(&r.orig_media_path)
                                        .spawn();
                                }
                                if !r.tip_text.is_empty() {
                                    ui.label(theme::caption(&r.tip_text));
                                }
                            });
                        });
                    }
                });
            });
        if !open {
            self.state.recalls_open = false;
        }
        if do_refresh {
            self.state.recalls_note = "正在刷新撤回留档…".into();
            self.request(Cmd::Recalls {
                session: None,
                limit: 100,
                mode: Some("archive".into()),
            });
        }
    }

    fn show_media_preview_window(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.state.media_preview.as_mut() else {
            return;
        };
        // 若后台刚返回 data_url，在 UI 帧里惰性解码成 GPU 纹理。
        if let Some(url) = preview.pending_data_url.take() {
            let decoded = url
                .split_once(',')
                .ok_or_else(|| "无效的 data_url 格式".to_string())
                .and_then(|(head, b64)| {
                    let mime = head
                        .strip_prefix("data:")
                        .and_then(|s| s.split(';').next())
                        .unwrap_or("image/jpeg");
                    let bytes =
                        decode_base64_str(b64).ok_or_else(|| "图片 base64 解码失败".to_string())?;
                    decode_archive_preview(&bytes, mime)
                        .map(|(w, h, rgba)| (w, h, rgba, mime.to_string(), bytes.len()))
                });
            match decoded {
                Ok((w, h, rgba, mime, len)) => {
                    let img =
                        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                    preview.texture = Some(ctx.load_texture(
                        format!("wxlink-live-media-{}", preview.local_id),
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                    preview.image_info = format!("{w}×{h} · {mime} · {} KB", len / 1024);
                }
                Err(e) => {
                    preview.media_error = Some(e);
                }
            }
        }

        let mut open = true;
        let mut retry_media: Option<(String, String, String)> = None;
        let title = if preview.title.is_empty() {
            "消息内容预览".to_string()
        } else {
            preview.title.clone()
        };
        egui::Window::new(title)
            .id(egui::Id::unique("wxlink-live-media-preview"))
            .open(&mut open)
            .default_width(560.0)
            .default_height(460.0)
            .resizable(true)
            .collapsible(false)
            .fade_in(!cfg!(feature = "screenshot"))
            .fade_out(!cfg!(feature = "screenshot"))
            .show(ctx, |ui| {
                if preview.loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在读取并解密真实内容…");
                    });
                    return;
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    if let Some(tex) = &preview.texture {
                        let max_w = ui.available_width().max(120.0);
                        let sz = tex.size_vec2();
                        let scale = (max_w / sz.x.max(1.0)).min(480.0 / sz.y.max(1.0)).min(1.0);
                        ui.image(egui::load::SizedTexture::new(tex.id(), sz * scale));
                        if !preview.image_info.is_empty() {
                            ui.label(theme::caption(&preview.image_info));
                        }
                    }
                    if let Some(path) = preview.local_path.clone() {
                        ui.label(theme::caption(format!("本机路径：{path}")));
                        if theme::small_primary_btn(ui, "用系统默认程序打开", true).clicked()
                        {
                            #[cfg(windows)]
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(&path)
                                .spawn();
                        }
                    }
                    if let Some(url) = preview
                        .detail
                        .get("url")
                        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                        .cloned()
                    {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(theme::caption(format!("链接：{url}")));
                            if theme::small_primary_btn(ui, "在浏览器打开", true).clicked() {
                                #[cfg(windows)]
                                let _ =
                                    std::process::Command::new("explorer.exe").arg(&url).spawn();
                            }
                        });
                    }
                    if let Some(err) = &preview.media_error {
                        theme::banner(ui, theme::BannerKind::Warn, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(err).size(12.0)).wrap());
                        });
                        if matches!(
                            preview.media_status.as_str(),
                            "v2_key_probing" | "v2_key_missing" | "not_downloaded" | "thumb_only"
                        ) && theme::small_btn(ui, "重新尝试读取", true).clicked()
                        {
                            retry_media = Some((
                                preview.db.clone(),
                                preview.local_id.clone(),
                                preview.title.clone(),
                            ));
                        }
                    }
                    let text_redundant = preview.text.starts_with('[')
                        && preview.text.ends_with(']')
                        && !preview.title.is_empty();
                    if !preview.text.is_empty() && !text_redundant {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&preview.text)
                                    .size(13.0)
                                    .color(theme::TEXT),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(q) = &preview.quote_text {
                        theme::subtle_box(ui, |ui| {
                            ui.add(
                                egui::Label::new(theme::caption(format!("引用原文：{q}"))).wrap(),
                            );
                        });
                    }
                    if let Some(trans) = preview.detail.get("trans").filter(|s| !s.is_empty()) {
                        theme::subtle_box(ui, |ui| {
                            ui.add(egui::Label::new(format!("语音转写：{trans}")).wrap());
                        });
                    }
                    if !preview.detail.is_empty() {
                        ui.separator();
                        ui.label(theme::caption("解析元数据"));
                        for (k, v) in &preview.detail {
                            if v.is_empty() || k == "record_items_json" || k == "trans" {
                                continue;
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("{k}:"))
                                        .monospace()
                                        .size(11.0)
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(v)
                                            .size(11.5)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .wrap(),
                                );
                            });
                        }
                    }
                    if let Some(raw_items) = preview.detail.get("record_items_json") {
                        if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(raw_items) {
                            ui.separator();
                            ui.label(theme::caption(format!("合并转发内容（{} 条）", arr.len())));
                            for it in arr {
                                let who = it.get("sender").and_then(|v| v.as_str()).unwrap_or("");
                                let txt = it.get("text").and_then(|v| v.as_str()).unwrap_or("");
                                ui.add(egui::Label::new(format!("{who}：{txt}")).wrap());
                            }
                        }
                    }
                });
            });
        if !open {
            self.state.media_preview = None;
        } else if let Some((db, local_id, title)) = retry_media {
            self.handle_chat(ChatAction::OpenMedia {
                db,
                local_id,
                title,
            });
        }
    }

    // ───────────── 联系人选择器 ─────────────

    /// 打开选择器，往指定字段里加人。
    ///
    /// # 为什么要把「已选的」传给选择器
    ///
    /// 已经加过的人在列表里要显示成「已添加」且不可再点。
    /// 否则用户点两次就得到两个一模一样的 wxid —— 配置里重复项
    /// 不会报错，但会让人困惑。
    fn open_picker(&mut self, field: &'static str) {
        let (title, existing) = match field {
            "targets" => ("监控会话", self.state.config.form.targets.clone()),
            "allow" => ("发送白名单", self.state.config.form.allow.clone()),
            "ignore_senders" => ("忽略发送者", self.state.config.form.ignore_senders.clone()),
            _ => return,
        };
        self.state.picker.open_for(title, existing);
        self.picker_target = Some(field);

        // 会话列表空的时候提示用户先拉一次 —— 否则选择器里只有空白
        if self.state.sessions.is_empty() && self.state.conn.is_connected() {
            self.state.log(
                "info",
                "会话列表还是空的，正在拉取（用于选择器里的最近会话）",
            );
            self.request(Cmd::Sessions {
                limit: 200,
                refresh: false,
            });
        }
    }

    fn handle_picker(&mut self, action: crate::view::picker::PickerAction) {
        if self.state.offline_mode {
            return;
        }
        match action {
            crate::view::picker::PickerAction::Search { keyword } => {
                let keyword = keyword.trim().to_string();
                if keyword.is_empty() {
                    return;
                }
                if !self.state.conn.is_connected() {
                    if self.state.picker.error.as_deref() != Some("未连接到 engine") {
                        self.state.picker.error = Some("未连接到 engine".to_string());
                    }
                    return;
                }
                self.state.picker.error = None;
                self.state.picker.searching = true;
                if self.request(Cmd::Search {
                    keyword: keyword.clone(),
                    limit: 30,
                }) {
                    // 只有真正交给网络线程才记查询基准；失败保留 needs_search，重连/下拍可重试。
                    self.state.picker.mark_queried(&keyword);
                }
            }
        }
    }

    /// 把选中的联系人写进配置表单的对应字段。
    ///
    /// # 为什么 targets 和 allow 一起加
    ///
    /// 用户加「监控会话」时几乎总是也要它出现在白名单里 ——
    /// 少了白名单这条会话的自动回复根本发不出去。
    /// 让他加两遍是没必要的负担。
    ///
    /// 但**不反向**：往白名单里加人不会自动加进 targets，
    /// 那会扩大 bot 的监听范围（用户可能只想允许发、不想让 bot 盯）。
    fn quick_add_contact_to_config(&mut self, wxid: String, display: String) {
        self.state.config.tab = crate::state::ConfigTab::Form;
        if self.state.config.open_panel() {
            self.pending_quick_add = Some((wxid, display));
            self.state.log("info", "正在读取配置以便添加会话…");
            self.request(Cmd::ConfigGet);
        } else {
            self.apply_contact_to_config_field("targets", wxid, display);
        }
    }

    fn add_picked_contact(&mut self, wxid: String, display: String) {
        let Some(field) = self.picker_target else {
            return;
        };
        self.apply_contact_to_config_field(field, wxid, display);
    }

    fn apply_contact_to_config_field(
        &mut self,
        field: &'static str,
        wxid: String,
        display: String,
    ) {
        // 先把「要做什么」算出来，再动状态。
        //
        // # 为什么要分两步
        //
        // 直接持着 &mut self.state.config.form 去调 self.state.log() 会撞借用检查：
        // 同一时刻只能有一个 &mut self.state。先把判定结果（要不要加、
        // 日志说什么）算成纯数据，借用结束之后再写状态。
        let (already, sync_allow) = {
            let form = &self.state.config.form;
            let exists = match field {
                "targets" => form.targets.iter().any(|x| x == &wxid),
                "allow" => form.allow.iter().any(|x| x == &wxid),
                "ignore_senders" => form.ignore_senders.iter().any(|x| x == &wxid),
                _ => return,
            };
            let need_allow = field == "targets" && !form.allow.iter().any(|x| x == &wxid);
            (exists, need_allow)
        };

        if already && !sync_allow {
            self.state.log(
                "warn",
                format!(
                    "「{display}」已经在配置编辑区的{}里了（若还没点“保存”，引擎和磁盘上都尚未生效）",
                    picker_field_label(field)
                ),
            );
            return;
        }

        {
            let form = &mut self.state.config.form;
            if !already {
                match field {
                    "targets" => form.targets.push(wxid.clone()),
                    "allow" => form.allow.push(wxid.clone()),
                    "ignore_senders" => form.ignore_senders.push(wxid.clone()),
                    _ => return,
                }
            }
            if sync_allow {
                form.allow.push(wxid.clone());
            }
        }

        if already && sync_allow {
            self.state.log(
                "info",
                format!(
                    "已将「{display}」补充到配置编辑区的发送白名单（请在“配置”里点保存后才生效）"
                ),
            );
        } else if sync_allow {
            self.state.log(
                "info",
                format!(
                    "已把「{display}」放入配置编辑区的监控会话并附带发送白名单（尚未生效，请在“配置”里点保存）"
                ),
            );
        } else {
            self.state.log(
                "info",
                format!(
                    "已把「{display}」放入配置编辑区的{}（尚未生效，请在“配置”里点保存）",
                    picker_field_label(field)
                ),
            );
        }

        // 表单变了要把文本也更新掉，否则校验/保存用的还是旧文本
        let current_text = self.state.config.text.clone();
        match crate::view::config::model::apply(&self.state.config.form, &current_text) {
            Ok(next) => {
                self.state.config.text = next;
                self.state.config.mark_edited();
                // 立刻校验，让用户马上看到「这样配对不对」
                self.handle_config(ConfigAction::Validate {
                    text: self.state.config.text.clone(),
                });
            }
            Err(e) => {
                self.state.config.apply_error = Some(e);
            }
        }
    }
}

impl GuiApp {
    /// 截图专用：等窗口与字体稳定后再通过 `request_screenshot` 抓真实渲染帧。
    /// 仅编译进 `--features screenshot`，正式二进制不包含；不使用 eframe 写死第 2 pass 的抢拍。
    #[cfg(feature = "screenshot")]
    fn screenshot_support_tick(&mut self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;
        let Ok(out_path) = std::env::var("WXLINK_SHOT_TO") else {
            return;
        };
        let id = egui::Id::unique("wxlink_delayed_screenshot_state");
        let state = ctx.data_mut(|d| {
            d.get_temp::<std::sync::Arc<std::sync::atomic::AtomicU8>>(id)
                .unwrap_or_else(|| {
                    let a = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
                    d.insert_temp(id, a.clone());
                    a
                })
        });
        match state.load(Ordering::SeqCst) {
            0 => {
                if ctx.input(|i| i.time) >= 0.4 {
                    if std::env::var_os("WXLINK_GUI_SHOT_AUTOPREVIEW").is_some() {
                        let target = self
                            .state
                            .catalog
                            .messages
                            .iter()
                            .find(|m| m.attachment.is_some())
                            .map(|m| (m.id, m.conversation_id));
                        if let Some((mid, conv_id)) = target {
                            self.state.catalog.selected_conversation = Some(conv_id);
                            self.reload_messages();
                            self.preview_catalog_image(ctx, mid);
                        }
                    }
                    state.store(1, Ordering::SeqCst);
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            1 => {
                if ctx.input(|i| i.time) >= 0.9 && ctx.cumulative_pass_nr() >= 8 {
                    state.store(2, Ordering::SeqCst);
                    let out = std::path::PathBuf::from(&out_path);
                    let st_cb = state.clone();
                    ctx.request_screenshot(move |img| {
                        let tmp = out.with_extension("part.png");
                        let mut raw = Vec::with_capacity(img.pixels.len() * 4);
                        for p in &img.pixels {
                            raw.extend_from_slice(&[p.r(), p.g(), p.b(), p.a()]);
                        }
                        let ok = image::save_buffer(
                            &tmp,
                            &raw,
                            img.size[0] as u32,
                            img.size[1] as u32,
                            image::ColorType::Rgba8,
                        )
                        .is_ok()
                            && std::fs::rename(&tmp, &out).is_ok();
                        st_cb.store(if ok { 3 } else { 5 }, Ordering::SeqCst);
                    });
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            2 => {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            3 => {
                state.store(4, Ordering::SeqCst);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            5 => std::process::exit(9),
            _ => {}
        }
    }
}

impl eframe::App for GuiApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        crate::copy::handle_clipboard_input_events(
            &mut raw_input.events,
            crate::copy::read_system_clipboard,
        );
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        crate::win_icon::tick_apply_window_icons();
        let ctx = ui.ctx().clone();

        // ── 关窗口 = 收进托盘，不是退出 ──
        //
        // # 为什么用 CancelClose 而不是让窗口真的关掉
        //
        // 用户点窗口右上角的 × 时，直觉上应该是「收起来」，
        // 因为程序还在后台做着自动回复。真退出会**悄悄停掉 bot**，
        // 而用户完全不知道自己关窗口会导致这个后果。
        //
        // 要真退出有两个明确出口：托盘菜单里的「退出」，或者托盘不可用时
        // 直接关窗口（那时没有托盘能收回来，必须让它退）。
        #[cfg(feature = "screenshot")]
        self.screenshot_support_tick(&ctx);
        #[cfg(feature = "screenshot")]
        let wx_shot_to = std::env::var_os("WXLINK_SHOT_TO").is_some();
        #[cfg(not(feature = "screenshot"))]
        let wx_shot_to = false;

        if ctx.input(|i| i.viewport().close_requested())
            && self.tray.is_some()
            && !self.state.offline_mode
            && !wx_shot_to
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            crate::tray::minimize_to_tray(&ctx);
            self.state.log(
                "info",
                "窗口已收进托盘，程序继续在后台运行（从托盘图标恢复）",
            );
        }

        if self.state.offline_mode && self.state.catalog.page == AppPage::Live {
            self.state.catalog.page = AppPage::Records;
        }
        self.drain_events();
        self.poll_catalog();
        self.poll_async_ui_work(&ctx);
        self.poll_browse_vault_jobs();
        if !self.state.offline_mode {
            self.poll(Instant::now());
            self.maybe_reload_after_send(Instant::now());
            self.pump_tray(&ctx);
            self.maybe_poll_drafts(Instant::now());
            self.maybe_poll_recall_guard(Instant::now());
        }
        // Ctrl+L 切换日志浮层（本地操作，离线模式同样可用）；联系人选择器打开时不抢它的键盘操作。
        if !self.state.picker.open && ctx.input(|i| i.key_pressed(egui::Key::L) && i.modifiers.ctrl)
        {
            self.state.toggle_log_panel();
        }
        #[cfg(feature = "screenshot")]
        if crate::demo::preview_fixture_enabled() && self.state.catalog.preview.is_none() {
            self.state.catalog.media_key.0 = "demo-only-not-a-key".into();
            self.state.catalog.preview = Some(crate::demo::preview_fixture(&ctx));
        }

        // ── 四区域 ──
        //
        // 顺序有讲究：顶栏先占位置，Live 页再切左侧会话栏，剩下的才是中间聊天区。
        // Panel 的语义就是「从剩下的可用区域里切一块」，先声明的先切。
        //
        // ★ 自定义 frame 时必须显式给 fill。Panel 的默认 frame 来自
        //   Frame::side_top_panel(style)，它带 panel_fill 底色；一旦换成
        //   Frame::new() 就只有边距没有底色，面板会变成透明的，
        //   露出 eframe 的 clear_color（带 alpha 的深灰）—— 表现为
        //   「顶栏和左栏是黑底、文字几乎看不见」。
        //
        // 另外左栏给了 default_size，egui 0.37 的 Panel 只把 frame
        // 画到内容高度，所以每个区域的根 Ui 还要 take_available_space()，
        // 否则 default_size 与内容高度之间那一段会露出窗口底色。
        // 先把 style 拷出来：panel_frame 闭包要在 show(ui, ...) 里同时被调用，
        // 而 show 需要 &mut ui，闭包再借 ui 就冲突了。
        // 合并后的单行窗口顶栏：标题栏（拖动/双击最大化）+ 页签 + 汇总状态 + 窗口三键共用一块白板，
        // 只在最底部画一条通栏细线。异常告警横幅有内容时才在主行下方撑开高度。
        let top_out = egui::Panel::top("topbar")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_SURFACE)
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.take_available_width();
                crate::view::topbar::show(ui, &self.state)
            });
        theme::bottom_hairline(ui, top_out.response.rect);
        let top_bar = top_out.inner;
        if let Some(page) = top_bar.page {
            if self.state.catalog.page != page {
                self.state.catalog.page = page;
                if matches!(page, AppPage::Backup | AppPage::Records) {
                    self.reload_catalog();
                }
            }
        }
        let top_action = top_bar.action;

        let mut session_action: Option<SessionAction> = None;
        let mut chat_action: Option<ChatAction> = None;
        let mut catalog_action: Option<CatalogAction> = None;
        let mut browse_action: Option<crate::view::browse::BrowseAction> = None;

        if self.state.catalog.page == AppPage::Browse && !self.state.browse.auto_load_done {
            self.state.browse.auto_load_done = true;
            let tab = self.state.browse.tab;
            self.start_browse_tab(&ctx, tab);
        }

        if self.state.catalog.page == AppPage::Live {
            let sessions_out = egui::Panel::left("sessions")
                .default_size(268.0)
                .min_size(210.0)
                .max_size(420.0)
                .resizable(true)
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG_SURFACE)
                        .inner_margin(egui::Margin::symmetric(12, 8)),
                )
                .show(ui, |ui| {
                    ui.take_available_space();
                    crate::view::sessions::show(ui, &mut self.state)
                });
            theme::right_hairline(ui, sessions_out.response.rect);
            session_action = sessions_out.inner;

            chat_action = Some(
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG_APP)
                            .inner_margin(egui::Margin::symmetric(12, 10)),
                    )
                    .show(ui, |ui| {
                        ui.take_available_space();
                        crate::view::chat::show(ui, &mut self.state, self.scroll_to_bottom)
                    })
                    .inner,
            )
            .flatten();
        } else {
            let page = self.state.catalog.page;
            if page == AppPage::Browse {
                browse_action = egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG_APP)
                            .inner_margin(egui::Margin::symmetric(14, 12)),
                    )
                    .show(ui, |ui| {
                        ui.take_available_space();
                        crate::view::browse::browse_page(
                            ui,
                            &mut self.state.browse,
                            self.state.offline_mode,
                        )
                    })
                    .inner;
            } else {
                catalog_action = egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG_APP)
                            .inner_margin(egui::Margin::symmetric(14, 12)),
                    )
                    .show(ui, |ui| {
                        ui.take_available_space();
                        match page {
                            AppPage::Backup => {
                                crate::view::catalog::backup_page(ui, &mut self.state.catalog)
                            }
                            AppPage::Records => crate::view::catalog::records_page(
                                ui,
                                &mut self.state.catalog,
                                self.state.offline_mode,
                            ),
                            AppPage::Live | AppPage::Browse => None,
                        }
                    })
                    .inner;
            }
        }

        // 取走标记：这一帧已经滚过了，下一帧不该再强制拉回去，
        // 否则用户往上翻的时候会被一直拽到底部。
        self.scroll_to_bottom = false;

        if let Some(a) = top_action {
            self.handle_top(&ctx, a);
        }
        if let Some(a) = session_action {
            self.handle_sessions(a);
        }
        if let Some(a) = chat_action {
            self.handle_chat(a);
        }
        if let Some(a) = catalog_action {
            self.handle_catalog_action(&ctx, a);
        }
        if let Some(a) = browse_action {
            self.handle_browse_action(&ctx, a);
        }
        // 引擎与读取控制面板画在常规页面之上（在配置窗口之下，未打开配置时完整可见）。
        if let Some(a) = crate::view::engine_panel::show(&ctx, &self.state) {
            self.handle_top(&ctx, a);
        }
        // 日志浮层同理画在常规页面与引擎面板之后、配置/选择器/草稿窗口之前；离线模式也可打开。
        if let Some(a) = crate::view::logs::show_overlay(&ctx, &mut self.state) {
            self.handle_logs(&ctx, a);
        }

        // 配置窗口画在所有 Panel 之后：它是浮层，要盖在消息区上面。
        // 纯离线模式也画配置窗口（第 7 分类「访问控制」直接本地读写策略文件）；
        // 实时媒体预览、选人器与待批草稿仍只在在线模式画。
        {
            let default_billing = serde_json::Value::Null;
            let billing = self
                .state
                .status
                .as_ref()
                .and_then(|s| s.bot.billing.as_ref())
                .unwrap_or(&default_billing);
            let current_wxid = self
                .state
                .selected
                .and_then(|i| self.state.sessions.get(i))
                .map(|s| s.username.as_str());
            let mut recall_action = None;
            let mut access_action = None;
            if let Some(a) = crate::view::config::show(
                &ctx,
                &mut self.state.config,
                &self.state.sessions,
                &self.state.known_names,
                billing,
                &mut crate::view::config::WeChatEnhanceRefs {
                    recall_state: &mut self.state.recall_settings,
                    current_wxid,
                    recall_out: &mut recall_action,
                },
                &mut crate::view::config::AccessControlRefs {
                    state: &mut self.state.access_control,
                    access_out: &mut access_action,
                    offline: self.state.offline_mode,
                },
            ) {
                let root_focus = matches!(
                    a,
                    ConfigAction::OpenEnginePanel | ConfigAction::OpenPicker { .. }
                );
                self.handle_config(a);
                if root_focus {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
            if let Some(ra) = recall_action {
                self.handle_recall_settings(&ctx, ra);
            }
            if let Some(aa) = access_action {
                self.handle_access_control(aa);
            }
        }
        self.maybe_load_access_control();

        if !self.state.offline_mode {
            // 实时消息媒体/详情预览弹窗（点击聊天气泡「查看 / 打开 / 详情」触发）。
            self.show_media_preview_window(&ctx);
            self.show_recalls_window(&ctx);

            // 联系人选择器画在配置窗口之上（后画的在上层）
            if let Some(a) =
                crate::view::picker::show(&ctx, &mut self.state.picker, &self.state.sessions)
            {
                self.handle_picker(a);
            }
            // 用户选中的人要立刻写进配置表单
            if let Some((wxid, display)) = self.state.picker.take_picked() {
                self.add_picked_contact(wxid, display);
                if self.state.config.open {
                    crate::view::config::focus_viewport(&ctx);
                }
            }

            // 待审批草稿窗口画在其它业务面板之上（同一主 viewport 内普通 egui Window，截图能抓到）。
            if let Some(a) = crate::view::drafts::show(&ctx, &mut self.state) {
                self.handle_drafts(a);
            }
        }
        // 先同步本帧 UI 产生的复制/剪切命令到系统剪贴板，再画复制反馈浮层。
        crate::copy::sync_output_copy_to_system(&ctx);
        crate::copy::show_overlay(&ctx);

        // 无边框窗口的原生边缘缩放钩子（首次运行安装一次）与外框细线。
        install_native_edge_hit_test();
        handle_frameless_chrome(&ctx);

        // 有事件到达时 NetHandle 会立即 request_repaint；这里仅按需安排下次轮询/状态重绘，
        // 避免窗口最小化或空闲时持续 10Hz 空转。
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let next_repaint = if minimized {
            MINIMIZED_REPAINT_INTERVAL
        } else if !self.state.pending.is_empty()
            || self.state.drafts_loading
            || self.state.catalog.busy
            || self.catalog_reload_rx.is_some()
            || self.catalog_preview_rx.is_some()
            || !self.browse_vault_jobs.is_empty()
            || self.state.browse.any_loading()
            || self.state.needs_reload_after_send
            || self.state.picker.needs_search()
            || self
                .state
                .rate_limit_remaining_secs(Instant::now())
                .is_some()
        {
            ACTIVE_REPAINT_INTERVAL
        } else {
            IDLE_REPAINT_INTERVAL
        };
        ctx.request_repaint_after(next_repaint);
    }

    /// 窗口底色。
    ///
    /// eframe 默认给的是带 alpha=180 的深灰，靠「面板把自己的底色涂满」
    /// 来盖住。只要有一块区域没涂到（窗口比内容大、或者某个面板忘了
    /// fill），就会露出一条半透明的黑边。这里直接给不透明色，
    /// 让泄漏出来的部分也是正常的界面底色。
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // ★ 先删托盘图标再断开网络。
        //
        // 顺序有讲究：托盘线程是独立线程，进程退出时如果它还没删图标，
        // 任务栏里会留下一个「幽灵图标」，鼠标划过才消失。
        // 显式 shutdown 会 PostQuitMessage 让它的循环结束并执行 NIM_DELETE。
        if let Some(tray) = self.tray.take() {
            tray.shutdown();
        }
        if let Some(net) = self.net.take() {
            net.shutdown();
        }
    }
}

/// 无边框窗口的外框细线（在客户区最外圈 0.5px 处画 1px 浅灰边，给白底顶栏一个清晰边界）。
fn handle_frameless_chrome(ctx: &egui::Context) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if maximized {
        return;
    }
    // 必须用 viewport_rect()（客户区本地坐标，左上角恒为 (0,0)）。
    // 踩坑：input().viewport().inner_rect 存的是相对屏幕左上角的屏幕坐标，
    // 直接拿来画矩形会让外框整体右移/下移「窗口在屏幕上的位置」，使左边线落进会话列表内部成一条竖线。
    let rect = ctx.viewport_rect();
    let border_rect = rect.shrink(0.5);
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("wxlink-window-border"),
    ))
    .rect_stroke(
        border_rect,
        0.0,
        egui::Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
}

static EDGE_SUBCLASS_OLD: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 无边框窗口的边缘缩放：子类化本进程主窗口的窗口过程，只拦截 `WM_NCHITTEST` 的边缘命中码。
///
/// 为什么不用 `ViewportCommand::BeginResize`：winit 的 `drag_resize_window` 内部是**异步**
/// `PostMessage(WM_NCLBUTTONDOWN)` 模拟非客户区点击。等窗口过程收到这条假消息并进入系统模态
/// 缩放循环时，egui 早已把真实的 `WM_LBUTTONDOWN` 从队列取走消费，线程消息状态位里左键并未按下，
/// 模态循环一启动发现左键松开就立即退出（表现为鼠标在边缘拖动窗口纹丝不动）。
///
/// 而在 `WM_NCHITTEST` 中把边缘返回为 `HTLEFT`/`HTRIGHT`/`HTTOP`/`HTBOTTOM` 等原生命中码后，
/// Windows 根本不把这次点击交给客户区/egui，而是自己在真实硬件消息栈里进入原生缩放循环——
/// 双向箭头光标、拖拽缩放、Aero Snap 吸附全部与系统原生窗口完全一致。
unsafe extern "system" fn frameless_edge_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GetWindowRect, IsZoomed, WNDPROC,
    };

    let old = EDGE_SUBCLASS_OLD.load(std::sync::atomic::Ordering::Relaxed);
    if old == 0 {
        // SAFETY: 仅在旧过程尚未写入的极短窗口内兜底，参数原样透传给系统默认过程。
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: old 来自 SetWindowLongPtrW(GWLP_WNDPROC) 返回的原窗口过程地址，非零。
    let old_proc: WNDPROC = unsafe { std::mem::transmute(old) };

    const WM_NCHITTEST: u32 = 0x0084;
    const HTCLIENT_CODE: isize = 1;
    if msg == WM_NCHITTEST {
        // SAFETY: 原样转交原窗口过程以获取默认命中判定。
        let def = unsafe { CallWindowProcW(old_proc, hwnd, msg, wparam, lparam) };
        // 只处理默认判为「客户区内部」且未最大化的点，非客户区（如顶部 1px 阴影补偿带）不干预。
        if def.0 == HTCLIENT_CODE && unsafe { IsZoomed(hwnd).0 == 0 } {
            // WM_NCHITTEST 的 lparam 是屏幕物理像素坐标（有符号 16 位高低字，兼容多屏负坐标）。
            let sx = (lparam.0 & 0xffff) as u16 as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
            let mut wr = windows::Win32::Foundation::RECT::default();
            // SAFETY: wr 是栈上有效 RECT 指针。
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                const EDGE_PX: i32 = 8; // 物理像素：150% DPI 下约 5.3 逻辑 px
                let l = sx >= wr.left - 2 && sx <= wr.left + EDGE_PX;
                let r = sx >= wr.right - EDGE_PX && sx <= wr.right + 2;
                let t = sy >= wr.top - 2 && sy <= wr.top + EDGE_PX;
                let b = sy >= wr.bottom - EDGE_PX && sy <= wr.bottom + 2;
                // Win32 命中码：HTLEFT=10, HTRIGHT=11, HTTOP=12, HTTOPLEFT=13,
                // HTTOPRIGHT=14, HTBOTTOM=15, HTBOTTOMLEFT=16, HTBOTTOMRIGHT=17。
                let code: isize = match (l, r, t, b) {
                    (true, false, true, false) => 13,
                    (false, true, true, false) => 14,
                    (true, false, false, true) => 16,
                    (false, true, false, true) => 17,
                    (true, false, false, false) => 10,
                    (false, true, false, false) => 11,
                    (false, false, true, false) => 12,
                    (false, false, false, true) => 15,
                    _ => HTCLIENT_CODE,
                };
                return windows::Win32::Foundation::LRESULT(code);
            }
        }
        return def;
    }

    // SAFETY: 其余所有消息原样转交 winit 原窗口过程，不改变 winit 的任何行为。
    unsafe { CallWindowProcW(old_proc, hwnd, msg, wparam, lparam) }
}

/// 给本进程主窗口安装一次 `WM_NCHITTEST` 边缘缩放钩子（幂等，主线程执行一次即可）。
fn install_native_edge_hit_test() {
    use std::sync::atomic::Ordering;
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowThreadProcessId, SetWindowLongPtrW, GWLP_WNDPROC,
    };

    if EDGE_SUBCLASS_OLD.load(Ordering::Relaxed) != 0 {
        return;
    }

    // 标题来自 main.rs 固定字符串；查到后再核对 PID，确保只子类化本进程自己的窗口。
    for title in ["wxlink — 微信连接器", "wxlink — 纯离线档案"] {
        let wide = wxlink_ipc::to_wide(title);
        // SAFETY: wide 是带 NUL 结尾的有效 UTF-16 缓冲区，调用期间一直存活。
        let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) }) else {
            continue;
        };
        let mut pid = 0u32;
        // SAFETY: hwnd 是刚查到的有效窗口句柄，pid 指向栈上有效变量。
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != std::process::id() {
            continue;
        }
        // SAFETY: 在当前 GUI 主线程替换本窗口的 WndProc，返回原 WndProc 地址供转发。
        let prev = unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                frameless_edge_wnd_proc as *const () as isize,
            )
        };
        if prev != 0 {
            EDGE_SUBCLASS_OLD.store(prev, Ordering::Relaxed);
        }
        return;
    }
}

fn load_snapshot_any(
    vault: &Path,
    account_dir: Option<PathBuf>,
) -> std::result::Result<WechatSnapshot, String> {
    if vault.join("manifest.json").is_file() {
        WechatSnapshot::from_vault(vault, None, account_dir).map_err(|e| e.to_string())
    } else {
        let account = account_dir
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        WechatSnapshot::from_dir(vault, &account, account_dir).map_err(|e| e.to_string())
    }
}

fn report_line(action: &str, rep: &ImportReport) -> String {
    format!(
        "{action}完成[{}]：{} 个会话，处理 {} 条（新增 {} / 更新 {} / 未变 {}），附件引用 {}（新增归档文件 {}），{:.2}s",
        rep.mode.as_str(),
        rep.conversations,
        rep.messages,
        rep.inserted,
        rep.updated,
        rep.unchanged,
        rep.attachments,
        rep.attachments_added,
        rep.seconds
    )
}

/// 字段名转成给人看的中文。
fn picker_field_label(field: &str) -> &'static str {
    match field {
        "targets" => "监控会话",
        "allow" => "发送白名单",
        "ignore_senders" => "忽略发送者",
        _ => "配置",
    }
}

/// 装中西文与等宽字体。
///
/// # 为什么必须做
///
/// egui 自带字体只有拉丁字母，不换字体的话整个界面全是方块。
///
/// # 为什么读系统字体而不是打包进 exe
///
/// 打包一份雅黑会让 exe 多 15MB（还要处理授权）。微软雅黑是
/// Windows 必装的系统字体（Vista 起），读不到的概率极低；
/// 真读不到就退回默认字体并打日志 —— 界面还能用，只是中文显示不出来。
///
/// # 字体回退顺序为什么不能把雅黑放在第 0 位
///
/// 早期版本把 `msyh` 插到 `Proportional` 和 `Monospace` 的 `0` 号位，后果有两个：
/// 1. 英文和数字也全部用微软雅黑渲染（雅黑英文字形偏宽偏圆，数字不够利落）；
/// 2. `.monospace()` 排第一的仍是雅黑——它的拉丁字母是比例宽，日志时间戳、wxid 根本不等宽。
///
/// 另外 egui 的 `RichText::strong()` 只改文字颜色不改字形，因此单独注册一个
/// 真正的粗体 family（Segoe UI Bold + 微软雅黑 Bold）给标题与强调文字使用。
pub fn install_fonts(ctx: &egui::Context) -> Vec<&'static str> {
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded_cjk: Vec<&'static str> = Vec::new();

    // (内部字体名, 路径, 是否算中文字体)。family 内顺序由下面 chain 显式指定。
    let candidates: &[(&'static str, &str, bool)] = &[
        ("segoe", "C:\\Windows\\Fonts\\segoeui.ttf", false),
        ("segoe_bold", "C:\\Windows\\Fonts\\segoeuib.ttf", false),
        ("consolas", "C:\\Windows\\Fonts\\consola.ttf", false),
        ("msyh", "C:\\Windows\\Fonts\\msyh.ttc", true),
        ("msyh_bold", "C:\\Windows\\Fonts\\msyhbd.ttc", true),
        ("simhei", "C:\\Windows\\Fonts\\simhei.ttf", true),
        // 特殊字符与多语种兜底（排在雅黑之后，只在缺字形时回退）：
        // Segoe UI Symbol 覆盖数学/符号，Gadugi 覆盖加拿大原住民音节（如 ᖰ ᖳ），
        // Malgun Gothic 覆盖韩文音节，Segoe UI Emoji 覆盖 emoji 符号。
        ("seguisym", "C:\\Windows\\Fonts\\seguisym.ttf", false),
        ("gadugi", "C:\\Windows\\Fonts\\gadugi.ttf", false),
        ("malgun", "C:\\Windows\\Fonts\\malgun.ttf", false),
        ("emoji", "C:\\Windows\\Fonts\\seguiemj.ttf", false),
    ];
    let mut has_font: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    for &(name, path, is_cjk) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
            has_font.insert(name);
            if is_cjk {
                loaded_cjk.push(name);
            }
        }
    }

    // 按优先级挑出成功加载的字体，再附上 egui 默认字体兜底。
    let chain = |names: &[&'static str], defaults: &[String]| -> Vec<String> {
        let mut list: Vec<String> = names
            .iter()
            .filter(|n| has_font.contains(*n))
            .map(|n| (*n).to_owned())
            .collect();
        for d in defaults {
            if !list.contains(d) {
                list.push(d.clone());
            }
        }
        list
    };

    let default_prop = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let default_mono = fonts
        .families
        .get(&egui::FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();

    // 常规：英文/数字用 Segoe UI，中文回退微软雅黑，特殊符号依次回退。
    fonts.families.insert(
        egui::FontFamily::Proportional,
        chain(
            &[
                "segoe", "msyh", "simhei", "seguisym", "gadugi", "malgun", "emoji",
            ],
            &default_prop,
        ),
    );
    // 等宽：Consolas 排第一让 wxid/时间戳/代码真正等宽，中文回退雅黑。
    fonts.families.insert(
        egui::FontFamily::Monospace,
        chain(&["consolas", "msyh", "simhei"], &default_mono),
    );
    // 真粗体：缺 msyhbd.ttc 时回退到常规字体再回退默认字体，保证任何机器都不出方块。
    fonts.families.insert(
        egui::FontFamily::Name(theme::BOLD_FAMILY.into()),
        chain(
            &["segoe_bold", "msyh_bold", "segoe", "msyh", "simhei"],
            &default_prop,
        ),
    );

    ctx.set_fonts(fonts);
    loaded_cjk
}

/// 解码标准 base64 字符串（用于实时预览 `data_url` 转图片字节）。
fn decode_base64_str(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

/// 把已离线恢复的图片字节解码为 egui 可直接上传的 RGBA 像素。
/// 桌面端只启用 PNG/JPEG；不能解码时返回原因，由上层保留文字和错误提示。
fn decode_archive_preview(
    bytes: &[u8],
    mime: &str,
) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| {
        format!(
            "图片已识别为 {mime}，但桌面预览只解码 PNG/JPEG，当前文件无法显示（{e}）；可导出静态站点用浏览器查看"
        )
    })?;
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || u64::from(width).saturating_mul(u64::from(height)) > 40_000_000
    {
        return Err(format!(
            "图片分辨率 {width}×{height} 超出界面预览上限；可导出静态站点查看"
        ));
    }
    Ok((width, height, decoded.to_rgba8().into_raw()))
}

/// 初始化整体外观。放在这里而不是 theme 模块：调用顺序是
/// 「先装字体再设样式」，样式里有依赖字体度量算出来的东西。
///
/// 返回实际载入的中文字体名列表 —— 空列表意味着整个界面都会是方块，
/// 这件事必须让用户看到（写进日志区），不能只打在 stderr 上：
/// release 构建带 windows_subsystem = "windows"，根本没有控制台。
pub fn setup(ctx: &egui::Context) -> Vec<&'static str> {
    let loaded = install_fonts(ctx);
    theme::apply(ctx);
    loaded
}

/// 是否按纯离线模式启动：`--no-default-features` 编译的纯离线版永远为 true；完整版可用 `--offline` 显式开启。
pub fn offline_mode_requested(args: &[String]) -> bool {
    !cfg!(feature = "host") || args.iter().any(|a| a == "--offline")
}

/// 启动时用的入口：纯离线模式不建任何连接线程；完整模式先初始化运行根再拉起/连接 engine。
pub fn start(ctx: &egui::Context) -> GuiApp {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let offline = offline_mode_requested(&raw_args);
    let fonts = setup(ctx);

    // 截图夹具（仅 screenshot 特性）：实时页演示数据绝不连接或拉起 engine。
    // 机器上已有 engine 时，握手成功后的 just_connected 会立刻拉真状态/会话覆盖假数据，
    // 截图结果随用户环境漂移；这里用无网络句柄、无托盘的实例保证 100% 可重复。
    #[cfg(feature = "screenshot")]
    if crate::demo::enabled() {
        let (tx, receiver) = mpsc::channel();
        drop(tx);
        let mut app = GuiApp {
            state: AppState::default(),
            net: None,
            events: receiver,
            scroll_to_bottom: false,
            tray: None,
            last_tray_bot: None,
            picker_target: None,
            pending_quick_add: None,
            pending_reload_at: None,
            catalog_rx: None,
            catalog_reload_rx: None,
            catalog_reload_dirty: false,
            catalog_reload_full: false,
            catalog_preview_rx: None,
            catalog_preview_req_id: 0,
            browse_vault_jobs: Vec::new(),
            autopick: false,
        };
        app.state.offline_mode = offline;
        app.state.catalog = CatalogState::for_args(&raw_args);
        app.state.browse =
            crate::state::BrowseState::new(app.state.catalog.vault_path.clone(), offline);
        app.state.runtime_data_root = "C:\\Users\\demo\\AppData\\Local\\WxLink".into();
        crate::demo::fill(&mut app.state);
        if std::env::var_os("WXLINK_GUI_DEMO_NO_SELECT").is_some() {
            app.state.selected = None;
            app.state.bubbles.clear();
            app.state.messages_target.clear();
            app.state.messages_note = "从左侧选择一个会话".into();
        }
        if app.state.catalog.page == AppPage::Live && offline {
            app.state.catalog.page = AppPage::Records;
        }
        return app;
    }

    if offline {
        let (tx, receiver) = mpsc::channel();
        drop(tx); // 没有任何网络线程 sender；drain_events 永远收到空。
        let mut app = GuiApp::new_offline(receiver, &fonts);
        app.state.catalog = CatalogState::for_args(&raw_args);
        app.state.browse.vault_path = app.state.catalog.vault_path.clone();
        app.state.browse.set_offline(true);
        if app.state.catalog.page == AppPage::Live {
            app.state.catalog.page = AppPage::Records;
        }
        app.state.runtime_data_root = wxlink_paths::plan_for_args(&raw_args)
            .map(|p| p.data_root.display().to_string())
            .unwrap_or_else(|_| app.state.catalog.db_path.clone());
        #[cfg(feature = "screenshot")]
        if crate::demo::enabled() {
            crate::demo::fill(&mut app.state);
            app.state.catalog.page = match std::env::var("WXLINK_GUI_DEMO_CATALOG").as_deref() {
                Ok("backup") => AppPage::Backup,
                Ok("browse") => AppPage::Browse,
                _ => AppPage::Records,
            };
            app.state.catalog.status =
                "纯离线演示界面（合成截图夹具数据）；本进程不会启动或连接 engine".into();
            return app;
        }

        if Path::new(&app.state.catalog.db_path).is_file() {
            app.reload_catalog();
            app.state.catalog.status = "正在后台打开本地档案库…".to_string();
        } else {
            app.state.catalog.status =
                "纯离线模式：可直接导入外部记录（自动建库），或在上方填写路径点“打开/新建”。"
                    .into();
        }
        return app;
    }

    let selection = net::gui_selection(&raw_args);
    if let Ok(wxlink_ipc::Selection::Runtime { root, .. }) = &selection {
        // 首次启动先把 config/data 初始化好（已有配置不改），engine 收到 --data-dir 后即可直接运行。
        let _ = wxlink_paths::init_runtime_root(root);
    }
    let catalog = CatalogState::for_args(&raw_args);
    let ctx_wake = ctx.clone();
    let options = net::NetOptions {
        selection,
        auto_launch: !cfg!(feature = "screenshot"),
        on_event_wake: Some(std::sync::Arc::new(move || ctx_wake.request_repaint())),
        ..Default::default()
    };
    let (handle, receiver) = net::spawn_with(options);
    let mut app = GuiApp::new(receiver, handle, &fonts);
    #[cfg(feature = "screenshot")]
    let demo_active = crate::demo::enabled();
    #[cfg(not(feature = "screenshot"))]
    let demo_active = false;
    if !demo_active {
        app.state.catalog = catalog;
        app.state.browse.vault_path = app.state.catalog.vault_path.clone();
        if std::env::var_os("WXLINK_GUI_START_PAGE").is_some()
            && matches!(app.state.catalog.page, AppPage::Backup | AppPage::Records)
        {
            app.reload_catalog();
        }
    }
    app.state.runtime_data_root = wxlink_paths::plan_for_args(&raw_args)
        .map(|p| p.data_root.display().to_string())
        .unwrap_or_else(|_| app.state.catalog.db_path.clone());
    app
}

#[cfg(test)]
mod tests {
    use super::{
        decode_archive_preview, offline_mode_requested, AppPage, Cmd, ConfigAction, GuiApp,
        RecallAction,
    };
    use wxlink_catalog::external::ExternalOptions;
    use wxlink_catalog::{Catalog, ImportFormat};

    #[test]
    fn offline_app_has_no_net_handle_and_rejects_live_requests() {
        assert!(offline_mode_requested(&["--offline".into()]));
        assert_eq!(offline_mode_requested(&[]), !cfg!(feature = "host"));

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        assert!(app.net.is_none(), "纯离线实例不得持有网络句柄");
        assert!(app.tray.is_none(), "纯离线实例不起常驻托盘后台");
        assert!(app.state.offline_mode);
        assert_eq!(app.state.catalog.page, AppPage::Records);
        app.request(Cmd::Status);
        assert!(app.state.pending.is_empty(), "纯离线模式禁止发出实时请求");
    }

    #[test]
    fn log_panel_top_actions_work_offline_and_mutex_with_engine_panel() {
        use super::TopAction;
        use crate::view::logs::LogAction;

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        let ctx = eframe::egui::Context::default();

        // 离线启动初始化本身可能记一条 error 日志，先清零基线再断言增量。
        app.state.log_unread_errors = 0;
        app.state.log_unread_warns = 0;
        app.state.log("error", "离线错误日志");
        assert_eq!(app.state.log_unread_errors, 1);

        // 离线模式下 handle_top 也必须处理日志浮层开合（不能被 offline_mode 提前 return 吞掉）。
        app.handle_top(&ctx, TopAction::ToggleLogPanel);
        assert!(app.state.log_panel_open);
        assert_eq!(app.state.log_unread_errors, 0);

        app.handle_top(&ctx, TopAction::CloseLogPanel);
        assert!(!app.state.log_panel_open);

        // 双向互斥：打开日志关掉引擎面板；再打开引擎面板关掉日志。
        app.state.engine_panel.open = true;
        app.handle_top(&ctx, TopAction::ToggleLogPanel);
        assert!(app.state.log_panel_open && !app.state.engine_panel.open);

        app.state.offline_mode = false;
        app.handle_top(&ctx, TopAction::ToggleEnginePanel);
        assert!(app.state.engine_panel.open && !app.state.log_panel_open);

        app.state.log_panel_open = true;
        app.handle_logs(&ctx, LogAction::Close);
        assert!(!app.state.log_panel_open);
    }

    #[test]
    fn open_config_basic_action_selects_basic_section_and_opens_panel() {
        use super::TopAction;

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        app.state.offline_mode = false;
        app.state.config.form_section = crate::view::config::FormSection::Model;
        app.state.config.open = false;
        let ctx = eframe::egui::Context::default();

        app.handle_top(&ctx, TopAction::OpenConfigBasic);
        assert_eq!(
            app.state.config.form_section,
            crate::view::config::FormSection::Basic,
            "菜单直达按钮必须把配置切到草稿模式所在的「基础与白名单」分区"
        );
        assert!(app.state.config.open, "菜单直达按钮必须打开配置窗");
    }

    #[test]
    fn archive_preview_decodes_png_and_jpeg_into_rgba_pixels() {
        let source = image::RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([(x * 70) as u8, (y * 90) as u8, 33, 255])
        });
        for (format, mime) in [
            (image::ImageFormat::Png, "image/png"),
            (image::ImageFormat::Jpeg, "image/jpeg"),
        ] {
            let mut encoded = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(source.clone())
                .write_to(&mut encoded, format)
                .unwrap();
            let (width, height, rgba) = decode_archive_preview(encoded.get_ref(), mime).unwrap();
            assert_eq!((width, height), (3, 2));
            assert_eq!(rgba.len(), 3 * 2 * 4);
            // JPEG 有损，只检查解码后的尺寸、通道数和不透明 alpha。
            assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
        }
    }

    #[test]
    fn archive_preview_rejects_non_image_bytes() {
        let err = decode_archive_preview(b"not an image", "image/png").unwrap_err();
        assert!(err.contains("桌面预览只解码 PNG/JPEG"));
    }

    #[test]
    fn offline_preview_uses_archived_copy_and_writes_nothing_to_disk() {
        fn all_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut out = Vec::new();
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(all_files(&p));
                } else {
                    out.push(p);
                }
            }
            out.sort();
            out
        }

        let root = std::env::temp_dir().join(format!(
            "wxlink-gui-real-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src_png = root.join("src/holiday.png");
        let img = image::RgbaImage::from_fn(16, 12, |x, y| {
            image::Rgba([(x * 12) as u8, (y * 15) as u8, 200, 255])
        });
        img.save(&src_png).unwrap();

        let db = root.join("catalog/catalog.sqlite");
        let mut cat = wxlink_catalog::Catalog::open(&db).unwrap();
        let json_path = root.join("src/one.json");
        std::fs::write(
            &json_path,
            r#"[{"conversation":"旅行相册","time":1700000000,"sender":"我","text":"合成的海边的照片"}]"#,
        )
        .unwrap();
        wxlink_catalog::external::import_file(
            &mut cat,
            &json_path,
            wxlink_catalog::ImportFormat::Auto,
            &wxlink_catalog::external::ExternalOptions::default(),
        )
        .unwrap();
        let msg = &cat
            .query_messages(&wxlink_catalog::MessageQuery::default())
            .unwrap()[0];
        cat.attach_archived_file(msg.id, &src_png, "holiday.png", "image/png")
            .unwrap();
        let messages = cat
            .query_messages(&wxlink_catalog::MessageQuery::default())
            .unwrap();
        let message_id = messages[0].id;
        assert!(messages[0].attachment.is_some());
        drop(cat);

        // 原文件删除、导入源 JSON 删除：预览只能依靠归档副本。
        std::fs::remove_dir_all(root.join("src")).unwrap();
        let files_before = all_files(&root);
        let db_before = std::fs::read(&db).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        app.state.catalog.db_path = db.display().to_string();
        app.state.catalog.messages = messages;
        let ctx = eframe::egui::Context::default();
        app.preview_catalog_image(&ctx, message_id);
        assert!(
            app.catalog_preview_rx.is_some(),
            "图片解码应在后台线程异步执行，preview_catalog_image 立即返回不阻塞 UI"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.catalog_preview_rx.is_some() && std::time::Instant::now() < deadline {
            app.poll_async_ui_work(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let preview = app
            .state
            .catalog
            .preview
            .as_ref()
            .expect("应生成预览面板状态");
        assert!(preview.error.is_none(), "预览不应报错: {:?}", preview.error);
        assert!(preview.texture.is_some(), "真实 PNG 应解码并上传为内存纹理");
        assert_eq!(
            all_files(&root),
            files_before,
            "预览绝不能往磁盘写明文或新文件"
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            db_before,
            "预览只读不改档案库字节"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recall_settings_entry_opens_config_wechat_enhance_section() {
        use super::TopAction;
        use crate::state::recall_settings::WeChatEnhanceSub;
        use crate::view::config::FormSection;
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        app.state.offline_mode = false;
        let ctx = eframe::egui::Context::default();

        app.handle_top(&ctx, TopAction::OpenRecallSettings);
        assert!(
            app.state.config.open
                && app.state.config.form_section == FormSection::WeChatEnhance
                && app.state.config.wechat_enhance_sub == WeChatEnhanceSub::Channel2,
            "顶栏防撤回入口必须打开配置窗口并落到微信本体增强 → 防撤回通道2"
        );

        // 关闭按钮在内嵌模式下关闭宿主配置窗口
        app.handle_recall_settings(&ctx, RecallAction::Close);
        assert!(!app.state.config.open, "内嵌面板关闭按钮关闭宿主配置窗口");

        app.state.config.open = true;
        app.handle_config(ConfigAction::OpenEnginePanel);
        assert!(app.state.config.open);
        assert!(app.state.engine_panel.open);
    }

    #[test]
    fn catalog_reload_runs_in_background_and_applies_results() {
        let root = std::env::temp_dir().join(format!(
            "wxlink-gui-async-cat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("catalog.sqlite");
        let src_json = root.join("in.json");
        std::fs::write(
            &src_json,
            r#"[{"conversation":"后台加载测试会话","time":1700000000,"sender":"我","text":"异步查询验证消息"}]"#,
        )
        .unwrap();
        let mut cat = Catalog::open(&db).unwrap();
        wxlink_catalog::external::import_file(
            &mut cat,
            &src_json,
            ImportFormat::Auto,
            &ExternalOptions::default(),
        )
        .unwrap();
        drop(cat);

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        app.state.catalog.db_path = db.display().to_string();
        let ctx = eframe::egui::Context::default();
        app.reload_catalog();
        assert!(
            app.catalog_reload_rx.is_some(),
            "reload_catalog 立即登记后台任务并返回"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.catalog_reload_rx.is_some() && std::time::Instant::now() < deadline {
            app.poll_async_ui_work(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.catalog_reload_rx.is_none(), "后台任务必须在超时前完成");
        assert!(
            app.state.catalog.error.is_none(),
            "档案加载不应报错: {:?}",
            app.state.catalog.error
        );
        assert_eq!(app.state.catalog.conversations.len(), 1);
        assert_eq!(app.state.catalog.messages.len(), 1);
        assert_eq!(app.state.catalog.messages[0].text, "异步查询验证消息");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn masked_key_debug_never_prints_secret() {
        let secret = "0123456789abcdef";
        let masked = crate::state::MaskedKey(secret.to_string());
        let rendered = format!("{masked:?}");
        assert_eq!(rendered, "MaskedKey(***)");
        assert!(!rendered.contains(secret));
    }
}

#[cfg(test)]
mod browse_integration_tests {
    use super::*;
    use serde_json::json;
    use wxlink_ipc::ErrorInfo;
    use wxlink_vault::{ContactQuery, ContactsPage, FavoriteQuery, GroupQuery, MomentQuery};

    fn contacts_q(query_str: &str, offset: usize) -> crate::state::BrowseQuery {
        crate::state::BrowseQuery::Contacts(ContactQuery {
            kind: "friend".into(),
            query: query_str.into(),
            limit: 50,
            offset,
        })
    }

    fn contacts_page_value(total: usize, username: &str) -> serde_json::Value {
        let mut page = serde_json::to_value(ContactsPage {
            contacts: vec![wxlink_vault::ContactView {
                id: 1,
                username: username.into(),
                display_name: "示例好友".into(),
                local_type: 1,
                flag: 1,
                category: "friend".into(),
                is_friend: true,
                source_table: "contact".into(),
                ..Default::default()
            }],
            total,
            limit: 50,
            offset: 0,
            has_more: false,
            kind: "friend".into(),
        })
        .unwrap();
        page["ok"] = json!(true);
        page["source"] = json!("readonly_snapshot");
        page
    }

    #[test]
    fn browse_cmd_wire_shape_and_no_write_locks() {
        let cases = [
            (
                contacts_q("", 0),
                "contacts",
                vec!["kind", "query", "limit", "offset"],
            ),
            (
                crate::state::BrowseQuery::Moments(MomentQuery {
                    query: "咖啡".into(),
                    user: Some("wxid_demo".into()),
                    after_time: Some(1_700_000_000),
                    before_time: None,
                    limit: 20,
                    offset: 10,
                }),
                "moments",
                vec!["query", "user", "after_time", "limit", "offset"],
            ),
            (
                crate::state::BrowseQuery::Favorites(FavoriteQuery {
                    query: "报销".into(),
                    fav_type: Some(8),
                    tag: Some("工作".into()),
                    after_time: None,
                    before_time: None,
                    limit: 20,
                    offset: 0,
                }),
                "favorites",
                vec!["query", "type", "tag", "limit", "offset"],
            ),
            (
                crate::state::BrowseQuery::GroupMembers(GroupQuery {
                    group: "demo_room@chatroom".into(),
                    limit: 100,
                    offset: 0,
                }),
                "group_members",
                vec!["group", "limit", "offset"],
            ),
        ];
        for (q, wire, keys) in cases {
            let cmd = Cmd::Browse { query: q };
            assert_eq!(cmd.op(), wire);
            assert!(!cmd.writes_wechat() && !cmd.locks_ui());
            let params = cmd.params();
            for k in &keys {
                assert!(
                    params.contains_key(*k),
                    "{wire} params 缺少 {k}: {params:?}"
                );
            }
            for reserved in ["id", "v", "op"] {
                assert!(!params.contains_key(reserved));
            }
            let req = serde_json::to_value(wxlink_ipc::proto::Request {
                id: 9,
                v: wxlink_ipc::PROTO_VERSION,
                op: cmd.op().to_string(),
                params: cmd.params(),
            })
            .unwrap();
            assert_eq!(req["op"], wire);
            assert_eq!(req["v"], 1);
        }
    }

    #[test]
    fn browse_appstate_applies_engine_response_and_routes_errors() {
        let mut st = crate::state::AppState {
            offline_mode: false,
            ..Default::default()
        };
        let q = contacts_q("", 0);
        st.browse.mark_loading(&q);
        let id = st.begin_request(Cmd::Browse { query: q.clone() });
        assert!(st.apply(NetEvent::Response {
            id,
            ok: true,
            data: Some(contacts_page_value(1, "wxid_demo_friend")),
            error: None,
        }));
        assert!(!st.browse.contacts.loading);
        assert_eq!(st.browse.contacts.page.as_ref().map(|p| p.total), Some(1));

        st.browse.mark_loading(&q);
        let id_err = st.begin_request(Cmd::Browse { query: q.clone() });
        assert!(st.apply(NetEvent::Response {
            id: id_err,
            ok: false,
            data: None,
            error: Some(ErrorInfo::new("snapshot_unavailable", "测试快照无密钥")),
        }));
        assert!(!st.browse.contacts.loading);
        let err = st.browse.contacts.error.as_deref().unwrap_or("");
        assert!(
            err.contains("测试快照无密钥") && err.contains("snapshot_unavailable"),
            "{err}"
        );
    }

    #[test]
    fn browse_stale_response_timeout_and_disconnect_clear_busy_correctly() {
        let mut st = crate::state::AppState {
            offline_mode: false,
            ..Default::default()
        };
        let q_old = contacts_q("旧", 0);
        let q_new = contacts_q("新", 0);
        st.browse.mark_loading(&q_old);
        let id_old = st.begin_request(Cmd::Browse {
            query: q_old.clone(),
        });
        st.browse.mark_loading(&q_new);
        let id_new = st.begin_request(Cmd::Browse {
            query: q_new.clone(),
        });

        st.apply(NetEvent::Response {
            id: id_old,
            ok: true,
            data: Some(contacts_page_value(99, "wxid_old")),
            error: None,
        });
        assert!(st.browse.contacts.page.is_none(), "旧响应不得覆盖新查询");
        assert!(
            st.browse.contacts.loading,
            "新查询仍在途不能被旧响应清掉 loading"
        );

        st.apply(NetEvent::Response {
            id: id_new,
            ok: true,
            data: Some(contacts_page_value(2, "wxid_new")),
            error: None,
        });
        assert_eq!(st.browse.contacts.page.as_ref().map(|p| p.total), Some(2));
        assert!(!st.browse.contacts.loading);

        // 超时回收
        st.browse.mark_loading(&q_new);
        let id_timeout = st.begin_request(Cmd::Browse {
            query: q_new.clone(),
        });
        st.pending_since.insert(
            id_timeout,
            std::time::Instant::now() - std::time::Duration::from_secs(130),
        );
        assert_eq!(st.expire_stale_pending(std::time::Instant::now()), 1);
        assert!(
            !st.browse.contacts.loading,
            "超时回收必须解除 browse loading"
        );

        // 本地未发出
        st.browse.mark_loading(&q_new);
        st.fail_unsent_request(&Cmd::Browse {
            query: q_new.clone(),
        });
        assert!(!st.browse.contacts.loading);
        assert!(st.browse.contacts.error.is_some());

        // 断线清理
        st.browse.mark_loading(&q_new);
        st.begin_request(Cmd::Browse { query: q_new });
        st.apply(NetEvent::Disconnected {
            reason: "测试断线".into(),
        });
        assert!(!st.browse.contacts.loading);
        assert!(!st.browse.any_loading());
    }

    #[test]
    fn gui_offline_vault_browse_runs_in_background_thread_and_pages() {
        let root = std::env::temp_dir().join(format!(
            "wxlink-gui-browse-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let vault_dir = root.join("vault");
        std::fs::create_dir_all(vault_dir.join("contact")).unwrap();
        {
            let conn =
                rusqlite::Connection::open(vault_dir.join("contact").join("contact.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, nick_name TEXT, remark TEXT);
                 CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
                 CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
                 INSERT INTO contact VALUES
                   (1,'wxid_friend_gui',1,'gui_alias',1,0,0,'GUI好友昵称','GUI备注'),
                   (2,'wxid_cache_gui',3,'',4,0,0,'缓存昵称',''),
                   (3,'demo_room@chatroom',2,'',2,0,0,'演示群名','');
                 INSERT INTO chat_room VALUES (100,'demo_room@chatroom','wxid_friend_gui',NULL);
                 INSERT INTO chatroom_member VALUES (100,1),(100,2);",
            )
            .unwrap();
        }

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        app.state.browse.vault_path = vault_dir.display().to_string();
        let ctx = egui::Context::default();

        app.handle_browse_action(
            &ctx,
            crate::view::browse::BrowseAction::QueryTab(crate::state::BrowseTab::Contacts),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline && app.state.browse.contacts.page.is_none() {
            app.poll_browse_vault_jobs();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let cp = app
            .state
            .browse
            .contacts
            .page
            .as_ref()
            .expect("后台 Vault 好友查询应回填结果");
        assert_eq!(cp.total, 1);
        assert_eq!(cp.contacts[0].username, "wxid_friend_gui");
        assert!(!app.state.browse.contacts.loading);

        app.handle_browse_action(
            &ctx,
            crate::view::browse::BrowseAction::JumpToGroupMembers("demo_room@chatroom".into()),
        );
        assert_eq!(app.state.browse.tab, crate::state::BrowseTab::GroupMembers);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline && app.state.browse.group_members.page.is_none()
        {
            app.poll_browse_vault_jobs();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let gp = app
            .state
            .browse
            .group_members
            .page
            .as_ref()
            .expect("跳转群成员后后台查询应回填成员列表");
        assert_eq!(gp.total, 2);
        assert!(gp
            .members
            .iter()
            .any(|m| m.username == "wxid_friend_gui" && m.is_owner));
        assert!(!app.state.browse.group_members.loading);

        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    struct AccessTestDir(std::path::PathBuf);

    impl AccessTestDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-gui-app-access-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for AccessTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn offline_access_control_entry_load_and_save_use_local_temp_file() {
        use super::TopAction;
        use crate::state::access_control::AccessAction;

        let dir = AccessTestDir::new("offline");
        let path = dir.0.join("access-policy.toml");
        std::fs::write(&path, "enabled = true\n[mcp]\nsend_message = false\n").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut app = GuiApp::new_offline(rx, &[]);
        let ctx = eframe::egui::Context::default();

        app.handle_top(&ctx, TopAction::OpenAccessControl);
        assert!(app.state.config.open);
        assert_eq!(
            app.state.config.form_section,
            crate::view::config::FormSection::AccessControl
        );
        assert!(
            !app.state.config.loading,
            "纯离线打开配置窗不能拉 bot-config"
        );
        assert!(app.state.pending.is_empty());

        app.state.access_control.path = path.display().to_string();
        app.maybe_load_access_control();
        assert!(app.state.access_control.loaded);
        assert!(app.state.access_control.draft_policy.enabled);
        assert_eq!(
            app.state
                .access_control
                .draft_policy
                .mcp
                .get(wxlink_paths::access::AccessCapability::SendMessage),
            Some(false)
        );
        assert!(!app.state.access_control.loading);

        // 外部改盘后，继续停留在该页不应每帧自动重拉冲掉草稿。
        std::fs::write(&path, "enabled = false\n[mcp]\nsend_message = true\n").unwrap();
        app.maybe_load_access_control();
        assert!(app.state.access_control.draft_policy.enabled);

        // 手动重新加载才读入外部新版本。
        app.handle_access_control(AccessAction::Load);
        assert!(!app.state.access_control.draft_policy.enabled);

        assert!(app.state.access_control.set_capability(
            wxlink_paths::access::AccessPrincipal::Mcp,
            wxlink_paths::access::AccessCapability::SendMessage,
            false
        ));
        assert!(app.state.access_control.set_root_bool("enabled", true));
        let draft = app.state.access_control.draft_text.clone();
        let rev = app.state.access_control.rev.clone();
        app.handle_access_control(AccessAction::Save {
            text: draft.clone(),
            base_rev: Some(rev),
            save: true,
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), draft);
        assert!(!app.state.access_control.dirty);
        assert_eq!(
            app.state.access_control.status_msg.as_ref().map(|m| m.0),
            Some(true)
        );

        app.handle_config(ConfigAction::Close);
        assert!(!app.state.config.open);
    }

    #[test]
    fn online_access_control_precheck_blocks_denied_gui_and_sends_allowed_cmds() {
        use crate::net::{NetCmd, NetEvent};
        use crate::state::access_control::AccessAction;
        use crate::state::ConnState;
        use std::sync::mpsc::TryRecvError;

        let dir = AccessTestDir::new("online");
        let path = dir.0.join("access-policy.toml");
        let locked = "enabled = true\n[gui]\nchange_policy = false\n";
        std::fs::write(&path, locked).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let (handle, cmd_rx) = crate::net::NetHandle::test_channel();
        let mut app = GuiApp::new_offline(rx, &[]);
        app.net = Some(handle);
        app.state.offline_mode = false;
        app.state.conn = ConnState::Connected {
            version: "0.1.0".into(),
            proto: 1,
        };

        app.state.access_control.path = path.display().to_string();
        app.state.access_control.local_load();
        assert!(app.state.access_control.set_root_bool("enabled", false));
        let draft = app.state.access_control.draft_text.clone();
        let rev = app.state.access_control.rev.clone();

        app.handle_access_control(AccessAction::Save {
            text: draft,
            base_rev: Some(rev),
            save: true,
        });
        assert!(matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(app.state.pending.is_empty());
        assert!(!app.state.access_control.saving);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), locked);
        assert!(app
            .state
            .access_control
            .status_msg
            .as_ref()
            .is_some_and(|(ok, m)| !*ok
                && m.contains("access_denied")
                && m.contains("本机文本编辑器")));

        // 放开磁盘上的 gui.change_policy 后，在线保存真正发出 Cmd 并等待回包。
        let unlocked = "enabled = false\n[mcp]\nsend_message = true\n";
        std::fs::write(&path, unlocked).unwrap();
        app.state.access_control.local_load();
        assert!(app.state.access_control.set_capability(
            wxlink_paths::access::AccessPrincipal::Mcp,
            wxlink_paths::access::AccessCapability::SendMessage,
            false
        ));
        let draft = app.state.access_control.draft_text.clone();
        let rev2 = app.state.access_control.rev.clone();
        app.handle_access_control(AccessAction::Save {
            text: draft.clone(),
            base_rev: Some(rev2.clone()),
            save: true,
        });
        assert!(app.state.access_control.saving);
        let sid = match cmd_rx.try_recv() {
            Ok(NetCmd::Request { id, cmd }) => {
                assert_eq!(
                    cmd,
                    Cmd::AccessPolicySet {
                        text: draft.clone(),
                        base_rev: Some(rev2),
                        save: true,
                    }
                );
                id
            }
            _ => panic!("在线允许保存时必须向网络通道发出 AccessPolicySet"),
        };
        assert!(app.state.apply(NetEvent::Response {
            id: sid,
            ok: true,
            data: Some(serde_json::json!({
                "ok": true, "saved": true, "valid": true, "conflict": false,
                "unchanged": false, "problems": [], "rev": "rev-after-save", "path": path.display().to_string()
            })),
            error: None,
        }));
        assert!(!app.state.access_control.saving);
        assert!(!app.state.access_control.dirty);
        assert_eq!(app.state.access_control.rev, "rev-after-save");

        // 进入分类自动拉一次、重复帧不重发，离开分类再进可重新拉。
        app.state.access_control.loaded = false;
        app.state.access_control.auto_load_done = false;
        app.state.config.open = true;
        app.state.config.form_section = crate::view::config::FormSection::AccessControl;
        app.maybe_load_access_control();
        assert!(app.state.access_control.loading);
        let gid = match cmd_rx.try_recv() {
            Ok(NetCmd::Request { id, cmd }) => {
                assert_eq!(cmd, Cmd::AccessPolicyGet);
                id
            }
            _ => panic!("进入访问控制分类必须自动发出 AccessPolicyGet"),
        };
        app.maybe_load_access_control();
        assert!(matches!(cmd_rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(app.state.apply(NetEvent::Response {
            id: gid,
            ok: true,
            data: Some(serde_json::json!({
                "ok": true, "path": path.display().to_string(), "exists": true,
                "text": unlocked, "rev": "rev-from-engine", "broken_error": null, "recent": []
            })),
            error: None,
        }));
        assert!(app.state.access_control.loaded);
        assert!(!app.state.access_control.loading);
        assert_eq!(app.state.access_control.draft_text, unlocked);
    }
}
