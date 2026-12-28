//! 统一解析档案库（Catalog）。
//!
//! 原始备份层（`wxlink dbbackup`）只负责把加密库和附件原样存下来；本库负责把它们
//! 解析成可筛选、可检索、可增量重跑的规范化消息。Catalog 是派生数据：删掉之后
//! 可以从原始快照重建，因此这里不保存任何密钥，也不修改原始快照。

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::types::{Value, ValueRef};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wxlink_common::time::{format_unix_ts, now_ts_and_text, parse_time_spec};

pub mod assets;
pub mod external;
pub mod site;
pub mod wechat;

pub use external::ImportFormat;
pub use wechat::{discover_chats, WechatSnapshot};

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("数据库错误：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("文件错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, CatalogError>;

fn other(message: impl Into<String>) -> CatalogError {
    CatalogError::Other(message.into())
}

fn now_text() -> String {
    now_ts_and_text().1
}

/// 附件处理方式：不处理 / 只记媒体状态（定位） / 复制到档案库。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentMode {
    #[default]
    None,
    Locate,
    Copy,
}

impl AttachmentMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "no" => Ok(Self::None),
            "locate" | "located" | "index" => Ok(Self::Locate),
            "copy" | "backup" => Ok(Self::Copy),
            unknown => Err(other(format!(
                "不支持的附件方式 {unknown}（可选: none, locate, copy）"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Locate => "locate",
            Self::Copy => "copy",
        }
    }
}

/// 入库模式：默认增量合并（只增/改不删）；`Replace` 只在用户单次明确重建时使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    #[default]
    Merge,
    Replace,
}

impl SyncMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "merge" | "append" | "incremental" => Ok(Self::Merge),
            "replace" | "rebuild" => Ok(Self::Replace),
            unknown => Err(other(format!(
                "不支持的入库模式 {unknown}（可选: merge 增量合并, replace 明确重建）"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Replace => "replace",
        }
    }
}

impl std::fmt::Display for SyncMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 解析范围规则。`chats = None` 表示全部会话；`Some(vec![])` 表示明确不选任何会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default)]
    pub id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub chats: Option<Vec<String>>,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub after_time: Option<i64>,
    #[serde(default)]
    pub before_time: Option<i64>,
    /// 空 = 全部类型。
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub attachments: AttachmentMode,
    #[serde(default)]
    pub auto_run: bool,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            id: None,
            name: "全部会话".into(),
            chats: None,
            days: None,
            after_time: None,
            before_time: None,
            kinds: Vec::new(),
            attachments: AttachmentMode::None,
            auto_run: false,
        }
    }
}

impl Rule {
    /// `days` 和 `after_time` 同时存在时取更近的那个下界。
    pub fn effective_after(&self, now: i64) -> Option<i64> {
        let by_days = self
            .days
            .filter(|d| *d > 0)
            .map(|d| now.saturating_sub(d.saturating_mul(86_400)));
        match (by_days, self.after_time) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn kind_allowed(&self, kind: &str) -> bool {
        self.kinds.is_empty() || self.kinds.iter().any(|k| k.eq_ignore_ascii_case(kind))
    }
}

/// 从微信快照发现的一个候选会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatInfo {
    pub chat_wxid: String,
    pub display_name: String,
    pub chat_type: String,
    pub message_count: u64,
    pub first_time: i64,
    pub last_time: i64,
    pub table_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportReport {
    pub source_id: i64,
    pub kind: String,
    pub path: String,
    pub conversations: usize,
    /// 本次规则匹配并处理的消息条数（等于 inserted + updated + unchanged）。
    pub messages: usize,
    /// 消息对附件的引用次数（历史兼容字段）；真实新增文件行数看 `attachments_added`。
    pub attachments: usize,
    pub skipped: usize,
    pub seconds: f64,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub mode: SyncMode,
    #[serde(default)]
    pub inserted: usize,
    #[serde(default)]
    pub updated: usize,
    #[serde(default)]
    pub unchanged: usize,
    #[serde(default)]
    pub attachments_added: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceView {
    pub id: i64,
    pub kind: String,
    pub label: String,
    pub account: String,
    pub path: String,
    pub imported_at: String,
    pub conversations: i64,
    pub messages: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversationView {
    pub id: i64,
    pub source_id: i64,
    pub source_label: String,
    pub source_kind: String,
    pub account: String,
    pub chat_wxid: String,
    pub display_name: String,
    pub chat_type: String,
    pub last_time: i64,
    pub last_time_text: String,
    pub message_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttachmentView {
    pub sha256: String,
    pub size: u64,
    pub mime: String,
    pub ext: String,
    pub original_name: String,
    pub stored_path: String,
    pub source_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessageView {
    pub id: i64,
    pub conversation_id: i64,
    pub source_id: i64,
    pub source_label: String,
    pub source_kind: String,
    pub conversation_display: String,
    pub chat_wxid: String,
    pub shard: String,
    pub local_id: String,
    pub sort_seq: i64,
    pub create_time: i64,
    pub time_text: String,
    pub local_type: i64,
    pub kind: String,
    pub is_self: bool,
    pub sender_wxid: String,
    pub sender_display: String,
    pub text: String,
    pub quote_text: String,
    pub detail_json: String,
    pub media_status: String,
    pub attachment: Option<AttachmentView>,
}

/// 消息排序方向。搜索默认从新到旧；按会话读时间线时可改为正序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MessageOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessageQuery {
    pub conversation_id: Option<i64>,
    pub source_id: Option<i64>,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub after_time: Option<i64>,
    #[serde(default)]
    pub before_time: Option<i64>,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub order: MessageOrder,
}

impl MessageQuery {
    pub const DEFAULT_LIMIT: usize = 200;
    pub const MAX_LIMIT: usize = 2000;

    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            Self::DEFAULT_LIMIT
        } else {
            self.limit.min(Self::MAX_LIMIT)
        }
    }
}

/// 只读体检结果。只包含结构版本和数量，不包含消息正文、昵称或附件文件名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDiagnosis {
    pub schema_version: String,
    pub quick_check: String,
    pub sources: i64,
    pub conversations: i64,
    pub messages: i64,
    pub attachments: i64,
    pub attachment_bytes: i64,
    /// 清单里记录了归档位置，但磁盘上找不到的文件数。
    pub missing_attachments: usize,
    /// 文件存在但大小与清单不一致的数量。
    pub mismatched_attachments: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogStats {
    pub sources: i64,
    pub conversations: i64,
    pub messages: i64,
    pub attachments: i64,
    pub attachment_bytes: i64,
    /// 没有任何消息引用的附件行数；只统计不自动删，确认后用 gc-attachments。
    #[serde(default)]
    pub orphan_attachments: i64,
    #[serde(default)]
    pub orphan_attachment_bytes: i64,
}

/// 无主附件清理预览/执行项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentGcItem {
    pub id: i64,
    pub sha256: String,
    pub size: u64,
    pub original_name: String,
    pub stored_path: String,
}

/// 无主附件清理报告。`apply=false` 时只读，绝不写库或删文件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttachmentGcReport {
    pub applied: bool,
    pub candidates: usize,
    pub total_bytes: u64,
    pub removed_rows: usize,
    pub removed_files: usize,
    pub items: Vec<AttachmentGcItem>,
    pub warnings: Vec<String>,
}

/// 档案库覆盖的时间范围；空库时两个时间均为 `None`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageTimeRange {
    pub first_message_time: Option<i64>,
    pub first_message_time_text: String,
    pub last_message_time: Option<i64>,
    pub last_message_time_text: String,
}

/// 按解析后的消息类型统计条数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageKindCount {
    pub kind: String,
    pub messages: i64,
}

