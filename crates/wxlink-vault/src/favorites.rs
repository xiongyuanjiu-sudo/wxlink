//! 只读收藏夹（`favorite/favorite.db`）。
//!
//! 收藏 XML 里的 CDN datakey、thumbkey、签名参数和原始 XML 都不出现在返回模型里；
//! 未知或损坏条目保留本地 id/时间并标 `parse_error`，不会被当成正常正文。

use std::collections::HashMap;

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use wxlink_common::time::format_unix_ts;
use wxlink_message::xml::Node;

use crate::xml_util::{child_text, descendants, first_descendant};
use crate::{cell_to_string, open_read_only, table_exists, trim_blank, Result, Vault, VaultError};

pub struct FavoriteType;

impl FavoriteType {
    pub fn parse(raw: &str) -> Option<i64> {
        let text = raw.trim().to_ascii_lowercase();
        if text.is_empty() {
            return None;
        }
        if let Ok(number) = text.parse::<i64>() {
            return Some(number);
        }
        Some(match text.as_str() {
            "text" => 1,
            "image" => 2,
            "voice" => 3,
            "video" => 4,
            "link" => 5,
            "location" => 6,
            "music" => 7,
            "file" => 8,
            "chat_log" => 14,
            "app_msg" => 16,
            "chat_record" => 17,
            "note" => 18,
            "miniprogram" => 19,
            _ => return None,
        })
    }

