//! 已解码快照的读写；旧版原始表的转换由导出端负责。
pub use crate::writer::{write_decoded_sqlite, write_snapshot_tables};
use crate::{ArchiveError, MessageRef, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::Path;
use wxlink_formats::{ExportBundleMeta, ExportRecord, MediaResolution};

/// 只读加载一份已导出的 `.db`（要求库内已有 `decoded_messages`）。
///
/// # 为什么和 `read_or_decode_sqlite_export` 分开
///
/// 后者兼容只有原始 `Msg_*` 表的旧库，会在原文件里补写解码表。
/// 归档检索/静态站点面对的是用户已经整理好的归档文件，不应该因为
/// “看一眼/搜一下”就改动文件内容，所以这里用只读连接、缺表直接报错。
pub fn read_sqlite_export_readonly(
    db_path: &Path,
) -> Result<(ExportBundleMeta, Vec<ExportRecord>)> {
    let conn = open_snapshot(db_path)?;
    let mut meta = load_sqlite_meta(&conn);
    let recs = load_decoded_messages_table(&conn)?;
    if meta.total_messages == 0 {
        meta.total_messages = recs.len();
    }
    Ok((meta, recs))
}

pub(super) fn open_snapshot(db_path: &Path) -> Result<Connection> {
    if !db_path.is_file() {
        return Err(ArchiveError::Other(format!(
            "离线数据库不存在: {}",
            db_path.display()
        )));
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ArchiveError::Other(format!("以只读方式打开离线库失败: {e}")))?;

    if !has_table(&conn, "decoded_messages") {
        return Err(ArchiveError::Other(format!(
            "离线库缺少 decoded_messages（请用 wxlink export-chat --format sqlite 重新导出）: {}",
            db_path.display()
        )));
    }
    Ok(conn)
}

pub fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .map(|c| c > 0)
    .unwrap_or(false)
}

pub fn load_sqlite_meta(conn: &Connection) -> ExportBundleMeta {
    let mut meta = ExportBundleMeta {
        schema_version: 2,
        ..Default::default()
    };
    if !has_table(conn, "_wxlink_meta") {
        return meta;
    }
    if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM _wxlink_meta") {
        if let Ok(iter) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (k, v) in iter.flatten() {
                match k.as_str() {
                    "schema_version" => meta.schema_version = v.parse().unwrap_or(2),
                    "session_wxid" => meta.session_wxid = v,
                    "session_display" => meta.session_display = v,
                    "own_wxid" => meta.own_wxid = v,
                    "table_name" => meta.table_name = v,
                    "shards_json" => {
                        meta.shards = serde_json::from_str(&v).unwrap_or_default();
                    }
                    "exported_at" => meta.exported_at = v,
                    "max_create_time" => meta.max_create_time = v.parse().unwrap_or(0),
                    "max_sort_seq" => meta.max_sort_seq = v.parse().unwrap_or(0),
                    "row_count" => meta.total_messages = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
    }
    meta
}

const MESSAGES: &str =
    "SELECT shard, local_id, sort_seq, create_time, time_text, local_type, kind, is_self, \
             sender_id, sender_wxid, sender_display, text, quote_text, detail_json, \
             media_rel_path, media_status, media_mime, error \
             FROM decoded_messages";

pub fn load_decoded_messages_table(conn: &Connection) -> Result<Vec<ExportRecord>> {
    let mut stmt = conn.prepare(&format!(
        "{MESSAGES} ORDER BY create_time ASC, sort_seq ASC"
    ))?;
    let iter = stmt.query_map([], decode_record)?;
    iter.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

// 检索只对命中项排序，避免 SQLite 先为整张表建立临时排序结果。
pub(super) fn scan(conn: &Connection, mut visit: impl FnMut(MessageRef<'_>)) -> Result<()> {
    let mut stmt = conn.prepare(MESSAGES)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        // 即使不展示附件也保留列类型和 UTF-8 校验，损坏的来源不能贡献部分结果。
        row.get::<_, i64>(5)?;
        text(row, 8)?;
        for i in [16, 17] {
            optional_text(row, i)?;
        }
        visit(message(row, optional_text(row, 13)?)?);
    }
    Ok(())
}

fn text<'a>(row: &'a rusqlite::Row<'_>, i: usize) -> rusqlite::Result<&'a str> {
    let value = row.get_ref(i)?;
    value
        .as_str()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, value.data_type(), Box::new(e)))
}

fn optional_text<'a>(row: &'a rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<&'a str>> {
    let value = row.get_ref(i)?;
    value
        .as_str_or_null()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, value.data_type(), Box::new(e)))
}

fn message<'a>(
    row: &'a rusqlite::Row<'_>,
    detail: Option<&'a str>,
) -> rusqlite::Result<MessageRef<'a>> {
    Ok(MessageRef {
        media_status: optional_text(row, 15)?.unwrap_or_default(),
        media_path: optional_text(row, 14)?.unwrap_or_default(),
        media_size: 0,
        shard: text(row, 0)?,
        local_id: text(row, 1)?,
        sort_seq: row.get(2)?,
        create_time: row.get(3)?,
        time_text: text(row, 4)?,
        kind: text(row, 6)?,
        is_self: row.get::<_, i64>(7)? != 0,
        sender_wxid: text(row, 9)?,
        sender_display: text(row, 10)?,
        text: text(row, 11)?,
        quote_text: optional_text(row, 12)?.filter(|s| !s.is_empty()),
        detail: crate::Details::Json(detail.unwrap_or_default()),
    })
}

fn decode_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExportRecord> {
    let detail_json = optional_text(row, 13)?;
    let msg = message(row, detail_json)?;
    let media_rel: Option<String> = row.get(14)?;
    let media_status: Option<String> = row.get(15)?;
    let media_mime: Option<String> = row.get(16)?;
    let error: Option<String> = row.get(17)?;

    let detail = detail_json
        .and_then(|s| serde_json::from_str::<BTreeMap<String, String>>(s).ok())
        .unwrap_or_default();
    let media = match (media_status, media_rel, media_mime) {
        (Some(st), rel, mime)
            if !st.is_empty() || rel.as_deref().map(|s| !s.is_empty()).unwrap_or(false) =>
        {
            Some(MediaResolution {
                status: st,
                rel_path: rel.unwrap_or_default(),
                mime: mime.unwrap_or_default(),
                size: 0,
                source_path: String::new(),
            })
        }
        _ => None,
    };

    Ok(ExportRecord {
        shard: msg.shard.into(),
        local_id: msg.local_id.into(),
        sort_seq: msg.sort_seq,
        create_time: msg.create_time,
        time_text: msg.time_text.into(),
        local_type: row.get(5)?,
        kind: msg.kind.into(),
        is_self: msg.is_self,
        sender_id: row.get(8)?,
        sender_wxid: msg.sender_wxid.into(),
        sender_display: msg.sender_display.into(),
        text: msg.text.into(),
        quote_text: msg.quote_text.map(str::to_owned),
        detail,
        media,
        error: error.filter(|s| !s.is_empty()),
    })
}
