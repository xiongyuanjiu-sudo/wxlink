//! 与 engine 的命名管道连接 + 工作线程模型。
//!
//! # 线程模型
//!
//! ```text
//! UI 线程 --(cmd channel)--> 工作线程 --(写)--> 管道 --> engine
//!                              ^                       |
//!                              |                       v
//!                          读线程 <-----(阻塞 recv)-----+
//!                              |
//!                              +--(event channel)--> UI 线程（try_recv）
//! ```
//!
//! # 为什么必须有独立的读线程
//!
//! 管道上没有「顺便看一眼有没有新数据」这种操作：recv 是阻塞的。
//! 如果只在 UI 发请求时顺便读，那么 engine 主动推的事件（新消息、
//! 自动回复决策）要等到用户下一次点击才会显示出来 —— 而这两类事件
//! 恰恰是用户盯着屏幕等的东西。所以读必须独立成线程常驻阻塞。
//!
//! 写和读不能共用一个 Connection（recv/send 都要 &mut self），
//! 用 wxlink_ipc::pipe::Connection::try_clone 复制句柄后，
//! 一个线程只读、一个线程只写。
//!
//! # 为什么 UI 用 try_recv
//!
//! UI 线程一帧只有十几毫秒预算，任何阻塞都表现为窗口卡死。
//! try_recv 取不到就当这帧没新数据，下一帧再看。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Map, Value};
use wxlink_ipc::proto::{ErrorInfo, Request, ServerMsg, EVENT_ID, PROTO_VERSION};

/// UI 能发起的操作。
///
/// # 为什么做成枚举而不是让 UI 拼 JSON
///
/// 参数名写错（target / targets、limit / max）只有运行到 engine 才报错，
/// 而且报的是「bad_params」这种看不出哪里错的话。用枚举的话，
/// 参数形状在编译期就固定，写测试也能直接断言序列化结果对不对。
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// 整体状态。不注入，可以高频调。
    Status,
    /// 实时扩展库只读查询（通讯录/好友、朋友圈、收藏、群成员），参数来自类型化 BrowseQuery。
    Browse {
        query: crate::state::BrowseQuery,
    },
    Sessions {
        limit: u32,
        refresh: bool,
    },
    Read {
        target: String,
        limit: u32,
    },
    /// 按需读取单条消息的完整详情与本地媒体预览/路径（图片解密、文件/视频定位）。
    ReadMedia {
        target: String,
        db: String,
        local_id: String,
        limit: u32,
    },
    /// 查询实时撤回留档记录（`mode` 默认 `"archive"` 走路径 A；`"external"` 预留给路径 B）。
    Recalls {
        session: Option<String>,
        limit: u32,
        mode: Option<String>,
    },
    Send {
        target: String,
        text: String,
        dry_run: bool,
    },
    BotSet {
        running: bool,
        live: bool,
    },
    /// 按会话静音/恢复自动回复或清除人工接管暂停。
    BotMute {
        target: String,
        muted: Option<bool>,
        clear_takeover: bool,
    },
    /// 沙盒试算自动回复。
    BotTest {
        target: String,
        text: String,
        sender: Option<String>,
        is_group: Option<bool>,
        /// 试算模式：`"context_only"`（只组装上下文不调模型）或 `"reply"`（调模型计配额）。
        mode: Option<String>,
        /// 是否在「调模型试回」时附带本地最近图片像素测多模态（仅 true 时下发键）。
        include_images: bool,
    },
    /// 拉取模型目录（`/models`）或查询账户余额（`/user/balance`），不注入微信。
    BotModels {
        /// `"list_models"` 或 `"balance"`。
        action: String,
        base_url: Option<String>,
        api_key: Option<String>,
    },
    /// 拉取待审批草稿队列。
    BotDrafts,
    /// 批准一条草稿并真正发到微信（可选 `edited_text` 改字后发送）。
    BotApprove {
        draft_id: u64,
        edited_text: Option<String>,
    },
    /// 拒绝一条草稿（只从本地队列删除，不注入微信）。
    BotReject {
        draft_id: u64,
    },
    /// 查看/编辑/重置好友心情与记忆。
    BotMood {
        action: String,
        target: String,
        nickname: Option<String>,
        mood: Option<i32>,
        fact: Option<String>,
        index: Option<usize>,
    },
    /// 启动/停止或更新消息监控目标（不注入，直接管理 engine 监视线程）。
    WatchSet {
        running: bool,
        targets: Vec<String>,
    },
    /// 导出指定会话为明文 SQLite 数据库。
    Backup {
        target: String,
        out_path: String,
    },
    /// 启动后台批量/多格式导出任务（非阻塞，通过 export 事件推进度）。
    ExportStart {
        targets: Vec<String>,
        out_path: String,
        format: String,
        include_media: bool,
        incremental: bool,
        overwrite: bool,
        after_time: Option<String>,
        before_time: Option<String>,
        img_key: Option<String>,
        from_db: Option<String>,
    },
    /// 查询后台导出任务状态。
    ExportStatus,
    /// 取消当前后台导出任务。
    ExportCancel,

    // ── 配置编辑 ──
    //
    // 三个配置操作都不往微信写消息（只碰磁盘 + 内存），所以 locks_ui() 对它们返回 false。
    // 这一点必须对：GUI 用 locks_ui() 决定「要不要在等的时候临时禁用发送等按钮」，
    // 把一个纯文件操作当成写发送会让界面莫名其妙地僵住一下。
    /// 读配置原文 + 校验结果。
    ConfigGet,
    /// 只校验不保存（边打字边校验）。
    ConfigValidate {
        text: String,
    },
    /// 校验并写盘 + 热重载。
    ConfigSave {
        text: String,
        /// 乐观并发基准版本串（上次 `config_get` 读到的 `rev`），防覆盖外部改动。
        base_rev: Option<String>,
    },
    /// 一键加入发送白名单第 1 步：读服务端原文（GUI 内部标识，不触碰配置编辑区草稿）。
    /// 线上报文与 `ConfigGet` 完全相同。
    ConfigAllowAddLoad,
    /// 一键加入发送白名单第 2 步：保存只追加 allow 后的原文并热重载（GUI 内部标识）。
    /// 线上报文与 `ConfigSave` 完全相同。
    ConfigAllowAddSave {
        text: String,
    },

    /// 搜联系人/群，给配置编辑器选人用。
    ///
    /// # 为什么要加这个
    ///
    /// 配置里的 targets / allow 填的是 **wxid**，而用户界面上看到的一直是
    /// 昵称/备注。让人手打 `wxid_demopeer` 是不可能的 ——
    /// 这个功能就是为了让用户「按名字挑人」，而不是「背 id」。
    Search {
        keyword: String,
        limit: u32,
    },
    // ── 微信本体增强（防撤回 + 增强绘制）面板内部标识（线上 op 为 profile_recall_get / profile_recall_set / recalls）──
    // 与 ConfigGet/ConfigValidate/ConfigSave 分开，防止常规配置与防撤回窗口互相覆盖草稿/表单。
    ProfileRecallGet,
    ProfileRecallValidate {
        text: String,
    },
    ProfileRecallSave {
        text: String,
        base_rev: Option<String>,
    },
    /// 读取独立访问控制策略与近期审计（对应 `access_policy_get`，不碰 bot-config 草稿）。
    AccessPolicyGet,
    /// 校验或保存访问控制策略（对应 `access_policy_set`，`save=false` 只校验不写盘）。
    AccessPolicySet {
        text: String,
        base_rev: Option<String>,
        save: bool,
    },
    /// 拉取防撤回留档（`external=false` 通道1 archive，`external=true` 通道2 external）。
    RecallGuardRecords {
        external: bool,
        limit: u32,
    },
    /// 重新探测微信进程/版本护栏，并使只读解密快照与会话缓存失效（不注入）。
    EngineRefresh,
    /// 运行时切换实时读取后端（`readonly_snapshot` / `resident_payload`）。
    ReadModeSet {
        mode: String,
        resident: Option<bool>,
    },
    /// 优雅停止后台 engine 进程本身（走 shutdown 协议，不强杀、不注入）；发送后不再自动重拉直到用户点重连。
    Shutdown,
}

