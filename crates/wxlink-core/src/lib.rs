//! wxlink-core —— 微信操作的核心逻辑。
//!
//! 分层：
//!
//! - [`profile`]  RVA 表与版本适配
//! - [`parse`]    消息内容解析（zstd + XML）
//! - [`xml`]      极简 XML DOM
//! - [`data`]     SQLite 读取（后续）
//! - [`wechat`]   进程发现与注入（后续）

pub mod adapt;
pub mod archive;
pub mod archive_crypto;
pub mod bot_lease;
pub mod census;
pub mod cipher;
#[cfg(windows)]
pub use wxlink_probe::data;
pub mod debug;
#[cfg(windows)]
pub mod discover;
pub use wxlink_common::error;
pub mod export;
pub mod export_fmt;
pub mod group;
pub use wxlink_probe::payload_ipc;
#[cfg(windows)]
pub mod keyfind;
pub mod keyring;
#[cfg(windows)]
pub mod live_read;
pub mod media;
pub mod recall_guard;
pub use wxlink_probe::profile;
#[cfg(windows)]
pub mod resident_read;
pub mod runtime;
#[cfg(windows)]
pub mod scan;
pub mod send_audit;
pub use wxlink_probe::seh;
pub use wxlink_probe::send;
pub mod sender;
#[cfg(windows)]
pub mod service;
pub mod session;
pub mod sqlguard;
#[cfg(windows)]
pub mod walwatch;
#[cfg(windows)]
pub mod watch;
#[cfg(windows)]
pub mod wechat;

// 已拆分模块只在旧入口转发，现有使用方可逐步改用各自的独立库。
#[cfg(windows)]
pub use data::{DbHandle, Discovery, QueryResult, SqlValue};
#[cfg(windows)]
pub use discover::{discover_sessions, ActiveSession, ReverseMap};
pub use error::{Result, WxError};
pub use msgtype::{decode, MsgType, TypeInfo};
pub use parse::{parse_message, type_name, ParsedMessage};
pub use profile::{Profile, ProfileSet};
pub use session::table_of;
pub use wxlink_ai::{http, llm};
pub use wxlink_message::{contact, msgtype, parse, xml, Contact};
pub use wxlink_state::{quota, ratelimit};
