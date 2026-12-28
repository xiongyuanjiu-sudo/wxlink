//! 控制协议：GUI \(\leftrightarrow\) engine、CLI \(\leftrightarrow\) engine 的消息类型。
//!
//! # 为什么要独立成 crate
//!
//! engine 和 gui 都必须能编译这个协议。如果放在其中一边，
//! 另一边就得依赖它，连带依赖 wxlink-core、windows、rusqlite 等等。
//! 协议本身**零依赖**，独立出来两边都干净。
//!
//! # 设计取舍
//!
//! ## 为什么不直接用 MCP 的 JSON-RPC 当控制协议
//!
//! MCP 是**面向 AI 客户端**的协议：工具名是自然语言描述、
//! 参数是松散的 JSON、错误码是字符串。
//!
//! GUI 需要的是**强类型**、编译期就能检查的接口。
//! 把 MCP 的工具表当 RPC 用，等于让 GUI 去拼 JSON 字符串，
//! 参数名写错要运行到那一行才发现。
//!
//! 但两者**不冲突**：engine 同时提供两种入口，
//! MCP 给 AI，Ctrl 给 GUI/CLI。底层调同一套 Engine 方法。
//!
//! ## 为什么请求是扁平结构
//!
//! ````json
//! { "id": 7, "op": "read", "target": "小满", "limit": 30 }
//! ````
//!
//! 而不是嵌套的 `{ "id": 7, "op": { "Read": { "target": ... } } }`。
//!
//! 扁平更省事：GUI 侧拼参数直观，日志可读性好。
//! 代价是 `op` 和参数同名时会冲突，所以 `op` 是保留字，
//! 参数名不得叫 `op`（有测试守着）。

use serde::{Deserialize, Serialize};

/// 控制协议版本。
///
/// # 为什么要有版本号
///
/// GUI 和 engine 是两个独立的 exe，用户可能只更新了其中一个。
/// 版本不一致时**必须明确报错**，而不是让 JSON 解析失败变成
/// 一句"无法解析响应"，那种错误没法排查。
pub const PROTO_VERSION: u32 = 1;

/// 事件报文的固定 id。
///
/// 请求 id 从 1 开始自增，**永远不用 0**。
/// 这样客户端分流只需要看 `id == 0`，不用检查 Option。
pub const EVENT_ID: u64 = 0;

pub use wxlink_common::defaults::*;

/// 一条控制请求。
///
/// 用 `#[serde(flatten)]` 把 op 和参数平铺到顶层。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    /// 请求序号，客户端自增。**不能是 0**（0 保留给事件）。
    pub id: u64,
    /// 协议版本。engine 会校验。
    pub v: u32,
    /// 操作名，见 [`Op`]。
    pub op: String,
    /// 操作参数。
    #[serde(default, flatten)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

impl Request {
    /// 用强类型参数构造扁平请求。
    ///
    /// # 为什么必须拒绝 `id` / `v` / `op` 参数名
    ///
    /// `#[serde(flatten)]` 在序列化时会把 `params` 的键直接写进顶层 JSON 对象。
    /// 如果参数 map 里也有 `"id"`，序列化结果会出现两个 `"id"` 键：
    /// 有的 JSON 解析器取第一个、有的取最后一个，后果是响应关联错请求、
    /// 或者草稿审批把请求序号当成了 `draft_id` 去发送。这里在构造期就拒绝。
    pub fn with_typed_params(
        id: u64,
        op: Op,
        params: &impl Serialize,
    ) -> Result<Self, serde_json::Error> {
        let value = serde_json::to_value(params)?;
        let params = match value {
            serde_json::Value::Object(map) => map,
            _ => {
                return Err(<serde_json::Error as serde::ser::Error>::custom(
                    "with_typed_params 只接受序列化为 JSON 对象的参数（struct 或 map）",
                ));
            }
        };
        for reserved in ["id", "v", "op"] {
            if params.contains_key(reserved) {
                return Err(<serde_json::Error as serde::ser::Error>::custom(
                    format!(
                        "参数名 `{reserved}` 与请求信封保留字段冲突，不能平铺到顶层（草稿编号请用 draft_id）"
                    ),
                ));
            }
        }
        Ok(Self {
            id,
            v: PROTO_VERSION,
            op: op.as_str().to_string(),
            params,
        })
    }

    /// 把平铺的 `params` 还原成强类型参数结构。
    pub fn decode_params<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        // 直接从键值迭代器反序列化，避免每次调用克隆整张 params Map 再建 Value DOM；
        // 各字段的值仍走 serde_json 的 `&Value` Deserializer，与 from_value 的字段语义一致。
        T::deserialize(serde::de::value::MapDeserializer::new(
            self.params.iter().map(|(k, v)| (k.as_str(), v)),
        ))
    }
}