impl Cmd {
    pub fn op(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Browse { query } => query.wire_op().as_str(),
            Self::Sessions { .. } => "sessions",
            Self::Read { .. } => "read",
            Self::ReadMedia { .. } => "read_media",
            Self::Recalls { .. } => "recalls",
            Self::Send { .. } => "send",
            Self::BotSet { .. } => "bot_set",
            Self::BotMute { .. } => "bot_mute",
            Self::BotTest { .. } => "bot_test",
            Self::BotModels { .. } => "bot_models",
            Self::BotDrafts => "bot_drafts",
            Self::BotApprove { .. } => "bot_approve",
            Self::BotReject { .. } => "bot_reject",
            Self::BotMood { .. } => "bot_mood",
            Self::WatchSet { .. } => "watch_set",
            Self::Backup { .. } => "backup",
            Self::ExportStart { .. } => "export_start",
            Self::ExportStatus => "export_status",
            Self::ExportCancel => "export_cancel",
            Self::ConfigGet => "config_get",
            Self::ConfigValidate { .. } => "config_validate",
            Self::ConfigSave { .. } => "config_save",
            Self::ConfigAllowAddLoad => "config_allow_add_load",
            Self::ConfigAllowAddSave { .. } => "config_allow_add_save",
            Self::Search { .. } => "search",
            Self::ProfileRecallGet => "profile_recall_get",
            Self::ProfileRecallValidate { .. } => "profile_recall_validate",
            Self::ProfileRecallSave { .. } => "profile_recall_save",
            Self::AccessPolicyGet => "access_policy_get",
            Self::AccessPolicySet { .. } => "access_policy_set",
            Self::RecallGuardRecords { .. } => "recall_guard_records",
            Self::EngineRefresh => "engine_refresh",
            Self::ReadModeSet { .. } => "read_mode_set",
            Self::Shutdown => "shutdown",
        }
    }

    /// 实际发给 engine 的 op 名。
    ///
    /// # 为什么和 op() 分开
    ///
    /// 校验和保存都是 `config_set`，但 GUI 侧要区分（一个不落盘、一个落盘），
    /// 所以 Cmd 是三个变体而 op 名只有两个。
    /// 日志和错误信息用 op()（给人看「哪个操作失败了」），
    /// 发请求用本函数（协议名）。
    fn wire_op(&self) -> &'static str {
        match self {
            Self::ConfigValidate { .. }
            | Self::ConfigSave { .. }
            | Self::ConfigAllowAddSave { .. } => "config_set",
            Self::ConfigAllowAddLoad => "config_get",
            Self::ProfileRecallGet => "profile_recall_get",
            Self::ProfileRecallValidate { .. } | Self::ProfileRecallSave { .. } => {
                "profile_recall_set"
            }
            Self::RecallGuardRecords { .. } => "recalls",
            other => other.op(),
        }
    }

    /// 参数表。字段名必须和 docs/GUI-PROTOCOL.md 一字不差。
    pub fn params(&self) -> Map<String, Value> {
        let mut p = Map::new();
        match self {
            Self::Status => {}
            Self::Browse { query } => p = query.params(),
            Self::Sessions { limit, refresh } => {
                p.insert("limit".into(), Value::from(*limit));
                p.insert("refresh".into(), Value::from(*refresh));
            }
            Self::Read { target, limit } => {
                p.insert("target".into(), Value::from(target.clone()));
                p.insert("limit".into(), Value::from(*limit));
            }
            Self::Recalls {
                session,
                limit,
                mode,
            } => {
                if let Some(s) = session.as_deref().filter(|s| !s.is_empty()) {
                    p.insert("session".into(), Value::from(s));
                }
                p.insert("limit".into(), Value::from(*limit));
                if let Some(m) = mode.as_deref().filter(|s| !s.is_empty()) {
                    p.insert("mode".into(), Value::from(m));
                }
            }
            Self::ReadMedia {
                target,
                db,
                local_id,
                limit,
            } => {
                p.insert("target".into(), Value::from(target.clone()));
                if !db.is_empty() {
                    p.insert("db".into(), Value::from(db.clone()));
                }
                p.insert("local_id".into(), Value::from(local_id.clone()));
                p.insert("limit".into(), Value::from(*limit));
            }
            Self::Send {
                target,
                text,
                dry_run,
            } => {
                p.insert("target".into(), Value::from(target.clone()));
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("dry_run".into(), Value::from(*dry_run));
            }
            Self::BotSet { running, live } => {
                p.insert("running".into(), Value::from(*running));
                p.insert("live".into(), Value::from(*live));
            }
            Self::BotMute {
                target,
                muted,
                clear_takeover,
            } => {
                p.insert("target".into(), Value::from(target.clone()));
                if let Some(m) = muted {
                    p.insert("muted".into(), Value::from(*m));
                }
                if *clear_takeover {
                    p.insert("clear_takeover".into(), Value::from(true));
                }
            }
            Self::BotModels {
                action,
                base_url,
                api_key,
            } => {
                p.insert("action".into(), Value::from(action.as_str()));
                if let Some(u) = base_url.as_deref().filter(|s| !s.trim().is_empty()) {
                    p.insert("base_url".into(), Value::from(u));
                }
                if let Some(k) = api_key.as_deref() {
                    p.insert("api_key".into(), Value::from(k));
                }
            }
            Self::BotTest {
                target,
                text,
                sender,
                is_group,
                mode,
                include_images,
            } => {
                p.insert("target".into(), Value::from(target.clone()));
                p.insert("text".into(), Value::from(text.clone()));
                if let Some(s) = sender.as_deref().filter(|s| !s.is_empty()) {
                    p.insert("sender".into(), Value::from(s));
                }
                if let Some(g) = is_group {
                    p.insert("is_group".into(), Value::from(*g));
                }
                if let Some(m) = mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    p.insert("mode".into(), Value::from(m));
                }
                if *include_images {
                    p.insert("include_images".into(), Value::Bool(true));
                }
            }
            Self::BotDrafts => {}
            Self::BotApprove {
                draft_id,
                edited_text,
            } => {
                // 键名必须是 draft_id：Request 把 params 平铺到顶层，顶层 id 是信封序号。
                p.insert("draft_id".into(), Value::from(*draft_id));
                if let Some(s) = edited_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    p.insert("edited_text".into(), Value::from(s));
                }
            }
            Self::BotReject { draft_id } => {
                p.insert("draft_id".into(), Value::from(*draft_id));
            }
            Self::BotMood {
                action,
                target,
                nickname,
                mood,
                fact,
                index,
            } => {
                p.insert("action".into(), Value::from(action.clone()));
                if !target.is_empty() {
                    p.insert("target".into(), Value::from(target.clone()));
                }
                if let Some(n) = nickname {
                    p.insert("nickname".into(), Value::from(n.clone()));
                }
                if let Some(m) = mood {
                    p.insert("mood".into(), Value::from(*m));
                }
                if let Some(f) = fact {
                    p.insert("fact".into(), Value::from(f.clone()));
                }
                if let Some(i) = index {
                    p.insert("index".into(), Value::from(*i as u64));
                }
            }
            Self::WatchSet { running, targets } => {
                p.insert("running".into(), Value::from(*running));
                p.insert("targets".into(), Value::from(targets.clone()));
            }
            Self::Backup { target, out_path } => {
                p.insert("target".into(), Value::from(target.clone()));
                p.insert("out_path".into(), Value::from(out_path.clone()));
            }
            Self::ExportStart {
                targets,
                out_path,
                format,
                include_media,
                incremental,
                overwrite,
                after_time,
                before_time,
                img_key,
                from_db,
            } => {
                p.insert("targets".into(), Value::from(targets.clone()));
                p.insert("out_path".into(), Value::from(out_path.clone()));
                p.insert("format".into(), Value::from(format.clone()));
                p.insert("include_media".into(), Value::from(*include_media));
                p.insert("incremental".into(), Value::from(*incremental));
                p.insert("overwrite".into(), Value::from(*overwrite));
                if let Some(a) = after_time.as_deref().filter(|s| !s.trim().is_empty()) {
                    p.insert("after_time".into(), Value::from(a.trim().to_string()));
                }
                if let Some(b) = before_time.as_deref().filter(|s| !s.trim().is_empty()) {
                    p.insert("before_time".into(), Value::from(b.trim().to_string()));
                }
                if let Some(k) = img_key.as_deref().filter(|s| !s.trim().is_empty()) {
                    p.insert("img_key".into(), Value::from(k.trim().to_string()));
                }
                if let Some(d) = from_db.as_deref().filter(|s| !s.trim().is_empty()) {
                    p.insert("from_db".into(), Value::from(d.trim().to_string()));
                }
            }
            Self::ExportStatus | Self::ExportCancel => {}
            Self::ConfigGet | Self::ConfigAllowAddLoad => {}
            Self::ConfigValidate { text } => {
                p.insert("text".into(), Value::from(text.clone()));
                // ★ save:false 是这条命令的全部意义。漏掉它就会变成
                //   「边打字边写盘」，用户打错一个字文件就被改坏了。
                p.insert("save".into(), Value::from(false));
            }
            Self::ConfigSave { text, base_rev } => {
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("save".into(), Value::from(true));
                if let Some(r) = base_rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    p.insert("base_rev".into(), Value::from(r));
                }
            }
            Self::ConfigAllowAddSave { text } => {
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("save".into(), Value::from(true));
            }
            Self::Search { keyword, limit } => {
                p.insert("keyword".into(), Value::from(keyword.clone()));
                p.insert("limit".into(), Value::from(*limit));
            }
            Self::ProfileRecallGet => {}
            Self::ProfileRecallValidate { text } => {
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("save".into(), Value::from(false));
            }
            Self::ProfileRecallSave { text, base_rev } => {
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("save".into(), Value::from(true));
                if let Some(r) = base_rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    p.insert("base_rev".into(), Value::from(r));
                }
            }
            Self::AccessPolicyGet => {}
            Self::AccessPolicySet {
                text,
                base_rev,
                save,
            } => {
                p.insert("text".into(), Value::from(text.clone()));
                p.insert("save".into(), Value::from(*save));
                if let Some(r) = base_rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    p.insert("base_rev".into(), Value::from(r));
                }
            }
            Self::RecallGuardRecords { external, limit } => {
                p.insert("limit".into(), Value::from(*limit));
                p.insert(
                    "mode".into(),
                    Value::from(if *external { "external" } else { "archive" }),
                );
            }
            Self::EngineRefresh => {}
            Self::Shutdown => {}
            Self::ReadModeSet { mode, resident } => {
                p.insert("mode".into(), Value::from(mode.clone()));
                if let Some(r) = resident {
                    p.insert("resident".into(), Value::from(*r));
                }
            }
        }
        p
    }

    /// 本命令是否真的会往微信会话发出消息（写微信）。
    ///
    /// 与 `wxlink_ipc::Op::writes_wechat()` 的区别：`Op` 不带参数，只能把 `Send` 整体
    /// 保守标为写操作；`Cmd` 看得到 `dry_run`，`dry_run = true` 只试算不发送，不算真写。
    /// `BotApprove` 会把草稿真正发到微信；`BotReject` 只删本地草稿不注入，不算写微信。
    pub fn writes_wechat(&self) -> bool {
        matches!(
            self,
            Self::Send { dry_run: false, .. } | Self::BotApprove { .. }
        )
    }

    /// 等待响应期间是否短暂锁定界面按钮，防止用户连点造成重复写操作。
    ///
    /// # 为什么不再委托 `Op::injects()`
    ///
    /// 「是否注入/读库」和「是否该锁界面」是两回事（原 `injects()` 语义已经过时）：
    /// - `Read` / `Sessions` / `Status` / `ConfigGet` 等只读查询明明零注入或只读快照，
    ///   查库慢时也不该禁止用户滚动界面、切换 tab 或手动发送别的会话；
    /// - `BotTest` 要同步等 LLM（可达 30 秒），锁住界面用户连「停止」都点不了；
    /// - `BotSet` / `WatchSet` 属于启停控制，急停入口任何时候都必须保持可点。
    ///
    /// 因此只对「用户主动发起、真正写微信、并发连点会重复发消息」的操作短暂锁定。
    pub fn locks_ui(&self) -> bool {
        self.writes_wechat()
    }
}

/// UI 发给工作线程的命令。
pub enum NetCmd {
    /// 发一个请求。id 由 UI 分配，响应会带着同一个 id 回来。
    Request { id: u64, cmd: Cmd },
    /// 断开并重新连接（用户点了「重连」）。会重新尝试拉起 engine。
    Reconnect,
    /// 停止工作线程。
    Shutdown,
}

/// 工作线程发给 UI 的消息。
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// 连上了，并且 ping/pong 握手成功。
    Connected { version: String, proto: u32 },
    /// 没连上或连接断开。reason 直接显示给用户。
    Disconnected { reason: String },
    /// 对某个请求的回答。
    Response {
        id: u64,
        ok: bool,
        data: Option<Value>,
        error: Option<ErrorInfo>,
    },
    /// engine 主动推的事件（message / status / decision / log）。
    Event { name: String, data: Value },
}

/// 自动拉起 engine 的最大次数。
///
/// engine 崩溃后要能自己回来，但也不能无限重试：
/// 如果它一启动就崩（比如配置坏了），无限重拉会变成进程风暴。
/// 给一个较大的预算，配合 [`relaunch_delay`] 的退避就够了。
const MAX_LAUNCH_ATTEMPTS: u8 = 20;

/// 第 `streak` 次连续失败后，隔多久才允许再拉一次。
///
/// 前两次几乎立刻重试（进程刚被外部杀掉这类瞬时故障，
/// 立刻拉回来体验最好），之后按秒级退避，封顶 60 秒。
fn relaunch_delay(streak: u32) -> Duration {
    match streak {
        0 | 1 => Duration::from_secs(0),
        2 => Duration::from_secs(5),
        3 => Duration::from_secs(15),
        _ => Duration::from_secs(60),
    }
}

/// 工作线程的连接参数。
///
/// 单独抽出来是为了测试能指向一个假 engine：真实管道要是不在，
/// 「并发读 + 事件穿插在响应之间」这套逻辑就只能靠肉眼看代码。
pub struct NetOptions {
    pub selection: Result<wxlink_ipc::Selection, String>,
    pub pipe_name: String,
    /// 连不上时要不要尝试拉起 engine 进程。
    ///
    /// 测试里必须关掉 —— 否则跑一次单测会真的启动一个 engine 去注入微信。
    pub auto_launch: bool,
    /// 连不上时的重试间隔。
    pub retry_interval: Duration,
    /// 首次连接时等管道出现的时间。
    pub connect_wait_ms: u32,
    /// 收到事件/响应后唤醒 UI 重绘的可选回调（消除隐藏/空闲窗口的固定高频重绘）。
    pub on_event_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for NetOptions {
    fn default() -> Self {
        Self {
            // 走 active_pipe_name 尊重 WXLINK_TEST_PIPE 隔离：测试/demo 不会误连用户正在运行的真实 engine。
            pipe_name: wxlink_ipc::pipe::active_pipe_name(),
            selection: Ok(wxlink_ipc::Selection::Legacy),
            auto_launch: true,
            // engine 正常时是常驻的，连不上通常意味着它没启动。
            // 5 秒一轮：用户点「重连」能立刻触发（命令会打断等待），
            // 没点的话也不会疯狂刷 Win32 调用。
            retry_interval: Duration::from_secs(5),
            // 之所以不是 0：engine 启动比 GUI 晚一点是常态，
            // 等半秒能显著减少「一打开就是未连接」的观感。
            // 也不能太长 —— 用户在没 engine 时打开窗口，不该等 3 秒才看到界面。
            connect_wait_ms: 500,
            on_event_wake: None,
        }
    }
}

#[derive(Clone)]
struct EventTx {
    tx: Sender<NetEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl EventTx {
    fn send(&self, ev: NetEvent) -> Result<(), mpsc::SendError<NetEvent>> {
        let res = self.tx.send(ev);
        if res.is_ok() {
            if let Some(wake) = &self.wake {
                wake();
            }
        }
        res
    }
}

/// 工作线程句柄。
pub struct NetHandle {
    tx: Sender<NetCmd>,
    stop: Arc<AtomicBool>,
}

impl NetHandle {
    /// 纯内存测试句柄：不启动 worker、不碰命名管道，由测试自己从返回的 `Receiver` 取出 `NetCmd` 断言。
    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, Receiver<NetCmd>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                tx,
                stop: Arc::new(AtomicBool::new(false)),
            },
            rx,
        )
    }

    pub fn send(&self, id: u64, cmd: Cmd) -> bool {
        self.tx.send(NetCmd::Request { id, cmd }).is_ok()
    }

    pub fn reconnect(&self) -> bool {
        self.tx.send(NetCmd::Reconnect).is_ok()
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(NetCmd::Shutdown);
    }
}

