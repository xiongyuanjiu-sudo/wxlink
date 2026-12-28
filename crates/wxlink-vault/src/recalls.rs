//! 离线撤回归档：对明文消息快照做双信号扫描，并把结果保存成与
//! Popcornnnnnnnn/wechat-mcp `RecallArchive` 兼容的 `recalls` 表。
//!
//! 两个信号与参考实现一致：撤回提示里的 `newmsgid` 能精确命中原文；两次同步
//! 之间消失的消息则按 server_id 差集归档。首次同步只建立基线，只能靠“提示仍
//! 指向原文”找回；单次快照无法证明历史消息曾被撤回，也不会凭空生成记录。
//!
//! 为防误报，某会话当前突然一条不剩时不做差集；滚动窗口达到 1000 条时，早于
//! 当前最旧消息的消失项也跳过。这些都是离线批处理边界，不等同实时监听。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, Statement};
use serde::{Deserialize, Serialize};

use wxlink_common::time::{format_unix_ts, now_ts_and_text};
use wxlink_message::parse::parse_message;
use wxlink_message::xml::Node;

use crate::xml_util::{child_text, first_descendant, parse_xml_prefix};
use crate::{
    cell_to_string, map_db_error, open_read_only, table_exists, Result, Vault, VaultError,
};

const DEFAULT_QUERY_LIMIT: usize = 50;
const MAX_QUERY_LIMIT: usize = 500;

#[derive(Debug, Clone)]
pub struct RecallArchive {
    path: PathBuf,
}

impl RecallArchive {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 只打开已存在的归档；不创建文件，不建表。
    pub fn open_existing(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let conn = open_recalls_ro(&path)?;
        if !table_exists(&conn, "recalls")? {
            return Err(VaultError::Invalid(format!(
                "{} 不是可识别的撤回归档：缺少 recalls 表",
                path.display()
            )));
        }
        Ok(Self { path })
    }

    /// 创建或升级归档，仅供 `sync` 写；查询走 `open_existing`。
    pub fn open_for_sync(path: &Path) -> Result<Self> {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(VaultError::InvalidArgument(format!(
                    "撤回归档必须是普通文件（不能是目录或符号链接）：{}",
                    path.display()
                )));
            }
        }
        let conn = open_rw(path)?;
        conn.execute_batch(ARCHIVE_SCHEMA)
            .map_err(|e| error_for("初始化撤回归档", e))?;
        Ok(Self {
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        })
    }
}

/// 只读打开撤回归档；普通文件元数据检查与 open_read_only 保持一致，但不使用 immutable=1。
fn open_recalls_ro(path: &Path) -> Result<Connection> {
    let meta = fs::metadata(path).map_err(|e| {
        VaultError::Unavailable(format!(
            "撤回归档 不存在或不可读（{}）：{e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(VaultError::Unavailable(format!(
            "撤回归档 不是普通文件：{}",
            path.display()
        )));
    }
    // recall-archive.sqlite 由 recall_sync 以 DELETE 回滚日志持续写入；immutable=1 不拿 SHARED 锁也不看
    // 回滚 journal，写事务提交刷页时会读到撕裂页。标准只读连接尊重回滚日志，也不产生 -wal/-shm。
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| map_db_error("撤回归档", e))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|e| map_db_error("撤回归档", e))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| map_db_error("撤回归档", e))?;
    Ok(conn)
}

const ARCHIVE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS recalls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id INTEGER UNIQUE,
    session TEXT NOT NULL,
    sender TEXT,
    content TEXT,
    recalled_at INTEGER NOT NULL,
    source TEXT NOT NULL,
    media_path TEXT,
    sender_wxid TEXT,
    chatroom_id TEXT,
    seq INTEGER,
    created_at INTEGER,
    detected_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_recalls_session ON recalls(session);