/// 控制操作。
///
/// # 为什么用字符串而不是枚举标签
///
/// 加新操作时，旧版 GUI 收到不认识的 op 会得到
/// "未知操作: xxx"，而不是整个 JSON 解析失败。
/// 前者能继续用，后者直接连不上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// 健康检查。不注入、不碰微信，用来判断 engine 活着没。
    Ping,
    /// engine 与微信的整体状态。
    Status,
    /// 会话列表。带缓存。
    Sessions,
    /// 读某个会话的消息。
    Read,
    /// 按需读取单条消息的完整解析详情与本地媒体预览/路径（图片内存解密，文件/视频返回本机路径）。
    ReadMedia,
    /// 发消息。
    Send,
    /// 启动/停止自动回复。
    BotSet,
    /// 查自动回复状态。
    BotStatus,
    /// 按会话静音/恢复自动回复或清除人工接管暂停。
    BotMute,
    /// 沙盒试算自动回复（不发微信、不改心情账本）。
    BotTest,
    /// 查看/调整/重置好友心情与长期记忆（MoodBook）。
    BotMood,
    /// 列出草稿模式下的待审批回复。
    BotDrafts,
    /// 批准并发送一条待审批草稿。
    BotApprove,
    /// 丢弃一条待审批草稿。
    BotReject,
    /// 读配置。
    ConfigGet,
    /// 写配置（会先校验）。
    ConfigSet,
    /// 读取当前微信匹配 profile 文件的 `[recall]` 通道2 配置与文本（只读文件，不注入）。
    ProfileRecallGet,
    /// 校验/写入 profile `[recall]` 通道2 运行策略键（`save:false` 只校验，禁止改 RVA/偏移/verified/meta）。
    ProfileRecallSet,
    /// 启动/停止消息监控。
    WatchSet,
    /// 查监控状态。
    WatchStatus,
    /// 查询实时撤回留档记录（`mode=archive` 为路径 A 只读留档；`mode=external` 预留给路径 B 扩展）。
    Recalls,
    /// 搜索联系人/群。
    ///
    /// # 为什么需要单独一个 op
    ///
    /// 「按关键字找联系人」和「读某个会话」是两件事：
    /// 前者是模糊查询、目标是找到 wxid；后者是精确读取。
    /// 用 read 代替的话调用方得先知道对方的准确名字。
    Search,
    /// 列出某个库的表。
    Tables,
    /// 实时只读通讯录/好友分类目录（固定走零注入快照后端，不跟随实验读取开关）。
    Contacts,
    /// 实时只读朋友圈时间线（固定走零注入快照后端）。
    Moments,
    /// 实时只读收藏夹（固定走零注入快照后端）。
    Favorites,
    /// 实时只读指定群成员列表（固定走零注入快照后端）。
    GroupMembers,
    /// 导出明文库。
    Backup,
    /// 启动后台批量/多格式聊天记录导出任务（非阻塞，实时推送 export 事件）。
    ExportStart,
    /// 查询当前后台导出任务状态与进度。
    ExportStatus,
    /// 取消当前正在运行的后台导出任务。
    ExportCancel,
    /// 重新探测微信进程/版本护栏，并使只读解密快照缓存与会话缓存失效（自身不执行 SQL，不注入）。
    EngineRefresh,
    /// 在运行时切换实时读取后端（`readonly_snapshot` 解密快照 / `resident_payload` 注入读取实验）。
    /// 仅切换后端与可选常驻开关，不立即发起 SQL 或预热注入。
    ReadModeSet,
    /// 拉取模型目录（`/models`）或查询模型账户余额（`/user/balance`），不注入微信。
    BotModels,
    /// 优雅停止 engine 进程：校验可选 expected_pid / expected_root / expected_config 后置停机标志。
    Shutdown,
    /// 读取访问控制策略文件、各主体生效权限与近期审计（只读小文件，不走 SQL、不注入）。
    AccessPolicyGet,
    /// 校验或原子保存访问控制策略文件（需 `change_policy` 权限；`save:false` 只校验）。
    AccessPolicySet,
}

impl Op {
    /// 全部协议操作（顺序与枚举声明一致；新增变体必须同步补这里，穷尽测试会守）。
    pub const ALL: [Self; 37] = [
        Self::Ping,
        Self::Status,
        Self::Sessions,
        Self::Read,
        Self::ReadMedia,
        Self::Send,
        Self::BotSet,
        Self::BotStatus,
        Self::BotMute,
        Self::BotTest,
        Self::BotMood,
        Self::BotDrafts,
        Self::BotApprove,
        Self::BotReject,
        Self::ConfigGet,
        Self::ConfigSet,
        Self::ProfileRecallGet,
        Self::ProfileRecallSet,
        Self::WatchSet,
        Self::WatchStatus,
        Self::Recalls,
        Self::Search,
        Self::Tables,
        Self::Contacts,
        Self::Moments,
        Self::Favorites,
        Self::GroupMembers,
        Self::Backup,
        Self::ExportStart,
        Self::ExportStatus,
        Self::ExportCancel,
        Self::EngineRefresh,
        Self::ReadModeSet,
        Self::BotModels,
        Self::Shutdown,
        Self::AccessPolicyGet,
        Self::AccessPolicySet,
    ];

