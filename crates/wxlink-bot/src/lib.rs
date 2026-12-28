//! 宿主运行时与兼容入口。离线决策方可直接依赖 wxlink-assistant。
#[cfg(feature = "host")]
pub mod control_server;
#[cfg(feature = "host")]
pub mod history_source;
pub mod llm_probe;
pub mod model_exec;
pub mod runtime;
mod source;
pub mod supervisor;
pub use runtime::{preview_with_responder, BotRuntime, Outcome, PreviewResult, Stats};
pub use source::MessageSource;
pub use wxlink_assistant::*;
