//! 界面视图。每个区域一个模块，只负责「把状态摆到屏幕上」。
//!
//! # 为什么视图函数返回「动作」而不是直接改状态
//!
//! 视图拿到的是 &AppState，改不了状态，也就不可能悄悄发请求。
//! 它只能报告「用户点了什么」，由 main 里的应用决定怎么处理。
//! 这样每个区域的绘制逻辑可以脱离网络、脱离线程单独推理。
//!
//! 唯一的例外是 [`config`] 与 [`browse`]：表单/筛选输入要就地改草稿字段，
//! 拿的是 `&mut ConfigState` / `&mut BrowseState` 分片而不是整个 `AppState` ——
//! 它们还是不认识网络和线程，改完之后依然只返回一个「动作」。

pub mod browse;
pub mod catalog;
pub mod chat;
pub mod config;
pub mod drafts;
pub mod engine_panel;
pub mod logs;
pub mod picker;
pub mod recall_settings;
pub mod sessions;
pub mod topbar;
