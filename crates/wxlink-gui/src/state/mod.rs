//! 界面状态：收到的东西存哪、怎么变成可画的数据（核心容器与事件分发）。

pub mod access_control;
mod browse;
mod catalog;
mod chat;
mod config;
mod engine_panel;
mod picker;
pub mod recall_settings;

#[cfg(test)]
mod tests;

pub use browse::{BrowseData, BrowseQuery, BrowseSource, BrowseState, BrowseTab};
#[cfg(test)]
pub use catalog::MaskedKey;
pub use catalog::{AppPage, ArchivePreview, CatalogState, PrunePreviewState};
#[cfg(any(test, feature = "screenshot"))]
pub use chat::group_messages;
pub use chat::{Bubble, Side};
pub use config::{BalanceQueryState, ConfigState, ConfigTab, ModelsQueryState};
pub use engine_panel::EnginePanelState;
pub use picker::ContactPicker;
pub use recall_settings::RecallSettingsState;

use std::collections::VecDeque;

use serde_json::Value;

use crate::dto::{
    BackupData, BotDraftsData, BotMoodData, BotMuteData, BotTestData, ConfigData, DecisionEvent,
    DraftItem, DraftItemExt, ExportCancelData, ExportEvent, ExportStartData, LogEvent,
    MessageEvent, ProfileRecallData, ReadData, RecallItem, SearchData, SendData, SessionItem,
    SessionsData, StatusData,
};
use crate::fmt;
use crate::net::{Cmd, NetEvent};

/// 日志区最多留多少行。
pub const MAX_LOG_LINES: usize = 500;

/// 实时撤回原文缓存最多保留条数（防撤回长跑会话下无界插入会拖垮内存与线性查重）。
pub const MAX_CACHED_RECALLS: usize = 200;

/// 消息区最多留多少条。
pub const MAX_MESSAGES: usize = 400;

/// 每次读取聊天消息的默认条数、递增步长与服务端上限。
pub const DEFAULT_CHAT_LIMIT: u32 = 60;
pub const MAX_CHAT_LIMIT: u32 = 200;

/// 会话列表筛选模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFilter {
    All,
    Watched,
    Groups,
}

/// 日志级别筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFilter {
    /// 隐藏 debug 高频噪音，保留 info / warn / error。
    Normal,
    /// 仅显示 warn 与 error。
    WarnError,
    /// 显示全部日志（含 debug）。
    All,
}

/// 最近一次发送失败或限流提示（用于消息区输入栏上方精准提示与倒计时）。
#[derive(Debug, Clone, PartialEq)]
pub struct SendFeedback {
    pub target: String,
    pub code: String,
    pub message: String,
    pub rate_limit_until: Option<std::time::Instant>,
}

/// Bot 检查与调试面板标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotPanelTab {
    Mood,
    Test,
}

/// 当前会话的 Bot 心情记忆查看/编辑与沙盒试算面板状态。
#[derive(Debug, Clone, PartialEq)]
pub struct BotInspectorState {
    pub open: bool,
    pub tab: BotPanelTab,
    pub mood_busy: bool,
    pub mood_data: Option<Result<BotMoodData, String>>,
    pub nick_draft: String,
    pub fact_draft: String,
    pub mood_slider: i32,
    pub test_sender: String,
    pub test_input: String,
    pub test_include_images: bool,
    pub test_busy: bool,
    pub test_result: Option<Result<BotTestData, String>>,
    /// 最近一次试算结果对应的请求 `mode`（`context_only` 时 reply 为 null 不代表「未命中」）。
    pub test_result_mode: Option<String>,
}

impl Default for BotInspectorState {
    fn default() -> Self {
        Self {
            open: false,
            tab: BotPanelTab::Mood,
            mood_busy: false,
            mood_data: None,
            nick_draft: String::new(),
            fact_draft: String::new(),
            mood_slider: 70,
            test_sender: String::new(),
            test_input: String::new(),
            test_include_images: false,
            test_busy: false,
            test_result: None,
            test_result_mode: None,
        }
    }
}

/// 导出当前会话明文数据库的临时确认面板状态。
#[derive(Debug, Clone, PartialEq)]
pub struct BackupPrompt {
    pub target: String,
    pub title: String,
    pub out_path: String,
    pub running: bool,
    pub last_result: Option<Result<String, String>>,
}

/// 富媒体导出高级选项与实时进度状态。
#[derive(Debug, Clone, PartialEq)]
pub struct ExportPanelState {
    pub format: String,
    pub batch_mode: bool,
    pub selected_targets: std::collections::BTreeSet<String>,
    pub include_media: bool,
    pub incremental: bool,
    pub overwrite: bool,
    pub after_text: String,
    pub before_text: String,
    pub img_key: String,
    pub from_db: String,
    pub stage: String,
    pub rows_done: usize,
    pub rows_total: usize,
    pub target_index: usize,
    pub target_total: usize,
    pub progress_msg: String,
    pub last_out_path: String,
    pub media_summary: String,
    pub canceling: bool,
}

impl Default for ExportPanelState {
    fn default() -> Self {
        Self {
            format: "html".into(),
            batch_mode: false,
            selected_targets: Default::default(),
            include_media: true,
            incremental: true,
            overwrite: false,
            after_text: String::new(),
            before_text: String::new(),
            img_key: String::new(),
            from_db: String::new(),
            stage: String::new(),
            rows_done: 0,
            rows_total: 0,
            target_index: 0,
            target_total: 0,
            progress_msg: String::new(),
            last_out_path: String::new(),
            media_summary: String::new(),
            canceling: false,
        }
    }
}

/// 根据格式切换输出文件路径扩展名（批量/目录模式下保持目录不变）。
pub fn sync_export_out_path_ext(out_path: &mut String, fmt: &str, batch_mode: bool) {
    let ext = match fmt {
        "html" => "html",
        "markdown" => "md",
        "json" => "json",
        "csv" => "csv",
        _ => "db",
    };
    let p = std::path::Path::new(out_path.as_str());
    if batch_mode {
        if let Some(stem) = p.file_name().and_then(|s| s.to_str()) {
            if p.extension().is_some() && !stem.is_empty() {
                if let Some(parent) = p.parent() {
                    *out_path = parent.display().to_string();
                }
            }
        }
        return;
    }
    if p.is_dir() || out_path.ends_with(['/', '\\']) {
        return;
    }
    if !out_path.trim().is_empty() {
        *out_path = p.with_extension(ext).display().to_string();
    }
}

/// 界面上要显示的一行日志。
#[derive(Debug, Clone, PartialEq)]
pub struct LogLine {
    pub level: String,
    pub ts: i64,
    pub text: String,
}

impl LogLine {
    pub fn new(level: impl Into<String>, text: impl Into<String>) -> Self {
        let level = level.into();
        Self {
            level,
            ts: fmt::now_unix(),
            text: text.into(),
        }
    }

    pub fn is_error(&self) -> bool {
        // 用 eq_ignore_ascii_case 代替每次 to_ascii_lowercase() 分配（角标与日志筛选每帧都会调用）。
        self.level.eq_ignore_ascii_case("error")
            || self.level.eq_ignore_ascii_case("warn")
            || self.level.eq_ignore_ascii_case("warning")
    }
}

/// 连接状态。
#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    Connecting,
    Connected { version: String, proto: u32 },
    Failed { reason: String },
}

impl ConnState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    /// 给用户看的一句话。日志和提示条都用它。
    pub fn label(&self) -> String {
        match self {
            Self::Connecting => "正在连接 engine…".to_string(),
            Self::Connected { version, .. } => format!("已连接 engine {version}"),
            Self::Failed { reason } => format!("未连接到 engine（{reason}）"),
        }
    }
}

/// 界面的全部可变状态。
pub struct AppState {
    pub conn: ConnState,
    pub status: Option<StatusData>,
    pub sessions: Vec<SessionItem>,
    pub sessions_note: String,
    pub session_filter: String,
    pub session_kind_filter: SessionFilter,
    pub selected: Option<usize>,
    pub bubbles: Vec<Bubble>,
    pub chat_limit: u32,
    pub messages_target: String,
    pub messages_note: String,
    pub last_send_feedback: Option<SendFeedback>,
    pub logs: VecDeque<LogLine>,
    pub log_filter: LogFilter,
    pub log_query: String,
    pub log_auto_scroll: bool,
    /// 日志浮层是否展开；展开时新到日志直接在眼前滚动，不计入未读。
    pub log_panel_open: bool,
    /// 面板收起期间累计的未读错误数。与警告分开计，顶栏胶囊才能区分红点（错误）和琥珀点（仅警告）。
    pub log_unread_errors: usize,
    /// 面板收起期间累计的未读警告数。
    pub log_unread_warns: usize,
    pub input: String,
    pub pending: Vec<(u64, Cmd)>,
    pub(crate) pending_since: std::collections::HashMap<u64, std::time::Instant>,
    pub(crate) force_config_get_ids: std::collections::HashSet<u64>,
    pub(crate) force_profile_get_ids: std::collections::HashSet<u64>,
    pub next_id: u64,
    pub last_poll_at: std::time::Instant,
    pub last_sessions_at: std::time::Instant,
    pub config: ConfigState,
    /// 访问控制策略（独立 `access-policy.toml`，不随 bot-config 表单解析重建）。
    pub access_control: access_control::AccessControlState,
    pub picker: ContactPicker,
    pub backup_prompt: Option<BackupPrompt>,
    pub export_panel: ExportPanelState,
    pub bot_panel: BotInspectorState,
    pub catalog: CatalogState,
    pub browse: BrowseState,
    /// 纯离线模式锁定：不创建/连接网络句柄，不拉起或连接 engine，界面隐藏实时写控件。
    pub offline_mode: bool,
    pub runtime_data_root: String,
    pub needs_reload_after_send: bool,
    /// 发送报错条上「加入白名单」一键保存流程；None 表示当前没有正在执行的流程。
    pub allow_add: Option<AllowAddFlow>,
    /// 一键加白名单流程在状态机内部排出的下一步网络请求（由 GuiApp 发出）。
    pub allow_add_outgoing: Option<(u64, Cmd)>,
    /// 引擎/读取控制面板请求成功后需要自动发出的后续刷新请求（由 GuiApp 发出）。
    pub engine_follow_up: Vec<Cmd>,
    pub engine_panel: EnginePanelState,
    /// 从 sessions / search / config_get / read 收集到的 `wxid -> 显示名` 缓存。
    pub known_names: std::collections::HashMap<String, String>,
    /// 待审批草稿列表（来自 `bot_drafts` 响应）。
    pub drafts: Vec<DraftItem>,
    /// 是否至少成功拉到过一次草稿列表（区分「未加载」与「加载后确实为空」）。
    pub drafts_loaded: bool,
    pub drafts_loading: bool,
    pub drafts_error: Option<String>,
    /// `bot_drafts` 响应里报告的服务端 draft_mode 开关（用于空队列时给出配置提示）。
    pub drafts_draft_mode: bool,
    /// 草稿 id -> 编辑框文本缓冲；刷新列表时保留用户未提交的修改。
    pub draft_edits: std::collections::BTreeMap<u64, String>,
    /// 草稿 id -> 卡片内错误提示（空文本拦截、批准/拒绝失败原因）。
    pub draft_edit_errors: std::collections::BTreeMap<u64, String>,
    /// 正在批准/拒绝途中的草稿 id 集合，按草稿防连点。
    pub draft_busy_ids: std::collections::BTreeSet<u64>,
    pub show_drafts_window: bool,
    pub drafts_last_fetch: Option<std::time::Instant>,
    /// 批准/拒绝完成后置位，由 app 下一帧拉一次最新草稿队列。
    pub drafts_need_refresh: bool,
    /// 当前打开的实时消息媒体/详情预览弹窗（点击图片/视频/文件/链接/聊天记录等触发）。
    pub media_preview: Option<MediaPreviewState>,
    /// 实时撤回留档列表（路径 A），供聊天气泡内联还原与「撤回记录」弹窗共用。
    pub recalls: Vec<RecallItem>,
    /// 防撤回通道独立设置窗口状态（与常规 `config` 草稿完全分开）。
    pub recall_settings: RecallSettingsState,
    pub recalls_open: bool,
    pub recalls_only_current: bool,
    pub recalls_external_available: bool,
    pub recalls_note: String,
}