CREATE INDEX IF NOT EXISTS idx_recalls_recalled_at ON recalls(recalled_at);
CREATE INDEX IF NOT EXISTS idx_recalls_source ON recalls(source);
CREATE TABLE IF NOT EXISTS processed_tips (tip_server_id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS seen_messages (
    session TEXT NOT NULL,
    server_id INTEGER NOT NULL,
    sender TEXT,
    sender_wxid TEXT,
    content TEXT,
    local_id INTEGER NOT NULL,
    created_at INTEGER,
    PRIMARY KEY(session, server_id)
);
"#;

#[derive(Debug, Clone, Default)]
pub struct RecallQuery {
    pub query: String,
    pub session: Option<String>,
    pub source: Option<String>,
    pub after_time: Option<i64>,
    pub before_time: Option<i64>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallView {
    pub id: i64,
    pub server_id: Option<i64>,
    pub session: String,
    pub sender: String,
    pub sender_wxid: String,
    pub content: String,
    pub recalled_at: i64,
    pub recalled_at_text: String,
    pub source: String,
    /// 仅保留不含本机路径或签名密钥的安全值；其余置空。
    pub media_path: Option<String>,
    pub chatroom_id: Option<String>,
    pub seq: Option<i64>,
    pub created_at: Option<i64>,
    pub created_at_text: String,
    pub detected_at: Option<i64>,
    pub detected_at_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallsPage {
    pub recalls: Vec<RecallView>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
}

pub fn query_recalls(archive: &RecallArchive, query: &RecallQuery) -> Result<RecallsPage> {
    let source = query
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if source.as_deref().is_some_and(|s| s != "tip" && s != "diff") {
        return Err(VaultError::InvalidArgument(format!(
            "source 只能是 tip 或 diff，收到 {:?}",
            query.source.as_deref().unwrap_or("")
        )));
    }
    if let (Some(after), Some(before)) = (query.after_time, query.before_time) {
        if after > before {
            return Err(VaultError::InvalidArgument(format!(
                "after_time={after} 晚于 before_time={before}，时间范围为空"
            )));
        }
    }
    let limit = if query.limit == 0 {
        DEFAULT_QUERY_LIMIT
    } else {
        query.limit.min(MAX_QUERY_LIMIT)
    };
    let offset = query.offset;
    let session = query
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let needle = query.query.trim().to_lowercase();
    let conn = open_recalls_ro(&archive.path)?;
    if !table_exists(&conn, "recalls")? {
        return Err(VaultError::Invalid(format!(
            "{} 不是可识别的撤回归档：缺少 recalls 表",
            archive.path.display()
        )));
    }
    // 显式只读事务让 count(*) 与分页 SELECT 读同一快照，避免并发写提交后 total 与页行错位；
    // 纯 SELECT 事务随 tx 析构释放 SHARED 锁，不写主库也不产生 journal。
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| error_for("开启撤回归档只读事务", e))?;
    // 会话、来源、时间边界与原 Rust 过滤精确等价，下推到 SQL 减少扫描行数。
    let mut where_sql = String::from(" WHERE 1=1");
    let mut params: Vec<Value> = Vec::new();
    if let Some(wanted) = session {
        where_sql.push_str(" AND (session = ? OR chatroom_id = ?)");
        params.push(Value::Text(wanted.to_string()));
        params.push(Value::Text(wanted.to_string()));
    }
    if let Some(wanted) = &source {
        where_sql.push_str(" AND source = ? COLLATE NOCASE");
        params.push(Value::Text(wanted.clone()));
    }
    if let Some(after) = query.after_time {
        where_sql.push_str(" AND recalled_at >= ?");
        params.push(Value::Integer(after));
    }
    if let Some(before) = query.before_time {
        where_sql.push_str(" AND recalled_at <= ?");
        params.push(Value::Integer(before));
    }

    const COLS: &str = "id, server_id, session, COALESCE(sender,''), COALESCE(content,''), \
                        recalled_at, source, media_path, COALESCE(sender_wxid,''), chatroom_id, \
                        seq, created_at, detected_at";

    if needle.is_empty() {
        let count_sql = format!("SELECT count(*) FROM recalls{where_sql}");
        let total_i64: i64 = tx
            .query_row(
                &count_sql,
                rusqlite::params_from_iter(params.iter()),
                |row| row.get(0),
            )
            .map_err(|e| error_for("统计撤回归档", e))?;
        let total = usize::try_from(total_i64).unwrap_or(0);

        let page_sql = format!(
            "SELECT {COLS} FROM recalls{where_sql} ORDER BY recalled_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut page_params = params;
        page_params.push(Value::Integer(limit as i64));
        page_params.push(Value::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
        let mut stmt = tx
            .prepare(&page_sql)
            .map_err(|e| error_for("读取撤回归档结构", e))?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(page_params.iter()))
            .map_err(|e| error_for("扫描撤回归档", e))?;
        let mut recalls = Vec::new();
        while let Some(row) = rows.next().map_err(|e| error_for("读取撤回行", e))? {
            recalls.push(recall_view_from_row(row)?);
        }
        return Ok(RecallsPage {
            has_more: offset.saturating_add(recalls.len()) < total,
            recalls,
            total,
            limit,
            offset,
        });
    }

    // needle 保留 Rust to_lowercase 的 Unicode 与跨字段拼接语义；复用缓冲减少分配，
    // 且页外命中行不做 RecallView 完整构造、路径清洗与时间格式化。
    let scan_sql =
        format!("SELECT {COLS} FROM recalls{where_sql} ORDER BY recalled_at DESC, id DESC");
    let mut stmt = tx
        .prepare(&scan_sql)
        .map_err(|e| error_for("读取撤回归档结构", e))?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|e| error_for("扫描撤回归档", e))?;
    let mut recalls = Vec::new();
    let mut matched = 0usize;
    let mut hay = String::new();
    while let Some(row) = rows.next().map_err(|e| error_for("读取撤回行", e))? {
        let content = cell_to_string(row.get_ref(4).map_err(|e| error_for("读取撤回列", e))?);
        let sender = cell_to_string(row.get_ref(3).map_err(|e| error_for("读取撤回列", e))?);
        let sender_wxid = cell_to_string(row.get_ref(8).map_err(|e| error_for("读取撤回列", e))?);
        let session_value = cell_to_string(row.get_ref(2).map_err(|e| error_for("读取撤回列", e))?);
        let chatroom_id = opt_string(row.get_ref(9).map_err(|e| error_for("读取撤回列", e))?);
        hay.clear();
        hay.push_str(&content);
        hay.push('\n');
        hay.push_str(&sender);
        hay.push('\n');
        hay.push_str(&sender_wxid);
        hay.push('\n');
        hay.push_str(&session_value);
        hay.push('\n');
        hay.push_str(chatroom_id.as_deref().unwrap_or(""));
        if !hay.to_lowercase().contains(&needle) {
            continue;
        }
        let pos = matched;
        matched += 1;
        if pos < offset || recalls.len() >= limit {
            continue;
        }
        recalls.push(recall_view_from_row(row)?);
    }
    let total = matched;
    Ok(RecallsPage {
        has_more: offset.saturating_add(recalls.len()) < total,
        recalls,
        total,
        limit,
        offset,
    })
}

fn recall_view_from_row(row: &rusqlite::Row<'_>) -> Result<RecallView> {
    let value = |idx: usize| -> Result<ValueRef<'_>> {
        row.get_ref(idx).map_err(|e| error_for("读取撤回列", e))
    };
    let recalled_at = value_i64(value(5)?);
    let created_at = opt_i64(value(11)?);
    let detected_at = opt_i64(value(12)?);
    Ok(RecallView {
        id: value_i64(value(0)?),
        server_id: opt_i64(value(1)?),
        session: cell_to_string(value(2)?),
        sender: cell_to_string(value(3)?),
        sender_wxid: cell_to_string(value(8)?),
        content: cell_to_string(value(4)?),
        recalled_at,
        recalled_at_text: format_unix_ts(recalled_at),
        source: cell_to_string(value(6)?),
        media_path: opt_string(value(7)?).and_then(sanitize_media_path),
        chatroom_id: opt_string(value(9)?),
        seq: opt_i64(value(10)?),
        created_at,
        created_at_text: created_at.map(format_unix_ts).unwrap_or_default(),
        detected_at,
        detected_at_text: detected_at.map(format_unix_ts).unwrap_or_default(),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallSyncReport {
    pub archive_path: String,
    pub scanned_sessions: usize,
    pub scanned_messages: usize,
    pub tips_seen: usize,
    pub recalls_added: usize,
    pub added_by_tip: usize,
    pub added_by_diff: usize,
    pub skipped_large_clear_sessions: usize,
    pub seconds: f64,
}

#[derive(Debug, Clone)]
struct Message {
    session: String,
    server_id: i64,
    sender: String,
    sender_wxid: String,
    content: String,
    local_id: i64,
    created_at: i64,
    chatroom_id: Option<String>,
}

impl Message {
    fn from_seen_row(
        session: String,
        server_id: i64,
        sender: String,
        sender_wxid: String,
        content: String,
        local_id: i64,
        created_at: i64,
    ) -> Self {
        let chatroom_id = session.ends_with("@chatroom").then(|| session.clone());
        Self {
            session,
            server_id,
            sender,
            sender_wxid,
            content,
            local_id,
            created_at,
            chatroom_id,
        }
    }
}

#[derive(Debug, Clone)]
struct Tip {
    session: String,
    tip_server_id: Option<i64>,
    target_server_id: Option<i64>,
    created_at: i64,
}

type SessionMessages = BTreeMap<String, BTreeMap<i64, Message>>;
type ScanResult = (SessionMessages, Vec<Tip>, usize);

pub fn recall_sync(vault: &Vault, archive: &RecallArchive) -> Result<RecallSyncReport> {
    let started = Instant::now();
    let (current, tips, scanned_messages) = scan_vault(vault)?;
    let conn = open_rw(&archive.path)?;
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| error_for("开始撤回归档事务", e))?;
    let merged = apply_sync(&conn, &current, &tips);
    match merged {
        Ok((added_by_tip, added_by_diff, skipped_large_clear_sessions)) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| error_for("提交撤回归档事务", e))?;
            Ok(RecallSyncReport {
                archive_path: archive.path.display().to_string(),
                scanned_sessions: current.len(),
                scanned_messages,
                tips_seen: tips.len(),
                recalls_added: added_by_tip + added_by_diff,
                added_by_tip,
                added_by_diff,
                skipped_large_clear_sessions,
                seconds: started.elapsed().as_secs_f64(),
            })
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// 在调用方持有的事务内执行基线比对与增量落库；拆出独立函数便于用同一连接核对写入计数。
fn apply_sync(
    conn: &Connection,
    current: &SessionMessages,
    tips: &[Tip],
) -> Result<(usize, usize, usize)> {
    let seen = load_seen(conn)?;
    let now = now_ts_and_text().0;
    let mut sessions = BTreeSet::new();
    sessions.extend(current.keys().cloned());
    sessions.extend(seen.keys().cloned());
    sessions.extend(tips.iter().map(|tip| tip.session.clone()));
    let mut added_by_tip = 0usize;
    let mut added_by_diff = 0usize;
    let mut skipped_large_clear_sessions = 0usize;

    // 提示按会话预分组一次，避免每个会话 filter 全表的 O(S×T) 扫描；组内顺序与原扫描顺序一致。
    let mut tips_by_session: HashMap<&str, Vec<&Tip>> = HashMap::new();
    for tip in tips {
        tips_by_session
            .entry(tip.session.as_str())
            .or_default()
            .push(tip);
    }

    // 写语句在循环外一次 prepare 复用；语句随函数返回先析构，再交由调用方 COMMIT。
    let mut stmt_recall = conn
        .prepare(
            "INSERT INTO recalls(server_id, session, sender, content, recalled_at, source, \
             media_path, sender_wxid, chatroom_id, seq, created_at, detected_at) \
             SELECT ?1,?2,?3,?4,?5,?6,NULL,?7,?8,?9,?10,?11 \
             WHERE NOT EXISTS (SELECT 1 FROM recalls WHERE server_id = ?1)",
        )
        .map_err(|e| error_for("准备保存撤回消息语句", e))?;
    let mut stmt_tip = conn
        .prepare("INSERT OR IGNORE INTO processed_tips(tip_server_id) VALUES (?1)")
        .map_err(|e| error_for("准备记录撤回提示语句", e))?;
    let mut stmt_upsert_seen = conn
        .prepare(
            "INSERT INTO seen_messages(session, server_id, sender, sender_wxid, content, local_id, created_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7) \
             ON CONFLICT(session, server_id) DO UPDATE SET \
             sender=excluded.sender, sender_wxid=excluded.sender_wxid, content=excluded.content, \
             local_id=excluded.local_id, created_at=excluded.created_at",
        )
        .map_err(|e| error_for("准备更新基线消息语句", e))?;
    let mut stmt_delete_seen = conn
        .prepare("DELETE FROM seen_messages WHERE session = ?1 AND server_id = ?2")
        .map_err(|e| error_for("准备移除基线消息语句", e))?;

    for session in &sessions {
        if let Some(session_tips) = tips_by_session.get(session.as_str()) {
            for &tip in session_tips {
                if let Some(target_id) = tip.target_server_id {
                    let target = current
                        .get(session)
                        .and_then(|messages| messages.get(&target_id))
                        .or_else(|| {
                            seen.get(session)
                                .and_then(|messages| messages.get(&target_id))
                        });
                    if let Some(message) = target {
                        let recalled_at = if tip.created_at > 0 {
                            tip.created_at
                        } else {
                            now
                        };
                        if insert_recall(&mut stmt_recall, message, recalled_at, "tip", now)? {
                            added_by_tip += 1;
                        }
                    }
                }
                if let Some(tip_id) = tip.tip_server_id {
                    stmt_tip
                        .execute([tip_id])
                        .map_err(|e| error_for("记录已处理的撤回提示", e))?;
                }
            }
        }

        let old = seen.get(session);
        let curr = current.get(session);
        let preserve_baseline =
            old.is_some_and(|m| !m.is_empty()) && curr.is_none_or(|m| m.is_empty());
        if preserve_baseline {
            // 整库暂时读空、文件被替换或列被清空都可能造成“全部消失”，
            // 这种批量形态不能当作撤回；保留旧基线，等下一次有效扫描再比。
            skipped_large_clear_sessions += 1;
        }
        if let (Some(old), Some(curr)) = (old, curr) {
            if !old.is_empty() && !curr.is_empty() {
                let sliding_window = old.len() >= 1000 || curr.len() >= 1000;
                let oldest_current = curr
                    .values()
                    .map(|m| m.created_at)
                    .filter(|t| *t > 0)
                    .min()
                    .unwrap_or(0);
                let mut remove = Vec::new();
                for (server_id, message) in old {
                    if curr.contains_key(server_id) {
                        continue;
                    }
                    if sliding_window
                        && message.created_at > 0
                        && message.created_at < oldest_current
                    {
                        // 只拿到了最近 1000 条之外的旧消息：可能只是窗口移动。
                        continue;
                    }
                    if insert_recall(&mut stmt_recall, message, now, "diff", now)? {
                        added_by_diff += 1;
                    }
                    remove.push(*server_id);
                }
                for server_id in remove {
                    stmt_delete_seen
                        .execute(rusqlite::params![session, server_id])
                        .map_err(|e| error_for("移除已归档的基线消息", e))?;
                }
            }
        }
        if !preserve_baseline {
            if let Some(curr) = curr {
                for message in curr.values() {
                    // 只有 upsert 会写入的列全部与基线一致才跳过；SQLite 对同值 upsert 也会写页并计 total_changes。
                    let unchanged = old
                        .and_then(|m| m.get(&message.server_id))
                        .is_some_and(|prev| seen_row_matches(prev, message));
                    if !unchanged {
                        upsert_seen(&mut stmt_upsert_seen, message)?;
                    }
                }
            }
        }
    }
    Ok((added_by_tip, added_by_diff, skipped_large_clear_sessions))
}

fn seen_row_matches(prev: &Message, curr: &Message) -> bool {
    prev.session == curr.session
        && prev.server_id == curr.server_id
        && prev.sender == curr.sender
        && prev.sender_wxid == curr.sender_wxid
        && prev.content == curr.content
        && prev.local_id == curr.local_id
        && prev.created_at == curr.created_at
}

fn scan_vault(vault: &Vault) -> Result<ScanResult> {
    let shards = vault.message_shards();
    if shards.is_empty() {
        return Err(VaultError::Unavailable(format!(
            "{} 中没有已解密的 message_<N>.db；撤回归档需要至少一个消息分片",
            vault.root().display()
        )));
    }
    let contacts = load_contact_maps(vault);
    let mut current: BTreeMap<String, BTreeMap<i64, Message>> = BTreeMap::new();
    let mut tips = Vec::new();
    let mut tip_ids: HashSet<i64> = HashSet::new();
    let mut scanned_messages = 0usize;

    for (_, shard_path) in shards {
        let conn = open_read_only(shard_path, "消息分片")?;
        let mut sender_names = HashMap::new();
        if table_exists(&conn, "Name2Id")? {
            let mut stmt = conn
                .prepare("SELECT rowid, user_name FROM Name2Id")
                .map_err(|e| error_for("读取 Name2Id", e))?;
            let mut rows = stmt.query([]).map_err(|e| error_for("扫描 Name2Id", e))?;
            while let Some(row) = rows.next().map_err(|e| error_for("读取 Name2Id 行", e))? {
                let id = value_i64(row.get_ref(0).map_err(|e| error_for("读取 sender id", e))?);
                let name =
                    cell_to_string(row.get_ref(1).map_err(|e| error_for("读取 sender 名", e))?);
                if id != 0 && !name.trim().is_empty() {
                    sender_names.insert(id, name.trim().to_string());
                }
            }
        }
        let tables = list_message_tables(&conn)?;
        for table in tables {
            let session = contacts
                .table_to_wxid
                .get(&table)
                .cloned()
                .unwrap_or_else(|| table.clone());
            let identifier = table.replace('"', "\"\"");
            let sql = format!(
                "SELECT local_id, server_id, local_type, create_time, \
                 COALESCE(real_sender_id,0), message_content FROM \"{identifier}\""
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| error_for("读取消息表", e))?;
            let mut rows = stmt.query([]).map_err(|e| error_for("扫描消息表", e))?;
            while let Some(row) = rows.next().map_err(|e| error_for("读取消息行", e))? {
                let local_id =
                    value_i64(row.get_ref(0).map_err(|e| error_for("读取 local_id", e))?);
                let server_id =
                    value_i64(row.get_ref(1).map_err(|e| error_for("读取 server_id", e))?);
                let local_type = value_i64(
                    row.get_ref(2)
                        .map_err(|e| error_for("读取 local_type", e))?,
                );
                let create_time = value_i64(
                    row.get_ref(3)
                        .map_err(|e| error_for("读取 create_time", e))?,
                );
                let real_sender_id = value_i64(
                    row.get_ref(4)
                        .map_err(|e| error_for("读取 real_sender_id", e))?,
                );
                let content = match row
                    .get_ref(5)
                    .map_err(|e| error_for("读取 message_content", e))?
                {
                    ValueRef::Blob(bytes) => bytes.to_vec(),
                    ValueRef::Text(bytes) => bytes.to_vec(),
                    _ => Vec::new(),
                };
                let parsed = parse_message(local_type, &content);
                let raw = String::from_utf8_lossy(&content);
                if let Some(target) =
                    revoke_target(local_type, &parsed.kind, &raw, &parsed.text, &parsed.detail)
                {
                    let tip_server_id = (server_id > 0).then_some(server_id);
                    if let Some(tip_id) = tip_server_id {
                        if !tip_ids.insert(tip_id) {
                            continue;
                        }
                    }
                    tips.push(Tip {
                        session: session.clone(),
                        tip_server_id,
                        target_server_id: target,
                        created_at: create_time,
                    });
                    continue;
                }
                if local_type == 10000 || local_type == 10002 || parsed.kind == "revoke" {
                    continue;
                }
                scanned_messages += 1;
                if server_id <= 0 {
                    continue;
                }
                let mapped = sender_names
                    .get(&real_sender_id)
                    .cloned()
                    .unwrap_or_default();
                let sender_wxid = parsed
                    .group_sender
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(mapped);
                let sender = contacts
                    .display
                    .get(&sender_wxid)
                    .cloned()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        if sender_wxid.is_empty() && real_sender_id > 0 {
                            format!("id={real_sender_id}")
                        } else {
                            sender_wxid.clone()
                        }
                    });
                let chatroom_id = session.ends_with("@chatroom").then(|| session.clone());
                let message = Message {
                    session: session.clone(),
                    server_id,
                    sender,
                    sender_wxid,
                    content: parsed.text,
                    local_id,
                    created_at: create_time,
                    chatroom_id,
                };
                current
                    .entry(session.clone())
                    .or_default()
                    .insert(server_id, message);
            }
        }
    }
    Ok((current, tips, scanned_messages))
}

fn list_message_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%' ORDER BY name",
        )
        .map_err(|e| error_for("枚举消息表", e))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| error_for("查询消息表清单", e))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| error_for("读取消息表名", e))?);
    }
    Ok(out)
}

