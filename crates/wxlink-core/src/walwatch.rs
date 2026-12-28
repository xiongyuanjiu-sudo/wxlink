//! 兼容入口：WAL 写入压力探测归 [`wxlink_sqlite_guard::walwatch`] 所有。
//!
//! 探测只读文件时间戳和大小，不需要 core、Service 或微信进程。新调用方，
//! 尤其是注入 DLL 的就近闸门，可直接依赖 `wxlink-sqlite-guard`。

pub use wxlink_sqlite_guard::walwatch::*;
