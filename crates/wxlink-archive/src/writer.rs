use crate::{ArchiveError, Result};
use rusqlite::{params, Connection};
use std::{collections::HashMap, fs, path::Path};
use wxlink_formats::{ExportBundleMeta, ExportRecord};
use wxlink_message::contact::ContactSnapshot;
/// 在原始表旁重建快照，保留旧版导出的联系人和发送者映射。
pub fn write_snapshot_tables(
    conn: &Connection,
    meta: &ExportBundleMeta,
    max_local_id: i64,
    contacts: &HashMap<String, ContactSnapshot>,
    senders: &HashMap<(String, i64), (String, bool, String)>,
    records: &[ExportRecord],
) -> Result<()> {
    let ExportBundleMeta {
        session_wxid,
        session_display,
        own_wxid,
        table_name,
        shards,
        exported_at,
        max_create_time,
        max_sort_seq,
        ..
    } = meta;
    // 重建表也属于这次写入，否则插入失败时旧消息已经丢失。
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| ArchiveError::Other(format!("开启快照事务失败: {e}")))?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS _wxlink_meta (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE IF NOT EXISTS _wxlink_contacts (
             username TEXT PRIMARY KEY, nick_name TEXT, remark TEXT, alias TEXT, display TEXT, local_type INTEGER
         );
         CREATE TABLE IF NOT EXISTS _wxlink_senders (
             db TEXT, sender_id INTEGER, wxid TEXT, is_self INTEGER, display TEXT,
             PRIMARY KEY (db, sender_id)
         );
         DROP TABLE IF EXISTS decoded_messages;
         CREATE TABLE decoded_messages (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             shard TEXT, local_id TEXT, sort_seq INTEGER, create_time INTEGER, time_text TEXT,
             local_type INTEGER, kind TEXT, is_self INTEGER,
             sender_id TEXT, sender_wxid TEXT, sender_display TEXT,
             text TEXT, quote_text TEXT, detail_json TEXT,
             media_rel_path TEXT, media_status TEXT, media_mime TEXT, error TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_decoded_ts ON decoded_messages (create_time, sort_seq);",
    )
    .map_err(|e| ArchiveError::Other(format!("建快照表失败: {e}")))?;

    {
        let meta_entries = [
            ("schema_version", "2".to_string()),
            ("session_wxid", session_wxid.to_string()),
            ("session_display", session_display.to_string()),
            ("own_wxid", own_wxid.to_string()),
            ("table_name", table_name.to_string()),
            (
                "shards_json",
                serde_json::to_string(shards).unwrap_or_else(|_| "[]".into()),
            ),
            ("exported_at", exported_at.to_string()),
            ("max_create_time", max_create_time.to_string()),
            ("max_sort_seq", max_sort_seq.to_string()),
            ("max_local_id", max_local_id.to_string()),
            ("row_count", records.len().to_string()),
        ];
        let mut mstmt = tx
            .prepare("INSERT OR REPLACE INTO _wxlink_meta (key, value) VALUES (?1, ?2)")
            .map_err(|e| ArchiveError::Other(e.to_string()))?;
        for (k, v) in meta_entries {
            mstmt
                .execute(params![k, v])
                .map_err(|e| ArchiveError::Other(e.to_string()))?;
        }

        let mut cstmt = tx
            .prepare("INSERT OR REPLACE INTO _wxlink_contacts (username, nick_name, remark, alias, display, local_type) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
            .map_err(|e| ArchiveError::Other(e.to_string()))?;
        for c in contacts.values() {
            cstmt
                .execute(params![
                    c.username,
                    c.nick_name,
                    c.remark,
                    c.alias,
                    c.display(),
                    c.local_type
                ])
                .map_err(|e| ArchiveError::Other(e.to_string()))?;
        }

        let mut sstmt = tx
            .prepare("INSERT OR REPLACE INTO _wxlink_senders (db, sender_id, wxid, is_self, display) VALUES (?1, ?2, ?3, ?4, ?5)")
            .map_err(|e| ArchiveError::Other(e.to_string()))?;
        for ((db, id), (wxid, is_self, disp)) in senders {
            let final_disp = if !disp.is_empty() {
                disp.clone()
            } else {
                contacts
                    .get(wxid)
                    .map(ContactSnapshot::display)
                    .unwrap_or_default()
            };
            sstmt
                .execute(params![
                    db,
                    id,
                    wxid,
                    if *is_self { 1 } else { 0 },
                    final_disp
                ])
                .map_err(|e| ArchiveError::Other(e.to_string()))?;
        }

        let mut dstmt = tx
            .prepare(
                "INSERT INTO decoded_messages (
                    shard, local_id, sort_seq, create_time, time_text, local_type, kind, is_self,
                    sender_id, sender_wxid, sender_display, text, quote_text, detail_json,
                    media_rel_path, media_status, media_mime, error
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            )
            .map_err(|e| ArchiveError::Other(e.to_string()))?;
        for r in records {
            let detail_json = if r.detail.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&r.detail).unwrap_or_default()
            };
            let (m_rel, m_st, m_mime) = match &r.media {
                Some(m) => (m.rel_path.as_str(), m.status.as_str(), m.mime.as_str()),
                None => ("", "", ""),
            };
            dstmt
                .execute(params![
                    r.shard,
                    r.local_id,
                    r.sort_seq,
                    r.create_time,
                    r.time_text,
                    r.local_type,
                    r.kind,
                    if r.is_self { 1 } else { 0 },
                    r.sender_id,
                    r.sender_wxid,
                    r.sender_display,
                    r.text,
                    r.quote_text.as_deref().unwrap_or(""),
                    detail_json,
                    m_rel,
                    m_st,
                    m_mime,
                    r.error.as_deref().unwrap_or(""),
                ])
                .map_err(|e| ArchiveError::Other(e.to_string()))?;
        }
    }
    tx.commit()
        .map_err(|e| ArchiveError::Other(e.to_string()))?;
    Ok(())
}
/// 直接由规范化记录创建带 `_wxlink_meta` 与 `decoded_messages` 的明文 SQLite 库。
pub fn write_decoded_sqlite(
    db_path: &Path,
    meta: &ExportBundleMeta,
    records: &[ExportRecord],
) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).map_err(|e| ArchiveError::Other(e.to_string()))?;
    }
    let conn = Connection::open(db_path).map_err(|e| ArchiveError::Other(e.to_string()))?;
    write_snapshot_tables(&conn, meta, 0, &HashMap::new(), &HashMap::new(), records)
}

/// 覆盖时从空库开始，避免把旧库中未选中的原始表一起带到新文件。
pub(crate) fn replace_snapshot(
    path: &Path,
    meta: &ExportBundleMeta,
    records: &[ExportRecord],
) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".wxlink-export-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::File::create_new(&tmp).map_err(|e| ArchiveError::Other(format!("创建暂存库失败: {e}")))?;
    write_decoded_sqlite(&tmp, meta, records)
        .and_then(|_| {
            fs::rename(&tmp, path)
                .map_err(|e| ArchiveError::Other(format!("保存 SQLite 快照失败: {e}")))
        })
        .inspect_err(|_| {
            let _ = fs::remove_file(tmp);
        })
}