/// 实时消息预览弹窗状态。
pub struct MediaPreviewState {
    pub local_id: String,
    pub db: String,
    pub title: String,
    pub loading: bool,
    pub kind: String,
    pub text: String,
    pub quote_text: Option<String>,
    pub detail: std::collections::BTreeMap<String, String>,
    pub parse_error: Option<String>,
    pub media_status: String,
    pub media_error: Option<String>,
    pub mime: String,
    pub media_size: u64,
    pub local_path: Option<String>,
    /// 服务端返回的 `data:image/...;base64,...`；由 `app.rs` 在 UI 帧里解码成 `texture` 并清空。
    pub pending_data_url: Option<String>,
    pub texture: Option<eframe::egui::TextureHandle>,
    pub image_info: String,
}

impl MediaPreviewState {
    pub fn loading(local_id: String, db: String, title: String) -> Self {
        Self {
            local_id,
            db,
            title,
            loading: true,
            kind: String::new(),
            text: String::new(),
            quote_text: None,
            detail: std::collections::BTreeMap::new(),
            parse_error: None,
            media_status: String::new(),
            media_error: None,
            mime: String::new(),
            media_size: 0,
            local_path: None,
            pending_data_url: None,
            texture: None,
            image_info: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowAddStage {
    LoadingConfig,
    SavingConfig,
}

/// 「加入白名单并生效」状态机数据。
///
/// 只追加 `allow`、绝不写 `targets`（不扩大 bot 监控范围），并且从服务端原文改起：
/// 即使配置编辑器里有用户没保存的其他草稿，也不会被一起存盘或在读取时被覆盖。
pub struct AllowAddFlow {
    pub req_id: u64,
    pub wxid: String,
    pub display: String,
    pub stage: AllowAddStage,
    pub pending_text: String,
    pub editor_dirty_before: bool,
    pub started_at: std::time::Instant,
}

impl Default for AppState {
    fn default() -> Self {
        let catalog = CatalogState::default();
        let browse = BrowseState::new(catalog.vault_path.clone(), false);
        Self {
            conn: ConnState::Connecting,
            status: None,
            sessions: Vec::new(),
            sessions_note: String::new(),
            session_filter: String::new(),
            session_kind_filter: SessionFilter::All,
            selected: None,
            bubbles: Vec::new(),
            chat_limit: DEFAULT_CHAT_LIMIT,
            messages_target: String::new(),
            messages_note: "从左侧选择一个会话".to_string(),
            last_send_feedback: None,
            logs: VecDeque::new(),
            log_filter: LogFilter::Normal,
            log_query: String::new(),
            log_auto_scroll: true,
            log_panel_open: false,
            log_unread_errors: 0,
            log_unread_warns: 0,
            input: String::new(),
            pending: Vec::new(),
            pending_since: std::collections::HashMap::new(),
            force_config_get_ids: std::collections::HashSet::new(),
            force_profile_get_ids: std::collections::HashSet::new(),
            next_id: 1,
            last_poll_at: std::time::Instant::now(),
            last_sessions_at: std::time::Instant::now(),
            config: ConfigState::default(),
            access_control: access_control::AccessControlState::default(),
            picker: ContactPicker::default(),
            backup_prompt: None,
            export_panel: ExportPanelState::default(),
            bot_panel: BotInspectorState::default(),
            catalog,
            browse,
            offline_mode: false,
            runtime_data_root: wxlink_paths::resolve(None)
                .map(|(_, r)| r.display().to_string())
                .unwrap_or_default(),
            needs_reload_after_send: false,
            allow_add: None,
            allow_add_outgoing: None,
            engine_follow_up: Vec::new(),
            engine_panel: EnginePanelState::default(),
            known_names: std::collections::HashMap::new(),
            drafts: Vec::new(),
            drafts_loaded: false,
            drafts_loading: false,
            drafts_error: None,
            drafts_draft_mode: false,
            draft_edits: std::collections::BTreeMap::new(),
            draft_edit_errors: std::collections::BTreeMap::new(),
            draft_busy_ids: std::collections::BTreeSet::new(),
            show_drafts_window: false,
            drafts_last_fetch: None,
            drafts_need_refresh: false,
            media_preview: None,
            recalls: Vec::new(),
            recall_settings: RecallSettingsState::default(),
            recalls_open: false,
            recalls_only_current: false,
            recalls_external_available: false,
            recalls_note: String::new(),
        }
    }
}

/// 往 TOML 原文的 `allow` 里追加一个 wxid（不动 targets，保留注释与未知键）。
/// 服务端 `allow` 里已经有了则返回 `Ok(None)`（不必重复写盘、生成多余备份）。
pub(crate) fn allow_added_config_text(text: &str, wxid: &str) -> Result<Option<String>, String> {
    let mut form = crate::view::config::model::from_toml(text)?;
    if form.allow.iter().any(|x| x == wxid) {
        return Ok(None);
    }
    form.allow.push(wxid.to_string());
    crate::view::config::model::apply(&form, text).map(Some)
}

impl AppState {
    pub fn log(&mut self, level: &str, text: impl Into<String>) {
        let mut line = LogLine::new(level, text);
        if line.ts == 0 {
            line.ts = fmt::now_unix();
        }
        self.push_log_line(line);
    }

    /// 本地与 engine 推送两条写日志路径共用的入库口：统一限长与未读累计，避免两边行为分叉。
    fn push_log_line(&mut self, line: LogLine) {
        if !self.log_panel_open {
            // 不用 `LogLine::is_error()`：它把 warn 和 error 归为一类，顶栏胶囊无法区分严重级别。
            // 级别必须整词相等（不能用子串包含，否则 "nonerror" 会被误计成错误），零分配折叠 ASCII 大小写。
            let lvl = line.level.trim();
            if lvl.eq_ignore_ascii_case("error") || lvl.eq_ignore_ascii_case("err") {
                self.log_unread_errors = self.log_unread_errors.saturating_add(1);
            } else if lvl.eq_ignore_ascii_case("warn") || lvl.eq_ignore_ascii_case("warning") {
                self.log_unread_warns = self.log_unread_warns.saturating_add(1);
            }
        }
        self.logs.push_back(line);
        while self.logs.len() > MAX_LOG_LINES {
            self.logs.pop_front();
        }
    }

    /// 翻转日志浮层。打开时清零未读并关掉引擎控制面板，避免两个浮层叠在同一位置互相遮挡。
    pub fn toggle_log_panel(&mut self) {
        self.log_panel_open = !self.log_panel_open;
        if self.log_panel_open {
            self.log_unread_errors = 0;
            self.log_unread_warns = 0;
            self.engine_panel.open = false;
            self.engine_panel.confirm_inject = false;
        }
    }

    /// 关闭日志浮层并清零未读计数（点窗口 X、切到引擎面板等路径统一走这里，不留残留角标）。
    pub fn close_log_panel(&mut self) {
        self.log_panel_open = false;
        self.log_unread_errors = 0;
        self.log_unread_warns = 0;
    }

    pub fn begin_request(&mut self, cmd: Cmd) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.pending.push((id, cmd));
        self.pending_since.insert(id, std::time::Instant::now());
        id
    }

    pub fn take_pending(&mut self, id: u64) -> Option<Cmd> {
        self.pending_since.remove(&id);
        if let Some(pos) = self.pending.iter().position(|(pid, _)| *pid == id) {
            Some(self.pending.remove(pos).1)
        } else {
            None
        }
    }

    /// 断线、未发出或超时共用的忙碌标志复位；只清该命令对应的标志，绝不一锅端误清并发请求。
    fn clear_busy_for_cmd(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::ConfigGet => self.config.loading = false,
            Cmd::ConfigSave { .. } => {
                self.config.saving = false;
                if self.engine_panel.inject_cfg_saving {
                    self.engine_panel.inject_cfg_saving = false;
                    self.engine_panel.set_notice(
                        false,
                        "注入设置保存未完成（超时、断线或通道中断），请点击「加载配置」或核对运行状态后再试",
                    );
                }
            }
            Cmd::ConfigValidate { .. } => self.config.validating = false,
            Cmd::ProfileRecallGet => self.recall_settings.loading = false,
            Cmd::AccessPolicyGet => self.access_control.loading = false,
            Cmd::AccessPolicySet { .. } => self.access_control.saving = false,
            Cmd::ProfileRecallSave { .. } => self.recall_settings.saving = false,
            Cmd::ProfileRecallValidate { .. } => self.recall_settings.validating = false,
            Cmd::BotMood { .. } => self.bot_panel.mood_busy = false,
            Cmd::Search { .. } => self.picker.searching = false,
            Cmd::BotDrafts => self.drafts_loading = false,
            Cmd::Browse { query } => self.browse.clear_loading_for_tab(query.tab()),
            Cmd::BotApprove { draft_id, .. } | Cmd::BotReject { draft_id } => {
                self.draft_busy_ids.remove(draft_id);
            }
            Cmd::BotTest { .. } => self.bot_panel.test_busy = false,
            Cmd::RecallGuardRecords { external, .. } => {
                if *external {
                    self.recall_settings.external_loading = false;
                } else {
                    self.recall_settings.archive_loading = false;
                }
            }
            Cmd::BotModels { action, .. } => {
                if action == "balance" {
                    self.config.balance_query.busy = false;
                } else {
                    self.config.models_query.busy = false;
                }
            }
            Cmd::ReadMedia { db, local_id, .. } => {
                if let Some(p) = self.media_preview.as_mut() {
                    if p.local_id == *local_id && (p.db.is_empty() || p.db == *db) {
                        p.loading = false;
                    }
                }
            }
            Cmd::Backup { target, .. } => {
                if let Some(prompt) = self.backup_prompt.as_mut() {
                    if prompt.target == *target {
                        prompt.running = false;
                    }
                }
            }
            Cmd::ExportStart { .. } | Cmd::ExportCancel => self.export_panel.canceling = false,
            Cmd::EngineRefresh | Cmd::ReadModeSet { .. } | Cmd::Shutdown => {
                self.reset_engine_panel_busy_on_send_failure(cmd);
            }
            _ => {}
        }
    }

    /// engine 假死时回收超龄 `pending`：否则 `pending` 永驻会让界面一直 10Hz 重绘且按钮永久锁死。
    /// 单测直接塞 `pending` 而未走 `begin_request` 的 id 不在 `pending_since` 中，按约定跳过不误删。
    pub(crate) fn expire_stale_pending(&mut self, now: std::time::Instant) -> usize {
        const NORMAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
        const SLOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter_map(|(id, cmd)| {
                let started = self.pending_since.get(id)?;
                let timeout = match cmd {
                    Cmd::BotTest { .. }
                    | Cmd::BotModels { .. }
                    | Cmd::BotApprove { .. }
                    | Cmd::Backup { .. }
                    | Cmd::Browse { .. }
                    | Cmd::ExportStart { .. } => SLOW_TIMEOUT,
                    _ => NORMAL_TIMEOUT,
                };
                (now.saturating_duration_since(*started) >= timeout).then_some(*id)
            })
            .collect();
        if ids.is_empty() {
            return 0;
        }
        let mut expired: Vec<(u64, Cmd)> = Vec::with_capacity(ids.len());
        for id in ids {
            self.force_config_get_ids.remove(&id);
            self.force_profile_get_ids.remove(&id);
            if let Some(cmd) = self.take_pending(id) {
                expired.push((id, cmd));
            }
        }
        if expired.is_empty() {
            return 0;
        }
        for (id, cmd) in &expired {
            self.note_read_test_abandoned(*id, cmd, "超时未响应");
            self.clear_busy_for_cmd(cmd);
            match cmd {
                Cmd::AccessPolicyGet => {
                    self.access_control.status_msg = Some((
                        false,
                        "读取访问策略超时未响应，已解除等待状态，请点「重新加载」重试".into(),
                    ));
                }
                Cmd::AccessPolicySet { .. } => {
                    self.access_control.status_msg = Some((
                        false,
                        "保存访问策略超时未响应，已解除等待状态（文件可能已写入，请先点「重新加载」核对后再保存）".into(),
                    ));
                }
                _ => {}
            }
        }
        let ops: Vec<&str> = expired.iter().map(|(_, c)| c.op()).collect();
        // 一轮回收合并打一条 warn，且条目已从 pending 移除，后续帧不会重复刷屏。
        self.log(
            "warn",
            format!(
                "{} 个请求超时未响应（{}），已解除等待状态，请检查 engine 是否卡住后重试",
                expired.len(),
                ops.join("、")
            ),
        );
        expired.len()
    }

    /// 登记一次 `bot_drafts` 拉取。已在拉取中或纯离线模式返回 `None`，避免窗口每帧刷请求。
    pub fn begin_drafts_fetch(&mut self) -> Option<Cmd> {
        if self.offline_mode || self.drafts_loading {
            return None;
        }
        self.drafts_loading = true;
        self.drafts_last_fetch = Some(std::time::Instant::now());
        Some(Cmd::BotDrafts)
    }

    fn draft_action_blocked(&self, draft_id: u64) -> bool {
        self.offline_mode
            || self.draft_busy_ids.contains(&draft_id)
            || self
                .drafts
                .iter()
                .any(|d| d.id == draft_id && d.is_approving())
    }

    /// 提交「批准草稿」（可带改字文本）。同一草稿在响应回来前再次调用会被拦下。
    pub fn start_draft_approve(
        &mut self,
        draft_id: u64,
        edited_text: Option<String>,
    ) -> Option<Cmd> {
        if self.draft_action_blocked(draft_id) {
            return None;
        }
        let edited_text = edited_text
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.draft_busy_ids.insert(draft_id);
        self.draft_edit_errors.remove(&draft_id);
        Some(Cmd::BotApprove {
            draft_id,
            edited_text,
        })
    }

    /// 提交「拒绝草稿」（只删队列不发送）。与批准共用按 id 防连点，避免同一条并发审批+拒绝。
    pub fn start_draft_reject(&mut self, draft_id: u64) -> Option<Cmd> {
        if self.draft_action_blocked(draft_id) {
            return None;
        }
        self.draft_busy_ids.insert(draft_id);
        self.draft_edit_errors.remove(&draft_id);
        Some(Cmd::BotReject { draft_id })
    }

    /// 请求在本地就没能交给网络工作线程时，清掉预先置上的忙碌标志，防止按钮永久灰死。
    pub fn fail_unsent_request(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::BotDrafts => {
                self.drafts_error = Some("工作线程已停止，无法拉取待审批草稿".into());
            }
            Cmd::BotApprove { draft_id, .. } | Cmd::BotReject { draft_id } => {
                self.draft_edit_errors
                    .insert(*draft_id, "工作线程已停止，本次草稿操作未完成".into());
            }
            Cmd::ConfigGet => {
                self.config.server_error = Some("工作线程已停止，配置读取请求未发出".to_string());
            }
            Cmd::ConfigValidate { .. } => {
                self.config.server_error = Some("工作线程已停止，配置校验请求未发出".to_string());
            }
            Cmd::ConfigSave { .. } => {
                self.config.server_error =
                    Some("工作线程已停止，保存请求未发出（未写盘）".to_string());
            }
            Cmd::ProfileRecallGet => {
                self.recall_settings.server_error =
                    Some("工作线程已停止，配置请求未发出".to_string());
            }
            Cmd::ProfileRecallValidate { .. } => {
                self.recall_settings.server_error =
                    Some("工作线程已停止，校验请求未发出".to_string());
            }
            Cmd::ProfileRecallSave { .. } => {
                self.recall_settings.server_error =
                    Some("工作线程已停止，保存请求未发出（未写盘）".to_string());
            }
            Cmd::AccessPolicyGet => {
                self.access_control.status_msg =
                    Some((false, "工作线程已停止，访问策略读取请求未发出".into()));
            }
            Cmd::AccessPolicySet { .. } => {
                self.access_control.status_msg =
                    Some((false, "工作线程已停止，策略保存请求未发出（未写盘）".into()));
            }
            Cmd::Search { .. } => {
                self.picker.error = Some("搜索请求未能发出，请检查连接后重试".to_string());
            }
            Cmd::Browse { query } => {
                self.browse.apply_result(
                    query,
                    Err("实时数据查询未能交给网络线程，请检查后台服务连接后重试".into()),
                );
            }
            Cmd::BotModels { ref action, .. } => {
                if action == "balance" {
                    self.config.balance_query.text =
                        Some("请求未能交给工作线程，请检查连接后重试".into());
                } else {
                    self.config.models_query.error =
                        Some("工作线程已停止，拉取请求未发出".to_string());
                }
            }
            _ => {}
        }
        self.clear_busy_for_cmd(cmd);
    }

