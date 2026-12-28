//! 非聊天数据库的离线 MCP 工具。
//!
//! 五个工具直接读取 `dbbackup` 仓库的最新明文对象或解密的快照目录，不经过
//! engine、不取密钥、不启动微信。朋友圈、收藏夹、群成员、通讯录/好友目录、撤回归档分别由
//! `wxlink-vault` 解析；返回模型已去掉 CDN 密钥、签名参数和本机媒体路径。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use wxlink_catalog::parse_time_value;
use wxlink_ipc::ErrorInfo;
use wxlink_vault::{
    group_members, query_contacts, query_favorites, query_moments, query_recalls, ContactQuery,
    FavoriteQuery, FavoriteType, GroupQuery, MomentQuery, RecallArchive, RecallQuery, Vault,
    VaultError, VaultMode,
};

use crate::content::{error_to_content, ok_to_content};

const INVALID_PARAMS: i32 = -32602;
const DEFAULT_MOMENTS_LIMIT: usize = 20;
const MAX_MOMENTS_LIMIT: usize = 200;
const DEFAULT_FAVORITES_LIMIT: usize = 20;
const MAX_FAVORITES_LIMIT: usize = 500;
const DEFAULT_GROUP_LIMIT: usize = 100;
const MAX_GROUP_LIMIT: usize = 1000;
const DEFAULT_RECALLS_LIMIT: usize = 50;
const MAX_RECALLS_LIMIT: usize = 500;
const DEFAULT_CONTACTS_LIMIT: usize = 50;
const MAX_CONTACTS_LIMIT: usize = 500;

enum Request {
    Moments {
        vault_path: Option<PathBuf>,
        query: MomentQuery,
    },
    Favorites {
        vault_path: Option<PathBuf>,
        query: FavoriteQuery,
    },
    Group {
        vault_path: Option<PathBuf>,
        query: GroupQuery,
    },
    Contacts {
        vault_path: Option<PathBuf>,
        query: ContactQuery,
    },
    Recalls {
        archive_path: Option<PathBuf>,
        query: RecallQuery,
    },
}

struct ToolFailure {
    code: &'static str,
    message: String,
}

pub fn call(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    if !args.is_object() {
        return Err((INVALID_PARAMS, "arguments 必须是 JSON 对象".into()));
    }
    let request = match name {
        "wx_vault_moments" => parse_moments(args).map_err(rpc)?,
        "wx_vault_favorites" => parse_favorites(args).map_err(rpc)?,
        "wx_vault_group_members" => parse_group(args).map_err(rpc)?,
        "wx_vault_contacts" => parse_contacts(args).map_err(rpc)?,
        "wx_vault_recalls" => parse_recalls(args).map_err(rpc)?,
        other => return Err((INVALID_PARAMS, format!("未知工具: {other}"))),
    };
    Ok(execute(request))
}

fn rpc(message: String) -> (i32, String) {
    (INVALID_PARAMS, message)
}

fn execute(request: Request) -> Value {
    let result = match request {
        Request::Moments { vault_path, query } => run_moments(vault_path, query),
        Request::Favorites { vault_path, query } => run_favorites(vault_path, query),
        Request::Group { vault_path, query } => run_group(vault_path, query),
        Request::Contacts { vault_path, query } => run_contacts(vault_path, query),
        Request::Recalls {
            archive_path,
            query,
        } => run_recalls(archive_path, query),
    };
    match result {
        Ok(value) => ok_to_content(&value),
        Err(failure) => error_to_content(&ErrorInfo::new(failure.code, failure.message)),
    }
}

fn run_moments(vault_path: Option<PathBuf>, query: MomentQuery) -> Result<Value, ToolFailure> {
    let (vault, shown) = open_vault(vault_path)?;
    let search = query.query.clone();
    let page = query_moments(&vault, &query).map_err(vault_failure)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "tool": "wx_vault_moments",
        "vault_path": shown,
        "mode": mode_str(vault.mode()),
        "db_name": "sns/sns.db",
        "query": search,
        "total": page.total,
        "returned": page.posts.len(),
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
        "skipped_malformed": page.skipped_malformed,
        "posts": page.posts,
    }))
}

