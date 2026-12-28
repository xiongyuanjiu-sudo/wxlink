use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::params;
use sha2::{Digest, Sha256};

use wxlink_vault::{
    decrypt_moment_media_file, decrypt_moments_media, group_members, group_members_conn,
    parse_time_value, query_contacts, query_contacts_conn, query_favorites, query_favorites_conn,
    query_moments, query_moments_conn, query_recalls, recall_sync, ContactQuery, FavoriteQuery,
    FavoriteType, FavoritesPage, GroupQuery, MomentQuery, RecallArchive, RecallQuery, RecallView,
    RecallsPage, Vault, VaultError,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wxlink-vault-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(path: &Path) -> String {
    let data = fs::read(path).unwrap();
    let digest = Sha256::digest(&data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn assert_no_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db.display()));
        assert!(!p.exists(), "只读查询不应产生 {}", p.display());
    }
}

const MOMENT_ALICE: &str = "<SnsDataItem><TimelineObject>\
<id>42</id><username>wxid_alice</username><createTime>1700000000</createTime>\
<contentDesc>hello moments</contentDesc><location latitude=\"31.2\" longitude=\"121.4\"/>\
<ContentObject><type>7</type><mediaList><media><id>m1</id><type>2</type>\
<thumb type=\"1\" token=\"THUMB_SECRET\">https://wx.qpic.cn/thumb?token=TT&sig=xx#frag</thumb>\
<url type=\"1\" md5=\"84b3348d5b91c55145be1733fec7a00c\" key=\"9000000000000000001\" token=\"UT\">https://example/full?token=UT&id=42</url>\
</media></mediaList></ContentObject><enc key=\"SECRET_ENC_KEY\"/>\
</TimelineObject><LocalExtraInfo><tid>42</tid><nickname>Alice</nickname></LocalExtraInfo></SnsDataItem>";

const MOMENT_BOB: &str = "<SnsDataItem><TimelineObject>\
<id>43</id><username>wxid_bob</username><createTime>1740000000</createTime>\
<contentDesc>newer coffee</contentDesc><ContentObject><type>1</type><mediaList><media><id>m2</id><type>1</type><url>https://example/bob.jpg</url></media></mediaList></ContentObject>\
</TimelineObject><LocalExtraInfo><tid>43</tid><nickname>Bob</nickname></LocalExtraInfo></SnsDataItem>";

const MOMENT_BROKEN: &str = "<SnsDataItem><TimelineObject><id>44</id><createTime>oops</createTime></TimelineObject></SnsDataItem>";

