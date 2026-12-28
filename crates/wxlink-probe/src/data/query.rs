//! 用微信自己的 sqlite3 执行只读查询。
//!
//! ## 两个必须遵守的规则（都是踩坑换来的）
//!
//! 1. **必须用 `column_blob` + `column_bytes` 取字符串**，不能用 `column_text`。
//!    实测微信的 sqlite3 里 column_text 拿到的指针长度不对。
//! 2. **单条 SQL 最多 500 行**。超过要分页，否则会静默截断。

use std::ffi::{CStr, CString};
use std::os::raw::{c_int, c_void};

use crate::error::{Result, WxError};
use crate::seh;

use super::conn::SqliteApi;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// 零临时分配的 BLOB 小写 hex：只预分配一次目标 String，不经过逐字节 format! 中间 String。
fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len().saturating_mul(2));
    for &b in bytes {
        s.push(HEX_LOWER[(b >> 4) as usize] as char);
        s.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    s
}

/// 一列的值。
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl SqlValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SqlValue::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            SqlValue::Int(v) => Some(*v),
            SqlValue::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn type_tag(&self) -> char {
        match self {
            SqlValue::Null => 'n',
            SqlValue::Int(_) => 'i',
            SqlValue::Float(_) => 'f',
            SqlValue::Text(_) => 't',
            SqlValue::Blob(_) => 'b',
        }
    }

    pub fn to_display(&self) -> String {
        match self {
            SqlValue::Null => String::new(),
            SqlValue::Int(v) => v.to_string(),
            SqlValue::Float(v) => v.to_string(),
            SqlValue::Text(s) => s.clone(),
            SqlValue::Blob(b) => hex_lower(b),
        }
    }

    /// 按值消费转换展示文本：Text 直接复用原 String 缓冲，BLOB 转 hex 后立即释放原 Vec，
    /// 避免导出/批查时同时驻留「原始 q + 克隆后 rows」两份完整结果。
    pub fn into_display(self) -> String {
        match self {
            SqlValue::Null => String::new(),
            SqlValue::Int(v) => v.to_string(),
            SqlValue::Float(v) => v.to_string(),
            SqlValue::Text(s) => s,
            SqlValue::Blob(b) => hex_lower(&b),
        }
    }
}

/// 保留导出以兼容既有 `data::query::decode_hex` 调用方。
pub use crate::decode_hex;

/// 查询结果。
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
    /// 是否因为 500 行上限被截断
    pub truncated: bool,
}

impl QueryResult {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 取第一行第一列（用于 `SELECT count(*)`）。
    pub fn scalar(&self) -> Option<&SqlValue> {
        self.rows.first().and_then(|r| r.first())
    }

    /// 按列名取值的行迭代器。
    pub fn as_maps(&self) -> Vec<std::collections::BTreeMap<String, SqlValue>> {
        self.rows
            .iter()
            .map(|r| {
                self.columns
                    .iter()
                    .cloned()
                    .zip(r.iter().cloned())
                    .collect()
            })
            .collect()
    }
}

/// 单次查询默认行数上限。
///
/// 这个限制是为了防止误查大表把微信拖死（历史上真出过事）。
/// 但「备份导出」是明确要读全表的场景，所以提供 run_unlimited。
const MAX_ROWS: usize = 500;
const MAX_TEXT: usize = 1 << 20; // 1MB 单字段上限，防止读到坏指针
/// 单次查询累计 Text/Blob 读取字节硬上限（32 MiB）：行数上限防不住少数超大字段撑爆微信内存。
const MAX_QUERY_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const BYTE_BUDGET_ERR: &str = "结果集超过单次字节上限（32 MiB），请调小 limit 或按主键分批查询";

/// 把一行并入外层结果容器并累计读取字节；超预算显式报错，绝不静默截断行数伪装完整结果。
fn try_accumulate_row(
    out: &mut QueryResult,
    total_bytes: &mut usize,
    row: Vec<SqlValue>,
    row_bytes: usize,
    max_bytes: usize,
) -> Result<()> {
    let next = total_bytes.saturating_add(row_bytes);
    if next > max_bytes {
        return Err(WxError::Database(BYTE_BUDGET_ERR.to_string()));
    }
    *total_bytes = next;
    out.rows.push(row);
    Ok(())
}

