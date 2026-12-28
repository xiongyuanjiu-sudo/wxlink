//! 外部聊天记录导入：wxlink 现有导出（.db/.json/.html）以及通用 JSON / CSV。
//!
//! 外部来源永远单独记为一个 `source`，不自动并入本机微信账号；查看时用来源徽标区分。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use wxlink_formats::ExportRecord;

use crate::{
    now_text, other, parse_time_value, Catalog, ImportReport, NewMessage, Result, SyncMode,
    UpsertKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImportFormat {
    #[default]
    Auto,
    Wxlink,
    Json,
    Csv,
}

impl ImportFormat {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(Self::Auto),
            "wxlink" | "db" | "html" => Ok(Self::Wxlink),
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            unknown => Err(other(format!(
                "不支持的导入格式 {unknown}（可选: auto, wxlink, json, csv）"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wxlink => "wxlink",
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExternalOptions {
    /// 外部文件没有会话名时使用的名字 / 强制覆盖的会话名。
    pub conversation: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
struct ExternalMessage {
    shard: String,
    local_id: String,
    sort_seq: i64,
    create_time: i64,
    local_type: i64,
    kind: String,
    is_self: bool,
    sender_wxid: String,
    sender_display: String,
    text: String,
    quote_text: String,
    detail_json: String,
    media_status: String,
}

#[derive(Debug, Default)]
struct ParsedExternal {
    conversations: BTreeMap<String, Vec<ExternalMessage>>,
    account: String,
    kind: String,
    skipped: usize,
    warnings: Vec<String>,
}

/// 默认按合并模式导入外部文件：同路径的局部导出不会把以前导入的旧消息抹掉。
pub fn import_file(
    catalog: &mut Catalog,
    path: &Path,
    format: ImportFormat,
    options: &ExternalOptions,
) -> Result<ImportReport> {
    import_file_with_mode(catalog, path, format, options, SyncMode::Merge)
}

/// 导入外部文件；`mode = Replace` 仅在用户明确要求重建该来源时清空旧会话。
pub fn import_file_with_mode(
    catalog: &mut Catalog,
    path: &Path,
    format: ImportFormat,
    options: &ExternalOptions,
    mode: SyncMode,
) -> Result<ImportReport> {
    let started = Instant::now();
    let path = std::path::absolute(path)?;
    if !path.is_file() {
        return Err(other(format!("导入文件不存在: {}", path.display())));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let fallback_conv = options
        .conversation
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "外部聊天记录".into());

    let parsed = match format {
        ImportFormat::Auto => match ext.as_str() {
            "db" | "sqlite" | "sqlite3" | "html" | "htm" => {
                parse_wxlink(&path, &fallback_conv, options)?
            }
            "json" => match parse_wxlink(&path, &fallback_conv, options) {
                Ok(parsed) => parsed,
                Err(_) => parse_generic_json(&path, &fallback_conv, options)?,
            },
            "csv" => parse_csv_file(&path, &fallback_conv, options)?,
            unknown => {
                return Err(other(format!(
                    "无法识别导入文件格式 .{unknown}；请显式指定 --format json/csv/wxlink"
                )))
            }
        },
        ImportFormat::Wxlink => parse_wxlink(&path, &fallback_conv, options)?,
        ImportFormat::Json => parse_generic_json(&path, &fallback_conv, options)?,
        ImportFormat::Csv => parse_csv_file(&path, &fallback_conv, options)?,
    };

    let fingerprint = file_fingerprint(&path);
    let label = options
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        });
    let source_id = catalog.upsert_source(
        &parsed.kind,
        &label,
        &parsed.account,
        &path.display().to_string(),
        &fingerprint,
    )?;

    let mut report = ImportReport {
        source_id,
        kind: parsed.kind.clone(),
        path: path.display().to_string(),
        conversations: 0,
        messages: 0,
        attachments: 0,
        skipped: parsed.skipped,
        seconds: 0.0,
        warnings: parsed.warnings.clone(),
        mode,
        inserted: 0,
        updated: 0,
        unchanged: 0,
        attachments_added: 0,
    };

    // report 与 source_id 已取出所需元信息，这里按值拆出会话与账号，
    // 让事务内逐条 move 字符串字段，避免每条消息整套 String clone。
    let ParsedExternal {
        conversations,
        account,
        ..
    } = parsed;

    catalog.conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        if mode == SyncMode::Replace {
            catalog.delete_source_conversations(source_id)?;
        }
        for (conv_name, messages) in conversations {
            if messages.is_empty() {
                continue;
            }
            let display = if conv_name.trim().is_empty() {
                fallback_conv.clone()
            } else {
                conv_name
            };
            let message_count = messages.len();
            let chat_wxid = format!("external:{display}");
            let last_time = messages.iter().map(|m| m.create_time).max().unwrap_or(0);
            let conv_id = catalog.upsert_conversation(
                source_id, &account, &chat_wxid, &display, "imported", last_time,
            )?;
            let mut occurrence: HashMap<String, usize> = HashMap::new();
            let mut matched_ids = HashSet::new();
            for msg in messages {
                let origin_key = if !msg.local_id.is_empty() && msg.shard != "external" {
                    format!(
                        "{}:{}:{}:{}",
                        msg.shard, msg.local_id, msg.sort_seq, msg.create_time
                    )
                } else {
                    // 没有消息 ID 时按内容哈希 + 同内容第几次出现做稳定键，不再用数组下标；
                    // 下标会在文件前面新增消息时整体漂移，导致重复或覆盖错记录。
                    let canonical = format!(
                        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
                        account,
                        display,
                        msg.create_time,
                        msg.local_id,
                        msg.sender_wxid,
                        msg.local_type,
                        msg.kind,
                        msg.text,
                        msg.quote_text,
                        msg.sort_seq,
                    );
                    let digest = Sha256::digest(canonical.as_bytes());
                    // 一次预分配 64 字节拼 hex，避免 32 次 format! 各自分配 String。
                    let mut hex = String::with_capacity(64);
                    for b in digest.iter() {
                        // String 的 fmt::Write 不会失败，无需 unwrap。
                        let _ = write!(hex, "{b:02x}");
                    }
                    let occ = occurrence.entry(hex.clone()).or_insert(0);
                    let key = format!("external:{hex}:{occ}");
                    *occ += 1;
                    key
                };
                let nm = NewMessage {
                    origin_key,
                    shard: msg.shard,
                    local_id: msg.local_id,
                    sort_seq: msg.sort_seq,
                    create_time: msg.create_time,
                    local_type: msg.local_type,
                    kind: msg.kind,
                    is_self: msg.is_self,
                    sender_wxid: msg.sender_wxid,
                    sender_display: msg.sender_display,
                    text: msg.text,
                    quote_text: msg.quote_text,
                    detail_json: msg.detail_json,
                    media_status: msg.media_status,
                    attachment_id: None,
                };
                match catalog.upsert_message_tracked(source_id, conv_id, &nm, &mut matched_ids)? {
                    UpsertKind::Inserted => report.inserted += 1,
                    UpsertKind::Updated => report.updated += 1,
                    UpsertKind::Unchanged => report.unchanged += 1,
                }
            }
            report.conversations += 1;
            report.messages += message_count;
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

    let started_text = now_text();
    let status = if report.warnings.is_empty() {
        "ok"
    } else {
        "ok_with_warnings"
    };
    let _ = catalog.record_run(
        "外部导入",
        Some(source_id),
        "import_external",
        status,
        &started_text,
        &report,
        "",
    );
    report.seconds = started.elapsed().as_secs_f64();
    Ok(report)
}

fn parse_wxlink(
    path: &Path,
    fallback_conv: &str,
    options: &ExternalOptions,
) -> Result<ParsedExternal> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bundle = match ext.as_str() {
        "db" | "sqlite" | "sqlite3" => {
            let (meta, messages) = wxlink_archive::sqlite::read_sqlite_export_readonly(path)
                .map_err(|e| other(format!("读取 wxlink SQLite 快照失败: {e}")))?;
            wxlink_formats::ExportBundle {
                schema_version: meta.schema_version,
                meta,
                messages,
            }
        }
        "json" => wxlink_formats::read_json_bundle(path)
            .map_err(|e| other(format!("不是 wxlink JSON 导出: {e}")))?,
        "html" | "htm" => wxlink_formats::read_html_bundle(path)
            .map_err(|e| other(format!("不是 wxlink HTML 导出: {e}")))?,
        _ => {
            return Err(other(format!(
                "wxlink 导入只支持 .db/.json/.html/.htm: {}",
                path.display()
            )))
        }
    };
    let conversation = options
        .conversation
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            Some(bundle.meta.session_display.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some(bundle.meta.session_wxid.clone()).filter(|s| !s.is_empty()))
        })
        .unwrap_or_else(|| fallback_conv.to_string());
    let mut parsed = ParsedExternal {
        account: bundle.meta.own_wxid.clone(),
        kind: "wxlink_archive".into(),
        ..Default::default()
    };
    let list = parsed.conversations.entry(conversation).or_default();
    for rec in bundle.messages {
        list.push(external_from_record(rec));
    }
    Ok(parsed)
}

fn external_from_record(rec: ExportRecord) -> ExternalMessage {
    ExternalMessage {
        shard: rec.shard,
        local_id: rec.local_id,
        sort_seq: rec.sort_seq,
        create_time: rec.create_time,
        local_type: rec.local_type,
        kind: if rec.kind.is_empty() {
            "text".into()
        } else {
            rec.kind
        },
        is_self: rec.is_self,
        sender_wxid: rec.sender_wxid,
        sender_display: rec.sender_display,
        text: rec.text,
        quote_text: rec.quote_text.unwrap_or_default(),
        detail_json: serde_json::to_string(&rec.detail).unwrap_or_else(|_| "{}".into()),
        media_status: rec.media.map(|m| m.status).unwrap_or_default(),
    }
}

fn parse_generic_json(
    path: &Path,
    fallback_conv: &str,
    options: &ExternalOptions,
) -> Result<ParsedExternal> {
    // 解析完立即释放原始文本缓冲，避免处理期间原文 String 与 JSON DOM 同时驻留内存。
    let value: Value = {
        let text = fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| other(format!("JSON 解析失败: {e}")))?
    };
    let mut parsed = ParsedExternal {
        kind: "external_json".into(),
        ..Default::default()
    };
    let forced_conv = options
        .conversation
        .clone()
        .filter(|s| !s.trim().is_empty());
    let mut default_conv = forced_conv
        .clone()
        .unwrap_or_else(|| fallback_conv.to_string());

    // 按值把 messages / records 数组移出顶层 Object（其余顶层字段随即 drop），
    // 不做 arr.clone()，循环期间内存里只活一份消息 DOM；键优先级与原逻辑一致。
    let messages = match value {
        Value::Object(mut obj) => {
            if let Some(meta) = obj.get("meta").and_then(Value::as_object) {
                if parsed.account.is_empty() {
                    parsed.account = first_str_value(meta, &["own_wxid", "account"]);
                }
                if let Some(display) = meta
                    .get("session_display")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    default_conv = display.to_string();
                }
            }
            if parsed.account.is_empty() {
                parsed.account = first_str_value(&obj, &["account", "own_wxid"]);
            }
            let conv = first_str_value(&obj, &["conversation", "title", "chat", "session"]);
            if !conv.is_empty() {
                default_conv = conv;
            }
            let array_key = if obj.get("messages").is_some_and(Value::is_array) {
                "messages"
            } else if obj.get("records").is_some_and(Value::is_array) {
                "records"
            } else {
                return Err(other(
                    "通用 JSON 需要一个对象数组，或含 messages / records 数组的对象",
                ));
            };
            match obj.remove(array_key) {
                Some(Value::Array(arr)) => arr,
                _ => {
                    return Err(other(
                        "通用 JSON 需要一个对象数组，或含 messages / records 数组的对象",
                    ));
                }
            }
        }
        Value::Array(arr) => arr,
        _ => {
            return Err(other(
                "通用 JSON 需要一个对象数组，或含 messages / records 数组的对象",
            ));
        }
    };

    for (index, item) in messages.into_iter().enumerate() {
        let Some(obj) = item.as_object() else {
            parsed.skipped += 1;
            parsed
                .warnings
                .push(format!("第 {} 条不是对象，已跳过", index + 1));
            continue;
        };
        let from_msg = first_str_value(obj, &["conversation", "chat", "session"]);
        let conv = forced_conv.clone().unwrap_or_else(|| {
            if from_msg.trim().is_empty() {
                default_conv.clone()
            } else {
                from_msg
            }
        });
        let Some(msg) = message_from_json_object(&item) else {
            parsed.skipped += 1;
            parsed
                .warnings
                .push(format!("第 {} 条没有可用正文/时间，已跳过", index + 1));
            continue;
        };
        parsed.conversations.entry(conv).or_default().push(msg);
    }
    Ok(parsed)
}

