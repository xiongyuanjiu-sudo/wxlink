//! UIA 路线的错误分类。
//!
//! 错误码给机器判断**能不能重试**：按钮没按下去可以重试；输入框已经清空但
//! 看不到发出的气泡时不能重试，因为消息可能已经真实送达。

use serde::Serialize;

/// wxlink-uia 的统一错误。
#[derive(Debug, thiserror::Error)]
pub enum UiaError {
    #[error("未找到微信主窗口（mmui::MainWindow）")]
    WindowNotFound,
    #[error("窗口句柄无效：{0}")]
    InvalidWindow(String),
    #[error("当前微信界面缺少 {0}")]
    ControlNotFound(String),
    #[error("{0} 不支持所需的 UIA 模式")]
    PatternUnavailable(String),
    #[error("参数错误：{0}")]
    InvalidArgument(String),
    #[error("微信界面状态不符合预期：{0}")]
    StateMismatch(String),
    #[error("等待微信界面更新超时：{0}")]
    Timeout(String),
    #[error("发送结果不确定，禁止自动重试：{0}")]
    SendUncertain(String),
    #[error("UIA/COM 调用失败（{context}）：{source}")]
    Windows {
        context: String,
        #[source]
        source: windows::core::Error,
    },
}

pub type Result<T> = std::result::Result<T, UiaError>;

impl UiaError {
    /// 稳定的机器错误码，MCP 工具和 CLI `--json` 失败时输出。
    pub fn code(&self) -> &'static str {
        match self {
            Self::WindowNotFound => "uia_window_not_found",
            Self::InvalidWindow(_) => "uia_window_not_found",
            Self::ControlNotFound(_) => "uia_control_not_found",
            Self::PatternUnavailable(_) => "uia_pattern_unavailable",
            Self::InvalidArgument(_) => "uia_invalid_argument",
            Self::StateMismatch(_) => "uia_state_mismatch",
            Self::Timeout(_) => "uia_timeout",
            Self::SendUncertain(_) => "uia_send_uncertain",
            Self::Windows { .. } => "uia_failed",
        }
    }

    /// 调用方是否可以在**没有产生副作用迹象**时重试。
    ///
    /// 只有一开始就找不到微信窗口时返回 true（此时还没产生任何界面动作）。
    /// 其余错误一律保守为 false：`SendUncertain` 自不必说，泛化的 COM 错误或
    /// `StateMismatch` 也可能发生在已经投递点击之后，不能仅凭错误类型自动重发。
    pub fn retryable(&self) -> bool {
        matches!(self, Self::WindowNotFound)
    }

    pub(crate) fn windows(context: impl Into<String>, source: windows::core::Error) -> Self {
        Self::Windows {
            context: context.into(),
            source,
        }
    }
}

/// 给 JSON 调用方的错误负载。
#[derive(Debug, Serialize)]
pub struct UiaErrorInfo {
    pub ok: bool,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl From<&UiaError> for UiaErrorInfo {
    fn from(error: &UiaError) -> Self {
        Self {
            ok: false,
            code: error.code(),
            message: error.to_string(),
            retryable: error.retryable(),
        }
    }
}