    /// 字符串形式（线上的样子）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Status => "status",
            Self::Sessions => "sessions",
            Self::Read => "read",
            Self::ReadMedia => "read_media",
            Self::Send => "send",
            Self::BotSet => "bot_set",
            Self::BotStatus => "bot_status",
            Self::BotMute => "bot_mute",
            Self::BotTest => "bot_test",
            Self::BotMood => "bot_mood",
            Self::BotDrafts => "bot_drafts",
            Self::BotApprove => "bot_approve",
            Self::BotReject => "bot_reject",
            Self::ConfigGet => "config_get",
            Self::ConfigSet => "config_set",
            Self::ProfileRecallGet => "profile_recall_get",
            Self::ProfileRecallSet => "profile_recall_set",
            Self::WatchSet => "watch_set",
            Self::WatchStatus => "watch_status",
            Self::Recalls => "recalls",
            Self::Search => "search",
            Self::Tables => "tables",
            Self::Contacts => "contacts",
            Self::Moments => "moments",
            Self::Favorites => "favorites",
            Self::GroupMembers => "group_members",
            Self::Backup => "backup",
            Self::ExportStart => "export_start",
            Self::ExportStatus => "export_status",
            Self::ExportCancel => "export_cancel",
            Self::EngineRefresh => "engine_refresh",
            Self::ReadModeSet => "read_mode_set",
            Self::BotModels => "bot_models",
            Self::Shutdown => "shutdown",
            Self::AccessPolicyGet => "access_policy_get",
            Self::AccessPolicySet => "access_policy_set",
        }
    }

    /// 从字符串解析。
    ///
    /// 返回 None 表示不认识的 op，调用方应当回
    /// "未知操作: xxx"，**不要**当成协议错误。
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ping" => Self::Ping,
            "status" => Self::Status,
            "sessions" => Self::Sessions,
            "read" => Self::Read,
            "read_media" => Self::ReadMedia,
            "send" => Self::Send,
            "bot_set" => Self::BotSet,
            "bot_status" => Self::BotStatus,
            "bot_mute" => Self::BotMute,
            "bot_test" => Self::BotTest,
            "bot_mood" => Self::BotMood,
            "bot_drafts" => Self::BotDrafts,
            "bot_approve" => Self::BotApprove,
            "bot_reject" => Self::BotReject,
            "config_get" => Self::ConfigGet,
            "config_set" => Self::ConfigSet,
            "profile_recall_get" => Self::ProfileRecallGet,
            "profile_recall_set" => Self::ProfileRecallSet,
            "watch_set" => Self::WatchSet,
            "watch_status" => Self::WatchStatus,
            "recalls" => Self::Recalls,
            "search" => Self::Search,
            "tables" => Self::Tables,
            "contacts" => Self::Contacts,
            "moments" => Self::Moments,
            "favorites" => Self::Favorites,
            "group_members" => Self::GroupMembers,
            "backup" => Self::Backup,
            "export_start" => Self::ExportStart,
            "export_status" => Self::ExportStatus,
            "export_cancel" => Self::ExportCancel,
            "engine_refresh" => Self::EngineRefresh,
            "read_mode_set" => Self::ReadModeSet,
            "bot_models" => Self::BotModels,
            "shutdown" => Self::Shutdown,
            "access_policy_get" => Self::AccessPolicyGet,
            "access_policy_set" => Self::AccessPolicySet,
            _ => return None,
        })
    }

    /// 这个操作是否会注入微信（即：慢，且必须串行）。
    ///
    /// # 为什么 GUI 需要知道
    ///
    /// GUI 要在点击时立刻禁用按钮并显示"处理中"，
    /// 否则用户会以为没反应，连点五次。
    /// 与 `dispatch.rs` / `Engine` 实际行为保持一致：
    /// 只有会读写微信数据库或发送消息的操作才真正注入。
    pub const fn injects(self) -> bool {
        matches!(
            self,
            Self::Sessions
                | Self::Read
                | Self::ReadMedia
                | Self::Send
                | Self::Search
                | Self::Tables
                | Self::Backup
                | Self::BotApprove
        )
    }

    /// 这个操作是否会向微信写入 / 发送消息（需要写权限治理）。
    ///
    /// # 为什么不直接复用 `injects()`
    ///
    /// 「注入/读库」和「向微信会话发消息」是两回事：`Read` / `Sessions` 读只读快照或读库，
    /// `Search` / `Tables` / `Backup` 即使涉及读库或导出文件，也不会替用户发微信消息。
    ///
    /// 当前只有：
    /// - [`Op::Send`]（`dry_run=false` 时调用 payload 发送；方法签名不带参数，
    ///   无法区分 `dry_run`，按能力的保守上界标为写入，调用方若要豁免需自行看参数）
    /// - [`Op::BotApprove`]（内部直接走 `Service::send` 把草稿发出去）
    ///
    /// 明确**不算**写入的：
    /// - `BotSet` / `ConfigSet`：只改运行时开关或配置文件，本调用本身不往微信写消息；
    ///   若治理层要约束「开启 live 自动回复」，那是单独的策略维度。
    /// - `BotMood` / `BotReject`：只写本地心情账本或丢弃本地草稿，不碰微信。
    /// - `ReadModeSet`：只切换读取后端引用与开关文件，明确不发起 SQL、不预热注入。
    pub const fn writes_wechat(self) -> bool {
        matches!(self, Self::Send | Self::BotApprove)
    }

    /// 客户端点击后可能耗时较久，建议显示忙碌状态并防连点。
    ///
    /// # 取舍标准：看「单次点击的用户等待感」，不看是否注入
    ///
    /// - **标 true**：
    ///   - `Send` / `BotApprove`：注入 + payload RPC 发送，还可能等发送限流窗口。
    ///   - `BotSet`：启动时要加载配置、连接消息来源、建 BotRuntime 并接管理监视线程。
    ///   - `BotTest`：要组装真实上下文，开启 LLM 时会同步等模型返回（秒级）。
    ///   - `Sessions` / `Read` / `Search` / `Tables`：可能触发快照解密或数据库查询。
    ///   - `Backup`：把库表导出落盘，数据量大时耗时数秒。
    ///   - `ConfigGet` / `ConfigSet`：除读写文件外还会 `resolve_config_names` 反查 wxid 显示名
    ///     （缓存未命中时会查库），属于用户点开配置页 / 点保存的操作。
    /// - **刻意标 false**：
    ///   - `Ping` / `Status` / `BotStatus` / `WatchStatus` / `ExportStatus`：状态轮询接口
    ///     （GUI 每秒刷状态灯），标 true 会让界面被后台轮询一直顶着「忙碌中」。
    ///   - `BotMute` / `BotMood` / `BotDrafts` / `BotReject` / `WatchSet`：内存状态修改
    ///     或很小的本地 JSON 读写，毫秒级完成。
    ///   - `ExportStart` / `ExportCancel`：前者只启动后台任务立即返回（进度走 `export` 事件
    ///     推送，防重由导出任务自身的 running 状态负责），后者只置取消标志。
    ///   - `EngineRefresh` / `ReadModeSet`：只枚举进程列表、读写开关文件和切换后端引用，
    ///     明确不执行 SQL、不注入，毫秒级返回。
    pub const fn is_long_running(self) -> bool {
        matches!(
            self,
            Self::Sessions
                | Self::Read
                | Self::ReadMedia
                | Self::Send
                | Self::BotSet
                | Self::BotTest
                | Self::BotApprove
                | Self::ConfigGet
                | Self::ConfigSet
                | Self::Search
                | Self::Tables
                | Self::Contacts
                | Self::Moments
                | Self::Favorites
                | Self::GroupMembers
                | Self::Backup
                | Self::BotModels
        )
    }

    /// 该操作对应的交互式访问控制能力（`wxlink_paths::access`）。
    ///
    /// 返回 `None` 的是存活/状态轮询与策略自查接口：无论策略怎么配都不拦截，
    /// 避免 GUI 每秒状态轮询在禁用某能力后刷爆审计或被自己的状态页锁死。
    /// `Send` 与 `ConfigSet` 虽有基础映射，但真正判定时还需结合参数
    /// （`Send` 的 `dry_run=true`、`ConfigSet` 的白名单/安全开关放宽检测），
    /// 调用方必须用参数感知的判定函数，不能只凭这里的返回值一刀切。
    pub const fn access_capability(self) -> Option<wxlink_paths::access::AccessCapability> {
        use wxlink_paths::access::AccessCapability as C;
        match self {
            Self::Sessions | Self::Read | Self::ReadMedia | Self::Recalls | Self::WatchSet => {
                Some(C::ReadChat)
            }
            Self::Search
            | Self::Tables
            | Self::Contacts
            | Self::Moments
            | Self::Favorites
            | Self::GroupMembers => Some(C::ReadContacts),
            Self::Backup | Self::ExportStart | Self::ExportCancel => Some(C::ExportData),
            Self::Send | Self::BotApprove => Some(C::SendMessage),
            Self::BotSet
            | Self::BotMute
            | Self::BotTest
            | Self::BotMood
            | Self::BotDrafts
            | Self::BotReject
            | Self::ConfigGet
            | Self::ConfigSet
            | Self::ProfileRecallSet
            | Self::BotModels => Some(C::ManageConfig),
            Self::AccessPolicySet => Some(C::ChangePolicy),
            Self::ReadModeSet => Some(C::InjectOps),
            Self::Shutdown => Some(C::ProcessControl),
            Self::Ping
            | Self::Status
            | Self::BotStatus
            | Self::WatchStatus
            | Self::ProfileRecallGet
            | Self::ExportStatus
            | Self::EngineRefresh
            | Self::AccessPolicyGet => None,
        }
    }
}

