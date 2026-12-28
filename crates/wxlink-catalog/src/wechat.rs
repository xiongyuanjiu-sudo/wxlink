//! 微信解密快照的发现与解析。
//!
//! 这里只读 `dbbackup` 仓库里的明文 SQLite 快照（或测试用的临时解码目录），
//! 不连接微信进程、不读取 `SessionTable` 家族。会话名通过 `contact.db` 的
//! `username` 反推 `Msg_<md5(username)>`，发送者通过每个分片自己的 `Name2Id` 映射。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use sha2::{Digest, Sha256};
use wxlink_common::time::{format_unix_ts, now_ts_and_text};

use wxlink_media::{MediaIndex, MediaOutput};
use wxlink_message::parse::parse_message_with_sender;
use wxlink_message::session::table_of;

use crate::{
    other, AttachmentMode, Catalog, CatalogError, ChatInfo, ImportReport, NewMessage, Result, Rule,
    SyncMode, UpsertKind,
};

#[derive(Debug, Clone)]
pub struct WechatSnapshot {
    pub account: String,
    pub account_dir: Option<PathBuf>,
    /// 原始快照目录或备份仓库路径，用作来源标识。
    pub path: String,
    pub label: String,
    pub fingerprint: String,
    pub message_shards: Vec<PathBuf>,
    pub contact_db: Option<PathBuf>,
}

impl WechatSnapshot {
    pub fn from_dir(dir: &Path, account: &str, account_dir: Option<PathBuf>) -> Result<Self> {
        let dir = std::path::absolute(dir)?;
        let mut shards = Vec::new();
        for candidate in [dir.join("message"), dir.clone()] {
            if !candidate.is_dir() {
                continue;
            }
            let mut found = Vec::new();
            for entry in fs::read_dir(&candidate)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with("message_")
                    && name.ends_with(".db")
                    && !name.contains("fts")
                    && path.is_file()
                {
                    found.push(path);
                }
            }
            if !found.is_empty() {
                found.sort();
                shards = found;
                break;
            }
        }
        if shards.is_empty() {
            return Err(other(format!(
                "{} 下没有找到解密后的 message_*.db（先运行 wxlink dbbackup 或 wxlink decrypt）",
                dir.display()
            )));
        }
        let contact_db = [
            dir.join("contact").join("contact.db"),
            dir.join("contact.db"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let account = account.trim().to_string();
        let label = if account.is_empty() {
            dir.display().to_string()
        } else {
            account.clone()
        };
        let mut files: Vec<PathBuf> = shards.clone();
        files.extend(contact_db.clone());
        Ok(Self {
            account,
            account_dir,
            path: dir.display().to_string(),
            label,
            fingerprint: files_fingerprint(&files),
            message_shards: shards,
            contact_db,
        })
    }

    /// 直接从 `dbbackup` 仓库的 `manifest.json` 取每个库最新版本的对象文件。
    pub fn from_vault(
        vault: &Path,
        account: Option<&str>,
        account_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let vault = std::path::absolute(vault)?;
        let manifest_path = vault.join("manifest.json");
        let text = fs::read_to_string(&manifest_path).map_err(|e| {
            other(format!(
                "读取备份清单 {} 失败: {e}",
                manifest_path.display()
            ))
        })?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| other(format!("备份清单 JSON 损坏: {e}")))?;
        let databases = value
            .get("databases")
            .and_then(|v| v.as_object())
            .ok_or_else(|| other("备份清单缺少 databases 字段"))?;

        let mut shards = Vec::new();
        let mut contact_db = None;
        let mut inferred_account = String::new();
        let mut objects = Vec::new();
        for (name, rec) in databases {
            let Some(sha) = rec
                .get("latest")
                .and_then(|v| v.get("sha256"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let obj = vault.join("objects").join(format!("{sha}.db"));
            if !obj.is_file() {
                continue;
            }
            if name == "contact/contact.db" {
                contact_db = Some(obj.clone());
                objects.push(obj);
            } else if name.starts_with("message/message_") && name.ends_with(".db") {
                let base = name.rsplit('/').next().unwrap_or(name);
                if !base.contains("fts") && base != "message_resource.db" {
                    shards.push(obj.clone());
                    objects.push(obj);
                }
            }
            if inferred_account.is_empty() {
                if let Some(source) = rec.get("source").and_then(|v| v.as_str()) {
                    inferred_account = account_from_source_path(source);
                }
            }
        }
        shards.sort();
        if shards.is_empty() {
            return Err(other(format!(
                "{} 的备份清单里没有已归档的 message_*.db；先运行 wxlink dbbackup run",
                vault.display()
            )));
        }
        let account = account
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(inferred_account);
        let account_dir = account_dir.or_else(|| {
            if account.is_empty() {
                None
            } else {
                find_account_dir(&account)
            }
        });
        let label = if account.is_empty() {
            vault.display().to_string()
        } else {
            account.clone()
        };
        Ok(Self {
            account,
            account_dir,
            path: vault.display().to_string(),
            label,
            fingerprint: files_fingerprint(&objects),
            message_shards: shards,
            contact_db,
        })
    }
}

fn files_fingerprint(files: &[PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for path in files {
        hasher.update(path.display().to_string().as_bytes());
        if let Ok(meta) = fs::metadata(path) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(d.as_nanos().to_le_bytes());
                }
            }
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn account_from_source_path(source: &str) -> String {
    let parts: Vec<&str> = source
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .collect();
    for (i, part) in parts.iter().enumerate() {
        if part.eq_ignore_ascii_case("xwechat_files") {
            if let Some(next) = parts.get(i + 1) {
                return (*next).to_string();
            }
        }
    }
    String::new()
}

pub fn find_account_dir(account: &str) -> Option<PathBuf> {
    if account.is_empty() {
        return None;
    }
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(home).join("Documents").join("xwechat_files"));
    }
    if let Some(od) = std::env::var_os("OneDrive") {
        roots.push(PathBuf::from(od).join("Documents").join("xwechat_files"));
    }
    roots
        .into_iter()
        .map(|root| root.join(account))
        .find(|path| path.join("db_storage").is_dir())
}

fn open_ro(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(CatalogError::from)
}

#[derive(Debug, Default)]
struct ContactMaps {
    by_username: HashMap<String, (String, String)>,
    table_to_wxid: HashMap<String, String>,
}

fn load_contacts(path: Option<&Path>) -> ContactMaps {
    let Some(path) = path else {
        return ContactMaps::default();
    };
    let Ok(conn) = open_ro(path) else {
        return ContactMaps::default();
    };
    let mut maps = ContactMaps::default();
    if let Ok(mut stmt) =
        conn.prepare("SELECT username, COALESCE(nick_name,''), COALESCE(remark,''), COALESCE(alias,'') FROM contact")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let (username, nick, remark, alias) = row;
                if username.is_empty() {
                    continue;
                }
                let display = [remark, nick, alias]
                    .into_iter()
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| username.clone());
                maps.by_username
                    .insert(username.clone(), (display, chat_type_of(&username).to_string()));
                maps.table_to_wxid.insert(table_of(&username), username);
            }
        }
    }
    maps
}

