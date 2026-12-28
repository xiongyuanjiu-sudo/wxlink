//! 统一错误类型。
//!
//! 设计原则：**每个错误都要能告诉调用方"哪里出了问题、下一步该干什么"**。
//! 不要把底层错误原样往上抛，调用方看不懂。

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, WxError>;

#[derive(Debug, thiserror::Error)]
pub enum WxError {
    #[error("微信没有运行")]
    NotRunning,

    #[error("微信主进程 (pid={pid}) 无响应")]
    NotResponding { pid: u32 },

    #[error("找不到 Weixin.dll")]
    DllNotFound,

    #[error(
        "微信版本不匹配：\n  实际 {actual}\n  已知 profile {known:?}\n\
         请为这个版本新建 profile 文件（参考 profiles/4.1.15.56.toml）"
    )]
    VersionMismatch { actual: String, known: Vec<String> },

    #[error("profile 里缺少字段 {0}")]
    ProfileMissingField(&'static str),

    #[error("注入失败：{0}")]
    InjectFailed(String),

    #[error("发送失败：{0}")]
    SendFailed(String),

    /// 版本护栏触发的暂停（Weixin.dll 变化 / profile 未验证等）。
    ///
    /// 和普通发送失败区分开：调用方/界面需要知道「不是网络或参数问题，
    /// 是当前微信版本不再受信任，必须先处理版本适配」。
    #[error("发送已暂停：{reason}\n处理建议：{guidance}")]
    SendPaused { reason: String, guidance: String },

    /// 跨进程 bot 租约已被其它实例（独立 wxlink-bot 或另一个 engine）持有。
    #[error("自动回复已在其它实例运行（{holder}），不能双开以免重复回复。请先停止对方实例再启动")]
    BotRunnerBusy { holder: String },

    #[error("目标 {target:?} 不在白名单 {allow:?} 内，拒绝发送")]
    NotAllowed { target: String, allow: Vec<String> },

    /// 被限流拒绝。
    ///
    /// **不是错误，是策略** —— 调用方应该据此决定等待还是放弃。
    #[error("发送被限流（{reason}）：{message}")]
    RateLimited {
        /// 机器可读原因：min_interval / per_target / global / quiet_hours
        reason: String,
        /// 人话说明
        message: String,
        /// 建议等待毫秒数（0 = 等待也解决不了，比如静音时段）
        retry_after_ms: u64,
    },

    #[error("数据库错误：{0}")]
    Database(String),

    #[error("找不到消息表 {0}")]
    TableNotFound(String),

    #[error("找不到联系人 {0:?}")]
    ContactNotFound(String),

    #[error("联系人 {name:?} 命中多个，无法确定：{candidates:?}")]
    ContactAmbiguous {
        name: String,
        candidates: Vec<String>,
    },

    #[error("消息解析失败：{0}")]
    ParseFailed(String),

    #[error("文件操作失败 {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{0}")]
    Other(String),
}

impl WxError {
    /// 给 MCP / CLI 用的简短错误码。
    pub fn code(&self) -> &'static str {
        match self {
            WxError::NotRunning => "not_running",
            WxError::NotResponding { .. } => "not_responding",
            WxError::DllNotFound => "dll_not_found",
            WxError::VersionMismatch { .. } => "version_mismatch",
            WxError::ProfileMissingField(_) => "profile_incomplete",
            WxError::InjectFailed(_) => "inject_failed",
            WxError::SendFailed(_) => "send_failed",
            WxError::SendPaused { .. } => "send_paused",
            WxError::BotRunnerBusy { .. } => "bot_runner_busy",
            WxError::RateLimited { .. } => "rate_limited",
            WxError::NotAllowed { .. } => "not_allowed",
            WxError::Database(_) => "database_error",
            WxError::TableNotFound(_) => "table_not_found",
            WxError::ContactNotFound(_) => "contact_not_found",
            WxError::ContactAmbiguous { .. } => "contact_ambiguous",
            WxError::ParseFailed(_) => "parse_failed",
            WxError::Io { .. } => "io_error",
            WxError::Other(_) => "error",
        }
    }
}
