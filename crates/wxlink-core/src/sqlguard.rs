//! 兼容入口：只读 SQL 校验规则归 [`wxlink_sqlite_guard::sqlguard`] 所有。
//!
//! 规则实现在无内部依赖的护栏库里；这里只把它的 `SqlGuardError` 映射回 core
//! 既有的 `WxError::Database`，让旧调用方继续拿到相同错误码和中文原因。

use crate::error::{Result, WxError};

pub use wxlink_sqlite_guard::sqlguard::ensure_limit;

/// 校验 SQL 是否允许执行；拒绝原因与旧接口保持相同的 `WxError::Database` 语义。
pub fn check(sql: &str) -> Result<()> {
    wxlink_sqlite_guard::sqlguard::check(sql).map_err(|e| WxError::Database(e.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_sql_keeps_legacy_database_error_and_reason() {
        let err = check("DELETE FROM contact").unwrap_err();
        assert!(matches!(err, WxError::Database(_)));
        assert_eq!(err.code(), "database_error");
        assert!(err.to_string().contains("只允许只读查询"));
    }
}