fn chat_type_of(wxid: &str) -> &'static str {
    if wxid.ends_with("@chatroom") {
        "group"
    } else if wxid.starts_with("gh_") {
        "official"
    } else if wxid.is_empty() {
        "unknown"
    } else {
        "direct"
    }
}

fn list_msg_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%' ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// 列出快照里所有有消息的会话，供 GUI 勾选备份/解析范围。
pub fn discover_chats(snapshot: &WechatSnapshot) -> Result<Vec<ChatInfo>> {
    let contacts = load_contacts(snapshot.contact_db.as_deref());
    let mut agg: BTreeMap<String, ChatInfo> = BTreeMap::new();
    for shard in &snapshot.message_shards {
        let conn = open_ro(shard)?;
        for table in list_msg_tables(&conn)? {
            let sql = format!(
                "SELECT count(*), COALESCE(min(create_time),0), COALESCE(max(create_time),0) FROM \"{table}\""
            );
            let Ok((count, first_time, last_time)) = conn.query_row(&sql, [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            }) else {
                continue;
            };
            if count <= 0 {
                continue;
            }
            let wxid = contacts
                .table_to_wxid
                .get(&table)
                .cloned()
                .unwrap_or_else(|| table.clone());
            let (display, chat_type) = contacts
                .by_username
                .get(&wxid)
                .cloned()
                .unwrap_or_else(|| (wxid.clone(), chat_type_of(&wxid).to_string()));
            let entry = agg.entry(wxid.clone()).or_insert_with(|| ChatInfo {
                chat_wxid: wxid.clone(),
                display_name: display,
                chat_type,
                message_count: 0,
                first_time: i64::MAX,
                last_time: 0,
                table_name: table.clone(),
            });
            entry.message_count += count as u64;
            entry.first_time = entry.first_time.min(first_time);
            entry.last_time = entry.last_time.max(last_time);
        }
    }
    let mut chats: Vec<ChatInfo> = agg.into_values().collect();
    for c in &mut chats {
        if c.first_time == i64::MAX {
            c.first_time = 0;
        }
    }
    chats.sort_by(|a, b| {
        b.last_time
            .cmp(&a.last_time)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    Ok(chats)
}

struct ShardCtx {
    conn: Connection,
    shard: String,
    tables: Vec<String>,
    sender_names: HashMap<i64, String>,
}

fn load_sender_names(conn: &Connection) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    if !crate::table_exists(conn, "Name2Id") {
        return out;
    }
    if let Ok(mut stmt) = conn.prepare("SELECT rowid, user_name FROM Name2Id") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                out.insert(row.0, row.1);
            }
        }
    }
    out
}

