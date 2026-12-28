//! 离线 Catalog 工具：直接只读本地档案库，不经过 engine，也不接触微信进程。
//!
//! 实时查询走 `engine_client`，这里的四个 `wx_catalog_*` 是例外但不是“绕过 engine
//! 去注入”：它们只打开已经建好的 SQLite 档案库，不加载 payload、不取密钥、不读微信
//! 数据库。因此微信关闭、engine 未启动时也能检索多年积累的本地记录。
//!
//! 路径优先级：显式 `db_path` > `WXLINK_CATALOG_DB` > WxLink 数据目录下的
//! `catalog/catalog.sqlite`。只打开已存在的库；路径写错直接报错，不创建空库或目录。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use wxlink_catalog::{parse_time_value, Catalog, MessageOrder, MessageQuery, MessageView};
use wxlink_ipc::ErrorInfo;

use crate::content::{error_to_content, ok_to_content};

const INVALID_PARAMS: i32 = -32602;

const DEFAULT_CONVERSATIONS_LIMIT: usize = 100;
const MAX_CONVERSATIONS_LIMIT: usize = 1000;
const DEFAULT_SEARCH_LIMIT: usize = 50;
const MAX_MESSAGES_LIMIT: usize = 500;
const DEFAULT_TIMELINE_LIMIT: usize = 100;

enum Request {
    Conversations(ConversationsRequest),
    Search(SearchRequest),
    Timeline(TimelineRequest),
    Stats(StatsRequest),
}

struct ConversationsRequest {
    db_path: Option<PathBuf>,
    search: Option<String>,
    source_id: Option<i64>,
    limit: usize,
    offset: usize,
}

struct SearchRequest {
    db_path: Option<PathBuf>,
    query: String,
    conversation_id: Option<i64>,
    source_id: Option<i64>,
    kinds: Vec<String>,
    after_time: Option<i64>,
    before_time: Option<i64>,
    limit: usize,
    offset: usize,
}

struct TimelineRequest {
    db_path: Option<PathBuf>,
    conversation_id: i64,
    kinds: Vec<String>,
    after_time: Option<i64>,
    before_time: Option<i64>,
    order: MessageOrder,
    limit: usize,
    offset: usize,
}

struct StatsRequest {
    db_path: Option<PathBuf>,
}

struct MessageFilters {
    db_path: Option<PathBuf>,
    conversation_id: Option<i64>,
    source_id: Option<i64>,
    kinds: Vec<String>,
    after_time: Option<i64>,
    before_time: Option<i64>,
}

struct ToolFailure {
    code: &'static str,
    message: String,
}

impl ToolFailure {
    fn query(error: impl std::fmt::Display) -> Self {
        Self {
            code: "catalog_query_failed",
            message: format!("读取档案库失败：{error}"),
        }
    }
}

pub fn call(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    if !args.is_object() {
        return Err((INVALID_PARAMS, "arguments 必须是 JSON 对象".into()));
    }
    let request = match name {
        "wx_catalog_conversations" => {
            Request::Conversations(parse_conversations(args).map_err(rpc)?)
        }
        "wx_catalog_search" => Request::Search(parse_search(args).map_err(rpc)?),
        "wx_catalog_timeline" => Request::Timeline(parse_timeline(args).map_err(rpc)?),
        "wx_catalog_stats" => Request::Stats(parse_stats(args).map_err(rpc)?),
        other => return Err((INVALID_PARAMS, format!("未知工具: {other}"))),
    };
    Ok(execute(request))
}

fn rpc(message: String) -> (i32, String) {
    (INVALID_PARAMS, message)
}

fn execute(request: Request) -> Value {
    let result = match request {
        Request::Conversations(req) => run_conversations(req),
        Request::Search(req) => run_search(req),
        Request::Timeline(req) => run_timeline(req),
        Request::Stats(req) => run_stats(req),
    };
    match result {
        Ok(value) => ok_to_content(&value),
        Err(failure) => error_to_content(&ErrorInfo::new(failure.code, failure.message)),
    }
}

fn run_conversations(req: ConversationsRequest) -> Result<Value, ToolFailure> {
    let (catalog, db_path) = open_catalog(req.db_path)?;
    let (page, total) = catalog
        .query_conversations_page(req.source_id, req.search.as_deref(), req.limit, req.offset)
        .map_err(ToolFailure::query)?;
    let returned = page.len();
    let has_more = req
        .offset
        .checked_add(returned)
        .is_some_and(|end| end < total);
    Ok(json!({
        "ok": true,
        "read_only": true,
        "db_path": db_path,
        "total": total,
        "returned": returned,
        "limit": req.limit,
        "offset": req.offset,
        "has_more": has_more,
        "conversations": page,
    }))
}

