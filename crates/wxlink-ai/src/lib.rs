//! 模型客户端。消息由调用方提供，客户端不查找历史数据或读取业务配置文件。
pub mod catalog;
pub mod http;
pub mod llm;
pub mod model;

pub use model::{
    CancelFlag, ChatModel, CompletionRequest, CompletionResponse, LlmError, TokenUsage,
};
