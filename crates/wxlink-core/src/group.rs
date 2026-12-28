//! 群成员昵称解析。
//!
//! # 问题
//!
//! 群聊消息的内容前缀里存的是 `wxid_xxx`，
//! 直接显示成 wxid 对用户没有任何意义：
//!
//! ```text
//! [1794237301] wxid_demomember3: 这的话用大平板更好啊
//! ```
//!
//! 要变成「张三: 这的话用大平板更好啊」。
//!
//! # 数据结构（实测）
//!
//! ```text
//! contact.db
//!   contact(id INTEGER PRIMARY KEY, username TEXT, nick_name TEXT, remark TEXT, ...)
//!   chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB)
//!   chatroom_member(room_id INTEGER, member_id INTEGER)
//! ```
//!
//! 关键：**`chatroom_member.member_id` 就是 `contact.id`**（实测对齐）。
//! `chat_room.id` 是群的内部 id（比如 90000000003@chatroom -> 6367）。
//!
//! # 踩过的坑
//!
//! 一开始以为要查 `name2id` 的 rowid，结果：
//!
//! - `name2id` 是 `username TEXT PRIMARY KEY`，
//!   **没有可用的 rowid 别名**，写 `SELECT rowid FROM name2id` 直接 prepare 失败
//! - 也不能给 `name2id` 起别名（`n.user_name` 报语法/解析错误）
//!
//! 正确做法是直接用 `contact.id`。
//!
//! # 缓存
//!
//! 解析一次要查两张表（`chat_room` + `chatroom_member` + `contact`），
//! 每次读消息都查会很慢。所以按群缓存，进程内复用。

use std::collections::HashMap;

use crate::error::Result;
use crate::service::Service;

/// 群成员：wxid -> 显示名
#[derive(Debug, Clone, Default)]
pub struct MemberNames {
    /// wxid -> 昵称（优先备注，其次昵称，最后 wxid 本身）
    pub names: HashMap<String, String>,
}

impl MemberNames {
    /// 取显示名；查不到就退回 wxid。
    pub fn display<'a>(&'a self, wxid: &'a str) -> &'a str {
        self.names.get(wxid).map(|s| s.as_str()).unwrap_or(wxid)
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

pub use wxlink_message::contact::pick_display_name_with_group;
pub use wxlink_message::group::{
    parse_room_admin_wxids, parse_room_admin_wxids_hex, parse_room_ext_buffer_hex,
    parse_room_ext_buffer_nicks,
};

/// 一个群的群主与群管理员身份集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomRoles {
    pub owner: String,
    pub admins: std::collections::HashSet<String>,
}

impl RoomRoles {
    /// 发送者在群内的身份标签：群主优先于群管理员；普通成员或私聊返回 `None`。
    pub fn role_label(&self, sender_wxid: &str) -> Option<&'static str> {
        let s = sender_wxid.trim();
        if s.is_empty() {
            return None;
        }
        if !self.owner.is_empty() && s == self.owner {
            Some("群主")
        } else if self.admins.contains(s) {
            Some("群管理")
        } else {
            None
        }
    }

    pub fn is_empty(&self) -> bool {
        self.owner.is_empty() && self.admins.is_empty()
    }
}

