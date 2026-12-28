//! 协议数据形状：docs/GUI-PROTOCOL.md 的 Rust 映射。
//!
//! 业务 DTO 统一复用 [`wxlink_ipc::dto`] 作为单一真相源，不再在 GUI 内维护平行副本；
//! 本文件只补充 GUI 特有的汇总视图类型（如 `StatusData`、`SessionItem`、`MessageItem`）
//! 以及纯展示扩展 trait（`BotStatusExt`、`ContextUsageExt` 等）。

use serde::{Deserialize, Deserializer};

#[cfg(any(test, feature = "screenshot"))]
pub use wxlink_ipc::dto::DecisionFailureDto as DecisionFailure;
pub use wxlink_ipc::dto::{
    BotDraftsData, BotMoodData, BotMuteData, BotStatusDto as BotStatus, BotTestData,
    ContextUsageDto as ContextUsage, DecisionEventDto as DecisionEvent, DraftDto as DraftItem,
    LlmMetricsDto as LlmMetricsData, MessageEventDto as MessageEvent,
    WatchStatusDto as WatchStatus,
};
#[cfg(feature = "screenshot")]
pub use wxlink_ipc::dto::{
    BotGateInfo, ChatTurnPreviewDto as ChatTurnPreview, TakeoverItemDto as TakeoverItem,
};

/// 接受「整数或数字字符串」。
///
/// # 为什么需要
///
/// 协议文档里消息 id 是数字（`"id": 20245`），但真 engine 回的是字符串
/// （`"id": "4"`）—— 微信数据库里的 local_id 本来就是文本，engine 原样透传。
/// 转成 i64 之后 GUI 只用来做比较和调试，字符串里的数字完全够用。
fn int_from_number_or_string<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    })
}

/// 接受「数字（整数或浮点）或 null」，统一转成 Option<f64>。
///
/// # 为什么需要
///
/// JSON 里 `31` 是整数、`31.87` 是浮点，但两者语义上都是「秒数」。
/// 按 u64 解析时前者成功后者失败 —— 而这种失败会拖垮整个结构体。
///
/// 协议边界上的数值字段一律走这个，不要让「恰好是整数」成为隐性前提。
fn opt_f64_from_number<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    })
}

/// engine 对未就绪子系统会发显式 `null`（`#[serde(default)]` 救不了显式 null）：降级成默认值而不是拖垮整块 `status`。
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn f64_to_u64_rounded(v: f64) -> Option<u64> {
    if v.is_finite() && v >= 0.0 {
        Some(v.round() as u64)
    } else {
        None
    }
}

fn value_as_u64(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().and_then(f64_to_u64_rounded)),
        serde_json::Value::String(s) => {
            let t = s.trim();
            t.parse::<u64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().and_then(f64_to_u64_rounded))
        }
        _ => None,
    }
}

/// 秒数配置可能是整数、浮点、数字字符串或 null；局部宽容，避免一个小数让整份 `status` 全红。
fn opt_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value_as_u64(&value))
}

fn u64_lenient<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(opt_u64_lenient(deserializer)?.unwrap_or(0))
}

/// status 返回的微信进程状态。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct WechatStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub responding: bool,
    pub threads: u32,
    pub memory_mb: f64,
    pub process_count: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub version_dir: String,
}

/// 一个可执行 / 可注入物的就绪状态。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReadyStatus {
    pub path: String,
    pub ready: bool,
}

/// 引擎实时撤回留档记录（对应 `Op::Recalls` 返回与 `message` 事件 `recalled_original`）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RecallItem {
    pub server_id: String,
    pub tip_local_id: String,
    pub tip_text: String,
    pub session: String,
    pub sender: String,
    pub sender_wxid: String,
    pub orig_kind: String,
    pub orig_text: String,
    pub orig_local_id: String,
    pub orig_db: String,
    pub orig_created_at: i64,
    pub recalled_at: i64,
    pub source: String,
    pub orig_media_path: String,
    /// 加载/刷新时一次性缓存 `orig_media_path` 是否存在，避免渲染循环每帧触发 `is_file()` 系统调用。
    #[serde(skip)]
    pub has_media_file: bool,
}

impl RecallItem {
    pub fn refresh_media_exists(&mut self) {
        self.has_media_file = !self.orig_media_path.is_empty()
            && std::path::Path::new(&self.orig_media_path).is_file();
    }
}

/// 注入器状态（engine `status.injector`）。
///
/// `path` / `ready` 与 [`ReadyStatus`] 相同；额外带当前注入方式：
/// `mode` 是 `"standard"`（LoadLibrary）或 `"reflective"`（手工映射，不进模块表），
/// `mode_source` 说明值来自 `"env"`（环境变量覆盖）/ `"config"`（bot-config.toml）/
/// `"default"`。老版 engine 不返回这两个字段时按空串/默认处理。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct InjectorStatus {
    pub path: String,
    pub ready: bool,
    pub mode: String,
    pub mode_source: String,
}

impl InjectorStatus {
    /// 是否当前按反射加载注入。
    pub fn is_reflective(&self) -> bool {
        self.mode == "reflective"
    }

    /// 注入方式的中文标签（未知/空值按标准加载显示）。
    pub fn mode_label(&self) -> &'static str {
        if self.is_reflective() {
            "反射加载"
        } else {
            "标准加载"
        }
    }

    /// 来源的中文说明（老 engine 无此字段时返回空串，调用方不显示）。
    pub fn source_label(&self) -> &'static str {
        match self.mode_source.as_str() {
            "env" => "环境变量 WXLINK_INJECT_MODE",
            "config" => "配置文件 inject_mode",
            "default" => "默认",
            _ => "",
        }
    }
}

/// `LlmMetricsData`（复用 `wxlink_ipc::dto::LlmMetricsDto`）的界面展示扩展。
pub trait LlmMetricsExt {
    /// 输入 token 缓存命中率（百分比整数；`prompt_tokens == 0` 时返回 None）。
    fn cache_hit_percent(&self) -> Option<u64>;
    /// 紧凑 token 数展示（如 `1.2 万` 或 `850`），供顶栏菜单单行显示。
    fn total_tokens_short(&self) -> String;
}

impl LlmMetricsExt for LlmMetricsData {
    fn cache_hit_percent(&self) -> Option<u64> {
        if self.prompt_tokens == 0 {
            return None;
        }
        Some(((self.cache_hit_tokens as u128 * 100) / self.prompt_tokens as u128) as u64)
    }

    fn total_tokens_short(&self) -> String {
        let total = self.prompt_tokens + self.completion_tokens;
        if total >= 10_000 {
            format!("{:.1}万", total as f64 / 10_000.0)
        } else {
            total.to_string()
        }
    }
}

/// `DraftItem`（复用 `wxlink_ipc::dto::DraftDto`）的界面状态扩展。
pub trait DraftItemExt {
    /// engine 已在磁盘上原子认领为「正在发送」（防双批准的窗口期）。
    fn is_approving(&self) -> bool;
}

impl DraftItemExt for DraftItem {
    fn is_approving(&self) -> bool {
        self.status
            .as_deref()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("approving"))
    }
}

/// `ContextUsage`（复用 `wxlink_ipc::dto::ContextUsageDto`）的界面展示扩展。
pub trait ContextUsageExt {
    /// 一句话摘要，给顶栏 tooltip 用。
    fn summary(&self) -> String;
    /// 是否已经接近上限（界面要变色提醒）。
    fn near_limit(&self) -> bool;
}

impl ContextUsageExt for ContextUsage {
    fn summary(&self) -> String {
        let mut s = format!(
            "上下文 {} / {} token（{}%）",
            thousands(self.tokens),
            thousands(self.budget),
            self.percent
        );
        if self.compressed {
            s.push_str(&format!(
                "；原文 {} 条，压缩 {} 条，折叠 {} 条（截短 {} 条）",
                self.history_full,
                self.history_compressed,
                self.history_folded,
                self.history_truncated
            ));
        }
        s
    }

    fn near_limit(&self) -> bool {
        self.percent >= 80
    }
}

/// 12345 -> "12,345"
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `BotStatus`（复用 `wxlink_ipc::dto::BotStatusDto`）的界面状态扩展。
pub trait BotStatusExt {
    /// dry-run / live / 草稿模式的显示名。
    fn mode_label(&self) -> &'static str;
    /// 是否处于「有回复被 dry-run 拦下」的状态。
    fn has_suppressed_replies(&self) -> bool;
    /// LLM 配置说启用了，但实际没在工作。
    fn llm_broken(&self) -> bool;
    fn is_muted(&self, target: &str) -> bool;
    fn takeover_secs(&self, target: &str) -> Option<u64>;
}

impl BotStatusExt for BotStatus {
    fn mode_label(&self) -> &'static str {
        if self.draft_mode {
            "draft（待审批）"
        } else if self.live {
            "live"
        } else {
            "dry-run"
        }
    }

    fn has_suppressed_replies(&self) -> bool {
        !self.live && self.dry_runs > 0
    }

    fn llm_broken(&self) -> bool {
        self.llm_disabled_reason.is_some()
    }

    fn is_muted(&self, target: &str) -> bool {
        self.muted_targets.iter().any(|t| t == target)
    }

    fn takeover_secs(&self, target: &str) -> Option<u64> {
        self.takeovers
            .iter()
            .find(|t| t.target == target && t.remaining_secs > 0)
            .map(|t| t.remaining_secs)
    }
}

