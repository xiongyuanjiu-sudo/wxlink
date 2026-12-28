//! 消息类型普查 —— 搞清楚「库里到底有哪些类型」再写解析器。
//!
//! # 为什么需要这个工具
//!
//! 写解析器最容易犯的错是**按记忆里的类型表写**，然后发现真实数据
//! 80% 落在「未知类型」分支里。第一版就是这样：以为 local_type 是
//! 1/3/47/49 这种小整数，结果普查发现有 20 多种五位数以上的值。
//!
//! # 为什么不用 SQL 手工查
//!
//! 572 张表分散在 4 个库里。手工拼 SQL 会撞两个墙：
//!
//! 1. **Windows 命令行参数上限 32KB** —— 100 张表的 UNION ALL 就超了，
//!    报错还是「文件名或扩展名太长」（看不出是参数太长）
//! 2. **payload 请求上限 96KB** —— 见 `ipc::MAX_REQ_BYTES`
//!
//! 所以在 Rust 里分批拼、分批发，每批控制在安全范围内。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::msgtype::{app_sub_name, base_name, decode};
use crate::payload_ipc as ipc;
use crate::service::Service;

/// 每批 UNION ALL 合并多少张表。
///
/// 实测：20 张表时 SQL 约 1.2KB，请求文件 2KB 左右，安全。
/// 50 张表时 SQL 约 3KB，也能过，但结果行数可能接近 500 上限。
const TABLES_PER_QUERY: usize = 20;

/// 单个类型的统计。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeStat {
    pub raw: i64,
    pub base: i64,
    pub sub: i64,
    pub base_name: String,
    pub sub_name: String,
    pub count: i64,
}

impl TypeStat {
    fn from_raw(raw: i64, count: i64) -> Self {
        let t = decode(raw);
        Self {
            raw,
            base: t.base,
            sub: t.sub,
            base_name: base_name(t.base).to_string(),
            sub_name: if t.base == 49 && t.sub != 0 {
                app_sub_name(t.sub).to_string()
            } else {
                String::new()
            },
            count,
        }
    }

    /// 归属的实际解析分支（和 parse.rs 里保持一致）。
    pub fn kind(&self) -> String {
        if self.base == 49 {
            // 应用消息按子类型再分
            if self.sub_name.is_empty() {
                "app".to_string()
            } else {
                self.sub_name.clone()
            }
        } else {
            self.base_name.clone()
        }
    }
}

/// 一个库的普查结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbCensus {
    pub db: String,
    pub tables: usize,
    pub messages: i64,
}

/// 全库普查结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Census {
    /// 原始类型值 -> 条数
    pub types: Vec<TypeStat>,
    /// 每个库的概况
    pub dbs: Vec<DbCensus>,
    /// 总消息数
    pub total: i64,
    /// 失败的查询数（不中断整个普查）
    pub failures: usize,
}

impl Census {
    /// 按 base 类型聚合（粗粒度）。
    pub fn by_base(&self) -> BTreeMap<String, i64> {
        let mut m = BTreeMap::new();
        for t in &self.types {
            *m.entry(t.base_name.clone()).or_insert(0) += t.count;
        }
        m
    }

    /// 按解析分支聚合（细粒度，能看到 quote/link/file 分开）。
    pub fn by_kind(&self) -> BTreeMap<String, i64> {
        let mut m = BTreeMap::new();
        for t in &self.types {
            *m.entry(t.kind()).or_insert(0) += t.count;
        }
        m
    }

    /// 找出「还没被解析器覆盖」的类型。
    ///
    /// 判据：kind 还是 unknown 或 app_other。
    pub fn uncovered(&self) -> Vec<&TypeStat> {
        self.types
            .iter()
            .filter(|t| t.kind() == "unknown" || t.kind() == "app_other")
            .collect()
    }
}

pub(crate) fn is_census_message_db_name(n: &str) -> bool {
    n.starts_with("message_")
        && n.ends_with(".db")
        && !n.contains("fts")
        && !n.contains("resource")
        && !n.contains("revoke")
}