/// 内层 SEH 返回后的唯一收尾点：先把外层句柄槽清零再做 best-effort finalize。
///
/// 无论内层返回 Ok、业务 Err 还是捕获到 SEH 异常码，只要句柄非空就恰好 finalize 一次；
/// finalize 单独再包一层 SEH，防止 SQLite 内部结构已损坏时二次 AV 逃出收尾。
fn settle_stmt<T, E, F, G>(
    handle_slot: &mut usize,
    inner: std::result::Result<std::result::Result<T, E>, u32>,
    seh_to_err: G,
    finalize: F,
) -> std::result::Result<T, E>
where
    F: FnOnce(usize),
    G: FnOnce(u32) -> E,
{
    let h = std::mem::take(handle_slot);
    if h != 0 {
        let _ = seh::protect(|| finalize(h));
    }
    match inner {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(code) => Err(seh_to_err(code)),
    }
}

/// 执行一条只读 SQL（默认 500 行上限）。
pub fn run(api: &SqliteApi, db: usize, sql: &str) -> Result<QueryResult> {
    run_with_limit(api, db, sql, MAX_ROWS)
}

/// 执行一条只读 SQL，**不限制行数**（仍受单次 32 MiB Text/Blob 字节预算保护）。
///
/// # 什么时候用
///
/// 只有「备份导出」这种明确要读全表且 SQL 自带小 LIMIT 的场景。超字节预算会显式返回 Err，
/// 调用方必须自己保证 SQL 带 LIMIT 或表规模可控 —— 否则可能触发预算上限中断。
pub fn run_unlimited(api: &SqliteApi, db: usize, sql: &str) -> Result<QueryResult> {
    run_with_limit(api, db, sql, usize::MAX)
}

/// 执行一条只读 SQL，带行数上限。
pub fn run_with_limit(
    api: &SqliteApi,
    db: usize,
    sql: &str,
    max_rows: usize,
) -> Result<QueryResult> {
    run_with_budget(api, db, sql, max_rows, MAX_QUERY_TOTAL_BYTES)
}