fn revoke_target(
    local_type: i64,
    parsed_kind: &str,
    raw: &str,
    parsed_text: &str,
    detail: &BTreeMap<String, String>,
) -> Option<Option<i64>> {
    let english_hint = b"recalled a message";
    let has_english_hint = raw
        .as_bytes()
        .windows(english_hint.len())
        .any(|w| w.eq_ignore_ascii_case(english_hint));
    let candidate = local_type == 10002
        || local_type == 10000
        || parsed_kind == "revoke"
        || raw.contains("revokemsg")
        || raw.contains("撤回")
        || has_english_hint;
    if !candidate {
        return None;
    }
    // parse_message 已从 XML 提取 revokemsg.newmsgid 到 detail 时直接复用，跳过第二次 DOM 解析；
    // 其它候选（含普通「撤回」文字或英文提示）保持原 XML/标签兜底，避免漏掉非标准格式。
    if parsed_kind == "revoke" {
        if let Some(target) = detail.get("newmsgid").and_then(|v| parse_i64(v)) {
            return Some(Some(target));
        }
    }
    let mut is_revoke = local_type == 10002 || parsed_kind == "revoke" || raw.contains("revokemsg");
    let mut target = None;
    if let Some(root) = parse_xml_prefix(raw) {
        if let Some(node) = find_revoke_node(&root) {
            is_revoke = true;
            target = parse_i64(&child_text(node, "newmsgid"))
                .or_else(|| parse_i64(&child_text(node, "msgid")));
        }
    }
    if target.is_none() {
        target = parse_i64(&extract_xml_tag(raw, "newmsgid").unwrap_or_default())
            .or_else(|| parse_i64(&extract_xml_tag(raw, "msgid").unwrap_or_default()));
    }
    if !is_revoke
        && (local_type == 10002
            || raw.contains("<revokemsg")
            || raw.contains("type=\"revokemsg\"")
            || raw.contains("type='revokemsg'"))
    {
        is_revoke = true;
    }
    if !is_revoke
        && parsed_text.contains("撤回")
        && (local_type == 10000 || parsed_kind == "revoke")
    {
        is_revoke = true;
    }
    if !is_revoke && local_type == 10000 && raw.contains("revokemsg") {
        is_revoke = true;
    }
    is_revoke.then_some(target)
}

