//! 通讯录/联系人目录：只读 `contact.db` 的 `contact`、`stranger`、`chat_room`、`chatroom_member`。
//!
//! 为什么好友判据不能只看 `local_type`：实测 `local_type=3` 的约七千行几乎全是群成员缓存
//! （`flag=4`、无备注无 alias），不是好友；真正的好友必须同时满足 `local_type=1`、
//! `flag & 1 != 0`、`delete_flag=0`，并排除群、公众号（`gh_`）与企业微信互通号（`@openim`）。

use std::collections::{HashMap, HashSet};

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{cell_to_string, open_read_only, table_exists, Result, Vault, VaultError};

const VALID_KINDS: [&str; 8] = [
    "friend", "group", "official", "openim", "stranger", "cached", "other", "all",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactQuery {
    pub kind: String,
    pub query: String,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactView {
    pub id: i64,
    pub username: String,
    pub alias: String,
    pub nick_name: String,
    pub remark: String,
    pub display_name: String,
    pub local_type: i64,
    pub flag: i64,
    pub verify_flag: i64,
    pub delete_flag: i64,
    pub category: String,
    pub is_friend: bool,
    pub is_group: bool,
    pub in_chatroom: bool,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub member_count: Option<i64>,
    #[serde(default)]
    pub source_table: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsPage {
    pub contacts: Vec<ContactView>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    pub kind: String,
}

pub fn query_contacts(vault: &Vault, query: &ContactQuery) -> Result<ContactsPage> {
    let path = vault.resolve(&["contact/contact.db", "contact.db"])?;
    let conn = open_read_only(path, "联系人库 contact.db")?;
    query_contacts_conn(&conn, query)
}

/// 在已打开的 `contact.db` 只读连接上按类别/关键字查询联系人与群目录。
pub fn query_contacts_conn(conn: &Connection, query: &ContactQuery) -> Result<ContactsPage> {
    let mut kind = query.kind.trim().to_ascii_lowercase();
    if kind.is_empty() {
        kind = "friend".to_string();
    }
    if !VALID_KINDS.contains(&kind.as_str()) {
        return Err(VaultError::InvalidArgument(format!(
            "kind 参数 {kind} 无效；可选值：{}",
            VALID_KINDS.join("、")
        )));
    }
    if !table_exists(conn, "contact")? {
        return Err(VaultError::Schema(
            "contact.db 缺少 contact 表，无法读取通讯录".into(),
        ));
    }

    // 预读群元数据与成员计数，避免逐联系人执行相关子查询（N 次 SQL）。
    let mut room_map: HashMap<String, (i64, String)> = HashMap::new();
    if table_exists(conn, "chat_room")? {
        let mut stmt = conn
            .prepare("SELECT id, COALESCE(username,''), COALESCE(owner,'') FROM chat_room")
            .map_err(|e| error_for("读取 chat_room 表", e))?;
        let mut rows = stmt.query([]).map_err(|e| error_for("扫描 chat_room", e))?;
        while let Some(row) = rows.next().map_err(|e| error_for("读取 chat_room 行", e))? {
            let room_id = value_i64(
                row.get_ref(0)
                    .map_err(|e| error_for("读取 chat_room.id", e))?,
            );
            let username = cell_to_string(
                row.get_ref(1)
                    .map_err(|e| error_for("读取 chat_room.username", e))?,
            )
            .trim()
            .to_string();
            let owner = cell_to_string(
                row.get_ref(2)
                    .map_err(|e| error_for("读取 chat_room.owner", e))?,
            )
            .trim()
            .to_string();
            if !username.is_empty() {
                room_map.entry(username).or_insert((room_id, owner));
            }
        }
    }
    let member_counts = if table_exists(conn, "chatroom_member")? {
        let mut stmt = conn
            .prepare("SELECT room_id, COUNT(*) FROM chatroom_member GROUP BY room_id")
            .map_err(|e| error_for("统计群成员数", e))?;
        let mut rows = stmt.query([]).map_err(|e| error_for("扫描群成员计数", e))?;
        let mut map = HashMap::new();
        while let Some(row) = rows.next().map_err(|e| error_for("读取群成员计数行", e))? {
            let room_id = value_i64(
                row.get_ref(0)
                    .map_err(|e| error_for("读取计数 room_id", e))?,
            );
            let count = value_i64(row.get_ref(1).map_err(|e| error_for("读取 COUNT", e))?);
            map.insert(room_id, count);
        }
        Some(map)
    } else {
        None
    };

    let contact_rows = load_contact_table(conn, "contact")?;
    let mut contact_views = Vec::with_capacity(contact_rows.len());
    for raw in contact_rows {
        if raw.username.trim().is_empty() {
            continue;
        }
        let is_group = raw.username.ends_with("@chatroom");
        let is_friend = raw.local_type == 1
            && (raw.flag & 1) != 0
            && raw.delete_flag == 0
            && !is_group
            && !raw.username.starts_with("gh_")
            && !raw.username.ends_with("@openim");
        let category = if is_group {
            "group"
        } else if raw.username.starts_with("gh_") {
            "official"
        } else if raw.username.ends_with("@openim") {
            "openim"
        } else if is_friend {
            "friend"
        } else if raw.local_type == 3 {
            "cached"
        } else {
            "other"
        };
        contact_views.push(build_view(
            raw,
            category.to_string(),
            is_friend,
            "contact",
            &room_map,
            member_counts.as_ref(),
        ));
    }

    let mut candidates: Vec<ContactView> = match kind.as_str() {
        "stranger" => load_stranger_views(conn, &room_map, member_counts.as_ref())?,
        "all" => {
            let mut all = contact_views;
            let mut seen: HashSet<String> = all.iter().map(|v| v.username.clone()).collect();
            for v in load_stranger_views(conn, &room_map, member_counts.as_ref())? {
                if seen.insert(v.username.clone()) {
                    all.push(v);
                }
            }
            all
        }
        other => contact_views
            .into_iter()
            .filter(|v| v.category == other)
            .collect(),
    };

    let needle = query.query.trim().to_lowercase();
    if !needle.is_empty() {
        candidates.retain(|v| {
            v.display_name.to_lowercase().contains(&needle)
                || v.nick_name.to_lowercase().contains(&needle)
                || v.remark.to_lowercase().contains(&needle)
                || v.alias.to_lowercase().contains(&needle)
                || v.username.to_lowercase().contains(&needle)
        });
    }
    candidates.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.username.cmp(&b.username))
    });

    let total = candidates.len();
    let limit = if query.limit == 0 {
        50
    } else {
        query.limit.min(500)
    };
    let offset = query.offset;
    let contacts: Vec<ContactView> = candidates.into_iter().skip(offset).take(limit).collect();
    Ok(ContactsPage {
        has_more: offset.saturating_add(contacts.len()) < total,
        contacts,
        total,
        limit,
        offset,
        kind,
    })
}

