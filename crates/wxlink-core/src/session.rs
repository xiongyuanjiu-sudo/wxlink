//! 兼容入口：消息表命名规则已经归 `wxlink-message::session` 所有。
//!
//! 这里只转发旧路径 `wxlink_core::session::table_of` 等，规则和回归测试不再
//! 由 core 拥有；离线库可直接依赖 message，不必为了表名引入 core。

pub use wxlink_message::session::{is_msg_table, md5_of_table, table_of};
