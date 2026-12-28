//! SQL 安全层 —— 防止查询拖死微信。
//!
//! # 背景
//!
//! 2026-11-10 00:25 的一次 `SELECT ... FROM SessionTable` 让微信进程崩溃。
//! 那次查询进入了微信自己的逻辑并卡住，最终拖垮整个进程。
//!
//! 这次事故说明：**"只读"不等于"安全"**。
//! 有些表背后是虚拟表或带触发器的视图，查询会触发副作用。
//!
//! # 对策
//!
//! 1. **只允许 SELECT** —— 拒绝任何写操作、PRAGMA、ATTACH
//! 2. **黑名单敏感表** —— 已知会卡死的表直接拒绝
//! 3. **限制 LIMIT** —— 强制不超过 500 行（db-reader 本来也这样）
//! 4. **SEH 兜底** —— 真出事也不会带走进程

use std::borrow::Cow;
use std::fmt;

/// 只读查询被安全策略拒绝。字符串就是给用户看的中文原因；本库不依赖 core 的错误类型，
/// `wxlink-core` 在兼容包装层把它映射回旧的 `WxError::Database` 变体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlGuardError(pub String);

impl fmt::Display for SqlGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SqlGuardError {}

type Result<T> = std::result::Result<T, SqlGuardError>;

/// 已知查询会出问题的表（前缀匹配）。
///
/// `SessionTable` 会让微信内部进入某个锁，实测导致进程崩溃。
const BLOCKED_TABLES: &[&str] = &[
    "SessionTable",
    "SessionUnreadListTable",
    "SessionUnreadStatTable",
    "SessionDraft",
    "SessionDeleteTable",
];

/// 预计算大写黑名单：check 在循环里只做借用窗口比对，不为常量重复分配 String。
const BLOCKED_TABLES_UPPER: [&str; 5] = [
    "SESSIONTABLE",
    "SESSIONUNREADLISTTABLE",
    "SESSIONUNREADSTATTABLE",
    "SESSIONDRAFT",
    "SESSIONDELETETABLE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token<'a> {
    /// 未加引号的标识符或关键字（借用原 SQL 切片，避免每 token 堆分配）。
    Word(&'a str),
    /// 双引号 / 反引号 / 方括号括起的标识符内部名称；无转义时零分配借用。
    QuotedIdent(Cow<'a, str>),
    /// 单个标点符号（这里主要关心分号 `;`）。
    Punct(char),
}

/// 词法扫描 SQLite SQL：准确区分 `--`/`/*...*/` 注释、`'...'` 字符串与标识符，
/// 防止注释里的单引号错位掩码或 `WITH ... DELETE` 写语句绕过安全拦截。
fn tokenize_sql(sql: &str) -> Result<Vec<Token<'_>>> {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // 单行注释 `-- ...`
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // 块注释 `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(SqlGuardError("SQL 块注释 /* 未闭合".into()));
            }
            continue;
        }

        // 单引号字符串字面量 `'...'`（内部内容跳过，仅校验闭合）
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(SqlGuardError("SQL 字符串引号未闭合".into()));
            }
            continue;
        }

        // 双引号或反引号标识符（UTF-8 续字节 >=0x80，按字节扫 ASCII 引号不会切坏多字节字符）。
        if b == b'"' || b == b'`' {
            let start = i + 1;
            let mut pos = start;
            let mut close_at = None;
            let mut first_escape = None;
            while pos < bytes.len() {
                if bytes[pos] == b {
                    if bytes.get(pos + 1) == Some(&b) {
                        if first_escape.is_none() {
                            first_escape = Some(pos);
                        }
                        pos += 2;
                        continue;
                    }
                    close_at = Some(pos);
                    break;
                }
                pos += 1;
            }
            let Some(end) = close_at else {
                return Err(SqlGuardError("SQL 标识符引号未闭合".into()));
            };
            i = end + 1;
            match first_escape {
                None => tokens.push(Token::QuotedIdent(Cow::Borrowed(&sql[start..end]))),
                Some(esc_start) => {
                    // 只有存在 "" / `` 转义时才分配 Owned 并还原双写引号，保持原语义。
                    let mut ident = String::with_capacity(end - start);
                    ident.push_str(&sql[start..esc_start]);
                    let mut p = esc_start;
                    while p < end {
                        if bytes[p] == b && bytes.get(p + 1) == Some(&b) {
                            ident.push(b as char);
                            p += 2;
                        } else {
                            let ch = sql[p..].chars().next().unwrap_or(' ');
                            ident.push(ch);
                            p += ch.len_utf8();
                        }
                    }
                    tokens.push(Token::QuotedIdent(Cow::Owned(ident)));
                }
            }
            continue;
        }

        // 方括号标识符 `[...]`
        if b == b'[' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i >= bytes.len() {
                return Err(SqlGuardError("SQL 方括号标识符未闭合".into()));
            }
            tokens.push(Token::QuotedIdent(Cow::Borrowed(&sql[start..i])));
            i += 1;
            continue;
        }

        // 未加引号的关键字或标识符
        if b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii() {
            let start = i;
            for (off, ch) in sql[start..].char_indices() {
                if !(ch.is_alphanumeric() || ch == '_') {
                    i = start + off;
                    tokens.push(Token::Word(&sql[start..i]));
                    break;
                }
                if start + off + ch.len_utf8() == bytes.len() {
                    i = bytes.len();
                    tokens.push(Token::Word(&sql[start..]));
                    break;
                }
            }
            continue;
        }

        // 其他单字符标点
        let ch = sql[i..].chars().next().unwrap_or(' ');
        tokens.push(Token::Punct(ch));
        i += ch.len_utf8();
    }

    Ok(tokens)
}

