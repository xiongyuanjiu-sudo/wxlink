//! 只读朋友圈时间线（`sns/sns.db` 的 `SnsTimeLine`）。
//!
//! 对外模型不包含 CDN 的 `token`/`key`/`enc_key`；原始 XML 也不外传。只有显式
//! 调用本地媒体解密时，才在内存里按 `tid` 重新取一次媒体 key，不写日志。

use std::fs;
use std::io::Write;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::isaac::{decrypt_moments_media, sniff_media_format};
use crate::xml_util::{child_text, descendants, first_descendant, parse_xml_prefix_strict};
use crate::{cell_to_string, open_read_only, table_exists, Result, Vault, VaultError};
use wxlink_common::time::format_unix_ts;

const MAX_MEDIA_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentMediaView {
    pub id: String,
    pub kind: String,
    /// 去掉签名查询参数后的 URL。
    pub url: String,
    /// 去掉签名查询参数后的缩略图 URL。
    pub thumb_url: String,
    pub md5: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentLocation {
    pub latitude: String,
    pub longitude: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentView {
    pub tid: i64,
    pub id: String,
    pub user_name: String,
    pub nickname: String,
    pub text: String,
    pub create_time: i64,
    pub time_text: String,
    pub media: Vec<MomentMediaView>,
    pub location: Option<MomentLocation>,
    #[serde(default)]
    pub content_type: i64,
    #[serde(default)]
    pub share_title: String,
    #[serde(default)]
    pub share_desc: String,
    #[serde(default)]
    pub share_url: String,
    #[serde(default)]
    pub is_top: bool,
    #[serde(default)]
    pub private: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MomentQuery {
    pub query: String,
    pub user: Option<String>,
    pub after_time: Option<i64>,
    pub before_time: Option<i64>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentsPage {
    pub posts: Vec<MomentView>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    /// XML 损坏或缺 `TimelineObject` 的行数；不会把半条记录伪装成正常内容。
    pub skipped_malformed: usize,
}

struct RawMedia {
    view: MomentMediaView,
    key: Option<String>,
}

struct RawPost {
    view: MomentView,
    media: Vec<RawMedia>,
    enc_key: Option<String>,
}

fn load_raw(vault: &Vault) -> Result<(Vec<RawPost>, usize)> {
    let path = vault.resolve(&["sns/sns.db", "sns.db"])?;
    let conn = open_read_only(path, "朋友圈库 sns.db")?;
    load_raw_conn(&conn)
}

fn load_raw_conn(conn: &Connection) -> Result<(Vec<RawPost>, usize)> {
    if !table_exists(conn, "SnsTimeLine")? {
        return Err(VaultError::Schema(
            "sns.db 缺少 SnsTimeLine 表，无法识别为可读的朋友圈库".into(),
        ));
    }
    let mut stmt = conn
        .prepare("SELECT tid, user_name, content FROM SnsTimeLine")
        .map_err(|e| error_for("读取朋友圈表结构", e))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| error_for("扫描朋友圈时间线", e))?;
    let mut posts = Vec::new();
    let mut skipped = 0usize;
    while let Some(row) = rows.next().map_err(|e| error_for("读取朋友圈行", e))? {
        let tid_text = cell_to_string(row.get_ref(0).map_err(|e| error_for("读取 tid", e))?);
        let Ok(tid) = tid_text.trim().parse::<i64>() else {
            skipped += 1;
            continue;
        };
        let user = cell_to_string(row.get_ref(1).map_err(|e| error_for("读取 userName", e))?);
        let content = cell_to_string(row.get_ref(2).map_err(|e| error_for("读取 content", e))?);
        match parse_post(tid, &user, &content) {
            Some(post) => posts.push(post),
            None => skipped += 1,
        }
    }
    posts.sort_by(|a, b| {
        b.view
            .create_time
            .cmp(&a.view.create_time)
            .then_with(|| b.view.tid.cmp(&a.view.tid))
    });
    Ok((posts, skipped))
}

/// 按 tid 只查单行并解析 XML；查不到行或查询异常返回 None，由调用方回退 load_raw 保证边界一致。
fn load_post_by_tid(vault: &Vault, tid: i64) -> Option<RawPost> {
    let path = vault.resolve(&["sns/sns.db", "sns.db"]).ok()?;
    let conn = open_read_only(path, "朋友圈库 sns.db").ok()?;
    if !table_exists(&conn, "SnsTimeLine").ok()? {
        return None;
    }
    let mut stmt = conn
        .prepare("SELECT tid, user_name, content FROM SnsTimeLine WHERE tid = ?1")
        .ok()?;
    let mut rows = stmt.query([tid]).ok()?;
    while let Ok(Some(row)) = rows.next() {
        let tid_text = cell_to_string(row.get_ref(0).ok()?);
        let Ok(row_tid) = tid_text.trim().parse::<i64>() else {
            continue;
        };
        if row_tid != tid {
            continue;
        }
        let user = cell_to_string(row.get_ref(1).ok()?);
        let content = cell_to_string(row.get_ref(2).ok()?);
        if let Some(post) = parse_post(row_tid, &user, &content) {
            return Some(post);
        }
    }
    None
}

fn parse_post(tid: i64, row_user: &str, content: &str) -> Option<RawPost> {
    let root = parse_xml_prefix_strict(content)?;
    let obj = first_descendant(&root, "TimelineObject")?;
    let create_time = child_text(obj, "createTime").parse::<i64>().ok()?;
    let local = first_descendant(&root, "LocalExtraInfo");
    let nickname = local.map(|n| child_text(n, "nickname")).unwrap_or_default();
    let user_name = {
        let value = child_text(obj, "username");
        if value.is_empty() {
            row_user.trim().to_string()
        } else {
            value
        }
    };
    let mut media_nodes = Vec::new();
    let mut media_lists = Vec::new();
    descendants(obj, "mediaList", &mut media_lists);
    for list in media_lists {
        media_nodes.extend(list.children.iter().filter(|c| c.name == "media"));
    }
    let mut raw_media = Vec::new();
    for item in media_nodes {
        let url_el = item.child("url");
        let raw_url = child_text(item, "url");
        let raw_thumb = ["thumb", "thumbUrl", "coverUrl", "fullCoverUrl"]
            .into_iter()
            .map(|tag| child_text(item, tag))
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        if raw_url.is_empty() && raw_thumb.is_empty() {
            continue;
        }
        let media_type = child_text(item, "type");
        // finder 部分媒体不带 <type> 而带 <mediaType>，且 mediaType=4 是视频；
        // 只有显式 <type> 缺失时才看 mediaType，避免覆盖标准 type=4/5 的原字符串语义。
        let kind = if !media_type.is_empty() {
            match media_type.as_str() {
                "1" | "2" => "image".to_string(),
                "6" => "video".to_string(),
                other => other.to_string(),
            }
        } else {
            match child_text(item, "mediaType").as_str() {
                "2" => "image".to_string(),
                "4" => "video".to_string(),
                _ => "unknown".to_string(),
            }
        };
        let key = url_el
            .map(|el| el.attr("key"))
            .filter(|key| !key.is_empty() && key != "0")
            .or_else(|| {
                item.child("enc")
                    .map(|enc| enc.attr("key"))
                    .filter(|key| !key.is_empty() && key != "0")
            });
        let md5 = url_el.map(|el| el.attr("md5")).unwrap_or_default();
        raw_media.push(RawMedia {
            view: MomentMediaView {
                id: child_text(item, "id"),
                kind,
                url: sanitize_url(&raw_url),
                thumb_url: sanitize_url(&raw_thumb),
                md5,
                title: child_text(item, "title"),
            },
            key,
        });
    }
    let location = obj.child("location").and_then(|loc| {
        let latitude = loc.attr("latitude");
        let longitude = loc.attr("longitude");
        let nonzero = |value: &str| !value.trim().is_empty() && value.trim() != "0";
        let poi_name = loc.attr("poiName");
        let name = if poi_name.trim().is_empty() {
            loc.attr("poiAddressName")
        } else {
            poi_name
        };
        let poi_address = loc.attr("poiAddress");
        let address = if poi_address.trim().is_empty() {
            loc.attr("poiAddressName")
        } else {
            poi_address
        };
        // 部分位置分享只有 POI 名称/地址、经纬为 0，纯地名位置同样对用户有意义。
        (nonzero(&latitude)
            || nonzero(&longitude)
            || !name.trim().is_empty()
            || !address.trim().is_empty())
        .then_some(MomentLocation {
            latitude,
            longitude,
            name,
            address,
        })
    });
    let content_obj = obj.child("ContentObject");
    let content_type = content_obj
        .map(|co| child_text(co, "type"))
        .unwrap_or_default()
        .parse::<i64>()
        .unwrap_or(0);
    let share_url_raw = content_obj
        .map(|co| child_text(co, "contentUrl"))
        .unwrap_or_default();
    let flag_enabled = |tag: &str| {
        let v = child_text(obj, tag);
        !v.is_empty() && v != "0"
    };
    let enc_key = first_descendant(obj, "enc")
        .map(|node| node.attr("key"))
        .filter(|key| !key.is_empty() && key != "0");
    let id = {
        let value = child_text(obj, "id");
        if value.is_empty() {
            tid.to_string()
        } else {
            value
        }
    };
    Some(RawPost {
        view: MomentView {
            tid,
            id,
            user_name,
            nickname,
            text: child_text(obj, "contentDesc"),
            create_time,
            time_text: format_unix_ts(create_time),
            media: raw_media.iter().map(|m| m.view.clone()).collect(),
            location,
            content_type,
            share_title: content_obj
                .map(|co| child_text(co, "title"))
                .unwrap_or_default(),
            share_desc: content_obj
                .map(|co| child_text(co, "description"))
                .unwrap_or_default(),
            share_url: sanitize_share_url(&share_url_raw),
            is_top: flag_enabled("isTop"),
            private: flag_enabled("private"),
        },
        media: raw_media,
        enc_key,
    })
}

pub fn query_moments(vault: &Vault, query: &MomentQuery) -> Result<MomentsPage> {
    let path = vault.resolve(&["sns/sns.db", "sns.db"])?;
    let conn = open_read_only(path, "朋友圈库 sns.db")?;
    query_moments_conn(&conn, query)
}

/// 在已打开的 `sns.db` 只读连接上查询朋友圈（`query_only` 由调用方保证，离线 `open_read_only` 已设置）。
pub fn query_moments_conn(conn: &Connection, query: &MomentQuery) -> Result<MomentsPage> {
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
        query.limit.min(200)
    };
    let offset = query.offset;
    let needle = query.query.trim().to_lowercase();
    let user = query
        .user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (raw, skipped) = load_raw_conn(conn)?;
    let filtered: Vec<RawPost> = raw
        .into_iter()
        .filter(|post| {
            let v = &post.view;
            if let Some(wanted) = user {
                if v.user_name != wanted && v.nickname != wanted {
                    return false;
                }
            }
            if query.after_time.is_some_and(|after| v.create_time < after)
                || query
                    .before_time
                    .is_some_and(|before| v.create_time > before)
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            let hay = format!(
                "{}\n{}\n{}\n{}\n{}\n{}",
                v.text, v.share_title, v.share_desc, v.share_url, v.nickname, v.user_name
            )
            .to_lowercase();
            hay.contains(&needle)
        })
        .collect();
    let total = filtered.len();
    let posts: Vec<MomentView> = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|post| post.view)
        .collect();
    Ok(MomentsPage {
        has_more: offset.saturating_add(posts.len()) < total,
        posts,
        total,
        limit,
        offset,
        skipped_malformed: skipped,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentDecryptReport {
    pub tid: i64,
    pub media_id: String,
    pub media_kind: String,
    pub bytes: usize,
    pub format: String,
    pub decrypted: bool,
}

/// 只解密调用方明确给出的本地缓存文件，不自动联网补拉，也不覆盖已有输出。
pub fn decrypt_moment_media_file(
    vault: &Vault,
    tid: i64,
    media_id: Option<&str>,
    input: &Path,
    output: &Path,
) -> Result<MomentDecryptReport> {
    // 单 tid 解密只需一条 XML：优先按 tid 精确查单行，避免全表朋友圈 XML 解析；
    // 查不到或异常时回退原 load_raw，缺 tid 的 NotFound 错误类型与文案保持不变。
    let post = match load_post_by_tid(vault, tid) {
        Some(post) if post.view.tid == tid => post,
        _ => {
            let (raw, _) = load_raw(vault)?;
            raw.into_iter()
                .find(|post| post.view.tid == tid)
                .ok_or_else(|| VaultError::NotFound(format!("朋友圈动态 tid={tid} 不存在")))?
        }
    };
    let media = match media_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => post
            .media
            .iter()
            .find(|m| m.view.id == id)
            .ok_or_else(|| VaultError::NotFound(format!("动态 tid={tid} 没有媒体 id={id}")))?,
        None => post
            .media
            .iter()
            .find(|m| m.view.kind == "image" || m.view.kind == "video")
            .ok_or_else(|| {
                VaultError::NotFound(format!("动态 tid={tid} 没有可解密的图片或视频"))
            })?,
    };
    let media_id = if media.view.id.is_empty() {
        "0".to_string()
    } else {
        media.view.id.clone()
    };
    let meta = fs::symlink_metadata(input).map_err(|e| {
        VaultError::Unavailable(format!("读取本地媒体缓存 {} 失败：{e}", input.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(VaultError::InvalidArgument(format!(
            "输入媒体必须是普通文件且不能是符号链接：{}",
            input.display()
        )));
    }
    if meta.len() == 0 {
        return Err(VaultError::InvalidArgument("输入媒体文件为空".into()));
    }
    if meta.len() > MAX_MEDIA_BYTES {
        return Err(VaultError::InvalidArgument(format!(
            "输入媒体 {} 字节超过上限 {MAX_MEDIA_BYTES}",
            meta.len()
        )));
    }
    if output.exists() {
        return Err(VaultError::InvalidArgument(format!(
            "输出文件已存在，拒绝覆盖：{}",
            output.display()
        )));
    }
    let data = fs::read(input)?;
    let video = media.view.kind == "video";
    let (bytes, format, decrypted) = if let Some(format) = sniff_media_format(&data) {
        (data, format.to_string(), false)
    } else {
        let seed_text = media
            .key
            .as_deref()
            .or(post.enc_key.as_deref())
            .ok_or_else(|| {
                VaultError::InvalidArgument(format!(
                    "动态 tid={tid} 的媒体没有可用的解密 key，无法解密本地缓存"
                ))
            })?;
        let seed = seed_text.trim().parse::<u64>().map_err(|_| {
            VaultError::InvalidArgument(format!(
                "动态 tid={tid} 的媒体 key 不是有效的 64 位无符号整数"
            ))
        })?;
        let mut plain = data;
        decrypt_moments_media(&mut plain, seed, video);
        let format = sniff_media_format(&plain).ok_or_else(|| {
            VaultError::Invalid("解密后的字节不是已知的图片或视频格式，已停止且未写出文件".into())
        })?;
        (plain, format.to_string(), true)
    };
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|e| VaultError::Other(format!("创建输出文件 {} 失败：{e}", output.display())))?;
    if let Err(e) = file.write_all(&bytes) {
        let _ = fs::remove_file(output);
        return Err(VaultError::Io(e));
    }
    Ok(MomentDecryptReport {
        tid,
        media_id,
        media_kind: media.view.kind.clone(),
        bytes: bytes.len(),
        format,
        decrypted,
    })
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

fn sanitize_url(raw: &str) -> String {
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
    let cdn = host == "qq.com"
        || host.ends_with(".qq.com")
        || host == "qpic.cn"
        || host.ends_with(".qpic.cn")
        || host == "qlogo.cn"
        || host.ends_with(".qlogo.cn");
    if cdn {
        return before_q.to_string();
    }
    strip_sensitive_params(before_q, query)
}

/// 分享文章链接（如 `mp.weixin.qq.com`）必须保留 `__biz/mid/idx/sn`，
/// 不能走 CDN 域名整串剥 query 的规则，否则文章链接直接失效。
fn sanitize_share_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let no_fragment = raw.split('#').next().unwrap_or(raw);
    let Some((before_q, query)) = no_fragment.split_once('?') else {
        return no_fragment.to_string();
    };
    strip_sensitive_params(before_q, query)
}

fn strip_sensitive_params(before_q: &str, query: &str) -> String {
    let safe: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair
                .split_once('=')
                .map(|(key, _)| key)
                .unwrap_or(pair)
                .to_ascii_lowercase();
            !is_sensitive_query_key(&key)
        })
        .collect();
    if safe.is_empty() {
        before_q.to_string()
    } else {
        format!("{before_q}?{}", safe.join("&"))
    }
}

fn is_sensitive_query_key(key: &str) -> bool {
    ["key", "token", "secret", "ticket", "auth", "sig", "chksm"]
        .iter()
        .any(|part| key.contains(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> &'static str {
        "<SnsDataItem><TimelineObject>\
         <id>42</id><username>wxid_alice</username><createTime>1700000000</createTime>\
         <contentDesc>hello moments</contentDesc>\
         <location latitude=\"31.2\" longitude=\"121.4\"/>\
         <ContentObject><type>7</type><mediaList><media>\
         <id>m1</id><type>2</type>\
         <thumb type=\"1\" token=\"THUMB_SECRET\">http://example/thumb?token=TT&sig=xx#frag</thumb>\
         <url type=\"1\" md5=\"84b3348d5b91c55145be1733fec7a00c\" key=\"9000000000000000001\" token=\"UT\">http://example/full?token=UT&id=42</url>\
         </media></mediaList></ContentObject>\
         <enc key=\"SECRET_ENC_KEY\"/>\
         </TimelineObject><LocalExtraInfo><tid>42</tid><nickname>Alice</nickname></LocalExtraInfo></SnsDataItem>"
    }

    #[test]
    fn parses_post_and_hides_decryption_material() {
        let post = parse_post(42, "wxid_row", row()).unwrap();
        assert_eq!(post.view.text, "hello moments");
        assert_eq!(post.view.nickname, "Alice");
        assert_eq!(post.view.user_name, "wxid_alice");
        assert_eq!(post.view.location.as_ref().unwrap().latitude, "31.2");
        assert_eq!(post.view.media[0].kind, "image");
        assert_eq!(post.view.media[0].url, "http://example/full?id=42");
        assert!(!format!("{:?}", post.view).contains("SECRET"));
        assert!(!post.view.media[0].url.contains("token"));
        assert_eq!(post.enc_key.as_deref(), Some("SECRET_ENC_KEY"));
        assert_eq!(post.media[0].key.as_deref(), Some("9000000000000000001"));
    }

    #[test]
    fn rejects_missing_timeline_or_non_numeric_time() {
        assert!(parse_post(1, "", "<SnsDataItem/>").is_none());
        assert!(parse_post(
            1,
            "",
            "<SnsDataItem><TimelineObject><createTime>oops</createTime></TimelineObject></SnsDataItem>"
        )
        .is_none());
    }

    #[test]
    fn strips_signed_cdn_queries_and_fragments() {
        assert_eq!(
            sanitize_url("https://wx.qpic.cn/a?token=x&sig=y#f"),
            "https://wx.qpic.cn/a"
        );
        assert_eq!(
            sanitize_url("https://example.com/a?x=1&token=secret&key=k#f"),
            "https://example.com/a?x=1"
        );
        assert_eq!(sanitize_url(""), "");
    }

    #[test]
    fn strict_prefix_rejects_truncated_mismatch_and_trailing_garbage() {
        use crate::xml_util::parse_xml_prefix_strict;

        assert!(parse_xml_prefix_strict("<SnsDataItem><TimelineObject></SnsDataItem>").is_none());
        assert!(parse_xml_prefix_strict("<SnsDataItem><TimelineObject>").is_none());
        assert!(parse_xml_prefix_strict("<SnsDataItem/>garbage").is_none());
        assert!(parse_xml_prefix_strict("<SnsDataItem/><b/>").is_none());
        assert!(parse_xml_prefix_strict("garbage without colon <SnsDataItem/>").is_none());
        assert!(parse_xml_prefix_strict("plain text").is_none());

        let bom_prefix = format!("\u{feff}  wxid_abc:  {}", row());
        assert!(parse_xml_prefix_strict(&bom_prefix).is_some());
        // 容错 parse 会把错配/截断当成功，strict 前缀入口必须拒绝。
        assert!(wxlink_message::xml::parse("<SnsDataItem><TimelineObject></SnsDataItem>").is_ok());
        assert!(wxlink_message::xml::parse("<SnsDataItem><TimelineObject>").is_ok());
    }

    #[test]
    fn parse_post_strict_counts_truncated_rows_as_skipped() {
        assert!(parse_post(
            1,
            "",
            "<SnsDataItem><TimelineObject><createTime>1</createTime></TimelineObject>"
        )
        .is_none());
        let mismatched = "<SnsDataItem><TimelineObject><id>1</id><createTime>1700000000</createTime></TimelineObject></SnsDataItemX>";
        assert!(parse_post(1, "", mismatched).is_none());
        let trailing = format!("{}{}", row(), "<extra/>");
        assert!(parse_post(1, "", &trailing).is_none());

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY, user_name TEXT, content TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO SnsTimeLine VALUES (1, 'wxid_a', '<SnsDataItem><TimelineObject><createTime>1700000000</createTime><contentDesc>partial'), (2, 'wxid_a', ?1)",
            rusqlite::params![row()],
        )
        .unwrap();
        conn.execute_batch("PRAGMA query_only = ON;").unwrap();
        let page = query_moments_conn(&conn, &MomentQuery::default()).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.skipped_malformed, 1);
    }

    #[test]
    fn parses_share_fields_finder_media_location_and_top_flags() {
        let xml = r#"<SnsDataItem><TimelineObject>
            <id>9001</id><username>wxid_finder</username><createTime>1760000000</createTime>
            <contentDesc>分享正文</contentDesc>
            <isTop>1</isTop><private>0</private>
            <location latitude="0" longitude="0" poiName="咖啡馆" poiAddress="建国路 1 号" poiAddressName="备用地址"/>
            <ContentObject>
                <type>3</type>
                <title>文章标题</title>
                <description>文章摘要</description>
                <contentUrl>https://mp.weixin.qq.com/s?__biz=MzA&amp;mid=123&amp;idx=1&amp;sn=abc&amp;chksm=dead&amp;token=tok#rd</contentUrl>
                <mediaList>
                    <media><id>f1</id><mediaType>2</mediaType><url key="12345" md5="m123">https://finder.video.qq.com/img?token=enc</url><thumbUrl>https://thumb.qpic.cn/t?key=k</thumbUrl><title>图注</title></media>
                    <media><id>f2</id><mediaType>4</mediaType><coverUrl>https://finder.video.qq.com/cover?token=c</coverUrl><url>https://finder.video.qq.com/v</url><enc key="777"/></media>
                    <media><id>m4</id><type>4</type><url>https://example.com/raw4</url></media>
                    <media><id>m5</id><type>5</type><url>https://example.com/raw5</url></media>
                </mediaList>
            </ContentObject>
        </TimelineObject><LocalExtraInfo><nickname>小 finder</nickname></LocalExtraInfo></SnsDataItem>"#;
        let post = parse_post(9001, "wxid_row", xml).expect("应解析成功");
        let v = &post.view;
        assert_eq!(v.content_type, 3);
        assert_eq!(v.share_title, "文章标题");
        assert_eq!(v.share_desc, "文章摘要");
        assert_eq!(
            v.share_url,
            "https://mp.weixin.qq.com/s?__biz=MzA&mid=123&idx=1&sn=abc"
        );
        assert!(v.is_top);
        assert!(!v.private);
        let loc = v.location.as_ref().expect("纯地名位置也要保留");
        assert_eq!(loc.name, "咖啡馆");
        assert_eq!(loc.address, "建国路 1 号");

        assert_eq!(v.media.len(), 4);
        let m0 = &v.media[0];
        assert_eq!(m0.kind, "image");
        assert_eq!(m0.title, "图注");
        assert_eq!(m0.thumb_url, "https://thumb.qpic.cn/t");
        assert_eq!(m0.md5, "m123");
        assert_eq!(post.media[0].key.as_deref(), Some("12345"));

        let m1 = &v.media[1];
        assert_eq!(m1.kind, "video");
        assert_eq!(m1.url, "https://finder.video.qq.com/v");
        assert_eq!(m1.thumb_url, "https://finder.video.qq.com/cover");
        assert_eq!(post.media[1].key.as_deref(), Some("777"));

        assert_eq!(v.media[2].kind, "4");
        assert_eq!(v.media[3].kind, "5");

        // url 只取 <url>，绝不用封面 URL 冒充。
        let only_cover = r#"<SnsDataItem><TimelineObject><createTime>10</createTime><ContentObject><mediaList><media><id>c1</id><coverUrl>https://cov.example/a</coverUrl></media></mediaList></ContentObject></TimelineObject></SnsDataItem>"#;
        let p2 = parse_post(1, "", only_cover).unwrap();
        assert_eq!(p2.view.media[0].url, "");
        assert_eq!(p2.view.media[0].thumb_url, "https://cov.example/a");
    }

    #[test]
    fn query_moments_conn_filters_share_fields_orders_and_paginates() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT);",
        )
        .unwrap();
        for (tid, user, ts, text, title) in [
            (-10i64, "wxid_a", 100i64, "正文Alpha", "标题X"),
            (-11, "wxid_a", 200, "正文Beta", "UniqueShareTitle"),
            (-12, "wxid_b", 200, "正文Gamma", "标题Z"),
            (-13, "wxid_a", 50, "普通", "普通标题"),
        ] {
            let xml = format!(
                "<SnsDataItem><TimelineObject><id>{tid}</id><username>{user}</username><createTime>{ts}</createTime><contentDesc>{text}</contentDesc><ContentObject><type>3</type><title>{title}</title><description>desc{tid}</description><contentUrl>https://example.com/a?__biz=1&amp;token=sec</contentUrl></ContentObject></TimelineObject><LocalExtraInfo><nickname>Nick{user}</nickname></LocalExtraInfo></SnsDataItem>"
            );
            conn.execute(
                "INSERT INTO SnsTimeLine(tid, user_name, content) VALUES (?1, ?2, ?3)",
                rusqlite::params![tid, user, xml],
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA query_only = ON;").unwrap();

        let default_page = query_moments_conn(&conn, &MomentQuery::default()).unwrap();
        assert_eq!(default_page.limit, 20);
        assert_eq!(default_page.total, 4);
        // create_time 相同（200）按 tid 降序：-11 > -12。
        let tids: Vec<i64> = default_page.posts.iter().map(|p| p.tid).collect();
        assert_eq!(tids, vec![-11, -12, -10, -13]);

        let by_title = query_moments_conn(
            &conn,
            &MomentQuery {
                query: "uniqueshare".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_title.total, 1);
        assert_eq!(by_title.posts[0].tid, -11);

        let by_desc = query_moments_conn(
            &conn,
            &MomentQuery {
                query: "DESC-12".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_desc.total, 1);

        let by_url = query_moments_conn(
            &conn,
            &MomentQuery {
                query: "__biz=1".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_url.total, 4);

        let paged = query_moments_conn(
            &conn,
            &MomentQuery {
                limit: 2,
                offset: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(paged.total, 4);
        assert_eq!(paged.posts.len(), 2);
        assert!(paged.has_more);
        assert_eq!(paged.posts[0].tid, -12);

        assert!(matches!(
            query_moments_conn(
                &conn,
                &MomentQuery {
                    after_time: Some(300),
                    before_time: Some(100),
                    ..Default::default()
                }
            ),
            Err(VaultError::InvalidArgument(_))
        ));

        let bad = rusqlite::Connection::open_in_memory().unwrap();
        assert!(matches!(
            query_moments_conn(&bad, &MomentQuery::default()),
            Err(VaultError::Schema(_))
        ));
        bad.execute_batch("CREATE TABLE SnsTimeLine(tid INTEGER);")
            .unwrap();
        assert!(matches!(
            query_moments_conn(&bad, &MomentQuery::default()),
            Err(VaultError::Schema(_))
        ));
    }
}