impl Drop for NetHandle {
    fn drop(&mut self) {
        // 不 join：读线程可能正阻塞在 recv 上，join 会把进程退出卡住。
        // 主线程返回后 Rust 会结束所有线程，代价只是少一次优雅关闭。
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(NetCmd::Shutdown);
    }
}

/// 启动工作线程，返回句柄和事件接收端。
pub fn spawn_with(options: NetOptions) -> (NetHandle, Receiver<NetEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<NetCmd>();
    let (raw_tx, evt_rx) = mpsc::channel::<NetEvent>();
    let evt_tx = EventTx {
        tx: raw_tx,
        wake: options.on_event_wake.clone(),
    };
    let stop = Arc::new(AtomicBool::new(false));

    let worker_stop = Arc::clone(&stop);
    thread::Builder::new()
        .name("wxlink-gui-net".into())
        .spawn(move || worker(cmd_rx, evt_tx, worker_stop, options))
        // 线程都起不来（内存耗尽）属于不可恢复的环境问题，
        // 与其吞掉不如直接报出来 —— 否则界面会永远显示「未连接」。
        .expect("启动网络工作线程失败");

    (NetHandle { tx: cmd_tx, stop }, evt_rx)
}

/// 一条已建立的 engine 会话。
///
/// # 为什么是两条管道连接，而不是一条连接拆两个句柄
///
/// 一开始我用 try_clone 把一条连接拆成「一个读线程 + 一个写线程」。
/// 这在**我的假 engine** 上完全正常，连真 engine 也大多正常 ——
/// 除了 `read`：sessions 能回、紧接着的 read 永远收不到响应。
///
/// 原因在 engine 侧：它也是「一个线程读请求、一个线程写响应+事件」，
/// 两边各持一个复制句柄往**同一条**管道里写。管道写没有帧边界保证，
/// 两个线程的写一旦交错，字节流就乱了 —— 客户端要么解析失败、
/// 要么永远等一个拼不出来的帧。sessions 响应大（2KB+）、read 响应更大，
/// 撞在一起的窗口就大，小响应（status/ping）基本撞不上，
/// 所以现象才表现得像「read 有 bug」。
///
/// 换成两条独立连接就彻底避开：一条只发请求、只收响应，
/// 另一条只收推送。引擎侧每条连接仍然各自单线程写，不会交错。
///
/// 代价是多一个连接数（engine 本来就支持多连接并发），换来的是
/// 不再依赖「两端都不许并发写同一条管道」这种隐式约定。
/// 一条与 engine 的连接。
///
/// # 为什么是「单句柄 + 一把锁」，而不是 try_clone 成两份
///
/// 最初的做法是用 try_clone() 拆成「一个读线程 + 一个写线程」。
/// 这在假 engine 上完全正常，连真 engine 也大多正常 —— 除了第二个请求：
/// sessions 能回，紧接着的 read 永久挂住，engine 侧根本没收到那个请求。
///
/// 根因是 Windows 命名管道 DuplicateHandle 复制出的第二个句柄，
/// 在「一个句柄阻塞读、另一个句柄写」这个组合下会丢帧。
/// wxlink-ipc 的 try_clone 文档里记了完整的复现步骤。
///
/// 所以改成正确用法：**一个 Connection，一把 Mutex**。
/// 读线程用 has_data() 非阻塞探测，有数据才拿锁 recv；
/// 写线程拿锁 send。读写不真正并发，但请求/响应和事件都是低频的
/// （人点一下才发一次），这点串行完全够用。
struct Shared {
    conn: std::sync::Mutex<wxlink_ipc::pipe::Connection>,
    /// 读线程是否还活着。读线程退出时置位，worker 据此重连。
    dead: AtomicBool,
    /// 当前在途的 `shutdown` 请求 id（0 表示无）。只有确认 ok 或断连时才进入手动停止态。
    shutdown_id: std::sync::atomic::AtomicU64,
    /// `shutdown` 收到 `ok: true` 响应后置位。
    shutdown_confirmed: AtomicBool,
}

impl Shared {
    fn new(conn: wxlink_ipc::pipe::Connection) -> Arc<Self> {
        Arc::new(Self {
            conn: std::sync::Mutex::new(conn),
            dead: AtomicBool::new(false),
            shutdown_id: std::sync::atomic::AtomicU64::new(0),
            shutdown_confirmed: AtomicBool::new(false),
        })
    }

    /// 发一帧。拿锁的时间只有一次 write，不会挡住读线程太久。
    fn send(&self, text: &str) -> Result<(), String> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        guard.send(text).map_err(|e| e.to_string())
    }

    /// 阻塞收一帧（只在握手时用 —— 那时还没有读线程竞争）。
    fn recv(&self) -> Result<Option<String>, String> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        guard.recv().map_err(|e| e.to_string())
    }
}

/// 读线程首次探测间隔。
///
/// 引擎响应很快（唤醒优化后主线程处理仅几毫秒），瓶颈曾完全在 GUI 自己：
/// 原先退避封顶 30ms，实测纯 `ping` 往返中位数 32ms 里大头就是读线程在睡 `has_data` 轮询。
/// 改为 2ms 起步、最多退避到 3ms（见 `next_read_poll`）：`PeekNamedPipe` 是微秒级系统调用，
/// 空闲约每秒 330 次探测的 CPU 开销不足单核 0.5%，换来回包/事件延迟降到平均 ~1.5ms。
const READ_POLL: Duration = Duration::from_millis(2);

/// 读线程空闲退避下一步：每次 +1ms，封顶 3ms（旧实现每次 +5ms 封顶 30ms，把交互延迟推高了一个量级）。
fn next_read_poll(cur: Duration) -> Duration {
    (cur + Duration::from_millis(1)).min(Duration::from_millis(3))
}

