//! 群成员目录：只读 `contact/contact.db` 的 `chat_room`、`chatroom_member`，
//! 用 `member_id = contact.id` 还原 wxid 与显示名，从 `chat_room.ext_buffer` 取群昵称。不触发刷新、不联网。
//!
//! 为什么绝不查 `name2id`：`chatroom_member.member_id` 是 `contact.id`（实测对齐），
//! 而 `name2id` 的 rowid 属于另一套编号体系，混用会把人张冠李戴；且部分库 `name2id`
//! 主键写法导致按 rowid 查询直接 prepare 失败。查不到 `contact.id` 时宁可如实标未解析。

use std::collections::HashMap;

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{cell_to_string, open_read_only, table_exists, Result, Vault, VaultError};

#[derive(Debug, Clone, Default)]
pub struct GroupQuery {
    pub group: String,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMemberView {
    pub member_id: i64,
    pub username: String,
    pub nick_name: String,
    pub remark: String,
    pub alias: String,
    pub display_name: String,
    pub is_owner: bool,
    #[serde(default)]
    pub group_nick: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMembersView {
    pub group: String,
    pub owner: String,
    pub members: Vec<GroupMemberView>,
    pub total: usize,
    pub unresolved_count: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
}

struct ContactRow {
    username: String,
    nick: String,
    remark: String,
    alias: String,
}

pub fn group_members(vault: &Vault, query: &GroupQuery) -> Result<GroupMembersView> {
    let path = vault.resolve(&["contact/contact.db", "contact.db"])?;
    let conn = open_read_only(path, "联系人库 contact.db")?;
    group_members_conn(&conn, query)
}

/// 在已打开的 `contact.db` 只读连接上查询群成员（支持群 wxid 或精确群名/备注定位）。
pub fn group_members_conn(conn: &Connection, query: &GroupQuery) -> Result<GroupMembersView> {
    let group = query.group.trim();
    if group.is_empty() {
        return Err(VaultError::InvalidArgument(
            "group 必填，可传群 wxid（通常以 @chatroom 结尾）或精确群名/群备注".into(),
        ));
    }
    let mut missing_tables = Vec::new();
    for table in ["chat_room", "chatroom_member", "contact"] {
        if !table_exists(conn, table)? {
            missing_tables.push(table);
        }
    }
    if !missing_tables.is_empty() {
        return Err(VaultError::Schema(format!(
            "contact.db 缺少 {} 表，无法读取群成员目录",
            missing_tables.join("、")
        )));
    }
    let limit = if query.limit == 0 {
        100
    } else {
        query.limit.min(1000)
    };
    let offset = query.offset;

    let map_room_row =
        |row: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, String, String, String)> {
            Ok((
                value_i64(row.get_ref(0)?),
                cell_to_string(row.get_ref(1)?).trim().to_string(),
                cell_to_string(row.get_ref(2)?),
                cell_to_string(row.get_ref(3)?).trim().to_string(),
            ))
        };
    let exact = conn.query_row(
        "SELECT id, COALESCE(owner,''), hex(ext_buffer), username FROM chat_room WHERE username = ?1 LIMIT 1",
        [group],
        map_room_row,
    );
    let (room_id, owner, ext_hex, room_username) = match exact {
        Ok(found) => found,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            // 群名在 contact.nick_name（群备注在 contact.remark），chat_room 本身无群名列。
            let mut stmt = conn
                .prepare(
                    "SELECT cr.id, COALESCE(cr.owner,''), hex(cr.ext_buffer), cr.username \
                     FROM chat_room cr JOIN contact c ON c.username = cr.username \
                     WHERE c.nick_name = ?1 OR c.remark = ?1 \
                     ORDER BY cr.username ASC, cr.id ASC",
                )
                .map_err(|e| error_for("按群名查询群记录", e))?;
            let mut rows = stmt
                .query([group])
                .map_err(|e| error_for("按群名扫描群记录", e))?;
            let mut distinct: Vec<(i64, String, String, String)> = Vec::new();
            while let Some(row) = rows.next().map_err(|e| error_for("读取群名匹配行", e))? {
                let found = map_room_row(row).map_err(|e| error_for("解析群记录列", e))?;
                if !found.3.is_empty() && !distinct.iter().any(|existing| existing.3 == found.3) {
                    distinct.push(found);
                }
            }
            match distinct.len() {
                0 => {
                    return Err(VaultError::NotFound(format!(
                        "contact.db 的 chat_room 里没有群 {group}；请确认传入的是群 wxid 或精确群名"
                    )))
                }
                1 => distinct.pop().unwrap_or_default(),
                n => {
                    return Err(VaultError::InvalidArgument(format!(
                        "群名/备注 {group} 同时命中 {n} 个不同的群，请改用群 wxid（@chatroom 结尾）查询"
                    )))
                }
            }
        }
        Err(error) => return Err(error_for("查询群记录", error)),
    };