    fn apply_drafts_list(&mut self, d: BotDraftsData) {
        let old_replies: std::collections::HashMap<u64, &str> = self
            .drafts
            .iter()
            .map(|x| (x.id, x.reply.as_str()))
            .collect();
        let alive: std::collections::BTreeSet<u64> = d.drafts.iter().map(|x| x.id).collect();
        self.draft_edits.retain(|id, _| alive.contains(id));
        self.draft_edit_errors.retain(|id, _| alive.contains(id));
        self.draft_busy_ids.retain(|id| alive.contains(id));

        for draft in &d.drafts {
            // 保留规则：只要编辑框当前内容与「上一版服务端 reply」不同，就说明用户动过字，
            // 列表刷新绝不能把用户正在写的句子冲掉；用户没动过则跟随最新 reply。
            let baseline = old_replies
                .get(&draft.id)
                .copied()
                .unwrap_or(draft.reply.as_str());
            let user_editing = self
                .draft_edits
                .get(&draft.id)
                .is_some_and(|buf| buf != baseline);
            if !user_editing {
                self.draft_edits.insert(draft.id, draft.reply.clone());
            }
        }

        self.drafts_draft_mode = d.draft_mode;
        self.drafts = d.drafts;
        if let Some(st) = self.status.as_mut() {
            st.bot.drafts_pending = self.drafts.len();
        }
        self.drafts_loaded = true;
        self.drafts_loading = false;
        self.drafts_error = None;
        self.drafts_last_fetch = Some(std::time::Instant::now());
    }