/// 限流配置的生效状态。
///
/// # 形状是平铺的，不要加嵌套
///
/// 配置（enabled / 间隔 / 上限）和运行时计数（已发几条、上次多久以前）
/// 全在同一层。曾经 engine 把计数包进 `rate_limit.state` 子对象，
/// 而文档写的是平铺 —— 结果 GUI 严格按文档解析，连上真 engine 第一帧
/// 就整块状态灯失效。
///
/// 所以这里**不写兼容层**：如果 engine 又改成嵌套形状，
/// 用测试让它立刻红，而不是被静默容忍。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RateLimitStatus {
    pub enabled: bool,
    /// 未配置该项限流时 engine 发 null（不是缺键，`#[serde(default)]` 救不了 null，必须是 Option）。
    #[serde(default, deserialize_with = "opt_u64_lenient")]
    pub min_interval_secs: Option<u64>,
    /// 未配置单目标窗口上限时同样发 null；只配了静音时段或全局上限时 enabled 也可能为 true。
    pub per_target_max: Option<u32>,
    /// 全局窗口上限。engine 可能不返回（配置里没写），所以是 Option。
    pub global_max: Option<u32>,
    #[serde(default, deserialize_with = "u64_lenient")]
    pub per_secs: u64,
    /// 静音时段配置。GUI 只显示不改，形状原样透传。
    pub quiet_hours: Option<serde_json::Value>,
    /// 非 null 表示 rate-limit.toml 解析失败、当前完全不限流。
    /// GUI 必须把这个显示出来 —— 用户以为有保护、实际没有，等账号
    /// 被判成机器人就晚了。
    pub load_error: Option<String>,
    /// 上次发送距今多少秒。
    ///
    /// # 为什么是 f64 而不是 u64
    ///
    /// engine 那边底层就是浮点（"31.87 秒前"）。我一开始按 u64 解析，
    /// 结果**发过一条消息之后**这个字段变成浮点数，整个 StatusData
    /// 解析失败 —— 顶栏全变成默认值（微信未运行、注入未就绪、限流关闭），
    /// 界面看起来像程序坏了。
    ///
    /// 更要命的是它平时是 null（没发过消息），Option<u64> 能接受，
    /// 所以第一次运行永远看不到这个 bug。
    ///
    /// engine 侧已经把值 round 成整数了，但客户端**不能依赖**这一点：
    /// 老版本 engine 还是会发浮点。这里是协议边界，必须宽容。
    #[serde(deserialize_with = "opt_f64_from_number")]
    pub last_send_ago_secs: Option<f64>,
    pub global_recent: u32,
    pub targets_tracked: u32,
    pub state_path: String,
}

/// status 的完整返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct StatusData {
    #[serde(default, deserialize_with = "null_as_default")]
    pub wechat: WechatStatus,
    #[serde(default, deserialize_with = "null_as_default")]
    pub payload: ReadyStatus,
    #[serde(default, deserialize_with = "null_as_default")]
    pub injector: InjectorStatus,
    #[serde(default, deserialize_with = "null_as_default")]
    pub bot: BotStatus,
    #[serde(default, deserialize_with = "null_as_default")]
    pub watch: WatchStatus,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rate_limit: RateLimitStatus,
    pub sessions_cached: bool,
    pub sessions_age_secs: Option<u64>,
    /// 当前连着 engine 的客户端数。GUI 不显示，但解析要能吃下。
    pub clients: Option<u32>,
    /// 读微信进程信息时的错误（微信没开时会有值）。
    pub wechat_error: Option<String>,
    /// LLM 调用配额用量。
    ///
    /// # 为什么默认空
    ///
    /// 老版本 engine 不返回这个字段。用 Option 让新版 GUI 能连旧 engine，
    /// 而不是整个 status 解析失败 —— 那样界面会全空。
    pub llm_quota: Option<LlmQuota>,
    /// 常驻注入状态。
    ///
    /// # 为什么是 Option
    ///
    /// 老版本 engine 不返回这个字段。用 Option 让新版 GUI 能连旧 engine，
    /// 而不是整个 status 解析失败 —— 那样界面会全空。
    /// 和 `llm_quota` 同一个理由。
    pub resident: Option<ResidentStatus>,
    /// 当前实时读取后端（`readonly_snapshot` 解密快照 / `payload_resident_experimental` 注入实验）。
    /// 老 engine 不返回该字段时默认空 mode（界面按未知/兼容提示处理）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub read: ReadStatus,
    /// 版本护栏状态（只读解析，用于读取控制面板展示版本与 profile 校验结果）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub dll_guard: DllGuardStatus,
}

/// `status.read`（engine 实时读取路径）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReadStatus {
    pub mode: String,
    pub injects: bool,
    pub stats: Option<serde_json::Value>,
    pub available_modes: Vec<String>,
    pub resident_enabled: Option<bool>,
}

impl ReadStatus {
    pub fn is_snapshot(&self) -> bool {
        self.mode.is_empty() || self.mode == "readonly_snapshot"
    }

    pub fn is_inject_experimental(&self) -> bool {
        self.mode == "payload_resident_experimental"
    }

    pub fn short_label(&self) -> &'static str {
        if self.is_inject_experimental() {
            "注入读取"
        } else {
            "解密读取"
        }
    }
}

/// `status.dll_guard` 中面板关心的字段（其余字段宽容忽略）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct DllGuardStatus {
    pub paused: bool,
    pub code: Option<String>,
    pub reason: Option<String>,
    pub guidance: Option<String>,
    pub profile: Option<GuardProfile>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct GuardProfile {
    pub version: String,
    pub verified: bool,
    pub send_ready: bool,
}

/// 常驻注入状态（engine `status.resident`）。
///
/// # 为什么要显示这个
///
/// 常驻把「每次操作注入一次」变成「整个进程注入一次」。
/// 用户需要能一眼看出当前是哪一种，否则：
/// - 开了常驻但没生效 -> 以为在省注入，实际没有
/// - 关着常驻却以为是常驻 -> 排查时方向完全错
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ResidentStatus {
    /// 用户意图（配置里的 `resident` 开关）
    pub enabled: bool,
    /// DLL 是否真的在跑（心跳新鲜度）
    pub alive: bool,
    /// 进程里当前驻留实例的加载方式（`"standard"` / `"reflective"`；null 或缺失 = 没有常驻实例）
    pub instance_mode: Option<String>,
    /// engine 生成的一句话结论，GUI 直接显示
    pub state: String,
}

impl ResidentStatus {
    /// 当前驻留实例的加载方式中文标签（无实例或未知返回 None）。
    pub fn instance_mode_label(&self) -> Option<&'static str> {
        match self.instance_mode.as_deref() {
            Some("reflective") => Some("反射加载"),
            Some("standard") => Some("标准加载"),
            _ => None,
        }
    }
}

/// LLM 调用配额用量。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct LlmQuota {
    pub enabled: bool,
    pub calls_this_hour: u32,
    pub hour_limit: u32,
    pub calls_today: u32,
    pub day_limit: u32,
    pub cost_today: f64,
    pub cost_limit: f64,
}

impl LlmQuota {
    /// 顶栏上的一行摘要。
    ///
    /// # 为什么带上花费
    ///
    /// 用户最关心的是「花了多少钱」。只显示调用次数不够 ——
    /// 10 次长对话可能比 100 次短对话还贵。
    pub fn summary(&self) -> String {
        if !self.enabled {
            return "LLM 配额已关闭".to_string();
        }
        format!(
            "LLM {}/{} 次 · {:.2}/{:.0} 元",
            self.calls_today, self.day_limit, self.cost_today, self.cost_limit
        )
    }

    /// 是否已经接近上限（按次数或花费算）。
    ///
    /// 达到 80% 就该提醒 —— 等到用满就来不及了。
    pub fn is_near_limit(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let day_ratio = if self.day_limit > 0 {
            self.calls_today as f64 / self.day_limit as f64
        } else {
            0.0
        };
        let cost_ratio = if self.cost_limit > 0.0 {
            self.cost_today / self.cost_limit
        } else {
            0.0
        };
        day_ratio >= 0.8 || cost_ratio >= 0.8
    }
}

/// 会话列表里的一项。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionItem {
    pub username: String,
    pub display: String,
    pub is_group: bool,
    pub table: String,
    pub last_time: i64,
    /// -1 表示从没说过话。
    pub idle_seconds: i64,
    pub total: u64,
    pub dbs: Vec<String>,
}

impl SessionItem {
    /// 列表里显示的名字。
    ///
    /// display 为空的情况真实存在：contact 表里没这个人（被删好友、
    /// 群里的陌生人），此时退回 wxid，总比显示一个空白行好。
    pub fn title(&self) -> &str {
        if self.display.is_empty() {
            &self.username
        } else {
            &self.display
        }
    }

    /// 选择器里的副标题。
    ///
    /// # 为什么和配置列表的显示不同
    ///
    /// 会话列表里用户已经知道自己在看什么，不需要 wxid 占地方。
    /// 但**选人加白名单时必须看到 wxid** —— 那正是要填进配置的值，
    /// 看不见就没法确认选对了人。
    pub fn subtitle_for_picker(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.is_group {
            parts.push("群");
        }
        if !self.username.is_empty() && self.username != self.title() {
            parts.push(&self.username);
        }
        let mut s = parts.join(" · ");
        if self.total > 0 {
            if !s.is_empty() {
                s.push_str(" · ");
            }
            s.push_str(&format!("{} 条", self.total));
        }
        s
    }
}

/// sessions 的返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionsData {
    pub cached: bool,
    pub age_secs: Option<u64>,
    pub cost_ms: Option<u64>,
    pub count: u32,
    pub tables_scanned: u32,
    /// 真 engine 会带：这次扫描关闭了哪些数据库文件。GUI 不显示，
    /// 但解析要能吃下（否则整条响应解析失败）。
    pub closed_dbs: Vec<String>,
    pub sessions: Vec<SessionItem>,
}

/// 判断字符串是否其实是机器 ID / 占位串（`wxid_` / `gh_` / `@chatroom` / `@openim` / 系统内置账号 / `id=`）。
///
/// 只用于显示名过滤（不把机器串当昵称展示），内部含 trim；不用于发送路由。
pub fn looks_like_wxid(s: &str) -> bool {
    wxlink_message::is_opaque_id_label(s)
}

/// 一条消息。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct MessageItem {
    /// 微信的 local_id。真 engine 发字符串，文档写数字 —— 两种都收。
    #[serde(deserialize_with = "int_from_number_or_string")]
    pub id: i64,
    pub time: i64,
    /// 微信的消息类型。
    ///
    /// # 为什么是 u64 不是 u32
    ///
    /// 常见类型是 1（文本）、3（图片）、49（引用/链接）这些小数字，
    /// 但真机上见过 244813135921 这种 —— 加密或复合消息会把高位也用上。
    /// 按 u32 解会让整条 read 响应直接失败（一个畸形 type 毁掉整个会话）。
    /// 反正这个字段只用来判断「是不是系统提示」，宽度没成本。
    #[serde(rename = "type")]
    pub type_id: u64,
    pub type_name: String,
    pub kind: String,
    pub text: String,
    pub is_self: bool,
    pub sender_id: String,
    /// 发送者真实 wxid（由 engine 在 read/message 事件里附带）。
    pub sender_wxid: Option<String>,
    /// 自己发的恒为「我」，对方是解析出来的昵称 —— 直接显示，别自己判断。
    pub sender: String,
    pub group_sender: Option<String>,
    pub db: String,
    #[serde(default)]
    pub quote_text: Option<String>,
    pub parse_error: Option<String>,
}