    let group_nicks = wxlink_message::group::parse_room_ext_buffer_hex(&ext_hex);
    let contacts = load_contacts(conn)?;
    let mut member_ids = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT member_id FROM chatroom_member WHERE room_id = ?1 ORDER BY rowid ASC")
            .map_err(|e| error_for("读取群成员表", e))?;
        let mut rows = stmt
            .query([room_id])
            .map_err(|e| error_for("扫描群成员", e))?;
        while let Some(row) = rows.next().map_err(|e| error_for("读取群成员行", e))? {
            member_ids.push(value_i64(
                row.get_ref(0).map_err(|e| error_for("读取 member_id", e))?,
            ));
        }
    }
    let total = member_ids.len();
    let mut unresolved_count = 0usize;
    let mut all_members = Vec::with_capacity(total);
    for member_id in member_ids {
        let (username, nick, remark, alias) = match contacts.get(&member_id) {
            Some(c) => (
                c.username.trim().to_string(),
                c.nick.trim().to_string(),
                c.remark.trim().to_string(),
                c.alias.trim().to_string(),
            ),
            None => (String::new(), String::new(), String::new(), String::new()),
        };
        if username.is_empty() {
            unresolved_count += 1;
        }
        let group_nick = if username.is_empty() {
            String::new()
        } else {
            group_nicks.get(&username).cloned().unwrap_or_default()
        };
        let display_name = wxlink_message::contact::pick_display_name_with_group(
            &remark,
            (!group_nick.is_empty()).then_some(group_nick.as_str()),
            &nick,
            &alias,
        )
        .unwrap_or_else(|| {
            if !username.is_empty() {
                username.clone()
            } else {
                member_id.to_string()
            }
        });
        all_members.push(GroupMemberView {
            member_id,
            is_owner: !username.is_empty() && !owner.is_empty() && username == owner,
            username,
            nick_name: nick,
            remark,
            alias,
            display_name,
            group_nick,
        });
    }
    let members: Vec<GroupMemberView> = all_members.into_iter().skip(offset).take(limit).collect();
    Ok(GroupMembersView {
        group: room_username,
        owner,
        has_more: offset.saturating_add(members.len()) < total,
        members,
        total,
        unresolved_count,
        limit,
        offset,
    })
}

fn load_contacts(conn: &rusqlite::Connection) -> Result<HashMap<i64, ContactRow>> {
    let mut out = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT id, COALESCE(username,''), COALESCE(nick_name,''), \
             COALESCE(remark,''), COALESCE(alias,'') FROM contact",
        )
        .map_err(|e| error_for("读取 contact 表", e))?;
    let mut rows = stmt.query([]).map_err(|e| error_for("扫描联系人", e))?;
    while let Some(row) = rows.next().map_err(|e| error_for("读取联系人行", e))? {
        let id = value_i64(
            row.get_ref(0)
                .map_err(|e| error_for("读取 contact id", e))?,
        );
        let value_at = |idx: usize| -> Result<String> {
            Ok(cell_to_string(
                row.get_ref(idx).map_err(|e| error_for("读取联系人列", e))?,
            ))
        };
        out.insert(
            id,
            ContactRow {
                username: value_at(1)?,
                nick: value_at(2)?,
                remark: value_at(3)?,
                alias: value_at(4)?,
            },
        );
    }
    Ok(out)
}