fn run_favorites(vault_path: Option<PathBuf>, query: FavoriteQuery) -> Result<Value, ToolFailure> {
    let (vault, shown) = open_vault(vault_path)?;
    let search = query.query.clone();
    let page = query_favorites(&vault, &query).map_err(vault_failure)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "tool": "wx_vault_favorites",
        "vault_path": shown,
        "mode": mode_str(vault.mode()),
        "db_name": "favorite/favorite.db",
        "query": search,
        "total": page.total,
        "returned": page.favorites.len(),
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
        "contacts_available": page.contacts_available,
        "favorites": page.favorites,
    }))
}

fn run_group(vault_path: Option<PathBuf>, query: GroupQuery) -> Result<Value, ToolFailure> {
    let (vault, shown) = open_vault(vault_path)?;
    let page = group_members(&vault, &query).map_err(group_failure)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "tool": "wx_vault_group_members",
        "vault_path": shown,
        "mode": mode_str(vault.mode()),
        "db_name": "contact/contact.db",
        "group": page.group,
        "owner": page.owner,
        "total": page.total,
        "unresolved_count": page.unresolved_count,
        "returned": page.members.len(),
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
        "members": page.members,
    }))
}

fn run_contacts(vault_path: Option<PathBuf>, query: ContactQuery) -> Result<Value, ToolFailure> {
    let (vault, shown) = open_vault(vault_path)?;
    let search = query.query.clone();
    let page = query_contacts(&vault, &query).map_err(vault_failure)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "tool": "wx_vault_contacts",
        "vault_path": shown,
        "mode": mode_str(vault.mode()),
        "db_name": "contact/contact.db",
        "kind": page.kind,
        "query": search,
        "total": page.total,
        "returned": page.contacts.len(),
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
        "contacts": page.contacts,
    }))
}

fn run_recalls(archive_path: Option<PathBuf>, query: RecallQuery) -> Result<Value, ToolFailure> {
    let path = resolve_archive_path(archive_path).map_err(|message| ToolFailure {
        code: "recall_archive_unavailable",
        message,
    })?;
    let shown = std::path::absolute(&path).unwrap_or(path.clone());
    let archive = RecallArchive::open_existing(&path).map_err(recall_failure)?;
    let search = query.query.clone();
    let page = query_recalls(&archive, &query).map_err(recall_failure)?;
    Ok(json!({
        "ok": true,
        "read_only": true,
        "tool": "wx_vault_recalls",
        "archive_path": shown.display().to_string(),
        "query": search,
        "total": page.total,
        "returned": page.recalls.len(),
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
        "recalls": page.recalls,
    }))
}

fn open_vault(explicit: Option<PathBuf>) -> Result<(Vault, String), ToolFailure> {
    let path = resolve_vault_path(explicit).map_err(|message| ToolFailure {
        code: "vault_unavailable",
        message,
    })?;
    let shown = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
    let vault = Vault::open(&path).map_err(vault_failure)?;
    Ok((vault, shown.display().to_string()))
}

fn resolve_vault_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(value) = std::env::var_os("WXLINK_VAULT") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    let (_, root) = wxlink_paths::resolve(None).map_err(|error| {
        format!("无法确定 WxLink 数据目录：{error}；请传 vault_path 或设置 WXLINK_VAULT")
    })?;
    Ok(root.join("backups").join("wechat-db"))
}

fn resolve_archive_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(value) = std::env::var_os("WXLINK_RECALL_ARCHIVE") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    let (_, root) = wxlink_paths::resolve(None).map_err(|error| {
        format!("无法确定 WxLink 数据目录：{error}；请传 archive_path 或设置 WXLINK_RECALL_ARCHIVE")
    })?;
    Ok(root.join("catalog").join("recalls.sqlite"))
}

fn mode_str(mode: VaultMode) -> &'static str {
    match mode {
        VaultMode::Backup => "backup",
        VaultMode::Snapshot => "snapshot",
    }
}

fn vault_failure(error: VaultError) -> ToolFailure {
    let message = error.to_string();
    let code = match &error {
        VaultError::Unavailable(_) => "vault_unavailable",
        VaultError::Invalid(_) => "vault_invalid",
        VaultError::Schema(_) => "vault_schema_invalid",
        VaultError::NotFound(_) => "vault_not_found",
        VaultError::InvalidArgument(_) => "vault_query_failed",
        VaultError::Database(_) | VaultError::Io(_) | VaultError::Other(_) => "vault_query_failed",
    };
    ToolFailure { code, message }
}

fn group_failure(error: VaultError) -> ToolFailure {
    if matches!(error, VaultError::NotFound(_)) {
        ToolFailure {
            code: "group_not_found",
            message: error.to_string(),
        }
    } else {
        vault_failure(error)
    }
}