    pub fn name(id: i64) -> String {
        match id {
            1 => "text".into(),
            2 => "image".into(),
            3 => "voice".into(),
            4 => "video".into(),
            5 => "link".into(),
            6 => "location".into(),
            7 => "music".into(),
            8 => "file".into(),
            14 => "chat_log".into(),
            16 => "app_msg".into(),
            17 => "chat_record".into(),
            18 => "note".into(),
            19 => "miniprogram".into(),
            other => format!("type_{other}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteLocation {
    pub name: String,
    pub label: String,
    pub lat: String,
    pub lng: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteSubItem {
    pub title: String,
    pub description: String,
    pub data_format: String,
    pub full_md5: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteView {
    pub local_id: i64,
    pub server_id: i64,
    pub item_type: i64,
    pub type_name: String,
    pub title: String,
    pub description: String,
    /// 用于搜索的拼合文本，不包含原始 XML。
    pub text: String,
    pub url: String,
    pub tags: Vec<String>,
    pub source: String,
    pub from_user: String,
    pub from_name: String,
    pub chat: String,
    pub chat_name: String,
    pub update_time: i64,
    pub update_time_text: String,
    pub starred: bool,
    pub data_format: String,
    pub file_size: Option<i64>,
    pub duration: Option<i64>,
    pub full_md5: String,
    pub msg_id: String,
    pub location: Option<FavoriteLocation>,
    pub items: Vec<FavoriteSubItem>,
    pub parse_error: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FavoriteQuery {
    pub query: String,
    pub fav_type: Option<i64>,
    pub tag: Option<String>,
    pub after_time: Option<i64>,
    pub before_time: Option<i64>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoritesPage {
    pub favorites: Vec<FavoriteView>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    #[serde(default)]
    pub contacts_available: bool,
}

#[derive(Debug, Default)]
struct ParsedFav {
    title: String,
    description: String,
    url: String,
    source_name: String,
    from_user: String,
    chat: String,
    data_format: String,
    file_size: Option<i64>,
    duration: Option<i64>,
    full_md5: String,
    msg_id: String,
    location: Option<FavoriteLocation>,
    inline_tags: Vec<String>,
    items: Vec<FavoriteSubItem>,
    parse_error: bool,
}

pub fn query_favorites(vault: &Vault, query: &FavoriteQuery) -> Result<FavoritesPage> {
    let path = vault.resolve(&["favorite/favorite.db", "favorite.db"])?;
    let conn = open_read_only(path, "收藏夹库 favorite.db")?;
    // contact.db 缺失或打不开只降级联系人显示名，绝不让收藏查询整体失败。
    let contact_conn = vault
        .resolve(&["contact/contact.db", "contact.db"])
        .ok()
        .and_then(|p| open_read_only(p, "联系人库 contact.db").ok());
    query_favorites_conn(&conn, contact_conn.as_ref(), query)
}

/// 在已打开的 `favorite.db`（以及可选 `contact.db`）只读连接上查询收藏夹。
pub fn query_favorites_conn(
    fav_conn: &Connection,
    contact_conn: Option<&Connection>,
    query: &FavoriteQuery,
) -> Result<FavoritesPage> {
    if let (Some(after), Some(before)) = (query.after_time, query.before_time) {
        if after > before {
            return Err(VaultError::InvalidArgument(format!(
                "after_time={after} 晚于 before_time={before}，时间范围为空"
            )));
        }
    }
    let limit = if query.limit == 0 {
        20
    } else {
        query.limit.min(500)
    };
    let offset = query.offset;
    let needle = query.query.trim().to_lowercase();
    let tag_needle = query
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    if !table_exists(fav_conn, "fav_db_item")? {
        return Err(VaultError::Schema(
            "favorite.db 缺少 fav_db_item 表，无法识别为可读的收藏夹库".into(),
        ));
    }
    let (contacts, contacts_available) = match contact_conn {
        Some(c) => load_contacts(c),
        None => (HashMap::new(), false),
    };
    let tag_map = load_tag_map(fav_conn)?;
    let mut stmt = fav_conn
        .prepare("SELECT * FROM fav_db_item")
        .map_err(|e| error_for("读取收藏表结构", e))?;
    // 列下标在查询开始前解析一次存成局部变量，行循环不再按列名小写化查表分配 String。
    let (
        idx_local_id,
        idx_server_id,
        idx_type,
        idx_update_time,
        idx_content,
        idx_source_id,
        idx_fromusr,
        idx_realchatname,
        idx_star,
    ) = {
        let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let find = |target: &str| {
            names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(target))
        };
        (
            find("local_id"),
            find("server_id"),
            find("type"),
            find("update_time"),
            find("content"),
            find("source_id"),
            find("fromusr"),
            find("realchatname"),
            find("star"),
        )
    };
    // local_id/type/update_time/content 是解析与过滤的根基，缺列静默填 0/空串会把整表数据伪装成损坏条目。
    let mut missing = Vec::new();
    for (name, found) in [
        ("local_id", idx_local_id.is_some()),
        ("type", idx_type.is_some()),
        ("update_time", idx_update_time.is_some()),
        ("content", idx_content.is_some()),
    ] {
        if !found {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        return Err(VaultError::Schema(format!(
            "favorite.db 的 fav_db_item 缺少必需列：{}",
            missing.join("、")
        )));
    }
    let (Some(idx_local_id), Some(idx_type), Some(idx_update_time), Some(idx_content)) =
        (idx_local_id, idx_type, idx_update_time, idx_content)
    else {
        return Err(VaultError::Schema(
            "favorite.db 的 fav_db_item 缺少必需列".into(),
        ));
    };
    let mut rows = stmt.query([]).map_err(|e| error_for("扫描收藏夹", e))?;
    let mut candidates: Vec<FavCandidate> = Vec::new();
    while let Some(row) = rows.next().map_err(|e| error_for("读取收藏行", e))? {
        let text_at = |idx: Option<usize>| -> Result<String> {
            match idx {
                Some(i) => Ok(cell_to_string(
                    row.get_ref(i).map_err(|e| error_for("读取收藏列", e))?,
                )),
                None => Ok(String::new()),
            }
        };
        let int_at = |idx: Option<usize>| -> Result<i64> {
            let Some(i) = idx else {
                return Ok(0);
            };
            let value = row.get_ref(i).map_err(|e| error_for("读取收藏数值列", e))?;
            Ok(match value {
                ValueRef::Integer(v) => v,
                ValueRef::Real(v) => v as i64,
                ValueRef::Text(v) => String::from_utf8_lossy(v).trim().parse().unwrap_or(0),
                _ => 0,
            })
        };
        let local_id = int_at(Some(idx_local_id))?;
        let item_type = int_at(Some(idx_type))?;
        let update_time = int_at(Some(idx_update_time))?;

        // type 与 update_time 只来自列字段、不依赖 XML，先过滤可直接跳过 parse_fav_xml。
        if query.fav_type.is_some_and(|wanted| item_type != wanted)
            || query.after_time.is_some_and(|after| update_time < after)
            || query.before_time.is_some_and(|before| update_time > before)
        {
            continue;
        }

        let server_id = int_at(idx_server_id)?;
        let content = text_at(Some(idx_content))?;
        let source_col = text_at(idx_source_id)?;
        let raw_from = text_at(idx_fromusr)?;
        let raw_chat = text_at(idx_realchatname)?;
        let starred = int_at(idx_star)? != 0
            || matches!(
                text_at(idx_star)?.trim().to_ascii_lowercase().as_str(),
                "true" | "yes"
            );
        let parsed = parse_fav_xml(&content);
        // 标签绑定同时可能写 fav_local_id 与 fav_server_id（实测存在只写其一或两者不一致），
        // 两个索引都查并按顺序去重，不能只看 fav_local_id 丢掉 server_id 关联的标签。
        let mut tags = Vec::new();
        if local_id != 0 {
            if let Some(bound) = tag_map.by_local.get(&local_id) {
                for tag in bound {
                    push_unique(&mut tags, tag);
                }
            }
        }
        if server_id != 0 {
            if let Some(bound) = tag_map.by_server.get(&server_id) {
                for tag in bound {
                    push_unique(&mut tags, tag);
                }
            }
        }
        for tag in &parsed.inline_tags {
            push_unique(&mut tags, tag);
        }
        // tag 依赖 XML 内联标签与绑定标签，合并后立即判掉，不再为其拼 text / 格式化时间。
        if let Some(wanted) = &tag_needle {
            if !tags.iter().any(|tag| tag.to_lowercase().contains(wanted)) {
                continue;
            }
        }
        candidates.push(FavCandidate {
            local_id,
            server_id,
            item_type,
            update_time,
            starred,
            source_col,
            raw_from,
            raw_chat,
            tags,
            parsed,
        });
    }
    candidates.sort_by(|a, b| {
        b.update_time
            .cmp(&a.update_time)
            .then_with(|| b.local_id.cmp(&a.local_id))
    });

    let mut favorites: Vec<FavoriteView> = Vec::new();
    let mut total = 0usize;
    let mut hay = String::new();
    for cand in candidates {
        let mut built_text: Option<String> = None;
        if !needle.is_empty() {
            // query 依赖 title/source/from_name 等拼接文本，精确按原 hay/text 表达式判断。
            let source = fav_source(&cand);
            let (_, from_name, _, chat_name) = fav_parties(&cand, &contacts);
            let text = build_fav_text(&cand.parsed, &cand.tags, &source);
            hay.clear();
            hay.push_str(&cand.parsed.title);
            hay.push('\n');
            hay.push_str(&cand.parsed.description);
            hay.push('\n');
            hay.push_str(&cand.tags.join(" "));
            hay.push('\n');
            hay.push_str(&cand.parsed.url);
            hay.push('\n');
            hay.push_str(&source);
            hay.push('\n');
            hay.push_str(&from_name);
            hay.push('\n');
            hay.push_str(&chat_name);
            if !hay.to_lowercase().contains(&needle) && !text.to_lowercase().contains(&needle) {
                continue;
            }
            built_text = Some(text);
        }
        let pos = total;
        total += 1;
        if pos < offset || favorites.len() >= limit {
            continue;
        }
        let source = fav_source(&cand);
        let (from_user, from_name, chat, chat_name) = fav_parties(&cand, &contacts);
        let text = built_text.unwrap_or_else(|| build_fav_text(&cand.parsed, &cand.tags, &source));
        favorites.push(FavoriteView {
            local_id: cand.local_id,
            server_id: cand.server_id,
            item_type: cand.item_type,
            type_name: FavoriteType::name(cand.item_type),
            title: cand.parsed.title,
            description: cand.parsed.description,
            text,
            url: cand.parsed.url,
            tags: cand.tags,
            source,
            from_user,
            from_name,
            chat,
            chat_name,
            update_time: cand.update_time,
            update_time_text: format_unix_ts(cand.update_time),
            starred: cand.starred,
            data_format: cand.parsed.data_format,
            file_size: cand.parsed.file_size,
            duration: cand.parsed.duration,
            full_md5: cand.parsed.full_md5,
            msg_id: cand.parsed.msg_id,
            location: cand.parsed.location,
            items: cand.parsed.items,
            parse_error: cand.parsed.parse_error,
        });
    }
    Ok(FavoritesPage {
        has_more: offset.saturating_add(favorites.len()) < total,
        favorites,
        total,
        limit,
        offset,
        contacts_available,
    })
}

struct FavCandidate {
    local_id: i64,
    server_id: i64,
    item_type: i64,
    update_time: i64,
    starred: bool,
    source_col: String,
    raw_from: String,
    raw_chat: String,
    tags: Vec<String>,
    parsed: ParsedFav,
}

fn fav_source(cand: &FavCandidate) -> String {
    if cand.parsed.source_name.trim().is_empty() {
        cand.source_col.trim().to_string()
    } else {
        cand.parsed.source_name.trim().to_string()
    }
}

fn fav_parties(
    cand: &FavCandidate,
    contacts: &HashMap<String, String>,
) -> (String, String, String, String) {
    let from_user =
        first_nonempty([cand.raw_from.trim(), cand.parsed.from_user.trim()]).to_string();
    let chat = first_nonempty([cand.raw_chat.trim(), cand.parsed.chat.trim()]).to_string();
    let from_name = contacts
        .get(&from_user)
        .cloned()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| from_user.clone());
    let chat_name = contacts
        .get(&chat)
        .cloned()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| chat.clone());
    (from_user, from_name, chat, chat_name)
}

fn build_fav_text(parsed: &ParsedFav, tags: &[String], source: &str) -> String {
    let tag_text = tags.join(" ");
    let loc_text = parsed
        .location
        .as_ref()
        .map(|loc| format!("{} {}", loc.name, loc.label))
        .unwrap_or_default();
    let pieces = [
        parsed.title.as_str(),
        parsed.description.as_str(),
        tag_text.as_str(),
        source,
        loc_text.as_str(),
        parsed.url.as_str(),
    ];
    let mut text_parts: Vec<&str> = Vec::new();
    for piece in pieces {
        let piece = piece.trim();
        if !piece.is_empty() && !text_parts.contains(&piece) {
            text_parts.push(piece);
        }
    }
    text_parts.join("\n")
}

fn first_nonempty(values: [&str; 2]) -> &str {
    values
        .into_iter()
        .find(|v| !v.trim().is_empty())
        .unwrap_or("")
}

fn load_contacts(conn: &Connection) -> (HashMap<String, String>, bool) {
    let out = HashMap::new();
    if !table_exists(conn, "contact").unwrap_or(false) {
        return (out, false);
    }
    let mut loaded = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT username, COALESCE(remark,''), COALESCE(nick_name,''), COALESCE(alias,'') FROM contact",
    ) else {
        return (out, false);
    };
    let Ok(mut rows) = stmt.query([]) else {
        return (out, false);
    };
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let Ok(name_ref) = row.get_ref(0) else {
                    return (out, false);
                };
                let username = cell_to_string(name_ref);
                if username.trim().is_empty() {
                    continue;
                }
                let mut values = [String::new(), String::new(), String::new()];
                let mut read_ok = true;
                for (slot, idx) in values.iter_mut().zip(1..=3) {
                    match row.get_ref(idx) {
                        Ok(value) => *slot = cell_to_string(value).trim().to_string(),
                        Err(_) => read_ok = false,
                    }
                }
                if !read_ok {
                    return (out, false);
                }
                let display = values
                    .into_iter()
                    .find(|v| !trim_blank(v).is_empty())
                    .unwrap_or_else(|| username.trim().to_string());
                loaded.insert(username.trim().to_string(), display);
            }
            Ok(None) => break,
            Err(_) => return (out, false),
        }
    }
    drop(rows);
    drop(stmt);

    // stranger 里可能有尚未转为正式好友的来源人，contact 未覆盖时补进来丰富来源显示名；
    // stranger 读取失败不影响 contact 已成功加载的事实。
    if table_exists(conn, "stranger").unwrap_or(false) {
        if let Ok(mut sstmt) = conn.prepare(
            "SELECT username, COALESCE(remark,''), COALESCE(nick_name,''), COALESCE(alias,'') FROM stranger",
        ) {
            if let Ok(mut srows) = sstmt.query([]) {
                while let Ok(Some(row)) = srows.next() {
                    let Ok(name_ref) = row.get_ref(0) else {
                        break;
                    };
                    let username = cell_to_string(name_ref);
                    let key = username.trim().to_string();
                    if key.is_empty() || loaded.contains_key(&key) {
                        continue;
                    }
                    let mut values = [String::new(), String::new(), String::new()];
                    for (slot, idx) in values.iter_mut().zip(1..=3) {
                        if let Ok(value) = row.get_ref(idx) {
                            *slot = cell_to_string(value).trim().to_string();
                        }
                    }
                    let display = values
                        .into_iter()
                        .find(|v| !trim_blank(v).is_empty())
                        .unwrap_or_else(|| key.clone());
                    loaded.insert(key, display);
                }
            }
        }
    }
    (loaded, true)
}

#[derive(Default)]
struct TagBindings {
    by_local: HashMap<i64, Vec<String>>,
    by_server: HashMap<i64, Vec<String>>,
}

fn load_tag_map(conn: &Connection) -> Result<TagBindings> {
    let mut out = TagBindings::default();
    if !table_exists(conn, "fav_tag_db_item")? || !table_exists(conn, "fav_bind_tag_db_item")? {
        return Ok(out);
    }
    let mut by_local = HashMap::new();
    let mut by_server = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT local_id, server_id, name FROM fav_tag_db_item")
            .map_err(|e| error_for("读取收藏标签", e))?;
        let mut rows = stmt.query([]).map_err(|e| error_for("扫描收藏标签", e))?;
        while let Some(row) = rows.next().map_err(|e| error_for("读取标签行", e))? {
            let local = value_i64(row.get_ref(0).map_err(|e| error_for("读取标签 id", e))?);
            let server = value_i64(
                row.get_ref(1)
                    .map_err(|e| error_for("读取标签服务 id", e))?,
            );
            let name = cell_to_string(row.get_ref(2).map_err(|e| error_for("读取标签名", e))?)
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            if local != 0 {
                by_local.insert(local, name.clone());
            }
            if server != 0 {
                by_server.insert(server, name);
            }
        }
    }
    let mut stmt = conn
        .prepare("SELECT fav_local_id, fav_server_id, tag_local_id, tag_server_id FROM fav_bind_tag_db_item ORDER BY rowid")
        .map_err(|e| error_for("读取收藏标签绑定", e))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| error_for("扫描收藏标签绑定", e))?;
    while let Some(row) = rows.next().map_err(|e| error_for("读取绑定行", e))? {
        let fav_local = value_i64(row.get_ref(0).map_err(|e| error_for("读取收藏 id", e))?);
        let fav_server = value_i64(
            row.get_ref(1)
                .map_err(|e| error_for("读取收藏服务 id", e))?,
        );
        let tag_local = value_i64(
            row.get_ref(2)
                .map_err(|e| error_for("读取绑定标签 id", e))?,
        );
        let tag_server = value_i64(
            row.get_ref(3)
                .map_err(|e| error_for("读取绑定服务 id", e))?,
        );
        let name = by_local
            .get(&tag_local)
            .or_else(|| by_server.get(&tag_server));
        if let Some(name) = name {
            for (id, map) in [
                (fav_local, &mut out.by_local),
                (fav_server, &mut out.by_server),
            ] {
                if id != 0 {
                    let bucket: &mut Vec<String> = map.entry(id).or_default();
                    if !bucket.iter().any(|existing| existing == name) {
                        bucket.push(name.clone());
                    }
                }
            }
        }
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

fn parse_fav_xml(content: &str) -> ParsedFav {
    let mut out = ParsedFav::default();
    // 先去 BOM 再 trim：否则 BOM 落在字符串开头，starts_with('<') 为 false 会误走纯文本分支泄露整段 XML。
    let raw = content.trim_start_matches('\u{feff}').trim();
    if raw.is_empty() {
        return out;
    }
    let xml_slice = if raw.starts_with('<') {
        Some(raw)
    } else if let Some(idx) = raw.find('<') {
        if raw[..idx].trim_end().ends_with(':') {
            Some(&raw[idx..])
        } else {
            None
        }
    } else {
        None
    };
    match xml_slice {
        Some(xml) => parse_fav_xml_body(xml, out),
        None => {
            // 只要含 '<' 就疑似 XML（例如乱前缀后接未闭合 `<favitem><cdn_datakey>SECRET`），
            // 绝不能走纯文本回退把含秘密字段的原文写进 description。
            if raw.contains('<') {
                out.parse_error = true;
            } else {
                out.description = raw.to_string();
            }
            out
        }
    }
}

fn parse_fav_xml_body(xml: &str, mut out: ParsedFav) -> ParsedFav {
    let Ok(root) = wxlink_message::xml::parse_strict(xml.trim_start_matches('\u{feff}').trim())
    else {
        // 解析失败（截断/错配/尾部垃圾等）时 title/desc/url 一律保持空，只保留列里的 id/时间。
        out.parse_error = true;
        return out;
    };
    let mut titles = Vec::new();
    let mut descs = Vec::new();
    let all_nodes = walk_all(&root);
    for node in &all_nodes {
        match node.name.as_str() {
            "title" | "datatitle" | "pagetitle" | "poiname" => {
                push_unique(&mut titles, node.text.trim())
            }
            "desc" | "datadesc" | "pagedesc" | "label" => push_unique(&mut descs, node.text.trim()),
            _ => {}
        }
    }
    // 根直接子标签 title 才是收藏条目自身标题；walk_all 首个 title 可能来自嵌套卡片。
    let direct_title = root
        .child("title")
        .map(|n| child_text(n, "title"))
        .unwrap_or_default();
    let web_title = root
        .child("weburlitem")
        .map(|n| child_text(n, "pagetitle"))
        .unwrap_or_default();
    let mut dataitems = Vec::new();
    descendants(&root, "dataitem", &mut dataitems);
    let mut data_title = String::new();
    for item in &dataitems {
        let t = child_text(item, "datatitle");
        if !t.is_empty() {
            data_title = t;
            break;
        }
    }
    let loc_title = first_descendant(&root, "locitem")
        .map(|loc| child_text(loc, "poiname"))
        .unwrap_or_default();
    out.title = [
        direct_title,
        web_title,
        data_title,
        loc_title,
        titles.first().cloned().unwrap_or_default(),
    ]
    .into_iter()
    .find(|t| !t.is_empty())
    .unwrap_or_default();
    let mut description_parts: Vec<String> = Vec::new();
    for desc in &descs {
        if desc != &out.title {
            push_unique(&mut description_parts, desc);
        }
    }
    for title in &titles {
        if title != &out.title {
            push_unique(&mut description_parts, title);
        }
    }
    out.description = description_parts.join(" | ");

    // source 下的 fromusr/realchatname 是收藏来源会话，优先于嵌套子条目里的同名字段。
    if let Some(source) = root.child("source") {
        out.from_user = child_text(source, "fromusr");
        out.chat = child_text(source, "realchatname");
    }
    let mut link_url = String::new();
    let mut stream_url = String::new();
    let mut datasrc_name = String::new();
    for node in all_nodes {
        match node.name.as_str() {
            "link" if link_url.is_empty() => {
                link_url = strip_favorite_url(&node.text, false);
            }
            "stream_weburl" if stream_url.is_empty() => {
                // stream_weburl 常是带正常分页/视频参数的网页流地址，不能整串剥 query；
                // strip_favorite_url(false) 已会剥 token/key/auth 等敏感参数及 qq CDN 全 query。
                stream_url = strip_favorite_url(&node.text, false);
            }
            "srcdisplayname" if out.source_name.is_empty() => {
                out.source_name = node.text.trim().to_string();
            }
            "datasrcname" if datasrc_name.is_empty() => {
                datasrc_name = node.text.trim().to_string();
            }
            "fromusr" if out.from_user.is_empty() => out.from_user = node.text.trim().to_string(),
            "realchatname" if out.chat.is_empty() => out.chat = node.text.trim().to_string(),
            "datafmt" if out.data_format.is_empty() => {
                out.data_format = node.text.trim().to_string()
            }
            "fullsize" if out.file_size.is_none() => {
                out.file_size = node.text.trim().parse::<i64>().ok()
            }
            "duration" if out.duration.is_none() => {
                out.duration = node.text.trim().parse::<i64>().ok()
            }
            "fullmd5" if out.full_md5.is_empty() => out.full_md5 = node.text.trim().to_string(),
            "msgid" if out.msg_id.is_empty() => out.msg_id = node.text.trim().to_string(),
            "fromnewmsgid" if out.msg_id.is_empty() => out.msg_id = node.text.trim().to_string(),
            _ => {}
        }
    }
    if out.source_name.is_empty() {
        out.source_name = datasrc_name;
    }
    out.url = first_nonempty([link_url.as_str(), stream_url.as_str()]).to_string();
    let mut taglists = Vec::new();
    descendants(&root, "taglist", &mut taglists);
    for list in taglists {
        for child in &list.children {
            if child.name == "tag" {
                push_unique(&mut out.inline_tags, child.text.trim());
            }
        }
    }
    if let Some(loc) = first_descendant(&root, "locitem") {
        let name = child_text(loc, "poiname");
        let label = child_text(loc, "label");
        let lat = child_text(loc, "lat");
        let lng = child_text(loc, "lng");
        if !name.is_empty() || !label.is_empty() || (!lat.is_empty() && !lng.is_empty()) {
            out.location = Some(FavoriteLocation {
                name,
                label,
                lat,
                lng,
            });
        }
    }
    for node in dataitems {
        let title = first_nonempty([
            child_text(node, "datatitle").as_str(),
            node.attr("title").as_str(),
        ])
        .to_string();
        let description = child_text(node, "datadesc");
        let data_format = child_text(node, "datafmt");
        let full_md5 = child_text(node, "fullmd5");
        if !title.is_empty() || !description.is_empty() || !data_format.is_empty() {
            out.items.push(FavoriteSubItem {
                title,
                description,
                data_format,
                full_md5,
            });
        }
    }
    out
}

fn walk_all(node: &Node) -> Vec<&Node> {
    let mut out = Vec::new();
    fn visit<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
        out.push(node);
        for child in &node.children {
            visit(child, out);
        }
    }
    visit(node, &mut out);
    out
}