/// 等价于 `hay.to_ascii_uppercase().contains(needle_upper)` 但零分配：
/// needle 是纯 ASCII，非 ASCII 字节不会与它相等，窗口全匹配即必为完整字符边界。
fn contains_upper_bytes(haystack: &[u8], needle_upper: &str) -> bool {
    let n = needle_upper.len();
    n > 0
        && haystack
            .windows(n)
            .any(|w| w.eq_ignore_ascii_case(needle_upper.as_bytes()))
}

/// 校验 SQL 是否允许执行。
pub fn check(sql: &str) -> Result<()> {
    let s = sql.trim();
    if s.is_empty() {
        return Err(SqlGuardError("SQL 为空".into()));
    }

    let tokens = tokenize_sql(s)?;
    let Some(first) = tokens.first() else {
        return Err(SqlGuardError("SQL 为空".into()));
    };

    // 1) 首 token 必须是完整关键字 SELECT / WITH（避免 SELECTIVE 之类前缀误放行）
    let head_ok = matches!(
        first,
        Token::Word(w) if w.eq_ignore_ascii_case("SELECT") || w.eq_ignore_ascii_case("WITH")
    );
    if !head_ok {
        // 只在拒绝分支构造大写串，保持原报错文案里的 HEAD 大写格式逐字节不变。
        let head = match first {
            Token::Word(w) => w.to_ascii_uppercase(),
            _ => String::new(),
        };
        return Err(SqlGuardError(format!(
            "只允许只读查询（SELECT/WITH），收到 {head:?}"
        )));
    }

    // 2) 拒绝多语句（仅允许末尾可选的一个分号）
    let active_tokens = if matches!(tokens.last(), Some(Token::Punct(';'))) {
        &tokens[..tokens.len() - 1]
    } else {
        &tokens[..]
    };
    if active_tokens.iter().any(|t| matches!(t, Token::Punct(';'))) {
        return Err(SqlGuardError("不允许多条语句（检测到分号）".into()));
    }

    // 3) 敏感表黑名单 & 4) 危险关键字/写操作拦截
    const BLOCKED_KEYWORDS: &[&str] = &[
        "LOAD_EXTENSION",
        "ATTACH",
        "PRAGMA",
        "VACUUM",
        "REINDEX",
        "DELETE",
        "UPDATE",
        "INSERT",
        "REPLACE",
        "DROP",
        "ALTER",
        "CREATE",
    ];

    for tok in active_tokens {
        let bytes = match tok {
            Token::Word(w) => w.as_bytes(),
            Token::QuotedIdent(ident) => ident.as_bytes(),
            Token::Punct(_) => continue,
        };

        for (orig, upper_pat) in BLOCKED_TABLES.iter().zip(BLOCKED_TABLES_UPPER.iter()) {
            // 保持原子串包含语义（如 SessionDraft_x 同样拦截），不改成相等比较。
            if contains_upper_bytes(bytes, upper_pat) {
                return Err(SqlGuardError(format!(
                    "表 {orig} 已知会导致微信卡死，已禁用。\n\
                     如果是想查会话列表，请改用 contact.db 或直接读 message 表。\n\
                     这个限制来自 2026-11-10 的一次崩溃事故。"
                )));
            }
        }

        if let Token::Word(w) = tok {
            if BLOCKED_KEYWORDS.iter().any(|kw| w.eq_ignore_ascii_case(kw)) {
                return Err(SqlGuardError(format!(
                    "不允许使用 {}",
                    w.to_ascii_uppercase()
                )));
            }
        }
    }

    Ok(())
}