fn recall_failure(error: VaultError) -> ToolFailure {
    let message = error.to_string();
    let code = match &error {
        VaultError::Unavailable(_) => "recall_archive_unavailable",
        VaultError::Invalid(_) | VaultError::Schema(_) => "recall_archive_invalid",
        VaultError::InvalidArgument(_) => "recall_archive_failed",
        VaultError::NotFound(_)
        | VaultError::Database(_)
        | VaultError::Io(_)
        | VaultError::Other(_) => "recall_archive_failed",
    };
    ToolFailure { code, message }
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

pub(crate) fn optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match present(args, key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("参数 {key:?} 必须是字符串")),
    }
}

pub(crate) fn optional_path(args: &Value, key: &str) -> Result<Option<PathBuf>, String> {
    match optional_string(args, key)? {
        Some(raw) if raw.trim().is_empty() => Err(format!("参数 {key:?} 不能为空")),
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

pub(crate) fn parse_limit(args: &Value, default: usize, max: usize) -> Result<usize, String> {
    match optional_bounded_integer(args, "limit", 1, max as u64)? {
        Some(value) => {
            usize::try_from(value).map_err(|_| "参数 \"limit\" 超出平台整数范围".to_string())
        }
        None => Ok(default),
    }
}

pub(crate) fn parse_offset(args: &Value) -> Result<usize, String> {
    match optional_bounded_integer(args, "offset", 0, i64::MAX as u64)? {
        Some(value) => {
            usize::try_from(value).map_err(|_| "参数 \"offset\" 超出平台整数范围".to_string())
        }
        None => Ok(0),
    }
}

/// 通讯录 kind 在进入 SQL 前统一规范化并白名单校验，避免未知分类静默退化成全表扫描。
pub(crate) fn parse_contact_kind(args: &Value, key: &str) -> Result<String, String> {
    let raw = match present(args, key) {
        None => return Ok("friend".to_string()),
        Some(Value::String(raw)) => raw,
        Some(_) => return Err(format!("参数 {key:?} 必须是字符串")),
    };
    let kind = raw.trim().to_lowercase();
    match kind.as_str() {
        "friend" | "group" | "official" | "openim" | "stranger" | "cached" | "other" | "all" => {
            Ok(kind)
        }
        _ => Err(format!(
            "参数 {key:?} 取值非法（{raw:?}），只支持 friend/group/official/openim/stranger/cached/other/all"
        )),
    }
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

fn effective_after(after_time: Option<i64>, days: Option<i64>) -> Option<i64> {
    let by_days = days.map(|days| now_unix_seconds().saturating_sub(days.saturating_mul(86_400)));
    match (by_days, after_time) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, after) => after,
    }
}

fn validate_time_range(after: Option<i64>, before: Option<i64>) -> Result<(), String> {
    if let (Some(after), Some(before)) = (after, before) {
        if after > before {
            return Err(format!(
                "after_time={after} 晚于 before_time={before}，时间范围为空"
            ));
        }
    }
    Ok(())
}

fn parse_moments(args: &Value) -> Result<Request, String> {
    let vault_path = optional_path(args, "vault_path")?;
    let after_time = effective_after(parse_time(args, "after_time")?, parse_days(args)?);
    let before_time = parse_time(args, "before_time")?;
    validate_time_range(after_time, before_time)?;
    Ok(Request::Moments {
        vault_path,
        query: MomentQuery {
            query: optional_string(args, "query")?.unwrap_or_default(),
            user: optional_string(args, "user")?.filter(|s| !s.trim().is_empty()),
            after_time,
            before_time,
            limit: parse_limit(args, DEFAULT_MOMENTS_LIMIT, MAX_MOMENTS_LIMIT)?,
            offset: parse_offset(args)?,
        },
    })
}

fn parse_favorites(args: &Value) -> Result<Request, String> {
    let vault_path = optional_path(args, "vault_path")?;
    let fav_type = match present(args, "type") {
        None => None,
        Some(Value::String(raw)) if raw.trim().is_empty() => None,
        Some(Value::String(raw)) => Some(FavoriteType::parse(raw).ok_or_else(|| {
            format!("参数 \"type\" 不是已知收藏类型：{raw:?}（可用 text/image/link/file/location 等名称或数字）")
        })?),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| "参数 \"type\" 必须是已知类型名或整数".to_string())?,
        Some(_) => return Err("参数 \"type\" 必须是字符串或整数".into()),
    };
    let after_time = effective_after(parse_time(args, "after_time")?, parse_days(args)?);
    let before_time = parse_time(args, "before_time")?;
    validate_time_range(after_time, before_time)?;
    Ok(Request::Favorites {
        vault_path,
        query: FavoriteQuery {
            query: optional_string(args, "query")?.unwrap_or_default(),
            fav_type,
            tag: optional_string(args, "tag")?.filter(|s| !s.trim().is_empty()),
            after_time,
            before_time,
            limit: parse_limit(args, DEFAULT_FAVORITES_LIMIT, MAX_FAVORITES_LIMIT)?,
            offset: parse_offset(args)?,
        },
    })
}