struct RawContact {
    id: i64,
    username: String,
    alias: String,
    nick_name: String,
    remark: String,
    local_type: i64,
    flag: i64,
    verify_flag: i64,
    delete_flag: i64,
}

fn load_contact_table(conn: &Connection, table: &str) -> Result<Vec<RawContact>> {
    // 只以字面量 "contact" / "stranger" 调用；显式列出必需列使缺列在 prepare 阶段暴露并映射为 Schema。
    let sql = format!(
        "SELECT id, COALESCE(username,''), COALESCE(alias,''), COALESCE(nick_name,''), \
         COALESCE(remark,''), COALESCE(local_type,0), COALESCE(flag,0), \
         COALESCE(verify_flag,0), COALESCE(delete_flag,0) FROM {table}"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| error_for(&format!("读取 {table} 表结构"), e))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| error_for(&format!("扫描 {table}"), e))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| error_for(&format!("读取 {table} 行"), e))?
    {
        let cell_str = |idx: usize| -> Result<String> {
            Ok(cell_to_string(
                row.get_ref(idx)
                    .map_err(|e| error_for("读取联系人文本列", e))?,
            ))
        };
        let cell_int = |idx: usize| -> Result<i64> {
            Ok(value_i64(
                row.get_ref(idx)
                    .map_err(|e| error_for("读取联系人整数列", e))?,
            ))
        };
        out.push(RawContact {
            id: cell_int(0)?,
            username: cell_str(1)?.trim().to_string(),
            alias: cell_str(2)?,
            nick_name: cell_str(3)?,
            remark: cell_str(4)?,
            local_type: cell_int(5)?,
            flag: cell_int(6)?,
            verify_flag: cell_int(7)?,
            delete_flag: cell_int(8)?,
        });
    }
    Ok(out)
}

fn load_stranger_views(
    conn: &Connection,
    room_map: &HashMap<String, (i64, String)>,
    member_counts: Option<&HashMap<i64, i64>>,
) -> Result<Vec<ContactView>> {
    if !table_exists(conn, "stranger")? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for raw in load_contact_table(conn, "stranger")? {
        if raw.username.trim().is_empty() {
            continue;
        }
        out.push(build_view(
            raw,
            "stranger".to_string(),
            false,
            "stranger",
            room_map,
            member_counts,
        ));
    }
    Ok(out)
}