fn find_revoke_node(root: &Node) -> Option<&Node> {
    if root.name == "revokemsg" {
        return Some(root);
    }
    first_descendant(root, "revokemsg")
}

fn extract_xml_tag(raw: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = raw.find(&open)? + open.len();
    let end = raw[start..].find(&close)?;
    let value = raw[start..start + end].trim();
    let value = value
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
        .unwrap_or(value)
        .trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[derive(Default)]
struct ContactMaps {
    table_to_wxid: HashMap<String, String>,
    display: HashMap<String, String>,
}

fn load_contact_maps(vault: &Vault) -> ContactMaps {
    let mut maps = ContactMaps::default();
    let Ok(path) = vault.resolve(&["contact/contact.db", "contact.db"]) else {
        return maps;
    };
    let Ok(conn) = open_read_only(path, "联系人库 contact.db") else {
        return maps;
    };
    if !table_exists(&conn, "contact").unwrap_or(false) {
        return maps;
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT username, COALESCE(remark,''), COALESCE(nick_name,''), COALESCE(alias,'') FROM contact",
    ) else {
        return maps;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return maps;
    };
    while let Ok(Some(row)) = rows.next() {
        let username = cell_to_string(row.get_ref(0).unwrap_or(ValueRef::Null));
        let username = username.trim();
        if username.is_empty() {
            continue;
        }
        let mut values = [String::new(), String::new(), String::new()];
        for (slot, idx) in values.iter_mut().zip(1..=3) {
            if let Ok(value) = row.get_ref(idx) {
                *slot = cell_to_string(value).trim().to_string();
            }
        }
        let display = values
            .into_iter()
            .find(|v| !v.trim().is_empty())
            .unwrap_or_else(|| username.to_string());
        maps.display.insert(username.to_string(), display);
        maps.table_to_wxid.insert(
            format!("Msg_{:x}", md5::compute(username.as_bytes())),
            username.to_string(),
        );
    }
    maps
}

fn load_seen(conn: &Connection) -> Result<SessionMessages> {
    let mut out: SessionMessages = BTreeMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT session, server_id, COALESCE(sender,''), COALESCE(sender_wxid,''), \
             COALESCE(content,''), local_id, COALESCE(created_at,0) FROM seen_messages",
        )
        .map_err(|e| error_for("读取归档基线", e))?;
    let mut rows = stmt.query([]).map_err(|e| error_for("扫描归档基线", e))?;
    while let Some(row) = rows.next().map_err(|e| error_for("读取基线行", e))? {
        let session = cell_to_string(row.get_ref(0).map_err(|e| error_for("读取基线会话", e))?);
        let server_id = value_i64(
            row.get_ref(1)
                .map_err(|e| error_for("读取基线 server_id", e))?,
        );
        let sender = cell_to_string(row.get_ref(2).map_err(|e| error_for("读取基线发送人", e))?);
        let sender_wxid = cell_to_string(
            row.get_ref(3)
                .map_err(|e| error_for("读取基线发送人 wxid", e))?,
        );
        let content = cell_to_string(row.get_ref(4).map_err(|e| error_for("读取基线正文", e))?);
        let local_id = value_i64(
            row.get_ref(5)
                .map_err(|e| error_for("读取基线 local_id", e))?,
        );
        let created_at = value_i64(row.get_ref(6).map_err(|e| error_for("读取基线时间", e))?);
        let message = Message::from_seen_row(
            session.clone(),
            server_id,
            sender,
            sender_wxid,
            content,
            local_id,
            created_at,
        );
        out.entry(session).or_default().insert(server_id, message);
    }
    Ok(out)
}