#[test]
fn moments_query_filters_paginates_and_strips_secrets() {
    let tmp = TempDir::new("moments");
    fs::create_dir_all(tmp.0.join("sns")).unwrap();
    let db = tmp.0.join("sns").join("sns.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT, pack_info_buf TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES (?,?,?, '')",
            params![42, "wxid_alice", MOMENT_ALICE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES (?,?,?, '')",
            params![43, "wxid_bob", MOMENT_BOB],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES (?,?,?, '')",
            params![44, "wxid_bob", MOMENT_BROKEN],
        )
        .unwrap();
    }
    let before_hash = sha(&db);
    let vault = Vault::open(&tmp.0).unwrap();
    let page = query_moments(
        &vault,
        &MomentQuery {
            limit: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(page.posts.len(), 1);
    assert_eq!(page.posts[0].tid, 43);
    assert!(page.has_more);
    assert_eq!(page.skipped_malformed, 1);

    let found = query_moments(
        &vault,
        &MomentQuery {
            query: "MOMENTS".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(found.total, 1);
    let post = &found.posts[0];
    assert_eq!(post.tid, 42);
    assert_eq!(post.nickname, "Alice");
    assert_eq!(post.location.as_ref().unwrap().latitude, "31.2");
    assert_eq!(post.media[0].url, "https://example/full?id=42");
    assert_eq!(post.media[0].thumb_url, "https://wx.qpic.cn/thumb");
    let json = serde_json::to_string(post).unwrap();
    for secret in ["SECRET", "token=", "THUMB_SECRET", "9000000000000000001"] {
        assert!(!json.contains(secret), "公开模型泄露 {secret}: {json}");
    }
    let by_user = query_moments(
        &vault,
        &MomentQuery {
            user: Some("Bob".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_user.total, 1);
    assert_eq!(by_user.posts[0].tid, 43);
    let after = query_moments(
        &vault,
        &MomentQuery {
            after_time: Some(1700000001),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(after.total, 1);
    assert_eq!(after.posts[0].tid, 43);
    let before = query_moments(
        &vault,
        &MomentQuery {
            before_time: Some(1700000000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(before.total, 1);
    assert_eq!(before.posts[0].tid, 42);
    assert!(matches!(
        query_moments(
            &vault,
            &MomentQuery {
                after_time: Some(20),
                before_time: Some(10),
                ..Default::default()
            }
        ),
        Err(VaultError::InvalidArgument(_))
    ));
    assert_eq!(sha(&db), before_hash);
    assert_no_sidecars(&db);
}

#[test]
fn favorites_query_parses_tags_contacts_secrets_and_pagination() {
    let tmp = TempDir::new("favorites");
    fs::create_dir_all(tmp.0.join("favorite")).unwrap();
    fs::create_dir_all(tmp.0.join("contact")).unwrap();
    {
        let contacts =
            rusqlite::Connection::open(tmp.0.join("contact").join("contact.db")).unwrap();
        contacts
            .execute(
                "CREATE TABLE contact(id INT, username TEXT, alias TEXT, remark TEXT, nick_name TEXT)",
                [],
            )
            .unwrap();
        contacts
            .execute(
                "INSERT INTO contact VALUES(1,'wxid_alice','alice_alias','Alice Boss','Alice')",
                [],
            )
            .unwrap();
    }
    let link_xml = "<favitem type='5'><title>Q4 Architecture Design Doc</title><desc>System overview and rollout milestones</desc><link>https://example.com/design?id=42&amp;token=secret_tok&amp;key=secret_k</link><fromusr>wxid_alice</fromusr><cdn_datakey>SUPER_SECRET_CDN_KEY</cdn_datakey><cdn_thumbkey>SUPER_SECRET_THUMB_KEY</cdn_thumbkey><taglist><tag>architecture</tag></taglist></favitem>";
    let file_xml = "<favitem type='8'><datalist><dataitem><datatitle>invoice_q4_2026.pdf</datatitle><datadesc>Travel reimbursement PDF</datadesc><datafmt>pdf</datafmt><fullsize>128000</fullsize><fullmd5>deadbeef1234</fullmd5><cdn_datakey>FILE_SECRET_KEY</cdn_datakey></dataitem></datalist><fromusr>wxid_alice</fromusr><realchatname>group1@chatroom</realchatname></favitem>";
    let loc_xml = "<favitem type='6'><locitem><poiname>Coffee Lab</poiname><label>100 Market Street</label><lat>31.23</lat><lng>121.47</lng></locitem></favitem>";
    let fav_db = tmp.0.join("favorite").join("favorite.db");
    {
        let db = rusqlite::Connection::open(&fav_db).unwrap();
        db.execute_batch(
            "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, source_id TEXT, fromusr TEXT, realchatname TEXT, star INTEGER);
             CREATE TABLE fav_tag_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, name TEXT, seq INTEGER);
             CREATE TABLE fav_bind_tag_db_item(tag_local_id INTEGER, tag_server_id INTEGER, fav_local_id INTEGER, fav_server_id INTEGER, op_code INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO fav_db_item VALUES(1,1001,5,1710000100,?,'src1','wxid_alice','',1)",
            [link_xml],
        )
        .unwrap();
        db.execute(
            "INSERT INTO fav_db_item VALUES(2,1002,8,1710000200,?,'src2','wxid_alice','','0')",
            [file_xml],
        )
        .unwrap();
        db.execute(
            "INSERT INTO fav_db_item VALUES(3,1003,6,1710000300,?,'src3','','',0)",
            [loc_xml],
        )
        .unwrap();
        db.execute("INSERT INTO fav_db_item VALUES(4,1004,18,1710000400,'<favitem><broken','src4','','',0)", []).unwrap();
        db.execute("INSERT INTO fav_tag_db_item VALUES(10,501,'work',1)", [])
            .unwrap();
        db.execute(
            "INSERT INTO fav_bind_tag_db_item VALUES(10,501,1,1001,1)",
            [],
        )
        .unwrap();
    }
    let before = sha(&fav_db);
    let vault = Vault::open(&tmp.0).unwrap();
    let all = query_favorites(&vault, &FavoriteQuery::default()).unwrap();
    assert_eq!(all.total, 4);
    assert_eq!(all.favorites[0].local_id, 4);
    assert!(all.favorites[0].parse_error);
    assert_eq!(all.favorites[3].local_id, 1);
    assert_eq!(all.favorites[3].type_name, "link");
    assert_eq!(all.favorites[3].from_name, "Alice Boss");
    assert!(all.favorites[3].starred);
    assert_eq!(all.favorites[3].tags, vec!["work", "architecture"]);
    assert_eq!(all.favorites[3].url, "https://example.com/design?id=42");
    let json = serde_json::to_string(&all).unwrap();
    for secret in ["secret_tok", "secret_k", "SUPER_SECRET", "FILE_SECRET_KEY"] {
        assert!(!json.contains(secret), "公开模型泄露 {secret}");
    }

    let files = query_favorites(
        &vault,
        &FavoriteQuery {
            fav_type: FavoriteType::parse("file"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(files.total, 1);
    assert_eq!(files.favorites[0].local_id, 2);
    assert_eq!(files.favorites[0].data_format, "pdf");
    assert_eq!(files.favorites[0].file_size, Some(128000));
    assert_eq!(files.favorites[0].chat, "group1@chatroom");
    let by_tag = query_favorites(
        &vault,
        &FavoriteQuery {
            tag: Some("WORK".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_tag.total, 1);
    assert_eq!(by_tag.favorites[0].local_id, 1);
    let search = query_favorites(
        &vault,
        &FavoriteQuery {
            query: "reimbursement".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(search.total, 1);
    assert_eq!(search.favorites[0].local_id, 2);
    let page = query_favorites(
        &vault,
        &FavoriteQuery {
            limit: 2,
            offset: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page.favorites.len(), 2);
    assert_eq!(page.favorites[0].local_id, 2);
    assert!(!page.has_more);
    let loc = query_favorites(
        &vault,
        &FavoriteQuery {
            fav_type: Some(6),
            ..Default::default()
        },
    )
    .unwrap();
    let loc = loc.favorites[0].location.as_ref().unwrap();
    assert_eq!(loc.name, "Coffee Lab");
    assert_eq!(loc.lng, "121.47");
    assert_eq!(sha(&fav_db), before);
    assert_no_sidecars(&fav_db);
}

fn make_contact_db(path: &Path) {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE contact(id INT, username TEXT, local_type INT, alias TEXT, remark TEXT, nick_name TEXT);
         CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
         CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
         CREATE TABLE name2id(username TEXT PRIMARY KEY);",
    )
    .unwrap();
    for (id, username, alias, remark, nick) in [
        (1, "wxid_me", "me", "", "Me"),
        (2, "wxid_alice", "alice_a", "Alice Boss", "Alice"),
        (3, "wxid_bob", "bob_b", "", "Bob"),
    ] {
        db.execute(
            "INSERT INTO contact VALUES(?,?,1,?,?,?)",
            params![id, username, alias, remark, nick],
        )
        .unwrap();
        db.execute(
            "INSERT INTO name2id(rowid, username) VALUES(?,?)",
            params![id, username],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO chat_room VALUES(4,'room_demo@chatroom','wxid_alice',NULL)",
        [],
    )
    .unwrap();
    for member_id in [1, 2, 3, 99] {
        db.execute("INSERT INTO chatroom_member VALUES(4,?)", [member_id])
            .unwrap();
    }
}

#[test]
fn group_members_use_contact_names_and_report_unresolved() {
    let tmp = TempDir::new("groups");
    fs::create_dir_all(tmp.0.join("contact")).unwrap();
    let db = tmp.0.join("contact").join("contact.db");
    make_contact_db(&db);
    let before = sha(&db);
    let vault = Vault::open(&tmp.0).unwrap();
    let page = group_members(
        &vault,
        &GroupQuery {
            group: "room_demo@chatroom".into(),
            limit: 2,
            offset: 0,
        },
    )
    .unwrap();
    assert_eq!(page.total, 4);
    assert_eq!(page.unresolved_count, 1);
    assert!(page.has_more);
    assert_eq!(page.owner, "wxid_alice");
    assert_eq!(page.members[0].display_name, "Me");
    assert_eq!(page.members[1].display_name, "Alice Boss");
    assert!(page.members[1].is_owner);
    let second = group_members(
        &vault,
        &GroupQuery {
            group: "room_demo@chatroom".into(),
            limit: 10,
            offset: 2,
        },
    )
    .unwrap();
    assert_eq!(second.members.len(), 2);
    assert_eq!(second.members[0].display_name, "Bob");
    assert_eq!(second.members[1].display_name, "99");
    assert!(second.members[1].username.is_empty());
    assert!(!second.has_more);
    assert!(matches!(
        group_members(
            &vault,
            &GroupQuery {
                group: "missing@chatroom".into(),
                ..Default::default()
            }
        ),
        Err(VaultError::NotFound(_))
    ));
    assert_eq!(sha(&db), before);
    assert_no_sidecars(&db);
}

#[test]
fn moment_media_decrypts_local_cache_and_refuses_overwrite() {
    let tmp = TempDir::new("decrypt");
    fs::create_dir_all(tmp.0.join("sns")).unwrap();
    let sns = tmp.0.join("sns").join("sns.db");
    {
        let conn = rusqlite::Connection::open(&sns).unwrap();
        conn.execute(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT, pack_info_buf TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES(42,'wxid_alice',?,'')",
            [MOMENT_ALICE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES(43,'wxid_bob',?,'')",
            [MOMENT_BOB],
        )
        .unwrap();
    }
    let seed = 9_000_000_000_000_000_001u64;
    let mut plain = b"\xff\xd8\xff\xe0".to_vec();
    plain.extend((0..300u16).map(|i| (i % 251) as u8));
    let mut encrypted = plain.clone();
    decrypt_moments_media(&mut encrypted, seed, false);
    let input = tmp.0.join("cache.bin");
    let output = tmp.0.join("out").join("moment.jpg");
    fs::write(&input, &encrypted).unwrap();
    let vault = Vault::open(&tmp.0).unwrap();
    let report = decrypt_moment_media_file(&vault, 42, Some("m1"), &input, &output).unwrap();
    assert!(report.decrypted);
    assert_eq!(report.format, "jpg");
    assert_eq!(report.media_id, "m1");
    assert_eq!(fs::read(&output).unwrap(), plain);
    assert!(matches!(
        decrypt_moment_media_file(&vault, 42, Some("m1"), &input, &output),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(matches!(
        decrypt_moment_media_file(&vault, 999, None, &input, &tmp.0.join("none.jpg")),
        Err(VaultError::NotFound(_))
    ));
    let plain_input = tmp.0.join("plain.png");
    fs::write(&plain_input, b"\x89PNG\r\n\x1a\nhello").unwrap();
    let out2 = tmp.0.join("plain-out.png");
    let report = decrypt_moment_media_file(&vault, 43, None, &plain_input, &out2).unwrap();
    assert!(!report.decrypted);
    assert_eq!(report.format, "png");
    assert_no_sidecars(&sns);
}

fn make_recall_snapshot(root: &Path) -> PathBuf {
    fs::create_dir_all(root.join("contact")).unwrap();
    fs::create_dir_all(root.join("message")).unwrap();
    make_contact_db(&root.join("contact").join("contact.db"));
    let table = format!("Msg_{:x}", md5::compute("wxid_alice".as_bytes()));
    let db = root.join("message").join("message_0.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY);
             CREATE TABLE \"{table}\"(
                 local_id INTEGER, server_id INTEGER, local_type INTEGER, sort_seq INTEGER,
                 real_sender_id INTEGER, create_time INTEGER, message_content BLOB
             );"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO Name2Id(rowid,user_name) VALUES(2,'wxid_alice')",
            [],
        )
        .unwrap();
        let insert = |local: i64, server: i64, kind: i64, time: i64, content: &str| {
            conn.execute(
                &format!(
                    "INSERT INTO \"{table}\"(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(?,?,?,0,2,?,?)"
                ),
                params![local, server, kind, time, content.as_bytes()],
            )
            .unwrap();
        };
        insert(1, 101, 1, 1000, "Original Alpha");
        insert(2, 102, 1, 1010, "Will vanish Beta");
        insert(
            3,
            103,
            10002,
            1110,
            "<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>101</newmsgid><replacemsg>\"Alice\" 撤回了一条消息</replacemsg></revokemsg></sysmsg>",
        );
        insert(4, 104, 1, 1120, "Stays Gamma");
        insert(5, 105, 1, 1130, "New Delta");
        insert(
            6,
            106,
            10000,
            1140,
            "<sysmsg type=\"pat\"><pat><template>拍了拍</template></pat></sysmsg>",
        );
    }
    db
}

#[test]
fn recall_sync_uses_tips_and_diff_then_queries_read_only() {
    let tmp = TempDir::new("recalls");
    let db = make_recall_snapshot(&tmp.0);
    let vault = Vault::open(&tmp.0).unwrap();
    let archive_path = tmp.0.join("local").join("recall-archive.sqlite");
    let archive = RecallArchive::open_for_sync(&archive_path).unwrap();
    let report = recall_sync(&vault, &archive).unwrap();
    assert_eq!(report.scanned_messages, 4);
    assert_eq!(report.tips_seen, 1);
    assert_eq!(report.recalls_added, 1);
    assert_eq!(report.added_by_tip, 1);
    assert_eq!(report.added_by_diff, 0);
    let tip = query_recalls(
        &archive,
        &RecallQuery {
            query: "alpha".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(tip.total, 1);
    assert_eq!(tip.recalls[0].server_id, Some(101));
    assert_eq!(tip.recalls[0].source, "tip");
    assert_eq!(tip.recalls[0].content, "Original Alpha");
    assert_eq!(tip.recalls[0].recalled_at, 1110);
    assert_eq!(tip.recalls[0].sender, "Alice Boss");
    assert_eq!(tip.recalls[0].sender_wxid, "wxid_alice");
    let unchanged = recall_sync(&vault, &archive).unwrap();
    assert_eq!(unchanged.recalls_added, 0);

    // 第二次扫描：Beta 从明文库消失，其他消息变化；应只归档 Beta。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let table = format!("Msg_{:x}", md5::compute("wxid_alice".as_bytes()));
        conn.execute(&format!("DELETE FROM \"{table}\" WHERE server_id=102"), [])
            .unwrap();
        conn.execute(
            &format!(
                "INSERT INTO \"{table}\"(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(7,107,1,0,2,1200,?)"
            ),
            [b"Later Epsilon".as_slice()],
        )
        .unwrap();
    }
    let second = recall_sync(&vault, &archive).unwrap();
    assert_eq!(second.added_by_tip, 0);
    assert_eq!(second.added_by_diff, 1);
    assert_eq!(second.recalls_added, 1);
    let diff = query_recalls(
        &archive,
        &RecallQuery {
            source: Some("diff".into()),
            query: "beta".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(diff.total, 1);
    assert_eq!(diff.recalls[0].server_id, Some(102));
    assert_eq!(diff.recalls[0].content, "Will vanish Beta");
    assert_strong_read_only(&archive_path);

    // 清空会话属于“大批量消失”，应跳过并保留基线，不能把全部消息都记成撤回。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let table = format!("Msg_{:x}", md5::compute("wxid_alice".as_bytes()));
        conn.execute(&format!("DELETE FROM \"{table}\""), [])
            .unwrap();
    }
    let cleared = recall_sync(&vault, &archive).unwrap();
    assert_eq!(cleared.recalls_added, 0);
    assert_eq!(cleared.skipped_large_clear_sessions, 1);
}

fn assert_strong_read_only(archive_path: &Path) {
    let before = sha(archive_path);
    let archive = RecallArchive::open_existing(archive_path).unwrap();
    let page = query_recalls(&archive, &RecallQuery::default()).unwrap();
    assert!(page.total >= 2);
    assert_eq!(sha(archive_path), before);
    assert_no_sidecars(archive_path);
}

#[test]
fn reads_existing_popcorn_style_recall_archive_without_migration() {
    let tmp = TempDir::new("recall-existing");
    let path = tmp.0.join("recall-archive.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE recalls (
                id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER UNIQUE, session TEXT NOT NULL,
                sender TEXT, content TEXT, recalled_at INTEGER NOT NULL, source TEXT NOT NULL,
                media_path TEXT, sender_wxid TEXT, chatroom_id TEXT, seq INTEGER,
                created_at INTEGER, detected_at INTEGER
            );
            CREATE TABLE processed_tips (tip_server_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recalls(server_id,session,sender,content,recalled_at,source,media_path,sender_wxid,chatroom_id,seq,created_at,detected_at) \
             VALUES(5099,'wxid_alice','Alice','Actually Wednesday',1700002000,'diff','C:\\Users\\demo\\secret.jpg','wxid_alice',NULL,10,1700001000,1700002000)",
            [],
        )
        .unwrap();
    }
    let before = sha(&path);
    let archive = RecallArchive::open_existing(&path).unwrap();
    let page = query_recalls(&archive, &RecallQuery::default()).unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.recalls[0].media_path, None);
    let json = serde_json::to_string(&page).unwrap();
    assert!(!json.contains("Users"));
    assert_eq!(sha(&path), before);
    assert_no_sidecars(&path);
}

#[test]
fn recall_sync_unchanged_second_run_writes_nothing_and_single_change_isolated() {
    let tmp = TempDir::new("recall-noop-sync");
    let db = make_recall_snapshot(&tmp.0);
    let vault = Vault::open(&tmp.0).unwrap();
    let archive_path = tmp.0.join("local").join("recall-archive.sqlite");
    let archive = RecallArchive::open_for_sync(&archive_path).unwrap();

    let first = recall_sync(&vault, &archive).unwrap();
    assert_eq!(first.recalls_added, 1);
    let before_page = query_recalls(&archive, &RecallQuery::default()).unwrap();
    let before_sha = sha(&archive_path);

    // 源快照不变时第二次同步零新增、零基线写库，主库文件字节保持不变。
    let second = recall_sync(&vault, &archive).unwrap();
    assert_eq!(second.recalls_added, 0);
    assert_eq!(second.added_by_tip, 0);
    assert_eq!(second.added_by_diff, 0);
    assert_eq!(sha(&archive_path), before_sha, "无变化二次同步不应写主库页");
    let after_page = query_recalls(&archive, &RecallQuery::default()).unwrap();
    assert_eq!(after_page, before_page);

    // 单条普通消息正文变更：不产生撤回归档，只把该条基线内容更新到新值。
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let table = format!("Msg_{:x}", md5::compute("wxid_alice".as_bytes()));
        conn.execute(
            &format!(r#"UPDATE "{table}" SET message_content = ?1 WHERE server_id = 104"#),
            [b"Stays Gamma Updated".as_slice()],
        )
        .unwrap();
    }
    let third = recall_sync(&vault, &archive).unwrap();
    assert_eq!(third.recalls_added, 0);
    {
        let conn = rusqlite::Connection::open(&archive_path).unwrap();
        let content: String = conn
            .query_row(
                "SELECT content FROM seen_messages WHERE server_id = 104",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, "Stays Gamma Updated");
        let quick: String = conn
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(quick, "ok");
    }
    assert_no_sidecars(&archive_path);
}

fn ref_recalls_query(all: &[RecallView], q: &RecallQuery) -> RecallsPage {
    let source = q
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let limit = if q.limit == 0 { 50 } else { q.limit.min(500) };
    let offset = q.offset;
    let session = q
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let needle = q.query.trim().to_lowercase();
    let mut all_sorted = all.to_vec();
    all_sorted.sort_by(|a, b| {
        b.recalled_at
            .cmp(&a.recalled_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    let filtered: Vec<RecallView> = all_sorted
        .into_iter()
        .filter(|item| {
            if let Some(wanted) = session {
                if item.session != wanted && item.chatroom_id.as_deref() != Some(wanted) {
                    return false;
                }
            }
            if let Some(wanted) = &source {
                if !item.source.eq_ignore_ascii_case(wanted) {
                    return false;
                }
            }
            if q.after_time.is_some_and(|after| item.recalled_at < after)
                || q.before_time
                    .is_some_and(|before| item.recalled_at > before)
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            let hay = format!(
                "{}\n{}\n{}\n{}\n{}",
                item.content,
                item.sender,
                item.sender_wxid,
                item.session,
                item.chatroom_id.as_deref().unwrap_or("")
            )
            .to_lowercase();
            hay.contains(&needle)
        })
        .collect();
    let total = filtered.len();
    let recalls: Vec<RecallView> = filtered.into_iter().skip(offset).take(limit).collect();
    RecallsPage {
        has_more: offset.saturating_add(recalls.len()) < total,
        recalls,
        total,
        limit,
        offset,
    }
}

#[test]
fn query_recalls_pushdown_matches_reference_pagination() {
    let tmp = TempDir::new("recall-pushdown");
    let path = tmp.0.join("recall-archive.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE recalls (
                id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER UNIQUE, session TEXT NOT NULL,
                sender TEXT, content TEXT, recalled_at INTEGER NOT NULL, source TEXT NOT NULL,
                media_path TEXT, sender_wxid TEXT, chatroom_id TEXT, seq INTEGER,
                created_at INTEGER, detected_at INTEGER
            );",
        )
        .unwrap();
        let sessions = ["wxid_a", "wxid_b", "room1@chatroom", "wxid_c"];
        let sources = ["tip", "TIP", "Tip", "diff", "DIFF", "Diff"];
        for i in 0..300i64 {
            let id = i + 1;
            let server_id = Some(50_000 + i);
            let session = sessions[(i as usize) % sessions.len()];
            let chatroom_raw: Option<String> = if i % 5 == 0 {
                Some("room_via_chat_only@chatroom".to_string())
            } else if i % 4 == 2 {
                Some("room1@chatroom".to_string())
            } else if i % 7 == 0 {
                Some(String::new())
            } else {
                None
            };
            let recalled_at = 1_700_000_000 + (i * 7) % 60;
            let source = sources[(i as usize) % sources.len()];
            let content = match i % 3 {
                0 => format!("Hello World #{i}"),
                1 => format!("CAFÉ 撤回 café #{i}"),
                _ => format!("Plain content {i}"),
            };
            let sender = format!("Sender{}", i % 7);
            let sender_wxid = format!("wxid_s{}", i % 5);
            let media_raw: Option<&str> = match i % 4 {
                0 => None,
                1 => Some("safe/thumb.jpg"),
                2 => Some(r"C:\Users\secret\pic.jpg"),
                _ => Some("https://x.qpic.cn/a?token=abc"),
            };
            let seq = (i % 9 != 0).then_some(i);
            let created_at = (i % 9 != 1).then_some(1_600_000_000 + i);
            let detected_at = (i % 11 != 0).then_some(1_700_000_100 + i);
            conn.execute(
                "INSERT INTO recalls(id,server_id,session,sender,content,recalled_at,source,media_path,sender_wxid,chatroom_id,seq,created_at,detected_at) \
                 VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    id,
                    server_id,
                    session,
                    sender,
                    content,
                    recalled_at,
                    source,
                    media_raw,
                    sender_wxid,
                    chatroom_raw,
                    seq,
                    created_at,
                    detected_at
                ],
            )
            .unwrap();
        }
    }

    // 参考数据集：按已知输入直接构造原始未过滤视图（media_path 安全规则对以上三种固定输入已知）。
    let mut all_expected: Vec<RecallView> = Vec::new();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, server_id, session, COALESCE(sender,''), COALESCE(content,''), recalled_at, \
                 source, media_path, COALESCE(sender_wxid,''), chatroom_id, seq, created_at, detected_at \
                 FROM recalls ORDER BY id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                let recalled_at: i64 = row.get(5)?;
                let created_at: Option<i64> = row.get(11)?;
                let detected_at: Option<i64> = row.get(12)?;
                let chatroom: Option<String> = row.get(9)?;
                Ok(RecallView {
                    id: row.get(0)?,
                    server_id: row.get(1)?,
                    session: row.get(2)?,
                    sender: row.get(3)?,
                    sender_wxid: row.get(8)?,
                    content: row.get(4)?,
                    recalled_at,
                    recalled_at_text: wxlink_common::time::format_unix_ts(recalled_at),
                    source: row.get(6)?,
                    media_path: match row.get::<_, Option<String>>(7)?.as_deref() {
                        Some("safe/thumb.jpg") => Some("safe/thumb.jpg".to_string()),
                        _ => None,
                    },
                    chatroom_id: chatroom
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    seq: row.get(10)?,
                    created_at,
                    created_at_text: created_at
                        .map(wxlink_common::time::format_unix_ts)
                        .unwrap_or_default(),
                    detected_at,
                    detected_at_text: detected_at
                        .map(wxlink_common::time::format_unix_ts)
                        .unwrap_or_default(),
                })
            })
            .unwrap();
        for r in rows {
            all_expected.push(r.unwrap());
        }
    }

    let before_sha = sha(&path);
    let archive = RecallArchive::open_existing(&path).unwrap();

    let session_pool: Vec<Option<String>> = vec![
        None,
        Some("wxid_a".into()),
        Some("room1@chatroom".into()),
        Some("room_via_chat_only@chatroom".into()),
        Some("  wxid_b  ".into()),
    ];
    let source_pool: Vec<Option<String>> = vec![
        None,
        Some("tip".into()),
        Some("TIP".into()),
        Some("DIFF".into()),
        Some("diff".into()),
    ];
    let needle_pool = [
        "",
        "hello",
        "café",
        "撤回",
        "wxid_s1",
        "room_via_chat_only",
        "beta\nwxid_s",
        "alpha\nwxid_s",
        "world",
    ];
    let after_pool = [
        None,
        Some(1_700_000_005),
        Some(1_700_000_020),
        Some(1_700_000_055),
    ];
    let before_pool = [
        None,
        Some(1_700_000_050),
        Some(1_700_000_030),
        Some(1_700_000_010),
    ];
    let limit_pool = [0usize, 1, 7, 50, 500];
    let offset_pool = [0usize, 1, 13, 60, 400];

    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 32) as usize
    };

    let mut queries: Vec<RecallQuery> = Vec::new();
    for session in &session_pool {
        for source in &source_pool {
            queries.push(RecallQuery {
                session: session.clone(),
                source: source.clone(),
                limit: 20,
                ..Default::default()
            });
        }
    }
    for _ in 0..140 {
        let a = after_pool[next() % after_pool.len()];
        let b = before_pool[next() % before_pool.len()];
        let (after_time, before_time) = match (a, b) {
            (Some(x), Some(y)) if x > y => (Some(y), Some(x)),
            other => other,
        };
        queries.push(RecallQuery {
            query: needle_pool[next() % needle_pool.len()].to_string(),
            session: session_pool[next() % session_pool.len()].clone(),
            source: source_pool[next() % source_pool.len()].clone(),
            after_time,
            before_time,
            limit: limit_pool[next() % limit_pool.len()],
            offset: offset_pool[next() % offset_pool.len()],
        });
    }
    // 显式覆盖跨字段换行 needle（hay 用换行拼接五段，中间换行不被 trim 掉）。
    queries.push(RecallQuery {
        query: "撤回\nwxid".into(),
        limit: 50,
        ..Default::default()
    });
    queries.push(RecallQuery {
        query: "撤回".into(),
        source: Some("TIP".into()),
        limit: 7,
        offset: 3,
        ..Default::default()
    });

    for q in &queries {
        let expected = ref_recalls_query(&all_expected, q);
        let actual = query_recalls(&archive, q).unwrap();
        assert_eq!(actual, expected, "查询参数不一致: {q:?}");
    }
    assert!(matches!(
        query_recalls(
            &archive,
            &RecallQuery {
                source: Some("other".into()),
                ..Default::default()
            }
        ),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(matches!(
        query_recalls(
            &archive,
            &RecallQuery {
                after_time: Some(20),
                before_time: Some(10),
                ..Default::default()
            }
        ),
        Err(VaultError::InvalidArgument(_))
    ));
    assert_eq!(sha(&path), before_sha);
    assert_no_sidecars(&path);
}

#[test]
fn recall_concurrent_readers_with_non_wal_writer() {
    let tmp = TempDir::new("recall-concurrent");
    let db = make_recall_snapshot(&tmp.0);
    let table = format!("Msg_{:x}", md5::compute("wxid_alice".as_bytes()));
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        for i in 0..20i64 {
            conn.execute(
                &format!(
                    r#"INSERT INTO "{table}"(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(?,?,1,0,2,?,'bulk text')"#
                ),
                params![100 + i, 1000 + i, 1500 + i],
            )
            .unwrap();
        }
    }
    let archive_path = tmp.0.join("recall-archive.sqlite");
    let archive = RecallArchive::open_for_sync(&archive_path).unwrap();
    let vault = Vault::open(&tmp.0).unwrap();
    recall_sync(&vault, &archive).unwrap();

    // 确认归档为默认非 WAL（DELETE 回滚日志），正是原先 immutable=1 无锁读会撕裂的场景。
    {
        let conn = rusqlite::Connection::open(&archive_path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "delete");
    }
    assert_no_sidecars(&archive_path);

    let done = AtomicBool::new(false);
    let started = Instant::now();
    let read_counts: Vec<Result<usize, String>> = std::thread::scope(|s| {
        let mut readers = Vec::new();
        for tid in 0..3usize {
            let archive_ref = &archive;
            let done_ref = &done;
            let reader_start = started;
            readers.push(s.spawn(move || -> Result<usize, String> {
                let mut ok_calls = 0usize;
                // 时间上限兜底：即使写线程提前 panic 也不会让 scope 退出时永久等读线程。
                while !done_ref.load(Ordering::Acquire)
                    && reader_start.elapsed() < Duration::from_secs(10)
                {
                    for variant in 0..3usize {
                        let q = match (tid + variant) % 4 {
                            0 => RecallQuery {
                                limit: 5,
                                offset: variant * 2,
                                ..Default::default()
                            },
                            1 => RecallQuery {
                                source: Some("tip".into()),
                                limit: 7,
                                ..Default::default()
                            },
                            2 => RecallQuery {
                                query: "alpha".into(),
                                limit: 4,
                                ..Default::default()
                            },
                            _ => RecallQuery {
                                source: Some("DIFF".into()),
                                limit: 6,
                                offset: 1,
                                ..Default::default()
                            },
                        };
                        match query_recalls(archive_ref, &q) {
                            Ok(page) => {
                                if page.recalls.len() > page.limit
                                    || (page.has_more && page.recalls.len() != page.limit)
                                {
                                    return Err(format!(
                                        "分页结果自相矛盾: total={} len={} limit={} has_more={}",
                                        page.total,
                                        page.recalls.len(),
                                        page.limit,
                                        page.has_more
                                    ));
                                }
                                ok_calls += 1;
                            }
                            Err(e) => {
                                return Err(format!(
                                    "并发读失败（不应出现 malformed/Invalid 等错误）: {e:?} {e}"
                                ));
                            }
                        }
                    }
                }
                Ok(ok_calls)
            }));
        }

        // 1 个写线程（当前作用域线程）循环执行 15 次 recall_sync，穿插新增/删除源消息触发真实写事务。
        for round in 0..15i64 {
            {
                let conn = rusqlite::Connection::open(&db).unwrap();
                if round % 2 == 0 {
                    let text = format!("live round {round}");
                    conn.execute(
                        &format!(
                            r#"INSERT INTO "{table}"(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(?,?,1,0,2,?,?)"#
                        ),
                        params![500 + round, 5000 + round, 2000 + round, text.as_bytes()],
                    )
                    .unwrap();
                } else {
                    conn.execute(
                        &format!(r#"DELETE FROM "{table}" WHERE server_id = ?1"#),
                        params![1000 + round],
                    )
                    .unwrap();
                }
            }
            recall_sync(&vault, &archive).unwrap();
        }
        done.store(true, Ordering::Release);
        readers.into_iter().map(|h| h.join().unwrap()).collect()
    });

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "并发压力测试耗时超预算: {:?}",
        started.elapsed()
    );
    for result in read_counts {
        let calls = result.unwrap_or_else(|e| panic!("{e}"));
        assert!(calls > 0, "每个读线程至少应完成一轮读取");
    }

    assert_no_sidecars(&archive_path);
    {
        let ro = rusqlite::Connection::open_with_flags(
            &archive_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let quick: String = ro
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(quick, "ok");
    }
    // 差集归档确实产生了新数据且可正常读出。
    let diff_page = query_recalls(
        &archive,
        &RecallQuery {
            source: Some("diff".into()),
            limit: 50,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(diff_page.total >= 1, "并发期间删除的源消息应已按差集归档");
    assert!(RecallArchive::open_existing(&archive_path).is_ok());
}

#[test]
fn moment_decrypt_single_tid_falls_back_for_padded_text_tid() {
    let tmp = TempDir::new("moment-fallback");
    fs::create_dir_all(tmp.0.join("sns")).unwrap();
    let sns = tmp.0.join("sns").join("sns.db");
    {
        // tid 列存带空白 TEXT，WHERE tid = ?1 匹配不到，回退 load_raw 仍应按 trim 后的 tid 找到。
        let conn = rusqlite::Connection::open(&sns).unwrap();
        conn.execute(
            "CREATE TABLE SnsTimeLine(tid TEXT, user_name TEXT, content TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES(' 42 ', 'wxid_alice', ?)",
            [MOMENT_ALICE],
        )
        .unwrap();
    }
    let seed = 9_000_000_000_000_000_001u64;
    let mut plain = b"\xff\xd8\xff\xe0".to_vec();
    plain.extend((0..200u16).map(|i| (i % 251) as u8));
    let mut encrypted = plain.clone();
    decrypt_moments_media(&mut encrypted, seed, false);
    let input = tmp.0.join("cache.bin");
    fs::write(&input, &encrypted).unwrap();
    let vault = Vault::open(&tmp.0).unwrap();
    let out = tmp.0.join("out.jpg");
    let report = decrypt_moment_media_file(&vault, 42, Some("m1"), &input, &out).unwrap();
    assert!(report.decrypted);
    assert_eq!(fs::read(&out).unwrap(), plain);
    assert_no_sidecars(&sns);
}

fn ref_favorites_query(all: &[wxlink_vault::FavoriteView], q: &FavoriteQuery) -> FavoritesPage {
    let limit = if q.limit == 0 { 20 } else { q.limit.min(500) };
    let offset = q.offset;
    let needle = q.query.trim().to_lowercase();
    let tag_needle = q
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut items = all.to_vec();
    items.sort_by(|a, b| {
        b.update_time
            .cmp(&a.update_time)
            .then_with(|| b.local_id.cmp(&a.local_id))
    });
    let filtered: Vec<wxlink_vault::FavoriteView> = items
        .into_iter()
        .filter(|item| {
            if q.fav_type.is_some_and(|wanted| item.item_type != wanted) {
                return false;
            }
            if q.after_time.is_some_and(|after| item.update_time < after)
                || q.before_time
                    .is_some_and(|before| item.update_time > before)
            {
                return false;
            }
            if let Some(needle) = &tag_needle {
                if !item
                    .tags
                    .iter()
                    .any(|tag| tag.to_lowercase().contains(needle))
                {
                    return false;
                }
            }
            if !needle.is_empty() {
                let hay = format!(
                    "{}\n{}\n{}\n{}\n{}\n{}\n{}",
                    item.title,
                    item.description,
                    item.tags.join(" "),
                    item.url,
                    item.source,
                    item.from_name,
                    item.chat_name
                )
                .to_lowercase();
                if !hay.contains(&needle) && !item.text.to_lowercase().contains(&needle) {
                    return false;
                }
            }
            true
        })
        .collect();
    let total = filtered.len();
    let favorites: Vec<wxlink_vault::FavoriteView> =
        filtered.into_iter().skip(offset).take(limit).collect();
    FavoritesPage {
        has_more: offset.saturating_add(favorites.len()) < total,
        favorites,
        total,
        limit,
        offset,
        contacts_available: true,
    }
}

fn expected_fav_text(pieces: [String; 6]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for p in &pieces {
        let t = p.trim();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out.join("\n")
}

#[test]
fn favorites_combined_filters_match_reference() {
    let tmp = TempDir::new("fav-combo");
    fs::create_dir_all(tmp.0.join("favorite")).unwrap();
    fs::create_dir_all(tmp.0.join("contact")).unwrap();
    make_contact_db(&tmp.0.join("contact").join("contact.db"));
    let fav_db = tmp.0.join("favorite").join("favorite.db");
    let types = [1i64, 5, 8, 6, 18];
    let mut expected_views = Vec::new();
    {
        let db = rusqlite::Connection::open(&fav_db).unwrap();
        db.execute_batch(
            "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, source_id TEXT, fromusr TEXT, realchatname TEXT, star INTEGER);
             CREATE TABLE fav_tag_db_item(local_id INTEGER PRIMARY KEY AUTOINCREMENT, server_id INTEGER, name TEXT, seq INTEGER);
             CREATE TABLE fav_bind_tag_db_item(tag_local_id INTEGER, tag_server_id INTEGER, fav_local_id INTEGER, fav_server_id INTEGER, op_code INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO fav_tag_db_item VALUES(501,601,'WorkTag',1)",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO fav_tag_db_item VALUES(502,602,'Travel',2)", [])
            .unwrap();

        for i in 0..40i64 {
            let local_id = i + 1;
            let server_id = 9000 + i;
            let item_type = types[(i as usize) % types.len()];
            let update_time = 1_710_000_000 + (i * 13) % 120;
            let source_col = format!("colsrc{}", i % 2);
            let (star_sql, starred) = if i % 7 == 0 {
                ("true", true)
            } else if i % 3 == 0 {
                ("1", true)
            } else {
                ("0", false)
            };
            let (bound_tag, tag_local, tag_server) = if i % 2 == 0 {
                ("WorkTag", 501i64, 601i64)
            } else {
                ("Travel", 502i64, 602i64)
            };

            let content: String;
            let mut raw_from = String::new();
            let realchatname = if i % 3 == 0 {
                "room_demo@chatroom".to_string()
            } else {
                String::new()
            };
            let (title, description, url, tags, source, from_user, from_name, parse_error);
            if i % 10 == 9 {
                content = "<favitem><broken".to_string();
                title = String::new();
                description = String::new();
                url = String::new();
                tags = vec![bound_tag.to_string()];
                source = source_col.clone();
                from_user = String::new();
                from_name = String::new();
                parse_error = true;
            } else if i % 10 == 8 {
                content = format!("plain note {i} 笔记");
                raw_from = "wxid_alice".to_string();
                title = String::new();
                description = content.clone();
                url = String::new();
                tags = vec![bound_tag.to_string()];
                source = source_col.clone();
                from_user = "wxid_alice".to_string();
                from_name = "Alice Boss".to_string();
                parse_error = false;
            } else {
                title = format!("Title {i} Café");
                description = format!("Desc info {i}");
                url = format!("https://example.com/{i}");
                let inline = format!("inline{}", i % 4);
                let from_part = if i % 4 == 0 {
                    raw_from = "wxid_alice".to_string();
                    String::new()
                } else {
                    "<fromusr>wxid_bob</fromusr>".to_string()
                };
                let src_part = if i % 3 == 1 {
                    source = source_col.clone();
                    String::new()
                } else {
                    let s = format!("Src {}", i % 3);
                    let xml = format!("<srcdisplayname>{s}</srcdisplayname>");
                    source = s;
                    xml
                };
                content = format!(
                    "<favitem type='99'><title>{title}</title><desc>{description}</desc>\
                     <link>{url}?token=secret</link>{from_part}{src_part}\
                     <taglist><tag>{inline}</tag></taglist></favitem>"
                );
                tags = vec![bound_tag.to_string(), inline];
                from_user = if i % 4 == 0 { "wxid_alice" } else { "wxid_bob" }.to_string();
                from_name = if i % 4 == 0 { "Alice Boss" } else { "Bob" }.to_string();
                parse_error = false;
            }
            let chat = realchatname.clone();
            let chat_name = chat.clone();
            let text = expected_fav_text([
                title.clone(),
                description.clone(),
                tags.join(" "),
                source.clone(),
                String::new(),
                url.clone(),
            ]);

            db.execute(
                "INSERT INTO fav_db_item VALUES(?,?,?,?,?,?,?,?,?)",
                params![
                    local_id,
                    server_id,
                    item_type,
                    update_time,
                    content,
                    source_col,
                    raw_from,
                    realchatname,
                    star_sql
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO fav_bind_tag_db_item VALUES(?,?,?,?,1)",
                params![tag_local, tag_server, local_id, server_id],
            )
            .unwrap();

            expected_views.push(wxlink_vault::FavoriteView {
                local_id,
                server_id,
                item_type,
                type_name: FavoriteType::name(item_type),
                title,
                description,
                text,
                url,
                tags,
                source,
                from_user,
                from_name,
                chat,
                chat_name,
                update_time,
                update_time_text: wxlink_common::time::format_unix_ts(update_time),
                starred,
                data_format: String::new(),
                file_size: None,
                duration: None,
                full_md5: String::new(),
                msg_id: String::new(),
                location: None,
                items: Vec::new(),
                parse_error,
            });
        }
    }

    let before_sha = sha(&fav_db);
    let vault = Vault::open(&tmp.0).unwrap();

    let mut queries: Vec<FavoriteQuery> = Vec::new();
    for ft in [None, Some(1), Some(5), Some(8), Some(6), Some(18)] {
        for tag in [
            None,
            Some("work".to_string()),
            Some("TRAVEL".to_string()),
            Some("inline2".to_string()),
        ] {
            queries.push(FavoriteQuery {
                fav_type: ft,
                tag,
                ..Default::default()
            });
        }
    }
    let q_pool = [
        "",
        "cafe",
        "alice boss",
        "bob",
        "plain note",
        "worktag",
        "example.com",
        "src 0",
        "room_demo",
        "笔记",
    ];
    let mut seed: u64 = 12345;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as usize
    };
    for _ in 0..100 {
        let t1 = 1_710_000_000 + (next() % 120) as i64;
        let t2 = 1_710_000_000 + (next() % 120) as i64;
        let (after_time, before_time) = if t1 <= t2 {
            (Some(t1), Some(t2))
        } else {
            (Some(t2), Some(t1))
        };
        queries.push(FavoriteQuery {
            query: q_pool[next() % q_pool.len()].to_string(),
            fav_type: [None, Some(1), Some(5), Some(8)][next() % 4],
            tag: [
                None,
                Some("work".into()),
                Some("travel".into()),
                Some("inline1".into()),
            ][next() % 4]
                .clone(),
            after_time: if next() % 2 == 0 { after_time } else { None },
            before_time: if next() % 3 == 0 { before_time } else { None },
            limit: [0usize, 1, 3, 20, 500][next() % 5],
            offset: [0usize, 2, 10, 50][next() % 4],
        });
    }

    for q in &queries {
        let expected = ref_favorites_query(&expected_views, q);
        let actual = query_favorites(&vault, q).unwrap();
        assert_eq!(actual, expected, "收藏过滤参数不一致: {q:?}");
    }
    assert_eq!(sha(&fav_db), before_sha);
    assert_no_sidecars(&fav_db);
}

#[test]
fn vault_level_new_entry_points_and_schema_mapping_work_end_to_end() {
    let tmp = TempDir::new("vault-new-apis");
    fs::create_dir_all(tmp.0.join("contact")).unwrap();
    fs::create_dir_all(tmp.0.join("favorite")).unwrap();
    fs::create_dir_all(tmp.0.join("sns")).unwrap();

    let contact_path = tmp.0.join("contact").join("contact.db");
    {
        let conn = rusqlite::Connection::open(&contact_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, remark TEXT, nick_name TEXT);
             CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
             CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
             CREATE TABLE name2id(username TEXT PRIMARY KEY);
             INSERT INTO contact VALUES
               (1, 'wxid_f1', 1, '', 1, 0, 0, '', 'FriendOne'),
               (2, 'wxid_cached', 3, '', 4, 0, 0, '', 'CacheOne'),
               (3, 'room_name@chatroom', 2, '', 1, 0, 0, '', '群昵称甲');
             INSERT INTO chat_room VALUES (7, 'room_name@chatroom', 'wxid_f1', NULL);
             INSERT INTO chatroom_member VALUES (7, 1), (7, 2), (7, 88);
             INSERT INTO name2id(rowid, username) VALUES (88, 'wxid_decoy_name2id');",
        )
        .unwrap();
    }
    let fav_path = tmp.0.join("favorite").join("favorite.db");
    {
        let conn = rusqlite::Connection::open(&fav_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY, type INTEGER, update_time INTEGER, content TEXT);
             INSERT INTO fav_db_item VALUES (1, 1, 100, '<favitem><title>收藏甲</title><cdn_datakey>SECRET_FAV</cdn_datakey></favitem>');",
        )
        .unwrap();
    }
    let sns_path = tmp.0.join("sns").join("sns.db");
    {
        let conn = rusqlite::Connection::open(&sns_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT);",
        )
        .unwrap();
        // 半截 XML 在容错 parse 下会被当成正常帖子，strict 下必须计入 skipped_malformed。
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES (-5, 'wxid_f1', '<SnsDataItem><TimelineObject><id>-5</id><createTime>1700000000</createTime><contentDesc>半截帖子')",
            [],
        )
        .unwrap();
    }

    let vault = Vault::open(&tmp.0).unwrap();

    let contacts = query_contacts(&vault, &ContactQuery::default()).unwrap();
    assert_eq!(contacts.kind, "friend");
    assert_eq!(contacts.total, 1);
    assert_eq!(contacts.contacts[0].username, "wxid_f1");
    assert_eq!(contacts.contacts[0].source_table, "contact");

    let ro_contact = rusqlite::Connection::open_with_flags(
        &contact_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let via_conn = query_contacts_conn(&ro_contact, &ContactQuery::default()).unwrap();
    assert_eq!(contacts, via_conn);

    // 按精确群名定位群，返回值填真实群 wxid；88 不在 contact.id 里，绝不回退去查 name2id。
    let gm = group_members(
        &vault,
        &GroupQuery {
            group: "群昵称甲".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gm.group, "room_name@chatroom");
    assert_eq!(gm.total, 3);
    // member_id=2 对应 contact.id=2（local_type=3 的群成员缓存同样按 contact.id 解析），只有 88 未解析。
    assert_eq!(gm.unresolved_count, 1);
    let unresolved = gm.members.iter().find(|m| m.member_id == 88).unwrap();
    assert_eq!(unresolved.username, "");
    assert_eq!(unresolved.display_name, "88");
    assert_eq!(unresolved.group_nick, "");
    let gm_conn = group_members_conn(
        &ro_contact,
        &GroupQuery {
            group: "群昵称甲".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gm, gm_conn);

    // 收藏夹不传 contact_conn 时 contacts_available=false；传 Vault 且 contact.db 可读时为 true。
    let fav_with_contacts = query_favorites(&vault, &FavoriteQuery::default()).unwrap();
    assert!(fav_with_contacts.contacts_available);
    assert_eq!(fav_with_contacts.favorites[0].title, "收藏甲");
    let ro_fav = rusqlite::Connection::open_with_flags(
        &fav_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let fav_no_contacts = query_favorites_conn(&ro_fav, None, &FavoriteQuery::default()).unwrap();
    assert!(!fav_no_contacts.contacts_available);

    // 缺必需列的收藏表映射为 Schema（而非 Database 或静默填 0）。
    let fav_only_local = rusqlite::Connection::open_in_memory().unwrap();
    fav_only_local
        .execute_batch("CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY);")
        .unwrap();
    assert!(matches!(
        query_favorites_conn(&fav_only_local, None, &FavoriteQuery::default()),
        Err(VaultError::Schema(_))
    ));

    // 朋友圈负 tid 正常解析；截断 XML 计入 skipped_malformed 不返回半截正文。
    let moments = query_moments(&vault, &MomentQuery::default()).unwrap();
    assert_eq!(moments.total, 0);
    assert_eq!(moments.skipped_malformed, 1);
    let ro_sns = rusqlite::Connection::open_with_flags(
        &sns_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        moments,
        query_moments_conn(&ro_sns, &MomentQuery::default()).unwrap()
    );

    assert_eq!(parse_time_value(&serde_json::json!(86_400)), Some(86_400));
    assert_eq!(
        parse_time_value(&serde_json::json!("1970-01-02")),
        wxlink_common::time::parse_time_spec("1970-01-02").ok()
    );
    assert_no_sidecars(&contact_path);
    assert_no_sidecars(&fav_path);
    assert_no_sidecars(&sns_path);
}