fn run_search(req: SearchRequest) -> Result<Value, ToolFailure> {
    let (catalog, db_path) = open_catalog(req.db_path)?;
    let query = MessageQuery {
        conversation_id: req.conversation_id,
        source_id: req.source_id,
        search: req.query.clone(),
        kinds: req.kinds,
        after_time: req.after_time,
        before_time: req.before_time,
        // 多取一条只用于判断 has_more；返回前会截掉，不会泄漏给调用方。
        limit: req.limit + 1,
        offset: req.offset,
        order: MessageOrder::Desc,
    };
    let mut messages = catalog.query_messages(&query).map_err(ToolFailure::query)?;
    let has_more = messages.len() > req.limit;
    messages.truncate(req.limit);
    Ok(json!({
        "ok": true,
        "read_only": true,
        "db_path": db_path,
        "query": req.query,
        "returned": messages.len(),
        "limit": req.limit,
        "offset": req.offset,
        "has_more": has_more,
        "order": "desc",
        "messages": messages,
    }))
}

fn run_timeline(req: TimelineRequest) -> Result<Value, ToolFailure> {
    let (catalog, db_path) = open_catalog(req.db_path)?;
    let exists = catalog
        .has_conversation(req.conversation_id)
        .map_err(ToolFailure::query)?;
    if !exists {
        return Err(ToolFailure {
            code: "conversation_not_found",
            message: format!(
                "档案库里没有 conversation_id={} 的有消息会话；先调 wx_catalog_conversations 确认编号",
                req.conversation_id
            ),
        });
    }
    let query = MessageQuery {
        conversation_id: Some(req.conversation_id),
        source_id: None,
        search: String::new(),
        kinds: req.kinds,
        after_time: req.after_time,
        before_time: req.before_time,
        limit: req.limit + 1,
        offset: req.offset,
        order: req.order,
    };
    let mut messages: Vec<MessageView> =
        catalog.query_messages(&query).map_err(ToolFailure::query)?;
    let has_more = messages.len() > req.limit;
    messages.truncate(req.limit);
    let order = match req.order {
        MessageOrder::Asc => "asc",
        MessageOrder::Desc => "desc",
    };
    Ok(json!({
        "ok": true,
        "read_only": true,
        "db_path": db_path,
        "conversation_id": req.conversation_id,
        "returned": messages.len(),
        "limit": req.limit,
        "offset": req.offset,
        "has_more": has_more,
        "order": order,
        "messages": messages,
    }))
}

fn run_stats(req: StatsRequest) -> Result<Value, ToolFailure> {
    let (catalog, db_path) = open_catalog(req.db_path)?;
    let stats = catalog.stats().map_err(ToolFailure::query)?;
    let range = catalog.message_time_range().map_err(ToolFailure::query)?;
    let kinds = catalog.message_kind_counts().map_err(ToolFailure::query)?;
    let by_source = catalog.list_sources().map_err(ToolFailure::query)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "db_path": db_path,
        "sources": stats.sources,
        "conversations": stats.conversations,
        "messages": stats.messages,
        "attachments": stats.attachments,
        "attachment_bytes": stats.attachment_bytes,
        "first_message_time": range.first_message_time,
        "first_message_time_text": range.first_message_time_text,
        "last_message_time": range.last_message_time,
        "last_message_time_text": range.last_message_time_text,
        "message_kinds": kinds,
        "by_source": by_source,
    }))
}

fn open_catalog(explicit: Option<PathBuf>) -> Result<(Catalog, String), ToolFailure> {
    let path = resolve_db_path(explicit).map_err(|message| ToolFailure {
        code: "catalog_unavailable",
        message,
    })?;
    let shown = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
    let catalog = Catalog::open_read_only(&path).map_err(|error| {
        let message = error.to_string();
        let code = if message.contains("不是 WxLink")
            || message.contains("schema_version")
            || message.contains("not a database")
            || message.contains("malformed")
        {
            "catalog_invalid"
        } else {
            "catalog_unavailable"
        };
        ToolFailure { code, message }
    })?;
    Ok((catalog, shown.display().to_string()))
}

fn resolve_db_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(value) = std::env::var_os("WXLINK_CATALOG_DB") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    let (_, root) = wxlink_paths::resolve(None).map_err(|error| {
        format!("无法确定 WxLink 数据目录：{error}；请传 db_path 或设置 WXLINK_CATALOG_DB")
    })?;
    Ok(root.join("catalog").join("catalog.sqlite"))
}

fn present<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.as_object()?.get(key).filter(|value| !value.is_null())
}

fn required_string(args: &Value, key: &str) -> Result<String, String> {
    match present(args, key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("参数 {key:?} 必须是字符串")),
        None => Err(format!("缺少必填参数 {key:?}")),
    }
}

fn optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match present(args, key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("参数 {key:?} 必须是字符串")),
    }
}

fn parse_db_path(args: &Value) -> Result<Option<PathBuf>, String> {
    match optional_string(args, "db_path")? {
        Some(raw) if raw.trim().is_empty() => Err("参数 \"db_path\" 不能为空".into()),
        Some(raw) => Ok(Some(PathBuf::from(raw))),
        None => Ok(None),
    }
}