    /// 响应信封 `ok:true` 但业务体 `data.ok:false` 时的统一错误文案提取。
    fn data_business_error(data: &Value) -> Option<String> {
        if data.get("ok").and_then(Value::as_bool) != Some(false) {
            return None;
        }
        let msg = data
            .get("error")
            .and_then(|e| e.get("message").and_then(Value::as_str))
            .or_else(|| data.get("message").and_then(Value::as_str))
            .or_else(|| data.get("error").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("engine 未给出原因");
        Some(msg.to_string())
    }

    /// 发送报错条「加入白名单并生效」入口：只加 allow、立即写盘生效，而不是塞进未保存的表单。
    pub fn begin_allow_add(&mut self, wxid: String, display: String) -> Option<(u64, Cmd)> {
        if self.offline_mode || !self.conn.is_connected() {
            self.log("warn", "未连接 engine，无法修改发送白名单");
            return None;
        }
        if let Some(flow) = &self.allow_add {
            if flow.started_at.elapsed() < std::time::Duration::from_secs(30) {
                self.log("info", "正在把会话加入发送白名单并保存，请稍候…");
                return None;
            }
            // 超过 30 秒未收到响应视为异常中断，允许用户重试而不是永久卡死按钮。
            self.allow_add = None;
        }
        let editor_dirty_before = self.config.dirty;
        let cmd = Cmd::ConfigAllowAddLoad;
        let req_id = self.begin_request(cmd.clone());
        self.allow_add = Some(AllowAddFlow {
            req_id,
            wxid,
            display: display.clone(),
            stage: AllowAddStage::LoadingConfig,
            pending_text: String::new(),
            editor_dirty_before,
            started_at: std::time::Instant::now(),
        });
        self.log(
            "info",
            format!("正在把「{display}」加入发送白名单（只加 allow，不改监控名单）并保存生效…"),
        );
        Some((req_id, cmd))
    }

    fn clear_not_allowed_feedback(&mut self, wxid: &str) {
        let should_clear = self
            .last_send_feedback
            .as_ref()
            .filter(|fb| fb.code == "not_allowed")
            .is_some_and(|fb| {
                fb.target == wxid
                    || fb.message.contains(wxid)
                    || self.current_session().is_some_and(|s| s.username == wxid)
            });
        if should_clear {
            self.last_send_feedback = None;
        }
    }

    fn handle_allow_add_response(
        &mut self,
        ok: bool,
        data: Option<Value>,
        error: Option<wxlink_ipc::ErrorInfo>,
    ) {
        let Some(flow) = self.allow_add.take() else {
            return;
        };
        if !ok {
            let msg = error
                .map(|e| format!("{}（{}）", e.message, e.code))
                .unwrap_or_else(|| "engine 未给出原因".into());
            self.log("error", format!("加入发送白名单失败：{msg}（未修改配置）"));
            return;
        }
        let data = data.unwrap_or(Value::Null);
        match flow.stage {
            AllowAddStage::LoadingConfig => {
                let parsed: ConfigData = match serde_json::from_value(data) {
                    Ok(d) => d,
                    Err(e) => {
                        self.log(
                            "error",
                            format!("加入发送白名单失败：读取配置响应异常（{e}），未修改配置"),
                        );
                        return;
                    }
                };
                if !parsed.valid {
                    let detail = if parsed.problems.is_empty() {
                        "现有配置校验未通过".to_string()
                    } else {
                        parsed.problems.join("；")
                    };
                    self.log(
                        "error",
                        format!("加入发送白名单失败：当前配置文件存在错误，请先在“配置”里修正（{detail}）"),
                    );
                    return;
                }
                match allow_added_config_text(&parsed.text, &flow.wxid) {
                    Ok(None) => {
                        self.clear_not_allowed_feedback(&flow.wxid);
                        self.log(
                            "info",
                            format!(
                                "已确认「{}」（{}）在服务端配置的发送白名单里，已清除旧报错提示；请重新点“发送”",
                                flow.display, flow.wxid
                            ),
                        );
                    }
                    Ok(Some(next_text)) => {
                        if !flow.editor_dirty_before {
                            if let Ok(form) = crate::view::config::model::from_toml(&next_text) {
                                self.config.form = form;
                            }
                            self.config.text = next_text.clone();
                            self.config.valid = true;
                            self.config.problems.clear();
                            // 还没收到引擎落盘确认前如实标记未保存，成功后才清掉星号。
                            self.config.dirty = true;
                        }
                        let next_cmd = Cmd::ConfigAllowAddSave {
                            text: next_text.clone(),
                        };
                        let next_id = self.begin_request(next_cmd.clone());
                        self.allow_add_outgoing = Some((next_id, next_cmd));
                        self.allow_add = Some(AllowAddFlow {
                            req_id: next_id,
                            stage: AllowAddStage::SavingConfig,
                            pending_text: next_text,
                            ..flow
                        });
                    }
                    Err(e) => {
                        self.log(
                            "error",
                            format!("加入发送白名单失败：无法生成新配置（{e}），未修改配置"),
                        );
                    }
                }
            }
            AllowAddStage::SavingConfig => {
                let parsed: ConfigData = match serde_json::from_value(data) {
                    Ok(d) => d,
                    Err(e) => {
                        self.log("error", format!("保存发送白名单失败：响应解析异常（{e}）"));
                        return;
                    }
                };
                if parsed.saved {
                    self.absorb_config_names(&parsed.names);
                    // 磁盘上的 allow 已是本次保存的文本（与编辑区此后是否又改了两可无关）。
                    if let Ok(f) = crate::view::config::model::from_toml(&flow.pending_text) {
                        self.config.saved_allow = Some(f.allow);
                    }
                    self.config.record_disk_mtime();
                    if !flow.editor_dirty_before {
                        self.config.rev = parsed
                            .rev
                            .clone()
                            .filter(|r| !r.trim().is_empty())
                            .or_else(|| self.config.rev.clone());
                        self.config.valid = true;
                        self.config.problems.clear();
                        self.config.server_error = None;
                        self.config.dirty = false;
                        self.config.last_validated_text = flow.pending_text.clone();
                    }
                    self.clear_not_allowed_feedback(&flow.wxid);
                    self.log(
                        "info",
                        format!(
                            "已把「{}」（{}）写入发送白名单 allow 并保存生效（未加入监控会话 targets）；现在可以重新点“发送”",
                            flow.display, flow.wxid
                        ),
                    );
                } else {
                    let detail = if parsed.problems.is_empty() {
                        "配置校验未通过".to_string()
                    } else {
                        parsed.problems.join("；")
                    };
                    if !flow.editor_dirty_before {
                        self.config.valid = false;
                        self.config.problems = parsed.problems.clone();
                    }
                    self.log(
                        "error",
                        format!("加入发送白名单未能保存生效：{detail}。请打开“配置”查看原因"),
                    );
                }
            }
        }
    }

    /// 吃掉一条来自工作线程的消息。返回 true 表示界面内容变了。
    pub fn apply(&mut self, event: NetEvent) -> bool {
        match event {
            NetEvent::Connected { version, proto } => {
                self.conn = ConnState::Connected {
                    version: version.clone(),
                    proto,
                };
                self.log("info", format!("{}（协议 v{proto}）", self.conn.label()));
                true
            }
            NetEvent::Disconnected { reason } => {
                self.conn = ConnState::Failed {
                    reason: reason.clone(),
                };
                self.log("warn", self.conn.label());
                let abandoned: Vec<(u64, Cmd)> = std::mem::take(&mut self.pending);
                let access_was_busy = self.access_control.loading
                    || self.access_control.saving
                    || abandoned.iter().any(|(_, c)| {
                        matches!(c, Cmd::AccessPolicyGet | Cmd::AccessPolicySet { .. })
                    });
                for (_, cmd) in &abandoned {
                    self.clear_busy_for_cmd(cmd);
                }
                self.pending_since.clear();
                self.force_config_get_ids.clear();
                self.force_profile_get_ids.clear();
                // 标志可能被单测或界面预先置位而不在 pending 里，断线时一并无条件清零防永久灰死。
                self.config.loading = false;
                self.config.saving = false;
                self.config.validating = false;
                self.recall_settings.loading = false;
                self.recall_settings.saving = false;
                self.recall_settings.validating = false;
                self.recall_settings.archive_loading = false;
                self.recall_settings.external_loading = false;
                self.access_control.loading = false;
                self.access_control.saving = false;
                if access_was_busy {
                    self.access_control.status_msg = Some((
                        false,
                        format!(
                            "连接已断开，访问策略操作未完成：{reason}（可稍后点「重新加载」重试）"
                        ),
                    ));
                }
                self.picker.searching = false;
                self.drafts_loading = false;
                self.draft_busy_ids.clear();
                self.bot_panel.test_busy = false;
                self.bot_panel.mood_busy = false;
                self.browse.clear_loading_all();
                self.reset_engine_panel_on_disconnect();
                if self.allow_add.take().is_some() {
                    self.log("warn", "连接断开，本次加入白名单未完成，请重连后再试");
                }
                self.allow_add_outgoing = None;
                true
            }
            NetEvent::Response {
                id,
                ok,
                data,
                error,
            } => {
                let force_config = self.force_config_get_ids.remove(&id);
                let force_profile = self.force_profile_get_ids.remove(&id);
                let Some(cmd) = self.take_pending(id) else {
                    return false;
                };
                if matches!(
                    cmd,
                    Cmd::ConfigAllowAddLoad | Cmd::ConfigAllowAddSave { .. }
                ) {
                    self.handle_allow_add_response(ok, data, error);
                    return true;
                }
                let force_reload = match cmd {
                    Cmd::ConfigGet => force_config,
                    Cmd::ProfileRecallGet => force_profile,
                    _ => false,
                };
                let was_test_req = self.note_read_test_response(
                    id,
                    &cmd,
                    ok,
                    data.as_ref().unwrap_or(&Value::Null),
                    error.as_ref(),
                );
                if !ok {
                    match cmd {
                        Cmd::Browse { ref query } => {
                            let msg = error
                                .as_ref()
                                .map(|e| format!("{}（{}）", e.message, e.code))
                                .unwrap_or_else(|| "查询失败：engine 未返回原因".into());
                            self.browse.apply_result(query, Err(msg));
                        }
                        Cmd::ReadMedia {
                            ref db,
                            ref local_id,
                            ..
                        } => {
                            if let Some(p) = self.media_preview.as_mut() {
                                if p.local_id == *local_id && (p.db.is_empty() || p.db == *db) {
                                    p.loading = false;
                                    p.media_error = Some(
                                        error
                                            .as_ref()
                                            .map(|e| e.message.clone())
                                            .unwrap_or_else(|| "读取消息内容失败".into()),
                                    );
                                }
                            }
                        }
                        Cmd::ConfigGet => {
                            self.config.loading = false;
                            if let Some(ref e) = error {
                                self.config.server_error = Some(e.message.clone());
                            }
                        }
                        Cmd::ConfigValidate { ref text } => {
                            self.config.validating = false;
                            if text == &self.config.text {
                                self.config.valid = false;
                                if let Some(ref e) = error {
                                    self.config.server_error = Some(e.message.clone());
                                }
                            }
                        }
                        Cmd::ProfileRecallGet => {
                            self.recall_settings.loading = false;
                            if let Some(ref e) = error {
                                self.recall_settings.server_error = Some(e.message.clone());
                            }
                        }
                        Cmd::AccessPolicyGet | Cmd::AccessPolicySet { .. } => {
                            let action = if matches!(cmd, Cmd::AccessPolicySet { .. }) {
                                "保存"
                            } else {
                                "读取"
                            };
                            let detail = error
                                .as_ref()
                                .map(|e| format!("{}（{}）", e.message, e.code))
                                .unwrap_or_else(|| "engine 未给出错误原因".to_string());
                            self.access_control
                                .apply_error(format!("访问策略{action}失败：{detail}"));
                        }
                        Cmd::ProfileRecallValidate { ref text } => {
                            self.recall_settings.validating = false;
                            if text == &self.recall_settings.text {
                                self.recall_settings.valid = false;
                                if let Some(ref e) = error {
                                    self.recall_settings.server_error = Some(e.message.clone());
                                }
                            }
                        }
                        Cmd::ProfileRecallSave { .. } => {
                            self.recall_settings.saving = false;
                            if let Some(ref e) = error {
                                if e.code == "conflict" {
                                    self.recall_settings.conflict =
                                        Some(config::CONFIG_CONFLICT_MESSAGE.to_string());
                                }
                                self.recall_settings.server_error = Some(e.message.clone());
                            }
                        }
                        Cmd::RecallGuardRecords { external, .. } => {
                            if external {
                                self.recall_settings.external_loading = false;
                                if error
                                    .as_ref()
                                    .is_some_and(|e| e.code == "external_not_configured")
                                {
                                    self.recall_settings.external_available = false;
                                    self.recall_settings.external_items.clear();
                                    self.recall_settings.records_note =
                                        "通道2 列表尚未注册（从未启动过通道2 时属正常）"
                                            .to_string();
                                    return true;
                                }
                            } else {
                                self.recall_settings.archive_loading = false;
                            }
                        }
                        Cmd::ConfigSave { .. } => {
                            self.config.saving = false;
                            let mut detail = "engine 未返回原因".to_string();
                            if let Some(ref e) = error {
                                if e.code == "conflict" {
                                    self.config.conflict =
                                        Some(config::CONFIG_CONFLICT_MESSAGE.to_string());
                                }
                                self.config.server_error = Some(e.message.clone());
                                detail = format!("{}（{}）", e.message, e.code);
                            }
                            self.finish_inject_cfg_save(false, &detail);
                        }
                        Cmd::Sessions { .. } | Cmd::Read { .. }
                            if !was_test_req && self.status_or_default().read.injects =>
                        {
                            if self.engine_panel.open {
                                let detail = error
                                    .as_ref()
                                    .map(|e| format!("{}（{}）", e.message, e.code))
                                    .unwrap_or_else(|| "engine 未给出原因".to_string());
                                self.engine_panel
                                    .set_notice(false, format!("注入模式下查询失败：{detail}"));
                            }
                        }
                        Cmd::Search { ref keyword, .. } => {
                            if keyword.trim() != self.picker.keyword.trim() {
                                // 过期关键词的失败也不写当前 error、不计未读错误、不清当前 searching。
                                return false;
                            }
                            self.picker.searching = false;
                            if let Some(ref e) = error {
                                self.picker.error = Some(e.message.clone());
                            }
                        }
                        Cmd::Send {
                            ref target,
                            ref text,
                            dry_run,
                        } => {
                            if !dry_run {
                                if let Some(pos) = self
                                    .bubbles
                                    .iter()
                                    .rposition(|b| b.pending_self && b.message.text == *text)
                                {
                                    self.bubbles.remove(pos);
                                }
                                if self.input.is_empty() && !text.is_empty() {
                                    self.input = text.clone();
                                }
                            }
                            let rate_limit_until = error.as_ref().and_then(|e| {
                                (e.code == "rate_limited")
                                    .then_some(e.retry_after_ms)
                                    .flatten()
                                    .filter(|&ms| ms > 0)
                                    .map(|ms| {
                                        std::time::Instant::now()
                                            + std::time::Duration::from_millis(ms)
                                    })
                            });
                            self.last_send_feedback = Some(SendFeedback {
                                target: target.clone(),
                                code: error
                                    .as_ref()
                                    .map(|e| e.code.clone())
                                    .unwrap_or_else(|| "internal".to_string()),
                                message: error
                                    .as_ref()
                                    .map(|e| e.message.clone())
                                    .unwrap_or_else(|| "发送失败，engine 未给出原因".to_string()),
                                rate_limit_until,
                            });
                        }
                        Cmd::Backup { ref target, .. } => {
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "导出失败".to_string());
                            if let Some(prompt) = self.backup_prompt.as_mut() {
                                if prompt.target == *target {
                                    prompt.running = false;
                                    prompt.last_result = Some(Err(msg));
                                }
                            }
                        }
                        Cmd::ExportStart { .. } => {
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "启动导出失败".to_string());
                            self.export_panel.canceling = false;
                            if let Some(prompt) = self.backup_prompt.as_mut() {
                                prompt.running = false;
                                prompt.last_result = Some(Err(msg.clone()));
                            }
                            self.log("error", format!("导出失败：{msg}"));
                        }
                        Cmd::ExportCancel | Cmd::ExportStatus => {}
                        Cmd::BotModels { ref action, .. } => {
                            if action == "balance" {
                                self.config.balance_query.busy = false;
                                let msg = error
                                    .as_ref()
                                    .map(|e| format!("查询失败：{}", e.message))
                                    .unwrap_or_else(|| "查询失败：engine 未返回原因".to_string());
                                self.config.balance_query.text = Some(msg);
                            } else {
                                self.config.models_query.busy = false;
                                self.config.models_query.error =
                                    Some(error.as_ref().map(|e| e.message.clone()).unwrap_or_else(
                                        || "拉取失败：engine 未返回原因".to_string(),
                                    ));
                            }
                        }
                        Cmd::BotTest { .. } => {
                            self.bot_panel.test_busy = false;
                            self.bot_panel.test_result_mode = None;
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "试算失败".to_string());
                            self.bot_panel.test_result = Some(Err(msg));
                        }
                        Cmd::BotDrafts => {
                            self.drafts_loading = false;
                            let msg = error
                                .as_ref()
                                .map(|e| format!("{}（{}）", e.message, e.code))
                                .unwrap_or_else(|| "engine 未给出原因".to_string());
                            self.drafts_error = Some(format!("拉取待审批草稿失败：{msg}"));
                        }
                        Cmd::BotApprove { draft_id, .. } => {
                            self.draft_busy_ids.remove(&draft_id);
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "engine 未给出原因".to_string());
                            self.draft_edit_errors
                                .insert(draft_id, format!("批准失败：{msg}"));
                            self.drafts_need_refresh = true;
                        }
                        Cmd::BotReject { draft_id } => {
                            self.draft_busy_ids.remove(&draft_id);
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "engine 未给出原因".to_string());
                            self.draft_edit_errors
                                .insert(draft_id, format!("拒绝失败：{msg}"));
                            self.drafts_need_refresh = true;
                        }
                        Cmd::BotMood { .. } => {
                            self.bot_panel.mood_busy = false;
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "读取/更新心情档案失败".to_string());
                            self.bot_panel.mood_data = Some(Err(msg));
                        }
                        ref c @ (Cmd::EngineRefresh | Cmd::ReadModeSet { .. } | Cmd::Shutdown) => {
                            let msg = error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_default();
                            let code = error.as_ref().map(|e| e.code.as_str()).unwrap_or("");
                            self.apply_engine_panel_err(c, code, &msg);
                        }
                        _ => {}
                    }
                    let text = match error {
                        Some(e) => format!("{} 失败：{}（{}）", cmd.op(), e.message, e.code),
                        None => format!("{} 失败：engine 没给原因", cmd.op()),
                    };
                    self.log("error", text);
                    return true;
                }
                self.apply_response(cmd, data.unwrap_or(Value::Null), force_reload)
            }
            NetEvent::Event { name, data } => self.apply_event(&name, data),
        }
    }

    fn apply_response(&mut self, cmd: Cmd, data: Value, force_reload: bool) -> bool {
        match cmd {
            Cmd::Status => match serde_json::from_value::<StatusData>(data) {
                Ok(s) => {
                    self.status = Some(s);
                    true
                }
                Err(e) => {
                    self.log("error", format!("状态数据解析失败：{e}"));
                    true
                }
            },
            Cmd::Sessions { .. } => match serde_json::from_value::<SessionsData>(data) {
                Ok(s) => {
                    self.sessions_note = sessions_note(&s);
                    let wanted = self
                        .selected
                        .and_then(|idx| self.sessions.get(idx))
                        .map(|s| s.username.clone());

                    for item in &s.sessions {
                        self.remember_name(&item.username, &item.display);
                    }
                    self.sessions = s.sessions;

                    if let Some(w) = wanted {
                        self.selected = self.sessions.iter().position(|s| s.username == w);
                    }
                    true
                }
                Err(e) => {
                    self.log("error", format!("会话列表解析失败：{e}"));
                    true
                }
            },
            Cmd::ReadMedia { db, local_id, .. } => {
                if let Some(p) = self.media_preview.as_mut() {
                    if p.local_id == local_id && (p.db.is_empty() || p.db == db) {
                        p.loading = false;
                        p.kind = data
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        p.text = data
                            .get("text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        p.quote_text = data
                            .get("quote_text")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        p.parse_error = data
                            .get("parse_error")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        p.media_status = data
                            .get("media_status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        p.media_error = data
                            .get("media_error")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        p.mime = data
                            .get("mime")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        p.media_size = data.get("media_size").and_then(|v| v.as_u64()).unwrap_or(0);
                        p.local_path = data
                            .get("local_path")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        p.pending_data_url = data
                            .get("data_url")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        if let Some(obj) = data.get("detail").and_then(|v| v.as_object()) {
                            p.detail = obj
                                .iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect();
                        }
                    }
                }
                true
            }
            Cmd::Recalls { .. } => {
                self.recalls_external_available = data
                    .get("external_available")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(arr) = data.get("items") {
                    if let Ok(mut items) = serde_json::from_value::<Vec<RecallItem>>(arr.clone()) {
                        for it in &mut items {
                            it.refresh_media_exists();
                        }
                        let count = items.len();
                        self.recalls = items;
                        self.recalls_note = if count == 0 {
                            "暂无已捕获的撤回记录（仅保留监控期间看到且随后被撤回的消息）"
                                .to_string()
                        } else {
                            format!("已捕获 {count} 条撤回记录")
                        };
                    }
                }
                true
            }
            Cmd::Read { target, .. } => {
                let still_current = self
                    .current_session()
                    .map(|s| s.username == target || s.table == target || s.title() == target)
                    .unwrap_or(false);
                if !still_current {
                    return false;
                }
                match serde_json::from_value::<ReadData>(data) {
                    Ok(r) => {
                        self.apply_read_response(target, r);
                        true
                    }
                    Err(e) => {
                        self.log("error", format!("消息解析失败：{e}"));
                        true
                    }
                }
            }
            Cmd::Send { text, dry_run, .. } => {
                let sent: SendData = serde_json::from_value(data).unwrap_or_default();
                self.last_send_feedback = None;
                if dry_run || sent.dry_run {
                    self.log(
                        "info",
                        format!("试发完成（dry-run，未实际发出）：「{text}」"),
                    );
                } else {
                    self.log("info", format!("已发送「{text}」seq={:?}", sent.seq));
                    self.needs_reload_after_send = true;
                }
                true
            }
            Cmd::BotSet { running, live } => {
                self.log(
                    "info",
                    format!(
                        "自动回复{}（{}）",
                        if running { "已启动" } else { "已停止" },
                        if live { "live" } else { "dry-run" }
                    ),
                );
                true
            }
            Cmd::BotMute { target, .. } => {
                if let Ok(d) = serde_json::from_value::<BotMuteData>(data) {
                    if let Some(st) = self.status.as_mut() {
                        st.bot.muted_targets = d.muted_targets;
                        st.bot.takeovers = d.takeovers;
                    }
                    self.log(
                        "info",
                        format!(
                            "会话「{target}」已{}",
                            if d.muted {
                                "静音暂停自动回复"
                            } else {
                                "恢复自动回复"
                            }
                        ),
                    );
                }
                true
            }
            Cmd::BotModels { ref action, .. } => {
                if action == "balance" {
                    self.config.balance_query.busy = false;
                    self.config.balance_query.text = Some(config::format_balance_response(&data));
                } else {
                    self.config.models_query.busy = false;
                    self.config.models_query.error = None;
                    self.config.models_query.models = data
                        .get("models")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                }
                true
            }
            Cmd::BotTest { mode, .. } => {
                self.bot_panel.test_busy = false;
                self.bot_panel.test_result_mode = mode.filter(|m| !m.trim().is_empty());
                match serde_json::from_value::<BotTestData>(data) {
                    Ok(d) => {
                        self.bot_panel.test_result = Some(Ok(d));
                    }
                    Err(e) => {
                        self.bot_panel.test_result = Some(Err(format!("试算结果解析失败：{e}")));
                    }
                }
                true
            }
            Cmd::BotDrafts => {
                match serde_json::from_value::<BotDraftsData>(data) {
                    Ok(d) => {
                        self.apply_drafts_list(d);
                    }
                    Err(e) => {
                        self.drafts_loading = false;
                        self.drafts_error = Some(format!("草稿列表解析失败：{e}"));
                        self.log("error", format!("草稿数据解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::BotApprove { draft_id, .. } => {
                self.draft_busy_ids.remove(&draft_id);
                if let Some(msg) = Self::data_business_error(&data) {
                    self.draft_edit_errors
                        .insert(draft_id, format!("批准失败：{msg}"));
                    self.drafts_need_refresh = true;
                    self.log("warn", format!("批准草稿 #{draft_id} 失败：{msg}"));
                } else {
                    self.drafts.retain(|d| d.id != draft_id);
                    self.draft_edits.remove(&draft_id);
                    self.draft_edit_errors.remove(&draft_id);
                    let sent_text = data.get("text").and_then(Value::as_str).unwrap_or("");
                    if sent_text.is_empty() {
                        self.log("info", format!("已批准草稿 #{draft_id} 并发送"));
                    } else {
                        self.log(
                            "info",
                            format!("已批准草稿 #{draft_id} 并发送：「{sent_text}」"),
                        );
                    }
                    if let Some(st) = self.status.as_mut() {
                        st.bot.drafts_pending = data
                            .get("remaining")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize)
                            .unwrap_or(self.drafts.len());
                    }
                    self.drafts_need_refresh = true;
                }
                true
            }
            Cmd::BotReject { draft_id } => {
                self.draft_busy_ids.remove(&draft_id);
                if let Some(msg) = Self::data_business_error(&data) {
                    self.draft_edit_errors
                        .insert(draft_id, format!("拒绝失败：{msg}"));
                    self.drafts_need_refresh = true;
                    self.log("warn", format!("拒绝草稿 #{draft_id} 失败：{msg}"));
                } else {
                    self.drafts.retain(|d| d.id != draft_id);
                    self.draft_edits.remove(&draft_id);
                    self.draft_edit_errors.remove(&draft_id);
                    self.log("info", format!("已拒绝草稿 #{draft_id}（未发送）"));
                    if let Some(st) = self.status.as_mut() {
                        st.bot.drafts_pending = data
                            .get("remaining")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize)
                            .unwrap_or(self.drafts.len());
                    }
                    self.drafts_need_refresh = true;
                }
                true
            }
            Cmd::BotMood { action, .. } => {
                self.bot_panel.mood_busy = false;
                match serde_json::from_value::<BotMoodData>(data) {
                    Ok(d) => {
                        self.bot_panel.nick_draft = d.nickname.clone();
                        self.bot_panel.mood_slider = d.mood.clamp(15, 100);
                        if action == "add_fact" {
                            self.bot_panel.fact_draft.clear();
                        }
                        self.bot_panel.mood_data = Some(Ok(d));
                    }
                    Err(e) => {
                        self.bot_panel.mood_data = Some(Err(format!("心情档案解析失败：{e}")));
                    }
                }
                true
            }
            Cmd::EngineRefresh => {
                self.apply_engine_refresh_ok(&data);
                true
            }
            Cmd::Shutdown => {
                self.apply_stop_engine_ok(&data);
                true
            }
            Cmd::ReadModeSet { mode, .. } => {
                self.apply_read_mode_set_ok(&mode, &data);
                true
            }
            Cmd::WatchSet { running, targets } => {
                self.log(
                    "info",
                    format!(
                        "消息监控{}（{} 个目标）",
                        if running { "已启动" } else { "已停止" },
                        targets.len()
                    ),
                );
                true
            }
            Cmd::Backup { target, .. } => {
                match serde_json::from_value::<BackupData>(data) {
                    Ok(b) => {
                        let kb = b.bytes.div_ceil(1024);
                        let summary = format!(
                            "已导出 {} 行（{} 个分片，{} KB，耗时 {:.1}s）→ {}",
                            b.rows, b.shards, kb, b.seconds, b.out_path
                        );
                        self.log("info", format!("导出会话「{target}」成功：{summary}"));
                        if let Some(prompt) = self.backup_prompt.as_mut() {
                            if prompt.target == target {
                                prompt.running = false;
                                prompt.last_result = Some(Ok(summary));
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("导出响应解析失败：{e}");
                        self.log("error", &msg);
                        if let Some(prompt) = self.backup_prompt.as_mut() {
                            if prompt.target == target {
                                prompt.running = false;
                                prompt.last_result = Some(Err(msg));
                            }
                        }
                    }
                }
                true
            }
            Cmd::ExportStart { .. } => {
                if let Ok(s) = serde_json::from_value::<ExportStartData>(data) {
                    if let Some(prompt) = self.backup_prompt.as_mut() {
                        prompt.running = s.running;
                        prompt.last_result = None;
                    }
                    self.export_panel.stage = "starting".into();
                    self.export_panel.progress_msg = format!("任务 #{} 已提交…", s.job_id);
                    self.export_panel.canceling = false;
                }
                true
            }
            Cmd::ExportStatus => {
                if let Ok(ev) = serde_json::from_value::<ExportEvent>(data) {
                    self.on_export_event(ev);
                }
                true
            }
            Cmd::ExportCancel => {
                if let Ok(c) = serde_json::from_value::<ExportCancelData>(data) {
                    self.export_panel.canceling = c.canceling;
                }
                true
            }
            Cmd::ConfigGet => {
                self.config.loading = false;
                match serde_json::from_value::<ConfigData>(data) {
                    Ok(d) => {
                        if !force_reload && self.config.dirty {
                            // 后台 mtime/重连预拉若晚于用户敲字返回，绝不能盖掉未保存草稿或更新 base_rev。
                            self.config.server_error =
                                Some("外部配置已更新，当前有未保存编辑，未自动覆盖（可点「重新加载」核对）".into());
                            return true;
                        }
                        self.absorb_config_names(&d.names);
                        self.config.absorb(&d);
                        self.log(
                            "info",
                            format!("配置已加载（{} 字符）", d.text.chars().count()),
                        );
                    }
                    Err(e) => {
                        self.config.loading = false;
                        self.config.server_error = Some(format!("配置响应解析失败：{e}"));
                        self.log("error", format!("配置数据解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::ConfigValidate { text } => {
                self.config.validating = false;
                // 若用户在校验请求飞出后又继续编辑，丢弃过期的校验结论，
                // 防止旧文本的 valid=true 错误标绿当前已改动的内容。
                if text != self.config.text {
                    return false;
                }
                if let Some(msg) = Self::data_business_error(&data) {
                    self.config.valid = false;
                    self.config.problems = data
                        .get("problems")
                        .and_then(Value::as_array)
                        .map_or_else(Vec::new, |arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_string)
                                .collect()
                        });
                    // problems 非空时界面已逐条展示 problems，避免同一句话在错误框里出现两遍。
                    if self.config.problems.is_empty() {
                        self.config.server_error = Some(msg);
                    } else {
                        self.config.server_error = None;
                    }
                    return true;
                }
                match serde_json::from_value::<ConfigData>(data) {
                    Ok(d) => {
                        self.config.valid = d.valid;
                        self.config.problems = d.problems.clone();
                        self.config.bot_valid = d.bot_valid;
                        self.config.bot_problems = d.bot_problems.clone();
                        self.config.server_error = None;
                        self.config.last_validated_text = text;
                        if d.valid {
                            self.absorb_config_names(&d.names);
                            self.config.form.targets = d.targets;
                            self.config.form.allow = d.allow;
                        }
                    }
                    Err(e) => {
                        self.config.valid = false;
                        self.config.server_error = Some(format!("校验响应解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::Browse { ref query } => {
                let res = BrowseData::from_engine_json(query, data)
                    .map_err(|e| format!("数据解析失败：{e}"));
                self.browse.apply_result(query, res)
            }
            Cmd::Search { keyword, .. } => {
                if keyword.trim() != self.picker.keyword.trim() {
                    // 乱序到达的旧关键词响应只忽略，不动 results/last_searched_keyword/searching。
                    return false;
                }
                self.picker.searching = false;
                if let Some(msg) = Self::data_business_error(&data) {
                    self.picker.error = Some(msg);
                    return true;
                }
                match serde_json::from_value::<SearchData>(data) {
                    Ok(d) => {
                        for c in &d.contacts {
                            self.remember_name(&c.wxid, c.title());
                        }
                        self.picker.last_searched_keyword = keyword.trim().to_string();
                        self.picker.results = d.contacts;
                        self.picker.error = None;
                        if self.picker.results.is_empty() && !keyword.trim().is_empty() {
                            self.log("info", format!("联系人搜索「{keyword}」没有匹配"));
                        }
                    }
                    Err(e) => {
                        self.picker.error = Some(format!("结果解析失败：{e}"));
                        self.log("error", format!("搜索数据解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::ConfigSave { text, .. } => {
                self.config.saving = false;
                let parsed: ConfigData = match serde_json::from_value(data) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        // 反序列化失败 ≠ 校验未通过（配置可能已写盘）：保留草稿/rev 并提示重新加载核对。
                        let msg = format!(
                            "保存响应解析失败（配置可能已写入，请点「重新加载」核对后再保存）：{e}"
                        );
                        self.config.server_error = Some(msg.clone());
                        self.finish_inject_cfg_save(false, &msg);
                        self.log("error", format!("配置保存响应解析失败：{e}"));
                        return true;
                    }
                };
                self.absorb_config_names(&parsed.names);
                self.config.bot_valid = parsed.bot_valid;
                self.config.bot_problems = parsed.bot_problems.clone();
                let still_same_text = text == self.config.text;
                let save_fail_detail = if parsed.conflict {
                    config::CONFIG_CONFLICT_MESSAGE.to_string()
                } else if !parsed.saved {
                    let detail: Vec<&str> = parsed
                        .problems
                        .iter()
                        .map(String::as_str)
                        .filter(|p| !p.trim().is_empty())
                        .collect();
                    if detail.is_empty() {
                        "engine 返回未保存（saved=false）".to_string()
                    } else {
                        detail.join("；")
                    }
                } else {
                    String::new()
                };
                if parsed.conflict {
                    // ★ 乐观并发冲突：磁盘已被其它窗口/程序改过，本次未写盘。
                    // 绝不能清 dirty、绝不能覆盖 text/form，也绝不把 rev 换成 current_rev ——
                    // 否则用户下一次点保存就会带着新 base_rev 静默覆盖掉别人的改动。
                    self.config.conflict = Some(config::CONFIG_CONFLICT_MESSAGE.to_string());
                    self.log(
                        "warn",
                        "保存配置触发并发冲突：磁盘配置已被外部修改，本次未覆盖；你的未保存改动已保留，请重新加载后再编辑",
                    );
                } else if parsed.saved {
                    self.config.rev = parsed.rev.clone().filter(|r| !r.trim().is_empty());
                    self.config.conflict = None;
                    // 只要这份 text 落盘成功，服务端磁盘上的 allow 就是它，与编辑区后续是否又编辑无关。
                    if let Ok(f) = crate::view::config::model::from_toml(&text) {
                        self.config.saved_allow = Some(f.allow);
                    }
                    self.config.record_disk_mtime();
                    if still_same_text {
                        self.config.valid = true;
                        self.config.problems.clear();
                        self.config.server_error = None;
                        self.config.dirty = false;
                        self.config.last_validated_text = text;
                    } else {
                        self.config.valid = false;
                        self.log("warn", "已保存上一版配置，但当前编辑区有新改动仍未保存");
                    }
                    if parsed.changes.is_empty() {
                        self.log("info", "配置已保存（engine 未报告差异，可能内容相同）");
                    } else {
                        self.log(
                            "info",
                            format!(
                                "配置已保存，热重载 {} 项：{}",
                                parsed.changes.len(),
                                parsed.changes.join("；")
                            ),
                        );
                    }
                } else {
                    if still_same_text {
                        self.config.valid = parsed.valid;
                        self.config.problems = parsed.problems;
                        self.config.server_error = None;
                    } else {
                        let detail: Vec<&str> = parsed
                            .problems
                            .iter()
                            .map(String::as_str)
                            .filter(|p| !p.trim().is_empty())
                            .collect();
                        if !detail.is_empty() {
                            let msg = format!("配置存在校验问题，未保存：{}", detail.join("；"));
                            self.config.server_error = Some(msg);
                        }
                    }
                    self.log("warn", "配置存在校验问题，未保存");
                }
                self.finish_inject_cfg_save(save_fail_detail.is_empty(), &save_fail_detail);
                true
            }
            Cmd::ProfileRecallGet => {
                self.recall_settings.loading = false;
                match serde_json::from_value::<ProfileRecallData>(data) {
                    Ok(d) => {
                        if !force_reload && self.recall_settings.dirty {
                            self.recall_settings.server_error = Some(
                                "外部 profile 已更新，当前有未保存编辑，未自动覆盖（可点「重新加载」核对）"
                                    .into(),
                            );
                            return true;
                        }
                        self.recall_settings.absorb_profile(&d);
                        self.log(
                            "info",
                            format!("防撤回窗口已加载 profile [recall]（{}）", d.version),
                        );
                    }
                    Err(e) => {
                        self.recall_settings.server_error =
                            Some(format!("profile_recall_get 响应解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::ProfileRecallValidate { text } => {
                self.recall_settings.validating = false;
                if text != self.recall_settings.text {
                    return false;
                }
                if let Some(msg) = Self::data_business_error(&data) {
                    self.recall_settings.valid = false;
                    self.recall_settings.problems = data
                        .get("problems")
                        .and_then(Value::as_array)
                        .map_or_else(Vec::new, |arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_string)
                                .collect()
                        });
                    if self.recall_settings.problems.is_empty() {
                        self.recall_settings.server_error = Some(msg);
                    } else {
                        self.recall_settings.server_error = None;
                    }
                    return true;
                }
                match serde_json::from_value::<ProfileRecallData>(data) {
                    Ok(d) => {
                        self.recall_settings.valid = d.valid;
                        self.recall_settings.problems = d.problems.clone();
                        self.recall_settings.server_error = None;
                        self.recall_settings.last_validated_text = text;
                        if let Some(obj) = d.guard_status.as_object() {
                            if !obj.is_empty() {
                                self.recall_settings.guard_status = d.guard_status.clone();
                            }
                        }
                        if let Some(obj) = d.ui_enhance_status.as_object() {
                            if !obj.is_empty() {
                                self.recall_settings.enhance_status = d.ui_enhance_status.clone();
                            }
                        }
                    }
                    Err(e) => {
                        self.recall_settings.valid = false;
                        self.recall_settings.server_error =
                            Some(format!("profile 校验响应解析失败：{e}"));
                    }
                }
                true
            }
            Cmd::ProfileRecallSave { text, .. } => {
                self.recall_settings.saving = false;
                let parsed: ProfileRecallData = match serde_json::from_value(data) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        self.recall_settings.server_error = Some(format!(
                            "保存响应解析失败（profile 可能已写入，请点「重新加载」核对后再保存）：{e}"
                        ));
                        self.log("error", format!("profile 保存响应解析失败：{e}"));
                        return true;
                    }
                };
                let still_same_text = text == self.recall_settings.text;
                if parsed.conflict {
                    self.recall_settings.conflict =
                        Some(config::CONFIG_CONFLICT_MESSAGE.to_string());
                    self.log(
                        "warn",
                        "防撤回 profile 保存触发并发冲突：profile 文件已被外部修改，本次未覆盖；未保存改动已保留",
                    );
                } else if parsed.saved {
                    self.recall_settings.rev = parsed.rev.clone().filter(|r| !r.trim().is_empty());
                    self.recall_settings.conflict = None;
                    self.recall_settings.need_status_refresh = true;
                    if still_same_text {
                        self.recall_settings.valid = true;
                        self.recall_settings.problems.clear();
                        self.recall_settings.server_error = None;
                        self.recall_settings.dirty = false;
                        self.recall_settings.last_validated_text = text;
                    } else {
                        self.recall_settings.valid = false;
                        self.log(
                            "warn",
                            "已保存上一版 profile 配置，但当前编辑区有新改动仍未保存",
                        );
                    }
                    self.log("info", "profile [recall] 通道2 配置已保存并触发热重配");
                } else {
                    if still_same_text {
                        self.recall_settings.valid = parsed.valid;
                        self.recall_settings.problems = parsed.problems;
                        self.recall_settings.server_error = None;
                    } else {
                        let detail: Vec<&str> = parsed
                            .problems
                            .iter()
                            .map(String::as_str)
                            .filter(|p| !p.trim().is_empty())
                            .collect();
                        if !detail.is_empty() {
                            let msg =
                                format!("profile 存在校验问题，未保存：{}", detail.join("；"));
                            self.recall_settings.server_error = Some(msg);
                        }
                    }
                    self.log("warn", "profile [recall] 存在校验问题，未保存");
                }
                true
            }
            Cmd::RecallGuardRecords { external, .. } => {
                if let Some(g) = data.get("recall_guard") {
                    self.recall_settings.guard_status = g.clone();
                }
                if let Some(e) = data.get("ui_enhance") {
                    self.recall_settings.enhance_status = e.clone();
                }
                if let Some(items_val) = data.get("items") {
                    if let Ok(mut items) =
                        serde_json::from_value::<Vec<RecallItem>>(items_val.clone())
                    {
                        for it in &mut items {
                            it.refresh_media_exists();
                        }
                        if external {
                            self.recall_settings.external_loading = false;
                            self.recall_settings.external_items = items;
                            self.recall_settings.external_available = true;
                        } else {
                            self.recall_settings.archive_loading = false;
                            self.recall_settings.archive_items = items;
                        }
                    } else {
                        if external {
                            self.recall_settings.external_loading = false;
                        } else {
                            self.recall_settings.archive_loading = false;
                        }
                        self.log("warn", "防撤回留档记录解析失败");
                    }
                } else {
                    self.recall_settings.archive_loading = false;
                    self.recall_settings.external_loading = false;
                }
                let a = self.recall_settings.archive_items.len();
                let e = self.recall_settings.external_items.len();
                self.recall_settings.records_note =
                    format!("通道1 留档 {a} 条 · 通道2 记录 {e} 条");
                true
            }
            Cmd::AccessPolicyGet => {
                if let Some(msg) = Self::data_business_error(&data) {
                    self.access_control
                        .apply_error(format!("读取访问策略失败：{msg}"));
                } else {
                    self.access_control.apply_get_data(&data);
                }
                true
            }
            Cmd::AccessPolicySet { .. } => {
                if let Some(msg) = Self::data_business_error(&data) {
                    self.access_control
                        .apply_error(format!("保存访问策略失败：{msg}"));
                } else {
                    self.access_control.apply_save_data(&data);
                    match self.access_control.status_msg.clone() {
                        Some((true, msg)) => self.log("info", msg),
                        Some((false, msg)) => self.log("warn", msg),
                        None => {}
                    }
                }
                true
            }
            // 一键加白名单响应在进入此函数前已被 allow_add 状态机拦截处理；这里只是穷尽兜底。
            Cmd::ConfigAllowAddLoad | Cmd::ConfigAllowAddSave { .. } => true,
        }
    }

    fn apply_event(&mut self, name: &str, data: Value) -> bool {
        match name {
            "log" => {
                match serde_json::from_value::<LogEvent>(data) {
                    Ok(l) => {
                        // 保留 engine 侧原始时间戳 `l.ts`，不要用本机收到事件的时间覆盖，否则跨进程日志顺序会乱。
                        self.push_log_line(LogLine {
                            level: l.level,
                            ts: l.ts,
                            text: l.text,
                        });
                    }
                    Err(e) => self.log("warn", format!("无法解析日志事件：{e}")),
                }
                true
            }
            "message" => match serde_json::from_value::<MessageEvent>(data) {
                // 返回值表示「当前会话气泡列表确实变化」：只有它才让 app 滚到底部，
                // 其他会话消息/重复事件即使只更新了昵称或留档缓存也不拽动用户滚动位置。
                Ok(ev) => self.on_message_event(ev),
                Err(e) => {
                    self.log("warn", format!("无法解析消息事件：{e}"));
                    false
                }
            },
            "decision" => {
                match serde_json::from_value::<DecisionEvent>(data) {
                    Ok(dec) => self.on_decision_event(dec),
                    Err(e) => self.log("warn", format!("无法解析决策事件：{e}")),
                }
                true
            }
            "status" => {
                match serde_json::from_value::<StatusData>(data) {
                    Ok(s) => self.status = Some(s),
                    Err(e) => self.log("warn", format!("无法解析状态事件：{e}")),
                }
                true
            }
            "export" => {
                match serde_json::from_value::<ExportEvent>(data) {
                    Ok(ev) => self.on_export_event(ev),
                    Err(e) => self.log("warn", format!("无法解析导出事件：{e}")),
                }
                true
            }
            other => {
                self.log("warn", format!("收到未知事件「{other}」"));
                false
            }
        }
    }

    pub(super) fn remember_name(&mut self, wxid: &str, name: &str) {
        let wxid = wxid.trim();
        let name = name.trim();
        if wxid.is_empty() || name.is_empty() || name == wxid || crate::dto::looks_like_wxid(name) {
            return;
        }
        self.known_names.insert(wxid.to_string(), name.to_string());
    }

    pub(super) fn absorb_config_names(
        &mut self,
        names: &std::collections::HashMap<String, String>,
    ) {
        for (k, v) in names {
            self.remember_name(k, v);
        }
    }

    /// 查找某个 wxid / 会话 id 对应的可读显示名（依次查活跃会话列表与已知昵称缓存）。
    pub fn resolve_display_name<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        let key = id.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(name) = self
            .sessions
            .iter()
            .find(|s| s.username == key)
            .map(|s| s.title())
            .filter(|n| !n.is_empty() && *n != key)
        {
            return Some(name);
        }
        self.known_names
            .get(key)
            .map(|s| s.as_str())
            .filter(|n| !n.is_empty() && *n != key)
    }

    /// 顶栏要显示的微信状态。没拿到 status 时返回静态默认引用，避免每帧整树克隆。
    pub fn status_or_default(&self) -> &StatusData {
        static DEFAULT_STATUS: std::sync::OnceLock<StatusData> = std::sync::OnceLock::new();
        self.status
            .as_ref()
            .unwrap_or_else(|| DEFAULT_STATUS.get_or_init(StatusData::default))
    }

    /// 有没有正在飞、需要短暂锁定界面按钮防重复提交的写微信请求。
    ///
    /// # 为什么保留 `has_pending_injecting` 这个名字
    ///
    /// `view/chat.rs` 的发送/重读按钮与 `view/sessions.rs` 的刷新按钮都在调用它，
    /// 公开方法名与签名保持不变以免破坏视图层；内部判据改走 `Cmd::locks_ui()`，
    /// 不再用 `Cmd::injects()` / `Op::injects()`（只读快照与慢查询、LLM 试算、启停急停都不锁）。
    pub fn has_pending_injecting(&self) -> bool {
        self.pending.iter().any(|(_, c)| c.locks_ui())
    }

    /// 某条会话是否在当前运行监控目标里（优先对比实时 watch.targets，并参考配置表单 targets）。
    pub fn is_session_watched(&self, s: &SessionItem) -> bool {
        let in_list = |list: &[String]| {
            list.iter()
                .any(|t| t == &s.username || (!s.table.is_empty() && t == &s.table))
        };
        if let Some(st) = &self.status {
            if st.watch.running && in_list(&st.watch.targets) {
                return true;
            }
        }
        in_list(&self.config.form.targets)
    }

    /// 某条会话是否在**已保存到服务端配置的**发送白名单里（按引擎实际读的配置判断，不看未保存草稿）。
    pub fn is_session_allowed(&self, s: &SessionItem) -> Option<bool> {
        let saved = self.config.saved_allow.as_ref()?;
        Some(Self::allow_list_contains(saved, s))
    }

    /// 编辑区表单草稿里是否已写入该会话（可能尚未保存到配置文件）。
    pub fn is_session_allowed_in_form(&self, s: &SessionItem) -> bool {
        Self::allow_list_contains(&self.config.form.allow, s)
    }

    fn allow_list_contains(list: &[String], s: &SessionItem) -> bool {
        list.iter()
            .any(|a| a == "*" || a == &s.username || (!s.table.is_empty() && a == &s.table))
    }

    /// 如果处于发送限流冷却期内，返回剩余秒数（向上取整，至少 1 秒）。
    pub fn rate_limit_remaining_secs(&self, now: std::time::Instant) -> Option<u64> {
        let until = self.last_send_feedback.as_ref()?.rate_limit_until?;
        if until <= now {
            None
        } else {
            let ms = until.duration_since(now).as_millis();
            Some(ms.div_ceil(1000) as u64)
        }
    }

    /// 按当前搜索词与筛选模式返回匹配的会话下标列表（零 SessionItem 克隆）。
    pub fn filtered_session_indices(&self) -> Vec<usize> {
        let q = self.session_filter.trim();
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| match self.session_kind_filter {
                SessionFilter::All => true,
                SessionFilter::Watched => self.is_session_watched(s),
                SessionFilter::Groups => s.is_group,
            })
            .filter(|(_, s)| {
                contains_ascii_ci(s.title(), q)
                    || contains_ascii_ci(&s.username, q)
                    || contains_ascii_ci(&s.table, q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 按当前日志过滤条件收集可见日志下标。
    pub fn filtered_log_indices(&self) -> Vec<usize> {
        let q = self.log_query.trim();
        self.logs
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let lvl_ok = match self.log_filter {
                    LogFilter::Normal => !line.level.eq_ignore_ascii_case("debug"),
                    LogFilter::WarnError => line.is_error(),
                    LogFilter::All => true,
                };
                if !lvl_ok {
                    return false;
                }
                contains_ascii_ci(&line.text, q) || contains_ascii_ci(&line.level, q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 处理 engine 推送或查询到的 `export` 任务进度/完成状态。
    pub fn on_export_event(&mut self, ev: ExportEvent) {
        self.export_panel.stage = ev.stage.clone();
        self.export_panel.rows_done = ev.rows_done;
        self.export_panel.rows_total = ev.rows_total;
        self.export_panel.target_index = ev.target_index;
        self.export_panel.target_total = ev.target_total;
        self.export_panel.progress_msg = ev.message.clone();
        self.export_panel.canceling = ev.running && ev.canceled;

        if let Some(prompt) = self.backup_prompt.as_mut() {
            prompt.running = ev.running;
            if !ev.running {
                if let Some(err) = &ev.last_error {
                    prompt.last_result = Some(Err(err.clone()));
                    self.log("error", format!("导出失败：{err}"));
                } else if ev.canceled {
                    prompt.last_result = Some(Err("导出已取消".to_string()));
                    self.log("warn", "后台导出任务已取消");
                } else if let Some(rep) = &ev.last_report {
                    let media_ok: usize = rep.targets.iter().map(|t| t.media_ok).sum();
                    let media_v2: usize = rep.targets.iter().map(|t| t.media_v2_missing).sum();
                    let first_out = rep
                        .targets
                        .first()
                        .map(|t| t.out_path.clone())
                        .unwrap_or_else(|| prompt.out_path.clone());
                    self.export_panel.last_out_path = first_out.clone();
                    self.export_panel.media_summary = if media_ok > 0 || media_v2 > 0 {
                        format!("媒体成功 {media_ok}，V2缺密钥 {media_v2}")
                    } else {
                        String::new()
                    };
                    let summary = format!(
                        "已导出 {} 个会话共 {} 条（耗时 {:.1}s）→ {}",
                        rep.targets.len(),
                        rep.total_rows,
                        rep.seconds,
                        first_out
                    );
                    prompt.last_result = Some(Ok(summary.clone()));
                    self.log("info", summary);
                } else if !ev.message.is_empty() {
                    prompt.last_result = Some(Ok(ev.message.clone()));
                }
            }
        }
    }
}

/// 与 `hay.to_ascii_lowercase().contains(&needle.to_ascii_lowercase())` 严格等价的零分配版本。
///
/// `to_ascii_lowercase` 只改 ASCII 字节（多字节 UTF-8 字节均 ≥0x80 不受影响），
/// 而 `eq_ignore_ascii_case` 同样只折叠 ASCII 字母，因此窗口按字节滑动也不会跨进汉字内部误判。
fn contains_ascii_ci(hay: &str, needle: &str) -> bool {
    if needle.is_empty() || hay.contains(needle) {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    hay.as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn sessions_note(s: &SessionsData) -> String {
    let mut parts = Vec::new();
    parts.push(format!("{} 个会话", s.sessions.len()));
    if let Some(cost) = s.cost_ms {
        if !s.cached {
            parts.push(format!(
                "本次扫描 {} 张表，耗时 {}",
                s.tables_scanned,
                fmt::format_duration_ms(cost)
            ));
        }
    }
    if s.cached {
        if let Some(age) = s.age_secs {
            parts.push(format!("数据来自 {age} 秒前"));
        }
    }
    parts.join(" · ")
}