fn upsert_seen(stmt: &mut Statement<'_>, message: &Message) -> Result<()> {
    stmt.execute(rusqlite::params![
        message.session,
        message.server_id,
        message.sender,
        message.sender_wxid,
        message.content,
        message.local_id,
        message.created_at
    ])
    .map_err(|e| error_for("更新基线消息", e))?;
    Ok(())
}

fn insert_recall(
    stmt: &mut Statement<'_>,
    message: &Message,
    recalled_at: i64,
    source: &str,
    detected_at: i64,
) -> Result<bool> {
    let changed = stmt
        .execute(rusqlite::params![
            message.server_id,
            message.session,
            message.sender,
            message.content,
            recalled_at,
            source,
            message.sender_wxid,
            message.chatroom_id,
            message.local_id,
            message.created_at,
            detected_at
        ])
        .map_err(|e| error_for("保存撤回消息", e))?;
    Ok(changed > 0)
}

fn open_rw(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path).map_err(|e| error_for("打开撤回归档", e))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn sanitize_media_path(raw: String) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let local_absolute = text.starts_with(['/', '~'])
        || lower.starts_with("file://")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || text.starts_with(r"\\")
        || drive_path
        || lower.contains("/users/")
        || lower.contains("/home/");
    let signed_remote = lower.contains("qpic.cn")
        || lower.contains("qq.com")
        || lower.contains("authkey=")
        || lower.contains("aeskey=")
        || lower.contains("token=")
        || lower.contains("encfilekey=");
    (!local_absolute && !signed_remote && !lower.contains("aeskey")).then(|| text.to_string())
}

