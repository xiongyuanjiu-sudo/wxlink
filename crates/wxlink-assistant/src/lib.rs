//! 配置、上下文、规则与决策。消息来源及执行决策的服务由宿主负责。

pub mod agent;
pub mod billing;
pub mod commands;

pub mod config;
pub mod config_check;
pub mod config_watch;
pub mod context;
pub mod context_builder;
pub mod decision;
pub use decision::DecisionRuntime;
pub mod draft;
pub mod llm_bridge;
pub mod llm_runner;
pub mod mood;
pub mod mood_store;
pub mod paths;
pub mod persona;
pub mod reply_style;
pub mod responder;
pub mod rules;
pub mod safety;
pub mod session;
pub mod session_overrides;

pub use config::{
    ActiveReplyConfig, AgentConfig, BotConfig, McpToolConfig, MultimodalConfig, PersonaPreset,
    SafetyConfig, SegmentedReplyConfig,
};
pub use config_watch::ConfigWatcher;
pub use context::{ContextConfig, Prepared, StateBlock, Stats as ContextStats, Turn};
pub use draft::{Draft, DraftStore};
pub use llm_bridge::LlmSettings;
pub use llm_runner::LlmMetrics;
pub use mood::{MoodBook, MoodState};

pub use responder::{llm_enabled_of, Decision, ReplySource, Responder};
pub use rules::RuleSet;

pub use wxlink_state::pricing::{builtin_price, resolve_price, ModelPrice, PriceOverride};