fn optional_bounded_integer(
    args: &Value,
    key: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, String> {
    let Some(value) = present(args, key) else {
        return Ok(None);
    };
    let Some(number) = value.as_u64() else {
        return Err(format!("参数 {key:?} 必须是整数"));
    };
    if number < min || number > max {
        return Err(format!("参数 {key:?} 必须在 {min}..={max} 之间"));
    }
    Ok(Some(number))
}

fn parse_limit(args: &Value, default: usize, max: usize) -> Result<usize, String> {
    match optional_bounded_integer(args, "limit", 1, max as u64)? {
        Some(value) => {
            usize::try_from(value).map_err(|_| "参数 \"limit\" 超出平台整数范围".to_string())
        }
        None => Ok(default),
    }
}

fn parse_offset(args: &Value) -> Result<usize, String> {
    match optional_bounded_integer(args, "offset", 0, i64::MAX as u64)? {
        Some(value) => {
            usize::try_from(value).map_err(|_| "参数 \"offset\" 超出平台整数范围".to_string())
        }
        None => Ok(0),
    }
}

fn parse_optional_id(args: &Value, key: &str) -> Result<Option<i64>, String> {
    let Some(value) = optional_bounded_integer(args, key, 1, i64::MAX as u64)? else {
        return Ok(None);
    };
    i64::try_from(value)
        .map(Some)
        .map_err(|_| format!("参数 {key:?} 超出整数范围"))
}

fn parse_kinds(args: &Value) -> Result<Vec<String>, String> {
    let Some(value) = present(args, "kinds") else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("参数 \"kinds\" 必须是字符串数组".into());
    };
    let mut kinds = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(kind) = item.as_str() else {
            return Err(format!("参数 \"kinds\" 的第 {} 项必须是字符串", index + 1));
        };
        let kind = kind.trim();
        if kind.is_empty() {
            return Err(format!("参数 \"kinds\" 的第 {} 项不能为空", index + 1));
        }
        kinds.push(kind.to_ascii_lowercase());
    }
    Ok(kinds)
}

fn parse_time(args: &Value, key: &str) -> Result<Option<i64>, String> {
    let Some(value) = present(args, key) else {
        return Ok(None);
    };
    let parsed = match value {
        Value::String(raw) => {
            let raw = raw.trim();
            if raw.is_empty() {
                None
            } else {
                parse_time_value(&Value::String(raw.to_string()))
            }
        }
        Value::Number(number) => number.as_i64(),
        _ => None,
    };
    parsed.map(Some).ok_or_else(|| {
        format!("参数 {key:?} 时间格式不对（支持 Unix 秒整数、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS）")
    })
}

fn parse_days(args: &Value) -> Result<Option<i64>, String> {
    let Some(value) = optional_bounded_integer(args, "days", 1, i64::MAX as u64)? else {
        return Ok(None);
    };
    i64::try_from(value)
        .map(Some)
        .map_err(|_| "参数 \"days\" 超出整数范围".to_string())
}

fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `days` 和 `after_time` 同时给出时取更近的那个下界，避免两者互相覆盖。
fn effective_after(after_time: Option<i64>, days: Option<i64>) -> Option<i64> {
    let by_days = days.map(|days| now_unix_seconds().saturating_sub(days.saturating_mul(86_400)));
    match (by_days, after_time) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, after) => after,
    }
}

fn parse_conversations(args: &Value) -> Result<ConversationsRequest, String> {
    let search = optional_string(args, "search")?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Ok(ConversationsRequest {
        db_path: parse_db_path(args)?,
        search,
        source_id: parse_optional_id(args, "source_id")?,
        limit: parse_limit(args, DEFAULT_CONVERSATIONS_LIMIT, MAX_CONVERSATIONS_LIMIT)?,
        offset: parse_offset(args)?,
    })
}

fn parse_message_filters(args: &Value) -> Result<MessageFilters, String> {
    Ok(MessageFilters {
        db_path: parse_db_path(args)?,
        conversation_id: parse_optional_id(args, "conversation_id")?,
        source_id: parse_optional_id(args, "source_id")?,
        kinds: parse_kinds(args)?,
        after_time: effective_after(parse_time(args, "after_time")?, parse_days(args)?),
        before_time: parse_time(args, "before_time")?,
    })
}

fn parse_search(args: &Value) -> Result<SearchRequest, String> {
    let raw = required_string(args, "query")?;
    let query = raw.trim().to_string();
    if query.is_empty() {
        return Err("参数 \"query\" 不能为空".into());
    }
    let filters = parse_message_filters(args)?;
    Ok(SearchRequest {
        db_path: filters.db_path,
        query,
        conversation_id: filters.conversation_id,
        source_id: filters.source_id,
        kinds: filters.kinds,
        after_time: filters.after_time,
        before_time: filters.before_time,
        limit: parse_limit(args, DEFAULT_SEARCH_LIMIT, MAX_MESSAGES_LIMIT)?,
        offset: parse_offset(args)?,
    })
}

