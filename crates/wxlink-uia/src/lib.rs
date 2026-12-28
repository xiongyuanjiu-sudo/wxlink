//! WxLink 的外部 UIA 自动化路线。
//!
//! 只通过 Windows UI Automation 读取微信 Qt 界面，用 `PostMessage` 投递鼠标/
//! 字符消息完成写入；**不注入、不加载 payload、不读写微信数据目录**。它适合
//! 作为只读数据库链路的界面级补充与写入兜底，不替代 `wxlink-engine` 的注入
//! 发送主链路。
//!
//! # 与 engine 写链路的边界
//!
//! 这是外部界面操作，不是注入发送的客户端：它**不经过** engine 白名单、发送
//! 限流、版本护栏或 bot 草稿审批。两条写链路不能自动同时用于同一条消息。
//!
//! # 能力边界
//!
//! - 读取：原始视图里的可见会话、消息文本、图片占位名；回收列表不暴露离线项，
//!   翻历史要发滚轮消息并回到最新位置。
//! - 搜索/打开：`ValuePattern` 写前缀＋一个 `WM_CHAR` 触发实时搜索；结果项的
//!   `LegacyIAccessible.DoDefaultAction` 打开会话。`InvokePattern` 返回成功也
//!   不代表界面动作发生。
//! - 草稿/发送：`ValuePattern` 写输入框，顶层 HWND 的鼠标消息点发送；写入会让
//!   微信自己激活到前台，但不会移动物理指针或使用实体键盘。只有同时确认输入
//!   框清空、按钮禁用，且同一目标会话内目标文本可见条数较点击前基线增加才算送达；结果不确定时不自动重试。
//! - 只验证了微信 4.2.1.57 的正常单聊界面。群聊、富媒体详情、最小化/锁屏前台
//!   隔离没有保证。

mod client;
mod error;
mod input;
mod model;
mod parse;

pub use client::{OpenReceipt, Uia};
pub use error::{Result, UiaError, UiaErrorInfo};
pub use input::{foreground, post_click_screen, post_text_unit, post_wheel_screen};
pub use model::{
    DraftReceipt, History, MessageKind, MessageSnapshot, ScreenRect, SendOptions, SendReceipt,
    SendVerification, UiConversation, UiMessage, UiSearchResult, UiStatus,
};
