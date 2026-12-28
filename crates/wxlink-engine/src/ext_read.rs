//! 实时扩展库只读查询（通讯录/好友、朋友圈、收藏、群成员）的协议入口。
//!
//! 四个入口全部固定走 `Service::with_snapshot_dbs` 的零注入快照后端，不加载 payload、
//! 不跟随实验 `resident_payload` 开关；参数校验与结果 JSON 在主线程 `handle` 与
//! 后台 `read_pool` 之间共用同一函数，防止两条路径契约分叉。

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use wxlink_core::error::WxError;
use wxlink_core::service::Service;
use wxlink_ipc::{ErrorInfo, Op};
use wxlink_vault::{
    group_members_conn, query_contacts_conn, query_favorites_conn, query_moments_conn,
    ContactQuery, FavoriteQuery, FavoriteType, GroupQuery, MomentQuery, VaultError,
};

const CONTACT_KINDS: &[&str] = &[
    "friend", "group", "official", "openim", "stranger", "cached", "other", "all",
];

pub(crate) fn handle(svc: &Service, op: Op, p: &Map<String, Value>) -> Result<Value, ErrorInfo> {
    match op {
        Op::Contacts => handle_contacts(svc, p),
        Op::Moments => handle_moments(svc, p),
        Op::Favorites => handle_favorites(svc, p),
        Op::GroupMembers => handle_group_members(svc, p),
        other => Err(ErrorInfo::new(
            "bad_params",
            format!("操作 {} 不属于扩展库只读查询", other.as_str()),
        )),
    }
}

/// 校验当前只读快照后端的账号目录与请求传入的 `account_id` 是否一致（防止多账号机串读扩展库）。
///
/// 若 `expected_account_id` 为空，或后端无法提供 `account_root` / 目录名不是 `wxid_*` 格式，则放行不误杀。
pub(crate) fn verify_service_account(
    svc: &Service,
    expected_account_id: &str,
) -> Result<(), String> {
    let expected = expected_account_id.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let Some(root) = svc.read_account_root() else {
        return Ok(());
    };
    let synthetic = root.join("db_storage");
    let Some(own) = wxlink_core::sender::own_wxid_from_db_path(&synthetic.display().to_string())
    else {
        return Ok(());
    };
    if own != expected {
        return Err(format!(
            "account_mismatch：只读快照账号目录属于 {own}，但请求账号为 {expected}；已拒绝跨账号读取"
        ));
    }
    Ok(())
}

fn check_param_account(svc: &Service, p: &Map<String, Value>) -> Result<(), ErrorInfo> {
    let expected = p.get("account_id").and_then(Value::as_str).unwrap_or("");
    verify_service_account(svc, expected).map_err(|msg| ErrorInfo::new("account_mismatch", msg))
}