fn parse_timeline(args: &Value) -> Result<TimelineRequest, String> {
    let conversation_id = parse_optional_id(args, "conversation_id")?
        .ok_or_else(|| "缺少必填参数 \"conversation_id\"（正整数）".to_string())?;
    let order = match optional_string(args, "order")? {
        None => MessageOrder::Asc,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "asc" => MessageOrder::Asc,
            "desc" => MessageOrder::Desc,
            _ => return Err("参数 \"order\" 只能是 \"asc\" 或 \"desc\"".into()),
        },
    };
    Ok(TimelineRequest {
        db_path: parse_db_path(args)?,
        conversation_id,
        kinds: parse_kinds(args)?,
        after_time: effective_after(parse_time(args, "after_time")?, parse_days(args)?),
        before_time: parse_time(args, "before_time")?,
        order,
        limit: parse_limit(args, DEFAULT_TIMELINE_LIMIT, MAX_MESSAGES_LIMIT)?,
        offset: parse_offset(args)?,
    })
}

fn parse_stats(args: &Value) -> Result<StatsRequest, String> {
    Ok(StatsRequest {
        db_path: parse_db_path(args)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use wxlink_catalog::external::{import_file, ExternalOptions, ImportFormat};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
        db: PathBuf,
        first_source: i64,
        second_source: i64,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-mcp-catalog-test-{tag}-{}-{nonce}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let db = dir.join("catalog.sqlite");
            let first = dir.join("history-a.json");
            let second = dir.join("history-b.json");
            fs::write(
                &first,
                json!([
                    {"conversation":"老友","time":1_690_000_000_i64,"sender":"小满","text":"跨年旧消息 Alpha","kind":"text"},
                    {"conversation":"老友","time":1_710_000_000_i64,"sender":"我","text":"春天的约定","kind":"text"},
                    {"conversation":"老友","time":1_720_000_000_i64,"sender":"小满","text":"夏天的照片","kind":"image"},
                    {"conversation":"家庭群","time":1_730_000_000_i64,"sender":"阿青","text":"Alpha 在群里","kind":"text"},
                    {"conversation":"家庭群","time":1_740_000_000_i64,"sender":"阿青","text":"年终文件","kind":"file"}
                ])
                .to_string(),
            )
            .unwrap();
            fs::write(
                &second,
                json!([
                    {"conversation":"旧同事","time":1_700_000_000_i64,"sender":"老王","text":"旧手机的 alpha","kind":"text"}
                ])
                .to_string(),
            )
            .unwrap();
            let mut catalog = Catalog::open(&db).unwrap();
            let first_report = import_file(
                &mut catalog,
                &first,
                ImportFormat::Json,
                &ExternalOptions {
                    conversation: None,
                    label: Some("电脑导出".into()),
                },
            )
            .unwrap();
            let second_report = import_file(
                &mut catalog,
                &second,
                ImportFormat::Json,
                &ExternalOptions {
                    conversation: None,
                    label: Some("旧手机".into()),
                },
            )
            .unwrap();
            drop(catalog);
            Self {
                dir,
                db,
                first_source: first_report.source_id,
                second_source: second_report.source_id,
            }
        }

        fn db(&self) -> String {
            self.db.display().to_string()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn inner(response: &Value) -> Value {
        assert_eq!(response["isError"], false, "工具返回失败: {response}");
        serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn failure(response: &Value) -> Value {
        assert_eq!(response["isError"], true, "工具本应失败: {response}");
        serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn call_ok(name: &str, args: Value) -> Value {
        inner(&call(name, &args).unwrap())
    }

    fn conversations(fx: &Fixture, mut args: Value) -> Value {
        args["db_path"] = json!(fx.db());
        call_ok("wx_catalog_conversations", args)
    }

    fn search(fx: &Fixture, mut args: Value) -> Value {
        args["db_path"] = json!(fx.db());
        call_ok("wx_catalog_search", args)
    }

    fn timeline(fx: &Fixture, mut args: Value) -> Value {
        args["db_path"] = json!(fx.db());
        call_ok("wx_catalog_timeline", args)
    }

    fn texts(page: &Value) -> Vec<&str> {
        page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["text"].as_str().unwrap())
            .collect()
    }

    fn conversation_id(fx: &Fixture, name: &str) -> i64 {
        conversations(fx, json!({}))["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|conversation| conversation["display_name"] == name)
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    fn snapshot_dir(dir: &Path) -> (Vec<std::ffi::OsString>, Vec<u8>) {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        (names, fs::read(dir.join("catalog.sqlite")).unwrap())
    }

    #[test]
    fn four_tools_read_offline_without_engine_and_leave_archive_untouched() {
        let fx = Fixture::new("offline");
        let before = snapshot_dir(&fx.dir);

        let stats = call_ok("wx_catalog_stats", json!({"db_path": fx.db()}));
        assert_eq!(
            (
                stats["sources"].as_i64(),
                stats["conversations"].as_i64(),
                stats["messages"].as_i64(),
                stats["attachments"].as_i64(),
                stats["attachment_bytes"].as_i64(),
            ),
            (Some(2), Some(3), Some(6), Some(0), Some(0))
        );
        assert_eq!(stats["read_only"], true);
        assert_eq!(stats["ok"], true);
        assert_eq!(stats["first_message_time"], 1_690_000_000_i64);
        assert_eq!(stats["last_message_time"], 1_740_000_000_i64);

        let list = conversations(&fx, json!({}));
        assert_eq!(list["total"], 3);
        assert_eq!(list["returned"], 3);
        assert_eq!(list["has_more"], false);
        assert_eq!(
            list["conversations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["display_name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["家庭群", "老友", "旧同事"]
        );
        let hit = search(&fx, json!({"query": "alpha"}));
        assert_eq!(hit["messages"].as_array().unwrap().len(), 3);
        let old_friend = conversation_id(&fx, "老友");
        let ordered = timeline(&fx, json!({"conversation_id": old_friend}));
        assert_eq!(ordered["messages"].as_array().unwrap().len(), 3);
        // 走真正的 MCP 路由再验一次：测试版 EngineClient 固定离线，成功即证明
        // 这些工具没有被误转发给 engine。
        let routed =
            crate::impl_tools::call("wx_catalog_stats", &json!({"db_path": fx.db()})).unwrap();
        assert_eq!(inner(&routed)["messages"], 6);

        let after = snapshot_dir(&fx.dir);
        assert_eq!(before.0, after.0, "四个工具不能创建或删除任何文件");
        assert_eq!(before.1, after.1, "档案库字节不能变化");
        assert!(!fx.dir.join("catalog.sqlite-wal").exists());
        assert!(!fx.dir.join("catalog.sqlite-shm").exists());
    }

    #[test]
    fn stats_reports_coverage_kind_distribution_and_sources() {
        let fx = Fixture::new("stats");
        let stats = call_ok("wx_catalog_stats", json!({"db_path": fx.db()}));
        assert_eq!(
            stats["message_kinds"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| {
                    (
                        entry["kind"].as_str().unwrap(),
                        entry["messages"].as_i64().unwrap(),
                    )
                })
                .collect::<Vec<_>>(),
            vec![("text", 4), ("file", 1), ("image", 1)]
        );
        let sources = stats["by_source"].as_array().unwrap();
        assert_eq!(sources.len(), 2);
        let first = sources
            .iter()
            .find(|source| source["id"] == fx.first_source)
            .unwrap();
        let second = sources
            .iter()
            .find(|source| source["id"] == fx.second_source)
            .unwrap();
        assert_eq!(first["label"], "电脑导出");
        assert_eq!(
            (first["conversations"].as_i64(), first["messages"].as_i64()),
            (Some(2), Some(5))
        );
        assert_eq!(second["label"], "旧手机");
        assert_eq!(
            (
                second["conversations"].as_i64(),
                second["messages"].as_i64()
            ),
            (Some(1), Some(1))
        );
    }

    #[test]
    fn conversations_filters_by_text_source_and_paginates() {
        let fx = Fixture::new("conversations");
        let by_name = conversations(&fx, json!({"search": "老友"}));
        assert_eq!(by_name["total"], 1);
        assert_eq!(by_name["conversations"][0]["display_name"], "老友");

        // 搜索也覆盖来源标签，方便从不同设备/账号的导入里定位会话。
        let by_label = conversations(&fx, json!({"search": "旧手机"}));
        assert_eq!(by_label["total"], 1);
        assert_eq!(by_label["conversations"][0]["display_name"], "旧同事");

        let by_source = conversations(&fx, json!({"source_id": fx.second_source}));
        assert_eq!(by_source["total"], 1);
        assert_eq!(by_source["conversations"][0]["source_id"], fx.second_source);

        let page = conversations(&fx, json!({"limit": 1, "offset": 1}));
        assert_eq!(page["total"], 3);
        assert_eq!(page["returned"], 1);
        assert_eq!(page["limit"], 1);
        assert_eq!(page["offset"], 1);
        assert_eq!(page["has_more"], true);
        assert_eq!(page["conversations"][0]["display_name"], "老友");

        let tail = conversations(&fx, json!({"limit": 1, "offset": 2}));
        assert_eq!(tail["returned"], 1);
        assert_eq!(tail["has_more"], false);
        assert_eq!(tail["conversations"][0]["display_name"], "旧同事");

        let beyond = conversations(&fx, json!({"offset": 99}));
        assert_eq!(beyond["returned"], 0);
        assert_eq!(beyond["has_more"], false);
    }

    #[test]
    fn search_matches_case_insensitive_and_returns_newest_first() {
        let fx = Fixture::new("search");
        // 纯空白以外的关键字才查询；大小写不敏感覆盖正文、发送人、引用和会话名。
        let page = search(&fx, json!({"query": "  alpha  "}));
        assert_eq!(page["query"], "alpha");
        assert_eq!(page["order"], "desc");
        assert_eq!(page["returned"], 3);
        assert_eq!(page["has_more"], false);
        assert_eq!(
            texts(&page),
            vec!["Alpha 在群里", "旧手机的 alpha", "跨年旧消息 Alpha"]
        );
        let sender = search(&fx, json!({"query": "小满", "limit": 10}));
        assert_eq!(texts(&sender), vec!["夏天的照片", "跨年旧消息 Alpha"]);
        let by_conversation_name = search(&fx, json!({"query": "老友"}));
        assert_eq!(by_conversation_name["returned"], 3);
    }

    #[test]
    fn search_filters_by_conversation_source_kind_and_inclusive_time() {
        let fx = Fixture::new("search-filters");
        let old_friend = conversation_id(&fx, "老友");

        let scoped = search(
            &fx,
            json!({"query": "alpha", "conversation_id": old_friend}),
        );
        assert_eq!(texts(&scoped), vec!["跨年旧消息 Alpha"]);

        let sourced = search(
            &fx,
            json!({"query": "alpha", "source_id": fx.second_source}),
        );
        assert_eq!(texts(&sourced), vec!["旧手机的 alpha"]);

        let typed = search(&fx, json!({"query": "小满", "kinds": ["IMAGE"]}));
        assert_eq!(texts(&typed), vec!["夏天的照片"]);
        let none = search(&fx, json!({"query": "alpha", "kinds": ["image"]}));
        assert_eq!(none["returned"], 0);

        let after = search(
            &fx,
            json!({"query": "alpha", "after_time": 1_700_000_000_i64}),
        );
        assert_eq!(texts(&after), vec!["Alpha 在群里", "旧手机的 alpha"]);
        let before = search(
            &fx,
            json!({"query": "alpha", "before_time": 1_700_000_000_i64}),
        );
        assert_eq!(texts(&before), vec!["旧手机的 alpha", "跨年旧消息 Alpha"]);

        let after_text = search(&fx, json!({"query": "alpha", "after_time": "2023-01-01"}));
        assert_eq!(after_text["returned"], 3);
        let before_text = search(&fx, json!({"query": "alpha", "before_time": "2030-01-01"}));
        assert_eq!(before_text["returned"], 3);
    }

    #[test]
    fn search_paginates_with_exact_has_more() {
        let fx = Fixture::new("search-pages");
        let first = search(&fx, json!({"query": "alpha", "limit": 1}));
        assert_eq!(first["returned"], 1);
        assert_eq!(first["has_more"], true);
        assert_eq!(texts(&first), vec!["Alpha 在群里"]);

        let second = search(&fx, json!({"query": "alpha", "limit": 1, "offset": 1}));
        assert_eq!(second["has_more"], true);
        assert_eq!(texts(&second), vec!["旧手机的 alpha"]);

        let third = search(&fx, json!({"query": "alpha", "limit": 1, "offset": 2}));
        assert_eq!(third["has_more"], false);
        assert_eq!(texts(&third), vec!["跨年旧消息 Alpha"]);

        let beyond = search(&fx, json!({"query": "alpha", "offset": 3}));
        assert_eq!(beyond["returned"], 0);
        assert_eq!(beyond["has_more"], false);
    }

    #[test]
    fn timeline_reads_one_conversation_in_requested_order_with_filters() {
        let fx = Fixture::new("timeline");
        let old_friend = conversation_id(&fx, "老友");

        let asc = timeline(&fx, json!({"conversation_id": old_friend}));
        assert_eq!(asc["order"], "asc");
        assert_eq!(asc["has_more"], false);
        assert_eq!(
            texts(&asc),
            vec!["跨年旧消息 Alpha", "春天的约定", "夏天的照片"]
        );
        let desc = timeline(&fx, json!({"conversation_id": old_friend, "order": "desc"}));
        assert_eq!(
            texts(&desc),
            vec!["夏天的照片", "春天的约定", "跨年旧消息 Alpha"]
        );

        let middle = timeline(
            &fx,
            json!({"conversation_id": old_friend, "limit": 1, "offset": 1}),
        );
        assert_eq!(texts(&middle), vec!["春天的约定"]);
        assert_eq!(middle["has_more"], true);

        let images = timeline(
            &fx,
            json!({"conversation_id": old_friend, "kinds": ["image"]}),
        );
        assert_eq!(texts(&images), vec!["夏天的照片"]);

        let window = timeline(
            &fx,
            json!({
                "conversation_id": old_friend,
                "after_time": 1_700_000_000_i64,
                "before_time": 1_720_000_000_i64
            }),
        );
        assert_eq!(texts(&window), vec!["春天的约定", "夏天的照片"]);

        // 同一秒顺序稳定；倒序是正序的逆序，不会漏条或重复。
        let reverse: Vec<&str> = texts(&asc).into_iter().rev().collect();
        assert_eq!(texts(&desc), reverse);
    }

    #[test]
    fn recent_days_filter_works_for_search_and_timeline() {
        let fx = Fixture::new("days");
        let now = now_unix_seconds();
        let recent = fx.dir.join("recent.json");
        fs::write(
            &recent,
            json!([
                {"conversation":"保鲜测试","time":now - 2 * 86_400,"sender":"甲","text":"近期的保鲜期消息","kind":"text"},
                {"conversation":"保鲜测试","time":now - 40 * 86_400,"sender":"甲","text":"过期的保鲜期消息","kind":"text"}
            ])
            .to_string(),
        )
        .unwrap();
        {
            let mut catalog = Catalog::open(&fx.db).unwrap();
            import_file(
                &mut catalog,
                &recent,
                ImportFormat::Json,
                &ExternalOptions::default(),
            )
            .unwrap();
        }
        let hit = search(&fx, json!({"query": "保鲜期", "days": 30}));
        assert_eq!(texts(&hit), vec!["近期的保鲜期消息"]);

        let id = conversation_id(&fx, "保鲜测试");
        let page = timeline(&fx, json!({"conversation_id": id, "days": 30}));
        assert_eq!(texts(&page), vec!["近期的保鲜期消息"]);
        let all = timeline(&fx, json!({"conversation_id": id}));
        assert_eq!(texts(&all), vec!["过期的保鲜期消息", "近期的保鲜期消息"]);
    }

    #[test]
    fn missing_or_invalid_archive_fails_clearly_without_creating_it() {
        let fx = Fixture::new("missing");
        let missing = fx.dir.join("not-there").join("catalog.sqlite");
        for name in [
            "wx_catalog_conversations",
            "wx_catalog_search",
            "wx_catalog_timeline",
            "wx_catalog_stats",
        ] {
            let args = match name {
                "wx_catalog_search" => {
                    json!({"db_path": missing.display().to_string(), "query": "x"})
                }
                "wx_catalog_timeline" => {
                    json!({"db_path": missing.display().to_string(), "conversation_id": 1})
                }
                _ => json!({"db_path": missing.display().to_string()}),
            };
            let response = call(name, &args).unwrap();
            let error = failure(&response);
            assert_eq!(error["code"], "catalog_unavailable", "{name}: {error}");
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("wxlink catalog"),
                "{name} 的错误要告诉用户怎么建库: {error}"
            );
        }
        assert!(!missing.parent().unwrap().exists());

        let bogus = fx.dir.join("bogus.sqlite");
        fs::write(&bogus, b"not a sqlite file").unwrap();
        let response = call(
            "wx_catalog_stats",
            &json!({"db_path": bogus.display().to_string()}),
        )
        .unwrap();
        let error = failure(&response);
        assert_eq!(error["code"], "catalog_invalid");
    }

    #[test]
    fn bad_parameters_are_rpc_errors_not_empty_results() {
        let fx = Fixture::new("params");
        let cases = [
            ("wx_catalog_search", json!({}), "query"),
            ("wx_catalog_search", json!({"query": "   "}), "query"),
            ("wx_catalog_search", json!({"query": 7}), "query"),
            (
                "wx_catalog_search",
                json!({"query": "x", "limit": 0}),
                "limit",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "limit": 501}),
                "limit",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "offset": -1}),
                "offset",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "kinds": "text"}),
                "kinds",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "kinds": [""]}),
                "kinds",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "after_time": "not-a-time"}),
                "after_time",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "days": 0}),
                "days",
            ),
            (
                "wx_catalog_search",
                json!({"query": "x", "conversation_id": "1"}),
                "conversation_id",
            ),
            ("wx_catalog_conversations", json!({"limit": 1001}), "limit"),
            (
                "wx_catalog_conversations",
                json!({"source_id": 0}),
                "source_id",
            ),
            ("wx_catalog_timeline", json!({}), "conversation_id"),
            (
                "wx_catalog_timeline",
                json!({"conversation_id": 1, "order": "sideways"}),
                "order",
            ),
            ("wx_catalog_stats", json!({"db_path": 123}), "db_path"),
        ];
        for (name, args, needle) in cases {
            let (code, message) = call(name, &args).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "{name} {args}");
            assert!(message.contains(needle), "{name} 错误要点名参数: {message}");
        }
        let (code, _) = call("wx_catalog_stats", &json!(["not", "object"])).unwrap_err();
        assert_eq!(code, INVALID_PARAMS);
        let (code, _) = call("wx_catalog_nope", &json!({})).unwrap_err();
        assert_eq!(code, INVALID_PARAMS);

        // 参数错时不能偷偷回落到默认库；这个测试目录里没有默认库。
        assert!(!fx.dir.join("catalog.sqlite-wal").exists());
    }

    #[test]
    fn unknown_conversation_id_is_not_confused_with_empty_timeline() {
        let fx = Fixture::new("no-conversation");
        let response = call(
            "wx_catalog_timeline",
            &json!({"db_path": fx.db(), "conversation_id": 999_999}),
        )
        .unwrap();
        let error = failure(&response);
        assert_eq!(error["code"], "conversation_not_found");
        assert!(error["message"]
            .as_str()
            .unwrap()
            .contains("wx_catalog_conversations"));
    }

    #[test]
    fn conversations_pushdown_and_timeline_existence_match_legacy() {
        let fx = Fixture::new("conv-pushdown");
        let empty_cid: i64;
        {
            // catalog.conn 是 crate 私有的，这里直接用 rusqlite 连测试库写入额外会话与消息。
            let conn = rusqlite::Connection::open(&fx.db).unwrap();
            conn.execute(
                "INSERT INTO sources(kind,label,account,path,imported_at) VALUES ('wechat','微信快照C','wxid_me','snap-c','now')",
                [],
            )
            .unwrap();
            let extra_sid = conn.last_insert_rowid();
            for i in 0..105usize {
                let sid = if i % 2 == 0 {
                    fx.first_source
                } else {
                    extra_sid
                };
                let acct = ["acct1", "acct2", "账号丙"][i % 3];
                let name = match i % 6 {
                    0 => format!("中文群 {i}"),
                    1 => format!("Alpha Team {i}"),
                    2 => format!("混合 Beta-{i} 频道"),
                    3 => format!("数字 98765 {i}"),
                    4 => format!("Äpfel 表情 {i} 😀"),
                    _ => format!("wxid样式群 {i}"),
                };
                let wxid = format!("wxid_mix_{i:03}");
                let last_time = 1_700_000_000_i64 + (i % 4) as i64;
                conn.execute(
                    "INSERT INTO conversations(source_id,account,chat_wxid,display_name,chat_type,last_time) VALUES (?1,?2,?3,?4,'direct',?5)",
                    rusqlite::params![sid, acct, wxid, name, last_time],
                )
                .unwrap();
                let cid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO messages(source_id,conversation_id,origin_key,create_time,kind,text) VALUES (?1,?2,?3,?4,'text','body')",
                    rusqlite::params![sid, cid, format!("pm-{i}"), last_time],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO conversations(source_id,account,chat_wxid,display_name,chat_type,last_time) VALUES (?1,'acct_x','wxid_no_msg','空会话无消息','direct',1)",
                rusqlite::params![extra_sid],
            )
            .unwrap();
            empty_cid = conn.last_insert_rowid();
        }

        let all = {
            let cat = Catalog::open_read_only(&fx.db).unwrap();
            cat.list_conversations().unwrap()
        };
        assert_eq!(
            all.len(),
            108,
            "原有 3 个有消息会话 + 新增 105 个，空会话被排除"
        );
        assert!(all.iter().all(|c| c.id != empty_cid));

        let reference =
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
                let page: Vec<_> = list.into_iter().skip(offset).take(limit).collect();
                (page, total)
            };

        let searches = [
            None,
            Some("中文"),
            Some("alpha"),
            Some("Beta"),
            Some("wechat"),
            Some("wxid_mix_01"),
            Some("😀"),
            Some("ä"),
            Some("98765"),
            Some("  中文  "),
        ];
        let windows = [(7usize, 13usize), (100, 0)];
        for search in searches {
            for (limit, offset) in windows {
                let mut args = json!({"limit": limit, "offset": offset});
                if let Some(s) = search {
                    args["search"] = json!(s);
                }
                for source_id in [None, Some(fx.first_source)] {
                    let mut args_with_source = args.clone();
                    if let Some(sid) = source_id {
                        args_with_source["source_id"] = json!(sid);
                    }
                    let got = conversations(&fx, args_with_source);
                    let (want_page, want_total) = reference(source_id, search, limit, offset);
                    let returned = want_page.len();
                    let has_more = offset
                        .checked_add(returned)
                        .is_some_and(|end| end < want_total);
                    assert_eq!(got["total"], json!(want_total), "search={search:?}");
                    assert_eq!(got["returned"], json!(returned), "search={search:?}");
                    assert_eq!(got["has_more"], json!(has_more), "search={search:?}");
                    assert_eq!(
                        got["conversations"],
                        serde_json::to_value(&want_page).unwrap(),
                        "search={search:?} source={source_id:?} limit={limit} offset={offset}"
                    );
                }
            }
        }

        let empty_search = conversations(&fx, json!({"search": "空会话无消息"}));
        assert_eq!(empty_search["total"], 0, "空会话不应出现在会话列表");

        // 有会话行但 0 条消息的 conversation_id 必须返回 conversation_not_found，而不是空时间线。
        let empty_timeline = call(
            "wx_catalog_timeline",
            &json!({"db_path": fx.db(), "conversation_id": empty_cid}),
        )
        .unwrap();
        assert_eq!(failure(&empty_timeline)["code"], "conversation_not_found");
    }
}