/// 列出所有已打开的 message 库（不含 fts / resource / kvdb）。
pub fn message_dbs(svc: &Service) -> Result<Vec<String>> {
    if let Some(res) = svc.message_db_names_native() {
        return res;
    }
    let v = svc.call(ipc::Op::Discover)?;
    let mut out: Vec<String> = v
        .get("dbs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("basename").and_then(|x| x.as_str()))
                .filter(|n| is_census_message_db_name(n))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Ok(out)
}

/// 列出某个库里所有消息表。
pub fn tables_in(svc: &Service, db: &str) -> Result<Vec<String>> {
    let r = svc.sql(
        db,
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'",
    )?;
    let mut out = Vec::new();
    for res in r {
        for row in &res.rows {
            if let Some(n) = row.first() {
                if crate::session::is_msg_table(n) {
                    out.push(n.clone());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// 全库类型普查。
///
/// 每个库一次注入（用 SQL 分批 + SqlBatch 合并），不会因为某张表坏了就中断。
pub fn census(svc: &Service) -> Result<Census> {
    let dbs = message_dbs(svc)?;
    let mut out = Census::default();

    // raw -> count
    let mut agg: BTreeMap<i64, i64> = BTreeMap::new();

    for db in &dbs {
        let tables = match tables_in(svc, db) {
            Ok(t) => t,
            Err(_) => continue,
        };
        if tables.is_empty() {
            continue;
        }

        let mut db_msgs = 0i64;

        for chunk in tables.chunks(TABLES_PER_QUERY) {
            // 一张表一个 GROUP BY 分支
            let mut sql = String::with_capacity(chunk.len() * 90);
            for (k, name) in chunk.iter().enumerate() {
                if k > 0 {
                    sql.push_str(" UNION ALL ");
                }
                sql.push_str(&format!(
                    "SELECT local_type, count(*) FROM \"{name}\" GROUP BY local_type"
                ));
            }

            let queries = vec![(db.clone(), sql)];
            let results = match svc.sql_batch(queries) {
                Ok(r) => r,
                Err(_) => {
                    out.failures += 1;
                    continue;
                }
            };

            for r in results {
                if r.error.is_some() {
                    out.failures += 1;
                    continue;
                }
                for row in &r.rows {
                    if row.len() < 2 {
                        continue;
                    }
                    let ty: i64 = row[0].parse().unwrap_or(0);
                    let n: i64 = row[1].parse().unwrap_or(0);
                    *agg.entry(ty).or_insert(0) += n;
                    db_msgs += n;
                }
            }
        }

        out.dbs.push(DbCensus {
            db: db.clone(),
            tables: tables.len(),
            messages: db_msgs,
        });
        out.total += db_msgs;
    }

    let mut types: Vec<TypeStat> = agg
        .into_iter()
        .map(|(raw, n)| TypeStat::from_raw(raw, n))
        .collect();
    types.sort_by_key(|t| std::cmp::Reverse(t.count));
    out.types = types;

    Ok(out)
}
/// 为一个原始类型值找样本消息。
///
/// 用途：写新分支之前先看清楚真实内容长什么样 ——
/// 不要靠猜 XML 结构。
///
/// 返回 (db, table, local_id, raw_hex)。
pub fn find_samples(
    svc: &Service,
    want: &[i64],
    max_tables: usize,
) -> Result<BTreeMap<i64, SampleMsg>> {
    let mut out: BTreeMap<i64, SampleMsg> = BTreeMap::new();
    if want.is_empty() {
        return Ok(out);
    }
    let inlist = want
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let dbs = message_dbs(svc)?;
    for db in &dbs {
        if out.len() >= want.len() {
            break;
        }
        let tables = match tables_in(svc, db) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let tables: Vec<String> = tables.into_iter().take(max_tables).collect();

        for chunk in tables.chunks(TABLES_PER_QUERY) {
            let mut sql = String::with_capacity(chunk.len() * 160);
            for (k, name) in chunk.iter().enumerate() {
                if k > 0 {
                    sql.push_str(" UNION ALL ");
                }
                sql.push_str(&format!(
                    "SELECT * FROM (SELECT {k}, local_id, local_type, hex(substr(message_content,1,8000)) \
                     FROM \"{name}\" WHERE local_type IN ({inlist}) LIMIT 1)"
                ));
            }
            let results = match svc.sql_batch(vec![(db.clone(), sql)]) {
                Ok(r) => r,
                Err(e) => {
                    crate::dbgout!(crate::debug::debug(), "find_samples {db} 失败: {e}");
                    continue;
                }
            };
            for r in results {
                if let Some(e) = &r.error {
                    crate::dbgout!(crate::debug::debug(), "find_samples {db} SQL 错误: {e}");
                    continue;
                }
                for row in &r.rows {
                    if row.len() < 4 {
                        continue;
                    }
                    let raw: i64 = row[2].parse().unwrap_or(0);
                    if out.contains_key(&raw) {
                        continue;
                    }
                    let idx: usize = row[0].parse().unwrap_or(usize::MAX);
                    let table = chunk.get(idx).cloned().unwrap_or_default();
                    out.insert(
                        raw,
                        SampleMsg {
                            db: db.clone(),
                            table,
                            local_id: row[1].clone(),
                            hex: row[3].clone(),
                        },
                    );
                }
            }
        }
    }
    Ok(out)
}

/// 一条样本消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleMsg {
    pub db: String,
    pub table: String,
    pub local_id: String,
    /// message_content 的 hex（截断到 8000 字节）
    pub hex: String,
}

/// 磁盘上存在但当前**没被微信打开**的 message 库。
///
/// 这是个必须暴露给用户的事实：普查只能看到已打开的库，
/// 关掉的库（微信按需打开）在磁盘上是 SQLCipher 加密的，读不了。
///
/// 库目录从 payload 写的 handles 缓存里推出来 —— 不猜用户名、不硬编码路径。
pub fn closed_dbs(svc: &Service) -> Vec<String> {
    let open = message_dbs(svc).unwrap_or_default();

    // 从任何一个已打开库的路径推出 message 目录
    let dir = std::env::temp_dir().join("wxlink-handles.json");
    let Ok(text) = std::fs::read_to_string(dir) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(msg_dir) = v.get("handles").and_then(|x| x.as_array()).and_then(|a| {
        a.iter()
            .filter_map(|h| h.get("path").and_then(|x| x.as_str()))
            .find(|p| p.to_ascii_lowercase().contains("\\db_storage\\message\\"))
            .and_then(|p| Path::new(p).parent().map(|d| d.to_path_buf()))
    }) else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    let Ok(rd) = std::fs::read_dir(&msg_dir) else {
        return candidates;
    };
    for e in rd.flatten() {
        candidates.push(e.file_name().to_string_lossy().to_string());
    }
    filter_closed_db_names(&candidates, &open)
}

fn filter_closed_db_names(candidates: &[String], open: &[String]) -> Vec<String> {
    let mut out: Vec<String> = candidates
        .iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            lower.starts_with("message_")
                && lower.ends_with(".db")
                && !lower.contains("fts")
                && !lower.contains("resource")
                && !lower.contains("revoke")
                && !open.iter().any(|o| o.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_dbs_filter_skips_auxiliary_and_open_shards() {
        let candidates = vec![
            "message_0.db".into(),
            "message_1.db".into(),
            "message_fts.db".into(),
            "message_resource.db".into(),
            "message_revoke.db".into(),
            "message_2.db-wal".into(),
            "Message_3.DB".into(),
        ];
        let open = vec!["message_0.db".into()];
        let closed = filter_closed_db_names(&candidates, &open);
        assert_eq!(
            closed,
            vec!["Message_3.DB".to_string(), "message_1.db".to_string()]
        );
    }
}