fn handle_contacts(svc: &Service, p: &Map<String, Value>) -> Result<Value, ErrorInfo> {
    check_param_account(svc, p)?;
    let query = parse_contacts_query(p)?;
    let search = query.query.clone();
    let inner = svc
        .with_snapshot_dbs(&["contact.db"], |conns| {
            if conns.len() != 1 {
                return Err(VaultError::Other("contact.db 快照连接数量异常".into()));
            }
            query_contacts_conn(conns[0], &query)
        })
        .map_err(|e| outer_snapshot_error(&e))?;
    let page = inner.map_err(|e| vault_error_info(e, false))?;
    Ok(serde_json::json!({
        "ok": true,
        "read_only": true,
        "source": "readonly_snapshot",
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

fn handle_moments(svc: &Service, p: &Map<String, Value>) -> Result<Value, ErrorInfo> {
    check_param_account(svc, p)?;
    let query = parse_moments_query(p)?;
    let search = query.query.clone();
    let inner = svc
        .with_snapshot_dbs(&["sns.db"], |conns| {
            if conns.len() != 1 {
                return Err(VaultError::Other("sns.db 快照连接数量异常".into()));
            }
            query_moments_conn(conns[0], &query)
        })
        .map_err(|e| outer_snapshot_error(&e))?;
    let page = inner.map_err(|e| vault_error_info(e, false))?;
    Ok(serde_json::json!({
        "ok": true,
        "read_only": true,
        "source": "readonly_snapshot",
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

fn handle_favorites(svc: &Service, p: &Map<String, Value>) -> Result<Value, ErrorInfo> {
    check_param_account(svc, p)?;
    let query = parse_favorites_query(p)?;
    let search = query.query.clone();
    // 先同一批次钉住 favorite.db + contact.db 还原显示名；若 contact.db 因未打开缺密钥，
    // 收藏库本身可读时降级只读 favorite.db 并用 contacts_available=false 告知调用方。
    let both = svc.with_snapshot_dbs(&["favorite.db", "contact.db"], |conns| {
        if conns.len() != 2 {
            return Err(VaultError::Other("收藏快照连接数量异常".into()));
        }
        query_favorites_conn(conns[0], Some(conns[1]), &query)
    });
    let inner = match both {
        Ok(res) => res,
        // 微信未运行等外层致命错误直接返回，避免无意义重试第二次快照准备。
        Err(ref e @ wxlink_core::WxError::NotRunning) => {
            return Err(outer_snapshot_error(e));
        }
        Err(_) => svc
            .with_snapshot_dbs(&["favorite.db"], |conns| {
                if conns.is_empty() {
                    return Err(VaultError::Other("favorite.db 快照连接缺失".into()));
                }
                query_favorites_conn(conns[0], None, &query)
            })
            .map_err(|e| outer_snapshot_error(&e))?,
    };
    let page = inner.map_err(|e| vault_error_info(e, false))?;
    Ok(serde_json::json!({
        "ok": true,
        "read_only": true,
        "source": "readonly_snapshot",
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

fn handle_group_members(svc: &Service, p: &Map<String, Value>) -> Result<Value, ErrorInfo> {
    check_param_account(svc, p)?;
    let query = parse_group_query(p)?;
    let inner = svc
        .with_snapshot_dbs(&["contact.db"], |conns| {
            if conns.len() != 1 {
                return Err(VaultError::Other("contact.db 快照连接数量异常".into()));
            }
            group_members_conn(conns[0], &query)
        })
        .map_err(|e| outer_snapshot_error(&e))?;
    let page = inner.map_err(|e| vault_error_info(e, true))?;
    Ok(serde_json::json!({
        "ok": true,
        "read_only": true,
        "source": "readonly_snapshot",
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

/// 供机器人智能体工具调用的零注入只读摘要：查询指定群成员并格式化为紧凑中文文本。
#[cfg(not(test))]
pub(crate) fn agent_group_members_summary(
    svc: &Service,
    account_id: &str,
    group_id: &str,
    limit: usize,
) -> Result<String, String> {
    verify_service_account(svc, account_id)?;
    let group = group_id.trim();
    if group.is_empty() {
        return Err("群 ID 为空".to_string());
    }
    let query = GroupQuery {
        group: group.to_string(),
        limit: limit.clamp(1, 50),
        offset: 0,
    };
    let inner = svc
        .with_snapshot_dbs(&["contact.db"], |conns| {
            if conns.len() != 1 {
                return Err(VaultError::Other("contact.db 快照连接数量异常".into()));
            }
            group_members_conn(conns[0], &query)
        })
        .map_err(|e| format!("读取群成员快照失败：{e}"))?;
    let page = inner.map_err(|e| format!("解析群成员失败：{e}"))?;
    Ok(format_group_members_summary(&page))
}

/// 供机器人智能体工具调用的零注入只读摘要：检索朋友圈并格式化为紧凑中文文本。
#[cfg(not(test))]
pub(crate) fn agent_moments_summary(
    svc: &Service,
    account_id: &str,
    query: &str,
    limit: usize,
) -> Result<String, String> {
    verify_service_account(svc, account_id)?;
    let q = MomentQuery {
        query: query.trim().to_string(),
        limit: limit.clamp(1, 10),
        ..Default::default()
    };
    let inner = svc
        .with_snapshot_dbs(&["sns.db"], |conns| {
            if conns.len() != 1 {
                return Err(VaultError::Other("sns.db 快照连接数量异常".into()));
            }
            query_moments_conn(conns[0], &q)
        })
        .map_err(|e| format!("读取朋友圈快照失败：{e}"))?;
    let page = inner.map_err(|e| format!("解析朋友圈失败：{e}"))?;
    Ok(format_moments_summary(&page))
}

/// 供机器人智能体工具调用的零注入只读摘要：检索收藏夹并格式化为紧凑中文文本。
#[cfg(not(test))]
pub(crate) fn agent_favorites_summary(
    svc: &Service,
    account_id: &str,
    query: &str,
    limit: usize,
) -> Result<String, String> {
    verify_service_account(svc, account_id)?;
    let q = FavoriteQuery {
        query: query.trim().to_string(),
        limit: limit.clamp(1, 10),
        ..Default::default()
    };
    let both = svc.with_snapshot_dbs(&["favorite.db", "contact.db"], |conns| {
        if conns.len() != 2 {
            return Err(VaultError::Other("收藏快照连接数量异常".into()));
        }
        query_favorites_conn(conns[0], Some(conns[1]), &q)
    });
    let inner = match both {
        Ok(res) => res,
        Err(ref e @ WxError::NotRunning) => return Err(format!("微信未运行：{e}")),
        Err(_) => svc
            .with_snapshot_dbs(&["favorite.db"], |conns| {
                if conns.is_empty() {
                    return Err(VaultError::Other("favorite.db 快照连接缺失".into()));
                }
                query_favorites_conn(conns[0], None, &q)
            })
            .map_err(|e| format!("读取收藏夹快照失败：{e}"))?,
    };
    let page = inner.map_err(|e| format!("解析收藏夹失败：{e}"))?;
    Ok(format_favorites_summary(&page))
}

pub(crate) fn format_group_members_summary(page: &wxlink_vault::GroupMembersView) -> String {
    let mut lines = vec![format!(
        "群 {}：共 {} 人（群主：{}，本次列出 {} 人{}）",
        page.group,
        page.total,
        if page.owner.trim().is_empty() {
            "未知"
        } else {
            page.owner.trim()
        },
        page.members.len(),
        if page.unresolved_count > 0 {
            format!("，未解析 {} 人", page.unresolved_count)
        } else {
            String::new()
        }
    )];
    for m in &page.members {
        let name = if !m.display_name.trim().is_empty() {
            m.display_name.trim()
        } else if !m.username.trim().is_empty() {
            m.username.trim()
        } else {
            "未知成员"
        };
        let role = if m.is_owner { "（群主）" } else { "" };
        lines.push(format!("- {name}{role}"));
    }
    lines.join("\n")
}

pub(crate) fn format_moments_summary(page: &wxlink_vault::MomentsPage) -> String {
    if page.posts.is_empty() {
        return "朋友圈中未找到匹配内容。".to_string();
    }
    let mut lines = Vec::with_capacity(page.posts.len() + 1);
    lines.push(format!(
        "共命中 {} 条朋友圈（本次显示 {} 条）：",
        page.total,
        page.posts.len()
    ));
    for p in &page.posts {
        let author = if !p.nickname.trim().is_empty() {
            p.nickname.trim()
        } else {
            p.user_name.trim()
        };
        let mut body = p.text.trim().replace('\n', " ");
        if !p.share_title.trim().is_empty() {
            if !body.is_empty() {
                body.push_str(" | ");
            }
            body.push_str("分享：");
            body.push_str(p.share_title.trim());
        }
        if body.is_empty() && !p.media.is_empty() {
            body = format!("[含 {} 个媒体附件]", p.media.len());
        }
        lines.push(format!("- [{}] {}: {}", p.time_text, author, body));
    }
    lines.join("\n")
}

pub(crate) fn format_favorites_summary(page: &wxlink_vault::FavoritesPage) -> String {
    if page.favorites.is_empty() {
        return "收藏夹中未找到匹配内容。".to_string();
    }
    let mut lines = Vec::with_capacity(page.favorites.len() + 1);
    lines.push(format!(
        "共命中 {} 条收藏（本次显示 {} 条）：",
        page.total,
        page.favorites.len()
    ));
    for f in &page.favorites {
        // 绝不把解析损坏的收藏项原始内容回喂给模型。
        if f.parse_error {
            lines.push(format!(
                "- [{}][{}] （内容解析失败，已跳过正文）",
                f.update_time_text, f.type_name
            ));
            continue;
        }
        let title = f.title.trim();
        let desc = f.description.trim().replace('\n', " ");
        let tag_part = if f.tags.is_empty() {
            String::new()
        } else {
            format!(" #{}", f.tags.join(" #"))
        };
        let main = match (title.is_empty(), desc.is_empty()) {
            (false, false) => format!("{title} — {desc}"),
            (false, true) => title.to_string(),
            (true, false) => desc,
            (true, true) => "(无文本摘要)".to_string(),
        };
        lines.push(format!(
            "- [{}][{}] {}{tag_part}",
            f.update_time_text, f.type_name, main
        ));
    }
    lines.join("\n")
}

fn bad_param_msg(key: &str, want: &str) -> ErrorInfo {
    ErrorInfo::new(
        "bad_params",
        format!("参数 {key} 应为 {want}，实际缺失、类型或取值不符"),
    )
}

fn strict_opt_i64(
    p: &Map<String, Value>,
    key: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, ErrorInfo> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| bad_param_msg(key, &format!("{min}..={max} 之间的整数")))?;
            if n < min || n > max {
                return Err(bad_param_msg(key, &format!("{min}..={max} 之间的整数")));
            }
            Ok(Some(n))
        }
    }
}

fn opt_string(p: &Map<String, Value>, key: &str) -> Result<Option<String>, ErrorInfo> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad_param_msg(key, "字符串")),
    }
}

fn opt_usize_param(
    p: &Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
    default: usize,
) -> Result<usize, ErrorInfo> {
    let Some(n) = strict_opt_i64(p, key, min as i64, max as i64)? else {
        return Ok(default);
    };
    usize::try_from(n).map_err(|_| bad_param_msg(key, &format!("{min}..={max} 之间的整数")))
}

fn parse_contact_kind(p: &Map<String, Value>) -> Result<String, ErrorInfo> {
    let raw = opt_string(p, "kind")?.unwrap_or_else(|| "friend".to_string());
    let normalized = raw.trim().to_ascii_lowercase();
    let normalized = if normalized.is_empty() {
        "friend".to_string()
    } else {
        normalized
    };
    if !CONTACT_KINDS.contains(&normalized.as_str()) {
        return Err(bad_param_msg("kind", &CONTACT_KINDS.join("/")));
    }
    Ok(normalized)
}

fn parse_time_param(p: &Map<String, Value>, key: &str) -> Result<Option<i64>, ErrorInfo> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| bad_param_msg(key, "Unix 秒整数、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS")),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(bad_param_msg(key, "非空时间字符串或 Unix 秒整数"));
            }
            wxlink_vault::parse_time_value(&Value::String(trimmed.to_string()))
                .map(Some)
                .ok_or_else(|| bad_param_msg(key, "Unix 秒、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS"))
        }
        Some(_) => Err(bad_param_msg(
            key,
            "Unix 秒整数、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS",
        )),
    }
}

fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn effective_after(after: Option<i64>, days: Option<i64>) -> Option<i64> {
    let by_days = days.map(|d| now_unix_seconds().saturating_sub(d.saturating_mul(86_400)));
    match (by_days, after) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, a) => a,
    }
}

fn validate_time_range(after: Option<i64>, before: Option<i64>) -> Result<(), ErrorInfo> {
    if let (Some(a), Some(b)) = (after, before) {
        if a > b {
            return Err(bad_param_msg(
                "after_time",
                &format!(
                    "早于或等于 before_time（after_time={a} 晚于 before_time={b}，时间范围为空）"
                ),
            ));
        }
    }
    Ok(())
}

fn parse_contacts_query(p: &Map<String, Value>) -> Result<ContactQuery, ErrorInfo> {
    Ok(ContactQuery {
        kind: parse_contact_kind(p)?,
        query: opt_string(p, "query")?.unwrap_or_default(),
        limit: opt_usize_param(p, "limit", 1, 500, 50)?,
        offset: opt_usize_param(p, "offset", 0, i64::MAX as u64, 0)?,
    })
}

fn parse_moments_query(p: &Map<String, Value>) -> Result<MomentQuery, ErrorInfo> {
    let days = strict_opt_i64(p, "days", 1, i64::MAX)?;
    let after_time = effective_after(parse_time_param(p, "after_time")?, days);
    let before_time = parse_time_param(p, "before_time")?;
    validate_time_range(after_time, before_time)?;
    Ok(MomentQuery {
        query: opt_string(p, "query")?.unwrap_or_default(),
        user: opt_string(p, "user")?.and_then(|s| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        }),
        after_time,
        before_time,
        limit: opt_usize_param(p, "limit", 1, 200, 20)?,
        offset: opt_usize_param(p, "offset", 0, i64::MAX as u64, 0)?,
    })
}

fn parse_favorites_query(p: &Map<String, Value>) -> Result<FavoriteQuery, ErrorInfo> {
    let fav_type = match p.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(FavoriteType::parse(s).ok_or_else(|| {
            bad_param_msg("type", "已知收藏类型名（text/image/link/file 等）或整数")
        })?),
        Some(Value::Number(n)) => Some(
            n.as_i64()
                .ok_or_else(|| bad_param_msg("type", "整数类型编号或已知类型名字符串"))?,
        ),
        Some(_) => return Err(bad_param_msg("type", "类型名字符串或整数")),
    };
    let days = strict_opt_i64(p, "days", 1, i64::MAX)?;
    let after_time = effective_after(parse_time_param(p, "after_time")?, days);
    let before_time = parse_time_param(p, "before_time")?;
    validate_time_range(after_time, before_time)?;
    Ok(FavoriteQuery {
        query: opt_string(p, "query")?.unwrap_or_default(),
        fav_type,
        tag: opt_string(p, "tag")?.and_then(|s| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        }),
        after_time,
        before_time,
        limit: opt_usize_param(p, "limit", 1, 500, 20)?,
        offset: opt_usize_param(p, "offset", 0, i64::MAX as u64, 0)?,
    })
}