fn push_unique(out: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !out.iter().any(|existing| existing == value) {
        out.push(value.to_string());
    }
}

fn strip_favorite_url(raw: &str, strip_all_query: bool) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let no_fragment = raw.split('#').next().unwrap_or(raw);
    let Some((before_q, query)) = no_fragment.split_once('?') else {
        return no_fragment.to_string();
    };
    let host = before_q
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(before_q)
        .split('/')
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    // mp.weixin.qq.com 是公众号文章页而非静态 CDN：整串剥 query 会丢掉 __biz/mid/idx 文章定位参数，
    // 签名/密钥类参数（含 chksm）交给下方参数级过滤去除。
    let cdn = ((host == "qq.com" || host.ends_with(".qq.com")) && host != "mp.weixin.qq.com")
        || host == "qpic.cn"
        || host.ends_with(".qpic.cn")
        || host == "qlogo.cn"
        || host.ends_with(".qlogo.cn");
    if strip_all_query || cdn {
        return before_q.to_string();
    }
    let safe: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair
                .split_once('=')
                .map(|(k, _)| k)
                .unwrap_or(pair)
                .to_ascii_lowercase();
            !["key", "token", "secret", "ticket", "auth", "sig", "chksm"]
                .iter()
                .any(|part| key.contains(part))
        })
        .collect();
    if safe.is_empty() {
        before_q.to_string()
    } else {
        format!("{before_q}?{}", safe.join("&"))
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

    #[test]
    fn parses_link_and_strips_secrets() {
        let parsed = parse_fav_xml(
            "<favitem type='5'><title>Q4 Design</title><desc>rollout</desc>\
             <link>https://example.com/design?id=42&amp;token=secret_tok&amp;key=secret_k#frag</link>\
             <cdn_datakey>SUPER_SECRET_CDN_KEY</cdn_datakey><cdn_thumbkey>THUMB_SECRET</cdn_thumbkey>\
             <taglist><tag>architecture</tag></taglist></favitem>",
        );
        assert!(!parsed.parse_error);
        assert_eq!(parsed.title, "Q4 Design");
        assert_eq!(parsed.url, "https://example.com/design?id=42");
        assert_eq!(parsed.inline_tags, vec!["architecture"]);
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("secret_tok"));
        assert!(!debug.contains("SUPER_SECRET"));
        assert!(!debug.contains("THUMB_SECRET"));
    }

    #[test]
    fn parses_file_location_and_prefix() {
        let file = parse_fav_xml(
            "wxid_alice:\n<favitem type='8'><datalist><dataitem><datatitle>invoice.pdf</datatitle>\
             <datadesc>Travel</datadesc><datafmt>pdf</datafmt><fullsize>128000</fullsize>\
             <fullmd5>deadbeef</fullmd5></dataitem></datalist><fromusr>wxid_alice</fromusr></favitem>",
        );
        assert_eq!(file.title, "invoice.pdf");
        assert_eq!(file.from_user, "wxid_alice");
        assert_eq!(file.file_size, Some(128000));
        assert_eq!(file.items[0].data_format, "pdf");
        let loc = parse_fav_xml(
            "<favitem type='6'><locitem><poiname>Coffee Lab</poiname><label>100 Market St</label>\
             <lat>31.23</lat><lng>121.47</lng></locitem></favitem>",
        );
        let loc = loc.location.unwrap();
        assert_eq!(loc.name, "Coffee Lab");
        assert_eq!(loc.lat, "31.23");
    }

    #[test]
    fn mp_weixin_article_url_keeps_article_params_but_drops_secrets() {
        let cleaned = strip_favorite_url(
            "https://mp.weixin.qq.com/s?__biz=MzA5&mid=2247&idx=1&chksm=deadbeef&token=tok123#rd",
            false,
        );
        assert_eq!(
            cleaned,
            "https://mp.weixin.qq.com/s?__biz=MzA5&mid=2247&idx=1"
        );
        assert_eq!(
            strip_favorite_url("https://a.qq.com/cdn.bin?x=1", false),
            "https://a.qq.com/cdn.bin",
            "普通 qq.com 域名仍按原规则去 query"
        );
    }

    #[test]
    fn malformed_and_plain_content_are_marked_without_secrets() {
        let broken = parse_fav_xml("<favitem><broken");
        assert!(broken.parse_error);
        let plain = parse_fav_xml("just plain text");
        assert_eq!(plain.description, "just plain text");
        assert!(!plain.parse_error);
        assert_eq!(FavoriteType::parse("file"), Some(8));
        assert_eq!(FavoriteType::name(19), "miniprogram");
        assert_eq!(
            strip_favorite_url("https://a.qq.com/x?x=1", false),
            "https://a.qq.com/x"
        );
        assert_eq!(
            strip_favorite_url("https://example.com/x?a=1&aeskey=zz", false),
            "https://example.com/x?a=1"
        );
    }

    #[test]
    fn strict_fav_xml_never_leaks_secrets_on_bom_garbage_or_truncation() {
        let bom_fav = parse_fav_xml(
            "\u{feff}  <favitem type='1'><desc>正常正文</desc><cdn_datakey>CDN_SECRET_123</cdn_datakey></favitem>",
        );
        assert!(!bom_fav.parse_error, "BOM + 合法 XML 不应误判 parse_error");
        assert_eq!(bom_fav.description, "正常正文");

        // 非冒号乱前缀 + 半截秘密标签：绝不能走纯文本回退把原文塞进 description。
        let evil = parse_fav_xml(
            "NOT_A_PREFIX_GARBAGE <favitem><cdn_datakey>TOP_SECRET_CDN</cdn_datakey>",
        );
        assert!(evil.parse_error);
        assert!(!evil.description.contains("TOP_SECRET_CDN"));
        assert!(!evil.description.contains("<favitem"));
        assert!(evil.title.is_empty());

        let trunc = parse_fav_xml("<favitem><title>abc");
        assert!(trunc.parse_error);
        assert_eq!(trunc.title, "");

        let mismatched = parse_fav_xml("<favitem><title>abc</title></favitemX>");
        assert!(mismatched.parse_error);
        assert_eq!(mismatched.title, "");

        let trailing_garbage =
            parse_fav_xml("<favitem><title>ok</title></favitem><script>SECRET</script>");
        assert!(trailing_garbage.parse_error);
        assert!(trailing_garbage.title.is_empty());

        let plain = parse_fav_xml("  just plain text  ");
        assert!(!plain.parse_error);
        assert_eq!(plain.description, "just plain text");
        assert!(parse_fav_xml("").description.is_empty());
        assert!(!parse_fav_xml("\u{feff}").parse_error);
    }

    #[test]
    fn extracts_real_schema_fields_and_stream_weburl_without_stripping_all_query() {
        let xml = r#"<favitem type="5">
            <source><fromusr>wxid_from</fromusr><realchatname>room@chatroom</realchatname><link>https://example.com/post?__biz=B1&amp;token=tok#f</link></source>
            <weburlitem><pagetitle>网页标题</pagetitle><pagedesc>网页摘要</pagedesc><appmsgshareitem><srcdisplayname>公众号名</srcdisplayname></appmsgshareitem></weburlitem>
            <datalist><dataitem><datatitle>子标题</datatitle><datadesc>子描述</datadesc><datasrcname>数据来源</datasrcname><stream_weburl>https://other.example.com/s?a=1&amp;auth=secret</stream_weburl><sourceheadurl>https://thumb</sourceheadurl></dataitem></datalist>
        </favitem>"#;
        let p = parse_fav_xml(xml);
        assert!(!p.parse_error);
        assert_eq!(p.title, "网页标题");
        assert_eq!(p.source_name, "公众号名");
        assert_eq!(p.from_user, "wxid_from");
        assert_eq!(p.chat, "room@chatroom");
        // link 优先，非 qq.com/qpic/qlogo 域剥敏感参数但保留正常参数。
        assert_eq!(p.url, "https://example.com/post?__biz=B1");
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].title, "子标题");
        assert_eq!(p.items[0].description, "子描述");

        let stream_only = parse_fav_xml(
            "<favitem><dataitem><stream_weburl>https://example.com/watch?v=9&amp;token=bad&amp;key=k#frag</stream_weburl></dataitem></favitem>",
        );
        assert_eq!(stream_only.url, "https://example.com/watch?v=9");
        let qq_stream = parse_fav_xml(
            "<favitem><dataitem><stream_weburl>https://v.qq.com/x?page=1&amp;a=2</stream_weburl></dataitem></favitem>",
        );
        assert_eq!(qq_stream.url, "https://v.qq.com/x");

        // source_name 回退 datasrcname；title 回退 dataitem/datatitle。
        let fallback = parse_fav_xml(
            "<favitem><datalist><dataitem><datatitle>文件.pdf</datatitle><datasrcname>来源X</datasrcname></dataitem></datalist></favitem>",
        );
        assert_eq!(fallback.title, "文件.pdf");
        assert_eq!(fallback.source_name, "来源X");
    }

    fn fav_test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, fromusr TEXT, realchatname TEXT);
             CREATE TABLE fav_tag_db_item(local_id INTEGER, server_id INTEGER, name TEXT);
             CREATE TABLE fav_bind_tag_db_item(tag_local_id INTEGER, tag_server_id INTEGER, fav_local_id INTEGER, fav_server_id INTEGER, op_code INTEGER);
             INSERT INTO fav_tag_db_item VALUES (11, 501, 'LocalTag'), (12, 502, 'ServerTag');
             INSERT INTO fav_bind_tag_db_item VALUES (11, 501, 1, 999, 1), (12, 502, 888, 1001, 1);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn query_favorites_conn_enforces_required_columns_and_tag_bindings() {
        let conn = fav_test_conn();
        conn.execute(
            "INSERT INTO fav_db_item(local_id, server_id, type, update_time, content, fromusr) VALUES (1, 1001, 1, 100, '<favitem><desc>hello</desc></favitem>', 'wxid_x')",
            [],
        )
        .unwrap();
        // local_id=1 命中 local 绑定 LocalTag，server_id=1001 命中 server 绑定 ServerTag，两者合并去重。
        let page = query_favorites_conn(&conn, None, &FavoriteQuery::default()).unwrap();
        assert!(!page.contacts_available);
        assert_eq!(page.total, 1);
        assert_eq!(page.favorites[0].tags, vec!["LocalTag", "ServerTag"]);
        assert_eq!(page.favorites[0].from_user, "wxid_x");
        assert_eq!(page.favorites[0].from_name, "wxid_x");

        // 缺必需列必须 Schema 报错，不能静默填 0。
        let bad = Connection::open_in_memory().unwrap();
        assert!(matches!(
            query_favorites_conn(&bad, None, &FavoriteQuery::default()),
            Err(VaultError::Schema(_))
        ));
        bad.execute_batch("CREATE TABLE fav_db_item(local_id INTEGER, content TEXT);")
            .unwrap();
        match query_favorites_conn(&bad, None, &FavoriteQuery::default()) {
            Err(VaultError::Schema(msg)) => {
                assert!(msg.contains("type"), "错误应列出缺失列 type: {msg}");
                assert!(
                    msg.contains("update_time"),
                    "错误应列出缺失列 update_time: {msg}"
                );
            }
            other => panic!("期望 Schema 错误，实际 {other:?}"),
        }
    }

    #[test]
    fn query_favorites_conn_contact_availability_and_stranger_fallback() {
        let conn = fav_test_conn();
        conn.execute(
            "INSERT INTO fav_db_item(local_id, server_id, type, update_time, content, fromusr, realchatname) VALUES (1, 1001, 1, 100, '<favitem><desc>hi</desc></favitem>', 'wxid_friend', 'wxid_stranger')",
            [],
        )
        .unwrap();
        let contacts = Connection::open_in_memory().unwrap();
        // 缺 contact 表 -> 降级，不报错。
        let page_no_table =
            query_favorites_conn(&conn, Some(&contacts), &FavoriteQuery::default()).unwrap();
        assert!(!page_no_table.contacts_available);

        contacts
            .execute_batch(
                "CREATE TABLE contact(username TEXT, remark TEXT, nick_name TEXT, alias TEXT);
                 CREATE TABLE stranger(username TEXT, remark TEXT, nick_name TEXT, alias TEXT);
                 INSERT INTO contact VALUES('wxid_friend', '好友备注', '好友昵称', 'fa');
                 INSERT INTO stranger VALUES('wxid_stranger', '', '陌生人昵称', '');
                 INSERT INTO stranger VALUES('wxid_friend', '不应覆盖', 'X', '');",
            )
            .unwrap();
        conn.execute_batch("PRAGMA query_only = ON;").unwrap();
        contacts.execute_batch("PRAGMA query_only = ON;").unwrap();
        let page = query_favorites_conn(&conn, Some(&contacts), &FavoriteQuery::default()).unwrap();
        assert!(page.contacts_available);
        assert_eq!(page.favorites[0].from_name, "好友备注");
        assert_eq!(page.favorites[0].chat_name, "陌生人昵称");
    }
}