/// 入库时由解析器准备的一条规范消息。
#[derive(Debug, Clone)]
pub struct NewMessage {
    pub origin_key: String,
    pub shard: String,
    pub local_id: String,
    pub sort_seq: i64,
    pub create_time: i64,
    pub local_type: i64,
    pub kind: String,
    pub is_self: bool,
    pub sender_wxid: String,
    pub sender_display: String,
    pub text: String,
    pub quote_text: String,
    pub detail_json: String,
    pub media_status: String,
    pub attachment_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct StoredAttachment {
    pub id: i64,
    pub sha256: String,
}

pub struct Catalog {
    pub(crate) conn: Connection,
    data_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpsertKind {
    Inserted,
    Updated,
    Unchanged,
}

// 列顺序固定与旧 EXISTING_COLS 一致，用字面量常量配合 prepare_cached 走连接语句缓存，
// 不再为每条消息拼 SQL 和触发 sqlite3_prepare。
const UPSERT_EXACT_SQL: &str = "SELECT id, origin_key, shard, local_id, sort_seq, create_time, local_type, kind, COALESCE(is_self,0), sender_wxid, sender_display, text, quote_text, detail_json, media_status, attachment_id FROM messages WHERE source_id=?1 AND origin_key=?2";
const UPSERT_FALLBACK_SQL: &str = "SELECT id, origin_key, shard, local_id, sort_seq, create_time, local_type, kind, COALESCE(is_self,0), sender_wxid, sender_display, text, quote_text, detail_json, media_status, attachment_id FROM messages WHERE source_id=?1 AND conversation_id=?2 AND create_time=?3 AND local_id=?4 LIMIT 50";
const INSERT_MESSAGE_SQL: &str = "INSERT INTO messages(
    source_id, conversation_id, origin_key, shard, local_id, sort_seq,
    create_time, local_type, kind, is_self, sender_wxid, sender_display,
    text, quote_text, detail_json, media_status, attachment_id
) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
ON CONFLICT(source_id, origin_key) DO UPDATE SET
    conversation_id = excluded.conversation_id,
    shard = excluded.shard,
    local_id = excluded.local_id,
    sort_seq = excluded.sort_seq,
    create_time = excluded.create_time,
    local_type = excluded.local_type,
    kind = excluded.kind,
    is_self = excluded.is_self,
    sender_wxid = excluded.sender_wxid,
    sender_display = excluded.sender_display,
    text = excluded.text,
    quote_text = excluded.quote_text,
    detail_json = excluded.detail_json,
    media_status = excluded.media_status,
    attachment_id = excluded.attachment_id";
const UPDATE_MESSAGE_SQL: &str =
    "UPDATE messages SET origin_key=?1, conversation_id=?2, shard=?3, local_id=?4,
    sort_seq=?5, create_time=?6, local_type=?7, kind=?8, is_self=?9,
    sender_wxid=?10, sender_display=?11, text=?12, quote_text=?13, detail_json=?14,
    media_status=?15, attachment_id=?16
 WHERE id=?17";

/// 文本列按 UTF-8 字节与预期字符串比较，结果与字符串相等判断完全相同，但不在行上分配 String。
fn text_col_eq(row: &rusqlite::Row<'_>, idx: usize, expected: &str) -> rusqlite::Result<bool> {
    Ok(match row.get_ref(idx)? {
        ValueRef::Text(bytes) => bytes == expected.as_bytes(),
        _ => false,
    })
}

/// 在游标行上直接提取 (id, 生效 attachment_id, 是否与输入完全相同) 纯标量结果。
fn classify_existing_row(
    row: &rusqlite::Row<'_>,
    msg: &NewMessage,
) -> rusqlite::Result<(i64, Option<i64>, bool)> {
    let id: i64 = row.get(0)?;
    let existing_attachment: Option<i64> = row.get(15)?;
    // 本次未启用附件复制时不把已有附件引用清成 NULL。
    let effective_attachment = msg.attachment_id.or(existing_attachment);
    let same = text_col_eq(row, 1, &msg.origin_key)?
        && text_col_eq(row, 2, &msg.shard)?
        && text_col_eq(row, 3, &msg.local_id)?
        && row.get::<_, i64>(4)? == msg.sort_seq
        && row.get::<_, i64>(5)? == msg.create_time
        && row.get::<_, i64>(6)? == msg.local_type
        && text_col_eq(row, 7, &msg.kind)?
        && (row.get::<_, i64>(8)? != 0) == msg.is_self
        && text_col_eq(row, 9, &msg.sender_wxid)?
        && text_col_eq(row, 10, &msg.sender_display)?
        && text_col_eq(row, 11, &msg.text)?
        && text_col_eq(row, 12, &msg.quote_text)?
        && text_col_eq(row, 13, &msg.detail_json)?
        && text_col_eq(row, 14, &msg.media_status)?
        && existing_attachment == effective_attachment;
    Ok((id, effective_attachment, same))
}

/// 旧键回退条件与原逐行 find 保持一致；首行命中即由调用方停止游标，不再收集 50 行字符串。
fn fallback_row_match(
    row: &rusqlite::Row<'_>,
    msg: &NewMessage,
    matched_ids: &std::collections::HashSet<i64>,
) -> rusqlite::Result<Option<(i64, Option<i64>, bool)>> {
    let id: i64 = row.get(0)?;
    if matched_ids.contains(&id) {
        return Ok(None);
    }
    let matched = if msg.local_id.is_empty() {
        text_col_eq(row, 11, &msg.text)? && text_col_eq(row, 9, &msg.sender_wxid)?
    } else {
        (text_col_eq(row, 2, &msg.shard)? && row.get::<_, i64>(4)? == msg.sort_seq)
            || text_col_eq(row, 11, &msg.text)?
    };
    if matched {
        classify_existing_row(row, msg).map(Some)
    } else {
        Ok(None)
    }
}

static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 附件复制或改名失败/提前返回时兜底删除临时文件；rename 成功后 disarm，避免误删已就位文件。
/// 现有 GC 只按数据库行清理正式附件，孤儿 .tmp 必须靠该守卫回收。
struct TempAttachmentGuard {
    path: PathBuf,
    armed: bool,
}

impl TempAttachmentGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempAttachmentGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// query_messages 与 query_conversation_after 共用的行映射，避免两套列映射规则漂移。
fn map_message_view(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageView> {
    let create_time: i64 = row.get(10)?;
    let media_status: String = row.get(19)?;
    let attachment = if row.get::<_, Option<String>>(20)?.is_some() {
        Some(AttachmentView {
            sha256: row.get::<_, Option<String>>(20)?.unwrap_or_default(),
            size: row.get::<_, Option<i64>>(21)?.unwrap_or(0).max(0) as u64,
            mime: row.get::<_, Option<String>>(22)?.unwrap_or_default(),
            ext: row.get::<_, Option<String>>(23)?.unwrap_or_default(),
            original_name: row.get::<_, Option<String>>(24)?.unwrap_or_default(),
            stored_path: row.get::<_, Option<String>>(25)?.unwrap_or_default(),
            source_path: row.get::<_, Option<String>>(26)?.unwrap_or_default(),
        })
    } else {
        None
    };
    Ok(MessageView {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        source_id: row.get(2)?,
        source_label: row.get(3)?,
        source_kind: row.get(4)?,
        conversation_display: row.get(5)?,
        chat_wxid: row.get(6)?,
        shard: row.get(7)?,
        local_id: row.get(8)?,
        sort_seq: row.get(9)?,
        create_time,
        time_text: if create_time > 0 {
            format_unix_ts(create_time)
        } else {
            String::new()
        },
        local_type: row.get(11)?,
        kind: row.get(12)?,
        is_self: row.get::<_, i64>(13)? != 0,
        sender_wxid: row.get(14)?,
        sender_display: row.get(15)?,
        text: row.get(16)?,
        quote_text: row.get(17)?,
        detail_json: row.get(18)?,
        media_status,
        attachment,
    })
}

/// 映射会话基础列（0..=8），message_count 由调用方按场景决定是否计算/填入。
fn map_conversation_view(
    row: &rusqlite::Row<'_>,
    message_count: i64,
) -> rusqlite::Result<ConversationView> {
    let last_time: i64 = row.get(8)?;
    Ok(ConversationView {
        id: row.get(0)?,
        source_id: row.get(1)?,
        source_label: row.get(2)?,
        source_kind: row.get(3)?,
        account: row.get(4)?,
        chat_wxid: row.get(5)?,
        display_name: row.get(6)?,
        chat_type: row.get(7)?,
        last_time,
        last_time_text: if last_time > 0 {
            format_unix_ts(last_time)
        } else {
            String::new()
        },
        message_count,
    })
}

impl Catalog {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                wxlink_common::win_acl::ensure_private_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        // 档案库含明文聊天正文：库文件本身也收紧私有 DACL（WAL/SHM 在父目录私有 OICI 下新建时自动继承）。
        wxlink_common::win_acl::restrict_private_dacl(path)?;
        let data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let catalog = Self { conn, data_dir };
        catalog.init()?;
        Ok(catalog)
    }

    pub fn open_in_memory(data_dir: &Path) -> Result<Self> {
        wxlink_common::win_acl::ensure_private_dir_all(data_dir)?;
        let conn = Connection::open_in_memory()?;
        let catalog = Self {
            conn,
            data_dir: data_dir.to_path_buf(),
        };
        catalog.init()?;
        Ok(catalog)
    }

    /// 只打开已经存在的 Catalog 用于查询。
    ///
    /// 不能复用 `open`：它会建目录、补表和切换 WAL，这些都是写入。MCP 的离线工具
    /// 只是读者，路径写错时应当明确失败，不能在空目录里悄悄造出一个空档案库。
    pub fn open_read_only(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(other(format!(
                "档案库不存在或不是普通文件: {}（先用 wxlink catalog 建库/解析，或传入已存在的 db_path）",
                path.display()
            )));
        }
        let path =
            std::path::absolute(path).map_err(|e| other(format!("无法解析档案库路径: {e}")))?;
        let conn = open_read_only_connection(&path)?;
        read_schema_version(&conn)?;
        let data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Ok(Self { conn, data_dir })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn attachment_file(&self, stored_path: &str) -> PathBuf {
        self.data_dir.join(stored_path)
    }

    fn init(&self) -> Result<()> {
        // WAL 让 GUI 读和后台解析写互不阻塞；内存库会忽略 WAL 设置。
        self.conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', '1');
             CREATE TABLE IF NOT EXISTS sources (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind TEXT NOT NULL,
                 label TEXT NOT NULL,
                 account TEXT NOT NULL DEFAULT '',
                 path TEXT NOT NULL,
                 fingerprint TEXT NOT NULL DEFAULT '',
                 imported_at TEXT NOT NULL,
                 UNIQUE(kind, path)
             );
             CREATE TABLE IF NOT EXISTS conversations (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                 account TEXT NOT NULL DEFAULT '',
                 chat_wxid TEXT NOT NULL,
                 display_name TEXT NOT NULL DEFAULT '',
                 chat_type TEXT NOT NULL DEFAULT 'unknown',
                 last_time INTEGER NOT NULL DEFAULT 0,
                 UNIQUE(source_id, account, chat_wxid)
             );
             CREATE TABLE IF NOT EXISTS attachments (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 sha256 TEXT NOT NULL UNIQUE,
                 size INTEGER NOT NULL,
                 mime TEXT NOT NULL DEFAULT '',
                 ext TEXT NOT NULL DEFAULT '',
                 original_name TEXT NOT NULL DEFAULT '',
                 source_path TEXT NOT NULL DEFAULT '',
                 stored_path TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                 conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                 origin_key TEXT NOT NULL,
                 shard TEXT NOT NULL DEFAULT '',
                 local_id TEXT NOT NULL DEFAULT '',
                 sort_seq INTEGER NOT NULL DEFAULT 0,
                 create_time INTEGER NOT NULL,
                 local_type INTEGER NOT NULL DEFAULT 0,
                 kind TEXT NOT NULL,
                 is_self INTEGER NOT NULL DEFAULT 0,
                 sender_wxid TEXT NOT NULL DEFAULT '',
                 sender_display TEXT NOT NULL DEFAULT '',
                 text TEXT NOT NULL DEFAULT '',
                 quote_text TEXT NOT NULL DEFAULT '',
                 detail_json TEXT NOT NULL DEFAULT '{}',
                 media_status TEXT NOT NULL DEFAULT '',
                 attachment_id INTEGER REFERENCES attachments(id),
                 UNIQUE(source_id, origin_key)
             );
             CREATE INDEX IF NOT EXISTS idx_messages_conv_time
                 ON messages(conversation_id, create_time);
             CREATE INDEX IF NOT EXISTS idx_messages_time
                 ON messages(create_time);
             CREATE INDEX IF NOT EXISTS idx_messages_kind
                 ON messages(kind);
             CREATE TABLE IF NOT EXISTS rules (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 name TEXT NOT NULL UNIQUE,
                 spec_json TEXT NOT NULL,
                 auto_run INTEGER NOT NULL DEFAULT 0,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS runs (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 rule_name TEXT NOT NULL DEFAULT '',
                 source_id INTEGER,
                 action TEXT NOT NULL,
                 status TEXT NOT NULL,
                 started_at TEXT NOT NULL,
                 finished_at TEXT NOT NULL DEFAULT '',
                 conversations INTEGER NOT NULL DEFAULT 0,
                 messages INTEGER NOT NULL DEFAULT 0,
                 attachments INTEGER NOT NULL DEFAULT 0,
                 error TEXT NOT NULL DEFAULT ''
             );",
        )?;
        Ok(())
    }

    pub fn save_rule(&mut self, rule: &mut Rule) -> Result<i64> {
        if rule.name.trim().is_empty() {
            return Err(other("规则名不能为空"));
        }
        let now = now_text();
        let spec =
            serde_json::to_string(rule).map_err(|e| other(format!("序列化规则失败: {e}")))?;
        self.conn.execute(
            "INSERT INTO rules(name, spec_json, auto_run, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(name) DO UPDATE SET
                 spec_json = excluded.spec_json,
                 auto_run = excluded.auto_run,
                 updated_at = excluded.updated_at",
            params![rule.name, spec, rule.auto_run as i64, now],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM rules WHERE name = ?1",
            params![rule.name],
            |row| row.get(0),
        )?;
        rule.id = Some(id);
        Ok(id)
    }

    pub fn list_rules(&self) -> Result<Vec<Rule>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, spec_json, auto_run FROM rules ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, spec, auto_run) = row?;
            let mut rule: Rule = serde_json::from_str(&spec)
                .map_err(|e| other(format!("规则 {id} 的 JSON 损坏: {e}")))?;
            rule.id = Some(id);
            rule.auto_run = auto_run != 0;
            out.push(rule);
        }
        Ok(out)
    }

    pub fn find_rule(&self, name: &str) -> Result<Option<Rule>> {
        Ok(self.list_rules()?.into_iter().find(|r| r.name == name))
    }

    pub fn delete_rule(&mut self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM rules WHERE id = ?1", params![id])?
            > 0)
    }

    pub(crate) fn upsert_source(
        &self,
        kind: &str,
        label: &str,
        account: &str,
        path: &str,
        fingerprint: &str,
    ) -> Result<i64> {
        let now = now_text();
        self.conn.execute(
            "INSERT INTO sources(kind, label, account, path, fingerprint, imported_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(kind, path) DO UPDATE SET
                 label = excluded.label,
                 account = excluded.account,
                 fingerprint = excluded.fingerprint,
                 imported_at = excluded.imported_at",
            params![kind, label, account, path, fingerprint, now],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM sources WHERE kind = ?1 AND path = ?2",
            params![kind, path],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn upsert_conversation(
        &self,
        source_id: i64,
        account: &str,
        chat_wxid: &str,
        display_name: &str,
        chat_type: &str,
        last_time: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO conversations(source_id, account, chat_wxid, display_name, chat_type, last_time)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(source_id, account, chat_wxid) DO UPDATE SET
                 display_name = excluded.display_name,
                 chat_type = excluded.chat_type,
                 last_time = MAX(conversations.last_time, excluded.last_time)",
            params![source_id, account, chat_wxid, display_name, chat_type, last_time],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM conversations
             WHERE source_id = ?1 AND account = ?2 AND chat_wxid = ?3",
            params![source_id, account, chat_wxid],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn delete_conversation_messages(&self, conversation_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM messages WHERE conversation_id = ?1",
            params![conversation_id],
        )?;
        Ok(())
    }

    pub(crate) fn delete_source_conversations(&self, source_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM conversations WHERE source_id = ?1",
            params![source_id],
        )?;
        Ok(())
    }

    pub(crate) fn insert_message(
        &self,
        source_id: i64,
        conversation_id: i64,
        msg: &NewMessage,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(INSERT_MESSAGE_SQL)?;
        stmt.execute(params![
            source_id,
            conversation_id,
            msg.origin_key,
            msg.shard,
            msg.local_id,
            msg.sort_seq,
            msg.create_time,
            msg.local_type,
            msg.kind,
            msg.is_self as i64,
            msg.sender_wxid,
            msg.sender_display,
            msg.text,
            msg.quote_text,
            msg.detail_json,
            msg.media_status,
            msg.attachment_id,
        ])?;
        Ok(())
    }

    /// 合并或插入一条消息并返回真实动作；只在调用方事务内执行。
    /// `matched_ids` 防止同批次多条无稳定 id 的相似消息在旧键回退匹配时重复命中同一行。
    pub(crate) fn upsert_message_tracked(
        &self,
        source_id: i64,
        conversation_id: i64,
        msg: &NewMessage,
        matched_ids: &mut std::collections::HashSet<i64>,
    ) -> Result<UpsertKind> {
        // prepare_cached 返回的语句借用连接：先在块作用域内读完行并提取纯标量，让 rows/stmt
        // 在块尾 drop 归还缓存，块外再执行 UPDATE/INSERT，避免活动游标未释放时对同连接写库。
        let exact = {
            let mut stmt = self.conn.prepare_cached(UPSERT_EXACT_SQL)?;
            let mut rows = stmt.query(params![source_id, msg.origin_key])?;
            match rows.next()? {
                Some(row) => Some(classify_existing_row(row, msg)?),
                None => None,
            }
        };

        let chosen = if exact.is_some() {
            exact
        } else {
            // 兼容旧库 origin_key（以及分片改名后的旧行）：按会话+时间+local_id 缩小候选后游标核对。
            let mut stmt = self.conn.prepare_cached(UPSERT_FALLBACK_SQL)?;
            let mut rows = stmt.query(params![
                source_id,
                conversation_id,
                msg.create_time,
                msg.local_id
            ])?;
            let mut found = None;
            while let Some(row) = rows.next()? {
                // 保留原 matched_ids 排除与匹配条件，第一条满足即 break，不再物化 50 行。
                if let Some(hit) = fallback_row_match(row, msg, matched_ids)? {
                    found = Some(hit);
                    break;
                }
            }
            found
        };

        if let Some((row_id, effective_attachment, same)) = chosen {
            matched_ids.insert(row_id);
            if same {
                return Ok(UpsertKind::Unchanged);
            }
            let mut stmt = self.conn.prepare_cached(UPDATE_MESSAGE_SQL)?;
            stmt.execute(params![
                msg.origin_key,
                conversation_id,
                msg.shard,
                msg.local_id,
                msg.sort_seq,
                msg.create_time,
                msg.local_type,
                msg.kind,
                i64::from(msg.is_self),
                msg.sender_wxid,
                msg.sender_display,
                msg.text,
                msg.quote_text,
                msg.detail_json,
                msg.media_status,
                effective_attachment,
                row_id,
            ])?;
            Ok(UpsertKind::Updated)
        } else {
            self.insert_message(source_id, conversation_id, msg)?;
            matched_ids.insert(self.conn.last_insert_rowid());
            Ok(UpsertKind::Inserted)
        }
    }

    pub fn store_attachment(
        &mut self,
        source_path: &Path,
        original_name: &str,
        mime: &str,
    ) -> Result<StoredAttachment> {
        self.store_attachment_tracked(source_path, original_name, mime)
            .map(|(stored, _)| stored)
    }

    /// 归档一个本地附件文件并关联到指定消息；已存在同哈希文件时复用原归档副本。
    pub fn attach_archived_file(
        &mut self,
        message_id: i64,
        source_path: &Path,
        original_name: &str,
        mime: &str,
    ) -> Result<StoredAttachment> {
        let stored = self.store_attachment(source_path, original_name, mime)?;
        let changed = self.conn.execute(
            "UPDATE messages SET attachment_id=?1, media_status='archived_copy' WHERE id=?2",
            params![stored.id, message_id],
        )?;
        if changed == 0 {
            return Err(other(format!(
                "消息编号 {message_id} 不存在，未关联归档附件"
            )));
        }
        Ok(stored)
    }

    /// 与 `store_attachment` 相同，但额外返回该附件是否为本次新建的附件记录。
    pub fn store_attachment_tracked(
        &mut self,
        source_path: &Path,
        original_name: &str,
        mime: &str,
    ) -> Result<(StoredAttachment, bool)> {
        let bytes_hash = sha256_file(source_path)?;
        let sha_hex: String = bytes_hash.iter().map(|b| format!("{b:02x}")).collect();
        let size = fs::metadata(source_path)?.len() as i64;
        let ext: String = source_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                e.chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .take(10)
                    .collect::<String>()
                    .to_ascii_lowercase()
            })
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "bin".into());
        if !self.data_dir.join("attachments").exists() {
            wxlink_common::win_acl::ensure_private_dir_all(&self.data_dir.join("attachments"))?;
        }
        let rel = format!("attachments/{sha_hex}.{ext}");
        let dest = self.data_dir.join(&rel);
        if !dest.exists() {
            // 固定 PID 后缀在并发归档同哈希附件时会碰撞同一 tmp 路径；叠加纳秒与原子序号保证唯一。
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = TMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp =
                dest.with_extension(format!("{ext}.tmp.{}-{nonce}-{seq}", std::process::id()));
            let mut tmp_guard = TempAttachmentGuard::new(tmp.clone());
            fs::copy(source_path, &tmp)?;
            fs::rename(&tmp, &dest)?;
            tmp_guard.disarm();
        }
        let existed: Option<i64> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT id FROM attachments WHERE sha256 = ?1")?;
            stmt.query_row(params![sha_hex], |r| r.get(0)).optional()?
        };
        let now = now_text();
        {
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO attachments(sha256, size, mime, ext, original_name, source_path, stored_path, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(sha256) DO UPDATE SET
                     size = excluded.size,
                     mime = CASE WHEN excluded.mime <> '' THEN excluded.mime ELSE attachments.mime END,
                     original_name = CASE WHEN excluded.original_name <> '' THEN excluded.original_name ELSE attachments.original_name END,
                     source_path = excluded.source_path,
                     stored_path = excluded.stored_path",
            )?;
            stmt.execute(params![
                sha_hex,
                size,
                mime,
                ext,
                original_name,
                source_path.display().to_string(),
                rel,
                now
            ])?;
        }
        // 冲突更新不改 id/sha256，已存在行直接复用插入前查到的 id；新插入行取 last_insert_rowid，
        // 省去末尾重复 SELECT id，返回值与原实现完全一致。
        let id = match existed {
            Some(id) => id,
            None => self.conn.last_insert_rowid(),
        };
        Ok((
            StoredAttachment {
                id,
                sha256: sha_hex,
            },
            existed.is_none(),
        ))
    }

    pub fn list_sources(&self) -> Result<Vec<SourceView>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.kind, s.label, s.account, s.path, s.imported_at,
                    (SELECT count(*) FROM conversations c WHERE c.source_id = s.id),
                    (SELECT count(*) FROM messages m WHERE m.source_id = s.id)
             FROM sources s ORDER BY s.imported_at DESC, s.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SourceView {
                id: row.get(0)?,
                kind: row.get(1)?,
                label: row.get(2)?,
                account: row.get(3)?,
                path: row.get(4)?,
                imported_at: row.get(5)?,
                conversations: row.get(6)?,
                messages: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn list_conversations(&self) -> Result<Vec<ConversationView>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.source_id, s.label, s.kind, c.account, c.chat_wxid,
                    c.display_name, c.chat_type, c.last_time,
                    (SELECT count(*) FROM messages m WHERE m.conversation_id = c.id)
             FROM conversations c
             JOIN sources s ON s.id = c.source_id
             WHERE EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id)
             ORDER BY c.last_time DESC, c.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let last_time: i64 = row.get(8)?;
            Ok(ConversationView {
                id: row.get(0)?,
                source_id: row.get(1)?,
                source_label: row.get(2)?,
                source_kind: row.get(3)?,
                account: row.get(4)?,
                chat_wxid: row.get(5)?,
                display_name: row.get(6)?,
                chat_type: row.get(7)?,
                last_time,
                last_time_text: if last_time > 0 {
                    format_unix_ts(last_time)
                } else {
                    String::new()
                },
                message_count: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 分页查询有消息会话：结果与「list_conversations 后过滤 source_id/search 再 skip/take」完全一致，
    /// 但 message_count 只对当前页 limit 行计算，不再对全库几万会话逐个算 count 后丢弃。
    pub fn query_conversations_page(
        &self,
        source_id: Option<i64>,
        search: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ConversationView>, usize)> {
        let needle = search
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);

        let mut base_cond =
            String::from("EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id)");
        let mut where_values: Vec<Value> = Vec::new();
        if let Some(sid) = source_id {
            base_cond.push_str(" AND c.source_id = ?");
            where_values.push(Value::Integer(sid));
        }

        if let Some(needle) = needle {
            // Rust str::to_lowercase 与 SQLite 内置 lower() 对非 ASCII 字符规则不同（如 Ä、Σ、K、İ），
            // 直接下推 instr(lower(...), ?) 会产生漏匹配导致 page/total 与旧版不一致；因此有关键词时
            // 只下推 source_id 与基础条件，取不算 count 的轻量行在 Rust 侧做与旧版逐字相同的过滤。
            let list_sql = format!(
                "SELECT c.id, c.source_id, s.label, s.kind, c.account, c.chat_wxid,
                        c.display_name, c.chat_type, c.last_time
                 FROM conversations c
                 JOIN sources s ON s.id = c.source_id
                 WHERE {base_cond}
                 ORDER BY c.last_time DESC, c.id DESC"
            );
            let matched: Vec<ConversationView> = {
                let mut stmt = self.conn.prepare_cached(&list_sql)?;
                let rows = stmt.query_map(params_from_iter(where_values.iter()), |row| {
                    map_conversation_view(row, 0)
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let conv = row?;
                    if [
                        conv.display_name.as_str(),
                        conv.chat_wxid.as_str(),
                        conv.source_label.as_str(),
                        conv.source_kind.as_str(),
                        conv.account.as_str(),
                    ]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&needle))
                    {
                        out.push(conv);
                    }
                }
                out
            }; // 块尾 stmt/rows 已 drop，下面复用同一连接查当前页 message_count 不会撞借用。
            let total = matched.len();
            let mut page: Vec<ConversationView> =
                matched.into_iter().skip(offset).take(limit).collect();
            self.fill_conversation_counts(&mut page)?;
            Ok((page, total))
        } else {
            let count_sql =
                format!("SELECT count(*) FROM conversations c JOIN sources s ON s.id = c.source_id WHERE {base_cond}");
            let total: i64 = {
                let mut stmt = self.conn.prepare_cached(&count_sql)?;
                stmt.query_row(params_from_iter(where_values.iter()), |row| row.get(0))?
            };
            // 内层子查询先按 ORDER BY c.last_time DESC, c.id DESC 做 LIMIT/OFFSET 取当前页 id，
            // 外层只对这几行 JOIN sources 并执行 message_count 子查询。
            let page_sql = format!(
                "SELECT c.id, c.source_id, s.label, s.kind, c.account, c.chat_wxid,
                        c.display_name, c.chat_type, c.last_time,
                        (SELECT count(*) FROM messages m WHERE m.conversation_id = c.id)
                 FROM (
                     SELECT c.id
                     FROM conversations c
                     WHERE {base_cond}
                     ORDER BY c.last_time DESC, c.id DESC
                     LIMIT ? OFFSET ?
                 ) p
                 JOIN conversations c ON c.id = p.id
                 JOIN sources s ON s.id = c.source_id
                 ORDER BY c.last_time DESC, c.id DESC"
            );
            where_values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
            where_values.push(Value::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
            let page: Vec<ConversationView> = {
                let mut stmt = self.conn.prepare_cached(&page_sql)?;
                let rows = stmt.query_map(params_from_iter(where_values.iter()), |row| {
                    let count: i64 = row.get(9)?;
                    map_conversation_view(row, count)
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            Ok((page, usize::try_from(total).unwrap_or(0)))
        }
    }

    /// 判断会话是否属于「有消息的会话」（与 list_conversations 基础条件一致，供 timeline 存在性校验）。
    pub fn has_conversation(&self, id: i64) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM conversations c
             JOIN sources s ON s.id = c.source_id
             WHERE c.id = ?1
               AND EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id)
             LIMIT 1",
        )?;
        Ok(stmt
            .query_row(params![id], |row| row.get::<_, i64>(0))
            .optional()?
            .is_some())
    }

    fn fill_conversation_counts(&self, page: &mut [ConversationView]) -> Result<()> {
        if page.is_empty() {
            return Ok(());
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT count(*) FROM messages WHERE conversation_id = ?1")?;
        for conv in page.iter_mut() {
            conv.message_count = stmt.query_row(params![conv.id], |row| row.get(0))?;
        }
        Ok(())
    }

    pub fn distinct_kinds(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT kind FROM messages ORDER BY kind")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn stats(&self) -> Result<CatalogStats> {
        let sources = self
            .conn
            .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))?;
        let conversations = self.conn.query_row(
            "SELECT count(*) FROM conversations c WHERE EXISTS (
                     SELECT 1 FROM messages m WHERE m.conversation_id = c.id)",
            [],
            |r| r.get(0),
        )?;
        let messages = self
            .conn
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))?;
        let (attachments, attachment_bytes) = self.conn.query_row(
            "SELECT count(*), COALESCE(sum(size), 0) FROM attachments WHERE stored_path <> ''",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (orphan_attachments, orphan_attachment_bytes) = self.conn.query_row(
            "SELECT count(*), COALESCE(sum(a.size), 0) FROM attachments a
             WHERE NOT EXISTS (SELECT 1 FROM messages m WHERE m.attachment_id = a.id)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(CatalogStats {
            sources,
            conversations,
            messages,
            attachments,
            attachment_bytes,
            orphan_attachments,
            orphan_attachment_bytes,
        })
    }

    fn query_unreferenced_attachments(&self) -> Result<Vec<AttachmentGcItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT a.id, a.sha256, COALESCE(a.size, 0), a.original_name, a.stored_path
             FROM attachments a
             WHERE NOT EXISTS (SELECT 1 FROM messages m WHERE m.attachment_id = a.id)
             ORDER BY a.id",
        )?;
        let rows = stmt.query_map([], |row| {
            let size: i64 = row.get(2)?;
            Ok(AttachmentGcItem {
                id: row.get(0)?,
                sha256: row.get(1)?,
                size: size.max(0) as u64,
                original_name: row.get(3)?,
                stored_path: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 只列出零消息引用的附件，不写库、不删文件（可在只读 Catalog 连接上调用）。
    pub fn preview_unreferenced_attachments(&self) -> Result<AttachmentGcReport> {
        let items = self.query_unreferenced_attachments()?;
        let total_bytes = items.iter().map(|i| i.size).sum();
        Ok(AttachmentGcReport {
            applied: false,
            candidates: items.len(),
            total_bytes,
            items,
            ..Default::default()
        })
    }

    /// 执行零引用附件回收。DB 行在事务里再次核对零引用后才删除；磁盘文件只在确认位于本库
    /// `attachments/` 直下、非链接且文件名以对应 SHA-256 开头时才删除。
    pub fn gc_unreferenced_attachments(&self, apply: bool) -> Result<AttachmentGcReport> {
        if !apply {
            return self.preview_unreferenced_attachments();
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<Vec<AttachmentGcItem>> {
            let candidates = self.query_unreferenced_attachments()?;
            let mut deleted = Vec::with_capacity(candidates.len());
            let mut stmt = self.conn.prepare(
                "DELETE FROM attachments WHERE id=?1
                 AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.attachment_id=?1)",
            )?;
            for item in candidates {
                if stmt.execute(params![item.id])? == 1 {
                    deleted.push(item);
                }
            }
            Ok(deleted)
        })();
        let deleted = match result {
            Ok(items) => {
                self.conn.execute_batch("COMMIT")?;
                items
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        };

        let removed_rows = deleted.len();
        let total_bytes = deleted.iter().map(|i| i.size).sum();
        let attachments_dir = self.data_dir.join("attachments");
        let canon_dir = fs::canonicalize(&attachments_dir).ok();
        let mut report = AttachmentGcReport {
            applied: true,
            candidates: removed_rows,
            total_bytes,
            removed_rows,
            ..Default::default()
        };

        for item in &deleted {
            let rel = &item.stored_path;
            let file_path = self.attachment_file(rel);
            if fs::symlink_metadata(&file_path).is_err() {
                // 数据库里的孤儿行已清掉，磁盘本来就没有文件不算错误。
                continue;
            }
            let safe_name = Path::new(rel)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(&item.sha256))
                .unwrap_or(false);
            let canonical_ok = match (canon_dir.as_ref(), fs::canonicalize(&file_path)) {
                (Some(dir_c), Ok(file_c)) => file_c.parent() == Some(dir_c.as_path()),
                _ => false,
            };
            let plain_file = fs::symlink_metadata(&file_path)
                .map(|m| m.is_file() && !m.file_type().is_symlink())
                .unwrap_or(false);
            if rel.starts_with("attachments/") && safe_name && canonical_ok && plain_file {
                match fs::remove_file(&file_path) {
                    Ok(()) => report.removed_files += 1,
                    Err(e) => report
                        .warnings
                        .push(format!("删除无主附件文件失败 {}: {e}", file_path.display())),
                }
            } else {
                report.warnings.push(format!(
                    "无主附件记录 #{} 已移出数据库，但磁盘路径不在本库 attachments/ 标准位置（或非预期文件名），已保留文件未删：{}",
                    item.id, item.stored_path
                ));
            }
        }
        Ok(report)
    }

    /// 最早/最晚一条消息的时间，用于判断跨年档案实际覆盖了哪段区间。
    pub fn message_time_range(&self) -> Result<MessageTimeRange> {
        let (first, last): (Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT MIN(create_time), MAX(create_time) FROM messages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let text = |value: Option<i64>| {
            value
                .filter(|t| *t > 0)
                .map(format_unix_ts)
                .unwrap_or_default()
        };
        Ok(MessageTimeRange {
            first_message_time: first,
            first_message_time_text: text(first),
            last_message_time: last,
            last_message_time_text: text(last),
        })
    }

    /// 各消息类型的条数，按条数从多到少排列；条数相同按类型名排序。
    pub fn message_kind_counts(&self) -> Result<Vec<MessageKindCount>> {
        let mut stmt = self.conn.prepare(
            "SELECT kind, count(*) AS messages
             FROM messages
             GROUP BY kind
             ORDER BY messages DESC, lower(kind) ASC, kind ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(MessageKindCount {
                kind: row.get(0)?,
                messages: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn query_messages(&self, query: &MessageQuery) -> Result<Vec<MessageView>> {
        let mut sql = String::from(
            "SELECT m.id, m.conversation_id, m.source_id, s.label, s.kind,
                    c.display_name, c.chat_wxid, m.shard, m.local_id, m.sort_seq,
                    m.create_time, m.local_type, m.kind, m.is_self, m.sender_wxid,
                    m.sender_display, m.text, m.quote_text, m.detail_json, m.media_status,
                    a.sha256, a.size, a.mime, a.ext, a.original_name, a.stored_path, a.source_path
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             JOIN sources s ON s.id = m.source_id
             LEFT JOIN attachments a ON a.id = m.attachment_id
             WHERE 1 = 1",
        );
        let mut values: Vec<Value> = Vec::new();
        if let Some(cid) = query.conversation_id {
            sql.push_str(" AND m.conversation_id = ?");
            values.push(Value::Integer(cid));
        }
        if let Some(sid) = query.source_id {
            sql.push_str(" AND m.source_id = ?");
            values.push(Value::Integer(sid));
        }
        if let Some(after) = query.after_time {
            sql.push_str(" AND m.create_time >= ?");
            values.push(Value::Integer(after));
        }
        if let Some(before) = query.before_time {
            sql.push_str(" AND m.create_time <= ?");
            values.push(Value::Integer(before));
        }
        if !query.kinds.is_empty() {
            sql.push_str(" AND lower(m.kind) IN (");
            for (i, kind) in query.kinds.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
                values.push(Value::Text(kind.to_lowercase()));
            }
            sql.push(')');
        }
        let needle = query.search.trim().to_lowercase();
        if !needle.is_empty() {
            // 数学等价：SQLite 内置 lower() 只把 ASCII A-Z 逐字节替换为 a-z，既不改变字符串长度，
            // 也不改动任何非 ASCII 字节或数字标点。当 needle 不含任何 ASCII 字母（A-Z/a-z）时，
            // 匹配子串不可能覆盖任何被 lower 改写的字节（否则 needle 会含有 a-z 字母），因此
            // instr(lower(col), needle) 与 instr(col, needle) 的命中位置和结果严格等价，
            // 同时消掉 SQLite 对扫描行 4 列逐行 lower 的内存分配。含 ASCII 字母仍走原分支。
            if needle.bytes().any(|b| b.is_ascii_alphabetic()) {
                sql.push_str(
                    " AND (instr(lower(m.text), ?) > 0
                        OR instr(lower(m.quote_text), ?) > 0
                        OR instr(lower(m.sender_display), ?) > 0
                        OR instr(lower(c.display_name), ?) > 0)",
                );
            } else {
                sql.push_str(
                    " AND (instr(m.text, ?) > 0
                        OR instr(m.quote_text, ?) > 0
                        OR instr(m.sender_display, ?) > 0
                        OR instr(c.display_name, ?) > 0)",
                );
            }
            for _ in 0..4 {
                values.push(Value::Text(needle.clone()));
            }
        }
        sql.push_str(match query.order {
            MessageOrder::Desc => {
                " ORDER BY m.create_time DESC, m.sort_seq DESC, m.id DESC LIMIT ? OFFSET ?"
            }
            MessageOrder::Asc => {
                " ORDER BY m.create_time ASC, m.sort_seq ASC, m.id ASC LIMIT ? OFFSET ?"
            }
        });
        values.push(Value::Integer(query.effective_limit() as i64));
        values.push(Value::Integer(query.offset as i64));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), map_message_view)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 站点导出专用 keyset 游标查询：固定按 (create_time, sort_seq, id) 升序返回 conversation_id 下
    /// 严格位于 cursor 之后的消息；不带额外过滤条件（与 site.rs 原先只传 conversation_id + Asc 一致）。
    pub(crate) fn query_conversation_after(
        &self,
        conversation_id: i64,
        cursor: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageView>> {
        const FIRST_PAGE_SQL: &str = "SELECT m.id, m.conversation_id, m.source_id, s.label, s.kind,
                    c.display_name, c.chat_wxid, m.shard, m.local_id, m.sort_seq,
                    m.create_time, m.local_type, m.kind, m.is_self, m.sender_wxid,
                    m.sender_display, m.text, m.quote_text, m.detail_json, m.media_status,
                    a.sha256, a.size, a.mime, a.ext, a.original_name, a.stored_path, a.source_path
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             JOIN sources s ON s.id = m.source_id
             LEFT JOIN attachments a ON a.id = m.attachment_id
             WHERE m.conversation_id = ?1
             ORDER BY m.create_time ASC, m.sort_seq ASC, m.id ASC LIMIT ?2";
        const NEXT_PAGE_SQL: &str = "SELECT m.id, m.conversation_id, m.source_id, s.label, s.kind,
                    c.display_name, c.chat_wxid, m.shard, m.local_id, m.sort_seq,
                    m.create_time, m.local_type, m.kind, m.is_self, m.sender_wxid,
                    m.sender_display, m.text, m.quote_text, m.detail_json, m.media_status,
                    a.sha256, a.size, a.mime, a.ext, a.original_name, a.stored_path, a.source_path
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             JOIN sources s ON s.id = m.source_id
             LEFT JOIN attachments a ON a.id = m.attachment_id
             WHERE m.conversation_id = ?1
               AND (m.create_time > ?2
                    OR (m.create_time = ?2 AND m.sort_seq > ?3)
                    OR (m.create_time = ?2 AND m.sort_seq = ?3 AND m.id > ?4))
             ORDER BY m.create_time ASC, m.sort_seq ASC, m.id ASC LIMIT ?5";

        let limit_i64 = i64::try_from(limit.min(MessageQuery::MAX_LIMIT)).unwrap_or(i64::MAX);
        match cursor {
            Some((create_time, sort_seq, id)) => {
                let mut stmt = self.conn.prepare_cached(NEXT_PAGE_SQL)?;
                let rows = stmt.query_map(
                    params![conversation_id, create_time, sort_seq, id, limit_i64],
                    map_message_view,
                )?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            }
            None => {
                let mut stmt = self.conn.prepare_cached(FIRST_PAGE_SQL)?;
                let rows = stmt.query_map(params![conversation_id, limit_i64], map_message_view)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_run(
        &self,
        rule_name: &str,
        source_id: Option<i64>,
        action: &str,
        status: &str,
        started_at: &str,
        report: &ImportReport,
        error: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO runs(rule_name, source_id, action, status, started_at, finished_at,
                              conversations, messages, attachments, error)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                rule_name,
                source_id,
                action,
                status,
                started_at,
                now_text(),
                report.conversations as i64,
                report.messages as i64,
                report.attachments as i64,
                error
            ],
        )?;
        Ok(())
    }
}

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
            parse_time_spec(s).ok()
        }
        _ => None,
    }
}

fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// 从已存在的 catalog 里取某条消息的附件绝对路径，供 GUI 打开/定位。
pub fn attachment_abs_path(catalog: &Catalog, stored_path: &str) -> PathBuf {
    catalog.attachment_file(stored_path)
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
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

/// 打开已存在的档案库连接，不建目录、不建表、不切 WAL。
///
/// 没有未合并的 `-wal` 时用 immutable 只读 URI，避免 SQLite 在只读打开时补建
/// `-shm/-wal`；正在写入的 Catalog 已有 `-wal`，此时普通只读连接会读取其中的
/// 已提交帧。`query_only` 是第二道保险：即使调用方拿到 `&mut Catalog` 也写不进去。
fn open_read_only_connection(path: &Path) -> Result<Connection> {
    let wal_path = {
        let mut raw = path.as_os_str().to_os_string();
        raw.push("-wal");
        PathBuf::from(raw)
    };
    let (target, flags) = if wal_path.is_file() {
        (path.to_path_buf(), OpenFlags::SQLITE_OPEN_READ_ONLY)
    } else {
        (
            PathBuf::from(sqlite_immutable_uri(path)),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
    };
    let conn = Connection::open_with_flags(target, flags)?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

fn read_schema_version(conn: &Connection) -> Result<String> {
    // 直接查 sqlite_master，不用会吞掉错误的 table_exists：损坏文件要保留原始
    // “not a database / malformed”错误，不能被误报成“缺少 meta 表”。
    let has_meta: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
        [],
        |row| row.get(0),
    )?;
    if has_meta == 0 {
        return Err(other("不是 WxLink 解析档案库：缺少 meta.schema_version"));
    }
    let schema_version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                other("不是 WxLink 解析档案库：缺少 meta.schema_version")
            }
            other => other.into(),
        })?;
    if schema_version != "1" {
        return Err(other(format!(
            "不支持的档案库 schema_version={schema_version}（当前支持 1）"
        )));
    }
    Ok(schema_version)
}

/// 以只读连接检查 Catalog 的结构、SQLite 快速完整性、计数和附件落盘情况。
///
/// 诊断结果只保留数量；不查询消息正文、显示名或附件原名，避免报告变成数据导出。
pub fn diagnose(path: &Path) -> Result<CatalogDiagnosis> {
    if !path.is_file() {
        return Err(other(format!(
            "档案库不存在或不是普通文件: {}",
            path.display()
        )));
    }
    let path = std::path::absolute(path).map_err(|e| other(format!("无法解析档案库路径: {e}")))?;
    // 不能用 Catalog::open：它会建目录、建表并设置 WAL，诊断必须零写入。
    let conn = open_read_only_connection(&path)?;
    let quick_check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    let schema_version = read_schema_version(&conn)?;
    let sources = conn.query_row("SELECT count(*) FROM sources", [], |row| row.get(0))?;
    let conversations = conn.query_row(
        "SELECT count(*) FROM conversations c WHERE EXISTS (
                 SELECT 1 FROM messages m WHERE m.conversation_id = c.id)",
        [],
        |row| row.get(0),
    )?;
    let messages = conn.query_row("SELECT count(*) FROM messages", [], |row| row.get(0))?;
    let (attachments, attachment_bytes) = conn.query_row(
        "SELECT count(*), COALESCE(sum(size), 0) FROM attachments WHERE stored_path <> ''",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let data_dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut missing_attachments = 0usize;
    let mut mismatched_attachments = 0usize;
    let mut stmt =
        conn.prepare("SELECT stored_path, size FROM attachments WHERE stored_path <> ''")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (stored_path, size) = row?;
        match fs::metadata(data_dir.join(stored_path)) {
            Ok(meta) if meta.is_file() && size >= 0 && meta.len() == size as u64 => {}
            Ok(meta) if meta.is_file() => mismatched_attachments += 1,
            _ => missing_attachments += 1,
        }
    }
    Ok(CatalogDiagnosis {
        schema_version,
        quick_check,
        sources,
        conversations,
        messages,
        attachments,
        attachment_bytes,
        missing_attachments,
        mismatched_attachments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wxlink-catalog-test-{tag}-{}-{n}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rule_effective_after_uses_closer_bound() {
        let mut rule = Rule {
            days: Some(30),
            after_time: Some(1000),
            ..Default::default()
        };
        assert_eq!(rule.effective_after(1000 + 30 * 86_400), Some(1000));
        rule.after_time = Some(1000 + 10 * 86_400);
        assert_eq!(
            rule.effective_after(1000 + 30 * 86_400),
            Some(1000 + 10 * 86_400)
        );
        rule.days = None;
        assert_eq!(rule.effective_after(999_999), Some(1000 + 10 * 86_400));
    }

    #[test]
    fn rules_roundtrip_in_catalog() {
        let tmp = TempDir::new("rules");
        let mut cat = Catalog::open(&tmp.0.join("catalog.sqlite")).unwrap();
        let mut rule = Rule {
            name: "最近文本".into(),
            chats: Some(vec!["wxid_a".into()]),
            days: Some(7),
            kinds: vec!["text".into()],
            attachments: AttachmentMode::Locate,
            auto_run: true,
            ..Default::default()
        };
        let id = cat.save_rule(&mut rule).unwrap();
        assert_eq!(rule.id, Some(id));
        let rules = cat.list_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "最近文本");
        assert_eq!(rules[0].chats, Some(vec!["wxid_a".into()]));
        assert_eq!(rules[0].attachments, AttachmentMode::Locate);
        assert!(rules[0].auto_run);
        assert!(cat.delete_rule(id).unwrap());
        assert!(cat.list_rules().unwrap().is_empty());
    }

    #[test]
    fn orphan_attachment_gc_previews_then_protects_shared_and_nonstandard_paths() {
        let tmp = TempDir::new("orphan-gc");
        let db_path = tmp.0.join("catalog.sqlite");
        let blob = tmp.0.join("sample.bin");
        fs::write(&blob, b"0123456789").unwrap();
        let mut cat = Catalog::open(&db_path).unwrap();

        let (att, created1) = cat
            .store_attachment_tracked(&blob, "sample.bin", "application/octet-stream")
            .unwrap();
        assert!(created1);
        let (att_again, created2) = cat
            .store_attachment_tracked(&blob, "sample.bin", "application/octet-stream")
            .unwrap();
        assert!(!created2 && att_again.id == att.id);

        cat.conn
            .execute(
                "INSERT INTO sources(kind, label, path, imported_at) VALUES ('t','t','t','now')",
                [],
            )
            .unwrap();
        let source_id = cat.conn.last_insert_rowid();
        cat.conn
            .execute(
                "INSERT INTO conversations(source_id, chat_wxid, display_name) VALUES (?1,'c','c')",
                params![source_id],
            )
            .unwrap();
        let conv_id = cat.conn.last_insert_rowid();
        for key in ["m1", "m2"] {
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, create_time, kind, attachment_id)
                     VALUES (?1,?2,?3,1700000000,'file',?4)",
                    params![source_id, conv_id, key, att.id],
                )
                .unwrap();
        }
        let stored_file = cat.attachment_file(&format!("attachments/{}.bin", att.sha256));
        assert!(stored_file.is_file());
        assert_eq!(cat.stats().unwrap().orphan_attachments, 0);

        // 删一条引用后另一消息还在用，绝不能被当成无主附件删掉。
        cat.conn
            .execute("DELETE FROM messages WHERE origin_key='m1'", [])
            .unwrap();
        assert_eq!(
            cat.gc_unreferenced_attachments(false).unwrap().candidates,
            0
        );
        assert_eq!(
            cat.gc_unreferenced_attachments(true).unwrap().removed_rows,
            0
        );
        assert!(stored_file.is_file());

        // 删掉最后一条引用后：预览只读，文件和 DB 行都还在。
        cat.conn
            .execute("DELETE FROM messages WHERE origin_key='m2'", [])
            .unwrap();
        let preview = cat.gc_unreferenced_attachments(false).unwrap();
        assert_eq!(preview.candidates, 1);
        assert_eq!(preview.total_bytes, 10);
        assert!(stored_file.is_file());

        // 只读连接也能做预览。
        let ro = Catalog::open_read_only(&db_path).unwrap();
        assert_eq!(ro.preview_unreferenced_attachments().unwrap().candidates, 1);
        drop(ro);

        let applied = cat.gc_unreferenced_attachments(true).unwrap();
        assert_eq!((applied.removed_rows, applied.removed_files), (1, 1));
        assert!(!stored_file.exists());

        // 非标准路径（不在 attachments/ 下）的孤儿记录只移出 DB，磁盘文件原样保留并给警告。
        let outside = tmp.0.join("do-not-delete-me.bin");
        fs::write(&outside, b"keep").unwrap();
        cat.conn
            .execute(
                "INSERT INTO attachments(sha256, size, stored_path, created_at) VALUES (?1, 4, 'do-not-delete-me.bin', 'now')",
                params!["f".repeat(64)],
            )
            .unwrap();
        let guarded = cat.gc_unreferenced_attachments(true).unwrap();
        assert_eq!(guarded.removed_rows, 1);
        assert_eq!(guarded.removed_files, 0);
        assert!(!guarded.warnings.is_empty());
        assert!(outside.is_file());
        let _ = fs::remove_dir_all(&tmp.0);
    }

    #[test]
    fn diagnose_is_read_only_and_omits_message_content() {
        let tmp = TempDir::new("diagnose");
        let path = tmp.0.join("catalog.sqlite");
        {
            let cat = Catalog::open(&path).unwrap();
            cat.conn
                .execute(
                    "INSERT INTO sources(kind, label, path, imported_at) VALUES ('json','demo','demo.json','now')",
                    [],
                )
                .unwrap();
            let source_id = cat.conn.last_insert_rowid();
            cat.conn
                .execute(
                    "INSERT INTO conversations(source_id, chat_wxid, display_name) VALUES (?1,'wxid_demo','小满')",
                    params![source_id],
                )
                .unwrap();
            let conversation_id = cat.conn.last_insert_rowid();
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, create_time, kind, text)
                     VALUES (?1,?2,'origin-1',1700000000,'text','synthetic-message-body-marker')",
                    params![source_id, conversation_id],
                )
                .unwrap();
            cat.conn
                .execute(
                    "INSERT INTO attachments(sha256, size, stored_path, created_at)
                     VALUES ('demo-sha',5,'attachments/demo.bin','now')",
                    [],
                )
                .unwrap();
        }
        let before: std::collections::BTreeSet<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let diagnosis = diagnose(&path).unwrap();
        assert_eq!(diagnosis.schema_version, "1");
        assert_eq!(diagnosis.quick_check, "ok");
        assert_eq!(
            (
                diagnosis.sources,
                diagnosis.conversations,
                diagnosis.messages
            ),
            (1, 1, 1)
        );
        assert_eq!((diagnosis.attachments, diagnosis.attachment_bytes), (1, 5));
        assert_eq!(diagnosis.missing_attachments, 1);
        assert_eq!(diagnosis.mismatched_attachments, 0);
        let json = serde_json::to_string(&diagnosis).unwrap();
        assert!(!json.contains("synthetic-message-body-marker"), "{json}");
        assert!(!json.contains("小满"), "{json}");
        let after: std::collections::BTreeSet<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(before, after, "诊断不应创建或删除文件");

        fs::create_dir_all(tmp.0.join("attachments")).unwrap();
        fs::write(tmp.0.join("attachments/demo.bin"), b"12345").unwrap();
        assert_eq!(diagnose(&path).unwrap().missing_attachments, 0);
        fs::write(tmp.0.join("attachments/demo.bin"), b"1234").unwrap();
        let diagnosis = diagnose(&path).unwrap();
        assert_eq!(diagnosis.mismatched_attachments, 1);
    }

    fn insert_read_fixture(cat: &Catalog) {
        cat.conn
            .execute(
                "INSERT INTO sources(kind, label, path, imported_at) VALUES ('json','演示来源','demo.json','now')",
                [],
            )
            .unwrap();
        let source_id = cat.conn.last_insert_rowid();
        cat.conn
            .execute(
                "INSERT INTO conversations(source_id, chat_wxid, display_name, last_time)
                 VALUES (?1,'wxid_demo','演示会话',200)",
                params![source_id],
            )
            .unwrap();
        let conversation_id = cat.conn.last_insert_rowid();
        for (key, time, kind, text) in [
            ("old", 100_i64, "text", "最早的消息"),
            ("new", 200_i64, "image", "最新的消息"),
            ("same-time", 200_i64, "text", "同一秒的另一条"),
        ] {
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, create_time, kind, text)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![source_id, conversation_id, key, time, kind, text],
                )
                .unwrap();
        }
    }

    #[test]
    fn read_only_open_queries_without_creating_or_changing_files() {
        let tmp = TempDir::new("readonly-open");
        let path = tmp.0.join("catalog.sqlite");
        {
            let cat = Catalog::open(&path).unwrap();
            insert_read_fixture(&cat);
        }
        let names = |dir: &Path| {
            let mut names: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before_names = names(&tmp.0);
        let before_bytes = fs::read(&path).unwrap();

        let cat = Catalog::open_read_only(&path).unwrap();
        let stats = cat.stats().unwrap();
        assert_eq!(
            (
                stats.sources,
                stats.conversations,
                stats.messages,
                stats.attachments
            ),
            (1, 1, 3, 0)
        );
        let range = cat.message_time_range().unwrap();
        assert_eq!(range.first_message_time, Some(100));
        assert_eq!(range.last_message_time, Some(200));
        assert!(!range.first_message_time_text.is_empty());
        assert!(!range.last_message_time_text.is_empty());
        let kinds = cat.message_kind_counts().unwrap();
        assert_eq!(
            kinds
                .iter()
                .map(|k| (k.kind.as_str(), k.messages))
                .collect::<Vec<_>>(),
            vec![("text", 2), ("image", 1)]
        );

        let asc = cat
            .query_messages(&MessageQuery {
                order: MessageOrder::Asc,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            asc.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec!["最早的消息", "最新的消息", "同一秒的另一条"]
        );
        let desc = cat.query_messages(&MessageQuery::default()).unwrap();
        assert_eq!(
            desc.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec!["同一秒的另一条", "最新的消息", "最早的消息"]
        );
        assert!(
            cat.conn
                .execute(
                    "INSERT INTO meta(key, value) VALUES ('write-probe', 'x')",
                    []
                )
                .is_err(),
            "只读连接必须拒绝写入"
        );
        drop(cat);

        assert_eq!(before_names, names(&tmp.0), "只读查询不能创建/删除伴生文件");
        assert_eq!(before_bytes, fs::read(&path).unwrap(), "档案库字节不能变化");

        let missing = tmp.0.join("missing").join("catalog.sqlite");
        assert!(Catalog::open_read_only(&missing).is_err());
        assert!(
            !missing.parent().unwrap().exists(),
            "路径写错时不能顺手创建目录或空库"
        );
    }

    #[test]
    fn read_only_open_sees_committed_wal_messages_while_writer_stays_open() {
        let tmp = TempDir::new("readonly-wal");
        let path = tmp.0.join("catalog.sqlite");
        let mut wal_path = path.as_os_str().to_os_string();
        wal_path.push("-wal");
        let wal_path = PathBuf::from(wal_path);
        {
            let writer = Catalog::open(&path).unwrap();
            insert_read_fixture(&writer);
            assert!(wal_path.is_file(), "夹具应让已提交消息留在 WAL");
            assert!(fs::metadata(&wal_path).unwrap().len() > 0);

            let reader = Catalog::open_read_only(&path).unwrap();
            let visible = reader
                .query_messages(&MessageQuery {
                    search: "最新".into(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].text, "最新的消息");

            // 写入方继续提交，同一只读连接也要读到新帧，而不是打开时的旧快照。
            writer
                .conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, create_time, kind, text)
                     SELECT source_id, id, 'later', 300, 'text', 'WAL 新提交' FROM conversations LIMIT 1",
                    [],
                )
                .unwrap();
            let later = reader
                .query_messages(&MessageQuery {
                    search: "WAL 新提交".into(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(later.len(), 1, "只读连接应看到已提交的 WAL 增量");
        }
        assert!(!tmp.0.join("missing").exists());
    }

    #[test]
    fn read_only_open_rejects_non_catalog_sqlite() {
        let tmp = TempDir::new("readonly-bogus");
        let path = tmp.0.join("other.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute("CREATE TABLE notes(value TEXT)", []).unwrap();
        }
        let err = Catalog::open_read_only(&path).err().unwrap().to_string();
        assert!(err.contains("不是 WxLink"), "{err}");
    }

    fn sample_new_message(
        origin_key: &str,
        local_id: &str,
        sort_seq: i64,
        create_time: i64,
        text: &str,
    ) -> NewMessage {
        NewMessage {
            origin_key: origin_key.into(),
            shard: "message_0.db".into(),
            local_id: local_id.into(),
            sort_seq,
            create_time,
            local_type: 1,
            kind: "text".into(),
            is_self: false,
            sender_wxid: "wxid_sender".into(),
            sender_display: "发送者".into(),
            text: text.into(),
            quote_text: String::new(),
            detail_json: "{}".into(),
            media_status: String::new(),
            attachment_id: None,
        }
    }

    #[test]
    fn upsert_message_tracked_second_pass_is_all_unchanged() {
        let tmp = TempDir::new("upsert-second-pass");
        let cat = Catalog::open_in_memory(&tmp.0).unwrap();
        let source_id = cat
            .upsert_source("json", "测试源", "acct", "batch.json", "fp")
            .unwrap();
        let conv_id = cat
            .upsert_conversation(
                source_id,
                "acct",
                "wxid_batch",
                "批入库会话",
                "direct",
                1_700_000_000,
            )
            .unwrap();

        let mut messages: Vec<NewMessage> = (0..150_i64)
            .map(|i| {
                sample_new_message(
                    &format!("origin-{i}"),
                    &format!("{}", i + 1),
                    i * 10,
                    1_700_000_000 + (i % 5),
                    &format!("第 {i} 条正文"),
                )
            })
            .collect();

        let mut matched = std::collections::HashSet::new();
        let (mut inserted, mut updated, mut unchanged) = (0usize, 0usize, 0usize);
        for msg in &messages {
            match cat
                .upsert_message_tracked(source_id, conv_id, msg, &mut matched)
                .unwrap()
            {
                UpsertKind::Inserted => inserted += 1,
                UpsertKind::Updated => updated += 1,
                UpsertKind::Unchanged => unchanged += 1,
            }
        }
        assert_eq!((inserted, updated, unchanged), (150, 0, 0));
        assert_eq!(matched.len(), 150);

        // 同一批连续第二次入库：全部走缓存语句命中 unchanged，无 UPDATE/INSERT。
        let mut matched2 = std::collections::HashSet::new();
        let (mut inserted2, mut updated2, mut unchanged2) = (0usize, 0usize, 0usize);
        for msg in &messages {
            match cat
                .upsert_message_tracked(source_id, conv_id, msg, &mut matched2)
                .unwrap()
            {
                UpsertKind::Inserted => inserted2 += 1,
                UpsertKind::Updated => updated2 += 1,
                UpsertKind::Unchanged => unchanged2 += 1,
            }
        }
        assert_eq!((inserted2, updated2, unchanged2), (0, 0, 150));
        assert_eq!(matched2.len(), 150);

        // 修改 2 条后再跑一遍，确认缓存的 UPDATE 语句正常生效且只改这 2 行。
        messages[3].text = "修改后的正文A".into();
        messages[97].text = "修改后的正文B".into();
        let mut matched3 = std::collections::HashSet::new();
        let (mut ins3, mut upd3, mut unc3) = (0usize, 0usize, 0usize);
        for msg in &messages {
            match cat
                .upsert_message_tracked(source_id, conv_id, msg, &mut matched3)
                .unwrap()
            {
                UpsertKind::Inserted => ins3 += 1,
                UpsertKind::Updated => upd3 += 1,
                UpsertKind::Unchanged => unc3 += 1,
            }
        }
        assert_eq!((ins3, upd3, unc3), (0, 2, 148));
        let total_rows: i64 = cat
            .conn
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_rows, 150);
        let hit = cat
            .query_messages(&MessageQuery {
                search: "修改后的正文".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hit.len(), 2);
    }

    #[test]
    fn upsert_message_tracked_fallback_matches_reference_and_limit_50() {
        // 场景：同 (create_time, local_id) 多行且首行在 matched_ids，新游标 fallback 与旧参考选同一行。
        for skip_count in [1usize, 2] {
            let tmp = TempDir::new(&format!("fallback-skip-{skip_count}"));
            let cat = Catalog::open_in_memory(&tmp.0).unwrap();
            let source_id = cat
                .upsert_source("json", "s", "acct", "s.json", "fp")
                .unwrap();
            let conv_id = cat
                .upsert_conversation(source_id, "acct", "wxid_fb", "fb", "direct", 1_700_000_100)
                .unwrap();
            cat.insert_message(
                source_id,
                conv_id,
                &sample_new_message("old-a", "42", 10, 1_700_000_100, "共享正文"),
            )
            .unwrap();
            let mut second = sample_new_message("old-b", "42", 20, 1_700_000_100, "共享正文");
            second.sender_wxid = "u2".into();
            cat.insert_message(source_id, conv_id, &second).unwrap();
            let mut third = sample_new_message("old-c", "42", 30, 1_700_000_100, "共享正文");
            third.shard = "message_1.db".into();
            cat.insert_message(source_id, conv_id, &third).unwrap();

            let ids: Vec<i64> = {
                let mut stmt = cat
                    .conn
                    .prepare("SELECT id FROM messages ORDER BY id")
                    .unwrap();
                let rows = stmt.query_map([], |r| r.get(0)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            };
            assert_eq!(ids.len(), 3);

            let mut incoming =
                sample_new_message("brand-new-key", "42", 99, 1_700_000_100, "共享正文");
            incoming.shard = "message_0.db".into();

            // 旧参考逻辑（原实现逐字条件）在同库快照上选出期望行 id。
            let mut expected_matched = std::collections::HashSet::new();
            for id in ids.iter().take(skip_count) {
                expected_matched.insert(*id);
            }
            let mut stmt = cat
                .conn
                .prepare("SELECT id, shard, sort_seq, text, sender_wxid FROM messages WHERE source_id=?1 AND conversation_id=?2 AND create_time=?3 AND local_id=?4 LIMIT 50")
                .unwrap();
            let candidates: Vec<(i64, String, i64, String, String)> = stmt
                .query_map(
                    params![source_id, conv_id, incoming.create_time, incoming.local_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            drop(stmt);
            let expected_row = candidates
                .iter()
                .find(|(id, shard, sort_seq, text, ..)| {
                    if expected_matched.contains(id) {
                        return false;
                    }
                    (shard == &incoming.shard && *sort_seq == incoming.sort_seq)
                        || text == &incoming.text
                })
                .map(|r| r.0);
            assert_eq!(expected_row, Some(ids[skip_count]));

            let mut matched_ids = expected_matched.clone();
            let kind = cat
                .upsert_message_tracked(source_id, conv_id, &incoming, &mut matched_ids)
                .unwrap();
            assert_eq!(kind, UpsertKind::Updated);
            for (i, id) in ids.iter().enumerate() {
                assert_eq!(matched_ids.contains(id), i <= skip_count, "row index {i}");
                let origin: String = cat
                    .conn
                    .query_row(
                        "SELECT origin_key FROM messages WHERE id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .unwrap();
                if i == skip_count {
                    assert_eq!(origin, "brand-new-key");
                } else {
                    assert_eq!(origin, format!("old-{}", ["a", "b", "c"][i]));
                }
            }
        }

        // 空 local_id 时旧回退要求 text + sender_wxid 同时相等，且跳过 matched_ids 中的首行。
        {
            let tmp = TempDir::new("fallback-empty-lid");
            let cat = Catalog::open_in_memory(&tmp.0).unwrap();
            let source_id = cat
                .upsert_source("json", "s", "acct", "e.json", "fp")
                .unwrap();
            let conv_id = cat
                .upsert_conversation(source_id, "acct", "wxid_e", "e", "direct", 500)
                .unwrap();
            cat.insert_message(
                source_id,
                conv_id,
                &sample_new_message("e1", "", 0, 500, "相同文本"),
            )
            .unwrap();
            cat.insert_message(
                source_id,
                conv_id,
                &sample_new_message("e2", "", 0, 500, "相同文本"),
            )
            .unwrap();
            let ids: Vec<i64> = (1..=2)
                .map(|i| {
                    cat.conn
                        .query_row(
                            "SELECT id FROM messages ORDER BY id LIMIT 1 OFFSET ?1",
                            params![i - 1],
                            |r| r.get(0),
                        )
                        .unwrap()
                })
                .collect();
            let mut msg = sample_new_message("e-new", "", 0, 500, "相同文本");
            msg.sender_wxid = "wxid_sender".into();
            let mut matched = std::collections::HashSet::from([ids[0]]);
            assert_eq!(
                cat.upsert_message_tracked(source_id, conv_id, &msg, &mut matched)
                    .unwrap(),
                UpsertKind::Updated
            );
            assert!(matched.contains(&ids[1]));
            let first_key: String = cat
                .conn
                .query_row(
                    "SELECT origin_key FROM messages WHERE id=?1",
                    params![ids[0]],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(first_key, "e1", "matched_ids 中的首行不能被改动");
        }

        // LIMIT 50 保留：第 51 行才满足匹配条件时 fallback 不应找到它，而是插入新行。
        {
            let tmp = TempDir::new("fallback-limit50");
            let cat = Catalog::open_in_memory(&tmp.0).unwrap();
            let source_id = cat
                .upsert_source("json", "s", "acct", "l.json", "fp")
                .unwrap();
            let conv_id = cat
                .upsert_conversation(source_id, "acct", "wxid_l", "l", "direct", 900)
                .unwrap();
            for i in 0..51_i64 {
                let m = sample_new_message(
                    &format!("lim-{i}"),
                    "lim",
                    -1000 + i,
                    900,
                    &format!("文本-{i}"),
                );
                cat.insert_message(source_id, conv_id, &m).unwrap();
            }
            let incoming = sample_new_message("lim-new", "lim", -5000, 900, "文本-50");
            let mut matched = std::collections::HashSet::new();
            assert_eq!(
                cat.upsert_message_tracked(source_id, conv_id, &incoming, &mut matched)
                    .unwrap(),
                UpsertKind::Inserted,
                "LIMIT 50 之外第 51 行不能通过 fallback 命中"
            );
            let count: i64 = cat
                .conn
                .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 52);
        }
    }

    #[test]
    fn store_attachment_tracked_keeps_ids_and_guard_cleans_failed_tmp() {
        let tmp = TempDir::new("att-guard");
        let mut cat = Catalog::open(&tmp.0.join("catalog.sqlite")).unwrap();
        let blob = tmp.0.join("payload.bin");
        fs::write(&blob, b"attachment-bytes-for-guard-test").unwrap();

        let (s1, created1) = cat
            .store_attachment_tracked(&blob, "原名.bin", "application/octet-stream")
            .unwrap();
        assert!(created1 && s1.id > 0);
        let (s2, created2) = cat.store_attachment_tracked(&blob, "新名.bin", "").unwrap();
        assert!(!created2 && s2.id == s1.id && s2.sha256 == s1.sha256);
        let (saved_name, saved_mime): (String, String) = cat
            .conn
            .query_row(
                "SELECT original_name, mime FROM attachments WHERE id = ?1",
                params![s1.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved_name, "新名.bin");
        assert_eq!(saved_mime, "application/octet-stream");

        let blob_other = tmp.0.join("other.bin");
        fs::write(&blob_other, b"different-bytes").unwrap();
        let (s3, created3) = cat
            .store_attachment_tracked(&blob_other, "other.bin", "application/octet-stream")
            .unwrap();
        assert!(created3 && s3.id != s1.id);

        let att_dir = cat.data_dir().join("attachments");
        // 模拟 copy 成功但 rename 到非空目录失败：守卫 Drop 必须清掉已复制的临时文件。
        let occupied = att_dir.join("occupied_dir");
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join("keep.txt"), b"x").unwrap();
        let tmp_fail = att_dir.join("simulated-fail.bin.tmp.test");
        let rename_failed: std::io::Result<()> = (|| {
            let mut guard = TempAttachmentGuard::new(tmp_fail.clone());
            fs::copy(&blob, &tmp_fail)?;
            fs::rename(&tmp_fail, &occupied)?;
            guard.disarm();
            Ok(())
        })();
        assert!(rename_failed.is_err());
        assert!(!tmp_fail.exists(), "rename 失败后不能留下孤儿 .tmp");

        // 正常 rename 后 disarm：守卫不再删除任何文件，正式附件已就位。
        let tmp_ok = att_dir.join("simulated-ok.bin.tmp.test");
        let dest_ok = att_dir.join("simulated-ok.bin");
        {
            let mut guard = TempAttachmentGuard::new(tmp_ok.clone());
            fs::copy(&blob, &tmp_ok).unwrap();
            fs::rename(&tmp_ok, &dest_ok).unwrap();
            guard.disarm();
        }
        assert!(dest_ok.is_file() && !tmp_ok.exists());

        let leftovers: Vec<String> = fs::read_dir(&att_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "attachments/ 不应残留 .tmp: {leftovers:?}"
        );
        assert_eq!(
            fs::read(&dest_ok).unwrap(),
            b"attachment-bytes-for-guard-test"
        );
    }

    #[test]
    fn query_messages_non_ascii_needle_matches_sql_lower_reference() {
        let tmp = TempDir::new("search-needle-fast");
        let cat = Catalog::open_in_memory(&tmp.0).unwrap();
        let source_id = cat
            .upsert_source("json", "s", "acct", "s.json", "fp")
            .unwrap();
        let names = ["中文会话", "Alpha 讨论组", "Äpfel 聊天"];
        let mut conv_ids = Vec::new();
        for name in names {
            let cid = cat
                .upsert_conversation(
                    source_id,
                    "acct",
                    &format!("wxid_{name}"),
                    name,
                    "direct",
                    100,
                )
                .unwrap();
            conv_ids.push(cid);
        }
        let rows: Vec<(i64, &str, &str, &str)> = vec![
            (conv_ids[0], "你好世界 123 😀", "引用Alpha", "小明"),
            (conv_ids[0], "纯数字 20241231 与 🎉🎉", "", "小红"),
            (conv_ids[1], "Hello ALPHA world", "alpha 引用", "Bob"),
            (conv_ids[2], "Äpfel 派与 ä 单字", "", "Alice"),
            (conv_ids[2], "Σίσυφος 与 σ 测试", "", "Σ"),
            (conv_ids[0], "[图片] 12345", "", "中文发送者"),
        ];
        for (i, (cid, text, quote, sender)) in rows.iter().enumerate() {
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, sort_seq, create_time, kind, text, quote_text, sender_display)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'text', ?6, ?7, ?8)",
                    params![source_id, cid, format!("n-{i}"), i as i64, 100 + i as i64, text, quote, sender],
                )
                .unwrap();
        }

        let sql_lower_ids = |search: &str| -> Vec<i64> {
            let needle = search.trim().to_lowercase();
            if needle.is_empty() {
                let mut stmt = cat
                    .conn
                    .prepare("SELECT id FROM messages ORDER BY id")
                    .unwrap();
                let rows = stmt.query_map([], |r| r.get(0)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            } else {
                let mut stmt = cat
                    .conn
                    .prepare(
                        "SELECT m.id FROM messages m
                     JOIN conversations c ON c.id = m.conversation_id
                     WHERE instr(lower(m.text), ?1) > 0
                        OR instr(lower(m.quote_text), ?1) > 0
                        OR instr(lower(m.sender_display), ?1) > 0
                        OR instr(lower(c.display_name), ?1) > 0
                     ORDER BY m.id",
                    )
                    .unwrap();
                let rows = stmt.query_map(params![needle], |r| r.get(0)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            }
        };

        // 前 9 个均不含 ASCII 字母（覆盖中文/emoji/纯数字/标点/非 ASCII 大小写字符），走 instr 快路径；
        // 后 5 个含 ASCII 字母（中英混合/大小写），保持原 lower 分支。全部与 SQL lower() 参考对拍。
        let needles = [
            "你好",
            "  你好  ",
            "123",
            "😀",
            "123😀中文",
            "[图片]",
            "ä",
            "Ä",
            "σ",
            "alpha",
            "ALPHA",
            "Alpha123",
            "中文Alpha",
            "alpha 123",
        ];
        for needle in needles {
            let mut got: Vec<i64> = cat
                .query_messages(&MessageQuery {
                    search: needle.into(),
                    ..Default::default()
                })
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect();
            got.sort_unstable();
            assert_eq!(
                got,
                sql_lower_ids(needle),
                "needle={needle:?} 与 lower() 参考不一致"
            );
        }

        // 明确验证中文/数字/emoji 的命中内容，以及含 ASCII 字母时大小写不敏感。
        assert_eq!(
            cat.query_messages(&MessageQuery {
                search: "123😀中文".into(),
                ..Default::default()
            })
            .unwrap()
            .len(),
            0
        );
        let zh = cat
            .query_messages(&MessageQuery {
                search: "你好".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(zh.len(), 1);
        assert!(zh[0].text.contains("你好世界"));
        assert_eq!(
            cat.query_messages(&MessageQuery {
                search: "20241231".into(),
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            cat.query_messages(&MessageQuery {
                search: "🎉".into(),
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            cat.query_messages(&MessageQuery {
                search: "ALpha".into(),
                ..Default::default()
            })
            .unwrap()
            .len(),
            2
        );
        assert_eq!(
            cat.query_messages(&MessageQuery {
                search: "123".into(),
                ..Default::default()
            })
            .unwrap()
            .len(),
            3
        );
    }

    #[test]
    fn query_conversations_page_and_has_conversation_match_legacy() {
        let tmp = TempDir::new("conv-page-pushdown");
        let cat = Catalog::open_in_memory(&tmp.0).unwrap();
        let s1 = cat
            .upsert_source("json", "电脑导出A", "acct1", "a.json", "fp1")
            .unwrap();
        let s2 = cat
            .upsert_source("json", "旧手机B", "acct2", "b.json", "fp2")
            .unwrap();

        let patterns: [fn(usize) -> String; 7] = [
            |i: usize| format!("中文会话 {i}"),
            |i: usize| format!("Alpha Group {i}"),
            |i: usize| format!("混合 alpha-{i} 会话"),
            |i: usize| format!("Äpfel 数字 {i} 😀"),
            |i: usize| format!("Kelvin {i}"),
            |i: usize| format!("İstanbul {i}"),
            |i: usize| format!("Σίσυφος {i}"),
        ];
        let mut non_empty_ids = Vec::new();
        for i in 0..112usize {
            let (sid, acct, label_tag) = if i % 2 == 0 {
                (s1, "acct1", "a")
            } else {
                (s2, "acct2", "b")
            };
            let name = patterns[i % patterns.len()](i);
            let wxid = format!("wxid_{label_tag}_{i:03}");
            let last_time = 1_700_000_000 + (i % 5) as i64;
            let cid = cat
                .upsert_conversation(sid, acct, &wxid, &name, "direct", last_time)
                .unwrap();
            cat.conn
                .execute(
                    "INSERT INTO messages(source_id, conversation_id, origin_key, create_time, kind, text) VALUES (?1, ?2, ?3, ?4, 'text', 'body')",
                    params![sid, cid, format!("cm-{i}"), last_time],
                )
                .unwrap();
            non_empty_ids.push(cid);
        }
        // 两个 0 消息的空会话：list_conversations 与 has_conversation 都不应把它们当成有效会话。
        let empty1 = cat
            .upsert_conversation(s1, "acct1", "wxid_empty_1", "空会话一", "direct", 99)
            .unwrap();
        let empty2 = cat
            .upsert_conversation(s2, "acct2", "wxid_empty_2", "空会话二", "direct", 99)
            .unwrap();

        let all = cat.list_conversations().unwrap();
        assert_eq!(all.len(), 112);
        assert_eq!(non_empty_ids.len(), 112);
        for id in &non_empty_ids {
            assert!(cat.has_conversation(*id).unwrap());
        }
        assert!(!cat.has_conversation(empty1).unwrap());
        assert!(!cat.has_conversation(empty2).unwrap());
        assert!(!cat.has_conversation(999_999).unwrap());

        let legacy_page =
            |source_id: Option<i64>, search: Option<&str>, limit: usize, offset: usize| {
                let mut list = all.clone();
                if let Some(sid) = source_id {
                    list.retain(|c| c.source_id == sid);
                }
                if let Some(needle) = search
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_lowercase)
                {
                    list.retain(|c| {
                        [
                            c.display_name.as_str(),
                            c.chat_wxid.as_str(),
                            c.source_label.as_str(),
                            c.source_kind.as_str(),
                            c.account.as_str(),
                        ]
                        .iter()
                        .any(|field| field.to_lowercase().contains(&needle))
                    });
                }
                let total = list.len();
                let page: Vec<ConversationView> =
                    list.into_iter().skip(offset).take(limit).collect();
                (page, total)
            };

        let sources = [None, Some(s1), Some(s2), Some(999_999)];
        let searches = [
            None,
            Some(""),
            Some("   "),
            Some("中文"),
            Some("ALPHA"),
            Some("alpha"),
            Some("wxid_b_01"),
            Some("电脑导出"),
            Some("旧手机"),
            Some("acct2"),
            Some("😀"),
            Some("ä"),
            Some("Äpfel"),
            Some("kel"),
            Some("K"),
            Some("istanbul"),
            Some("i\u{307}"),
            Some("σ"),
            Some("不存在xyz"),
        ];
        let windows = [
            (100usize, 0usize),
            (1, 0),
            (3, 7),
            (17, 13),
            (10, 500),
            (0, 0),
            (0, 5),
        ];
        for sid in sources {
            for search in searches {
                for (limit, offset) in windows {
                    let (want_page, want_total) = legacy_page(sid, search, limit, offset);
                    let (got_page, got_total) = cat
                        .query_conversations_page(sid, search, limit, offset)
                        .unwrap();
                    assert_eq!(
                        got_total, want_total,
                        "sid={sid:?} search={search:?} limit={limit} offset={offset}"
                    );
                    assert_eq!(
                        serde_json::to_value(&got_page).unwrap(),
                        serde_json::to_value(&want_page).unwrap(),
                        "sid={sid:?} search={search:?} limit={limit} offset={offset} page 不一致"
                    );
                }
            }
        }
    }
}