fn run_with_budget(
    api: &SqliteApi,
    db: usize,
    sql: &str,
    max_rows: usize,
    max_bytes: usize,
) -> Result<QueryResult> {
    let csql = CString::new(sql).map_err(|e| WxError::Database(format!("SQL 含 NUL: {e}")))?;

    // ★ stmt 与累积结果 out 必须声明在内层 protect 之外。
    // 若在 protect 闭包内声明，一旦 step/blob 中途 AV，C 层 SEH 会直接跳过闭包栈帧而不运行 Rust Drop：
    // stmt 未 finalize 会长占 SQLite 读游标让微信写库 BUSY，几十~几百 MB out 也会永久泄漏在微信里。
    // 放在外层后，内层 wxlink_seh_run 捕获异常会正常回到本函数，句柄与 out 的所有权都不丢。
    let mut stmt_handle: usize = 0;
    let stmt_ptr: *mut usize = &mut stmt_handle;
    let stmt_cptr: *mut *mut c_void = stmt_ptr.cast::<*mut c_void>();
    let mut out = QueryResult::default();
    let out_ptr: *mut QueryResult = &mut out;

    let inner: std::result::Result<Result<()>, u32> = seh::protect(|| -> Result<()> {
        // out_ref 只是借用外层 out 的指针引用，不拥有所有权；外层 out 本身仍归本栈帧所有。
        let out_ref = unsafe { &mut *out_ptr };
        // 直接把外层句柄槽地址交给 prepare，prepare 内部分配后即使中途 AV 写回的句柄也不丢。
        let rc = unsafe { api.call_prepare(db, &csql, stmt_cptr) };
        let stmt = unsafe { *stmt_ptr };
        if rc != SQLITE_OK || stmt == 0 {
            let msg = unsafe { api.call_errmsg(db) };
            return Err(WxError::Database(format!(
                "prepare 失败 rc={rc}{}: {sql}",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!(" ({msg})")
                }
            )));
        }

        let ncol = unsafe { api.call_column_count(stmt) };
        if ncol < 0 {
            // 不在此 finalize：统一交给 settle_stmt 在外层收尾，杜绝多分支重复 finalize。
            return Err(WxError::Database(format!("column_count 返回负数: {ncol}")));
        }
        for i in 0..ncol {
            let p = unsafe { api.call_column_name(stmt, i) };
            let name = if p.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
            };
            out_ref.columns.push(name);
        }

        // 返回 (值, 本次从 SQLite 读取的 Text/Blob 原始字节数)，字节数用于总预算累计。
        let val_at = |s: usize, i: c_int| -> (SqlValue, usize) {
            let t = unsafe { api.call_column_type(s, i) };
            match t {
                1 => (SqlValue::Int(unsafe { api.call_column_int64(s, i) }), 0),
                2 => (SqlValue::Float(unsafe { api.call_column_double(s, i) }), 0),
                5 => (SqlValue::Null, 0),
                4 => {
                    // SQLITE_BLOB 无论长度都要保留原始字节（zstd 消息常常小于 4KB，
                    // 当 Text 做 UTF-8 有损转换会塞入 U+FFFD 破坏二进制）。
                    let p = unsafe { api.call_blob(s, i) };
                    let n = unsafe { api.call_bytes(s, i) };
                    if n <= 0 {
                        return if p.is_null() && n < 0 {
                            (SqlValue::Null, 0)
                        } else {
                            (SqlValue::Blob(Vec::new()), 0)
                        };
                    }
                    if p.is_null() {
                        return (SqlValue::Null, 0);
                    }
                    let n = (n as usize).min(MAX_TEXT);
                    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n) };
                    (SqlValue::Blob(bytes.to_vec()), n)
                }
                _ => {
                    // ★ 用 blob + bytes，不用 column_text（实测微信的 column_text 不可靠）
                    let p = unsafe { api.call_blob(s, i) };
                    let n = unsafe { api.call_bytes(s, i) };
                    if n == 0 && t == 3 {
                        return (SqlValue::Text(String::new()), 0);
                    }
                    if p.is_null() || n <= 0 {
                        return (SqlValue::Null, 0);
                    }
                    let n = (n as usize).min(MAX_TEXT);
                    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n) };
                    if t != 3 && bytes.len() > 4096 && bytes.contains(&0) {
                        (SqlValue::Blob(bytes.to_vec()), n)
                    } else {
                        (
                            SqlValue::Text(String::from_utf8_lossy(bytes).into_owned()),
                            n,
                        )
                    }
                }
            }
        };

        let mut total_bytes: usize = 0;
        loop {
            let rc = unsafe { api.call_step(stmt) };
            if rc == SQLITE_DONE {
                break;
            }
            if rc != SQLITE_ROW {
                let msg = unsafe { api.call_errmsg(db) };
                return Err(WxError::Database(format!(
                    "step 失败 rc={rc}{}",
                    if msg.is_empty() {
                        String::new()
                    } else {
                        format!(" ({msg})")
                    }
                )));
            }
            if out_ref.rows.len() >= max_rows {
                out_ref.truncated = true;
                break;
            }
            // row 只存当前一行，完成后立即移交外层 out.rows，不在闭包内跨行攒临时 Vec 缓存。
            let mut row = Vec::with_capacity(ncol as usize);
            let mut row_bytes = 0usize;
            for i in 0..ncol {
                let (v, nb) = val_at(stmt, i);
                row_bytes = row_bytes.saturating_add(nb);
                row.push(v);
            }
            try_accumulate_row(out_ref, &mut total_bytes, row, row_bytes, max_bytes)?;
        }
        Ok(())
    });

    settle_stmt(
        &mut stmt_handle,
        inner,
        |code| {
            WxError::Database(format!(
                "查询触发 SEH 异常（{}，0x{code:X}），已中止本次查询",
                seh::explain(code)
            ))
        },
        |s| unsafe {
            api.call_finalize(s);
        },
    )?;
    // Err 分支已在 ? 处提前返回并正常 Drop 外层 out；只有完整成功的结果才向外交付。
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_renders_as_hex() {
        let v = SqlValue::Blob(vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(v.to_display(), "deadbeef");
        assert_eq!(v.type_tag(), 'b');
        assert_eq!(
            decode_hex(&v.to_display()).as_deref(),
            Some(&[0xde, 0xad, 0xbe, 0xef][..])
        );
    }

    #[test]
    fn decode_hex_rejects_invalid_input() {
        assert!(decode_hex("abc").is_none());
        assert!(decode_hex("zzzz").is_none());
        assert_eq!(decode_hex("").as_deref(), Some(&[][..]));
    }

    #[test]
    fn type_tags_match_variants() {
        assert_eq!(SqlValue::Null.type_tag(), 'n');
        assert_eq!(SqlValue::Int(7).type_tag(), 'i');
        assert_eq!(SqlValue::Float(1.5).type_tag(), 'f');
        assert_eq!(SqlValue::Text("ok".into()).type_tag(), 't');
        assert_eq!(SqlValue::Blob(vec![0x28, 0xb5]).type_tag(), 'b');
    }

    #[test]
    fn query_result_maps() {
        let q = QueryResult {
            columns: vec!["a".into(), "b".into()],
            rows: vec![vec![SqlValue::Int(1), SqlValue::Text("x".into())]],
            truncated: false,
        };
        let m = q.as_maps();
        assert_eq!(m[0].get("a"), Some(&SqlValue::Int(1)));
        assert_eq!(m[0].get("b").and_then(|v| v.as_str()), Some("x"));
    }

    #[test]
    fn blob_hex_zero_temp_and_into_display_reuses_text() {
        let bytes = vec![0x00, 0x09, 0x0f, 0x10, 0xab, 0xde, 0xef, 0xff];
        let expected = "00090f10abdeefff";
        let v = SqlValue::Blob(bytes.clone());
        assert_eq!(v.to_display(), expected);
        assert_eq!(v.into_display(), expected);
        assert_eq!(decode_hex(expected).as_deref(), Some(&bytes[..]));
        assert_eq!(SqlValue::Blob(Vec::new()).into_display(), "");

        // Text 按值消费后底层堆指针不变，证明没有重新分配 String。
        let s = String::from("微信文本");
        let ptr = s.as_ptr();
        let out = SqlValue::Text(s).into_display();
        assert_eq!(out.as_ptr(), ptr);
        assert_eq!(out, "微信文本");
    }

    #[test]
    fn settle_stmt_finalizes_exactly_once_on_every_branch() {
        // 1) prepare 阶段失败且句柄仍为 0：无句柄可收尾，finalize 0 次，原样返回业务错误。
        let mut handle = 0usize;
        let mut calls: Vec<usize> = Vec::new();
        let r: Result<()> = settle_stmt(
            &mut handle,
            Ok(Err(WxError::Database("prepare 失败".into()))),
            |code| WxError::Database(format!("SEH {code:#X}")),
            |h| calls.push(h),
        );
        assert!(r.is_err());
        assert!(calls.is_empty());
        assert_eq!(handle, 0);

        // 2) 所有「句柄已建立」的错误分支与正常分支：finalize 恰好 1 次且句柄槽清零。
        let simulated_errors: Vec<std::result::Result<Result<()>, u32>> = vec![
            // column_count < 0
            Ok(Err(WxError::Database("column_count 返回负数: -1".into()))),
            // step 返回非 ROW/DONE
            Ok(Err(WxError::Database("step 失败 rc=5".into()))),
            // 内层 SEH 捕获访问违例
            Err(0xC000_0005),
        ];
        for inner in simulated_errors {
            let mut handle = 0x1234_5678usize;
            let mut out = QueryResult {
                columns: vec!["c".into()],
                rows: vec![vec![SqlValue::Int(1)]],
                truncated: false,
            };
            // 模拟闭包内 AV 已往 out 追加过一半数据：SEH 后外层 out 所有权仍在，能正常读取和 Drop。
            out.rows.push(vec![SqlValue::Text("partial".into())]);
            let mut calls = 0usize;
            let r: Result<()> = settle_stmt(
                &mut handle,
                inner,
                |code| {
                    WxError::Database(format!(
                        "查询触发 SEH 异常（{}，0x{code:X}）",
                        seh::explain(code)
                    ))
                },
                |h| {
                    assert_eq!(h, 0x1234_5678);
                    calls += 1;
                },
            );
            assert!(r.is_err());
            assert_eq!(calls, 1);
            assert_eq!(handle, 0);
            assert_eq!(out.rows.len(), 2);
            // 模拟调用方 Drop 后即使再次误调收尾槽位，也不会二次 finalize。
            drop(out);
            let r2: Result<()> = settle_stmt(
                &mut handle,
                Ok(Ok(())),
                |_| WxError::Database("SEH".into()),
                |_| calls += 1,
            );
            assert!(r2.is_ok());
            assert_eq!(calls, 1);
        }

        // 3) SEH 错误确实转成带中文说明的错误，而不是原样吞掉。
        let mut handle = 99usize;
        let mut calls = 0usize;
        let r: Result<()> = settle_stmt(
            &mut handle,
            Err(0xC000_0005),
            |code| {
                WxError::Database(format!(
                    "查询触发 SEH 异常（{}，0x{code:X}）",
                    seh::explain(code)
                ))
            },
            |_| calls += 1,
        );
        let msg = r.expect_err("SEH 分支必须返回 Err").to_string();
        assert!(msg.contains("访问违例"), "实际错误信息: {msg}");
        assert_eq!(calls, 1);
        assert_eq!(handle, 0);
    }

    #[test]
    fn byte_budget_never_silently_truncates_and_keeps_valid_results() {
        let budget = 100usize;
        let mut out = QueryResult::default();
        let mut total = 0usize;

        // 未超预算时结果与旧式逐行 push 完全一致。
        let row1 = vec![SqlValue::Text("hello".into()), SqlValue::Int(7)];
        assert!(try_accumulate_row(&mut out, &mut total, row1.clone(), 40, budget).is_ok());
        let row2 = vec![SqlValue::Blob(vec![0xab; 60])];
        assert!(try_accumulate_row(&mut out, &mut total, row2.clone(), 60, budget).is_ok());
        assert_eq!(total, budget);
        assert_eq!(out.rows, vec![row1, row2]);
        assert!(!out.truncated);

        // 再超 1 字节：显式返回 Err，不误设 truncated=true，也不把部分行塞进返回值。
        let err = try_accumulate_row(
            &mut out,
            &mut total,
            vec![SqlValue::Blob(vec![1])],
            1,
            budget,
        )
        .expect_err("超字节预算必须报错");
        assert_eq!(err.to_string(), format!("数据库错误：{BYTE_BUDGET_ERR}"));
        assert!(!out.truncated);
        assert_eq!(out.rows.len(), 2);

        // 超预算 Err 接入收尾状态机：句柄仍恰好 finalize 一次，外层 out 正常 Drop 不泄漏。
        let mut handle = 0x777usize;
        let mut fin_count = 0usize;
        let settled: Result<QueryResult> = settle_stmt(
            &mut handle,
            Ok(Err(err)),
            |code| WxError::Database(format!("SEH {code:#X}")),
            |_| fin_count += 1,
        );
        assert!(settled.is_err());
        assert_eq!(fin_count, 1);
        assert_eq!(handle, 0);

        // 真实常量边界与溢出保护。
        let mut acc = MAX_QUERY_TOTAL_BYTES - 4;
        let mut sink = QueryResult::default();
        assert!(try_accumulate_row(
            &mut sink,
            &mut acc,
            vec![SqlValue::Null],
            4,
            MAX_QUERY_TOTAL_BYTES
        )
        .is_ok());
        assert!(try_accumulate_row(
            &mut sink,
            &mut acc,
            vec![SqlValue::Null],
            1,
            MAX_QUERY_TOTAL_BYTES
        )
        .is_err());
        let mut huge = usize::MAX - 1;
        assert!(try_accumulate_row(
            &mut sink,
            &mut huge,
            vec![SqlValue::Null],
            usize::MAX,
            MAX_QUERY_TOTAL_BYTES
        )
        .is_err());
    }
}