/// 一条响应。
///
/// id 与请求一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    /// true = 成功，data 有效；false = 失败，error 有效。
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
}

/// 结构化错误。
///
/// # 为什么要 code
///
/// GUI 要对不同错误做不同处理：
///
/// - not_running  -> 显示"请先启动微信"
/// - rate_limited -> 显示倒计时，不是报错弹窗
/// - not_allowed  -> 显示"不在白名单"
///
/// 只给一句 message 的话，GUI 只能原样显示，无法区分。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
    /// 多久后可以重试（毫秒）。0 = 别重试。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl ErrorInfo {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

impl Response {
    pub fn ok(id: u64, data: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(id: u64, e: ErrorInfo) -> Self {
        Self {
            id,
            ok: false,
            data: None,
            error: Some(e),
        }
    }
}

/// 服务端主动推送。
///
/// # 和 Response 的区别
///
/// Response 是"对某个请求的回答"，Event 是"我主动告诉你"。
/// 用同一个 id 字段区分：Event 的 id 恒为 [`EVENT_ID`]。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: u64,
    pub event: String,
    pub data: serde_json::Value,
}

impl Event {
    pub fn new(kind: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            id: EVENT_ID,
            event: kind.into(),
            data,
        }
    }
}

/// 事件名。
pub mod event {
    /// 收到新消息。
    pub const MESSAGE: &str = "message";
    /// engine / 微信 / bot 状态变化。
    pub const STATUS: &str = "status";
    /// 自动回复做出了一次决策（发没发、为什么跳过）。
    pub const DECISION: &str = "decision";
    /// 日志行。
    pub const LOG: &str = "log";
    /// 聊天记录后台导出进度 / 结果事件。
    pub const EXPORT: &str = "export";
}