impl MessageItem {
    /// 气泡上方显示的发送者名。
    ///
    /// - 自己发的恒为「我」
    /// - engine 的 `read` / `message` 事件会把群成员和单聊发送者的显示名放进 `sender`，
    ///   而把群消息原始前缀（通常是 `wxid_xxx`）放进 `group_sender`；
    ///   因此**绝不能把原始 `wxid` 类型的 `group_sender` 覆盖掉已解析好的 `sender` 昵称**
    /// - 仅当 `group_sender` 本身是非 wxid 的昵称（例如测试或自定义源）且有值时才优先取它
    pub fn sender_label(&self) -> &str {
        if self.is_self || self.sender == "我" {
            return "我";
        }
        if let Some(g) = self.group_sender.as_deref() {
            let trimmed = g.trim();
            if !trimmed.is_empty() && !looks_like_wxid(trimmed) {
                return trimmed;
            }
        }
        if !self.sender.is_empty() {
            return &self.sender;
        }
        if let Some(g) = self.group_sender.as_deref() {
            let trimmed = g.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
        "对方"
    }

    /// 右键菜单「复制发送者 wxid」使用的真实 wxid（绝不把行号 sender_id 当成 wxid）。
    pub fn sender_wxid_for_copy(&self) -> Option<&str> {
        if let Some(w) = self
            .sender_wxid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(w);
        }
        self.group_sender
            .as_deref()
            .map(str::trim)
            // 这里取的是真实路由 wxid，不能用显示过滤的 is_opaque_id_label（它认 id= 占位串）。
            .filter(|s| wxlink_message::is_wechat_username(s))
    }

    /// 是否应作为居中的系统/提示条渲染（含 10000、10002、撤回、拍一拍）。
    pub fn is_system_message(&self) -> bool {
        let base = wxlink_message::msgtype::decode(self.type_id as i64).base;
        base == 10_000
            || base == 10_002
            || matches!(self.kind.as_str(), "system" | "revoke" | "pat")
    }

    /// 将 `kind` 或复合 `type_id` 统一映射为中文消息类型名。
    pub fn resolved_kind_label(&self) -> String {
        let from_kind = kind_zh_label(&self.kind);
        if !from_kind.is_empty() {
            return from_kind.to_string();
        }
        let decoded = wxlink_message::msgtype::decode(self.type_id as i64);
        if decoded.base == 49 && decoded.sub != 0 {
            let sub_key = wxlink_message::msgtype::app_sub_name(decoded.sub);
            let sub_zh = kind_zh_label(sub_key);
            if !sub_zh.is_empty() {
                return sub_zh.to_string();
            }
        }
        let base_key = wxlink_message::msgtype::base_name(decoded.base);
        let base_zh = kind_zh_label(base_key);
        if !base_zh.is_empty() {
            return base_zh.to_string();
        }
        if !self.type_name.is_empty() {
            return self.type_name.clone();
        }
        if !self.kind.is_empty() && self.kind != "unknown" {
            return self.kind.clone();
        }
        "消息".to_string()
    }

    /// 气泡里实际显示的文字。
    ///
    /// 非文本消息（图片、表情、系统提示）没有 text，只给中文类型名。
    pub fn body(&self) -> String {
        if !self.text.is_empty() {
            return self.text.clone();
        }
        let label = self.resolved_kind_label();
        if let Some(err) = self.parse_error.as_deref() {
            return format!("[{} 解析失败: {}]", label, err);
        }
        format!("[{}]", label)
    }
}

/// 覆盖 `wxlink-message::msgtype` 全部基础类型与应用消息子类型的中文标签。
pub fn kind_zh_label(kind: &str) -> &'static str {
    match kind {
        "text" => "文本",
        "image" => "图片",
        "video" => "视频",
        "video_link" => "视频链接",
        "voice" => "语音",
        "voice_remind" => "语音提醒",
        "emoji" | "wxlink_emoji" => "表情",
        "file" => "文件",
        "link" | "wxlink" => "链接",
        "music" => "音乐",
        "location" => "位置",
        "card" => "名片",
        "quote" => "引用",
        "chat_record" => "聊天记录",
        "miniprogram" | "miniprogram_h5" | "miniprogram_video" | "miniprogram_finder"
        | "miniprogram_card" | "miniprogram_shop" | "miniprogram_notice" => "小程序",
        "redpacket" | "redpacket_cover" | "redpacket_exclusive" => "红包",
        "funds" => "转账",
        "revoke" => "撤回",
        "pat" => "拍一拍",
        "system" => "系统消息",
        "voip" => "音视频通话",
        "friend_request" => "好友验证",
        "finder_feed" => "视频号",
        "live" => "直播",
        "sns_video" => "动态视频",
        "group_invite" => "群聊邀请",
        "note" => "笔记",
        "collect" => "收藏",
        "pushmail" => "邮件提醒",
        "product" | "product_pin" | "product_view" => "商品",
        "wxphoto" => "照片",
        "postage_stamp" => "邮票",
        "app" | "app_other" | "misc" => "应用消息",
        _ => "",
    }
}

/// read 的返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReadData {
    pub target: String,
    pub wxid: String,
    pub count: u32,
    pub messages: Vec<MessageItem>,
}

/// `DecisionEvent`（复用 `wxlink_ipc::dto::DecisionEventDto`）的界面展示扩展。
pub trait DecisionEventExt {
    fn is_model_failure_skip(&self) -> bool;
    fn is_error_like(&self) -> bool;
    fn badge(&self) -> String;
    fn log_detail(&self) -> String;
}

impl DecisionEventExt for DecisionEvent {
    fn is_model_failure_skip(&self) -> bool {
        self.action.as_deref() == Some("skipped")
            && (self.failure.is_some()
                || self
                    .reason
                    .as_deref()
                    .is_some_and(|r| r.trim_start().starts_with("模型调用失败")))
    }

    fn is_error_like(&self) -> bool {
        self.action.as_deref() == Some("failed") || self.is_model_failure_skip()
    }

    fn badge(&self) -> String {
        let src_str = self.source.as_deref().unwrap_or("");
        let source = match src_str {
            "llm" => "LLM",
            "exact" => "精确匹配",
            "contains" => "包含匹配",
            "regex" => "正则匹配",
            "command" => "指令",
            "fallback" => "兜底",
            "none" => "无来源",
            "" => "未知来源",
            other => other,
        };
        match (self.action.as_deref().unwrap_or(""), self.llm_ms) {
            ("replied", Some(ms)) if src_str == "llm" => {
                format!("自动回复 · {source} {}", crate::fmt::format_duration_ms(ms))
            }
            ("replied", _) => format!("自动回复 · {source}"),
            ("dry_run", _) => format!("本来要回（dry-run 未发）· {source}"),
            ("drafted", _) => format!("待审批 · {source}"),
            ("rejected", _) => "草稿已拒绝".to_string(),
            ("failed", _) => {
                if matches!(src_str, "none" | "") {
                    with_reason_badge("自动回复失败", self.reason.as_deref())
                } else {
                    format!("自动回复失败 · {source}")
                }
            }
            ("skipped", _) => {
                if self.is_model_failure_skip() {
                    "模型调用失败 · 本轮未回复".to_string()
                } else {
                    with_reason_badge("已跳过", self.reason.as_deref())
                }
            }
            _ => with_reason_badge("已跳过", self.reason.as_deref()),
        }
    }

    fn log_detail(&self) -> String {
        let base = self.badge();
        let mut extra: Vec<String> = Vec::new();
        if let Some(r) = self
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !base.contains(r) {
                if self.is_model_failure_skip() {
                    extra.push(r.to_string());
                } else {
                    extra.push(format!("原因：{r}"));
                }
            }
        }
        if let Some(f) = self.failure.as_ref() {
            let fm = f.message.trim();
            let already_in_reason = self.reason.as_deref().is_some_and(|r| r.contains(fm));
            if !fm.is_empty() && !base.contains(fm) && !already_in_reason {
                extra.push(format!("失败详情：{fm}"));
            }
        }
        if extra.is_empty() {
            base
        } else {
            format!("{base}（{}）", extra.join("；"))
        }
    }
}

/// 胶囊直接带原因摘要（限长防撑宽聊天气泡，全文由悬停提示和日志兜底）。
fn with_reason_badge(prefix: &str, reason: Option<&str>) -> String {
    const MAX_REASON_CHARS: usize = 40;
    let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) else {
        return prefix.to_string();
    };
    let mut chars = r.chars();
    let head: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}：{head}…")
    } else {
        format!("{prefix}：{head}")
    }
}

/// log 事件。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogEvent {
    pub level: String,
    pub ts: i64,
    pub text: String,
}

/// send 的返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct SendData {
    pub target: String,
    pub wxid: String,
    pub seq: Option<i64>,
    pub text: String,
    pub dry_run: bool,
}

fn deserialize_shards_count<'de, D>(de: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    match v {
        serde_json::Value::Number(n) => Ok(n.as_u64().unwrap_or(0) as usize),
        serde_json::Value::Array(a) => Ok(a.len()),
        _ => Ok(0),
    }
}

/// backup 的返回（导出会话/单表到明文 SQLite 库或多格式快照）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackupData {
    pub table: String,
    pub rows: u64,
    #[serde(deserialize_with = "deserialize_shards_count")]
    pub shards: usize,
    pub bytes: u64,
    pub seconds: f64,
    pub out_path: String,
    pub format: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExportTargetOutcomeDto {
    pub target: String,
    pub wxid: String,
    pub display_name: String,
    pub format: String,
    pub out_path: String,
    pub rows: usize,
    pub new_rows: usize,
    pub media_ok: usize,
    pub media_missing: usize,
    pub media_v2_missing: usize,
    pub incremental_skipped: usize,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExportJobReportDto {
    pub targets: Vec<ExportTargetOutcomeDto>,
    pub total_rows: usize,
    pub seconds: f64,
    pub canceled: bool,
    pub errors: Vec<String>,
}

/// export_start 返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExportStartData {
    pub ok: bool,
    pub running: bool,
    pub job_id: u64,
}

/// export_cancel 返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExportCancelData {
    pub ok: bool,
    pub canceling: bool,
}

/// `export` 推送事件 & `export_status` 响应。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ExportEvent {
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
    pub last_report: Option<ExportJobReportDto>,
    pub last_error: Option<String>,
}