/// 读线程：轮询 has_data，有帧就 recv 并转发给 UI。
///
/// # 锁的用法
///
/// 两段锁：第一段只 has_data 探测，没数据就**先放锁**再 sleep；
/// 第二段拿锁 recv。处理帧时**不持锁** —— 否则读线程在处理时
/// 写线程（用户点发送）会被卡住。
fn reader_loop(shared: Arc<Shared>, evt_tx: EventTx) {
    let mut poll_wait = READ_POLL;
    loop {
        if shared.dead.load(Ordering::SeqCst) {
            return;
        }
        // ── 第一段：探测 ──
        {
            let guard = shared.conn.lock().unwrap_or_else(|p| p.into_inner());
            match guard.has_data() {
                Ok(true) => {
                    poll_wait = READ_POLL;
                }
                Ok(false) => {
                    drop(guard);
                    thread::sleep(poll_wait);
                    poll_wait = next_read_poll(poll_wait);
                    continue;
                }
                Err(e) => {
                    drop(guard);
                    if shared.dead.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    let _ = evt_tx.send(NetEvent::Disconnected {
                        reason: format!("管道探测失败: {e}"),
                    });
                    return;
                }
            }
        }

        // ── 第二段：真读（peek 说有数据，且锁保证没人插进来） ──
        let text = {
            let mut guard = shared.conn.lock().unwrap_or_else(|p| p.into_inner());
            match guard.recv() {
                Ok(Some(t)) => t,
                Ok(None) => {
                    drop(guard);
                    shared.dead.store(true, Ordering::SeqCst);
                    let _ = evt_tx.send(NetEvent::Disconnected {
                        reason: "engine 关闭了连接".to_string(),
                    });
                    return;
                }
                Err(e) => {
                    drop(guard);
                    shared.dead.store(true, Ordering::SeqCst);
                    let _ = evt_tx.send(NetEvent::Disconnected {
                        reason: format!("读取失败: {e}"),
                    });
                    return;
                }
            }
        }; // ← 锁在这里释放，后面的处理不持锁

        // ── 第三段：处理（不持锁） ──
        match classify(&text) {
            Ok(Classified::Event { name, data }) => {
                if evt_tx.send(NetEvent::Event { name, data }).is_err() {
                    return;
                }
            }
            Ok(Classified::Response {
                id,
                ok,
                data,
                error,
            }) => {
                let sid = shared.shutdown_id.load(Ordering::SeqCst);
                if sid != 0 && id == sid {
                    if ok {
                        shared.shutdown_confirmed.store(true, Ordering::SeqCst);
                    } else {
                        // engine 拒绝了 shutdown（如版本/路径/权限不符）：保持连接存活，不切手动停止态。
                        shared.shutdown_id.store(0, Ordering::SeqCst);
                    }
                }
                if evt_tx
                    .send(NetEvent::Response {
                        id,
                        ok,
                        data,
                        error,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(err) => {
                // 单帧解析失败不致命：可能 engine 新版本多了一种报文。
                let _ = evt_tx.send(NetEvent::Event {
                    name: "log".to_string(),
                    data: serde_json::json!({
                        "level": "warn",
                        "ts": 0,
                        "text": format!("无法解析 engine 报文: {err}"),
                    }),
                });
            }
        }
    }
}

/// 连接 engine 并完成 ping/pong 握手。
///
/// # 为什么握手不用读线程
///
/// 握手时还没起读线程，这条连接上只有我们在读 —— 直接阻塞等 pong
/// 就行，不需要 has_data 轮询。也让「握手失败」和「连上后断线」
/// 两种错误分开处理。
fn connect_and_handshake(
    options: &NetOptions,
    selection: &wxlink_ipc::Selection,
    evt_tx: &EventTx,
    stop: &AtomicBool,
) -> Result<Arc<Shared>, String> {
    // connect_named 现在对 code 2（管道尚不存在）立即报 NotRunning 不再内部睡 wait_ms，
    // 但 GUI 的 connect_wait_ms 语义本就包含「冷启动等 engine 管道出现」；在此保留这段预算，
    // 同时让对端真正未启动时的外层退避仍按 connect_wait_ms 节拍走，不会高频空转。
    let deadline =
        std::time::Instant::now() + Duration::from_millis(u64::from(options.connect_wait_ms));
    let conn = loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let wait_ms = (remaining.as_millis() as u32).min(options.connect_wait_ms);
        match wxlink_ipc::pipe::connect_named(&options.pipe_name, wait_ms) {
            Ok(c) => break c,
            Err(wxlink_ipc::pipe::PipeError::NotRunning { .. })
                if !stop.load(Ordering::SeqCst) && std::time::Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let shared = Shared::new(conn);

    // 握手用 id = 1。请求 id 不能是 0（0 保留给事件）。
    let mut ping = Request {
        id: 1,
        v: PROTO_VERSION,
        op: "ping".to_string(),
        params: with_gui_client_origin(Map::new()),
    };
    match selection {
        wxlink_ipc::Selection::Legacy => (),
        wxlink_ipc::Selection::Config(file) => {
            ping.params.insert("expected_config".into(), json!(file));
        }
        wxlink_ipc::Selection::Runtime { root, .. } => {
            ping.params.insert("expected_root".into(), json!(root));
        }
    }
    let ping_text = serde_json::to_string(&ping).map_err(|e| format!("ping 序列化失败: {e}"))?;
    shared
        .send(&ping_text)
        .map_err(|e| format!("发送 ping 失败: {e}"))?;

    // 握手阶段可能先收到事件（engine 连上就推），跳过它们直到拿到 pong。
    let reply = loop {
        match shared.recv()? {
            Some(text) => match classify(&text) {
                Ok(Classified::Response { .. }) => break text,
                Ok(Classified::Event { .. }) => continue,
                Err(_) => continue,
            },
            None => return Err("engine 在握手时关闭了连接".to_string()),
        }
    };
    let (version, proto) = parse_pong(&reply, !matches!(selection, wxlink_ipc::Selection::Legacy))?;

    if stop.load(Ordering::SeqCst) {
        return Err("正在停止".to_string());
    }

    // 握手成功后才起读线程：此前这条连接只由握手代码独占。
    let reader_shared = Arc::clone(&shared);
    let reader_tx = evt_tx.clone();
    thread::Builder::new()
        .name("wxlink-gui-rx".into())
        .spawn(move || reader_loop(reader_shared, reader_tx))
        .map_err(|e| format!("启动读线程失败: {e}"))?;

    let _ = evt_tx.send(NetEvent::Connected { version, proto });
    Ok(shared)
}

/// 启动时固定绝对路径，重连不受工作目录或便携标记变化影响。
pub fn gui_selection(args: &[String]) -> Result<wxlink_ipc::Selection, String> {
    use wxlink_ipc::Selection;
    match Selection::parse(args)? {
        Selection::Config(file) => {
            let file = std::path::absolute(file).map_err(|e| format!("无法解析配置路径：{e}"))?;
            if !file.is_file() {
                return Err(format!(
                    "找不到配置文件 {}，请检查 --config",
                    file.display()
                ));
            }
            Ok(Selection::Config(file))
        }
        Selection::Runtime { mode, root } => {
            // 全新数据根允许首次启动：app::start 会在拉起 engine 前做幂等安全配置初始化。
            // 这里保持纯解析，不建目录也不写文件。
            Ok(Selection::Runtime { mode, root })
        }
        Selection::Legacy => Ok(Selection::Legacy),
    }
}

/// 给发往 engine 的请求统一补上来源标记 `client_origin: "gui"`。
///
/// 访问门禁按 `client_origin` 识别调用主体；engine 在门禁读取后、业务 handler 解析前统一剥离它
/// （见 engine `params_without_client_origin`），所以不会触发业务参数的 `deny_unknown_fields`。
/// 只加在 worker 构造 `Request` 处、不加进 `Cmd::params()`：GUI 本地单测断言业务参数形状时不受通用字段干扰。
fn with_gui_client_origin(mut params: Map<String, Value>) -> Map<String, Value> {
    params.insert("client_origin".into(), Value::from("gui"));
    params
}

/// 工作线程只发请求，读线程统一收、按 id 转给 UI，避免两边抢同一帧。
fn worker(cmd_rx: Receiver<NetCmd>, evt_tx: EventTx, stop: Arc<AtomicBool>, options: NetOptions) {
    let selection = match &options.selection {
        Ok(selection) => selection,
        Err(reason) => {
            let _ = evt_tx.send(NetEvent::Disconnected {
                reason: reason.clone(),
            });
            return;
        }
    };
    let mut live: Option<Arc<Shared>> = None;
    // 用户点了「停止后台引擎」后为 true：禁止 ensure_engine_with 自动拉起和自动重连，
    // 直到用户显式点「重连 engine」（NetCmd::Reconnect）才清回 false。
    let mut keep_engine_stopped = false;
    // 同一个「连不上」只报一次。每 5 秒重复推同一条提示，
    // 会把界面刷成跑马灯，反而看不出状态。
    let mut announced_fail = false;
    // 自动拉起 engine 的预算。
    //
    // # 为什么不是「一次」
    //
    // 原来是 `u8 = 1`，只在启动时允许拉一次，用户点「重连」再补一次。
    // 想当然的理由是「engine 是常驻的，起不来就是装错了」。
    //
    // **但 engine 会崩。** 实测 00:03:22 它自己 abort 了（0xc0000409，
    // Rust 的 panic = "abort"）。那一瞬间 GUI 还开着、画面停在「已连接」，
    // 实际整套服务已经死了 —— 没有自动回复、没有消息推送，
    // 而且不会自己回来。用户以为只是「界面卡了」。
    //
    // 现在改成「重启预算 + 退避」：崩了就重拉，但连续崩溃会越来越慢，
    // 避免 engine 一启动就崩时把机器刷成进程风暴。
    let mut launch_budget: u8 = MAX_LAUNCH_ATTEMPTS;
    // 连续崩溃计数：重置连接的间隔按它退避。
    let mut crash_streak: u32 = 0;
    // 上次拉起的时间点，用来判断「是不是刚起来就又崩了」。
    let mut last_launch: Option<std::time::Instant> = None;

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }

        if let Some(cur) = live.as_ref() {
            if cur.shutdown_confirmed.load(Ordering::SeqCst) {
                keep_engine_stopped = true;
                live = None;
            } else if cur.dead.load(Ordering::SeqCst) {
                if cur.shutdown_id.load(Ordering::SeqCst) != 0 {
                    // shutdown 已发出期间管道关闭：视作正常停机，不自动拉起。
                    keep_engine_stopped = true;
                }
                live = None;
            }
        }

        if keep_engine_stopped && live.is_none() {
            // 手动停止保持态：绝不拉起也不重连管道，只安静等待重连/退出命令。
            match cmd_rx.recv_timeout(options.retry_interval) {
                Ok(NetCmd::Reconnect) => {
                    keep_engine_stopped = false;
                    launch_budget = MAX_LAUNCH_ATTEMPTS;
                    crash_streak = 0;
                    last_launch = None;
                    announced_fail = false;
                    let _ = evt_tx.send(NetEvent::Disconnected {
                        reason: "正在重新启动并连接 engine…".to_string(),
                    });
                }
                Ok(NetCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    break;
                }
                Ok(NetCmd::Request {
                    id,
                    cmd: Cmd::Shutdown,
                }) => {
                    let _ = evt_tx.send(NetEvent::Response {
                        id,
                        ok: true,
                        data: Some(json!({"ok": true, "stopping": true, "already_stopped": true})),
                        error: None,
                    });
                }
                Ok(NetCmd::Request { id, .. }) => {
                    let _ = evt_tx.send(NetEvent::Response {
                        id,
                        ok: false,
                        data: None,
                        error: Some(ErrorInfo::new(
                            "not_connected",
                            "后台 engine 已被手动停止（不会自动拉起）；点「重连 engine」可重新启动",
                        )),
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            continue;
        }

        if live.as_ref().is_none_or(|l| l.dead.load(Ordering::SeqCst)) {
            live = None;

            // 判断「该不该重新拉起」：
            // - 启动时（从没连上过）总是试；
            // - 连上过又掉了，说明 engine 崩了 —— 必须重新拉起，否则
            //   整套服务静默死亡（见上面 launch_budget 的注释）。
            //
            // 退避：连续崩溃时把时间拉长，避免起不来就崩的引擎
            // 变成每 5 秒一个进程。
            let allow_launch = options.auto_launch
                && launch_budget > 0
                && last_launch.is_none_or(|t| t.elapsed() >= relaunch_delay(crash_streak));

            if allow_launch {
                launch_budget -= 1;
                last_launch = Some(std::time::Instant::now());
                // ensure_engine 最长阻塞 8 秒，只能在工作线程里调。
                match wxlink_ipc::ensure_engine_with(selection) {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = evt_tx.send(NetEvent::Disconnected {
                            reason: "找不到 wxlink-engine.exe，请手动启动 engine".to_string(),
                        });
                        announced_fail = true;
                    }
                    Err(e) => {
                        let _ = evt_tx.send(NetEvent::Disconnected { reason: e });
                        announced_fail = true;
                    }
                }
            }

            match connect_and_handshake(&options, selection, &evt_tx, &stop) {
                Ok(shared) => {
                    live = Some(shared);
                    announced_fail = false;
                    // 连上了 —— 崩溃连击清零，退避回到最短。
                    crash_streak = 0;
                }
                Err(reason) => {
                    // 连不上：累加崩溃连击，让下一轮拉起退避得更久。
                    crash_streak = crash_streak.saturating_add(1);
                    if !announced_fail {
                        let _ = evt_tx.send(NetEvent::Disconnected { reason });
                        announced_fail = true;
                    }
                }
            }
        }

        let wait = if live.is_some() {
            Duration::from_millis(50)
        } else {
            options.retry_interval
        };

        match cmd_rx.recv_timeout(wait) {
            Ok(NetCmd::Request { id, cmd }) => {
                if matches!(cmd, Cmd::Shutdown) {
                    if let Some(shared) = live.as_ref() {
                        shared.shutdown_confirmed.store(false, Ordering::SeqCst);
                        shared.shutdown_id.store(id, Ordering::SeqCst);
                        let req = Request {
                            id,
                            v: PROTO_VERSION,
                            op: "shutdown".to_string(),
                            params: with_gui_client_origin(cmd.params()),
                        };
                        let send_ok = serde_json::to_string(&req)
                            .ok()
                            .map(|text| shared.send(&text).is_ok())
                            .unwrap_or(false);
                        if send_ok {
                            // 保持 live 与读线程存活直到收到响应：
                            // ok=true 或断连才置 keep_engine_stopped；若 engine 拒绝（如路径/权限不符）则继续保持连接。
                            continue;
                        }
                        keep_engine_stopped = true;
                        let old = live.take();
                        if let Some(s) = old {
                            s.dead.store(true, Ordering::SeqCst);
                        }
                        let _ = evt_tx.send(NetEvent::Response {
                            id,
                            ok: true,
                            data: Some(
                                json!({"ok": true, "stopping": true, "already_stopped": true}),
                            ),
                            error: None,
                        });
                        let _ = evt_tx.send(NetEvent::Disconnected {
                            reason: "engine 连接已断开".to_string(),
                        });
                    } else {
                        keep_engine_stopped = true;
                        let _ = evt_tx.send(NetEvent::Response {
                            id,
                            ok: true,
                            data: Some(
                                json!({"ok": true, "stopping": true, "already_stopped": true}),
                            ),
                            error: None,
                        });
                    }
                    continue;
                }
                let Some(shared) = live.as_ref() else {
                    // 没连上时不该静默丢弃：UI 一直在等这个 id 的响应，
                    // 不回答的话按钮会永远转圈。
                    let _ = evt_tx.send(NetEvent::Response {
                        id,
                        ok: false,
                        data: None,
                        error: Some(ErrorInfo::new("not_connected", "未连接到 engine")),
                    });
                    continue;
                };

                let req = Request {
                    id,
                    v: PROTO_VERSION,
                    // 用 wire_op 而不是 op：校验和保存是两个 Cmd 变体、
                    // 一个协议名（config_set），靠 params 里的 save 区分。
                    op: cmd.wire_op().to_string(),
                    params: with_gui_client_origin(cmd.params()),
                };
                let text = match serde_json::to_string(&req) {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = evt_tx.send(NetEvent::Response {
                            id,
                            ok: false,
                            data: None,
                            error: Some(ErrorInfo::new("internal", format!("请求序列化失败: {e}"))),
                        });
                        continue;
                    }
                };

                if let Err(e) = shared.send(&text) {
                    shared.dead.store(true, Ordering::SeqCst);
                    live = None;
                    announced_fail = false;
                    let _ = evt_tx.send(NetEvent::Disconnected {
                        reason: format!("发送失败: {e}"),
                    });
                    let _ = evt_tx.send(NetEvent::Response {
                        id,
                        ok: false,
                        data: None,
                        error: Some(ErrorInfo::new("not_connected", "连接已断开，请重连")),
                    });
                }
            }
            Ok(NetCmd::Reconnect) => {
                keep_engine_stopped = false;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(old) = live.take() {
                    old.dead.store(true, Ordering::SeqCst);
                }
                announced_fail = false;
                launch_budget = launch_budget.max(1);
                let _ = evt_tx.send(NetEvent::Disconnected {
                    reason: "正在重连…".to_string(),
                });
            }
            Ok(NetCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(old) = live.take() {
                    old.dead.store(true, Ordering::SeqCst);
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Classified {
    Response {
        id: u64,
        ok: bool,
        data: Option<Value>,
        error: Option<ErrorInfo>,
    },
    Event {
        name: String,
        data: Value,
    },
}

/// 按 id 分流：id == 0 是事件，其余是响应。
///
/// 分流规则来自 proto.rs 的 EVENT_ID 约定 —— 请求 id 永不为 0，
/// 所以只看 id 就够了，不用再猜字段。
pub fn classify(text: &str) -> Result<Classified, String> {
    match ServerMsg::parse(text)? {
        ServerMsg::Event(e) => {
            if e.id != EVENT_ID {
                return Err(format!("事件 id 应为 0，实际 {}", e.id));
            }
            Ok(Classified::Event {
                name: e.event,
                data: e.data,
            })
        }
        ServerMsg::Response(r) => Ok(Classified::Response {
            id: r.id,
            ok: r.ok,
            data: r.data,
            error: r.error,
        }),
    }
}

/// 从 pong 里取 (版本, 协议号)。
///
/// 协议号不匹配是**硬错误**：engine 和 GUI 是两个 exe，
/// 用户可能只更新了其中一个。继续用下去只会得到一串看不懂的解析失败，
/// 不如当场说清楚「版本不一致」。
fn parse_pong(text: &str, check_paths: bool) -> Result<(String, u32), String> {
    match classify(text)? {
        Classified::Response {
            ok: true,
            data: Some(data),
            ..
        } => {
            // 用 PongData 而不是手抠字段：字段名写错的话这里会直接报
            // 「缺少 pong」，而不是静默当成 false 然后说「没 pong」。
            let pong: crate::dto::PongData =
                serde_json::from_value(data).map_err(|e| format!("pong 格式错误: {e}"))?;
            if !pong.pong {
                return Err("ping 的应答里没有 pong".to_string());
            }
            if pong.proto != PROTO_VERSION {
                return Err(format!(
                    "协议版本不一致：engine 是 v{}，本程序是 v{PROTO_VERSION}",
                    pong.proto
                ));
            }
            if check_paths {
                match pong.paths_match {
                    Some(true) => (),
                    Some(false) => {
                        return Err(
                            "已有 Engine 使用其他配置或运行目录，请核对启动参数后重启 GUI".into(),
                        )
                    }
                    None => return Err("已有 Engine 无法确认运行目录，请更新并重启 Engine".into()),
                }
            }
            let version = if pong.version.is_empty() {
                "未知".to_string()
            } else {
                pong.version
            };
            Ok((version, pong.proto))
        }
        Classified::Response {
            ok: false, error, ..
        } => Err(match error {
            Some(e) => format!("engine 拒绝 ping: {} ({})", e.message, e.code),
            None => "engine 拒绝 ping".to_string(),
        }),
        // ok: true 但没 data：engine 违反了协议（ping 必须带 pong 数据）
        Classified::Response {
            ok: true,
            data: None,
            ..
        } => Err("ping 的应答里没有 data".to_string()),
        Classified::Event { name, .. } => Err(format!("握手时收到了事件 {name}，engine 行为异常")),
    }
}

/// 把一组 op 的参数形状整理成可读的 JSON，便于测试断言。
#[cfg(test)]
fn op_json(cmd: Cmd) -> Value {
    // 用 BTreeMap 只是为了键有序，断言失败时 diff 好读
    let mut map = std::collections::BTreeMap::new();
    map.insert("op".to_string(), Value::from(cmd.op()));
    for (k, v) in cmd.params() {
        map.insert(k, v);
    }
    serde_json::to_value(map).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    #[test]
    fn recall_guard_cmds_wire_op_and_params_match_protocol() {
        assert_eq!(Cmd::ProfileRecallGet.wire_op(), "profile_recall_get");
        assert!(Cmd::ProfileRecallGet.params().is_empty());

        let v = Cmd::ProfileRecallValidate {
            text: "a = 1".into(),
        };
        assert_eq!(v.wire_op(), "profile_recall_set");
        assert_eq!(v.params().get("save").and_then(Value::as_bool), Some(false));
        assert_eq!(
            v.params().get("text").and_then(Value::as_str),
            Some("a = 1")
        );
        assert!(!v.writes_wechat() && !v.locks_ui());

        let s = Cmd::ProfileRecallSave {
            text: "a = 2".into(),
            base_rev: Some(" rev123 ".into()),
        };
        assert_eq!(s.wire_op(), "profile_recall_set");
        assert_eq!(s.params().get("save").and_then(Value::as_bool), Some(true));
        assert_eq!(
            s.params().get("base_rev").and_then(Value::as_str),
            Some("rev123")
        );
        assert!(!s.locks_ui(), "配置保存不得锁聊天发送按钮");

        let r1 = Cmd::RecallGuardRecords {
            external: false,
            limit: 80,
        };
        assert_eq!(r1.wire_op(), "recalls");
        assert_eq!(
            r1.params().get("mode").and_then(Value::as_str),
            Some("archive")
        );
        assert_eq!(r1.params().get("limit").and_then(Value::as_u64), Some(80));
        let r2 = Cmd::RecallGuardRecords {
            external: true,
            limit: 50,
        };
        assert_eq!(
            r2.params().get("mode").and_then(Value::as_str),
            Some("external")
        );
        assert!(!r2.writes_wechat());
    }

    #[test]
    fn read_poll_backoff_stays_within_three_ms_cap() {
        let mut cur = READ_POLL;
        for _ in 0..100 {
            assert!(cur <= Duration::from_millis(3));
            cur = next_read_poll(cur);
        }
        assert_eq!(cur, Duration::from_millis(3));
        assert_eq!(
            next_read_poll(Duration::from_millis(3)),
            Duration::from_millis(3)
        );
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn access_policy_cmds_wire_op_params_and_lock_rules() {
        assert_eq!(Cmd::AccessPolicyGet.op(), "access_policy_get");
        assert_eq!(Cmd::AccessPolicyGet.wire_op(), "access_policy_get");
        assert!(Cmd::AccessPolicyGet.params().is_empty());
        assert!(!Cmd::AccessPolicyGet.writes_wechat());
        assert!(!Cmd::AccessPolicyGet.locks_ui());

        let get_wire = Cmd::AccessPolicyGet;
        assert_eq!(
            wxlink_ipc::Op::parse(get_wire.wire_op()),
            Some(wxlink_ipc::Op::AccessPolicyGet)
        );

        let save = Cmd::AccessPolicySet {
            text: "enabled = true\n".into(),
            base_rev: Some("  rev-abc  ".into()),
            save: true,
        };
        assert_eq!(save.wire_op(), "access_policy_set");
        assert_eq!(
            wxlink_ipc::Op::parse(save.wire_op()),
            Some(wxlink_ipc::Op::AccessPolicySet)
        );
        assert_eq!(save.params()["text"], json!("enabled = true\n"));
        assert_eq!(save.params()["save"], json!(true));
        assert_eq!(save.params()["base_rev"], json!("rev-abc"));
        assert!(!save.writes_wechat());
        assert!(
            !save.locks_ui(),
            "访问策略保存只写几 KB 配置，不锁写微信 UI"
        );

        let validate = Cmd::AccessPolicySet {
            text: "enabled = false\n".into(),
            base_rev: None,
            save: false,
        };
        assert_eq!(validate.params()["save"], json!(false));
        assert!(!validate.params().contains_key("base_rev"));
        assert!(!validate.locks_ui());

        for blank in [Some(String::new()), Some("   ".into())] {
            let p = Cmd::AccessPolicySet {
                text: "enabled = true".into(),
                base_rev: blank,
                save: true,
            }
            .params();
            assert!(!p.contains_key("base_rev"));
        }
    }

    #[test]
    fn worker_request_injects_client_origin_at_top_level() {
        let req = Request {
            id: 99,
            v: PROTO_VERSION,
            op: Cmd::AccessPolicyGet.wire_op().to_string(),
            params: with_gui_client_origin(Cmd::AccessPolicyGet.params()),
        };
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["op"], json!("access_policy_get"));
        assert_eq!(value["client_origin"], json!("gui"));
        assert!(
            value.get("params").is_none(),
            "params 必须平铺到顶层: {value}"
        );

        let mut conflict_map = Map::new();
        conflict_map.insert("client_origin".into(), json!("other"));
        let fixed = with_gui_client_origin(conflict_map);
        assert_eq!(
            fixed["client_origin"],
            json!("gui"),
            "GUI 发出的请求来源必须固定为 gui"
        );
    }

    // ── 拉起重启策略 ──

    /// 崩过一次要能自己回来。
    ///
    /// # 回归背景
    ///
    /// 原来是 `launch_budget = 1`，只在 GUI 启动时允许拉一次 engine。
    /// 实测 00:03:22 engine 自己 abort 后，GUI 画面仍显示「已连接」，
    /// 但整套服务已经死了 —— 自动回复停、消息推送停，而且**永不恢复**。
    /// 用户以为只是界面卡了。
    #[test]
    fn engine_crash_gets_relaunched() {
        // 预算必须大于 1：只给一次的话，engine 崩了就没有第二次机会。
        // 但也不能无限：一启动就崩的 engine 会变成进程风暴。
        assert!((2..=100).contains(&MAX_LAUNCH_ATTEMPTS));
    }

    /// 第一次重启要立刻，后面才退避。
    ///
    /// 外部把 engine 杀掉这种瞬时故障占多数，立刻拉回来体验最好；
    /// 而「一起来就崩」必须是退避的，否则 5 秒一个进程刷屏。
    #[test]
    fn first_relaunch_is_immediate_then_backs_off() {
        assert_eq!(relaunch_delay(0), Duration::ZERO, "首次立刻拉起");
        assert_eq!(relaunch_delay(1), Duration::ZERO, "第二次也立刻");
        // 连续失败要越来越慢
        let d2 = relaunch_delay(2);
        let d3 = relaunch_delay(3);
        let d4 = relaunch_delay(4);
        assert!(d2 > Duration::ZERO, "第三次开始要退避");
        assert!(d3 > d2, "退避要单调增长");
        assert!(d4 >= d3, "退避不能倒退");
        // 封顶：从第 4 次起固定在 60 秒，不能无限增长。
        assert_eq!(d4, Duration::from_secs(60), "第四次起封顶 60 秒");
        assert_eq!(relaunch_delay(10), d4, "封顶后不再增长");
        assert_eq!(relaunch_delay(1000), d4, "再多次也不增长");
        // 封顶不能太夸张 —— 用户等 60 秒还能接受，等 10 分钟就是坏了。
        assert!(d4 <= Duration::from_secs(60), "退避上限不该超过 60 秒");
    }

    // ── 纯逻辑：信封分流 ──

    #[test]
    fn classify_uses_id_zero_for_events() {
        let resp = r#"{"id":7,"ok":true,"data":{"pong":true}}"#;
        match classify(resp).unwrap() {
            Classified::Response { id, ok, data, .. } => {
                assert_eq!(id, 7);
                assert!(ok);
                assert_eq!(data.unwrap()["pong"], json!(true));
            }
            other => panic!("应当是响应，实际 {other:?}"),
        }

        let ev = r#"{"id":0,"event":"log","data":{"level":"info","ts":1,"text":"hi"}}"#;
        match classify(ev).unwrap() {
            Classified::Event { name, data } => {
                assert_eq!(name, "log");
                assert_eq!(data["text"], json!("hi"));
            }
            other => panic!("应当是事件，实际 {other:?}"),
        }
    }

    #[test]
    fn classify_keeps_error_payload_on_failure() {
        let text = r#"{"id":9,"ok":false,"error":{"code":"rate_limited","message":"太快了","retry_after_ms":1500}}"#;
        match classify(text).unwrap() {
            Classified::Response { ok, error, .. } => {
                assert!(!ok);
                let e = error.expect("失败响应必须带 error");
                assert_eq!(e.code, "rate_limited");
                assert_eq!(e.retry_after_ms, Some(1500));
            }
            other => panic!("应当是响应，实际 {other:?}"),
        }
    }

    #[test]
    fn classify_rejects_garbage_without_panicking() {
        assert!(classify("not json").is_err());
        assert!(classify(r#"{"ok":true}"#).is_err());
        // 事件 id 必须是 0
        assert!(classify(r#"{"id":5,"event":"log","data":{}}"#).is_err());
    }

    #[test]
    fn parse_pong_rejects_version_mismatch() {
        let ok = r#"{"id":1,"ok":true,"data":{"pong":true,"version":"0.1.0","proto":1,"uptime_secs":42}}"#;
        assert_eq!(parse_pong(ok, false).unwrap(), ("0.1.0".to_string(), 1));
        assert!(parse_pong(ok, true).is_err());

        let bad = r#"{"id":1,"ok":true,"data":{"pong":true,"version":"9.9.9","proto":99}}"#;
        let err = parse_pong(bad, false).unwrap_err();
        assert!(
            err.contains("协议版本不一致"),
            "错误要说清是版本问题: {err}"
        );

        assert!(parse_pong(r#"{"id":1,"ok":true,"data":{}}"#, false).is_err());
        assert!(parse_pong(
            r#"{"id":1,"ok":false,"error":{"code":"internal","message":"炸了"}}"#,
            false
        )
        .is_err());
    }

    // ── 纯逻辑：请求形状 ──

    #[test]
    fn command_params_match_protocol_document() {
        // 这些形状直接抄自 docs/GUI-PROTOCOL.md。参数名写错的话
        // engine 只会回一句 bad_params，在界面上根本看不出是哪写错了。
        assert_eq!(
            op_json(Cmd::Read {
                target: "小满".into(),
                limit: 30
            }),
            json!({"op": "read", "target": "小满", "limit": 30})
        );
        assert_eq!(
            op_json(Cmd::Send {
                target: "小满".into(),
                text: "在的".into(),
                dry_run: false
            }),
            json!({"op": "send", "target": "小满", "text": "在的", "dry_run": false})
        );
        assert_eq!(
            op_json(Cmd::Sessions {
                limit: 30,
                refresh: false
            }),
            json!({"op": "sessions", "limit": 30, "refresh": false})
        );
        assert_eq!(op_json(Cmd::EngineRefresh), json!({"op": "engine_refresh"}));
        assert_eq!(
            op_json(Cmd::ReadModeSet {
                mode: "resident_payload".into(),
                resident: Some(true),
            }),
            json!({"op": "read_mode_set", "mode": "resident_payload", "resident": true})
        );
        assert_eq!(
            op_json(Cmd::ReadModeSet {
                mode: "readonly_snapshot".into(),
                resident: None,
            }),
            json!({"op": "read_mode_set", "mode": "readonly_snapshot"})
        );
        assert_eq!(
            op_json(Cmd::BotSet {
                running: true,
                live: false
            }),
            json!({"op": "bot_set", "running": true, "live": false})
        );
        assert_eq!(
            op_json(Cmd::BotMute {
                target: "wxid_a".into(),
                muted: Some(true),
                clear_takeover: false,
            }),
            json!({"op": "bot_mute", "target": "wxid_a", "muted": true})
        );
        assert_eq!(
            op_json(Cmd::BotTest {
                target: "wxid_a".into(),
                text: "测试".into(),
                sender: Some("张伟".into()),
                is_group: Some(true),
                mode: None,
                include_images: false,
            }),
            json!({"op": "bot_test", "target": "wxid_a", "text": "测试", "sender": "张伟", "is_group": true})
        );
        assert_eq!(
            op_json(Cmd::BotTest {
                target: "wxid_a".into(),
                text: "测试".into(),
                sender: None,
                is_group: Some(false),
                mode: Some("context_only".into()),
                include_images: false,
            }),
            json!({"op": "bot_test", "target": "wxid_a", "text": "测试", "is_group": false, "mode": "context_only"})
        );
        // mode 为空串或纯空白时不传，回退 engine 默认 reply，避免 bad_params。
        for empty_mode in [None, Some(String::new()), Some("   ".into())] {
            let p = Cmd::BotTest {
                target: "wxid_a".into(),
                text: "测试".into(),
                sender: None,
                is_group: None,
                mode: empty_mode,
                include_images: false,
            }
            .params();
            assert!(!p.contains_key("mode"), "空 mode 不应写入 params: {p:?}");
        }
        assert_eq!(
            op_json(Cmd::BotTest {
                target: "wxid_a".into(),
                text: "看图".into(),
                sender: None,
                is_group: None,
                mode: Some("reply".into()),
                include_images: true,
            }),
            json!({"op": "bot_test", "target": "wxid_a", "text": "看图", "mode": "reply", "include_images": true})
        );
        assert_eq!(
            op_json(Cmd::BotMood {
                action: "set_mood".into(),
                target: "wxid_a".into(),
                nickname: None,
                mood: Some(80),
                fact: None,
                index: None,
            }),
            json!({"op": "bot_mood", "action": "set_mood", "target": "wxid_a", "mood": 80})
        );
        assert_eq!(
            op_json(Cmd::WatchSet {
                running: true,
                targets: vec!["wxid_a".into()]
            }),
            json!({"op": "watch_set", "running": true, "targets": ["wxid_a"]})
        );
        assert_eq!(
            op_json(Cmd::Backup {
                target: "wxid_a".into(),
                out_path: "out.db".into()
            }),
            json!({"op": "backup", "target": "wxid_a", "out_path": "out.db"})
        );
        assert_eq!(op_json(Cmd::Status), json!({"op": "status"}));
    }

    #[test]
    fn config_validate_uses_config_set_with_save_false() {
        // ★ 这条守着「边打字边校验不能写盘」。
        // 校验和保存共用协议名 config_set，只有 save 参数能区分它们。
        // 万一哪天 wire_op/params 改错，用户每打一个字配置就被改坏一次。
        let mut req = Cmd::ConfigValidate {
            text: "targets = []".into(),
        };
        assert_eq!(req.wire_op(), "config_set");
        let p = req.params();
        assert_eq!(p["save"], json!(false), "校验必须显式 save:false");
        assert_eq!(p["text"], json!("targets = []"));

        req = Cmd::ConfigSave {
            text: "targets = []".into(),
            base_rev: None,
        };
        assert_eq!(req.wire_op(), "config_set");
        assert_eq!(req.params()["save"], json!(true), "保存必须 save:true");
        assert!(!req.params().contains_key("base_rev"));

        // 一键加白名单专用标识的线上报文必须与普通读/存完全一致（不新增引擎协议 op）。
        let allow_save = Cmd::ConfigAllowAddSave {
            text: "allow = ['wxid_a']".into(),
        };
        assert_eq!(allow_save.wire_op(), "config_set");
        assert_eq!(allow_save.params()["save"], json!(true));
        assert_eq!(allow_save.params()["text"], json!("allow = ['wxid_a']"));
        assert!(!allow_save.locks_ui());
    }

    #[test]
    fn config_get_has_no_params_and_does_not_lock_ui() {
        assert_eq!(Cmd::ConfigGet.wire_op(), "config_get");
        assert!(Cmd::ConfigGet.params().is_empty());
        // 三个配置操作都不往微信发消息，UI 不该因为它们在等而禁用发送按钮
        assert!(!Cmd::ConfigGet.locks_ui());
        assert!(!Cmd::ConfigValidate {
            text: String::new()
        }
        .locks_ui());
        assert!(!Cmd::ConfigSave {
            text: String::new(),
            base_rev: None,
        }
        .locks_ui());
        assert_eq!(Cmd::ConfigAllowAddLoad.wire_op(), Cmd::ConfigGet.wire_op());
        assert_eq!(Cmd::ConfigAllowAddLoad.params(), Cmd::ConfigGet.params());
        assert!(!Cmd::ConfigAllowAddLoad.locks_ui());
    }

    #[test]
    fn ui_lock_only_applies_to_real_wechat_sends() {
        // UI 靠 locks_ui 防止真发消息被连点重复发出；
        // 只读查询、LLM 试算与启停急停一律不锁界面，避免慢查询或 30s 模型调用卡死急停入口。
        assert!(!Cmd::Status.locks_ui());
        assert!(!Cmd::Status.writes_wechat());
        assert!(!Cmd::WatchSet {
            running: true,
            targets: vec![]
        }
        .locks_ui());
        assert!(!Cmd::Sessions {
            limit: 30,
            refresh: false
        }
        .locks_ui());
        assert!(!Cmd::Read {
            target: "x".into(),
            limit: 30
        }
        .locks_ui());
        assert!(!Cmd::BotTest {
            target: "x".into(),
            text: "y".into(),
            sender: None,
            is_group: None,
            mode: Some("reply".into()),
            include_images: false,
        }
        .locks_ui());
        assert!(!Cmd::BotSet {
            running: true,
            live: true
        }
        .locks_ui());
        // 急停（停止 bot / 停止监控）必须永远点得下去
        assert!(!Cmd::BotSet {
            running: false,
            live: false
        }
        .locks_ui());
        assert!(!Cmd::WatchSet {
            running: false,
            targets: vec![]
        }
        .locks_ui());

        let real_send = Cmd::Send {
            target: "x".into(),
            text: "y".into(),
            dry_run: false,
        };
        assert!(real_send.writes_wechat());
        assert!(real_send.locks_ui(), "真发微信要短暂防连点");

        let dry_send = Cmd::Send {
            target: "x".into(),
            text: "y".into(),
            dry_run: true,
        };
        assert!(!dry_send.writes_wechat(), "dry_run 不真发微信");
        assert!(!dry_send.locks_ui(), "dry_run 没有重复发消息风险，不锁界面");

        assert!(!Cmd::Backup {
            target: "x".into(),
            out_path: "x.db".into()
        }
        .locks_ui());
        assert!(!Cmd::ExportStart {
            targets: vec!["x".into()],
            out_path: "out.html".into(),
            format: "html".into(),
            include_media: true,
            incremental: true,
            overwrite: false,
            after_time: None,
            before_time: None,
            img_key: None,
            from_db: None,
        }
        .locks_ui());
        assert!(!Cmd::ExportStatus.locks_ui());
        assert!(!Cmd::ExportCancel.locks_ui());
    }

    #[test]
    fn draft_commands_use_draft_id_and_lock_only_real_send() {
        assert_eq!(Cmd::BotDrafts.op(), "bot_drafts");
        assert_eq!(Cmd::BotDrafts.wire_op(), "bot_drafts");
        assert_eq!(op_json(Cmd::BotDrafts), json!({"op": "bot_drafts"}));
        assert!(!Cmd::BotDrafts.writes_wechat());
        assert!(!Cmd::BotDrafts.locks_ui());

        assert_eq!(Cmd::BotReject { draft_id: 9 }.op(), "bot_reject");
        assert_eq!(
            op_json(Cmd::BotReject { draft_id: 9 }),
            json!({"op": "bot_reject", "draft_id": 9})
        );
        assert!(
            !Cmd::BotReject { draft_id: 9 }.writes_wechat(),
            "拒绝草稿不注入微信"
        );
        assert!(
            !Cmd::BotReject { draft_id: 9 }.locks_ui(),
            "拒绝草稿只删本地队列，不应锁全窗口"
        );

        // 批准不改字：省略 edited_text，让 engine 用草稿原文。
        let plain = Cmd::BotApprove {
            draft_id: 42,
            edited_text: None,
        };
        assert_eq!(plain.op(), "bot_approve");
        assert_eq!(plain.wire_op(), "bot_approve");
        assert_eq!(
            op_json(plain.clone()),
            json!({"op": "bot_approve", "draft_id": 42})
        );
        assert!(plain.writes_wechat());
        assert!(plain.locks_ui(), "批准会真发微信，必须防连点");

        // 批准改字：trim 后写入 edited_text；参数键是 draft_id 绝不是 id。
        let edited = Cmd::BotApprove {
            draft_id: 43,
            edited_text: Some("  改过的回复正文  ".into()),
        };
        assert_eq!(
            op_json(edited),
            json!({"op": "bot_approve", "draft_id": 43, "edited_text": "改过的回复正文"})
        );
        for blank in [Some("".into()), Some("  \n\t ".into())] {
            let p = Cmd::BotApprove {
                draft_id: 44,
                edited_text: blank,
            }
            .params();
            assert_eq!(p.get("draft_id"), Some(&json!(44)));
            assert!(!p.contains_key("id"), "绝不能把 draft_id 写成 id: {p:?}");
            assert!(
                !p.contains_key("edited_text"),
                "纯空白 edited_text 必须省略而不是发给 engine: {p:?}"
            );
        }
    }

    #[test]
    fn config_save_carries_nonempty_base_rev_only() {
        let with_rev = Cmd::ConfigSave {
            text: "targets = []".into(),
            base_rev: Some("  hash-123  ".into()),
        };
        assert_eq!(with_rev.wire_op(), "config_set");
        assert_eq!(with_rev.params()["base_rev"], json!("hash-123"));
        assert_eq!(with_rev.params()["save"], json!(true));
        assert!(!with_rev.locks_ui());

        for blank in [None, Some(String::new()), Some("  ".into())] {
            let p = Cmd::ConfigSave {
                text: "targets = []".into(),
                base_rev: blank,
            }
            .params();
            assert!(!p.contains_key("base_rev"), "空 base_rev 不应写入: {p:?}");
        }
    }

    #[test]
    fn request_serializes_with_flattened_params_and_version() {
        let cmd = Cmd::Read {
            target: "小满".into(),
            limit: 30,
        };
        let req = Request {
            id: 7,
            v: PROTO_VERSION,
            op: cmd.op().to_string(),
            params: cmd.params(),
        };
        let value: Value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["id"], json!(7));
        assert_eq!(value["v"], json!(1));
        assert_eq!(value["op"], json!("read"));
        assert_eq!(value["target"], json!("小满"));
        assert!(value.get("params").is_none(), "参数必须 flatten: {value}");
    }

    // ── 假 engine ──
    //
    // 传输层现在是「单句柄 + 一把锁」：一个读线程轮询 has_data，
    // worker 线程发请求。假 engine 只要在同一管道上应答就行。

    fn unique_pipe_name(tag: &str) -> String {
        use std::sync::atomic::AtomicU32;
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        // 普通字符串要写 4 个反斜杠才等于 \\ 前缀；raw string + 拼接最不容易看花眼
        let prefix = r"\\.\pipe";
        format!("{prefix}\\{}-{tag}-{n}", std::process::id())
    }

    /// 假 engine：accept 一条连接，逐个应答请求，并主动推一条事件。
    ///
    /// 推送放在第一个请求之后：这时客户端的读线程已经起来了，
    /// 能验证「事件和响应从同一条连接上来，都要能正确分流」。
    fn fake_engine(name: String) {
        thread::spawn(move || {
            let Ok(server) = wxlink_ipc::pipe::PipeServer::bind_named(&name) else {
                return;
            };
            let Ok(mut conn) = server.accept() else {
                return;
            };
            let mut answered = 0usize;
            while let Ok(Some(text)) = conn.recv() {
                let id = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("id").and_then(Value::as_u64))
                    .unwrap_or(0);
                let resp = json!({
                    "id": id,
                    "ok": true,
                    "data": {"pong": true, "version": "0.1.0", "proto": 1, "uptime_secs": 42}
                });
                if conn.send(&resp.to_string()).is_err() {
                    break;
                }
                answered += 1;
                // 应答完第一个请求后，插一条事件 —— 这是真实 engine 的行为
                // （事件会插在响应中间），读线程必须按 id 分流。
                if answered == 1 {
                    let ev = json!({
                        "id": 0,
                        "event": "log",
                        "data": {"level": "info", "ts": 1731200000, "text": "来自假 engine"}
                    });
                    let _ = conn.send(&ev.to_string());
                }
            }
        });
    }

    fn wait_for<F>(rx: &Receiver<NetEvent>, deadline: Duration, mut pred: F) -> Option<NetEvent>
    where
        F: FnMut(&NetEvent) -> bool,
    {
        let start = std::time::Instant::now();
        while start.elapsed() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ev) => {
                    if pred(&ev) {
                        return Some(ev);
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }

    #[test]
    fn explicit_selection_requires_confirmation_before_connecting() {
        let dir = std::env::temp_dir().join(format!("GUI 目录 {}", std::process::id()));
        let args = ["--data-dir".into(), dir.display().to_string()];
        assert!(
            gui_selection(&args).is_ok(),
            "全新 --data-dir 允许首次启动自动初始化"
        );
        assert!(!dir.exists(), "gui_selection 本身只解析路径，不建目录");
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::create_dir(dir.join("data")).unwrap();
        let config = dir.join("config/bot-config.toml");
        std::fs::write(&config, b"# fixture").unwrap();
        for matched in [false, true] {
            let name = unique_pipe_name(if matched { "matching" } else { "mismatch" });
            let server = wxlink_ipc::pipe::PipeServer::bind_named(&name).unwrap();
            let selection = if matched {
                gui_selection(&args)
            } else {
                gui_selection(&[
                    "--config".into(),
                    config.display().to_string(),
                    args[0].clone(),
                    args[1].clone(),
                ])
            };
            let (handle, rx) = spawn_with(NetOptions {
                pipe_name: name,
                auto_launch: false,
                selection: Ok(selection.unwrap()),
                ..Default::default()
            });
            let mut conn = server.accept().unwrap();
            let request: Value = serde_json::from_str(&conn.recv().unwrap().unwrap()).unwrap();
            assert_eq!(request["op"], "ping");
            if matched {
                assert_eq!(request["expected_root"], json!(dir));
            } else {
                assert_eq!(
                    std::path::Path::new(request["expected_config"].as_str().unwrap()),
                    config
                );
                assert!(request.get("expected_root").is_none());
            }
            conn.send(
                &json!({"id":1,"ok":true,"data":{"pong":true,"proto":1,"paths_match":matched}})
                    .to_string(),
            )
            .unwrap();
            let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            if matched {
                assert!(matches!(event, NetEvent::Connected { .. }));
            } else {
                assert!(
                    matches!(event, NetEvent::Disconnected {reason} if reason.contains("其他配置"))
                );
            }
            handle.shutdown();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_connects_and_forwards_pushed_events() {
        let name = unique_pipe_name("basic");
        fake_engine(name.clone());

        let (handle, rx) = spawn_with(NetOptions {
            pipe_name: name,
            // 测试绝不能真的去 spawn engine —— 那会注入真实微信
            auto_launch: false,
            selection: Ok(wxlink_ipc::Selection::Legacy),
            retry_interval: Duration::from_millis(200),
            connect_wait_ms: 2000,
            on_event_wake: None,
        });

        let connected = wait_for(&rx, Duration::from_secs(6), |e| {
            matches!(e, NetEvent::Connected { .. })
        })
        .expect("6 秒内应当连上假 engine");
        match connected {
            NetEvent::Connected { version, proto } => {
                assert_eq!(version, "0.1.0");
                assert_eq!(proto, 1);
            }
            other => panic!("{other:?}"),
        }

        // 事件是 engine 主动推的，读线程必须能转上来
        let ev = wait_for(&rx, Duration::from_secs(6), |e| {
            matches!(e, NetEvent::Event { .. })
        })
        .expect("应当收到假 engine 推的事件");
        match ev {
            NetEvent::Event { name, data } => {
                assert_eq!(name, "log");
                assert_eq!(data["text"], json!("来自假 engine"));
            }
            other => panic!("{other:?}"),
        }

        handle.shutdown();
    }

    #[test]
    fn worker_handles_multiple_requests_on_one_connection() {
        // 这条守的是真实故障：用 try_clone 拆句柄时，第一个请求能回、
        // 第二个永久挂住。现在改成单句柄 + 锁，连发多个必须都通。
        let name = unique_pipe_name("multi");
        fake_engine(name.clone());

        let (handle, rx) = spawn_with(NetOptions {
            pipe_name: name,
            auto_launch: false,
            selection: Ok(wxlink_ipc::Selection::Legacy),
            retry_interval: Duration::from_millis(200),
            connect_wait_ms: 2000,
            on_event_wake: None,
        });
        wait_for(&rx, Duration::from_secs(6), |e| {
            matches!(e, NetEvent::Connected { .. })
        })
        .expect("应当连上假 engine");

        for id in [10u64, 11, 12, 13, 14] {
            assert!(handle.send(id, Cmd::Status));
            let resp = wait_for(
                &rx,
                Duration::from_secs(6),
                |e| matches!(e, NetEvent::Response { id: rid, .. } if *rid == id),
            )
            .unwrap_or_else(|| panic!("id={id} 没收到响应（这正是 try_clone 方案的故障现象）"));
            match resp {
                NetEvent::Response { ok, .. } => assert!(ok),
                other => panic!("{other:?}"),
            }
        }

        handle.shutdown();
    }

    #[test]
    fn worker_reports_disconnect_when_no_engine_is_listening() {
        let name = unique_pipe_name("nothing");
        let (handle, rx) = spawn_with(NetOptions {
            pipe_name: name,
            auto_launch: false,
            selection: Ok(wxlink_ipc::Selection::Legacy),
            retry_interval: Duration::from_millis(100),
            connect_wait_ms: 100,
            on_event_wake: None,
        });

        let failed = wait_for(&rx, Duration::from_secs(5), |e| {
            matches!(e, NetEvent::Disconnected { .. })
        })
        .expect("没有 engine 时必须报告未连接，而不是无声等待");
        match failed {
            NetEvent::Disconnected { reason } => {
                assert!(!reason.is_empty(), "原因不能是空字符串，界面要显示它");
            }
            other => panic!("{other:?}"),
        }

        handle.shutdown();
    }

    #[test]
    fn request_while_disconnected_gets_an_error_response_instead_of_hanging() {
        // UI 会为每个请求登记 id；没人回答的话对应按钮永远转圈
        let name = unique_pipe_name("offline");
        let (handle, rx) = spawn_with(NetOptions {
            pipe_name: name,
            auto_launch: false,
            selection: Ok(wxlink_ipc::Selection::Legacy),
            retry_interval: Duration::from_millis(100),
            connect_wait_ms: 100,
            on_event_wake: None,
        });

        assert!(handle.send(42, Cmd::Status));
        let resp = wait_for(
            &rx,
            Duration::from_secs(5),
            |e| matches!(e, NetEvent::Response { id, .. } if *id == 42),
        )
        .expect("断线时的请求必须立刻回错误，不能让 UI 干等");
        match resp {
            NetEvent::Response { ok, error, .. } => {
                assert!(!ok);
                assert_eq!(error.expect("要有错误码").code, "not_connected");
            }
            other => panic!("{other:?}"),
        }

        handle.shutdown();
    }

    // ── 真 engine 联调 ──
    //
    // 下面这些要求本机 wxlink-engine 在跑，所以 #[ignore]。
    // 用 cargo test -p wxlink-gui -- --ignored --test-threads=1 显式跑。
    //
    // 为什么非要有：前面所有测试用的都是我自己写的假 engine。假 engine
    // 是按我的理解造的，我理解错了它也跟着错，测试照样全绿。
    // 只有连真 engine 才能证明「我发的帧它认，它回的帧我认」。
    //
    // 这一步实测抓到过：浮点秒、嵌套 state、字符串 id 三处协议不一致，
    // 以及 try_clone 拆句柄导致第二个请求丢帧的传输层设计错误。

    fn live_connect() -> Option<(NetHandle, Receiver<NetEvent>)> {
        let (handle, rx) = spawn_with(NetOptions {
            auto_launch: false,
            retry_interval: Duration::from_millis(200),
            connect_wait_ms: 3000,
            ..Default::default()
        });
        let ev = wait_for(&rx, Duration::from_secs(12), |e| {
            matches!(
                e,
                NetEvent::Connected { .. } | NetEvent::Disconnected { .. }
            )
        })
        .expect("12 秒内应当有连接结果");
        match ev {
            NetEvent::Connected { .. } => Some((handle, rx)),
            NetEvent::Disconnected { reason } => {
                eprintln!("跳过：连不上 engine（{reason}）");
                handle.shutdown();
                None
            }
            other => panic!("{other:?}"),
        }
    }

    /// 发一个请求并等它的响应，期间收到的事件忽略。
    fn live_request(
        handle: &NetHandle,
        rx: &Receiver<NetEvent>,
        id: u64,
        cmd: Cmd,
        timeout: Duration,
    ) -> Value {
        assert!(handle.send(id, cmd));
        let resp = wait_for(
            rx,
            timeout,
            |e| matches!(e, NetEvent::Response { id: rid, .. } if *rid == id),
        )
        .unwrap_or_else(|| panic!("等 id={id} 的响应超时"));
        match resp {
            NetEvent::Response {
                ok, data, error, ..
            } => {
                assert!(ok, "id={id} 失败: {error:?}");
                data.expect("成功响应必须带 data")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    #[ignore = "需要本机 wxlink-engine 正在运行"]
    fn live_engine_handshake_and_status_roundtrip() {
        let Some((handle, rx)) = live_connect() else {
            return;
        };

        let data = live_request(&handle, &rx, 1, Cmd::Status, Duration::from_secs(10));
        let status: crate::dto::StatusData =
            serde_json::from_value(data).expect("真 engine 的 status 必须能按协议解析");
        eprintln!(
            "真实 engine：微信 running={} pid={:?} 内存 {:.1}MB，bot running={}，限流间隔 {} 秒",
            status.wechat.running,
            status.wechat.pid,
            status.wechat.memory_mb,
            status.bot.running,
            status
                .rate_limit
                .min_interval_secs
                .map(|v| v.to_string())
                .unwrap_or_else(|| "未配置".into())
        );
        assert!(status.wechat.running, "联调时微信应当在运行");
        assert!(status.wechat.pid.is_some(), "微信在运行就必须有 pid");
        assert!(
            status.rate_limit.min_interval_secs.is_none_or(|v| v > 0),
            "限流间隔若配置必须为正数"
        );

        handle.shutdown();
    }

    #[test]
    #[ignore = "会注入真实微信，仅手动联调时运行"]
    fn live_engine_sessions_then_read_on_same_connection() {
        // 本文件最重要的回归守卫。
        //
        // 它复现过一个真实故障：用 try_clone 拆句柄时，sessions 响应能收到，
        // 紧接着的 read 永远收不到（engine 侧根本没收到那个请求）。
        // 改成单句柄 + 锁之后消失。
        //
        // 所以这里刻意连续请求：先 sessions，再同一条连接上 read，
        // 最后再 status 一次确认连接没被大响应弄坏。
        let Some((handle, rx)) = live_connect() else {
            return;
        };

        let data = live_request(
            &handle,
            &rx,
            1,
            Cmd::Sessions {
                limit: 10,
                refresh: false,
            },
            Duration::from_secs(30),
        );
        let sessions: crate::dto::SessionsData =
            serde_json::from_value(data).expect("sessions 形状不对");
        eprintln!(
            "真实会话：{} 个，扫描 {} 张表，cached={}",
            sessions.sessions.len(),
            sessions.tables_scanned,
            sessions.cached
        );
        let Some(first) = sessions.sessions.first() else {
            eprintln!("跳过：这个微信里没有任何会话");
            handle.shutdown();
            return;
        };
        // 传 wxid：显示名可能重名，engine 会拒绝歧义目标
        let target = first.username.clone();
        for s in sessions.sessions.iter().take(3) {
            eprintln!("  {}（{}）· {} 条", s.title(), s.username, s.total);
            assert!(!s.table.is_empty(), "每个会话都必须有表名");
        }

        // 紧接着在同一连接上读消息 —— 这一步在旧方案下必然超时
        let data = live_request(
            &handle,
            &rx,
            2,
            Cmd::Read {
                target: target.clone(),
                limit: 20,
            },
            Duration::from_secs(30),
        );
        let read: crate::dto::ReadData = serde_json::from_value(data).expect("read 形状不对");
        eprintln!("读取 {target}：{} 条消息", read.messages.len());
        for m in read.messages.iter().take(3) {
            eprintln!("  [{}] {}", m.sender_label(), m.body());
        }

        // 气泡分组必须能处理真实消息序列
        let bubbles = crate::state::group_messages(&read.messages);
        assert_eq!(bubbles.len(), read.messages.len(), "每个气泡对应一条消息");
        let headers = bubbles.iter().filter(|b| b.show_header).count();
        assert!((1..=bubbles.len()).contains(&headers), "表头数量要合理");

        // read 之后再发一个请求，确认连接没被大响应弄坏
        let data = live_request(&handle, &rx, 3, Cmd::Status, Duration::from_secs(10));
        let status: crate::dto::StatusData =
            serde_json::from_value(data).expect("read 之后 status 仍应可解析");
        assert!(status.wechat.running);

        handle.shutdown();
    }
}

#[cfg(test)]
mod bot_models_cmd_tests {
    use super::Cmd;

    #[test]
    fn bot_models_cmd_op_and_params_shape() {
        let c = Cmd::BotModels {
            action: "list_models".into(),
            base_url: Some("http://127.0.0.1:11434/v1".into()),
            api_key: Some("ollama".into()),
        };
        assert_eq!(c.op(), "bot_models");
        let p = c.params();
        assert_eq!(p.get("action").unwrap(), "list_models");
        assert_eq!(p.get("base_url").unwrap(), "http://127.0.0.1:11434/v1");
        assert_eq!(p.get("api_key").unwrap(), "ollama");
        assert!(!c.writes_wechat());

        let b = Cmd::BotModels {
            action: "balance".into(),
            base_url: None,
            api_key: None,
        };
        let pb = b.params();
        assert_eq!(pb.get("action").unwrap(), "balance");
        assert!(pb.get("base_url").is_none());
    }
}

#[cfg(test)]
mod stop_engine_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use wxlink_ipc::pipe::PipeServer;

    #[test]
    fn shutdown_cmd_wire_shape_and_flags() {
        assert_eq!(Cmd::Shutdown.op(), "shutdown");
        assert!(Cmd::Shutdown.params().is_empty());
        assert!(!Cmd::Shutdown.writes_wechat());
        assert!(!Cmd::Shutdown.locks_ui());
    }

    #[test]
    fn manual_stop_engine_never_autoreconnects_until_user_reconnects() {
        let pipe = format!(
            r"\\.\pipe\wxlink-gui-stop-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let stop_srv = Arc::new(AtomicBool::new(false));
        let (accept_tx, accept_rx) = mpsc::channel::<u64>();
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

        let srv = PipeServer::bind_named(&pipe).expect("bind test pipe");
        let conn_rx = srv.accept_loop();
        let stop_srv_t = stop_srv.clone();
        let srv_thread = std::thread::Builder::new()
            .name("fake-engine-stop-test".into())
            .spawn(move || {
                let mut accepted: u64 = 0;
                while !stop_srv_t.load(Ordering::SeqCst) {
                    let conn = match conn_rx.recv_timeout(Duration::from_millis(80)) {
                        Ok(Ok(c)) => c,
                        Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    accepted += 1;
                    let _ = accept_tx.send(accepted);
                    let mut conn = conn;
                    loop {
                        if stop_srv_t.load(Ordering::SeqCst) {
                            drop(conn);
                            drop(srv);
                            return;
                        }
                        match conn.has_data() {
                            Ok(true) => {}
                            Ok(false) => {
                                thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            Err(_) => break,
                        }
                        let Ok(Some(text)) = conn.recv() else { break };
                        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                        let id = v.get("id").and_then(Value::as_u64).unwrap_or(0);
                        let op = v.get("op").and_then(Value::as_str).unwrap_or("");
                        if op == "shutdown" {
                            let resp = json!({"id": id, "ok": true, "data": {"ok": true, "stopping": true}});
                            let _ = conn.send(&resp.to_string());
                            let _ = shutdown_tx.send(());
                            // 回包后立刻关闭连接，模拟 engine 正常退出
                            break;
                        } else {
                            let resp = json!({
                                "id": id,
                                "ok": true,
                                "data": {"pong": true, "version": "0.1.0", "proto": PROTO_VERSION, "uptime_secs": 1}
                            });
                            if conn.send(&resp.to_string()).is_err() {
                                break;
                            }
                        }
                    }
                    drop(conn);
                }
                drop(srv);
            })
            .expect("spawn fake engine server");

        let opts = NetOptions {
            pipe_name: pipe.clone(),
            selection: Ok(wxlink_ipc::Selection::Legacy),
            auto_launch: false,
            retry_interval: Duration::from_millis(80),
            connect_wait_ms: 300,
            on_event_wake: None,
        };
        let (handle, evt_rx) = spawn_with(opts);
        assert_eq!(accept_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_connected = false;
        while Instant::now() < deadline {
            if let Ok(NetEvent::Connected { .. }) = evt_rx.recv_timeout(Duration::from_millis(100))
            {
                got_connected = true;
                break;
            }
        }
        assert!(got_connected, "应先完成握手连上假 engine");

        assert!(handle.send(42, Cmd::Shutdown));
        shutdown_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("假 engine 应收到 shutdown");
        let mut saw_resp42 = false;
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end && !saw_resp42 {
            if let Ok(NetEvent::Response {
                id: 42, ok: true, ..
            }) = evt_rx.recv_timeout(Duration::from_millis(100))
            {
                saw_resp42 = true;
            }
        }
        assert!(saw_resp42, "应收到 shutdown 正常响应");

        // 假 server 仍在同一管道名上监听：若 GUI 自动重连这里一定会立刻 accept 到新连接。
        thread::sleep(Duration::from_millis(800));
        assert!(
            accept_rx.try_recv().is_err(),
            "手动停止后绝不能自动重连/自动拉起 engine"
        );

        assert!(handle.send(43, Cmd::Status));
        let mut saw_not_conn = false;
        let end2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end2 && !saw_not_conn {
            if let Ok(NetEvent::Response {
                id: 43,
                ok: false,
                error: Some(e),
                ..
            }) = evt_rx.recv_timeout(Duration::from_millis(100))
            {
                if e.code == "not_connected" {
                    saw_not_conn = true;
                }
            }
        }
        assert!(saw_not_conn, "手动停止期间普通请求应立即回 not_connected");

        assert!(handle.reconnect());
        let accepted2 = accept_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("用户点重连后应重新连接 engine");
        assert_eq!(accepted2, 2);

        handle.shutdown();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = srv_thread.join();
    }
}