fn build_view(
    raw: RawContact,
    category: String,
    is_friend: bool,
    source_table: &str,
    room_map: &HashMap<String, (i64, String)>,
    member_counts: Option<&HashMap<i64, i64>>,
) -> ContactView {
    let is_group = raw.username.ends_with("@chatroom");
    let display_name = wxlink_message::contact::pick_display_name_with_group(
        &raw.remark,
        None,
        &raw.nick_name,
        &raw.alias,
    )
    .unwrap_or_else(|| raw.username.clone());
    let (in_chatroom, owner, member_count) = match room_map.get(&raw.username) {
        Some((room_id, owner)) => (
            true,
            owner.clone(),
            member_counts.map(|m| m.get(room_id).copied().unwrap_or(0)),
        ),
        None => (false, String::new(), None),
    };
    ContactView {
        id: raw.id,
        username: raw.username,
        alias: raw.alias,
        nick_name: raw.nick_name,
        remark: raw.remark,
        display_name,
        local_type: raw.local_type,
        flag: raw.flag,
        verify_flag: raw.verify_flag,
        delete_flag: raw.delete_flag,
        category,
        is_friend,
        is_group,
        in_chatroom,
        owner,
        member_count,
        source_table: source_table.to_string(),
    }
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

    fn setup_contact_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE contact(
                id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER,
                delete_flag INTEGER, verify_flag INTEGER, remark TEXT, nick_name TEXT
             );
             CREATE TABLE stranger(
                id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER,
                delete_flag INTEGER, verify_flag INTEGER, remark TEXT, nick_name TEXT
             );
             CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT);
             CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
             INSERT INTO contact VALUES
               (1, 'wxid_friend_b', 1, 'fb_alias', 1, 0, 0, '', 'Beta'),
               (2, 'wxid_friend_a', 1, '', 3, 0, 8, 'Alpha备注', 'AlphaNick'),
               (3, 'wxid_del', 1, '', 1, 1, 0, '', 'Deleted'),
               (4, 'wxid_noflag', 1, '', 0, 0, 0, '', 'NoFlag'),
               (5, 'room1@chatroom', 2, '', 1, 0, 0, '群备注', '研发群A'),
               (6, 'room2@chatroom', 2, '', 0, 0, 0, '', '研发群B'),
               (7, 'gh_official', 1, '', 1, 0, 0, '', '公众号A'),
               (8, 'gh_lt0', 0, '', 0, 0, 0, '', '公众号B'),
               (9, '12345@openim', 5, '', 1, 0, 0, '', '企业微信A'),
               (10, 'wxid_cached1', 3, '', 4, 0, 0, '', '缓存成员1'),
               (11, 'wxid_cached2', 3, 'ca', 0, 0, 0, '', '缓存成员2'),
               (12, 'wxid_other0', 0, '', 0, 0, 0, '', '系统号'),
               (13, '   ', 1, '', 1, 0, 0, '', '空用户名跳过');
             INSERT INTO stranger VALUES
               (101, 'wxid_stranger1', 4, 'sa', 0, 0, 0, '陌生人备注', 'StrangerNick'),
               (102, 'wxid_friend_a', 4, '', 0, 0, 0, '', '与contact重复的陌生人');
             INSERT INTO chat_room VALUES (50, 'room1@chatroom', 'wxid_friend_a'), (51, 'room2@chatroom', '');
             INSERT INTO chatroom_member VALUES (50, 1), (50, 2), (50, 99);",
        )
        .unwrap();
        conn.execute_batch("PRAGMA query_only = ON;").unwrap();
        conn
    }

    #[test]
    fn friend_rule_excludes_cache_groups_official_openim_deleted_and_unflagged() {
        let conn = setup_contact_db();
        let page = query_contacts_conn(&conn, &ContactQuery::default()).unwrap();
        assert_eq!(page.kind, "friend");
        assert_eq!(page.limit, 50);
        assert_eq!(page.total, 2);
        let names: Vec<&str> = page.contacts.iter().map(|c| c.username.as_str()).collect();
        assert_eq!(names, vec!["wxid_friend_a", "wxid_friend_b"]);
        let a = &page.contacts[0];
        assert_eq!(a.display_name, "Alpha备注");
        assert!(a.is_friend);
        assert!(!a.is_group);
        assert_eq!(a.category, "friend");
        assert_eq!(a.source_table, "contact");
        assert_eq!(a.owner, "");
        assert_eq!(a.member_count, None);

        // 空 kind / 大小写混合 kind 规范化。
        let upper = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "  FrIeNd ".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(upper.kind, "friend");
        assert_eq!(upper.total, 2);
    }

    #[test]
    fn categories_stranger_and_all_dedup_work() {
        let conn = setup_contact_db();
        for (kind, expected_total) in [
            ("group", 2),
            ("official", 2),
            ("openim", 1),
            ("cached", 2),
            ("other", 3), // wxid_noflag(local_type=1 非好友) + wxid_other0 + Deleted(local_type=1 delete_flag=1)
            ("stranger", 2),
            ("all", 13), // contact 非空 username 12 行 + stranger 未覆盖 1 行
        ] {
            let page = query_contacts_conn(
                &conn,
                &ContactQuery {
                    kind: kind.into(),
                    limit: 100,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(page.kind, kind);
            assert_eq!(page.total, expected_total, "kind={kind} 数量不符");
        }

        let groups = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "group".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let g1 = groups
            .contacts
            .iter()
            .find(|c| c.username == "room1@chatroom")
            .expect("应有 room1");
        assert!(g1.is_group && g1.in_chatroom);
        assert_eq!(g1.owner, "wxid_friend_a");
        assert_eq!(g1.member_count, Some(3));
        // 备注优先于昵称。
        assert_eq!(g1.display_name, "群备注");
        let g2 = groups
            .contacts
            .iter()
            .find(|c| c.username == "room2@chatroom")
            .expect("应有 room2");
        assert_eq!(g2.member_count, Some(0));
        assert_eq!(g2.owner, "");

        let strangers = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "stranger".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(strangers.contacts.len(), 2);
        let s1 = strangers
            .contacts
            .iter()
            .find(|c| c.username == "wxid_stranger1")
            .unwrap();
        assert_eq!(s1.id, 101);
        assert_eq!(s1.category, "stranger");
        assert_eq!(s1.source_table, "stranger");
        assert!(!s1.is_friend);
        assert_eq!(s1.display_name, "陌生人备注");

        let all = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "all".into(),
                limit: 500,
                ..Default::default()
            },
        )
        .unwrap();
        let friend_a_entries: Vec<_> = all
            .contacts
            .iter()
            .filter(|c| c.username == "wxid_friend_a")
            .collect();
        assert_eq!(friend_a_entries.len(), 1, "all 必须按 username 去重");
        assert_eq!(
            friend_a_entries[0].source_table, "contact",
            "contact 优先于 stranger"
        );
    }

    #[test]
    fn query_search_pagination_and_invalid_kind() {
        let conn = setup_contact_db();
        let by_alias = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "friend".into(),
                query: "FB_ALIAS".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_alias.total, 1);
        assert_eq!(by_alias.contacts[0].username, "wxid_friend_b");

        let paged = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "all".into(),
                limit: 5,
                offset: 12,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(paged.total, 13);
        assert_eq!(paged.contacts.len(), 1);
        assert!(!paged.has_more);
        assert_eq!(paged.limit, 5);
        assert_eq!(paged.offset, 12);

        let capped = query_contacts_conn(
            &conn,
            &ContactQuery {
                limit: 9999,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(capped.limit, 500);

        assert!(matches!(
            query_contacts_conn(
                &conn,
                &ContactQuery {
                    kind: "bogus".into(),
                    ..Default::default()
                }
            ),
            Err(VaultError::InvalidArgument(_))
        ));
    }

    #[test]
    fn missing_optional_tables_degrade_and_missing_contact_columns_fail_schema() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(matches!(
            query_contacts_conn(&conn, &ContactQuery::default()),
            Err(VaultError::Schema(_))
        ));

        conn.execute_batch(
            "CREATE TABLE contact(
                id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER,
                delete_flag INTEGER, verify_flag INTEGER, remark TEXT, nick_name TEXT
             );
             INSERT INTO contact VALUES (1, 'wxid_f', 1, '', 1, 0, 0, '', 'F'), (2, 'wxid_s', 4, '', 0, 0, 0, '', 'S');",
        )
        .unwrap();
        let no_opt = query_contacts_conn(
            &conn,
            &ContactQuery {
                kind: "all".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            no_opt.total, 2,
            "缺 stranger/chat_room/chatroom_member 应降级不报错"
        );
        assert!(!no_opt.contacts[0].in_chatroom);
        assert_eq!(no_opt.contacts[0].member_count, None);

        let bad = Connection::open_in_memory().unwrap();
        bad.execute_batch("CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT);")
            .unwrap();
        assert!(matches!(
            query_contacts_conn(&bad, &ContactQuery::default()),
            Err(VaultError::Schema(_))
        ));
    }
}
