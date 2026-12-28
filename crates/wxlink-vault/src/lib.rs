//! 非聊天数据库的读取层（离线 Vault 与零注入实时只读快照共用）。
//!
//! `dbbackup` 仓库保存的是解密后的原始 SQLite 对象；本 crate 只读这些对象（或
//! `decrypt`/`dbbackup restore` 产出的明文目录、引擎侧已建立的只读快照连接），
//! 把朋友圈、收藏夹、通讯录/好友、群成员与撤回归档整理成稳定的 JSON 模型。
//! 它不连接微信进程，也不把原始库里的 CDN 令牌、媒体解密 key 或带签名的 URL 暴露给调用方。
//!
//! 除 `query_moments`/`query_favorites`/`group_members`/`query_contacts` 这类接收 [`Vault`] 的
//! 离线入口外，同时提供 `query_moments_conn`/`query_favorites_conn`/`group_members_conn`/
//! `query_contacts_conn` 接收已有 `&rusqlite::Connection`（调用方须保证只读/`query_only`），
//! 供零注入实时快照后端与离线 Vault 复用完全相同的解析、脱敏和过滤逻辑。

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

pub mod contacts;
pub mod favorites;
pub mod groups;
pub mod isaac;
pub mod moments;
pub mod recalls;
pub mod repository;
pub mod source;
mod xml_util;

pub use contacts::{query_contacts, query_contacts_conn, ContactQuery, ContactView, ContactsPage};
pub use favorites::{
    query_favorites, query_favorites_conn, FavoriteQuery, FavoriteType, FavoriteView, FavoritesPage,
};
pub use groups::{
    group_members, group_members_conn, GroupMemberView, GroupMembersView, GroupQuery,
};
pub use isaac::{decrypt_moments_media, isaac64_keystream, sniff_media_format};
pub use moments::{
    decrypt_moment_media_file, query_moments, query_moments_conn, MomentLocation, MomentMediaView,
    MomentQuery, MomentView, MomentsPage,
};
pub use recalls::{
    query_recalls, recall_sync, RecallArchive, RecallQuery, RecallSyncReport, RecallView,
    RecallsPage,
};
pub use source::{Vault, VaultDatabase, VaultMode};

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Schema(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("数据库错误：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("文件错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, VaultError>;

/// 把一个数据库错误分开成“文件/结构不合法”和可继续查询的普通错误。
fn map_db_error(context: &str, error: rusqlite::Error) -> VaultError {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("not a database")
        || lower.contains("malformed")
        || lower.contains("unsupported file format")
        || lower.contains("database disk image is malformed")
    {
        VaultError::Invalid(format!("{context} 不是可读的明文 SQLite：{text}"))
    } else if lower.contains("no such column") || lower.contains("no such table") {
        VaultError::Schema(format!("{context} 表结构不符合预期：{text}"))
    } else {
        VaultError::Database(error)
    }
}

/// 解析 JSON 时间参数为 Unix 秒：支持整数/浮点数字、`YYYY-MM-DD` / `YYYY-MM-DD HH:MM:SS`
/// 日期字符串或整数字符串；空串、非法日期与其它 JSON 类型返回 `None`。
/// 语义与 `wxlink-catalog` 的 `parse_time_value` 完全一致。
pub fn parse_time_value(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(v) = s.parse::<i64>() {
                return Some(v);
            }
            wxlink_common::time::parse_time_spec(s).ok()
        }
        _ => None,
    }
}

pub(crate) fn open_read_only(path: &Path, label: &str) -> Result<Connection> {
    let meta = std::fs::metadata(path).map_err(|e| {
        VaultError::Unavailable(format!("{label} 不存在或不可读（{}）：{e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(VaultError::Unavailable(format!(
            "{label} 不是普通文件：{}",
            path.display()
        )));
    }
    let absolute = std::path::absolute(path)?;
    let mut wal = absolute.as_os_str().to_os_string();
    wal.push("-wal");
    let (target, flags) = if PathBuf::from(&wal).is_file() {
        (absolute, OpenFlags::SQLITE_OPEN_READ_ONLY)
    } else {
        (
            PathBuf::from(sqlite_immutable_uri(&absolute)),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
    };
    let conn = Connection::open_with_flags(target, flags).map_err(|e| map_db_error(label, e))?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file:");
    if !raw.starts_with('/') {
        uri.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'_' | b'-' | b'.' | b'~') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND lower(name)=lower(?1)",
        [name],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub(crate) fn cell_to_string(value: rusqlite::types::ValueRef<'_>) -> String {
    match value {
        rusqlite::types::ValueRef::Null => String::new(),
        rusqlite::types::ValueRef::Integer(v) => v.to_string(),
        rusqlite::types::ValueRef::Real(v) => v.to_string(),
        rusqlite::types::ValueRef::Text(v) => String::from_utf8_lossy(v).into_owned(),
        rusqlite::types::ValueRef::Blob(v) => String::from_utf8_lossy(v).into_owned(),
    }
}

fn trim_blank(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_time_value_matches_catalog_semantics() {
        assert_eq!(
            parse_time_value(&json!(1_700_000_000i64)),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_time_value(&json!(1_700_000_000.5)),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_time_value(&json!(" 1700000000 ")),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_time_value(&json!("1970-01-01 00:00:10")),
            wxlink_common::time::parse_time_spec("1970-01-01 00:00:10").ok()
        );
        assert_eq!(
            parse_time_value(&json!("2025-01-02")),
            wxlink_common::time::parse_time_spec("2025-01-02").ok()
        );
        assert!(parse_time_value(&json!("")).is_none());
        assert!(parse_time_value(&json!("   ")).is_none());
        assert!(parse_time_value(&json!("2025-02-30")).is_none());
        assert!(parse_time_value(&json!("not a date")).is_none());
        assert!(parse_time_value(&json!(null)).is_none());
        assert!(parse_time_value(&json!(true)).is_none());
        assert!(parse_time_value(&json!([1])).is_none());
    }
}