/// 上行报文：响应或事件。
///
/// # 为什么不直接靠 untagged 解析
///
/// untagged 会**吞掉错误信息**：两个变体都不匹配时只报
/// "data did not match any variant"，看不出到底缺什么字段。
/// 先按 id 分流，解析失败就能指出具体是哪种报文出的问题。
#[derive(Debug, Clone)]
pub enum ServerMsg {
    /// 对请求的回答
    Response(Response),
    /// 主动推送
    Event(Event),
}

impl ServerMsg {
    /// 按 id 字段判断并解析。
    pub fn parse(text: &str) -> Result<Self, String> {
        // 常见报文直接流式反序列化一次，省去 Value DOM 与二次 from_value。
        // 只有与原分流条件严格等价的情况才提前返回：
        // - id != EVENT_ID 时原逻辑必走 Response 分支（多出的 event 字段两边同样忽略）；
        // - id == EVENT_ID 且 event 是非空字符串（Event 能解析成功则 event 必存在）才走 Event 分支。
        // id == 0 的 Response、非 0 id 的 Event、缺字段或重复键等边角一律回落原 Value 分支，
        // 保证「事件格式错误 / 响应格式错误 / 缺少 id 字段」文案与归类逐字不变。
        if let Ok(r) = serde_json::from_str::<Response>(text) {
            if r.id != EVENT_ID {
                return Ok(Self::Response(r));
            }
        }
        if let Ok(e) = serde_json::from_str::<Event>(text) {
            if e.id == EVENT_ID {
                return Ok(Self::Event(e));
            }
        }

        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("不是合法 JSON: {e}"))?;
        let id = v.get("id").and_then(|x| x.as_u64()).ok_or("缺少 id 字段")?;