/// 零注入只读快照解析群的群主（`chat_room.owner`）与群管理员（`ext_buffer` 顶层 field 5）。
/// 查询失败或群不存在时返回空 `RoomRoles`（不编造身份）。
pub fn resolve_room_roles(svc: &Service, room_wxid: &str) -> RoomRoles {
    let mut out = RoomRoles::default();
    let room = room_wxid.trim();
    if room.is_empty() || !room.ends_with("@chatroom") {
        return out;
    }
    let esc = room.replace('\'', "''");
    let sql =
        format!("SELECT owner, hex(ext_buffer) FROM chat_room WHERE username = '{esc}' LIMIT 1");
    let Ok(res) = svc.sql("contact.db", &sql) else {
        return out;
    };
    for r in res {
        if let Some(row) = r.rows.first() {
            if let Some(owner) = row.first() {
                out.owner = owner.trim().to_string();
            }
            if let Some(ext_hex) = row.get(1) {
                for a in parse_room_admin_wxids_hex(ext_hex) {
                    if a != out.owner {
                        out.admins.insert(a);
                    }
                }
            }
            break;
        }
    }
    out
}
/// 解析一个群的成员昵称（备注 > 群昵称 > 微信昵称 > 微信号）。
///
/// 返回空表不代表群里没人 —— 可能只是库没打开。调用方要能接受空结果。
pub fn resolve_members(svc: &Service, room_wxid: &str) -> Result<MemberNames> {
    let mut out = MemberNames::default();

    // 1) 群内部 id + 群成员专属群昵称 protobuf（ext_buffer）
    let esc = room_wxid.replace('\'', "''");
    let sql = format!("SELECT id, hex(ext_buffer) FROM chat_room WHERE username = '{esc}' LIMIT 1");
    let mut room_id: Option<i64> = None;
    let mut group_nicks = HashMap::new();
    for r in svc.sql("contact.db", &sql)? {
        if let Some(row) = r.rows.first() {
            room_id = row.first().and_then(|v| v.parse().ok());
            if let Some(ext_hex) = row.get(1) {
                group_nicks = parse_room_ext_buffer_hex(ext_hex);
            }
            if room_id.is_some() {
                break;
            }
        }
    }
    let Some(room_id) = room_id else {
        return Ok(out);
    };

    // 2) 成员 id 列表 -> contact.id 直接关联
    //
    // 注意：**不能用 name2id**（实测 prepare 失败），
    // chatroom_member.member_id 就是 contact.id。
    let sql = format!(
        "SELECT c.username, c.nick_name, c.remark, c.alias FROM chatroom_member cm \
         JOIN contact c ON c.id = cm.member_id WHERE cm.room_id = {room_id}"
    );
    let rows = match svc.sql("contact.db", &sql) {
        Ok(r) => r,
        Err(_) => return Ok(out),
    };
    for r in rows {
        for row in &r.rows {
            if row.len() < 3 {
                continue;
            }
            let wxid = row[0].trim();
            if wxid.is_empty() {
                continue;
            }
            let alias = row.get(3).map(|s| s.trim()).unwrap_or("");
            let gnick = group_nicks.get(wxid).map(|s| s.as_str());
            // 显示名优先级：备注 > 群昵称 > 微信昵称 > 微信号 > wxid
            let name = pick_display_name_with_group(row[2].trim(), gnick, row[1].trim(), alias)
                .unwrap_or_else(|| wxid.to_string());
            out.names.insert(wxid.to_string(), name);
        }
    }

    Ok(out)
}

/// wxid -> (remark, nick, alias)
type RawContactMap = HashMap<String, (String, String, String)>;
type RoomGroupNicks = HashMap<String, HashMap<String, String>>;