fn parse_group(args: &Value) -> Result<Request, String> {
    let vault_path = optional_path(args, "vault_path")?;
    let group = required_string(args, "group")?;
    if group.trim().is_empty() {
        return Err("参数 \"group\" 不能为空，必须是群的 wxid 或唯一精确群名/备注".into());
    }
    Ok(Request::Group {
        vault_path,
        query: GroupQuery {
            group,
            limit: parse_limit(args, DEFAULT_GROUP_LIMIT, MAX_GROUP_LIMIT)?,
            offset: parse_offset(args)?,
        },
    })
}

fn parse_contacts(args: &Value) -> Result<Request, String> {
    let vault_path = optional_path(args, "vault_path")?;
    let kind = parse_contact_kind(args, "kind")?;
    let query = optional_string(args, "query")?.unwrap_or_default();
    let limit = parse_limit(args, DEFAULT_CONTACTS_LIMIT, MAX_CONTACTS_LIMIT)?;
    let offset = parse_offset(args)?;
    Ok(Request::Contacts {
        vault_path,
        query: ContactQuery {
            kind,
            query,
            limit,
            offset,
        },
    })
}

fn parse_recalls(args: &Value) -> Result<Request, String> {
    let archive_path = optional_path(args, "archive_path")?;
    let source = optional_string(args, "source")?
        .map(|raw| raw.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if source.as_deref().is_some_and(|s| s != "tip" && s != "diff") {
        return Err("参数 \"source\" 只能是 \"tip\" 或 \"diff\"".into());
    }
    let after_time = effective_after(parse_time(args, "after_time")?, parse_days(args)?);
    let before_time = parse_time(args, "before_time")?;
    validate_time_range(after_time, before_time)?;
    Ok(Request::Recalls {
        archive_path,
        query: RecallQuery {
            query: optional_string(args, "query")?.unwrap_or_default(),
            session: optional_string(args, "session")?.filter(|s| !s.trim().is_empty()),
            source,
            after_time,
            before_time,
            limit: parse_limit(args, DEFAULT_RECALLS_LIMIT, MAX_RECALLS_LIMIT)?,
            offset: parse_offset(args)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
        vault: PathBuf,
        archive: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-mcp-vault-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            let vault = dir.join("vault");
            fs::create_dir_all(vault.join("sns")).unwrap();
            fs::create_dir_all(vault.join("favorite")).unwrap();
            fs::create_dir_all(vault.join("contact")).unwrap();
            fs::create_dir_all(dir.join("state")).unwrap();
            {
                let sns = rusqlite::Connection::open(vault.join("sns").join("sns.db")).unwrap();
                sns.execute("CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT, pack_info_buf TEXT)", []).unwrap();
                let row = "<SnsDataItem><TimelineObject><id>42</id><username>wxid_alice</username><createTime>1700000000</createTime><contentDesc>hello moments</contentDesc><ContentObject><type>7</type><mediaList><media><id>m1</id><type>2</type><url key=\"SECRET_SEED\" token=\"SECRET_TOKEN\">https://example/full?token=SECRET_TOKEN&amp;id=42</url></media></mediaList></ContentObject></TimelineObject><LocalExtraInfo><tid>42</tid><nickname>Alice</nickname></LocalExtraInfo></SnsDataItem>";
                sns.execute(
                    "INSERT INTO SnsTimeLine VALUES(42,'wxid_alice',?,'')",
                    [row],
                )
                .unwrap();
            }
            {
                let contacts =
                    rusqlite::Connection::open(vault.join("contact").join("contact.db")).unwrap();
                contacts.execute_batch("CREATE TABLE contact(id INT, username TEXT, alias TEXT, remark TEXT, nick_name TEXT); CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB); CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER); CREATE TABLE name2id(username TEXT PRIMARY KEY);").unwrap();
                contacts
                    .execute(
                        "INSERT INTO contact VALUES(2,'wxid_alice','alice_a','Alice Boss','Alice')",
                        [],
                    )
                    .unwrap();
                contacts
                    .execute(
                        "INSERT INTO chat_room VALUES(4,'room_demo@chatroom','wxid_alice',NULL)",
                        [],
                    )
                    .unwrap();
                contacts
                    .execute("INSERT INTO chatroom_member VALUES(4,2)", [])
                    .unwrap();
            }
            {
                let fav =
                    rusqlite::Connection::open(vault.join("favorite").join("favorite.db")).unwrap();
                fav.execute_batch("CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, source_id TEXT, fromusr TEXT, realchatname TEXT, star INTEGER); CREATE TABLE fav_tag_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, name TEXT, seq INTEGER); CREATE TABLE fav_bind_tag_db_item(tag_local_id INTEGER, tag_server_id INTEGER, fav_local_id INTEGER, fav_server_id INTEGER, op_code INTEGER);").unwrap();
                fav.execute("INSERT INTO fav_db_item VALUES(1,1001,5,1710000100,?,'src1','wxid_alice','',1)", [polar_bear()]).unwrap();
            }
            let archive = dir.join("state").join("recalls.sqlite");
            {
                let db = rusqlite::Connection::open(&archive).unwrap();
                db.execute_batch("CREATE TABLE recalls(id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER UNIQUE, session TEXT NOT NULL, sender TEXT, content TEXT, recalled_at INTEGER NOT NULL, source TEXT NOT NULL, media_path TEXT, sender_wxid TEXT, chatroom_id TEXT, seq INTEGER, created_at INTEGER, detected_at INTEGER);").unwrap();
                db.execute("INSERT INTO recalls(server_id,session,sender,content,recalled_at,source,media_path,sender_wxid,seq,created_at,detected_at) VALUES(101,'wxid_alice','Alice','Vanished line',1710000200,'diff',NULL,'wxid_alice',5,1700000000,1710000200)", []).unwrap();
            }
            Self {
                dir,
                vault,
                archive,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn polar_bear() -> &'static str {
        "<favitem type='5'><title>Launch checklist</title><desc>roadmap and release</desc><link>https://example.com/plan?id=42&amp;token=SECRET_FAV_TOKEN</link><fromusr>wxid_alice</fromusr><taglist><tag>work</tag></taglist></favitem>"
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

    fn snapshot_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in fs::read_dir(&current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push((
                        path.strip_prefix(dir).unwrap().display().to_string(),
                        fs::read(&path).unwrap(),
                    ));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn original_four_vault_tools_route_locally_read_only_and_strip_secrets() {
        let fx = Fixture::new("offline");
        let before = snapshot_files(&fx.dir);

        let routed = crate::impl_tools::call(
            "wx_vault_moments",
            &json!({"vault_path": fx.vault, "query": "moments"}),
        )
        .unwrap();
        let moments = inner(&routed);
        assert_eq!(moments["ok"], true);
        assert_eq!(moments["read_only"], true);
        assert_eq!(moments["mode"], "snapshot");
        assert_eq!(moments["total"], 1);
        assert_eq!(moments["posts"][0]["text"], "hello moments");
        assert_eq!(
            moments["posts"][0]["media"][0]["url"],
            "https://example/full?id=42"
        );
        assert!(!moments.to_string().contains("SECRET"));

        let favorites = call_ok(
            "wx_vault_favorites",
            json!({"vault_path": fx.vault, "query": "roadmap"}),
        );
        assert_eq!(favorites["total"], 1);
        assert_eq!(favorites["favorites"][0]["from_name"], "Alice Boss");
        assert_eq!(favorites["favorites"][0]["tags"][0], "work");
        assert_eq!(favorites["contacts_available"], true);
        assert!(!favorites.to_string().contains("SECRET"));

        let group = call_ok(
            "wx_vault_group_members",
            json!({"vault_path": fx.vault, "group": "room_demo@chatroom"}),
        );
        assert_eq!(group["total"], 1);
        assert_eq!(group["group"], "room_demo@chatroom");
        assert_eq!(group["owner"], "wxid_alice");
        assert_eq!(group["members"][0]["display_name"], "Alice Boss");
        assert_eq!(group["members"][0]["is_owner"], true);

        let recalls = call_ok(
            "wx_vault_recalls",
            json!({"archive_path": fx.archive, "query": "vanished", "source": "diff"}),
        );
        assert_eq!(recalls["total"], 1);
        assert_eq!(recalls["recalls"][0]["content"], "Vanished line");
        assert_eq!(recalls["recalls"][0]["recalled_at"], 1710000200);

        assert_eq!(
            snapshot_files(&fx.dir),
            before,
            "离线扩展库工具不能创建或改动任何文件"
        );
    }

    #[test]
    fn filters_pagination_and_structured_domain_errors() {
        let fx = Fixture::new("errors");
        let missing_group = failure(
            &call(
                "wx_vault_group_members",
                &json!({"vault_path": fx.vault, "group": "missing@chatroom"}),
            )
            .unwrap(),
        );
        assert_eq!(missing_group["code"], "group_not_found");
        let missing_vault = failure(
            &call(
                "wx_vault_moments",
                &json!({"vault_path": fx.dir.join("nope")}),
            )
            .unwrap(),
        );
        assert_eq!(missing_vault["code"], "vault_unavailable");
        let missing_archive = failure(
            &call(
                "wx_vault_recalls",
                &json!({"archive_path": fx.dir.join("nope.sqlite")}),
            )
            .unwrap(),
        );
        assert_eq!(missing_archive["code"], "recall_archive_unavailable");
        let no_sns = fx.dir.join("only-favorite");
        fs::create_dir_all(no_sns.join("favorite")).unwrap();
        fs::copy(
            fx.vault.join("favorite").join("favorite.db"),
            no_sns.join("favorite").join("favorite.db"),
        )
        .unwrap();
        let missing_db =
            failure(&call("wx_vault_moments", &json!({"vault_path": no_sns})).unwrap());
        assert_eq!(missing_db["code"], "vault_unavailable");
    }

    struct ContactsFixture {
        dir: PathBuf,
        vault: PathBuf,
    }

    impl ContactsFixture {
        fn new() -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-mcp-contacts-test-{}-{seq}",
                std::process::id()
            ));
            let vault = dir.join("vault");
            fs::create_dir_all(vault.join("contact")).unwrap();
            let db = rusqlite::Connection::open(vault.join("contact").join("contact.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, alias TEXT, remark TEXT, nick_name TEXT, local_type INTEGER, flag INTEGER, verify_flag INTEGER, delete_flag INTEGER);\
                 CREATE TABLE stranger(id INTEGER PRIMARY KEY, username TEXT, alias TEXT, remark TEXT, nick_name TEXT, local_type INTEGER, flag INTEGER, verify_flag INTEGER, delete_flag INTEGER);\
                 CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);\
                 CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);\
                 INSERT INTO contact VALUES\
                   (1,'wxid_friend_a','alice_id','alpha','AliceNick',1,1,0,0),\
                   (2,'wxid_friend_b','','Beta','beta',1,1,0,0),\
                   (3,'wxid_deleted','','deleted','deleted',1,1,0,1),\
                   (4,'wxid_noflag','','noflag','noflag',1,0,0,0),\
                   (5,'wxid_cache','','缓存成员','缓存成员',3,1,0,0),\
                   (6,'12345@chatroom','','研发群A','研发群A',2,1,0,0),\
                   (7,'gh_official','','公众号A','公众号A',1,1,0,0),\
                   (8,'wxid_corp@openim','','企业微信A','企业微信A',1,1,0,0),\
                   (9,'wxid_other','','其它行','其它行',0,0,0,0);\
                 INSERT INTO stranger VALUES(100,'wxid_stranger','','陌生人甲','陌生人甲',1,0,0,0);\
                 INSERT INTO chat_room VALUES(10,'12345@chatroom','wxid_friend_a',NULL);\
                 INSERT INTO chatroom_member VALUES(10,1),(10,2);",
            )
            .unwrap();
            Self { dir, vault }
        }
    }

    impl Drop for ContactsFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn inner_usernames(v: &Value) -> Vec<String> {
        v["contacts"]
            .as_array()
            .expect("contacts 必须是数组")
            .iter()
            .map(|c| c["username"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn contacts_tool_filters_kinds_pages_and_routes_locally() {
        let fx = ContactsFixture::new();
        let before = snapshot_files(&fx.dir);
        let base = |extra: Value| {
            let mut m = json!({"vault_path": fx.vault});
            for (k, v) in extra.as_object().unwrap() {
                m[k] = v.clone();
            }
            m
        };

        let via_entry = crate::impl_tools::call("wx_vault_contacts", &base(json!({}))).unwrap();
        let friend = inner(&via_entry);
        assert_eq!(friend["ok"], true);
        assert_eq!(friend["read_only"], true);
        assert_eq!(friend["tool"], "wx_vault_contacts");
        assert_eq!(friend["mode"], "snapshot");
        assert_eq!(friend["db_name"], "contact/contact.db");
        assert_eq!(friend["kind"], "friend");
        assert_eq!(friend["query"], "");
        assert_eq!(friend["total"], 2);
        assert_eq!(friend["returned"], 2);
        assert_eq!(friend["limit"], 50);
        assert_eq!(friend["offset"], 0);
        assert_eq!(friend["has_more"], false);

        #[cfg(feature = "live")]
        {
            let via_live =
                crate::impl_tools_live::call("wx_vault_contacts", &base(json!({}))).unwrap();
            assert_eq!(
                inner(&via_live),
                friend,
                "live 构建下 wx_vault_contacts 必须走本地 vault_tools"
            );
        }

        let mut names = inner_usernames(&friend);
        names.sort();
        assert_eq!(names, vec!["wxid_friend_a", "wxid_friend_b"]);
        for item in friend["contacts"].as_array().unwrap() {
            assert_eq!(item["is_friend"], true);
            assert_eq!(item["is_group"], false);
            assert_eq!(item["local_type"], 1);
            assert!(item["category"].is_string());
            assert!(item["display_name"].is_string());
        }
        let pairs: Vec<(String, String)> = friend["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["display_name"].as_str().unwrap().to_lowercase(),
                    c["username"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            pairs.windows(2).all(|w| w[0] <= w[1]),
            "应按 display_name 小写再 username 升序: {pairs:?}"
        );

        for kind in [
            "friend", "FRIEND", " group ", "official", "openim", "stranger", "cached", "other",
            "all",
        ] {
            let page = call_ok("wx_vault_contacts", base(json!({"kind": kind})));
            assert_eq!(
                page["kind"].as_str().unwrap(),
                kind.trim().to_lowercase(),
                "kind={kind}"
            );
        }

        let cached = call_ok("wx_vault_contacts", base(json!({"kind": "cached"})));
        assert_eq!(inner_usernames(&cached), vec!["wxid_cache"]);
        assert_eq!(cached["contacts"][0]["is_friend"], false);

        let group = call_ok("wx_vault_contacts", base(json!({"kind": "group"})));
        assert_eq!(inner_usernames(&group), vec!["12345@chatroom"]);
        assert_eq!(group["contacts"][0]["is_group"], true);
        assert_eq!(group["contacts"][0]["in_chatroom"], true);
        assert_eq!(group["contacts"][0]["owner"], "wxid_friend_a");
        assert_eq!(group["contacts"][0]["member_count"], 2);

        // 离线群成员按群名定位时，顶层 group 也应回传解析出的真实群 wxid。
        let members_by_name = call_ok("wx_vault_group_members", base(json!({"group": "研发群A"})));
        assert_eq!(members_by_name["group"], "12345@chatroom");
        assert_eq!(members_by_name["total"], 2);

        let official = call_ok("wx_vault_contacts", base(json!({"kind": "official"})));
        assert_eq!(inner_usernames(&official), vec!["gh_official"]);
        let openim = call_ok("wx_vault_contacts", base(json!({"kind": "openim"})));
        assert_eq!(inner_usernames(&openim), vec!["wxid_corp@openim"]);
        let other = call_ok("wx_vault_contacts", base(json!({"kind": "other"})));
        let mut other_names = inner_usernames(&other);
        other_names.sort();
        assert_eq!(
            other_names,
            vec!["wxid_deleted", "wxid_noflag", "wxid_other"]
        );
        assert!(other["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["is_friend"] == false));
        let stranger = call_ok("wx_vault_contacts", base(json!({"kind": "stranger"})));
        assert_eq!(inner_usernames(&stranger), vec!["wxid_stranger"]);
        assert_eq!(stranger["contacts"][0]["source_table"], "stranger");

        let all = call_ok("wx_vault_contacts", base(json!({"kind": "all"})));
        let all_names = inner_usernames(&all);
        for want in [
            "wxid_friend_a",
            "wxid_cache",
            "12345@chatroom",
            "gh_official",
            "wxid_stranger",
        ] {
            assert!(
                all_names.contains(&want.to_string()),
                "all 应包含 {want}: {all_names:?}"
            );
        }
        for item in all["contacts"].as_array().unwrap() {
            assert!(
                item["source_table"].is_string(),
                "all 每行都要带 source_table: {item}"
            );
        }

        let by_alias = call_ok("wx_vault_contacts", base(json!({"query": "ALICE_ID"})));
        assert_eq!(by_alias["total"], 1);
        assert_eq!(by_alias["query"], "ALICE_ID");

        let p1 = call_ok("wx_vault_contacts", base(json!({"limit": 1, "offset": 0})));
        let p2 = call_ok("wx_vault_contacts", base(json!({"limit": 1, "offset": 1})));
        assert_eq!(p1["total"], 2);
        assert_eq!(p1["returned"], 1);
        assert_eq!(p1["limit"], 1);
        assert_eq!(p1["has_more"], true);
        assert_eq!(p2["offset"], 1);
        assert_eq!(p2["has_more"], false);
        assert_ne!(inner_usernames(&p1), inner_usernames(&p2));

        let tools = crate::tools::list();
        assert!(tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "wx_vault_contacts"));
        assert_eq!(
            snapshot_files(&fx.dir),
            before,
            "离线通讯录查询不能创建或修改任何文件"
        );
    }

    #[test]
    fn contacts_tool_validates_arguments_before_io() {
        let fx = ContactsFixture::new();
        for extra in [
            json!({"limit": 0}),
            json!({"limit": 501}),
            json!({"limit": "20"}),
            json!({"limit": -1}),
            json!({"offset": -1}),
            json!({"offset": 1.5}),
            json!({"kind": "bogus"}),
            json!({"kind": ""}),
            json!({"kind": 7}),
            json!({"query": 5}),
            json!({"vault_path": ""}),
            json!({"vault_path": "   "}),
        ] {
            let mut args = json!({"vault_path": fx.dir.join("nonexistent-vault")});
            if extra.get("vault_path").is_some() {
                args = json!({});
            }
            for (k, v) in extra.as_object().unwrap() {
                args[k] = v.clone();
            }
            let (code, msg) = call("wx_vault_contacts", &args).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "args={args}: {msg}");
        }
        assert_eq!(
            call("wx_vault_contacts", &json!([])).unwrap_err().0,
            INVALID_PARAMS
        );

        let missing = failure(
            &call(
                "wx_vault_contacts",
                &json!({"vault_path": fx.dir.join("nonexistent-vault")}),
            )
            .unwrap(),
        );
        assert_eq!(missing["code"], "vault_unavailable");

        let only_sns = fx.dir.join("only-sns");
        fs::create_dir_all(&only_sns).unwrap();
        rusqlite::Connection::open(only_sns.join("sns.db")).unwrap();
        let no_contact =
            failure(&call("wx_vault_contacts", &json!({"vault_path": only_sns})).unwrap());
        assert_eq!(no_contact["code"], "vault_unavailable");
    }

    #[test]
    fn arguments_are_validated_before_opening_any_file() {
        for (name, args) in [
            (
                "wx_vault_moments",
                json!({"vault_path": "no-such", "limit": 0}),
            ),
            (
                "wx_vault_moments",
                json!({"vault_path": "no-such", "after_time": 20, "before_time": 10}),
            ),
            (
                "wx_vault_moments",
                json!({"vault_path": "no-such", "query": 7}),
            ),
            (
                "wx_vault_favorites",
                json!({"vault_path": "no-such", "type": "not-a-type"}),
            ),
            (
                "wx_vault_favorites",
                json!({"vault_path": "no-such", "days": 0}),
            ),
            ("wx_vault_group_members", json!({"vault_path": "no-such"})),
            (
                "wx_vault_group_members",
                json!({"vault_path": "no-such", "group": "  "}),
            ),
            (
                "wx_vault_recalls",
                json!({"archive_path": "no-such", "source": "guess"}),
            ),
            (
                "wx_vault_recalls",
                json!({"archive_path": "no-such", "limit": 501}),
            ),
        ] {
            let (code, message) = call(name, &args).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "{name} {args}: {message}");
        }
        assert_eq!(
            call("wx_vault_moments", &json!([])).unwrap_err().0,
            INVALID_PARAMS
        );
    }
}