        if id == EVENT_ID && v.get("event").is_some() {
            serde_json::from_value(v)
                .map(Self::Event)
                .map_err(|e| format!("事件格式错误: {e}"))
        } else {
            serde_json::from_value(v)
                .map(Self::Response)
                .map_err(|e| format!("响应格式错误: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn op_roundtrip() {
        assert_eq!(Op::ALL.len(), 37);
        for op in Op::ALL {
            assert_eq!(Op::parse(op.as_str()), Some(op), "{:?}", op);
        }
    }

    #[test]
    fn op_access_capability_mapping_is_explicit_and_complete() {
        use wxlink_paths::access::AccessCapability as C;
        let expected = [
            (Op::Ping, None),
            (Op::Status, None),
            (Op::Sessions, Some(C::ReadChat)),
            (Op::Read, Some(C::ReadChat)),
            (Op::ReadMedia, Some(C::ReadChat)),
            (Op::Send, Some(C::SendMessage)),
            (Op::BotSet, Some(C::ManageConfig)),
            (Op::BotStatus, None),
            (Op::BotMute, Some(C::ManageConfig)),
            (Op::BotTest, Some(C::ManageConfig)),
            (Op::BotMood, Some(C::ManageConfig)),
            (Op::BotDrafts, Some(C::ManageConfig)),
            (Op::BotApprove, Some(C::SendMessage)),
            (Op::BotReject, Some(C::ManageConfig)),
            (Op::ConfigGet, Some(C::ManageConfig)),
            (Op::ConfigSet, Some(C::ManageConfig)),
            (Op::ProfileRecallGet, None),
            (Op::ProfileRecallSet, Some(C::ManageConfig)),
            (Op::WatchSet, Some(C::ReadChat)),
            (Op::WatchStatus, None),
            (Op::Recalls, Some(C::ReadChat)),
            (Op::Search, Some(C::ReadContacts)),
            (Op::Tables, Some(C::ReadContacts)),
            (Op::Contacts, Some(C::ReadContacts)),
            (Op::Moments, Some(C::ReadContacts)),
            (Op::Favorites, Some(C::ReadContacts)),
            (Op::GroupMembers, Some(C::ReadContacts)),
            (Op::Backup, Some(C::ExportData)),
            (Op::ExportStart, Some(C::ExportData)),
            (Op::ExportStatus, None),
            (Op::ExportCancel, Some(C::ExportData)),
            (Op::EngineRefresh, None),
            (Op::ReadModeSet, Some(C::InjectOps)),
            (Op::BotModels, Some(C::ManageConfig)),
            (Op::Shutdown, Some(C::ProcessControl)),
            (Op::AccessPolicyGet, None),
            (Op::AccessPolicySet, Some(C::ChangePolicy)),
        ];
        assert_eq!(expected.len(), Op::ALL.len());
        for (op, cap) in expected {
            assert_eq!(op.access_capability(), cap, "{op:?} 访问能力映射不符");
        }
    }

    #[test]
    fn op_unknown_is_none_not_panic() {
        assert_eq!(Op::parse("frobnicate"), None);
        assert_eq!(Op::parse(""), None);
    }

    #[test]
    fn op_injects_classification() {
        for op in [
            Op::Ping,
            Op::Status,
            Op::BotSet,
            Op::BotStatus,
            Op::BotMute,
            Op::BotTest,
            Op::BotMood,
            Op::BotDrafts,
            Op::BotReject,
            Op::ConfigGet,
            Op::ConfigSet,
            Op::ProfileRecallGet,
            Op::ProfileRecallSet,
            Op::WatchSet,
            Op::WatchStatus,
            Op::Recalls,
            Op::ExportStart,
            Op::ExportStatus,
            Op::ExportCancel,
            Op::EngineRefresh,
            Op::ReadModeSet,
            Op::BotModels,
            Op::Shutdown,
            Op::Contacts,
            Op::Moments,
            Op::Favorites,
            Op::GroupMembers,
            Op::AccessPolicyGet,
            Op::AccessPolicySet,
        ] {
            assert!(!op.injects(), "{op:?} 不应标记为同步注入");
        }
        for op in [
            Op::Sessions,
            Op::Read,
            Op::ReadMedia,
            Op::Send,
            Op::Search,
            Op::Tables,
            Op::Backup,
            Op::BotApprove,
        ] {
            assert!(op.injects(), "{op:?} 应标记为同步注入");
        }
    }

    #[test]
    fn request_flattens_params() {
        let text = r#"{"id":7,"v":1,"op":"read","target":"小满","limit":30}"#;
        let req: Request = serde_json::from_str(text).expect("应能解析");
        assert_eq!(req.id, 7);
        assert_eq!(req.op, "read");
        assert_eq!(req.params.get("target").unwrap(), "小满");
        assert_eq!(req.params.get("limit").unwrap(), 30);
    }

    #[test]
    fn op_writes_wechat_classification() {
        let all = [
            (Op::Ping, false, false),
            (Op::Status, false, false),
            (Op::Sessions, false, true),
            (Op::Read, false, true),
            (Op::ReadMedia, false, true),
            (Op::Send, true, true),
            (Op::BotSet, false, true),
            (Op::BotStatus, false, false),
            (Op::BotMute, false, false),
            (Op::BotTest, false, true),
            (Op::BotMood, false, false),
            (Op::BotDrafts, false, false),
            (Op::BotApprove, true, true),
            (Op::BotReject, false, false),
            (Op::ConfigGet, false, true),
            (Op::ConfigSet, false, true),
            (Op::ProfileRecallGet, false, false),
            (Op::ProfileRecallSet, false, false),
            (Op::WatchSet, false, false),
            (Op::WatchStatus, false, false),
            (Op::Recalls, false, false),
            (Op::Search, false, true),
            (Op::Tables, false, true),
            (Op::Backup, false, true),
            (Op::ExportStart, false, false),
            (Op::ExportStatus, false, false),
            (Op::ExportCancel, false, false),
            (Op::EngineRefresh, false, false),
            (Op::ReadModeSet, false, false),
            (Op::BotModels, false, true),
            (Op::Shutdown, false, false),
            (Op::Contacts, false, true),
            (Op::Moments, false, true),
            (Op::Favorites, false, true),
            (Op::GroupMembers, false, true),
            (Op::AccessPolicyGet, false, false),
            (Op::AccessPolicySet, false, false),
        ];
        assert_eq!(all.len(), Op::ALL.len());
        for (op, writes, long_running) in all {
            assert_eq!(op.writes_wechat(), writes, "{op:?} writes_wechat 分类不对");
            assert_eq!(
                op.is_long_running(),
                long_running,
                "{op:?} is_long_running 分类不对"
            );
        }
        // 只读快照绝不能被标成写微信。
        assert!(!Op::Read.writes_wechat());
        assert!(!Op::Sessions.writes_wechat());
    }

    #[test]
    fn extended_read_ops_have_expected_wire_names_and_zero_injection_flags() {
        assert_eq!(PROTO_VERSION, 1, "追加式新 op 不升协议主版本");
        for (op, wire) in [
            (Op::Contacts, "contacts"),
            (Op::Moments, "moments"),
            (Op::Favorites, "favorites"),
            (Op::GroupMembers, "group_members"),
        ] {
            assert_eq!(op.as_str(), wire);
            assert_eq!(Op::parse(wire), Some(op));
            assert!(!op.injects(), "{wire} 固定走零注入快照");
            assert!(!op.writes_wechat(), "{wire} 不写微信");
            assert!(
                op.is_long_running(),
                "{wire} 冷快照可能耗时数秒，需防连点忙碌提示"
            );
        }
    }

    #[test]
    fn with_typed_params_flattens_and_roundtrips() {
        let params = crate::dto::BotApproveParams {
            draft_id: 123,
            edited_text: Some("改过的回复".into()),
        };
        let req = Request::with_typed_params(77, Op::BotApprove, &params).expect("构造应成功");
        assert_eq!(req.id, 77);
        assert_eq!(req.v, PROTO_VERSION);
        assert_eq!(req.op, "bot_approve");
        assert_eq!(req.params.get("draft_id"), Some(&json!(123)));
        assert!(!req.params.contains_key("id"));

        // 序列化后参数必须平铺在顶层，且只有信封那一个 id。
        let text = serde_json::to_string(&req).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["id"], 77);
        assert_eq!(v["draft_id"], 123);
        assert_eq!(v["op"], "bot_approve");
        assert!(v.get("params").is_none());

        // 反序列化回 Request 再 decode_params，字段完全一致。
        let decoded_req: Request =
            serde_json::from_str(&text).expect("线上 JSON 应能解析回 Request");
        let decoded: crate::dto::BotApproveParams =
            decoded_req.decode_params().expect("参数解码应成功");
        assert_eq!(decoded, params);

        // 可选字段为 None 时不塞进 map，decode_params 也能靠 serde(default) 读回 None。
        let minimal = crate::dto::BotApproveParams {
            draft_id: 8,
            edited_text: None,
        };
        let req2 = Request::with_typed_params(78, Op::BotApprove, &minimal).unwrap();
        assert!(!req2.params.contains_key("edited_text"));
        let back: crate::dto::BotApproveParams = req2.decode_params().unwrap();
        assert_eq!(back, minimal);
    }

    #[test]
    fn with_typed_params_rejects_reserved_keys_and_non_objects() {
        for reserved in ["id", "v", "op"] {
            let mut map = serde_json::Map::new();
            map.insert(reserved.to_string(), json!(999));
            map.insert("target".to_string(), json!("wxid_a"));
            let err = Request::with_typed_params(1, Op::Read, &map)
                .expect_err("保留字段必须被拒绝")
                .to_string();
            assert!(err.contains(reserved), "错误要点名冲突键: {err}");
            assert!(err.contains("保留"), "错误要说明是保留字段: {err}");
        }

        // 非 JSON 对象（数组、标量）不能平铺，直接报 serde_json 自定义错误。
        assert!(Request::with_typed_params(1, Op::Read, &vec![1, 2]).is_err());
        assert!(Request::with_typed_params(1, Op::Read, &42_u32).is_err());
        assert!(Request::with_typed_params(1, Op::Read, &"text").is_err());
    }

    #[test]
    fn event_id_is_zero_and_never_a_request() {
        assert_eq!(EVENT_ID, 0);
        let e = Event::new(event::MESSAGE, json!({"x": 1}));
        assert_eq!(e.id, EVENT_ID);
    }

    #[test]
    fn response_omits_none_fields() {
        let r = Response::ok(3, json!({"a": 1}));
        let s = serde_json::to_string(&r).unwrap();
        assert!(!s.contains("error"), "成功响应不该有 error 字段: {s}");
        assert!(s.contains("\"ok\":true"));

        let e = Response::err(4, ErrorInfo::new("not_running", "微信未运行"));
        let s = serde_json::to_string(&e).unwrap();
        assert!(!s.contains("\"data\""), "失败响应不该有 data 字段: {s}");
        assert!(s.contains("not_running"));
    }

    #[test]
    fn server_msg_distinguishes_event_by_id() {
        let resp = r#"{"id":5,"ok":true,"data":{}}"#;
        assert!(matches!(ServerMsg::parse(resp), Ok(ServerMsg::Response(_))));

        let ev = r#"{"id":0,"event":"message","data":{"text":"hi"}}"#;
        match ServerMsg::parse(ev) {
            Ok(ServerMsg::Event(e)) => {
                assert_eq!(e.event, "message");
                assert_eq!(e.data["text"], "hi");
            }
            other => panic!("应解析成事件，实际 {other:?}"),
        }
    }

    #[test]
    fn server_msg_parse_error_mentions_id() {
        let e = ServerMsg::parse(r#"{"ok":true}"#).unwrap_err();
        assert!(e.contains("id"), "错误要说清楚缺什么: {e}");
    }

    #[test]
    fn server_msg_parse_preserves_original_branch_semantics() {
        // 非 0 id 即使带 event 字段也走 Response 分支，不能误当事件收下。
        let non_zero_event = r#"{"id":5,"event":"message","data":{}}"#;
        let err = ServerMsg::parse(non_zero_event).unwrap_err();
        assert!(err.starts_with("响应格式错误:"), "实际错误: {err}");

        // id == 0 且 event 与 ok 同时存在时，原逻辑优先 Event。
        let both = r#"{"id":0,"ok":true,"event":"message","data":{}}"#;
        assert!(matches!(ServerMsg::parse(both), Ok(ServerMsg::Event(_))));

        // id == 0 无 event 字段时原逻辑走 Response 分支。
        let zero_resp = r#"{"id":0,"ok":true}"#;
        assert!(matches!(
            ServerMsg::parse(zero_resp),
            Ok(ServerMsg::Response(_))
        ));

        // event 显式为 null 时 event.is_some() 为真，原逻辑报「事件格式错误」。
        let null_ev = r#"{"id":0,"ok":true,"event":null}"#;
        let err = ServerMsg::parse(null_ev).unwrap_err();
        assert!(err.starts_with("事件格式错误:"), "实际错误: {err}");

        // id == 0 的 Event 缺 data 字段时报「事件格式错误」而不是吞成 Response。
        let no_data = r#"{"id":0,"event":"message"}"#;
        let err = ServerMsg::parse(no_data).unwrap_err();
        assert!(err.starts_with("事件格式错误:"), "实际错误: {err}");

        // 非字符串 id 与非法 JSON 保留原中文错误分支。
        assert_eq!(
            ServerMsg::parse(r#"{"id":"5","ok":true}"#).unwrap_err(),
            "缺少 id 字段"
        );
        assert!(ServerMsg::parse("{broken")
            .unwrap_err()
            .starts_with("不是合法 JSON:"));
    }

    #[test]
    fn decode_params_matches_from_value_for_strict_and_nested_dtos() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(deny_unknown_fields)]
        struct StrictParams {
            target: String,
            #[serde(default)]
            limit: usize,
            #[serde(default)]
            tags: Vec<String>,
            #[serde(default, deserialize_with = "opt_number_to_string")]
            key: Option<String>,
            meta: Option<serde_json::Value>,
        }

        fn opt_number_to_string<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<String>, D::Error> {
            let v = Option::<serde_json::Value>::deserialize(d)?;
            Ok(v.map(|x| x.to_string().trim_matches('"').to_string()))
        }

        let mut map = serde_json::Map::new();
        map.insert("target".into(), json!("wxid_a"));
        map.insert("tags".into(), json!(["a", "b"]));
        map.insert("key".into(), json!(42));
        map.insert("meta".into(), json!({"nested": [1, 2, 3]}));
        let req = Request {
            id: 1,
            v: PROTO_VERSION,
            op: "send".to_string(),
            params: map.clone(),
        };
        let via_map: StrictParams = req.decode_params().unwrap();
        let via_value: StrictParams =
            serde_json::from_value(serde_json::Value::Object(map)).unwrap();
        assert_eq!(via_map, via_value);

        // deny_unknown_fields 在 MapDeserializer 下同样拒绝多余字段。
        let mut bad_map = req.params.clone();
        bad_map.insert("extra_unknown".into(), json!(1));
        let bad_req = Request {
            id: 2,
            v: PROTO_VERSION,
            op: "send".to_string(),
            params: bad_map.clone(),
        };
        assert!(bad_req.decode_params::<StrictParams>().is_err());
        let via_value_bad =
            serde_json::from_value::<StrictParams>(serde_json::Value::Object(bad_map));
        assert!(via_value_bad.is_err());
    }

    #[test]
    fn error_info_roundtrip() {
        let e = ErrorInfo {
            code: "rate_limited".into(),
            message: "太快了".into(),
            retry_after_ms: Some(1500),
        };
        let s = serde_json::to_string(&e).unwrap();
        let back: ErrorInfo = serde_json::from_str(&s).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn retry_after_omitted_when_none() {
        let e = ErrorInfo::new("x", "y");
        let s = serde_json::to_string(&e).unwrap();
        assert!(!s.contains("retry_after_ms"), "None 不该序列化出来: {s}");
    }
}