fn cell_to_string(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
        ValueRef::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    }
}

fn content_to_bytes(value: ValueRef<'_>) -> Vec<u8> {
    match value {
        ValueRef::Blob(b) => b.to_vec(),
        ValueRef::Text(t) => t.to_vec(),
        _ => Vec::new(),
    }
}

/// 按规则增量合并入库（默认不清空旧消息；`catalog auto` 固定使用这一安全模式）。
pub fn ingest_wechat(
    catalog: &mut Catalog,
    snapshot: &WechatSnapshot,
    rule: &Rule,
    progress: &mut dyn FnMut(&str),
) -> Result<ImportReport> {
    ingest_wechat_with_mode(catalog, snapshot, rule, SyncMode::Merge, progress)
}

/// 从快照里按规则解析会话并写入 Catalog。
///
/// - `Merge`：只新增或更新匹配到的记录，不删除规则窗口外的历史，多规则可共存；
/// - `Replace`：用户明确重建时替换所选会话的现有记录，但本次匹配为 0 条时仍保留原记录防误清空。
pub fn ingest_wechat_with_mode(
    catalog: &mut Catalog,
    snapshot: &WechatSnapshot,
    rule: &Rule,
    mode: SyncMode,
    progress: &mut dyn FnMut(&str),
) -> Result<ImportReport> {
    let started = Instant::now();
    let now = now_ts_and_text().0;
    let after = rule.effective_after(now);
    let before = rule.before_time;
    let contacts = load_contacts(snapshot.contact_db.as_deref());
    let all_chats = discover_chats(snapshot)?;
    let selected: Vec<ChatInfo> = match &rule.chats {
        None => all_chats,
        Some(list) => {
            let wanted: std::collections::HashSet<&str> = list.iter().map(String::as_str).collect();
            all_chats
                .into_iter()
                .filter(|c| wanted.contains(c.chat_wxid.as_str()))
                .collect()
        }
    };

    let source_id = catalog.upsert_source(
        "wechat_snapshot",
        &snapshot.label,
        &snapshot.account,
        &snapshot.path,
        &snapshot.fingerprint,
    )?;

    let mut shards = Vec::new();
    for path in &snapshot.message_shards {
        let conn = open_ro(path)?;
        let tables = list_msg_tables(&conn)?;
        let sender_names = load_sender_names(&conn);
        shards.push(ShardCtx {
            conn,
            shard: path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            tables,
            sender_names,
        });
    }

    let mut report = ImportReport {
        source_id,
        kind: "wechat_snapshot".into(),
        path: snapshot.path.clone(),
        conversations: 0,
        messages: 0,
        attachments: 0,
        skipped: 0,
        seconds: 0.0,
        warnings: Vec::new(),
        mode,
        inserted: 0,
        updated: 0,
        unchanged: 0,
        attachments_added: 0,
    };

    // 全局 msg/file 与 msg/video 索引在一次 ingest 内只构建一次，所有会话共享 Arc；
    // 会话索引只扫各自的 attach/<md5(session)>，避免 N 个会话重复遍历全局目录。
    let shared_media_global = if rule.attachments != AttachmentMode::None {
        snapshot
            .account_dir
            .as_deref()
            .map(|root| std::sync::Arc::new(MediaIndex::build_global(Some(root), None)))
    } else {
        None
    };

    for chat in &selected {
        progress(&format!(
            "解析会话：{}（{}）",
            chat.display_name, chat.chat_wxid
        ));
        let mut records: Vec<NewMessage> = Vec::new();
        let mut max_time = 0i64;
        let own = snapshot.account.as_str();
        let mut media_idx: Option<MediaIndex> = shared_media_global.as_ref().map(|global| {
            MediaIndex::build_with_shared_global(
                snapshot.account_dir.as_deref(),
                &chat.chat_wxid,
                None,
                std::sync::Arc::clone(global),
            )
        });

        for shard in &shards {
            if !shard.tables.iter().any(|t| t == &chat.table_name) {
                continue;
            }
            let table = &chat.table_name;
            // 时间范围直接下推到 SQL，避免把多年历史 blob 逐行拷进 Rust 再丢掉。
            let mut binds: Vec<Value> = Vec::new();
            let mut conditions = Vec::new();
            if let Some(a) = after {
                binds.push(Value::Integer(a));
                conditions.push(format!("create_time >= ?{}", binds.len()));
            }
            if let Some(b) = before {
                binds.push(Value::Integer(b));
                conditions.push(format!("create_time <= ?{}", binds.len()));
            }
            let where_sql = if conditions.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", conditions.join(" AND "))
            };
            let sql_with_sid = format!(
                "SELECT local_id, COALESCE(server_id, 0) AS server_id, local_type, create_time, COALESCE(sort_seq,0),
                        COALESCE(real_sender_id,0), message_content FROM \"{table}\"{where_sql}"
            );
            let sql_no_sid = format!(
                "SELECT local_id, 0 AS server_id, local_type, create_time, COALESCE(sort_seq,0),
                        COALESCE(real_sender_id,0), message_content FROM \"{table}\"{where_sql}"
            );
            let mut stmt = match shard.conn.prepare(&sql_with_sid) {
                Ok(stmt) => stmt,
                Err(_) => shard.conn.prepare(&sql_no_sid)?,
            };
            let mut rows = stmt.query(params_from_iter(binds.iter()))?;
            while let Some(row) = rows.next()? {
                let local_id = cell_to_string(row.get_ref(0)?);
                let server_id: i64 = row.get::<_, Option<i64>>(1)?.unwrap_or(0);
                let local_type: i64 = row.get::<_, Option<i64>>(2)?.unwrap_or(0);
                let create_time: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
                let sort_seq: i64 = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
                let sender_id: i64 = row.get::<_, Option<i64>>(5)?.unwrap_or(0);

                if after.is_some_and(|a| create_time < a) || before.is_some_and(|b| create_time > b)
                {
                    report.skipped += 1;
                    continue;
                }
                let content = content_to_bytes(row.get_ref(6)?);
                let mapped = shard
                    .sender_names
                    .get(&sender_id)
                    .cloned()
                    .unwrap_or_default();
                let known_sender = (!mapped.is_empty()).then_some(mapped.as_str());
                let parsed = parse_message_with_sender(local_type, &content, known_sender);
                if !rule.kind_allowed(&parsed.kind) {
                    report.skipped += 1;
                    continue;
                }

                let sender_wxid = parsed
                    .group_sender
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| mapped.clone());
                let is_self = !own.is_empty()
                    && (sender_wxid == own || (!mapped.is_empty() && mapped == own));
                let sender_display = if is_self {
                    "我".to_string()
                } else if let Some((display, _)) = contacts.by_username.get(&sender_wxid) {
                    display.clone()
                } else if sender_id > 0 && sender_wxid.is_empty() {
                    format!("id={sender_id}")
                } else {
                    sender_wxid.clone()
                };

                let mut media_status = String::new();
                let mut attachment_id = None;
                if let Some(idx) = media_idx.as_mut() {
                    let output = MediaOutput {
                        dir: PathBuf::new(),
                        rel_prefix: String::new(),
                        copy_assets: false,
                    };
                    // 离线索引只读本地文件，不需要 Service；有在线补全时由 core 包装层调用。
                    let resolved = idx.resolve_message(&parsed, &local_id, create_time, &output);
                    media_status = resolved.status.clone();
                    if rule.attachments == AttachmentMode::Copy
                        && !resolved.source_path.is_empty()
                        && Path::new(&resolved.source_path).is_file()
                    {
                        let original_name = parsed
                            .detail
                            .get("file_name")
                            .cloned()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| {
                                Path::new(&resolved.source_path)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "attachment.bin".into())
                            });
                        match catalog.store_attachment_tracked(
                            Path::new(&resolved.source_path),
                            &original_name,
                            &resolved.mime,
                        ) {
                            Ok((stored, created)) => {
                                attachment_id = Some(stored.id);
                                report.attachments += 1;
                                if created {
                                    report.attachments_added += 1;
                                }
                            }
                            Err(e) => report
                                .warnings
                                .push(format!("附件 {} 复制失败: {e}", resolved.source_path)),
                        }
                    }
                }

                max_time = max_time.max(create_time);
                let origin_key = if server_id > 0 {
                    format!("{}:srv:{}", chat.chat_wxid, server_id)
                } else {
                    format!(
                        "{}:{}:{}:{}:{}",
                        chat.chat_wxid, shard.shard, local_id, sort_seq, create_time
                    )
                };
                records.push(NewMessage {
                    origin_key,
                    shard: shard.shard.clone(),
                    local_id,
                    sort_seq,
                    create_time,
                    local_type,
                    kind: parsed.kind.clone(),
                    is_self,
                    sender_wxid,
                    sender_display,
                    text: parsed.text.clone(),
                    quote_text: parsed.quote.clone().unwrap_or_default(),
                    detail_json: serde_json::to_string(&parsed.detail)
                        .unwrap_or_else(|_| "{}".into()),
                    media_status,
                    attachment_id,
                });
            }
        }

        if records.is_empty() {
            continue;
        }
        let conv_id = catalog.upsert_conversation(
            source_id,
            &snapshot.account,
            &chat.chat_wxid,
            &chat.display_name,
            &chat.chat_type,
            max_time.max(chat.last_time),
        )?;
        catalog.conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut inserted = 0usize;
        let mut updated = 0usize;
        let mut unchanged = 0usize;
        let result = (|| -> Result<()> {
            if mode == SyncMode::Replace {
                catalog.delete_conversation_messages(conv_id)?;
            }
            let mut matched_ids = HashSet::new();
            for msg in &records {
                match catalog.upsert_message_tracked(source_id, conv_id, msg, &mut matched_ids)? {
                    UpsertKind::Inserted => inserted += 1,
                    UpsertKind::Updated => updated += 1,
                    UpsertKind::Unchanged => unchanged += 1,
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => catalog.conn.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = catalog.conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        report.conversations += 1;
        report.messages += records.len();
        report.inserted += inserted;
        report.updated += updated;
        report.unchanged += unchanged;
    }

    let started_text = format_unix_ts(now);
    let status = if report.warnings.is_empty() {
        "ok"
    } else {
        "ok_with_warnings"
    };
    let _ = catalog.record_run(
        &rule.name,
        Some(source_id),
        "ingest_wechat",
        status,
        &started_text,
        &report,
        "",
    );
    report.seconds = started.elapsed().as_secs_f64();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Catalog, MessageQuery};
    use rusqlite::params;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wxlink-catalog-wechat-{tag}-{}-{n}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_snapshot(dir: &Path) -> (String, String) {
        let msg_dir = dir.join("message");
        let contact_dir = dir.join("contact");
        fs::create_dir_all(&msg_dir).unwrap();
        fs::create_dir_all(&contact_dir).unwrap();
        let own = "wxid_me";
        let peer = "wxid_peer";
        let group = "12345@chatroom";
        let contact = Connection::open(contact_dir.join("contact.db")).unwrap();
        contact
            .execute_batch(
                "CREATE TABLE contact (username TEXT, nick_name TEXT, remark TEXT, alias TEXT);",
            )
            .unwrap();
        for (wxid, nick, remark) in [
            (own, "我", ""),
            (peer, "小王", "王同学"),
            (group, "测试群", ""),
        ] {
            contact
                .execute(
                    "INSERT INTO contact VALUES (?1, ?2, ?3, '')",
                    params![wxid, nick, remark],
                )
                .unwrap();
        }
        drop(contact);
        let msg = Connection::open(msg_dir.join("message_0.db")).unwrap();
        msg.execute_batch(
            "CREATE TABLE Name2Id (user_name TEXT, is_session INTEGER);
             CREATE TABLE Msg_peer (
                 local_id INTEGER, server_id INTEGER, local_type INTEGER, sort_seq INTEGER,
                 real_sender_id INTEGER, create_time INTEGER, message_content BLOB
             );
             CREATE TABLE Msg_group (
                 local_id INTEGER, server_id INTEGER, local_type INTEGER, sort_seq INTEGER,
                 real_sender_id INTEGER, create_time INTEGER, message_content BLOB
             );",
        )
        .unwrap();
        msg.execute(
            "INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, ?1, 1)",
            params![own],
        )
        .unwrap();
        msg.execute(
            "INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, ?1, 0)",
            params![peer],
        )
        .unwrap();
        let peer_table = table_of(peer);
        let group_table = table_of(group);
        msg.execute_batch(&format!(
            "ALTER TABLE Msg_peer RENAME TO \"{peer_table}\";
             ALTER TABLE Msg_group RENAME TO \"{group_table}\";"
        ))
        .unwrap();
        for (table, rows) in [
            (
                &peer_table,
                vec![
                    (1, 1, 1, 100, 1, 1_700_000_000i64, b"hello".to_vec()),
                    (2, 2, 1, 200, 2, 1_700_000_100, "你好".as_bytes().to_vec()),
                    (3, 3, 3, 300, 2, 1_700_000_200, b"not-a-real-image".to_vec()),
                ],
            ),
            (
                &group_table,
                vec![(1, 1, 1, 100, 2, 1_700_000_300, b"group hi".to_vec())],
            ),
        ] {
            for (lid, _sid, ty, seq, sender, ts, content) in rows {
                msg.execute(
                    &format!(
                        "INSERT INTO \"{table}\"(local_id, server_id, local_type, sort_seq, real_sender_id, create_time, message_content)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                    ),
                    params![lid, lid, ty, seq, sender, ts, content],
                )
                .unwrap();
            }
        }
        drop(msg);
        (peer.to_string(), group.to_string())
    }

    #[test]
    fn discovers_and_ingests_wechat_snapshot_with_scope_filters() {
        let dir = temp_dir("ingest");
        let (peer, group) = write_snapshot(&dir);
        let snapshot = WechatSnapshot::from_dir(&dir, "wxid_me", None).unwrap();
        let chats = discover_chats(&snapshot).unwrap();
        assert_eq!(chats.len(), 2);
        let peer_chat = chats.iter().find(|c| c.chat_wxid == peer).unwrap();
        assert_eq!(peer_chat.display_name, "王同学");
        assert_eq!(peer_chat.message_count, 3);

        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let rule = Rule {
            name: "测试".into(),
            chats: Some(vec![peer.clone()]),
            kinds: vec!["text".into()],
            before_time: Some(1_700_000_050),
            ..Default::default()
        };
        let report = ingest_wechat(&mut cat, &snapshot, &rule, &mut |_| {}).unwrap();
        assert_eq!((report.conversations, report.messages), (1, 1));
        let msgs = cat
            .query_messages(&MessageQuery {
                kinds: vec!["text".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text, "hello");
        assert_eq!(msgs[0].sender_display, "我");
        assert!(msgs[0].is_self);

        // 放宽范围重跑：默认合并只增/更新，不重复追加同一消息。
        let wide = Rule {
            name: "放宽".into(),
            chats: Some(vec![peer.clone(), group.clone()]),
            ..Default::default()
        };
        let report = ingest_wechat(&mut cat, &snapshot, &wide, &mut |_| {}).unwrap();
        assert_eq!((report.conversations, report.messages), (2, 4));
        assert_eq!(report.inserted, 3);
        assert_eq!(report.unchanged, 1);
        assert_eq!(report.mode, crate::SyncMode::Merge);
        let msgs = cat.query_messages(&MessageQuery::default()).unwrap();
        assert_eq!(msgs.len(), 4);
        assert!(msgs.iter().any(|m| m.text == "group hi"));
        assert!(msgs
            .iter()
            .any(|m| m.sender_display == "王同学" && m.text == "你好"));

        // 关键回归：随后跑窄规则不能把 4 条历史删回 1 条。
        let narrow = ingest_wechat(&mut cat, &snapshot, &rule, &mut |_| {}).unwrap();
        assert_eq!(narrow.messages, 1);
        assert_eq!(narrow.unchanged, 1);
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            4
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_replace_rebuilds_only_selected_conversations_and_zero_match_keeps_old() {
        let dir = temp_dir("replace-mode");
        let (peer, group) = write_snapshot(&dir);
        let snapshot = WechatSnapshot::from_dir(&dir, "wxid_me", None).unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let all = Rule {
            name: "全量".into(),
            ..Default::default()
        };
        ingest_wechat(&mut cat, &snapshot, &all, &mut |_| {}).unwrap();
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            4
        );

        let narrow = Rule {
            name: "只重建单聊窗口".into(),
            chats: Some(vec![peer.clone()]),
            before_time: Some(1_700_000_050),
            ..Default::default()
        };
        let rep =
            ingest_wechat_with_mode(&mut cat, &snapshot, &narrow, SyncMode::Replace, &mut |_| {})
                .unwrap();
        assert_eq!(rep.mode, SyncMode::Replace);
        assert_eq!(rep.conversations, 1);
        let msgs = cat.query_messages(&MessageQuery::default()).unwrap();
        assert_eq!(
            msgs.len(),
            2,
            "被选中的会话重建为 1 条，未选中的群会话仍是 1 条"
        );
        assert!(msgs.iter().any(|m| m.text == "group hi"));
        assert!(msgs.iter().any(|m| m.text == "hello"));

        // 明确安全闸：即使选了 Replace，本次窗口匹配为 0 也不把会话清空。
        let empty = Rule {
            name: "未来时间窗口".into(),
            chats: Some(vec![peer]),
            after_time: Some(1_999_999_999),
            ..Default::default()
        };
        ingest_wechat_with_mode(&mut cat, &snapshot, &empty, SyncMode::Replace, &mut |_| {})
            .unwrap();
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            2
        );
        assert!(group.ends_with("@chatroom"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_id_key_survives_shard_rename_and_adopts_old_origin_keys() {
        let dir = temp_dir("stable-key");
        write_snapshot(&dir);
        let snapshot = WechatSnapshot::from_dir(&dir, "wxid_me", None).unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let rule = Rule::default();
        ingest_wechat(&mut cat, &snapshot, &rule, &mut |_| {}).unwrap();
        assert_eq!(cat.stats().unwrap().messages, 4);

        // 模拟分片文件改名：旧 origin_key 含文件名会全部变化，但 server_id 键不变。
        fs::rename(
            dir.join("message/message_0.db"),
            dir.join("message/message_1.db"),
        )
        .unwrap();
        let renamed = WechatSnapshot::from_dir(&dir, "wxid_me", None).unwrap();
        let rep = ingest_wechat(&mut cat, &renamed, &rule, &mut |_| {}).unwrap();
        assert_eq!(rep.inserted, 0, "分片改名不得重复插入同一批消息");
        assert_eq!(cat.stats().unwrap().messages, 4);

        // 模拟升级前的旧 origin_key：重新合并应原地认领旧行而不是再插一份。
        cat.conn
            .execute("UPDATE messages SET origin_key = 'legacy-old-' || id", [])
            .unwrap();
        let rep = ingest_wechat(&mut cat, &renamed, &rule, &mut |_| {}).unwrap();
        assert_eq!(rep.inserted, 0);
        assert_eq!(rep.updated, 4, "4 条旧键记录应被原地更新为稳定键");
        assert_eq!(cat.stats().unwrap().messages, 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ingest_with_shared_global_media_index_locates_session_images() {
        let dir = temp_dir("shared-media-ingest");
        let (peer, _group) = write_snapshot(&dir);
        let account_dir = dir.join("account_media_root");
        let global_file_dir = account_dir.join("msg").join("file").join("2026-12");
        fs::create_dir_all(&global_file_dir).unwrap();
        fs::write(
            global_file_dir.join("global_note.txt"),
            b"global file bytes",
        )
        .unwrap();

        let snapshot =
            WechatSnapshot::from_dir(&dir, "wxid_me", Some(account_dir.clone())).unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();

        for mode in [AttachmentMode::Locate, AttachmentMode::Copy] {
            let rule = Rule {
                name: "带媒体索引".into(),
                chats: Some(vec![peer.clone()]),
                attachments: mode,
                ..Default::default()
            };
            let rep =
                ingest_wechat_with_mode(&mut cat, &snapshot, &rule, SyncMode::Replace, &mut |_| {})
                    .unwrap();
            assert_eq!(rep.messages, 3);
            let msgs = cat.query_messages(&MessageQuery::default()).unwrap();
            assert_eq!(msgs.len(), 3);
            let img = msgs
                .iter()
                .find(|m| m.kind == "image")
                .expect("image message");
            assert_eq!(img.media_status, "not_downloaded");
        }
        assert!(account_dir.join("msg").join("file").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }
}