fn first_str_value(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

fn first_value<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| obj.get(*key))
}

fn message_from_json_object(value: &Value) -> Option<ExternalMessage> {
    let obj = value.as_object()?;
    let text = first_str_value(obj, &["text", "content", "message", "body"]);
    let time_value = first_value(
        obj,
        &["create_time", "time", "timestamp", "datetime", "date"],
    )?;
    let create_time = parse_time_value(time_value)?;
    if text.is_empty() && create_time == 0 {
        return None;
    }
    let sender_display = first_str_value(obj, &["sender_display", "sender", "from", "author"]);
    let sender_wxid = first_str_value(obj, &["sender_wxid", "wxid", "from_wxid"]);
    let kind = {
        let raw = first_str_value(obj, &["kind", "type", "msg_type"]);
        if raw.is_empty() {
            "text".into()
        } else {
            raw.to_ascii_lowercase()
        }
    };
    let is_self = obj
        .get("is_self")
        .and_then(Value::as_bool)
        .unwrap_or(matches!(sender_display.as_str(), "我" | "me" | "self"));
    // detail_json 对外契约是 string map（site.rs 按 BTreeMap<String, String> 解析）：
    // 数字/布尔转字符串，null 与复杂类型跳过；字符串必须直取原值，不能 to_string 多包引号。
    let mut detail = BTreeMap::new();
    for key in ["file_name", "md5", "url", "path", "size"] {
        let Some(v) = obj.get(key) else {
            continue;
        };
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        detail.insert(key.to_string(), text);
    }
    Some(ExternalMessage {
        shard: first_str_value(obj, &["shard"]),
        local_id: first_str_value(obj, &["local_id", "id", "msg_id"]),
        sort_seq: obj
            .get("sort_seq")
            .and_then(Value::as_i64)
            .unwrap_or(create_time),
        create_time,
        local_type: obj.get("local_type").and_then(Value::as_i64).unwrap_or(0),
        kind,
        is_self,
        sender_wxid: if sender_wxid.is_empty() {
            sender_display.clone()
        } else {
            sender_wxid
        },
        sender_display,
        text,
        quote_text: first_str_value(obj, &["quote_text", "quote"]),
        detail_json: serde_json::to_string(&detail).unwrap_or_else(|_| "{}".into()),
        media_status: first_str_value(obj, &["media_status", "media"]),
    })
}

