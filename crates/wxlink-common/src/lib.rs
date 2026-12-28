//! 跨入口共享的默认值、时间和诊断报告，不依赖任何服务或通信协议。
pub mod crash;
pub mod diagnostics;
pub mod error;
pub mod reflective_abi;
pub mod text;
pub mod time;
#[cfg(windows)]
pub mod win_acl;
pub mod defaults {
    pub const DEFAULT_LLM_MODEL: &str = "deepseek-v4.1-flash";
    pub const DEFAULT_LLM_MAX_TOKENS: u32 = 300;
    pub const DEFAULT_LLM_TEMPERATURE: f32 = 0.8;
    pub const DEFAULT_LLM_TIMEOUT_SECS: u64 = 30;
    pub const MAX_CONTEXT_TOKENS: usize = 150_000;
    pub const DEFAULT_CONTEXT_TOKENS: usize = MAX_CONTEXT_TOKENS;
    pub const DEFAULT_CONTEXT_RECENT: usize = 8;
}
