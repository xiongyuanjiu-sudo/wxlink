//! 数据层 —— 在微信进程内存里找 SQLite 句柄并执行只读 SQL。
//!
//! # 原理
//!
//! 微信用 SQLCipher 打开了数据库，但我们**不需要密钥**：
//! 微信自己已经把库解密在内存里了，我们只要拿到它的 `sqlite3*` 句柄，
//! 用微信自己的 sqlite3 API 表执行查询即可。
//!
//! ## 怎么找句柄
//!
//! `sqlite3` 结构体的第一个字段就是 `sqlite3_vfs*`。
//! 而这个 vfs 指针在 `Weixin.dll + VFS_RVA` 处（全局静态）。
//! 所以在进程内存里搜「值 == 那个 vfs 地址」的 8 字节，就是候选句柄。
//!
//! 实测：572 个候选 -> 32 个真库。
//!
//! ## 怎么验证候选
//!
//! 1. `sqlite3_errcode(h)` 返回 0 或 21（21 = SQLITE_MISUSE）
//! 2. `sqlite3_prepare(h, "PRAGMA database_list")` 成功
//! 3. 取第 2 列拿到库文件路径
//!
//! 只有三条都过才认。宁缺毋滥 —— 误认一个会崩微信。

pub mod conn;
pub mod query;

pub use conn::{discover, DbHandle, Discovery};
pub use query::{QueryResult, SqlValue};