/// 一次拉取一批 wxid 的 contact / stranger 原始字段与各群群昵称，供单群和跨群调用复用。
///
/// 群昵称按群名隔离在 `group_nicks_by_room` 里，contact/stranger 字段跨群一致可全局复用；
/// 查询失败容错与原单群实现一致：contact 查询失败置 `had_error`，stranger / ext 失败静默降级。
fn resolve_contacts_and_group_nicks(
    svc: &Service,
    all_uniq: &[String],
    chat_rooms: &[String],
) -> (RawContactMap, RoomGroupNicks, bool) {
    let mut contact_queries: Vec<(String, String)> = Vec::new();
    for chunk in all_uniq.chunks(80) {
        let list = chunk
            .iter()
            .map(|s| format!("'{}'", s.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        contact_queries.push((
            "contact.db".to_string(),
            format!(
                "SELECT username, nick_name, remark, alias FROM contact WHERE username IN ({list})"
            ),
        ));
    }
    let contact_query_count = contact_queries.len();

    let mut queries = contact_queries;
    for chunk in chat_rooms.chunks(80) {
        let list = chunk
            .iter()
            .map(|s| format!("'{}'", s.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        queries.push((
            "contact.db".to_string(),
            format!("SELECT username, hex(ext_buffer) FROM chat_room WHERE username IN ({list})"),
        ));
    }
    let ext_start = contact_query_count;
    let ext_query_count = queries.len() - ext_start;

    let mut had_error = false;
    let Ok(results) = svc.sql_batch(queries) else {
        return (HashMap::new(), HashMap::new(), true);
    };

    let mut group_nicks_by_room: RoomGroupNicks = HashMap::new();
    for r in results.iter().skip(ext_start).take(ext_query_count) {
        if r.error.is_some() {
            continue;
        }
        for row in &r.rows {
            if row.len() < 2 {
                continue;
            }
            let room = row[0].trim();
            if room.is_empty() || group_nicks_by_room.contains_key(room) {
                continue;
            }
            group_nicks_by_room.insert(room.to_string(), parse_room_ext_buffer_hex(&row[1]));
        }
    }

    let mut raw_contacts: RawContactMap = HashMap::new();
    for r in results.iter().take(ext_start) {
        if r.error.is_some() {
            had_error = true;
            continue;
        }
        for row in &r.rows {
            if row.len() < 3 {
                continue;
            }
            let wxid = row[0].trim();
            if wxid.is_empty() {
                continue;
            }
            raw_contacts.insert(
                wxid.to_string(),
                (
                    row[2].trim().to_string(),
                    row[1].trim().to_string(),
                    row.get(3).map(|s| s.trim()).unwrap_or("").to_string(),
                ),
            );
        }
    }

    // stranger 表兜底（非好友群成员可能仅存在 stranger 里）：合并成一次 sql_batch，
    // 失败仅放弃本轮 stranger 补全，不污染 contact 的 had_error 语义。
    let missing_in_contact: Vec<String> = all_uniq
        .iter()
        .filter(|w| !raw_contacts.contains_key(w.as_str()))
        .cloned()
        .collect();
    if !missing_in_contact.is_empty() {
        let mut stranger_queries: Vec<(String, String)> = Vec::new();
        for chunk in missing_in_contact.chunks(80) {
            let list = chunk
                .iter()
                .map(|s| format!("'{}'", s.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            stranger_queries.push((
                "contact.db".to_string(),
                format!(
                    "SELECT username, nick_name, remark, alias FROM stranger WHERE username IN ({list})"
                ),
            ));
        }
        if let Ok(rs) = svc.sql_batch(stranger_queries) {
            for r in rs {
                if r.error.is_some() {
                    continue;
                }
                for row in &r.rows {
                    if row.len() < 3 {
                        continue;
                    }
                    let wxid = row[0].trim();
                    if !wxid.is_empty() && !raw_contacts.contains_key(wxid) {
                        raw_contacts.insert(
                            wxid.to_string(),
                            (
                                row[2].trim().to_string(),
                                row[1].trim().to_string(),
                                row.get(3).map(|s| s.trim()).unwrap_or("").to_string(),
                            ),
                        );
                    }
                }
            }
        }
    }

    (raw_contacts, group_nicks_by_room, had_error)
}

/// 把一批 wxid 批量解析成昵称（可选绑定某个群聊，优先级：备注 > 群昵称 > 微信昵称 > 微信号）。
///
/// 区分"真查不到"和"contact.db 忙碌/查询失败"，防止失败结果被长期缓存；
/// 若 `contact` 未命中还会回查一次 `stranger` 表。
pub fn try_resolve_wxids_in_room(
    svc: &Service,
    room_wxid: Option<&str>,
    wxids: &[String],
) -> (HashMap<String, String>, bool) {
    let mut out = HashMap::new();
    let mut uniq: Vec<String> = wxids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    uniq.sort_unstable();
    uniq.dedup();
    if uniq.is_empty() {
        return (out, false);
    }

    let room = room_wxid
        .map(str::trim)
        .filter(|s| s.ends_with("@chatroom"))
        .map(str::to_string);
    let chat_rooms: Vec<String> = room.iter().cloned().collect();
    let (raw_contacts, group_nicks_by_room, had_error) =
        resolve_contacts_and_group_nicks(svc, &uniq, &chat_rooms);
    let group_nicks = room.as_deref().and_then(|r| group_nicks_by_room.get(r));

    for wxid in &uniq {
        let gnick = group_nicks
            .and_then(|m| m.get(wxid.as_str()))
            .map(|s| s.as_str());
        let name = if let Some((remark, nick, alias)) = raw_contacts.get(wxid.as_str()) {
            pick_display_name_with_group(remark, gnick, nick, alias)
        } else {
            gnick.map(str::to_string)
        };
        if let Some(name) = name {
            out.insert(wxid.clone(), name);
        }
    }
    (out, had_error)
}

/// 跨多个群（key 里的 `None` 表示非群聊）一次性批量解析显示名，避免逐群 N+1 查询。
///
/// 返回 `((请求传入的 room, wxid), 显示名)`：contact/stranger 全局去重合并查一轮，
/// 各群 `ext_buffer` 也在同一轮 `sql_batch` 查出，但群昵称只在对应群内参与优先级拼接。
pub(crate) fn try_resolve_wxids_in_rooms(
    svc: &Service,
    requests: &[(Option<String>, Vec<String>)],
) -> (HashMap<(Option<String>, String), String>, bool) {
    let mut normalized: Vec<(Option<String>, Option<String>, Vec<String>)> =
        Vec::with_capacity(requests.len());
    let mut all_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut room_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for (room_opt, wxids) in requests {
        let room = room_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| s.ends_with("@chatroom"))
            .map(str::to_string);
        if let Some(r) = &room {
            room_set.insert(r.clone());
        }
        let mut uniq: Vec<String> = wxids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        uniq.sort_unstable();
        uniq.dedup();
        for u in &uniq {
            all_set.insert(u.clone());
        }
        normalized.push((room_opt.clone(), room, uniq));
    }

    let all_uniq: Vec<String> = all_set.into_iter().collect();
    let chat_rooms: Vec<String> = room_set.into_iter().collect();
    if all_uniq.is_empty() {
        return (HashMap::new(), false);
    }
    let (raw_contacts, group_nicks_by_room, had_error) =
        resolve_contacts_and_group_nicks(svc, &all_uniq, &chat_rooms);

    let mut out = HashMap::new();
    for (key_room, chat_room, uniq) in normalized {
        let group_nicks = chat_room
            .as_deref()
            .and_then(|r| group_nicks_by_room.get(r));
        for wxid in uniq {
            let gnick = group_nicks
                .and_then(|m| m.get(wxid.as_str()))
                .map(|s| s.as_str());
            let name = if let Some((remark, nick, alias)) = raw_contacts.get(wxid.as_str()) {
                pick_display_name_with_group(remark, gnick, nick, alias)
            } else {
                gnick.map(str::to_string)
            };
            if let Some(name) = name {
                out.insert((key_room.clone(), wxid), name);
            }
        }
    }
    (out, had_error)
}

/// 把一批 wxid 批量解析成昵称（跨群）。返回 `(映射表, 是否发生过查询失败)`。
///
/// 区分"真查不到"和"contact.db 忙碌/查询失败"，防止失败结果被长期缓存。
pub fn try_resolve_wxids(svc: &Service, wxids: &[String]) -> (HashMap<String, String>, bool) {
    try_resolve_wxids_in_room(svc, None, wxids)
}

/// 把一批 wxid 批量解析成昵称（跨群）。
///
/// 用途：读消息时拿到一堆 group_sender，一次查完再显示。
pub fn resolve_wxids(svc: &Service, wxids: &[String]) -> HashMap<String, String> {
    try_resolve_wxids(svc, wxids).0
}

/// 根据未命名群聊的成员列表拼出一个可读的群显示名（例如「张三、李四（群聊）」）。
///
/// 优先跳过本机自己的账号；若排除后无其他人再回退到全部成员；最多取 3 个名字。
pub fn format_chatroom_fallback_title(
    members: &[(String, String)],
    own_wxid: Option<&str>,
) -> Option<String> {
    let pick_names = |skip_self: bool| -> (Vec<String>, usize) {
        let mut names = Vec::new();
        let mut total = 0usize;
        for (wxid, disp) in members {
            let w = wxid.trim();
            if w.is_empty() {
                continue;
            }
            if skip_self && own_wxid.is_some_and(|o| !o.is_empty() && o == w) {
                continue;
            }
            let d = disp.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}');
            let candidate = if !d.is_empty() { d } else { w };
            total += 1;
            if names.len() < 3 && !names.iter().any(|x| x == candidate) {
                names.push(candidate.to_string());
            }
        }
        (names, total)
    };

    let (mut names, mut total) = pick_names(true);
    if names.is_empty() {
        (names, total) = pick_names(false);
    }
    if names.is_empty() {
        return None;
    }
    let joined = names.join("、");
    if total > names.len() {
        Some(format!("{joined} 等（群聊）"))
    } else {
        Some(format!("{joined}（群聊）"))
    }
}

/// 为没有群名和备注的 `@chatroom` 批量从群成员生成可读显示名（只走一次或少数几次 contact.db 查询）。
pub fn resolve_unnamed_chatrooms(
    svc: &Service,
    room_wxids: &[String],
    own_wxid: Option<&str>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut uniq: Vec<&str> = room_wxids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && s.ends_with("@chatroom"))
        .collect();
    uniq.sort_unstable();
    uniq.dedup();
    if uniq.is_empty() {
        return out;
    }

    let mut by_room: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for chunk in uniq.chunks(60) {
        let in_list = chunk
            .iter()
            .map(|r| format!("'{}'", r.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        // 成员 JOIN 结果若每行都带 hex(cr.ext_buffer)，500 人群会产生几十 MB 重复 hex 字符串，
        // 而群昵称只取决于群本身；拆成成员行 + 每群一行 ext_buffer 两条 SQL 一次批量发出。
        let member_sql = format!(
            "SELECT cr.username, c.username, c.nick_name, c.remark, c.alias \
             FROM chat_room cr \
             JOIN chatroom_member cm ON cm.room_id = cr.id \
             JOIN contact c ON c.id = cm.member_id \
             WHERE cr.username IN ({in_list}) \
             ORDER BY cr.id, cm.rowid"
        );
        let ext_sql = format!(
            "SELECT username, hex(ext_buffer) FROM chat_room WHERE username IN ({in_list})"
        );
        let queries = vec![
            ("contact.db".to_string(), member_sql),
            ("contact.db".to_string(), ext_sql),
        ];
        // 原逐条 svc.sql 遇 Err 或 r.error 时跳过该 chunk（continue）；批量后按查询顺序对齐结果，
        // 成员查询失败仍跳过该 chunk，ext 查询单独失败则降级为无群昵称，不丢成员列表。
        let Ok(results) = svc.sql_batch(queries) else {
            continue;
        };
        let Some(member_res) = results.first() else {
            continue;
        };
        if member_res.error.is_some() {
            continue;
        }

        let mut room_nick_hex: HashMap<String, String> = HashMap::new();
        if let Some(ext_res) = results.get(1) {
            if ext_res.error.is_none() {
                for row in &ext_res.rows {
                    if row.len() < 2 {
                        continue;
                    }
                    let room = row[0].trim();
                    if !room.is_empty() {
                        room_nick_hex
                            .entry(room.to_string())
                            .or_insert_with(|| row[1].trim().to_string());
                    }
                }
            }
        }

        let mut room_nicks: HashMap<String, HashMap<String, String>> = HashMap::new();
        for row in &member_res.rows {
            if row.len() < 5 {
                continue;
            }
            let room = row[0].trim();
            let member = row[1].trim();
            if room.is_empty() || member.is_empty() {
                continue;
            }
            let ext_map = room_nicks.entry(room.to_string()).or_insert_with(|| {
                room_nick_hex
                    .get(room)
                    .map(|h| parse_room_ext_buffer_hex(h))
                    .unwrap_or_default()
            });
            let gnick = ext_map.get(member).map(|s| s.as_str());
            let alias = row.get(4).map(|s| s.trim()).unwrap_or("");
            let name = pick_display_name_with_group(row[3].trim(), gnick, row[2].trim(), alias)
                .unwrap_or_else(|| member.to_string());
            by_room
                .entry(room.to_string())
                .or_default()
                .push((member.to_string(), name));
        }
    }

    for (room, members) in by_room {
        if let Some(title) = format_chatroom_fallback_title(&members, own_wxid) {
            out.insert(room, title);
        }
    }
    out
}

/// 若目标群聊没有自定义群名，从成员列表填充默认群显示名。
pub fn fill_unnamed_chatroom_display(svc: &Service, wxid: &str, display: &mut String) {
    if !wxid.ends_with("@chatroom") || (!display.is_empty() && *display != wxid) {
        return;
    }
    let own = crate::sender::own_wxid(svc);
    let titles = resolve_unnamed_chatrooms(svc, &[wxid.to_string()], own.as_deref());
    if let Some(title) = titles.get(wxid) {
        *display = title.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_falls_back_to_wxid() {
        let m = MemberNames::default();
        assert_eq!(m.display("wxid_abc"), "wxid_abc");
    }

    #[test]
    fn display_prefers_name() {
        let mut m = MemberNames::default();
        m.names.insert("wxid_abc".into(), "张三".into());
        assert_eq!(m.display("wxid_abc"), "张三");
    }

    #[test]
    fn chatroom_fallback_title_skips_self_and_truncates_at_three() {
        let members = vec![
            ("wxid_me".into(), "我自己".into()),
            ("wxid_a".into(), "张三".into()),
            ("wxid_b".into(), "李四".into()),
        ];
        assert_eq!(
            format_chatroom_fallback_title(&members, Some("wxid_me")).as_deref(),
            Some("张三、李四（群聊）")
        );

        let many = vec![
            ("wxid_me".into(), "我自己".into()),
            ("wxid_1".into(), "甲".into()),
            ("wxid_2".into(), "乙".into()),
            ("wxid_3".into(), "丙".into()),
            ("wxid_4".into(), "丁".into()),
        ];
        assert_eq!(
            format_chatroom_fallback_title(&many, Some("wxid_me")).as_deref(),
            Some("甲、乙、丙 等（群聊）")
        );
    }

    #[test]
    fn ext_buffer_protobuf_extracts_group_nicknames_and_prioritizes_correctly() {
        let wx = b"wxid_demojoin";
        let gn = "示例部门 示例乙".as_bytes();
        let mut inner = Vec::new();
        inner.push(0x0a);
        inner.push(wx.len() as u8);
        inner.extend_from_slice(wx);
        inner.push(0x12);
        inner.push(gn.len() as u8);
        inner.extend_from_slice(gn);
        inner.extend_from_slice(&[0x18, 0x01, 0x22, 0x02, b'a', b'b']);

        let mut blob = vec![0x0a, inner.len() as u8];
        blob.extend_from_slice(&inner);
        let hex: String = blob.iter().map(|b| format!("{b:02x}")).collect();
        let map = parse_room_ext_buffer_hex(&hex);
        assert_eq!(
            map.get("wxid_demojoin").map(String::as_str),
            Some("示例部门 示例乙")
        );

        // 截断或垃圾字节不能 panic
        assert!(parse_room_ext_buffer_hex("0a3a0a05").is_empty());
        assert!(parse_room_ext_buffer_nicks(&[0xff, 0xff]).is_empty());

        // 优先级：remark > group_nick > nick > alias
        assert_eq!(
            pick_display_name_with_group("老友备注", Some("群昵称"), "昵称", "alias").as_deref(),
            Some("老友备注")
        );
        assert_eq!(
            pick_display_name_with_group("", Some("示例部门 示例乙"), "ᖰ   ᖳ", "Demo_Department")
                .as_deref(),
            Some("示例部门 示例乙")
        );
        assert_eq!(
            pick_display_name_with_group("", Some("  "), "ᖰ   ᖳ", "Demo_Department").as_deref(),
            Some("ᖰ   ᖳ")
        );
        assert_eq!(
            pick_display_name_with_group("", None, "\u{a0}", "Demo_Department").as_deref(),
            Some("Demo_Department")
        );
    }

    fn varint(mut n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
        out
    }

    fn build_ext_hex(entries: &[(&str, &str)]) -> String {
        let mut blob = Vec::new();
        for (wx, gn) in entries {
            let mut inner = vec![0x0a];
            inner.extend(varint(wx.len()));
            inner.extend_from_slice(wx.as_bytes());
            inner.push(0x12);
            inner.extend(varint(gn.len()));
            inner.extend_from_slice(gn.as_bytes());
            blob.push(0x0a);
            blob.extend(varint(inner.len()));
            blob.extend(inner);
        }
        blob.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[derive(Default)]
    struct GroupSqlBackend {
        member_rows: Vec<Vec<String>>,
        ext_rows: Vec<Vec<String>>,
        contact_rows: Vec<Vec<String>>,
        stranger_rows: Vec<Vec<String>>,
        member_error: bool,
        ext_error: bool,
        fail_batch: bool,
        batches: std::sync::Mutex<Vec<Vec<(String, String)>>>,
    }

    impl crate::service::ReadBackend for GroupSqlBackend {
        fn call(&self, op: &crate::payload_ipc::Op) -> crate::error::Result<serde_json::Value> {
            use serde_json::json;
            if let crate::payload_ipc::Op::SqlBatch { queries } = op {
                if self.fail_batch {
                    return Err(crate::error::WxError::Database("模拟批量查询失败".into()));
                }
                self.batches.lock().unwrap().push(queries.clone());
                let batch: Vec<serde_json::Value> = queries
                    .iter()
                    .map(|(db, q)| {
                        if q.contains("FROM chat_room cr") {
                            if self.member_error {
                                return json!({ "db": db, "error": "member failed" });
                            }
                            json!({
                                "db": db,
                                "columns": ["a", "b", "c", "d", "e"],
                                "rows": self.member_rows
                            })
                        } else if q.contains("FROM chat_room WHERE") {
                            if self.ext_error {
                                return json!({ "db": db, "error": "ext failed" });
                            }
                            json!({
                                "db": db,
                                "columns": ["username", "hex"],
                                "rows": self.ext_rows
                            })
                        } else if q.contains("FROM stranger") {
                            json!({
                                "db": db,
                                "columns": ["username", "nick_name", "remark", "alias"],
                                "rows": self.stranger_rows
                            })
                        } else {
                            json!({
                                "db": db,
                                "columns": ["username", "nick_name", "remark", "alias"],
                                "rows": self.contact_rows
                            })
                        }
                    })
                    .collect();
                return Ok(json!({ "batch": batch }));
            }
            Ok(json!({ "results": [] }))
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
    }

    fn service_with(backend: GroupSqlBackend) -> (Service, std::sync::Arc<GroupSqlBackend>) {
        let arc = std::sync::Arc::new(backend);
        let svc = Service::new(crate::service::Config::default()).with_read_backend(arc.clone());
        (svc, arc)
    }

    #[test]
    fn unnamed_chatrooms_splits_ext_buffer_sql_and_matches_member_priority() {
        let room1 = "90000000001@chatroom".to_string();
        let room2 = "90000000002@chatroom".to_string();
        // 列顺序严格对齐 SELECT cr.username, c.username, c.nick_name, c.remark, c.alias
        let mut member_rows = vec![vec![
            room1.clone(),
            "wxid_self".into(),
            "我自己".into(),
            "".into(),
            "".into(),
        ]];
        member_rows.push(vec![
            room1.clone(),
            "wxid_m1".into(),
            "甲昵称".into(),
            "甲备注".into(),
            "alias_m1".into(),
        ]);
        member_rows.push(vec![
            room1.clone(),
            "wxid_m2".into(),
            "乙昵称".into(),
            "".into(),
            "alias_m2".into(),
        ]);
        member_rows.push(vec![
            room1.clone(),
            "wxid_m3".into(),
            "丙昵称".into(),
            "".into(),
            "alias_m3".into(),
        ]);
        for i in 0..46 {
            member_rows.push(vec![
                room1.clone(),
                format!("wxid_f{i}"),
                format!("填充{i}"),
                String::new(),
                String::new(),
            ]);
        }
        member_rows.push(vec![
            room2.clone(),
            "wxid_m2".into(),
            "乙昵称".into(),
            "".into(),
            "alias_m2".into(),
        ]);
        assert_eq!(member_rows.len(), 51);

        let ext_hex1 = build_ext_hex(&[("wxid_m1", "甲群昵称"), ("wxid_m2", "乙群昵称")]);
        let ext_hex2 = build_ext_hex(&[("wxid_m2", "二群乙昵称")]);
        let (svc, backend) = service_with(GroupSqlBackend {
            member_rows,
            ext_rows: vec![vec![room1.clone(), ext_hex1], vec![room2.clone(), ext_hex2]],
            ..GroupSqlBackend::default()
        });

        let input = vec![
            room2.clone(),
            room1.clone(),
            room1.clone(),
            "r'1@chatroom".into(),
        ];
        let out = resolve_unnamed_chatrooms(&svc, &input, Some("wxid_self"));
        assert_eq!(
            out.get(&room1).map(String::as_str),
            Some("甲备注、乙群昵称、丙昵称 等（群聊）")
        );
        assert_eq!(
            out.get(&room2).map(String::as_str),
            Some("二群乙昵称（群聊）"),
            "每群必须用自己的 ext_buffer 群昵称，不能串到别的群"
        );
        assert_eq!(out.len(), 2);

        let batches = backend.batches.lock().unwrap();
        assert_eq!(batches.len(), 1, "60 个群以内只发一次 sql_batch");
        assert_eq!(
            batches[0].len(),
            2,
            "每个 chunk 固定成员查询 + ext_buffer 查询两条 SQL"
        );
        let member_q = &batches[0][0].1;
        assert!(member_q.contains(
            "SELECT cr.username, c.username, c.nick_name, c.remark, c.alias FROM chat_room cr"
        ));
        assert!(
            !member_q.contains("ext_buffer"),
            "成员查询绝不能重复拉取 ext_buffer"
        );
        assert!(member_q.contains("ORDER BY cr.id, cm.rowid"));
        assert!(
            member_q.contains("'r''1@chatroom'"),
            "IN 列表单引号转义与原写法一致"
        );
        assert!(batches[0][1]
            .1
            .contains("SELECT username, hex(ext_buffer) FROM chat_room WHERE username IN ("));
    }

    #[test]
    fn unnamed_chatrooms_error_handling_matches_original_tolerance() {
        let room = "90000000009@chatroom".to_string();
        let member_rows = vec![vec![
            room.clone(),
            "wxid_m1".into(),
            "甲昵称".into(),
            "甲备注".into(),
            "alias".into(),
        ]];
        let ext_rows = vec![vec![
            room.clone(),
            build_ext_hex(&[("wxid_m1", "甲群昵称")]),
        ]];
        let rooms = vec![room.clone()];

        let (svc_member_err, _) = service_with(GroupSqlBackend {
            member_rows: member_rows.clone(),
            ext_rows: ext_rows.clone(),
            member_error: true,
            ..GroupSqlBackend::default()
        });
        assert!(resolve_unnamed_chatrooms(&svc_member_err, &rooms, None).is_empty());

        let (svc_batch_err, _) = service_with(GroupSqlBackend {
            fail_batch: true,
            ..GroupSqlBackend::default()
        });
        assert!(resolve_unnamed_chatrooms(&svc_batch_err, &rooms, None).is_empty());

        // ext_buffer 单条查询失败时仍能用 contact 昵称兜底（原 SQL 整体报错则整块跳过）
        let (svc_ext_err, _) = service_with(GroupSqlBackend {
            member_rows,
            ext_rows,
            ext_error: true,
            ..GroupSqlBackend::default()
        });
        let out = resolve_unnamed_chatrooms(&svc_ext_err, &rooms, None);
        assert_eq!(out.get(&room).map(String::as_str), Some("甲备注（群聊）"));
    }

    #[test]
    fn try_resolve_wxids_in_rooms_batches_and_isolates_group_nicks() {
        let room_a = "100@chatroom".to_string();
        let room_b = "200@chatroom".to_string();
        let (svc, backend) = service_with(GroupSqlBackend {
            contact_rows: vec![
                vec![
                    "wxid_shared".into(),
                    "共同昵称".into(),
                    "".into(),
                    "alias_s".into(),
                ],
                vec![
                    "wxid_remark".into(),
                    "备注微信名".into(),
                    "好友备注".into(),
                    "alias_r".into(),
                ],
            ],
            stranger_rows: vec![vec![
                "wxid_str".into(),
                "陌生人昵称".into(),
                "".into(),
                "str_alias".into(),
            ]],
            ext_rows: vec![
                vec![
                    room_a.clone(),
                    build_ext_hex(&[
                        ("wxid_shared", "A群里的共享"),
                        ("wxid_remark", "A群备注群名"),
                        ("wxid_str", "A群陌生人"),
                    ]),
                ],
                vec![
                    room_b.clone(),
                    build_ext_hex(&[("wxid_shared", "B群里的共享")]),
                ],
            ],
            ..GroupSqlBackend::default()
        });

        let requests: Vec<(Option<String>, Vec<String>)> = vec![
            (
                Some(room_a.clone()),
                vec![
                    "wxid_shared".into(),
                    "wxid_remark".into(),
                    "wxid_str".into(),
                ],
            ),
            (
                Some(room_b.clone()),
                vec![
                    "wxid_shared".into(),
                    "wxid_remark".into(),
                    "wxid_str".into(),
                ],
            ),
            (None, vec!["wxid_shared".into(), "wxid_str".into()]),
        ];
        let (map, had_error) = try_resolve_wxids_in_rooms(&svc, &requests);
        assert!(!had_error);

        let get = |r: Option<&str>, w: &str| {
            map.get(&(r.map(str::to_string), w.to_string()))
                .map(String::as_str)
        };
        assert_eq!(get(Some(&room_a), "wxid_shared"), Some("A群里的共享"));
        assert_eq!(get(Some(&room_b), "wxid_shared"), Some("B群里的共享"));
        assert_eq!(get(None, "wxid_shared"), Some("共同昵称"));
        assert_eq!(get(Some(&room_a), "wxid_remark"), Some("好友备注"));
        assert_eq!(get(Some(&room_b), "wxid_remark"), Some("好友备注"));
        assert_eq!(get(Some(&room_a), "wxid_str"), Some("A群陌生人"));
        assert_eq!(get(Some(&room_b), "wxid_str"), Some("陌生人昵称"));
        assert_eq!(get(None, "wxid_str"), Some("陌生人昵称"));

        {
            let batches = backend.batches.lock().unwrap();
            assert_eq!(
                batches.len(),
                2,
                "contact+各群 ext 合并第 1 轮，stranger 合并第 2 轮"
            );
            assert_eq!(
                batches[0].len(),
                2,
                "1 条 contact + 合并 2 个群的 1 条 chat_room IN 查询（比逐群更省 SQL）"
            );
            assert_eq!(batches[1].len(), 1, "stranger 只发 1 条 SQL");
            assert!(batches[1][0]
                .1
                .contains("FROM stranger WHERE username IN ("));
        }

        // 原有 pub 单群入口签名与返回结构保持不变
        let (single, single_err) = try_resolve_wxids_in_room(
            &svc,
            Some(&room_a),
            &["wxid_shared".into(), "wxid_str".into()],
        );
        assert!(!single_err);
        assert_eq!(
            single.get("wxid_shared").map(String::as_str),
            Some("A群里的共享")
        );
        assert_eq!(
            single.get("wxid_str").map(String::as_str),
            Some("A群陌生人")
        );
    }
}