fn value_i64(value: ValueRef<'_>) -> i64 {
    match value {
        ValueRef::Integer(v) => v,
        ValueRef::Real(v) => v as i64,
        ValueRef::Text(v) => String::from_utf8_lossy(v).trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn error_for(context: &str, error: rusqlite::Error) -> VaultError {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("not a database") || lower.contains("malformed") {
        VaultError::Invalid(format!("{context} 失败：{text}"))
    } else if lower.contains("no such column") || lower.contains("no such table") {
        VaultError::Schema(format!("{context} 失败：{text}"))
    } else {
        VaultError::Database(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn pb_field(tag: u8, payload: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        out.push(payload.len() as u8);
        out.extend_from_slice(payload);
    }

    fn room_ext(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut blob = Vec::new();
        for (u, g) in entries {
            let mut entry = Vec::new();
            pb_field(0x0A, u.as_bytes(), &mut entry);
            pb_field(0x12, g.as_bytes(), &mut entry);
            pb_field(0x0A, &entry, &mut blob);
        }
        blob
    }

    fn setup_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, remark TEXT, nick_name TEXT);
             CREATE TABLE stranger(id INTEGER PRIMARY KEY, username TEXT, nick_name TEXT);
             CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
             CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
             CREATE TABLE name2id(username TEXT PRIMARY KEY);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn members_map_contact_id_only_and_never_name2id_or_stranger() {
        let conn = setup_conn();
        let ext = room_ext(&[
            ("wxid_boss", "Boss群昵称"),
            ("wxid_bob", "Bob群昵称"),
            ("wxid_stray", "Stray群昵称"),
        ]);
        conn.execute(
            "INSERT INTO chat_room(id, username, owner, ext_buffer) VALUES (10, 'room1@chatroom', 'wxid_boss', ?1)",
            [ext],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO contact(id, username, local_type, alias, remark, nick_name) VALUES
               (1, 'wxid_boss', 1, 'boss_a', '老板备注', 'BossNick'),
               (2, 'wxid_bob', 1, 'bob_a', '', 'BobNick'),
               (3, 'wxid_stray', 3, '', '', 'CachedStray');
             INSERT INTO stranger(id, username, nick_name) VALUES (99, 'wxid_from_stranger', '不应出现');
             INSERT INTO name2id(rowid, username) VALUES (99, 'wxid_from_name2id'), (98, 'wxid_n2id_second');
             INSERT INTO chatroom_member(room_id, member_id) VALUES
               (10, 1), (10, 2), (10, 99), (10, 98), (10, 0);",
        )
        .unwrap();
        conn.execute_batch("PRAGMA query_only = ON;").unwrap();

        let page = group_members_conn(
            &conn,
            &GroupQuery {
                group: "room1@chatroom".into(),
                limit: 0,
                offset: 0,
            },
        )
        .unwrap();
        assert_eq!(page.group, "room1@chatroom");
        assert_eq!(page.limit, 100);
        assert_eq!(page.total, 5);
        assert_eq!(page.unresolved_count, 3);
        assert!(!page.has_more);

        let m0 = &page.members[0];
        assert_eq!(m0.username, "wxid_boss");
        assert_eq!(m0.group_nick, "Boss群昵称");
        assert_eq!(m0.display_name, "老板备注");
        assert!(m0.is_owner);

        let m1 = &page.members[1];
        assert_eq!(m1.username, "wxid_bob");
        assert_eq!(m1.group_nick, "Bob群昵称");
        assert_eq!(m1.display_name, "Bob群昵称"); // 群昵称优先于昵称、低于备注
        assert!(!m1.is_owner);

        for (idx, expected_id) in [(2usize, 99i64), (3, 98), (4, 0)] {
            let m = &page.members[idx];
            assert_eq!(m.member_id, expected_id);
            assert_eq!(m.username, "", "绝不从 name2id/stranger 猜人");
            assert!(m.nick_name.is_empty() && m.remark.is_empty() && m.alias.is_empty());
            assert_eq!(m.group_nick, "");
            assert_eq!(m.display_name, expected_id.to_string());
            assert!(!m.is_owner);
        }
    }

    #[test]
    fn display_name_priority_without_group_nick_and_pagination() {
        let conn = setup_conn();
        conn.execute_batch(
            "INSERT INTO chat_room(id, username, owner, ext_buffer) VALUES (10, 'room1@chatroom', '', NULL);
             INSERT INTO contact(id, username, local_type, alias, remark, nick_name) VALUES
               (2, 'wxid_bob', 1, 'bob_alias', '', 'BobNick');",
        )
        .unwrap();
        for _ in 0..5 {
            conn.execute("INSERT INTO chatroom_member VALUES (10, 2)", [])
                .unwrap();
        }
        let page = group_members_conn(
            &conn,
            &GroupQuery {
                group: "room1@chatroom".into(),
                limit: 2,
                offset: 4,
            },
        )
        .unwrap();
        assert_eq!(page.members.len(), 1);
        assert_eq!(page.members[0].display_name, "BobNick");
        assert_eq!(page.members[0].group_nick, "");
        assert_eq!(page.total, 5);
        assert!(!page.has_more);
    }

    #[test]
    fn resolves_group_by_nick_or_remark_and_rejects_ambiguity() {
        let conn = setup_conn();
        conn.execute_batch(
            "INSERT INTO chat_room(id, username, owner, ext_buffer) VALUES
               (1, 'room_a@chatroom', 'owner_a', NULL),
               (2, 'room_b@chatroom', 'owner_b', NULL),
               (3, 'room_c@chatroom', 'owner_c', NULL);
             INSERT INTO contact(id, username, local_type, remark, nick_name) VALUES
               (101, 'room_a@chatroom', 2, 'A群备注', '同名群'),
               (102, 'room_b@chatroom', 2, 'B群专属备注', '同名群'),
               (103, 'room_c@chatroom', 2, '', 'C群名');
             INSERT INTO chatroom_member(room_id, member_id) VALUES (3, 101);",
        )
        .unwrap();
        // contact.id 与 chat_room.id 不相交，群成员关联只用 chat_room.id。
        let by_nick = group_members_conn(
            &conn,
            &GroupQuery {
                group: "C群名".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_nick.group, "room_c@chatroom");
        assert_eq!(by_nick.owner, "owner_c");
        assert_eq!(by_nick.total, 1);

        let by_remark = group_members_conn(
            &conn,
            &GroupQuery {
                group: "B群专属备注".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_remark.group, "room_b@chatroom");

        assert!(matches!(
            group_members_conn(
                &conn,
                &GroupQuery {
                    group: "同名群".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::InvalidArgument(_))
        ));
        assert!(matches!(
            group_members_conn(
                &conn,
                &GroupQuery {
                    group: "不存在群".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::NotFound(_))
        ));
        assert!(matches!(
            group_members_conn(
                &conn,
                &GroupQuery {
                    group: "   ".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::InvalidArgument(_))
        ));
    }

    #[test]
    fn requires_three_core_tables_and_maps_missing_columns_to_schema() {
        let bad = Connection::open_in_memory().unwrap();
        assert!(matches!(
            group_members_conn(
                &bad,
                &GroupQuery {
                    group: "r@chatroom".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::Schema(_))
        ));
        bad.execute_batch(
            "CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT);
             CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);",
        )
        .unwrap();
        assert!(matches!(
            group_members_conn(
                &bad,
                &GroupQuery {
                    group: "r@chatroom".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::Schema(_))
        ));
        bad.execute_batch("CREATE TABLE contact(id INTEGER);")
            .unwrap();
        // contact 存在但缺 username 列 -> prepare 报 no such column -> Schema。
        assert!(matches!(
            group_members_conn(
                &bad,
                &GroupQuery {
                    group: "r@chatroom".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::Schema(_))
        ));
    }
}