fn parse_i64(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if text.is_empty() || text == "0" {
        return None;
    }
    text.parse::<i64>().ok().filter(|v| *v > 0)
}

fn value_i64(value: ValueRef<'_>) -> i64 {
    match value {
        ValueRef::Integer(v) => v,
        ValueRef::Real(v) => v as i64,
        ValueRef::Text(v) => String::from_utf8_lossy(v).trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn opt_i64(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(v) => Some(v),
        ValueRef::Real(v) => Some(v as i64),
        ValueRef::Text(v) => String::from_utf8_lossy(v).trim().parse().ok(),
        _ => None,
    }
}

fn opt_string(value: ValueRef<'_>) -> Option<String> {
    match value {
        ValueRef::Null => None,
        other => {
            let text = cell_to_string(other);
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
    }
}

fn error_for(context: &str, error: rusqlite::Error) -> VaultError {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("not a database")
        || lower.contains("malformed")
        || lower.contains("unsupported file format")
    {
        VaultError::Invalid(format!("{context} 失败：{text}"))
    } else {
        VaultError::Database(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_msg(session: &str, server_id: i64, local_id: i64, content: &str) -> Message {
        let chatroom_id = session.ends_with("@chatroom").then(|| session.to_string());
        Message {
            session: session.to_string(),
            server_id,
            sender: "Alice".to_string(),
            sender_wxid: "wxid_alice".to_string(),
            content: content.to_string(),
            local_id,
            created_at: 1_700_000_000 + local_id,
            chatroom_id,
        }
    }

    fn run_apply(
        conn: &Connection,
        current: &SessionMessages,
        tips: &[Tip],
    ) -> (usize, usize, usize) {
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        match apply_sync(conn, current, tips) {
            Ok(out) => {
                conn.execute_batch("COMMIT").unwrap();
                out
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                panic!("apply_sync 失败: {e}");
            }
        }
    }

    type SeenRowTuple = (String, i64, String, String, String, i64, i64);

    fn snapshot_seen(conn: &Connection) -> Vec<SeenRowTuple> {
        let mut stmt = conn
            .prepare(
                "SELECT session, server_id, sender, sender_wxid, content, local_id, created_at \
                 FROM seen_messages ORDER BY session, server_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    fn snapshot_recalls(conn: &Connection) -> Vec<(i64, String, String)> {
        let mut stmt = conn
            .prepare("SELECT server_id, content, source FROM recalls ORDER BY server_id")
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    #[test]
    fn apply_sync_skips_unchanged_rows_and_only_writes_changed_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(ARCHIVE_SCHEMA).unwrap();
        let mut current: SessionMessages = BTreeMap::new();
        for (session, sid, lid, text) in [
            ("wxid_a", 1001, 1, "hello"),
            ("wxid_a", 1002, 2, "world"),
            ("room1@chatroom", 2001, 3, "群消息一"),
            ("room1@chatroom", 2002, 4, "群消息二"),
        ] {
            current
                .entry(session.to_string())
                .or_default()
                .insert(sid, make_msg(session, sid, lid, text));
        }
        let tips = vec![
            Tip {
                session: "wxid_a".to_string(),
                tip_server_id: Some(9001),
                target_server_id: Some(1001),
                created_at: 1_700_005_000,
            },
            Tip {
                session: "wxid_a".to_string(),
                tip_server_id: Some(9002),
                target_server_id: None,
                created_at: 0,
            },
        ];

        let first = run_apply(&conn, &current, &tips);
        assert_eq!(first, (1, 0, 0));
        let seen0 = snapshot_seen(&conn);
        let recalls0 = snapshot_recalls(&conn);
        assert_eq!(seen0.len(), 4);

        // 完全相同的第二次同步：基线 upsert、recalls 与 processed_tips 都不应产生行写入。
        let before_unchanged = conn.total_changes();
        let seq_before: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='recalls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let second = run_apply(&conn, &current, &tips);
        let written_unchanged = conn.total_changes() - before_unchanged;
        assert_eq!(second, (0, 0, 0));
        assert_eq!(written_unchanged, 0, "无变化二次同步不应执行任何写行");
        let seq_after: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='recalls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            seq_after, seq_before,
            "无变化同步不得烧 AUTOINCREMENT 序列号"
        );
        assert_eq!(snapshot_seen(&conn), seen0);
        assert_eq!(snapshot_recalls(&conn), recalls0);

        // 只改一条消息正文：total_changes 只增加 1，证明仅写入这一条。
        current
            .get_mut("wxid_a")
            .unwrap()
            .get_mut(&1002)
            .unwrap()
            .content = "world-updated".to_string();
        let before_one = conn.total_changes();
        let third = run_apply(&conn, &current, &tips);
        let written_one = conn.total_changes() - before_one;
        assert_eq!(third, (0, 0, 0));
        assert_eq!(written_one, 1, "单条字段变更只能触发一次基线 upsert");
        let seen1 = snapshot_seen(&conn);
        assert_eq!(seen1.len(), 4);
        let changed: Vec<_> = seen1.iter().filter(|r| r.1 == 1002).collect();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].4, "world-updated");
        assert_eq!(snapshot_recalls(&conn), recalls0);

        // 清空单个会话仍走 preserve_baseline，不误删基线也不写库。
        current.remove("wxid_a");
        let before_clear = conn.total_changes();
        let fourth = run_apply(&conn, &current, &tips);
        assert_eq!(fourth, (0, 0, 1));
        assert_eq!(conn.total_changes() - before_clear, 0);
        assert_eq!(snapshot_seen(&conn), seen1);
    }

    #[test]
    fn revoke_target_uses_detail_when_present_and_falls_back_to_xml() {
        let with_text = "<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>12345</newmsgid>\
                         <replacemsg>\"Alice\" 撤回了一条消息</replacemsg></revokemsg></sysmsg>";
        let parsed = parse_message(10002, with_text.as_bytes());
        assert_eq!(parsed.kind, "revoke");
        assert_eq!(
            parsed.detail.get("newmsgid").map(String::as_str),
            Some("12345")
        );
        assert_eq!(
            revoke_target(10002, &parsed.kind, with_text, &parsed.text, &parsed.detail),
            Some(Some(12345))
        );
        // raw 为压缩字节（lossy 后非 XML）时也能靠 detail 命中目标。
        let compressed_like = String::from_utf8_lossy(&[0x28, 0xb5, 0x2f, 0xfd, 0xff, 0xfe]);
        assert_eq!(
            revoke_target(
                10002,
                &parsed.kind,
                &compressed_like,
                &parsed.text,
                &parsed.detail
            ),
            Some(Some(12345))
        );

        // 缺 replacemsg/content 时 parse_sysmsg 不填 detail，回退原 XML 解析仍能拿到 newmsgid。
        let no_replacemsg = "<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>777</newmsgid>\
                             </revokemsg></sysmsg>";
        let parsed_fallback = parse_message(10002, no_replacemsg.as_bytes());
        assert_eq!(parsed_fallback.kind, "revoke");
        assert!(!parsed_fallback.detail.contains_key("newmsgid"));
        assert_eq!(
            revoke_target(
                10002,
                &parsed_fallback.kind,
                no_replacemsg,
                &parsed_fallback.text,
                &parsed_fallback.detail
            ),
            Some(Some(777))
        );

        // 混合大小写英文提示候选不会误判普通文本；普通「撤回」文字候选不崩溃且保持原语义。
        assert_eq!(
            revoke_target(
                1,
                "text",
                "Bob ReCaLlEd A mEsSaGe",
                "Bob recalled a message",
                &BTreeMap::new()
            ),
            None
        );
        assert_eq!(
            revoke_target(
                1,
                "text",
                "有人提到撤回这两个字",
                "有人提到撤回这两个字",
                &BTreeMap::new()
            ),
            None
        );
    }
}