/// 给查询加 LIMIT（如果用户没在注释/字符串/引号标识符里、且括号深度 0 显式指定 LIMIT）。
pub fn ensure_limit(sql: &str, max: usize) -> String {
    if let Ok(tokens) = tokenize_sql(sql) {
        // 子查询里的 LIMIT 限制不了外层行数，只认顶层括号深度 0 的 LIMIT 关键字。
        let mut depth = 0usize;
        let has_top_limit = tokens.iter().any(|t| match t {
            Token::Punct('(') => {
                depth += 1;
                false
            }
            Token::Punct(')') => {
                depth = depth.saturating_sub(1);
                false
            }
            Token::Word(w) if depth == 0 => w.eq_ignore_ascii_case("LIMIT"),
            _ => false,
        });
        if has_top_limit {
            return sql.to_string();
        }
    }
    let trimmed = sql.trim_end().trim_end_matches(';').trim_end();
    // 若结尾停在单行 `--` 注释中且没有换行，补充换行再拼 LIMIT，避免 LIMIT 被注释吞掉。
    let last_line = trimmed.rsplit('\n').next().unwrap_or("");
    let ends_in_line_comment = last_line.contains("--");
    if ends_in_line_comment {
        format!("{trimmed}\nLIMIT {max}")
    } else {
        format!("{trimmed} LIMIT {max}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_select() {
        assert!(check("SELECT * FROM contact").is_ok());
        assert!(check("select count(*) from contact").is_ok());
        assert!(check("WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        // 合法列名包含敏感子串时不应误拦截
        assert!(check("SELECT created_at, attachment_id FROM contact").is_ok());
    }

    #[test]
    fn rejects_writes() {
        assert!(check("DELETE FROM contact").is_err());
        assert!(check("UPDATE contact SET x=1").is_err());
        assert!(check("INSERT INTO contact VALUES(1)").is_err());
        assert!(check("DROP TABLE contact").is_err());
        assert!(check("WITH x AS (SELECT 1) DELETE FROM contact").is_err());
        assert!(check("SELECTIVE FROM contact").is_err());
    }

    #[test]
    fn rejects_blocked_tables() {
        // 这是崩溃事故的直接对策
        assert!(check("SELECT * FROM SessionTable").is_err());
        assert!(check("select * from SessionTable limit 5").is_err());
        assert!(check("SELECT * FROM \"SessionTable\"").is_err());
        assert!(check("SELECT * FROM /* ' */ SessionTable /* ' */").is_err());
    }

    #[test]
    fn rejects_multi_statement() {
        assert!(check("SELECT 1; SELECT 2").is_err());
        assert!(check("SELECT 1;").is_ok());
        assert!(check("SELECT 1 -- '\n; DELETE FROM contact -- '").is_err());
    }

    #[test]
    fn rejects_pragma() {
        assert!(check("PRAGMA database_list").is_err());
    }

    #[test]
    fn allows_special_chars_inside_string_literals_only() {
        assert!(check("SELECT username FROM contact WHERE nick_name LIKE '%a;b%'").is_ok());
        assert!(
            check("SELECT username FROM contact WHERE nick_name LIKE '%pragma''test%'").is_ok()
        );
        assert!(
            check("SELECT username FROM contact WHERE nick_name LIKE '%SessionTable%'").is_ok()
        );
        assert!(check("SELECT username FROM contact -- don't fail").is_ok());
        assert!(
            check("SELECT username FROM contact WHERE nick_name = 'x'; DROP TABLE contact")
                .is_err()
        );
        assert!(check("SELECT username FROM contact WHERE nick_name = 'unclosed").is_err());
        assert!(check("SELECT load_extension('evil.dll')").is_err());
    }

    #[test]
    fn adds_limit() {
        assert!(ensure_limit("SELECT * FROM contact", 100).ends_with("LIMIT 100"));
        assert_eq!(
            ensure_limit("SELECT * FROM contact LIMIT 5", 100),
            "SELECT * FROM contact LIMIT 5"
        );
        assert!(
            ensure_limit("SELECT * FROM contact WHERE msg LIKE '% limit %'", 100)
                .ends_with("LIMIT 100")
        );
        assert!(
            ensure_limit("SELECT * FROM contact LIMIT\n5", 100) == "SELECT * FROM contact LIMIT\n5"
        );
        assert!(ensure_limit("SELECT * FROM contact -- tail", 100).ends_with("\nLIMIT 100"));
    }

    #[test]
    fn rejects_quoted_ident_and_cte_bypass_attempts() {
        assert!(check("SELECT * FROM [SessionTable]").is_err());
        assert!(check("SELECT * FROM `SessionTable`").is_err());
        assert!(check("WITH a AS (SELECT 1) UPDATE contact SET nick_name='x'").is_err());
        assert!(check("WITH a AS (SELECT 1) PRAGMA table_info(contact)").is_err());
        assert!(check("SELECT * FROM contact /* comment */ ; DROP TABLE contact").is_err());
        assert!(ensure_limit("SELECT 'SELECT 1 LIMIT 99' FROM contact", 50).ends_with("LIMIT 50"));
    }

    #[test]
    fn blocked_table_case_insensitive_substring_keeps_exact_error_message() {
        let expected_session = "表 SessionTable 已知会导致微信卡死，已禁用。\n\
             如果是想查会话列表，请改用 contact.db 或直接读 message 表。\n\
             这个限制来自 2026-11-10 的一次崩溃事故。";
        for sql in [
            "SELECT * FROM sessiontable",
            "SELECT * FROM \"sEsSiOnTaBlE\"",
            "SELECT * FROM [SESSIONTABLE_extra]",
            "SELECT * FROM `pre_sessiontable`",
        ] {
            let err = check(sql).unwrap_err();
            assert_eq!(err.0, expected_session, "SQL: {sql}");
        }
        let draft_msg = check("SELECT * FROM sessiondraft_x").unwrap_err().0;
        assert_eq!(
            draft_msg,
            "表 SessionDraft 已知会导致微信卡死，已禁用。\n\
             如果是想查会话列表，请改用 contact.db 或直接读 message 表。\n\
             这个限制来自 2026-11-10 的一次崩溃事故。"
        );
        // 双写引号转义还原后子串仍要命中
        assert!(check("SELECT * FROM \"x\"\"SessionTable\"").is_err());
        assert!(check("SELECT \"a\"\"b\" FROM contact").is_ok());
    }

    #[test]
    fn check_error_text_matches_legacy_uppercase_format() {
        assert_eq!(
            check("selective from contact").unwrap_err().0,
            "只允许只读查询（SELECT/WITH），收到 \"SELECTIVE\""
        );
        assert_eq!(
            check("select * from contact; delete from contact")
                .unwrap_err()
                .0,
            "不允许多条语句（检测到分号）"
        );
        assert_eq!(
            check("with x as (select 1) delete from contact")
                .unwrap_err()
                .0,
            "不允许使用 DELETE"
        );
        // QuotedIdent 里的关键字不算写操作关键字（与原 check_kw=false 一致）
        assert!(check("SELECT \"pragma\" FROM contact").is_ok());
    }

    #[test]
    fn ensure_limit_only_treats_top_level_limit_keyword_as_limit() {
        assert_eq!(
            ensure_limit("SELECT * FROM (SELECT * FROM t LIMIT 5) x", 500),
            "SELECT * FROM (SELECT * FROM t LIMIT 5) x LIMIT 500"
        );
        assert_eq!(
            ensure_limit("SELECT 'limit' FROM t", 50),
            "SELECT 'limit' FROM t LIMIT 50"
        );
        assert_eq!(
            ensure_limit("SELECT \"limit\", [limit], `limit` FROM t", 50),
            "SELECT \"limit\", [limit], `limit` FROM t LIMIT 50"
        );
        assert_eq!(
            ensure_limit("SELECT * FROM t LIMIT 7", 50),
            "SELECT * FROM t LIMIT 7"
        );
        assert_eq!(
            ensure_limit("SELECT * FROM (SELECT * FROM t LIMIT 5) x LIMIT 9", 50),
            "SELECT * FROM (SELECT * FROM t LIMIT 5) x LIMIT 9"
        );
        assert_eq!(
            ensure_limit(
                "SELECT (SELECT count(*) FROM t) FROM contact WHERE id IN (1, 2)",
                20
            ),
            "SELECT (SELECT count(*) FROM t) FROM contact WHERE id IN (1, 2) LIMIT 20"
        );
    }
}