/// config_get / config_set 的返回。
///
/// # 为什么校验失败也是 ok:true
///
/// 「配置里有错」是一个**正常的业务结果**，不是协议错误。engine 照常
/// 返回 200 意义上的成功，只是 valid=false + problems 里有内容。
///
/// 如果做成 ok:false，GUI 的通用错误分支会把 problems 数组丢掉，
/// 只剩一句「config_set 失败：配置有问题」—— 用户根本不知道哪里有问题。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConfigData {
    pub ok: bool,
    /// 配置文件的绝对路径。
    pub path: String,
    /// TOML 原文。校验失败时也会有（正是用户需要看到并修改的那份）。
    pub text: String,
    /// engine 的完整校验结论。
    pub valid: bool,
    /// 逐条问题。valid=true 时为空。
    pub problems: Vec<String>,
    /// 只有 valid=true 时才有值：engine 解析出的会话列表。
    pub targets: Vec<String>,
    /// 只有 valid=true 时才有值：engine 解析出的白名单。
    pub allow: Vec<String>,
    /// save=false 的校验请求不落盘，这里是 false。
    pub saved: bool,
    /// 保存后热重载产生的变更描述。只在 save=true 且成功时有。
    pub changes: Vec<String>,
    /// engine 顺带解析出的 wxid -> 显示名映射（覆盖配置中的 targets/allow 等）。
    pub names: std::collections::HashMap<String, String>,
    /// 宿主语法/字段类型结构是否通过（老 engine 不返回为 None）。
    pub syntax_valid: Option<bool>,
    /// 当前文件内容版本串（乐观并发保护 CAS 的基准值；老 engine 不返回为 None）。
    pub rev: Option<String>,
    /// 严格 bot 启动语义校验是否通过（None 表示老 engine 未提供，不据此提示）。
    pub bot_valid: Option<bool>,
    /// bot 启动语义校验问题列表（配置格式可保存但 bot 暂不能启动时非空）。
    pub bot_problems: Vec<String>,
    /// `config_set` 乐观并发冲突标记：true 表示磁盘已被外部改动、本次未覆盖。
    pub conflict: bool,
    /// 冲突时 engine 报告的磁盘当前版本串。
    pub current_rev: Option<String>,
}

/// `profile_recall_get` / `profile_recall_set` 的响应（通道2 profile `[recall]` 读写）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProfileRecallData {
    pub ok: bool,
    pub path: String,
    pub version: String,
    pub text: String,
    pub valid: bool,
    pub syntax_valid: bool,
    pub problems: Vec<String>,
    pub saved: bool,
    pub conflict: bool,
    pub rev: Option<String>,
    pub current_rev: Option<String>,
    pub guard_status: serde_json::Value,
    /// profile `[ui_enhance]` 当前解析后的策略 JSON（engine 在 `profile_recall_get` 附带返回）。
    pub ui_enhance: serde_json::Value,
    /// 本体增强绘制实时运行状态（engine 桥接内存状态，只读查询）。
    pub ui_enhance_status: serde_json::Value,
}

/// 一个联系人/群（search 的结果项）。
///
/// # 为什么带这么多名字字段
///
/// 用户脑子里想的是"备注"或"昵称"，但配置里要填的是 `wxid`。
/// 选择器必须把三者都显示出来，用户才能确认"我选的是不是对的人"——
/// 重名、改名、备注覆盖昵称都很常见。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ContactItem {
    /// 配置里要填的那个 id。
    pub wxid: String,
    /// 微信号（用户可改）。
    pub alias: String,
    pub nick_name: String,
    pub remark: String,
    /// engine 已经按「备注 > 昵称 > 微信号 > wxid」算好的显示名。
    pub display: String,
    pub is_group: bool,
}

impl ContactItem {
    /// 列表里显示的主标题。
    pub fn title(&self) -> &str {
        if !self.display.is_empty() {
            return &self.display;
        }
        if !self.wxid.is_empty() {
            return &self.wxid;
        }
        "(未知)"
    }

    /// 副标题：把和主标题不同的其他名字列出来，方便辨认。
    ///
    /// # 为什么必须有
    ///
    /// 光看「小满」三个字，用户没法确认是不是自己想的那个人 ——
    /// 可能有两个好友都叫这个名字。把 wxid 一起显示出来才能对上。
    pub fn subtitle(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let title = self.title();
        if !self.wxid.is_empty() && self.wxid != title {
            parts.push(&self.wxid);
        }
        if !self.remark.is_empty() && self.remark != title {
            parts.push(&self.remark);
        }
        if !self.nick_name.is_empty() && self.nick_name != title && self.nick_name != self.remark {
            parts.push(&self.nick_name);
        }
        if !self.alias.is_empty() && self.alias != title {
            parts.push(&self.alias);
        }
        if self.is_group {
            parts.insert(0, "群");
        }
        parts.join(" · ")
    }
}

/// search 的返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct SearchData {
    pub count: u32,
    pub contacts: Vec<ContactItem>,
}