fn parse_group_query(p: &Map<String, Value>) -> Result<GroupQuery, ErrorInfo> {
    let group = match p.get("group") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Err(bad_param_msg(
                "group",
                "非空字符串（群 wxid 或唯一精确群名/备注）",
            ))
        }
    };
    Ok(GroupQuery {
        group,
        limit: opt_usize_param(p, "limit", 1, 1000, 100)?,
        offset: opt_usize_param(p, "offset", 0, i64::MAX as u64, 0)?,
    })
}

fn outer_snapshot_error(e: &WxError) -> ErrorInfo {
    if matches!(e, WxError::NotRunning) {
        crate::dispatch::map_error(e)
    } else {
        ErrorInfo::new("snapshot_unavailable", format!("零注入只读快照不可用：{e}"))
    }
}

fn vault_error_info(e: VaultError, group_op: bool) -> ErrorInfo {
    match e {
        VaultError::InvalidArgument(m) => ErrorInfo::new("bad_params", m),
        VaultError::NotFound(m) => {
            if group_op {
                ErrorInfo::new("group_not_found", m)
            } else {
                ErrorInfo::new("database_error", m)
            }
        }
        VaultError::Unavailable(m) => ErrorInfo::new("snapshot_unavailable", m),
        VaultError::Schema(m) => ErrorInfo::new("schema_invalid", m),
        VaultError::Invalid(m) => ErrorInfo::new(
            "database_error",
            format!("扩展库不是有效的明文 SQLite：{m}"),
        ),
        VaultError::Database(err) => {
            ErrorInfo::new("database_error", format!("扩展库只读查询失败：{err}"))
        }
        VaultError::Io(err) => {
            ErrorInfo::new("database_error", format!("读取扩展库文件失败：{err}"))
        }
        VaultError::Other(m) => ErrorInfo::new("database_error", m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::json;
    use wxlink_core::error::WxError;
    use wxlink_core::payload_ipc;
    use wxlink_core::service::{Config, ReadBackend};
    use wxlink_ipc::{Request, Response, PROTO_VERSION};

    use crate::engine::Engine;
    use crate::read_pool::ReadPools;

    fn contact_sql() -> &'static str {
        r#"
CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, nick_name TEXT, remark TEXT);
CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
CREATE TABLE stranger(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, nick_name TEXT, remark TEXT);
INSERT INTO contact VALUES
 (1,'wxid_friend1',1,'ali1',1,0,0,'Nick1','老张'),
 (2,'wxid_cache2',3,'',4,0,0,'CacheNick',''),
 (3,'room1@chatroom',2,'',2,0,0,'测试群',''),
 (4,'gh_demo',1,'',3,0,24,'公众号甲','');
INSERT INTO chat_room VALUES (10,'room1@chatroom','wxid_friend1',NULL);
INSERT INTO chatroom_member VALUES (10,1),(10,2);
INSERT INTO stranger VALUES (50,'wxid_stranger1',4,'',4,0,0,'陌生人昵称','');
"#
    }

    fn sns_sql() -> &'static str {
        r#"
CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT, pack_info_buf TEXT);
INSERT INTO SnsTimeLine(tid, user_name, content) VALUES
 (-100, 'wxid_friend1', '<SnsDataItem><TimelineObject><id>100</id><username>wxid_friend1</username><createTime>1700000000</createTime><contentDesc>周末随拍</contentDesc><ContentObject><type>3</type><title>好文标题</title><description>摘要文字</description><contentUrl>https://mp.weixin.qq.com/s?__biz=abc&amp;chksm=secret&amp;mid=1</contentUrl></ContentObject></TimelineObject><LocalExtraInfo><nickname>昵称甲</nickname></LocalExtraInfo></SnsDataItem>'),
 (-101, 'wxid_friend1', '<SnsDataItem><TimelineObject><createTime>1700000100</createTime><contentDesc>半截正文');