fn parse_csv_file(
    path: &Path,
    fallback_conv: &str,
    options: &ExternalOptions,
) -> Result<ParsedExternal> {
    let text = fs::read_to_string(path)?;
    let rows = parse_csv(&text);
    let Some(header) = rows.first() else {
        return Err(other("CSV 文件为空"));
    };
    let headers: Vec<String> = header
        .iter()
        .map(|h| h.trim_start_matches('\u{feff}').to_ascii_lowercase())
        .collect();
    let col = |keys: &[&str]| -> Option<usize> {
        headers.iter().position(|h| keys.iter().any(|k| h == k))
    };
    let i_time = col(&["create_time", "time", "timestamp", "datetime", "date"]);
    let i_sender = col(&["sender", "from", "sender_display", "author"]);
    let i_sender_wxid = col(&["sender_wxid", "wxid", "from_wxid"]);
    let i_text = col(&["text", "content", "message", "body"]);
    let i_kind = col(&["kind", "type", "msg_type"]);
    let i_quote = col(&["quote", "quote_text"]);
    let i_conv = col(&["conversation", "chat", "session"]);
    let i_self = col(&["is_self"]);
    let i_local_id = col(&["local_id", "id", "msg_id"]);
    let i_shard = col(&["shard"]);
    let mut parsed = ParsedExternal {
        kind: "external_csv".into(),
        ..Default::default()
    };
    let forced_conv = options
        .conversation
        .clone()
        .filter(|s| !s.trim().is_empty());
    let default_conv = forced_conv
        .clone()
        .unwrap_or_else(|| fallback_conv.to_string());
    for (index, row) in rows.iter().enumerate().skip(1) {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let get = |i: Option<usize>| -> String {
            i.and_then(|idx| row.get(idx))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let time_raw = get(i_time);
        let create_time = parse_time_value(&Value::String(time_raw)).unwrap_or(0);
        let text = get(i_text);
        if text.is_empty() && create_time == 0 {
            parsed.skipped += 1;
            parsed
                .warnings
                .push(format!("CSV 第 {} 行缺少正文/时间，已跳过", index + 1));
            continue;
        }
        let sender_display = get(i_sender);
        let sender_wxid = {
            let w = get(i_sender_wxid);
            if w.is_empty() {
                sender_display.clone()
            } else {
                w
            }
        };
        let kind = {
            let k = get(i_kind).to_ascii_lowercase();
            if k.is_empty() {
                "text".to_string()
            } else {
                k
            }
        };
        let is_self_raw = get(i_self);
        let is_self = is_self_raw.eq_ignore_ascii_case("true")
            || is_self_raw == "1"
            || matches!(sender_display.as_str(), "我" | "me" | "self");
        let conv = forced_conv
            .clone()
            .or_else(|| {
                let c = get(i_conv);
                (!c.is_empty()).then_some(c)
            })
            .unwrap_or_else(|| default_conv.clone());
        parsed
            .conversations
            .entry(conv)
            .or_default()
            .push(ExternalMessage {
                shard: get(i_shard),
                local_id: get(i_local_id),
                sort_seq: create_time,
                create_time,
                local_type: 0,
                kind,
                is_self,
                sender_wxid,
                sender_display,
                text,
                quote_text: get(i_quote),
                detail_json: "{}".into(),
                media_status: String::new(),
            });
    }
    Ok(parsed)
}

/// 极简 CSV 解析：支持双引号、转义引号、引号内逗号与换行。足够导入聊天记录表格。
fn parse_csv(input: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.is_empty() => in_quotes = true,
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn file_fingerprint(path: &Path) -> String {
    let meta = fs::metadata(path).ok();
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{len}:{modified}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Catalog, MessageQuery};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "wxlink-catalog-ext-{tag}-{}-{n}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn imports_generic_json_and_filters_by_kind_time_and_text() {
        let dir = temp_dir("json");
        let path = dir.join("external.json");
        fs::write(
            &path,
            r#"[
              {"time":"2026-01-01 10:00:00","sender":"张三","text":"你好，世界","kind":"text"},
              {"time":"2026-01-02 10:00:00","sender":"李四","text":"[图片]","kind":"image"},
              {"time":"2026-01-03 10:00:00","sender":"张三","text":"周末吃饭","kind":"text"}
            ]"#,
        )
        .unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let rep = import_file(
            &mut cat,
            &path,
            ImportFormat::Auto,
            &ExternalOptions {
                conversation: Some("外部群".into()),
                label: None,
            },
        )
        .unwrap();
        assert_eq!((rep.conversations, rep.messages), (1, 3));
        let all = cat
            .query_messages(&MessageQuery {
                conversation_id: Some(cat.list_conversations().unwrap()[0].id),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 3);
        let images = cat
            .query_messages(&MessageQuery {
                kinds: vec!["image".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].kind, "image");
        let searched = cat
            .query_messages(&MessageQuery {
                search: "周末".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].text, "周末吃饭");
        let after = cat
            .query_messages(&MessageQuery {
                after_time: Some(
                    parse_time_value(&Value::String("2026-01-02 00:00:00".into())).unwrap(),
                ),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(after.len(), 2);
        let sources = cat.list_sources().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].kind, "external_json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_csv_with_quotes_and_reimport_is_idempotent() {
        let dir = temp_dir("csv");
        let path = dir.join("chat.csv");
        fs::write(
            &path,
            "time,sender,text,kind\r\n2026-01-01 12:00:00,王五,\"你好，世界\",text\r\n2026-01-02 12:00:00,赵六,\"他说\"\"行\"\"\",text\r\n",
        )
        .unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        for _ in 0..2 {
            let rep = import_file(
                &mut cat,
                &path,
                ImportFormat::Auto,
                &ExternalOptions {
                    conversation: Some("CSV会话".into()),
                    label: None,
                },
            )
            .unwrap();
            assert_eq!((rep.conversations, rep.messages), (1, 2));
        }
        let msgs = cat.query_messages(&MessageQuery::default()).unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(msgs.iter().any(|m| m.text == "他说\"行\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_wxlink_export_bundle_json() {
        let dir = temp_dir("wxlink");
        let path = dir.join("export.json");
        let meta = wxlink_formats::ExportBundleMeta {
            schema_version: 2,
            session_wxid: "wxid_demo".into(),
            session_display: "示例会话".into(),
            own_wxid: "wxid_me".into(),
            exported_at: "2026-01-01 10:00:00".into(),
            ..Default::default()
        };
        let record = ExportRecord {
            shard: "message_0.db".into(),
            local_id: "7".into(),
            sort_seq: 7,
            create_time: 100,
            time_text: "1970-01-01 00:01:40".into(),
            local_type: 1,
            kind: "text".into(),
            is_self: false,
            sender_id: "2".into(),
            sender_wxid: "wxid_peer".into(),
            sender_display: "朋友".into(),
            text: "来自 wxlink 导出".into(),
            quote_text: None,
            detail: Default::default(),
            media: None,
            error: None,
        };
        let bundle = wxlink_formats::ExportBundle {
            schema_version: 2,
            meta,
            messages: vec![record],
        };
        fs::write(&path, serde_json::to_string(&bundle).unwrap()).unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let rep = import_file(
            &mut cat,
            &path,
            ImportFormat::Auto,
            &ExternalOptions::default(),
        )
        .unwrap();
        assert_eq!(rep.kind, "wxlink_archive");
        assert_eq!((rep.conversations, rep.messages), (1, 1));
        let convs = cat.list_conversations().unwrap();
        assert_eq!(convs[0].display_name, "示例会话");
        assert_eq!(convs[0].source_kind, "wxlink_archive");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_import_keeps_old_rows_and_explicit_replace_rebuilds_source() {
        let dir = temp_dir("merge-vs-replace");
        let path = dir.join("partial.json");
        fs::write(
            &path,
            r#"[
              {"time":1700000001,"sender":"甲","text":"A-旧消息"},
              {"time":1700000002,"sender":"乙","text":"B-重叠消息"}
            ]"#,
        )
        .unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let opt = ExternalOptions {
            conversation: Some("部分导出".into()),
            label: None,
        };
        let r1 = import_file(&mut cat, &path, ImportFormat::Auto, &opt).unwrap();
        assert_eq!(r1.inserted, 2);
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            2
        );

        // 同路径只导出最近一部分：默认合并保留 A，重叠的 B 不重复，新 C 入库。
        fs::write(
            &path,
            r#"[
              {"time":1700000002,"sender":"乙","text":"B-重叠消息"},
              {"time":1700000003,"sender":"丙","text":"C-新消息"}
            ]"#,
        )
        .unwrap();
        let r2 = import_file(&mut cat, &path, ImportFormat::Auto, &opt).unwrap();
        assert_eq!((r2.inserted, r2.unchanged), (1, 1), "{r2:?}");
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            3
        );

        // 用户明确 --mode replace 时才重建该来源。
        fs::write(
            &path,
            r#"[{"time":1700000003,"sender":"丙","text":"C-新消息"}]"#,
        )
        .unwrap();
        let r3 =
            import_file_with_mode(&mut cat, &path, ImportFormat::Auto, &opt, SyncMode::Replace)
                .unwrap();
        assert_eq!(r3.mode, SyncMode::Replace);
        let left = cat.query_messages(&MessageQuery::default()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].text, "C-新消息");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_same_second_messages_stay_distinct_and_reimport_dedups() {
        let dir = temp_dir("same-second");
        let path = dir.join("dup.json");
        fs::write(
            &path,
            r#"[
              {"time":1700000001,"sender":"张三","text":"OK"},
              {"time":1700000001,"sender":"张三","text":"OK"}
            ]"#,
        )
        .unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let opt = ExternalOptions::default();
        let r1 = import_file(&mut cat, &path, ImportFormat::Auto, &opt).unwrap();
        assert_eq!(r1.inserted, 2);
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            2
        );

        let r2 = import_file(&mut cat, &path, ImportFormat::Auto, &opt).unwrap();
        assert_eq!((r2.inserted, r2.unchanged), (0, 2), "{r2:?}");
        assert_eq!(
            cat.query_messages(&MessageQuery::default()).unwrap().len(),
            2
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detail_json_is_string_map_for_numeric_size_and_null_path() {
        let raw = serde_json::json!({
            "time": 1_700_000_001i64,
            "text": "文件与图片",
            "file_name": "photo.png",
            "size": 1024,
            "path": null,
            "url": "https://example.invalid/a.png",
            "md5": { "unexpected": true }
        });
        let unit = message_from_json_object(&raw).expect("msg from json");
        let unit_map: BTreeMap<String, String> =
            serde_json::from_str(&unit.detail_json).expect("string map");
        assert_eq!(unit_map.get("size").map(String::as_str), Some("1024"));
        assert_eq!(
            unit_map.get("file_name").map(String::as_str),
            Some("photo.png")
        );
        assert!(!unit_map.contains_key("path"));
        assert!(!unit_map.contains_key("md5"));

        let dir = temp_dir("detail-string-map");
        let path = dir.join("generic.json");
        fs::write(&path, serde_json::to_string(&vec![raw]).unwrap()).unwrap();
        let mut cat = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        let rep = import_file(
            &mut cat,
            &path,
            ImportFormat::Auto,
            &ExternalOptions::default(),
        )
        .unwrap();
        assert_eq!(rep.messages, 1);
        let rows = cat.query_messages(&MessageQuery::default()).unwrap();
        let parsed: BTreeMap<String, String> =
            serde_json::from_str(&rows[0].detail_json).expect("db detail string map");
        assert_eq!(parsed.get("size").map(String::as_str), Some("1024"));
        assert_eq!(
            parsed.get("file_name").map(String::as_str),
            Some("photo.png")
        );
        assert_eq!(
            parsed.get("url").map(String::as_str),
            Some("https://example.invalid/a.png")
        );
        assert!(!parsed.contains_key("path"));
        assert!(rows[0].detail_json.contains("\"size\":\"1024\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_generic_json_keeps_key_priority_and_error_contract() {
        let dir = temp_dir("json-contract");
        let path = dir.join("in.json");

        fs::write(
            &path,
            r#"{"messages":[{"text":"m","time":1700000001}],"records":[{"text":"r","time":1700000002}]}"#,
        )
        .unwrap();
        let p1 = parse_generic_json(&path, "兜底", &ExternalOptions::default()).unwrap();
        let list1 = p1.conversations.values().next().unwrap();
        assert_eq!(list1.len(), 1);
        assert_eq!(list1[0].text, "m");

        fs::write(
            &path,
            r#"{"messages":"bad","records":[{"text":"r","time":1700000002}],"meta":{"own_wxid":"wxid_a","session_display":"会话A"}}"#,
        )
        .unwrap();
        let p2 = parse_generic_json(&path, "兜底", &ExternalOptions::default()).unwrap();
        assert_eq!(p2.account, "wxid_a");
        let list2 = p2.conversations.get("会话A").expect("session_display key");
        assert_eq!(list2[0].text, "r");

        for bad in [r#"{"foo":1}"#, r#"123"#, r#"{"messages":"x"}"#] {
            fs::write(&path, bad).unwrap();
            let err = parse_generic_json(&path, "兜底", &ExternalOptions::default()).unwrap_err();
            assert_eq!(
                err.to_string(),
                "通用 JSON 需要一个对象数组，或含 messages / records 数组的对象"
            );
        }

        fs::write(&path, "{not json").unwrap();
        let err = parse_generic_json(&path, "兜底", &ExternalOptions::default()).unwrap_err();
        assert!(err.to_string().starts_with("JSON 解析失败: "));
        let _ = fs::remove_dir_all(&dir);
    }
}