/// ping 的返回。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct PongData {
    pub paths_match: Option<bool>,
    pub pong: bool,
    pub version: String,
    pub proto: u32,
    pub uptime_secs: u64,
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_full_payload_from_protocol_doc() {
        // 直接抄 docs/GUI-PROTOCOL.md 里 status 的示例，契约就是这么来的
        let json = r#"{
            "ok": true,
            "wechat": {"running": true, "pid": 12345, "responding": true,
                       "threads": 88, "memory_mb": 3200.5, "process_count": 5,
                       "version_dir": "4.2.0.52"},
            "payload": {"path": "C:/p.dll", "ready": true},
            "injector": {"path": "C:/i.dll", "ready": true},
            "bot": {"running": true, "live": true, "sent": 12, "skipped": 3},
            "watch": {"running": true, "targets": ["wxid_xxx"], "seen": 40},
            "rate_limit": {"enabled": true, "min_interval_secs": 2, "per_target_max": 10,
                            "per_secs": 60, "last_send_ago_secs": 8, "global_recent": 1,
                            "load_error": null},
            "sessions_cached": true,
            "sessions_age_secs": 12
        }"#;
        let s: StatusData = serde_json::from_str(json).expect("按文档形状必须能解析");
        assert!(s.wechat.running);
        assert_eq!(s.wechat.pid, Some(12345));
        assert_eq!(s.wechat.memory_mb, 3200.5);
        assert!(s.bot.live);
        assert_eq!(s.watch.targets, vec!["wxid_xxx".to_string()]);
        assert!(s.rate_limit.enabled);
        assert_eq!(s.rate_limit.load_error, None);
        assert_eq!(s.sessions_age_secs, Some(12));
    }

    #[test]
    fn status_tolerates_missing_and_extra_fields() {
        // engine 版本不一致时少字段不能炸；多出来的字段直接忽略
        let s: StatusData =
            serde_json::from_str(r#"{"wechat":{"running":true},"future_field":42}"#)
                .expect("缺字段也要能解析");
        assert!(s.wechat.running);
        assert!(!s.bot.running);
        assert_eq!(s.wechat.memory_mb, 0.0);
    }

    #[test]
    fn rate_limit_counters_are_flat_not_nested() {
        // engine 曾经把运行时计数包进 rate_limit.state 子对象，而文档写的是平铺。
        // 那个形状已废弃。这条测试断言平铺形状能解析、字段真的落在顶层 ——
        // engine 哪天改回嵌套，它会立刻红，而不是被兼容层静默吞掉。
        let json = r#"{"rate_limit":{
            "enabled":true,"min_interval_secs":2,"per_target_max":10,"per_secs":60,
            "load_error":null,"last_send_ago_secs":8,"global_recent":3,
            "targets_tracked":1,"state_path":"C:/Temp/wxlink-ratelimit.json"}}"#;
        let s: StatusData = serde_json::from_str(json).expect("平铺形状必须能解析");
        assert_eq!(s.rate_limit.min_interval_secs, Some(2));
        assert_eq!(s.rate_limit.per_secs, 60);
        assert_eq!(s.rate_limit.global_recent, 3);
        assert_eq!(s.rate_limit.last_send_ago_secs, Some(8.0));
        assert_eq!(s.rate_limit.targets_tracked, 1);
        assert_eq!(s.rate_limit.state_path, "C:/Temp/wxlink-ratelimit.json");
    }

    #[test]
    fn status_parses_real_engine_json_when_rate_limit_unset() {
        // 2026-12-24 真机 4.2.1.57 + 默认未配置限流时，`wxlink-ctl status` 的实际返回（原样保留 null）。
        // 当时 min_interval_secs / per_target_max 写成非 Option 整数，导致每秒刷
        // “状态数据解析失败：invalid type: null, expected u64”，顶栏误报“微信未运行/注入未就绪”。
        let json = r#"{
  "bot": {
    "context": null,
    "draft_mode": false,
    "drafted": 0,
    "drafts_pending": 0,
    "dry_runs": 0,
    "failed": 0,
    "live": false,
    "llm_disabled_reason": null,
    "llm_enabled": null,
    "muted_targets": [],
    "received": 0,
    "running": false,
    "sent": 0,
    "skipped": 0,
    "takeovers": []
  },
  "clients": 2,
  "dll_guard": {
    "code": null,
    "dll": {
      "modified": 1797605249,
      "path": "C:\\Program Files\\Tencent\\Weixin\\4.2.1.57\\Weixin.dll",
      "pid": 26884,
      "sha256_prefix": "1854C90A8A22",
      "size": 211900976
    },
    "guidance": null,
    "last_change": null,
    "paused": false,
    "profile": { "send_ready": true, "verified": true, "version": "4.2.1.57" },
    "reason": null
  },
  "injector": { "path": "C:/inject.exe", "ready": true },
  "llm_quota": {
    "calls_this_hour": 0, "calls_today": 0, "cost_limit": 5.0, "cost_today": 0.0,
    "day_limit": 200, "enabled": true, "hour_limit": 30,
    "state_path": "C:/Temp/wxlink-llm-quota.json"
  },
  "ok": true,
  "payload": { "path": "C:/wxlink_payload.dll", "ready": true },
  "rate_limit": {
    "enabled": false, "global_max": null, "global_recent": 0, "last_send_ago_secs": null,
    "load_error": null, "min_interval_secs": null, "per_secs": 0, "per_target_max": null,
    "quiet_hours": null, "state_path": "C:/Temp/wxlink-ratelimit.json", "targets_tracked": 0
  },
  "read": { "injects": false, "mode": "readonly_snapshot", "stats": null },
  "resident": { "alive": false, "enabled": false, "loaded": false, "state": "单次注入：每次操作注入一次" },
  "sessions_age_secs": 17,
  "sessions_cached": true,
  "watch": { "running": false, "seen": 0, "targets": [] },
  "wechat": {
    "memory_mb": 860.1, "pid": 26884, "process_count": 5, "responding": true,
    "running": true, "threads": 124, "version_dir": "4.2.1.57"
  },
  "wechat_error": null
}"#;
        let s: StatusData =
            serde_json::from_str(json).expect("默认不限流（null 字段）必须整体解析成功");
        assert!(s.wechat.running);
        assert_eq!(s.wechat.pid, Some(26884));
        assert!(s.payload.ready && s.injector.ready);
        assert!(!s.rate_limit.enabled);
        assert_eq!(s.rate_limit.min_interval_secs, None);
        assert_eq!(s.rate_limit.per_target_max, None);
        assert_eq!(s.rate_limit.global_max, None);
    }

    #[test]
    fn status_parses_partial_rate_limit_where_interval_is_null() {
        // 只配了静音时段或全局上限时 enabled=true，但单目标间隔/上限仍是 null。
        let json = r#"{"rate_limit":{
            "enabled":true,"min_interval_secs":null,"per_target_max":null,"global_max":50,
            "per_secs":60,"quiet_hours":"23:00-08:00"}}"#;
        let s: StatusData = serde_json::from_str(json).expect("部分限流字段为 null 也必须能解析");
        assert!(s.rate_limit.enabled);
        assert_eq!(s.rate_limit.min_interval_secs, None);
        assert_eq!(s.rate_limit.per_target_max, None);
        assert_eq!(s.rate_limit.global_max, Some(50));
    }

    #[test]
    fn status_parses_float_last_send_ago_secs() {
        // ★ 真实故障：发过一条消息之后，rate_limit.last_send_ago_secs
        // 从 null 变成浮点数（如 340.8548572063446），客户端按 u64 解析
        // 失败 → **整个 StatusData 报废** → 顶栏全变成默认值：
        // 微信未运行、注入未就绪、限流关闭。界面看起来像程序坏了。
        //
        // 阴险之处：从没发过消息时这个字段是 null，Option<u64> 能接受，
        // 所以第一次运行永远碰不到，用了一阵才炸。
        let json = r#"{
            "wechat": {"running": true, "pid": 1, "responding": true},
            "rate_limit": {"enabled": true, "last_send_ago_secs": 340.8548572063446, "global_recent": 1}
        }"#;
        let s: StatusData = serde_json::from_str(json).expect("浮点数不能让整个 status 失败");
        assert!(s.wechat.running, "微信状态不能被连累");
        assert!(s.rate_limit.enabled);
        let ago = s.rate_limit.last_send_ago_secs.expect("要读到秒数");
        assert!(
            (ago - 340.8548572063446).abs() < 1e-9,
            "精度不应丢失: {ago}"
        );
    }

    #[test]
    fn status_parses_integer_last_send_ago_secs() {
        // engine 侧已经把值 round 成整数了，两种都要能吃
        let json = r#"{"rate_limit": {"enabled": true, "last_send_ago_secs": 31}}"#;
        let s: StatusData = serde_json::from_str(json).unwrap();
        assert_eq!(s.rate_limit.last_send_ago_secs, Some(31.0));
    }

    #[test]
    fn status_tolerates_null_last_send_ago_secs() {
        // 从没发过消息时是 null —— 这是最常见的情况
        let json = r#"{"rate_limit": {"enabled": true, "last_send_ago_secs": null}}"#;
        let s: StatusData = serde_json::from_str(json).unwrap();
        assert_eq!(s.rate_limit.last_send_ago_secs, None);
    }

    #[test]
    fn one_bad_field_must_not_kill_whole_status() {
        // 这条守着一般的教训：status 是**整体解析**的，
        // 任何一个字段形状不对都会让顶栏全部失效。
        // 所以协议边界上的数值字段都该宽容。
        let json = r#"{
            "wechat": {"running": true},
            "payload": {"ready": true},
            "rate_limit": {"enabled": true, "last_send_ago_secs": 12.5}
        }"#;
        let s: StatusData = serde_json::from_str(json).expect("不能整体失败");
        assert!(s.wechat.running);
        assert!(s.payload.ready);
    }

    #[test]
    fn status_tolerates_null_wechat_and_null_subblocks() {
        // 用户没开微信时 engine 真实返回 `"wechat": null`；其它未就绪子块同样可能显式为 null。
        let s: StatusData = serde_json::from_str(
            r#"{"wechat":null,"payload":null,"injector":null,"bot":null,"watch":null,"rate_limit":null,"read":null,"dll_guard":null}"#,
        )
        .expect("子块为 null 只能降级该子块，不能让整份 status 失败");
        assert!(!s.wechat.running);
        let only_null: StatusData =
            serde_json::from_str(r#"{"wechat":null}"#).expect("单独 wechat:null 也必须解析成功");
        assert!(!only_null.wechat.running);
        assert!(s.wechat.version_dir.is_empty());
        assert!(!s.payload.ready);
        assert!(!s.injector.ready);
        assert!(!s.rate_limit.enabled);
    }

    #[test]
    fn wechat_version_dir_tolerates_null() {
        let s: StatusData =
            serde_json::from_str(r#"{"wechat":{"running":true,"pid":123,"version_dir":null}}"#)
                .expect("version_dir 为 null 必须能解析");
        assert!(s.wechat.running);
        assert_eq!(s.wechat.pid, Some(123));
        assert!(s.wechat.version_dir.is_empty());
    }

    #[test]
    fn rate_limit_tolerates_float_interval_and_per_secs() {
        let s: StatusData = serde_json::from_str(
            r#"{"rate_limit":{"enabled":true,"min_interval_secs":2.5,"per_secs":60.2}}"#,
        )
        .expect("限流秒数为浮点不能拖垮 status");
        assert_eq!(s.rate_limit.min_interval_secs, Some(3));
        assert_eq!(s.rate_limit.per_secs, 60);

        let s2: StatusData =
            serde_json::from_str(r#"{"rate_limit":{"min_interval_secs":"1.4","per_secs":"30"}}"#)
                .expect("数字字符串限流秒数也应兼容");
        assert_eq!(s2.rate_limit.min_interval_secs, Some(1));
        assert_eq!(s2.rate_limit.per_secs, 30);
    }

    #[test]
    fn rate_limit_nested_state_counters_are_not_read() {
        // 反向守卫：如果 engine 把计数塞回 state 子对象，GUI 不该去「猜」。
        // 它必须什么都不显示（值保持 0），这样不一致会被人看到 ——
        // 静默兼容会让真正的问题拖到线上才发现。
        let nested = r#"{"rate_limit":{"enabled":true,"state":{"global_recent":3}}}"#;
        let s: StatusData = serde_json::from_str(nested).expect("多余字段不该让解析失败");
        assert_eq!(s.rate_limit.global_recent, 0, "嵌套形状的计数不该被读到");
    }

    #[test]
    fn rate_limit_load_error_is_visible() {
        // 这个字段非 null 意味着「当前完全不限流」，GUI 必须能读到
        let json = r#"{"rate_limit":{"load_error":"解析失败: 第 3 行"}}"#;
        let s: StatusData = serde_json::from_str(json).expect("应能解析");
        assert_eq!(
            s.rate_limit.load_error.as_deref(),
            Some("解析失败: 第 3 行")
        );
    }

    #[test]
    fn bot_status_shape_is_stable_whether_running_or_not() {
        // engine 保证停止时也返回全部字段。缺字段不炸，但我们断言
        // 「全字段 + 停止状态」这种形状能正确解析。
        let running = r#"{"bot":{"running":true,"live":false,"received":10,
            "sent":8,"skipped":2,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(running).expect("应能解析");
        assert!(s.bot.running);
        assert_eq!(s.bot.mode_label(), "dry-run");
        assert_eq!(s.bot.received, 10);

        let stopped = r#"{"bot":{"running":false,"live":false,"received":0,
            "sent":0,"skipped":0,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(stopped).expect("应能解析");
        assert!(!s.bot.running);
    }

    /// dry-run 拦截必须能被界面识别 —— 这是「开了自动回复却不回」的唯一线索。
    ///
    /// # 回归背景
    ///
    /// 真实事故：用户启动自动回复，收到 2 条消息，一条都没回。
    /// 界面显示「发 0 / 跳 0」，看起来像 bot 根本没工作。
    /// 真相是两条都产出了回复，只是 dry-run 拦在发送前一步。
    #[test]
    fn suppressed_replies_are_detected_in_dry_run() {
        let dry = r#"{"bot":{"running":true,"live":false,"received":2,
            "sent":0,"dry_runs":2,"skipped":0,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(dry).expect("应能解析");
        assert!(
            s.bot.has_suppressed_replies(),
            "dry-run 拦下了 2 条回复，界面必须据此提示用户切 live"
        );

        // live 模式下同样的计数不该触发提示（真发失败是另一回事）
        let live = r#"{"bot":{"running":true,"live":true,"received":2,
            "sent":2,"dry_runs":0,"skipped":0,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(live).expect("应能解析");
        assert!(!s.bot.has_suppressed_replies());

        // 没有拦下任何东西时也不该提示
        let idle = r#"{"bot":{"running":true,"live":false,"received":0,
            "sent":0,"dry_runs":0,"skipped":0,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(idle).expect("应能解析");
        assert!(!s.bot.has_suppressed_replies());
    }

    /// LLM 配置说启用但实际没工作 —— 界面必须能识别这个状态。
    ///
    /// # 回归背景
    ///
    /// 用户配了 `enabled = true`，但 `api_key` 引用的环境变量从没设过。
    /// LLM 被静默关掉，每条消息都走兜底。界面上却显示「LLM 已启用」，
    /// 用户只会以为模型质量差。
    #[test]
    fn llm_broken_is_detected() {
        let broken = r#"{"bot":{"running":true,"live":true,"received":5,
            "sent":5,"dry_runs":0,"skipped":0,"failed":0,
            "llm_enabled":false,
            "llm_disabled_reason":"环境变量 WXLINK_LLM_KEY 未设置（llm.api_key 引用了它）"}}"#;
        let s: StatusData = serde_json::from_str(broken).expect("应能解析");
        assert!(s.bot.llm_broken(), "LLM 坏了必须能被界面识别");
        assert!(
            s.bot
                .llm_disabled_reason
                .as_deref()
                .unwrap_or("")
                .contains("WXLINK_LLM_KEY"),
            "要能显示是哪个环境变量，否则用户没法修"
        );

        // 正常工作时不该报错
        let ok = r#"{"bot":{"running":true,"live":true,"llm_enabled":true,
            "llm_disabled_reason":null}}"#;
        let s: StatusData = serde_json::from_str(ok).expect("应能解析");
        assert!(!s.bot.llm_broken());
    }

    /// bot 没在跑时 LLM 状态是 null（未知），不能误判成「坏了」。
    #[test]
    fn stopped_bot_llm_status_is_unknown_not_broken() {
        let stopped = r#"{"bot":{"running":false,"llm_enabled":null,
            "llm_disabled_reason":null}}"#;
        let s: StatusData = serde_json::from_str(stopped).expect("应能解析");
        assert_eq!(s.bot.llm_enabled, None);
        assert!(!s.bot.llm_broken(), "没在跑 ≠ 坏了");
    }

    /// 老 engine 不返回 dry_runs 时，字段保持 0，解析不能失败。
    ///
    /// 这是升级兼容：GUI 和 engine 是分开部署的，
    /// 不能让新增字段变成「新 GUI 连旧 engine 全是 0/红」。
    #[test]
    fn draft_fields_parse_and_drive_mode_label() {
        let draft = r#"{"bot":{"running":true,"live":true,"received":4,"sent":1,
            "drafted":3,"drafts_pending":3,"draft_mode":true,
            "dry_runs":0,"skipped":0,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(draft).expect("草稿字段应能解析");
        assert_eq!(s.bot.drafted, 3);
        assert_eq!(s.bot.drafts_pending, 3);
        assert!(s.bot.draft_mode);
        assert_eq!(s.bot.mode_label(), "draft（待审批）");

        // 老 engine 不返回新字段时默认 0 / false，不能解析失败
        let old = r#"{"bot":{"running":true,"live":true,"received":1,"sent":1}}"#;
        let s: StatusData = serde_json::from_str(old).expect("缺字段要能解析");
        assert_eq!(s.bot.drafted, 0);
        assert_eq!(s.bot.drafts_pending, 0);
        assert!(!s.bot.draft_mode);
        assert_eq!(s.bot.mode_label(), "live");
    }

    #[test]
    fn missing_dry_runs_defaults_to_zero() {
        let old = r#"{"bot":{"running":true,"live":false,"received":5,"sent":0,
            "skipped":5,"failed":0}}"#;
        let s: StatusData = serde_json::from_str(old).expect("缺字段不能让解析失败");
        assert_eq!(s.bot.dry_runs, 0);
        assert!(!s.bot.has_suppressed_replies());
    }

    #[test]
    fn status_accepts_extra_engine_fields() {
        // 真 engine 多了 clients / wechat_error，解析不能因此失败
        let json = r#"{"ok":true,"clients":2,"wechat_error":null,
            "wechat":{"running":true,"pid":34260,"memory_mb":1012.6}}"#;
        let s: StatusData = serde_json::from_str(json).expect("多余字段要能吃下");
        assert_eq!(s.clients, Some(2));
        assert_eq!(s.wechat.pid, Some(34260));
        assert_eq!(s.wechat.memory_mb, 1012.6);
    }

    #[test]
    fn message_parses_type_rename_and_body_fallbacks() {
        let json = r#"{"id":20245,"time":1731200000,"type":1,"type_name":"文本",
                        "kind":"text","text":"今天有点累","is_self":false,
                        "sender_id":"55","sender":"小满","group_sender":null,
                        "db":"message_0.db","parse_error":null}"#;
        let m: MessageItem = serde_json::from_str(json).expect("应能解析");
        assert_eq!(m.type_id, 1);
        assert_eq!(m.body(), "今天有点累");
        assert_eq!(m.sender_label(), "小满");

        // 非文本消息：没 text，退回类型名
        let img: MessageItem =
            serde_json::from_str(r#"{"type":3,"type_name":"图片","kind":"image","text":""}"#)
                .expect("应能解析");
        assert_eq!(img.body(), "[图片]");
    }

    #[test]
    fn message_accepts_string_id_from_real_engine() {
        // 真 engine 实测：local_id 是文本，群聊里 sender 已经是解析后的昵称，group_sender 是原始 wxid
        let json = r#"{"count":1,"messages":[{
            "id":"4","time":1731200000,"type":1,"type_name":"文本","kind":"text",
            "text":"在吗","is_self":false,"sender_id":"97","sender":"南宫天羽",
            "sender_wxid":"wxid_demomember2","group_sender":"wxid_demomember2",
            "db":"message_3.db","parse_error":null}]}"#;
        let d: ReadData = serde_json::from_str(json).expect("字符串 id 必须能解析");
        assert_eq!(d.messages[0].id, 4);
        assert_eq!(d.messages[0].sender_label(), "南宫天羽");
        assert_eq!(
            d.messages[0].sender_wxid_for_copy(),
            Some("wxid_demomember2")
        );
        assert_eq!(d.messages[0].body(), "在吗");
    }

    #[test]
    fn message_accepts_numeric_id_from_protocol_doc() {
        let json = r#"{"messages":[{"id":20245,"text":"hi"}]}"#;
        let d: ReadData = serde_json::from_str(json).expect("数字 id 也必须能解析");
        assert_eq!(d.messages[0].id, 20245);
    }

    #[test]
    fn message_sender_label_prefers_group_sender_then_falls_back() {
        let g = MessageItem {
            group_sender: Some("张三".into()),
            sender: "群聊A".into(),
            ..Default::default()
        };
        assert_eq!(g.sender_label(), "张三");

        // 群消息真实形态：group_sender 是 wxid_xxx，sender 是解析出的昵称
        let real_group = MessageItem {
            group_sender: Some("wxid_demomember".into()),
            sender_wxid: Some("wxid_demomember".into()),
            sender_id: "78".into(),
            sender: "恺风".into(),
            ..Default::default()
        };
        assert_eq!(real_group.sender_label(), "恺风");
        assert_eq!(real_group.sender_wxid_for_copy(), Some("wxid_demomember"));

        // 仅知道 numeric rowid 时绝不伪装成 wxid
        let no_wxid = MessageItem {
            sender_id: "78".into(),
            sender: "王怡轩".into(),
            ..Default::default()
        };
        assert_eq!(no_wxid.sender_wxid_for_copy(), None);

        // group_sender 残留 "id=行号" 时也不能当成可复制的 wxid
        let rowid_label = MessageItem {
            group_sender: Some("id=55".into()),
            sender_id: "55".into(),
            sender: "王怡轩".into(),
            ..Default::default()
        };
        assert_eq!(rowid_label.sender_wxid_for_copy(), None);

        let me = MessageItem {
            is_self: true,
            sender: "wxid_own_raw".into(),
            ..Default::default()
        };
        assert_eq!(me.sender_label(), "我");
    }

    /// 撤回消息 ID 解析测试：确保 `revokemsg` 的 `newmsgid` 留在 `detail` 供撤回留档使用。
    #[test]
    fn recall_item_defaults_cleanly() {
        let item: RecallItem = serde_json::from_str(r#"{"orig_text":"hi","server_id":"42"}"#)
            .expect("decode RecallItem");
        assert_eq!(item.orig_text, "hi");
        assert_eq!(item.server_id, "42");
        assert_eq!(item.tip_local_id, "");
    }

    #[test]
    fn message_item_decodes_all_kinds_and_system_types() {
        let quote_type = ((57u64) << 32) | 49u64;
        let q = MessageItem {
            type_id: quote_type,
            kind: String::new(),
            text: "收到".into(),
            quote_text: Some("原消息".into()),
            ..Default::default()
        };
        assert_eq!(q.resolved_kind_label(), "引用");
        assert!(!q.is_system_message());

        let finder = MessageItem {
            type_id: ((51u64) << 32) | 49u64,
            kind: "finder_feed".into(),
            ..Default::default()
        };
        assert_eq!(finder.body(), "[视频号]");

        let mp = MessageItem {
            type_id: ((33u64) << 32) | 49u64,
            kind: "miniprogram_h5".into(),
            ..Default::default()
        };
        assert_eq!(mp.body(), "[小程序]");

        let sys_10002 = MessageItem {
            type_id: 10_002,
            kind: String::new(),
            text: "你撤回了一条消息".into(),
            ..Default::default()
        };
        assert!(sys_10002.is_system_message());

        let pat = MessageItem {
            type_id: ((62u64) << 32) | 49u64,
            kind: "pat".into(),
            text: "拍了拍你".into(),
            ..Default::default()
        };
        assert!(pat.is_system_message());
        assert_eq!(pat.resolved_kind_label(), "拍一拍");
    }

    #[test]
    fn looks_like_wxid_filters_opaque_labels_and_trims() {
        assert!(looks_like_wxid("wxid_demo"));
        assert!(looks_like_wxid("  90000000000000001@openim  "));
        assert!(looks_like_wxid("90000000000000001@openim"));
        assert!(looks_like_wxid("id=55"));
        assert!(looks_like_wxid("  id=55  "));
        assert!(looks_like_wxid("id="));
        assert!(looks_like_wxid("  filehelper "));
        assert!(looks_like_wxid("90000000001@chatroom"));
        assert!(!looks_like_wxid("demo_user_wx1"));
        assert!(!looks_like_wxid("demo_qq_0012"));
        assert!(!looks_like_wxid("小满"));
        assert!(!looks_like_wxid(""));
        assert!(!looks_like_wxid("   "));
    }

    #[test]
    fn decision_badge_covers_every_action() {
        let replied = DecisionEvent {
            action: Some("replied".into()),
            source: Some("llm".into()),
            llm_ms: Some(1962),
            ..Default::default()
        };
        assert_eq!(replied.badge(), "自动回复 · LLM 2.0s");

        let rule = DecisionEvent {
            action: Some("replied".into()),
            source: Some("exact".into()),
            llm_ms: None,
            ..Default::default()
        };
        assert_eq!(rule.badge(), "自动回复 · 精确匹配");

        // dry-run 的文案改了：原来的「dry-run 未发送」是纯状态描述，
        // 用户看完仍然不知道该做什么。现在它同时说明「本来会回」，
        // 指向的是「功能是好的，只差一个开关」。
        let dry = DecisionEvent {
            action: Some("dry_run".into()),
            source: Some("llm".into()),
            ..Default::default()
        };
        let text = dry.badge();
        assert!(
            text.contains("本来要回"),
            "要说明回复其实已经产出了：{text}"
        );
        assert!(
            text.contains("dry-run"),
            "要保留 dry-run 这个词，用户才知道去切它：{text}"
        );

        let drafted = DecisionEvent {
            action: Some("drafted".into()),
            source: Some("llm".into()),
            llm_ms: Some(900),
            ..Default::default()
        };
        assert_eq!(
            drafted.badge(),
            "待审批 · LLM",
            "草稿要明确标出待审批而不是已发"
        );

        let skipped = DecisionEvent {
            action: Some("skipped".into()),
            source: Some("none".into()),
            ..Default::default()
        };
        assert!(skipped.badge().starts_with("已跳过"));

        let rejected = DecisionEvent {
            action: Some("rejected".to_string()),
            source: Some("none".into()),
            ..Default::default()
        };
        assert_eq!(rejected.badge(), "草稿已拒绝");
    }

    #[test]
    fn skipped_and_failed_badges_show_reason_not_none_source() {
        let skip = DecisionEvent {
            action: Some("skipped".into()),
            source: Some("none".into()),
            reason: Some("主动插话冷却中（剩余 32 秒）".into()),
            ..Default::default()
        };
        assert_eq!(skip.badge(), "已跳过：主动插话冷却中（剩余 32 秒）");
        assert!(!skip.is_error_like());
        assert_eq!(
            skip.log_detail(),
            skip.badge(),
            "短原因已在胶囊里完整出现，日志不重复拼"
        );

        let empty_reason = DecisionEvent {
            action: Some("skipped".into()),
            source: Some("none".into()),
            ..Default::default()
        };
        assert_eq!(empty_reason.badge(), "已跳过");
        assert!(!empty_reason.badge().contains("无来源"));

        let long_reason = "命中入站屏蔽词（safety.input_block_words），并且后面还有很长一段解释文字超过四十个字符限制需要截断".to_string();
        let truncated = DecisionEvent {
            action: Some("skipped".into()),
            source: Some("none".into()),
            reason: Some(long_reason.clone()),
            ..Default::default()
        };
        assert!(truncated.badge().ends_with('…'), "{}", truncated.badge());
        assert!(truncated.badge().chars().count() < 50);
        assert!(
            truncated.log_detail().contains(&long_reason),
            "日志必须保留完整原因"
        );

        let fail_send = DecisionEvent {
            action: Some("failed".into()),
            source: Some("none".into()),
            reason: Some("发送失败: 版本护栏暂停".into()),
            ..Default::default()
        };
        assert_eq!(fail_send.badge(), "自动回复失败：发送失败: 版本护栏暂停");
        assert!(fail_send.is_error_like());
    }

    #[test]
    fn model_failure_skip_is_flagged_as_error_and_keeps_full_detail() {
        let long_reason = "模型调用失败（网络连接：HTTPS 发送请求失败：连接被中止/重置：对端服务器或中间网关强制断开连接），未配置兜底，本轮保持沉默".to_string();
        for with_failure_field in [true, false] {
            let d = DecisionEvent {
                action: Some("skipped".into()),
                source: Some("none".into()),
                reason: Some(long_reason.clone()),
                failure: if with_failure_field {
                    Some(DecisionFailure {
                        kind: "network".into(),
                        message: "HTTPS 发送请求失败：连接被中止/重置".into(),
                    })
                } else {
                    None
                },
                ..Default::default()
            };
            assert!(
                d.is_model_failure_skip(),
                "有/无 failure 字段都要识别模型失败"
            );
            assert!(d.is_error_like());
            assert_eq!(d.badge(), "模型调用失败 · 本轮未回复");
            assert!(d.log_detail().contains(&long_reason), "{}", d.log_detail());
        }

        let ordinary = DecisionEvent {
            action: Some("skipped".into()),
            source: Some("none".into()),
            reason: Some("非文本消息（image）".into()),
            ..Default::default()
        };
        assert!(!ordinary.is_model_failure_skip());
    }

    #[test]
    fn sessions_parse_and_title_falls_back_to_username() {
        let json = r#"{"cached":true,"age_secs":12,"count":1,"tables_scanned":579,
            "closed_dbs":["message_1.db"],
            "sessions":[{"username":"wxid_demopeer","display":"小满","is_group":false,
            "table":"Msg_f0fd","last_time":1731200000,"idle_seconds":120,
            "total":803,"dbs":["message_0.db"]}]}"#;
        let d: SessionsData = serde_json::from_str(json).expect("应能解析");
        assert!(d.cached);
        assert_eq!(d.sessions.len(), 1);
        assert_eq!(d.sessions[0].title(), "小满");
        // closed_dbs 是 engine 多给的字段，不能因为它就让整条响应解析失败
        assert_eq!(d.closed_dbs, vec!["message_1.db".to_string()]);

        // display 为空时退回 wxid，别渲染一个空白行
        let empty = SessionItem {
            username: "wxid_x".into(),
            display: String::new(),
            ..Default::default()
        };
        assert_eq!(empty.title(), "wxid_x");
    }
    #[test]
    fn llm_quota_summary_is_readable() {
        let q = LlmQuota {
            enabled: true,
            calls_this_hour: 3,
            hour_limit: 30,
            calls_today: 12,
            day_limit: 200,
            cost_today: 0.27,
            cost_limit: 5.0,
        };
        let s = q.summary();
        assert!(s.contains("12"), "{s}");
        assert!(s.contains("200"), "{s}");
        assert!(s.contains("0.27"), "{s}");
        assert!(s.contains("元"), "{s}");
    }

    #[test]
    fn llm_quota_disabled_summary() {
        let q = LlmQuota {
            enabled: false,
            ..Default::default()
        };
        assert!(q.summary().contains("关闭"));
        assert!(!q.is_near_limit(), "关闭时不该报警");
    }

    #[test]
    fn llm_quota_near_limit_by_calls() {
        let q = LlmQuota {
            enabled: true,
            calls_today: 170,
            day_limit: 200,
            ..Default::default()
        };
        assert!(q.is_near_limit(), "85% 该提醒了");
    }

    #[test]
    fn context_usage_summary_is_readable() {
        let c = ContextUsage {
            tokens: 12_345,
            budget: 150_000,
            percent: 8,
            history_total: 60,
            history_full: 8,
            history_compressed: 20,
            history_folded: 32,
            history_truncated: 5,
            output_reserve: 0,
            compressed: true,
        };
        let s = c.summary();
        assert!(s.contains("12,345"), "大数字要分隔，否则读不出量级: {s}");
        assert!(s.contains("150,000"), "{s}");
        assert!(s.contains("8%"), "{s}");
        assert!(s.contains("折叠 32"), "压缩情况要说清楚: {s}");
        assert!(!c.near_limit());
    }

    #[test]
    fn context_usage_reports_near_limit() {
        let c = ContextUsage {
            tokens: 140_000,
            budget: 150_000,
            percent: 93,
            ..Default::default()
        };
        assert!(c.near_limit(), "93% 该提醒了");
    }

    #[test]
    fn context_absent_parses_as_none() {
        // bot 没跑时 engine 给 null，不能让它把整条状态解析搞挂
        let s = r#"{"running":false,"context":null}"#;
        let b: BotStatus = serde_json::from_str(s).expect("null 要能解析");
        assert!(b.context.is_none());
    }

    #[test]
    fn context_usage_parses_from_engine_shape() {
        let s = r#"{
            "tokens": 900,
            "budget": 150000,
            "percent": 1,
            "history_total": 12,
            "history_full": 8,
            "history_compressed": 3,
            "history_folded": 1,
            "compressed": true
        }"#;
        let c: ContextUsage = serde_json::from_str(s).expect("engine 的形状要能解析");
        assert_eq!(c.tokens, 900);
        assert_eq!(c.budget, 150_000);
        assert!(c.compressed);
        assert_eq!(c.output_reserve, 0, "老 engine 缺 output_reserve 时补 0");
    }

    #[test]
    fn context_usage_parses_output_reserve_when_present() {
        let c: ContextUsage = serde_json::from_str(r#"{"tokens":100,"output_reserve":333}"#)
            .expect("带 output_reserve 的上下文统计要能解析");
        assert_eq!(c.output_reserve, 333);
    }

    #[test]
    fn decision_local_id_accepts_string_number_and_null() {
        for (raw, expected) in [
            (r#"{"local_id":"20245"}"#, Some("20245")),
            (r#"{"local_id":20245}"#, Some("20245")),
            (r#"{"local_id":" 20245 "}"#, Some("20245")),
            (r#"{"local_id":null}"#, None),
            (r#"{"local_id":""}"#, None),
            (r#"{}"#, None),
        ] {
            let dec: DecisionEvent =
                serde_json::from_str(raw).expect("local_id 各种形状都要能解析");
            assert_eq!(
                dec.local_id.as_deref(),
                expected,
                "解析结果不符合预期：{raw}"
            );
        }
    }

    #[test]
    fn decision_correlation_fields_parse_from_engine_shape() {
        let raw = r#"{
            "table": "Msg_xxx",
            "text": "今天有点累",
            "action": "drafted",
            "source": "llm",
            "llm_ms": 1962,
            "reply": "先歇会儿",
            "target": "wxid_friend",
            "reason": null,
            "seq": null,
            "db": "message_0.db",
            "local_id": "20245",
            "msg_key": "message_0.db|Msg_xxx|20245",
            "trigger_keys": ["累"],
            "draft_id": 7,
            "failure": {"kind": "rate_limit", "message": "模型限流降级"}
        }"#;
        let dec: DecisionEvent = serde_json::from_str(raw).expect("完整新协议字段要能解析");
        assert_eq!(dec.target.as_deref(), Some("wxid_friend"));
        assert_eq!(dec.seq, None);
        assert_eq!(dec.db.as_deref(), Some("message_0.db"));
        assert_eq!(dec.local_id.as_deref(), Some("20245"));
        assert_eq!(dec.msg_key.as_deref(), Some("message_0.db|Msg_xxx|20245"));
        assert_eq!(dec.trigger_keys, vec!["累".to_string()]);
        assert_eq!(dec.draft_id, Some(7));
        let failure = dec.failure.expect("failure 对象要能解析");
        assert_eq!(failure.kind, "rate_limit");
        assert_eq!(failure.message, "模型限流降级");
    }

    #[test]
    fn bot_test_optional_diagnostics_default_and_parse() {
        let legacy: BotTestData = serde_json::from_str(r#"{"target":"wxid_a","reply":"嗯"}"#)
            .expect("旧 engine bot_test 响应缺新字段也要能解析");
        assert!(legacy.gate.is_none());
        assert_eq!(legacy.llm_enabled, None);
        assert!(legacy.llm_disabled_reason.is_none());
        assert!(legacy.messages_preview.is_empty());
        assert!(legacy.failure.is_none());

        let full: BotTestData = serde_json::from_str(
            r#"{
                "target": "wxid_a",
                "reply": null,
                "gate": {"would_trigger": false, "blocked_by": "quiet_hours", "reason": "静音时段"},
                "llm_enabled": false,
                "llm_disabled_reason": "WXLINK_LLM_KEY 未设置",
                "messages_preview": [{"role": "user", "content": "在吗"}],
                "failure": {"kind": "config", "message": "key 缺失"}
            }"#,
        )
        .expect("新 bot_test 诊断字段要能解析");
        let gate = full.gate.expect("gate 存在");
        assert!(!gate.would_trigger);
        assert_eq!(gate.blocked_by.as_deref(), Some("quiet_hours"));
        assert_eq!(full.llm_enabled, Some(false));
        assert_eq!(
            full.llm_disabled_reason.as_deref(),
            Some("WXLINK_LLM_KEY 未设置")
        );
        assert_eq!(full.messages_preview.len(), 1);
        assert_eq!(full.messages_preview[0].role, "user");
        assert_eq!(full.messages_preview[0].content, "在吗");
        assert_eq!(full.failure.map(|f| f.kind).as_deref(), Some("config"));
    }

    #[test]
    fn llm_quota_near_limit_by_cost() {
        // 次数没超但花费快超了，也要提醒
        let q = LlmQuota {
            enabled: true,
            calls_today: 5,
            day_limit: 200,
            cost_today: 4.5,
            cost_limit: 5.0,
            ..Default::default()
        };
        assert!(q.is_near_limit(), "花费 90% 该提醒了");
    }

    #[test]
    fn llm_quota_far_from_limit_is_quiet() {
        let q = LlmQuota {
            enabled: true,
            calls_today: 10,
            day_limit: 200,
            cost_today: 0.1,
            cost_limit: 5.0,
            ..Default::default()
        };
        assert!(!q.is_near_limit());
    }

    #[test]
    fn draft_item_and_bot_drafts_data_tolerate_legacy_and_full_payloads() {
        let legacy: DraftItem =
            serde_json::from_str(r#"{"id":7,"target":"wxid_a","reply":"先歇会儿"}"#)
                .expect("老草稿缺扩展字段也要能解析");
        assert_eq!(legacy.id, 7);
        assert_eq!(legacy.reply, "先歇会儿");
        assert!(legacy.status.is_none());
        assert!(!legacy.is_approving());
        assert!(!legacy.stale.unwrap_or(false));
        assert_eq!(legacy.newer_incoming_count.unwrap_or(0), 0);

        let full: BotDraftsData = serde_json::from_str(
            r#"{
                "ok": true,
                "draft_mode": true,
                "count": 1,
                "drafts": [{
                    "id": 12,
                    "target": "88888888@chatroom",
                    "table": "Msg_grp",
                    "incoming_text": "在吗",
                    "reply": "在的",
                    "source": "llm",
                    "llm_ms": 980,
                    "created_at": 1731200000,
                    "msg_key": "message_0.db|Msg_grp|55",
                    "source_conversation": "88888888@chatroom",
                    "speaker_id": "wxid_speaker",
                    "speaker_name": "阿凯",
                    "trigger_texts": ["在吗", "看到回一下"],
                    "status": "approving",
                    "last_error": "上次发送被限流，草稿已保留，可重试",
                    "newer_incoming_count": 5,
                    "stale": true,
                    "updated_at": 1731200100
                }]
            }"#,
        )
        .expect("完整草稿协议字段必须能解析");
        assert!(full.ok && full.draft_mode);
        assert_eq!(full.count, 1);
        let d = &full.drafts[0];
        assert_eq!(d.id, 12);
        assert!(d.is_approving());
        assert!(d.stale.unwrap_or(false));
        assert_eq!(d.newer_incoming_count.unwrap_or(0), 5);
        assert_eq!(d.trigger_texts.len(), 2);
        assert_eq!(d.updated_at, 1731200100);
        assert_eq!(
            d.last_error.as_deref(),
            Some("上次发送被限流，草稿已保留，可重试")
        );
    }

    #[test]
    fn config_data_tolerates_missing_rev_and_parses_conflict() {
        let legacy: ConfigData =
            serde_json::from_str(r#"{"ok":true,"valid":true,"text":"targets=[]","saved":true}"#)
                .expect("老 engine 无 rev/bot_valid 时必须兼容");
        assert_eq!(legacy.rev, None);
        assert_eq!(legacy.syntax_valid, None);
        assert_eq!(legacy.bot_valid, None);
        assert!(legacy.bot_problems.is_empty());
        assert!(!legacy.conflict);

        let conflict: ConfigData = serde_json::from_str(
            r#"{"ok":true,"saved":false,"conflict":true,"current_rev":"rev-new","rev":"rev-new"}"#,
        )
        .expect("冲突响应形状必须能解析");
        assert!(!conflict.saved);
        assert!(conflict.conflict);
        assert_eq!(conflict.current_rev.as_deref(), Some("rev-new"));
        assert_eq!(conflict.rev.as_deref(), Some("rev-new"));

        let get_new: ConfigData = serde_json::from_str(
            r#"{
                "ok": true, "valid": true, "syntax_valid": true,
                "bot_valid": false, "bot_problems": ["targets 不能为空"],
                "rev": "rev-1", "text": "targets = []"
            }"#,
        )
        .expect("新 config_get 扩展字段必须能解析");
        assert_eq!(get_new.rev.as_deref(), Some("rev-1"));
        assert_eq!(get_new.syntax_valid, Some(true));
        assert_eq!(get_new.bot_valid, Some(false));
        assert_eq!(get_new.bot_problems, vec!["targets 不能为空".to_string()]);
    }

    #[test]
    fn status_tolerates_missing_llm_quota() {
        // 老版 engine 不返回 llm_quota，界面不能因此全空
        let json = serde_json::json!({
            "wechat": {"running": false},
            "payload": {"path": "", "ready": false},
            "injector": {"path": "", "ready": false},
            "bot": {"running": false},
            "watch": {"running": false},
            "rate_limit": {"enabled": false},
            "sessions_cached": false,
            "sessions_age_secs": null
        });
        let s: StatusData = serde_json::from_value(json).expect("缺字段也要能解析");
        assert!(s.llm_quota.is_none(), "老 engine 没有这个字段");
        // 老 engine 不返回 injector.mode/mode_source：空串，不当作反射也不报错
        assert_eq!(s.injector.mode, "");
        assert!(!s.injector.is_reflective());
        assert_eq!(s.injector.mode_label(), "标准加载");
        assert_eq!(s.injector.source_label(), "");
        assert!(s.resident.is_none());
    }

    #[test]
    fn status_parses_inject_mode_and_resident_instance_mode() {
        let json = serde_json::json!({
            "injector": {
                "path": "C:/inject.exe", "ready": true,
                "mode": "reflective", "mode_source": "config"
            },
            "resident": {
                "enabled": true, "alive": true, "loaded": true,
                "instance_mode": "reflective",
                "state": "常驻中：注入一次持续服务"
            }
        });
        let s: StatusData = serde_json::from_value(json).expect("新字段必须能解析");
        assert!(s.injector.is_reflective());
        assert_eq!(s.injector.mode_label(), "反射加载");
        assert_eq!(s.injector.source_label(), "配置文件 inject_mode");
        let r = s.resident.expect("resident 字段存在");
        assert_eq!(r.instance_mode.as_deref(), Some("reflective"));
        assert_eq!(r.instance_mode_label(), Some("反射加载"));

        // instance_mode 为 null（无驻留实例）也能解析
        let json = serde_json::json!({
            "resident": {"enabled": false, "alive": false, "loaded": false,
                         "instance_mode": null, "state": "单次注入：每次操作注入一次"}
        });
        let s: StatusData = serde_json::from_value(json).unwrap();
        let r = s.resident.unwrap();
        assert_eq!(r.instance_mode, None);
        assert_eq!(r.instance_mode_label(), None);
    }
}

#[cfg(test)]
mod modern_bot_metrics_tests {
    use super::*;

    #[test]
    fn bot_status_llm_metrics_optional_and_parses_fields() {
        // 旧 engine 无 llm_metrics 字段仍能解析
        let old: BotStatus = serde_json::from_value(serde_json::json!({
            "running": true, "live": true, "llm_enabled": true
        }))
        .unwrap();
        assert!(old.llm_metrics.is_none());

        // 新 engine 带 llm_metrics 对象
        let now: BotStatus = serde_json::from_value(serde_json::json!({
            "running": true, "live": true,
            "llm_metrics": {
                "chat_calls": 12, "judge_calls": 3, "failures": 1,
                "prompt_tokens": 1000, "completion_tokens": 200, "cache_hit_tokens": 600,
                "last_latency_ms": 850, "failover_count": 2,
                "last_failover": "主模型(rate_limit) → 备选模型 b 接管成功",
                "fallback_models": ["b"]
            }
        }))
        .unwrap();
        let m = now.llm_metrics.unwrap();
        assert_eq!(m.chat_calls, 12);
        assert_eq!(m.cache_hit_percent(), Some(60));
        assert_eq!(m.total_tokens_short(), "1200");
        assert_eq!(m.fallback_models, vec!["b"]);

        let big = LlmMetricsData {
            prompt_tokens: 20_000,
            completion_tokens: 5_000,
            ..Default::default()
        };
        assert_eq!(big.total_tokens_short(), "2.5万");
        assert_eq!(LlmMetricsData::default().cache_hit_percent(), None);
    }

    #[test]
    fn decision_badge_labels_regex_and_command_sources() {
        let base = DecisionEvent {
            source: Some("regex".into()),
            action: Some("replied".into()),
            reply: Some("ok".into()),
            ..Default::default()
        };
        assert_eq!(base.badge(), "自动回复 · 正则匹配");
        let cmd = DecisionEvent {
            source: Some("command".into()),
            ..base
        };
        assert_eq!(cmd.badge(), "自动回复 · 指令");
    }
}