"#
    }

    fn fav_sql() -> &'static str {
        r#"
CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, source_id TEXT, fromusr TEXT, realchatname TEXT, star INTEGER);
INSERT INTO fav_db_item VALUES
 (1, 99, 1, 1700000500, '<favitem type="1"><desc>收藏正文</desc><source><fromusr>wxid_friend1</fromusr></source><taglist><tag>worktag</tag></taglist><cdn_datakey>SECRETKEY</cdn_datakey></favitem>', 'src-1', 'wxid_friend1', '', 0);
"#
    }

    struct ExtBackend {
        setups: HashMap<String, String>,
        missing: Mutex<BTreeSet<String>>,
        prep_calls: AtomicUsize,
    }

    impl ExtBackend {
        fn full() -> Arc<Self> {
            Self::with_setups(HashMap::from([
                ("contact.db".to_string(), contact_sql().to_string()),
                ("sns.db".to_string(), sns_sql().to_string()),
                ("favorite.db".to_string(), fav_sql().to_string()),
            ]))
        }

        fn with_setups(setups: HashMap<String, String>) -> Arc<Self> {
            Arc::new(Self {
                setups,
                missing: Mutex::new(BTreeSet::new()),
                prep_calls: AtomicUsize::new(0),
            })
        }
    }

    impl ReadBackend for ExtBackend {
        fn call(&self, _op: &payload_ipc::Op) -> wxlink_core::error::Result<Value> {
            Ok(json!({}))
        }

        fn mode(&self) -> &'static str {
            "test_ext_snapshot"
        }

        fn with_plain_dbs(
            &self,
            dbs: &[String],
            f: &mut dyn FnMut(&[&rusqlite::Connection]) -> wxlink_core::error::Result<Value>,
        ) -> wxlink_core::error::Result<Value> {
            self.prep_calls.fetch_add(1, Ordering::SeqCst);
            {
                let missing = self.missing.lock().unwrap_or_else(|e| e.into_inner());
                for db in dbs {
                    if missing.contains(db) || !self.setups.contains_key(db) {
                        return Err(WxError::Database(format!("测试库 {db} 无法取得快照密钥")));
                    }
                }
            }
            let mut owned = Vec::with_capacity(dbs.len());
            for db in dbs {
                let conn = rusqlite::Connection::open_in_memory()
                    .map_err(|e| WxError::Database(e.to_string()))?;
                if let Some(sql) = self.setups.get(db) {
                    conn.execute_batch(sql)
                        .map_err(|e| WxError::Database(format!("测试库初始化 SQL 失败: {e}")))?;
                }
                conn.pragma_update(None, "query_only", "ON")
                    .map_err(|e| WxError::Database(e.to_string()))?;
                owned.push(conn);
            }
            let refs: Vec<&rusqlite::Connection> = owned.iter().collect();
            f(&refs)
        }
    }

    fn svc_of(backend: Arc<ExtBackend>) -> Service {
        Service::new(Config::default()).with_read_backend(backend)
    }

    fn params_of(v: Value) -> Map<String, Value> {
        v.as_object().expect("测试参数必须是对象").clone()
    }

    #[test]
    fn ext_read_params_are_strictly_validated_before_snapshot_prep() {
        let backend = ExtBackend::full();
        let svc = svc_of(backend.clone());

        let bad_cases: Vec<(Op, Value, &str)> = vec![
            (Op::Contacts, json!({"kind": "bogus"}), "kind"),
            (Op::Contacts, json!({"kind": 1}), "kind"),
            (Op::Contacts, json!({"limit": 0}), "limit"),
            (Op::Contacts, json!({"limit": 501}), "limit"),
            (Op::Contacts, json!({"limit": -1}), "limit"),
            (Op::Contacts, json!({"limit": "20"}), "limit"),
            (Op::Contacts, json!({"offset": -1}), "offset"),
            (Op::Contacts, json!({"offset": 1.5}), "offset"),
            (Op::Contacts, json!({"query": 123}), "query"),
            (Op::Moments, json!({"limit": 0}), "limit"),
            (Op::Moments, json!({"limit": 201}), "limit"),
            (Op::Moments, json!({"days": 0}), "days"),
            (Op::Moments, json!({"days": "7"}), "days"),
            (
                Op::Moments,
                json!({"after_time": "2024-02-30"}),
                "after_time",
            ),
            (Op::Moments, json!({"after_time": "abc"}), "after_time"),
            (
                Op::Moments,
                json!({"after_time": 1700000200, "before_time": 1700000100}),
                "after_time",
            ),
            (Op::Favorites, json!({"type": "not_a_fav_type"}), "type"),
            (Op::Favorites, json!({"type": 1.5}), "type"),
            (Op::Favorites, json!({"limit": 0}), "limit"),
            (Op::Favorites, json!({"limit": 501}), "limit"),
            (Op::GroupMembers, json!({}), "group"),
            (Op::GroupMembers, json!({"group": "   "}), "group"),
            (Op::GroupMembers, json!({"group": 42}), "group"),
            (
                Op::GroupMembers,
                json!({"group": "room1@chatroom", "limit": 1001}),
                "limit",
            ),
        ];
        for (op, val, key_in_msg) in bad_cases {
            let err = handle(&svc, op, &params_of(val.clone()))
                .expect_err("非法参数必须在 handle 阶段拒绝");
            assert_eq!(
                err.code, "bad_params",
                "{op:?} {val} 错误码应为 bad_params: {err:?}"
            );
            assert!(
                err.message.contains(key_in_msg),
                "{op:?} {val} 错误消息应指出参数 {key_in_msg}: {}",
                err.message
            );
        }
        assert_eq!(
            backend.prep_calls.load(Ordering::SeqCst),
            0,
            "参数校验失败绝不能触发快照解密/复制"
        );
    }

    #[test]
    fn ext_read_contacts_groups_and_kind_all_work_on_synthetic_snapshot() {
        let svc = svc_of(ExtBackend::full());

        let friends = handle(&svc, Op::Contacts, &params_of(json!({}))).expect("默认好友查询成功");
        assert_eq!(friends["ok"], true);
        assert_eq!(friends["read_only"], true);
        assert_eq!(friends["source"], "readonly_snapshot");
        assert_eq!(friends["kind"], "friend");
        assert_eq!(friends["total"], 1);
        assert_eq!(friends["returned"], 1);
        assert_eq!(friends["contacts"][0]["username"], "wxid_friend1");
        assert_eq!(friends["contacts"][0]["display_name"], "老张");
        assert_eq!(friends["contacts"][0]["category"], "friend");
        assert_eq!(friends["contacts"][0]["is_friend"], true);

        let groups = handle(&svc, Op::Contacts, &params_of(json!({"kind": "GROUP"})))
            .expect("kind 大小写规范化后查群成功");
        assert_eq!(groups["kind"], "group");
        assert_eq!(groups["total"], 1);
        assert_eq!(groups["contacts"][0]["username"], "room1@chatroom");
        assert_eq!(groups["contacts"][0]["owner"], "wxid_friend1");
        assert_eq!(groups["contacts"][0]["member_count"], 2);
        assert_eq!(groups["contacts"][0]["in_chatroom"], true);

        let strangers = handle(&svc, Op::Contacts, &params_of(json!({"kind": "stranger"})))
            .expect("stranger 表查询成功");
        assert_eq!(strangers["total"], 1);
        assert_eq!(strangers["contacts"][0]["source_table"], "stranger");
        assert_eq!(strangers["contacts"][0]["category"], "stranger");

        let all = handle(&svc, Op::Contacts, &params_of(json!({"kind": "all"})))
            .expect("all 合并去重成功");
        assert_eq!(all["total"], 5, "contact 4 行 + stranger 未重叠 1 行");
        let cats: BTreeSet<String> = all["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["category"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            cats.len(),
            5,
            "应覆盖 friend/group/official/cached/stranger 五类: {cats:?}"
        );

        let by_alias = handle(
            &svc,
            Op::Contacts,
            &params_of(json!({"kind": "friend", "query": "ALI1"})),
        )
        .expect("alias 子串搜索");
        assert_eq!(by_alias["total"], 1);
    }

    #[test]
    fn ext_read_group_members_supports_name_and_wxid_and_not_found() {
        let svc = svc_of(ExtBackend::full());

        for input in ["room1@chatroom", "测试群"] {
            let v = handle(&svc, Op::GroupMembers, &params_of(json!({"group": input})))
                .expect("按 wxid 或唯一精确群名都应查到群成员");
            assert_eq!(v["group"], "room1@chatroom");
            assert_eq!(v["owner"], "wxid_friend1");
            assert_eq!(v["total"], 2);
            assert_eq!(v["unresolved_count"], 0);
            assert_eq!(v["returned"], 2);
        }

        let err = handle(
            &svc,
            Op::GroupMembers,
            &params_of(json!({"group": "nobody@chatroom"})),
        )
        .expect_err("不存在的群必须报错");
        assert_eq!(err.code, "group_not_found", "{err:?}");
    }

    #[test]
    fn ext_read_moments_and_favorites_parse_and_sanitize() {
        let svc = svc_of(ExtBackend::full());

        let m = handle(&svc, Op::Moments, &params_of(json!({"query": "好文"})))
            .expect("朋友圈查询成功");
        assert_eq!(m["ok"], true);
        assert_eq!(m["source"], "readonly_snapshot");
        assert_eq!(m["total"], 1, "分享标题应进入 query 匹配范围");
        assert_eq!(
            m["skipped_malformed"], 1,
            "截断 XML 必须计入 skipped_malformed"
        );
        assert_eq!(m["posts"][0]["share_title"], "好文标题");
        let share_url = m["posts"][0]["share_url"].as_str().unwrap_or("");
        assert!(
            share_url.starts_with("https://mp.weixin.qq.com/s?"),
            "{share_url}"
        );
        assert!(
            share_url.contains("__biz=abc") && share_url.contains("mid=1"),
            "{share_url}"
        );
        assert!(
            !share_url.contains("chksm"),
            "chksm 签名参数必须剥掉: {share_url}"
        );
        let m_text = serde_json::to_string(&m).unwrap_or_default();
        assert!(!m_text.contains("<SnsDataItem") && !m_text.contains("<TimelineObject"));

        let all_m = handle(&svc, Op::Moments, &params_of(json!({}))).expect("默认朋友圈成功");
        assert_eq!(all_m["total"], 1);
        assert_eq!(all_m["skipped_malformed"], 1);

        let f = handle(&svc, Op::Favorites, &params_of(json!({}))).expect("收藏查询成功");
        assert_eq!(f["ok"], true);
        assert_eq!(f["source"], "readonly_snapshot");
        assert_eq!(f["total"], 1);
        assert_eq!(f["contacts_available"], true);
        assert_eq!(f["favorites"][0]["from_name"], "老张");
        let f_text = serde_json::to_string(&f).unwrap_or_default();
        for forbidden in ["SECRETKEY", "<favitem", "<cdn_datakey>"] {
            assert!(!f_text.contains(forbidden), "收藏返回不得泄露 {forbidden}");
        }
        let tagged = handle(&svc, Op::Favorites, &params_of(json!({"tag": "worktag"})))
            .expect("标签过滤成功");
        assert_eq!(tagged["total"], 1);
    }

    #[test]
    fn ext_read_favorites_degrades_without_contact_and_maps_schema_and_snapshot_errors() {
        let backend = ExtBackend::full();
        backend
            .missing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("contact.db".to_string());
        let svc = svc_of(backend);

        let f = handle(&svc, Op::Favorites, &params_of(json!({})))
            .expect("contact.db 无密钥时收藏应降级而非失败");
        assert_eq!(f["contacts_available"], false);
        assert_eq!(f["favorites"][0]["from_user"], "wxid_friend1");
        assert_eq!(f["favorites"][0]["from_name"], "wxid_friend1");

        let err_c = handle(&svc, Op::Contacts, &params_of(json!({})))
            .expect_err("contact.db 不可用时报快照错误");
        assert_eq!(err_c.code, "snapshot_unavailable", "{err_c:?}");

        let mut bad_fav = HashMap::new();
        bad_fav.insert(
            "favorite.db".to_string(),
            "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY, type INTEGER, update_time INTEGER);"
                .to_string(),
        );
        let svc_bad_fav = svc_of(ExtBackend::with_setups(bad_fav));
        let err_schema = handle(&svc_bad_fav, Op::Favorites, &params_of(json!({})))
            .expect_err("缺必需列应报 schema_invalid");
        assert_eq!(err_schema.code, "schema_invalid", "{err_schema:?}");

        let mut bad_contact = HashMap::new();
        bad_contact.insert(
            "contact.db".to_string(),
            "CREATE TABLE contact(id INTEGER PRIMARY KEY, local_type INTEGER);".to_string(),
        );
        let svc_bad_contact = svc_of(ExtBackend::with_setups(bad_contact));
        let err_cs = handle(&svc_bad_contact, Op::Contacts, &params_of(json!({})))
            .expect_err("contact 缺列应报 schema_invalid");
        assert_eq!(err_cs.code, "schema_invalid", "{err_cs:?}");
    }

    #[test]
    fn ext_read_main_thread_and_worker_pool_paths_match() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-ext-read-pool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("建测试目录");
        let cfg = dir.join("bot-config.toml");
        std::fs::write(&cfg, "targets = []\nallow = []\n").expect("写测试配置");

        let backend = ExtBackend::full();
        let svc = svc_of(backend);
        let clients = Arc::new(Mutex::new(Vec::new()));
        let mut engine = Engine::new(cfg, clients);
        engine.replace_service_for_tests(svc);
        let mut pools = ReadPools::from_engine(&engine);

        let cases = [
            (Op::Contacts, json!({}), true),
            (Op::Contacts, json!({"limit": 0}), false),
            (Op::Moments, json!({"limit": 1}), true),
            (Op::Favorites, json!({"limit": 1}), true),
            (Op::GroupMembers, json!({"group": "room1@chatroom"}), true),
            (Op::GroupMembers, json!({"group": "nobody@chatroom"}), false),
        ];
        for (idx, (op, p, expect_ok)) in cases.into_iter().enumerate() {
            let req = Request {
                id: 900 + idx as u64,
                v: PROTO_VERSION,
                op: op.as_str().to_string(),
                params: params_of(p),
            };
            let main_resp: Response = crate::dispatch::dispatch_from(&mut engine, &req, None);
            assert_eq!(
                main_resp.ok, expect_ok,
                "主线程路径结果不符预期 {op:?}: {main_resp:?}"
            );

            let (tx, rx) = std::sync::mpsc::channel();
            let pending = crate::Pending {
                client_id: 1,
                req: req.clone(),
                reply: tx,
            };
            assert!(
                pools.try_dispatch(&pending),
                "{op:?} 必须交给后台只读 worker 池执行，不能留在主线程"
            );
            let worker_resp = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker 必须在超时内回包");
            assert_eq!(worker_resp.ok, main_resp.ok, "{op:?} ok 不一致");
            assert_eq!(worker_resp.data, main_resp.data, "{op:?} data 不一致");
            assert_eq!(worker_resp.error, main_resp.error, "{op:?} error 不一致");
        }

        pools.stop();
        drop(pools);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn agent_summary_formatters_omit_parse_errors_and_mark_group_owner() {
        let g = wxlink_vault::GroupMembersView {
            group: "123@chatroom".into(),
            owner: "wxid_boss".into(),
            total: 3,
            unresolved_count: 1,
            members: vec![
                wxlink_vault::GroupMemberView {
                    display_name: "老板".into(),
                    username: "wxid_boss".into(),
                    is_owner: true,
                    ..Default::default()
                },
                wxlink_vault::GroupMemberView {
                    display_name: "阿宁".into(),
                    username: "wxid_aning".into(),
                    is_owner: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let gs = format_group_members_summary(&g);
        assert!(gs.contains("老板（群主）"));
        assert!(gs.contains("未解析 1 人"));

        let mp = wxlink_vault::MomentsPage {
            total: 1,
            posts: vec![wxlink_vault::MomentView {
                nickname: "小明".into(),
                time_text: "2026-12-28 10:00".into(),
                text: "今天天气真好".into(),
                share_title: "好文推荐".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let ms = format_moments_summary(&mp);
        assert!(ms.contains("小明") && ms.contains("分享：好文推荐"));

        let fp = wxlink_vault::FavoritesPage {
            total: 2,
            favorites: vec![
                wxlink_vault::FavoriteView {
                    type_name: "链接".into(),
                    update_time_text: "2026-12-27".into(),
                    title: "Rust 手册".into(),
                    tags: vec!["技术".into()],
                    ..Default::default()
                },
                wxlink_vault::FavoriteView {
                    type_name: "笔记".into(),
                    update_time_text: "2026-12-26".into(),
                    description: "SECRET_RAW_XML_MUST_NOT_LEAK".into(),
                    parse_error: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let fs = format_favorites_summary(&fp);
        assert!(fs.contains("Rust 手册") && fs.contains("#技术"));
        assert!(!fs.contains("SECRET_RAW_XML_MUST_NOT_LEAK"));
        assert!(fs.contains("已跳过正文"));
    }

    #[test]
    fn verify_service_account_blocks_mismatch_and_allows_match_or_unknown() {
        struct FixedRootBackend(Option<std::path::PathBuf>);
        impl wxlink_core::service::ReadBackend for FixedRootBackend {
            fn call(
                &self,
                _op: &wxlink_core::payload_ipc::Op,
            ) -> wxlink_core::error::Result<serde_json::Value> {
                Err(wxlink_core::error::WxError::Other("unused".into()))
            }
            fn mode(&self) -> &'static str {
                "test"
            }
            fn account_root(&self) -> Option<std::path::PathBuf> {
                self.0.clone()
            }
        }

        let svc_a = Service::new(wxlink_core::service::Config::default()).with_read_backend(
            std::sync::Arc::new(FixedRootBackend(Some(std::path::PathBuf::from(
                r"C:\Users\demo\Documents\xwechat_files\wxid_alice_1234",
            )))),
        );
        assert!(verify_service_account(&svc_a, "").is_ok());
        assert!(verify_service_account(&svc_a, "wxid_alice").is_ok());
        let err = verify_service_account(&svc_a, "wxid_bob").unwrap_err();
        assert!(err.contains("account_mismatch"), "err={err}");
        assert!(err.contains("wxid_alice") && err.contains("wxid_bob"));

        let svc_custom = Service::new(wxlink_core::service::Config::default()).with_read_backend(
            std::sync::Arc::new(FixedRootBackend(Some(std::path::PathBuf::from(
                r"D:\custom_backup_account",
            )))),
        );
        assert!(verify_service_account(&svc_custom, "wxid_bob").is_ok());
    }
}
