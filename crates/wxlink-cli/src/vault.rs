//! `wxlink vault` —— 离线消费 dbbackup 解出的朋友圈、收藏夹、通讯录/好友、群成员与撤回归档。
//! 全部只读原始 SQLite；只有 `decrypt-moment` 和 `recall-sync` 会写调用方明确
//! 指定的输出文件/归档，不连接微信进程。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use wxlink_common::time::parse_time_spec;
use wxlink_vault::{
    decrypt_moment_media_file, group_members, query_contacts, query_favorites, query_moments,
    query_recalls, recall_sync, ContactQuery, FavoriteQuery, FavoriteType, GroupQuery, MomentQuery,
    RecallArchive, RecallQuery, Vault, VaultError,
};

const USAGE: &str = "用法:
  wxlink vault list-dbs --vault <备份仓库|明文目录> [--json]
  wxlink vault moments --vault <路径> [--query <文本>] [--user <wxid|昵称>] [--after 时间] [--before 时间] [--days N] [--limit N] [--offset N] [--json]
  wxlink vault favorites --vault <路径> [--query <文本>] [--type <名称|数字>] [--tag <标签>] [--after 时间] [--before 时间] [--days N] [--limit N] [--offset N] [--json]
  wxlink vault group-members --vault <路径> --group <群wxid|唯一精确群名或备注> [--limit N] [--offset N] [--json]
  wxlink vault contacts --vault <路径> [--kind friend] [--query <子串>] [--limit 50] [--offset 0] [--json]
  wxlink vault decrypt-moment --vault <路径> --tid <tid> [--media-id <id>] --input <本地加密缓存> --output <输出路径> [--json]
  wxlink vault recall-sync --vault <路径> --archive <recall.sqlite> [--json]
  wxlink vault recalls --archive <recall.sqlite> [--query <文本>] [--session <wxid>] [--source tip|diff] [--after 时间] [--before 时间] [--days N] [--limit N] [--offset N] [--json]

说明:
  --vault 可以是 dbbackup 仓库目录、其中的 manifest.json，或已解密的快照目录。
  --after/--before 支持 Unix 秒或 YYYY-MM-DD[ HH:MM:SS]；--days 是最近 N 天。
  contacts 的 --kind 可选 friend/group/official/openim/stranger/cached/other/all（默认 friend 只列真实好友，排除 local_type=3 群成员缓存）；--limit 默认 50，严格范围 1..=500。
  contacts --json 输出带 ok/read_only/total/has_more/contacts 的 JSON；不加 --json 时人类可读逐行打印。
  group-members 的 --group 支持群 wxid 或唯一精确群名/备注；先用 vault contacts --kind group 可查群 wxid。
  decrypt-moment 只解密显式给出的本地文件，不联网补拉，也不覆盖已有输出。";

pub fn cmd_vault(args: &[String]) -> wxlink_vault::Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        println!("{USAGE}");
        return Ok(());
    };
    if matches!(action, "-h" | "--help" | "help")
        || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    match action {
        "list-dbs" => cmd_list_dbs(&args[1..]),
        "moments" => cmd_moments(&args[1..]),
        "favorites" => cmd_favorites(&args[1..]),
        "group-members" => cmd_group_members(&args[1..]),
        "contacts" => cmd_contacts(&args[1..]),
        "decrypt-moment" => cmd_decrypt_moment(&args[1..]),
        "recall-sync" => cmd_recall_sync(&args[1..]),
        "recalls" => cmd_recalls(&args[1..]),
        other => Err(VaultError::InvalidArgument(format!(
            "未知 vault 子命令：{other}\n{USAGE}"
        ))),
    }
}

fn need_value<'a>(args: &'a [String], i: usize, flag: &str) -> wxlink_vault::Result<&'a str> {
    args.get(i + 1)
        .map(String::as_str)
        .ok_or_else(|| VaultError::InvalidArgument(format!("{flag} 需要参数\n{USAGE}")))
}

fn parse_usize(value: &str, flag: &str) -> wxlink_vault::Result<usize> {
    value
        .trim()
        .parse::<usize>()
        .map_err(|_| VaultError::InvalidArgument(format!("{flag} 必须是非负整数，收到 {value:?}")))
}

fn parse_i64(value: &str, flag: &str) -> wxlink_vault::Result<i64> {
    value
        .trim()
        .parse::<i64>()
        .map_err(|_| VaultError::InvalidArgument(format!("{flag} 必须是整数，收到 {value:?}")))
}

fn parse_time(value: &str, flag: &str) -> wxlink_vault::Result<i64> {
    parse_time_spec(value)
        .map_err(|e| VaultError::InvalidArgument(format!("{flag} 时间格式不对：{e}")))
}

fn effective_after(
    after_time: Option<i64>,
    days: Option<i64>,
) -> wxlink_vault::Result<Option<i64>> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let by_days = match days {
        Some(days) if days <= 0 => {
            return Err(VaultError::InvalidArgument(format!(
                "--days 必须大于 0，收到 {days}"
            )));
        }
        Some(days) => Some(now.saturating_sub(days.saturating_mul(86_400))),
        None => None,
    };
    Ok(match (after_time, by_days) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

fn open_vault(path: &str) -> wxlink_vault::Result<Vault> {
    Vault::open(&PathBuf::from(path))
}

fn print_json<T: Serialize>(value: &T) -> wxlink_vault::Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|e| VaultError::Other(format!("输出 JSON 失败：{e}")))?
    );
    Ok(())
}

fn cmd_list_dbs(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    let vault_path =
        vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?;
    let vault = open_vault(&vault_path)?;
    let databases = vault.databases();
    if json {
        return print_json(&serde_json::json!({
            "vault": vault.root().display().to_string(),
            "mode": match vault.mode() {
                wxlink_vault::VaultMode::Backup => "backup",
                wxlink_vault::VaultMode::Snapshot => "snapshot",
            },
            "databases": databases,
        }));
    }
    println!(
        "{}：{} 个已归档数据库",
        vault.root().display(),
        databases.len()
    );
    for db in databases {
        println!(
            "  {}  {} 字节  {}",
            db.name,
            db.size,
            if db.available {
                "可用"
            } else {
                "对象缺失"
            }
        );
    }
    Ok(())
}

fn cmd_moments(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut query = MomentQuery::default();
    let mut days = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--query" => {
                query.query = need_value(args, i, "--query")?.to_string();
                i += 2;
            }
            "--user" => {
                query.user = Some(need_value(args, i, "--user")?.to_string());
                i += 2;
            }
            "--after" => {
                query.after_time = Some(parse_time(need_value(args, i, "--after")?, "--after")?);
                i += 2;
            }
            "--before" => {
                query.before_time = Some(parse_time(need_value(args, i, "--before")?, "--before")?);
                i += 2;
            }
            "--days" => {
                days = Some(parse_i64(need_value(args, i, "--days")?, "--days")?);
                i += 2;
            }
            "--limit" => {
                query.limit = parse_usize(need_value(args, i, "--limit")?, "--limit")?;
                i += 2;
            }
            "--offset" => {
                query.offset = parse_usize(need_value(args, i, "--offset")?, "--offset")?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    query.after_time = effective_after(query.after_time, days)?;
    let vault_path =
        vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?;
    let vault = open_vault(&vault_path)?;
    let page = query_moments(&vault, &query)?;
    if json {
        return print_json(&serde_json::json!({
            "vault": vault.root().display().to_string(),
            "moments": page,
        }));
    }
    println!(
        "朋友圈：{} 条命中，本页 {} 条",
        page.total,
        page.posts.len()
    );
    for post in page.posts {
        println!(
            "[{}] {}（{}）：{}{}",
            post.tid,
            post.nickname,
            post.time_text,
            post.text,
            if post.media.is_empty() {
                String::new()
            } else {
                format!("（{} 个媒体）", post.media.len())
            }
        );
    }
    Ok(())
}

fn cmd_favorites(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut query = FavoriteQuery::default();
    let mut days = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--query" => {
                query.query = need_value(args, i, "--query")?.to_string();
                i += 2;
            }
            "--type" => {
                let raw = need_value(args, i, "--type")?;
                query.fav_type = Some(FavoriteType::parse(raw).ok_or_else(|| {
                    VaultError::InvalidArgument(format!(
                        "未知收藏类型 {raw:?}（可用：text/image/voice/video/link/location/music/file/chat_log/app_msg/chat_record/note/miniprogram 或数字）"
                    ))
                })?);
                i += 2;
            }
            "--tag" => {
                query.tag = Some(need_value(args, i, "--tag")?.to_string());
                i += 2;
            }
            "--after" => {
                query.after_time = Some(parse_time(need_value(args, i, "--after")?, "--after")?);
                i += 2;
            }
            "--before" => {
                query.before_time = Some(parse_time(need_value(args, i, "--before")?, "--before")?);
                i += 2;
            }
            "--days" => {
                days = Some(parse_i64(need_value(args, i, "--days")?, "--days")?);
                i += 2;
            }
            "--limit" => {
                query.limit = parse_usize(need_value(args, i, "--limit")?, "--limit")?;
                i += 2;
            }
            "--offset" => {
                query.offset = parse_usize(need_value(args, i, "--offset")?, "--offset")?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    query.after_time = effective_after(query.after_time, days)?;
    let vault_path =
        vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?;
    let vault = open_vault(&vault_path)?;
    let page = query_favorites(&vault, &query)?;
    if json {
        return print_json(&serde_json::json!({
            "vault": vault.root().display().to_string(),
            "favorites": page,
        }));
    }
    println!(
        "收藏夹：{} 条命中，本页 {} 条",
        page.total,
        page.favorites.len()
    );
    for item in page.favorites {
        println!(
            "[{}] {} {}｜{}",
            item.local_id, item.type_name, item.update_time_text, item.title
        );
    }
    Ok(())
}

fn cmd_group_members(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut query = GroupQuery::default();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--group" => {
                query.group = need_value(args, i, "--group")?.to_string();
                i += 2;
            }
            "--limit" => {
                query.limit = parse_usize(need_value(args, i, "--limit")?, "--limit")?;
                i += 2;
            }
            "--offset" => {
                query.offset = parse_usize(need_value(args, i, "--offset")?, "--offset")?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    let vault_path =
        vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?;
    if query.group.trim().is_empty() {
        return Err(VaultError::InvalidArgument(format!(
            "缺少 --group\n{USAGE}"
        )));
    }
    let vault = open_vault(&vault_path)?;
    let page = group_members(&vault, &query)?;
    if json {
        return print_json(&serde_json::json!({
            "vault": vault.root().display().to_string(),
            "group_members": page,
        }));
    }
    println!(
        "群 {}：{} 人（{} 人未解析），本页 {} 人，群主 {}",
        page.group,
        page.total,
        page.unresolved_count,
        page.members.len(),
        page.owner
    );
    for member in page.members {
        println!(
            "  {}  {}{}",
            member.member_id,
            member.display_name,
            if member.is_owner { "（群主）" } else { "" }
        );
    }
    Ok(())
}

/// 与 MCP `wx_vault_contacts` 同一套白名单规范化；提前拒绝非法值，
/// 避免库层把未识别的分类误当成全表或返回难懂的底层参数错误。
fn parse_contact_kind_flag(raw: &str) -> wxlink_vault::Result<String> {
    let kind = raw.trim().to_ascii_lowercase();
    match kind.as_str() {
        "friend" | "group" | "official" | "openim" | "stranger" | "cached" | "other" | "all" => Ok(kind),
        _ => Err(VaultError::InvalidArgument(format!(
            "--kind 取值非法 {raw:?}；可选：friend（真实好友）/group（群聊）/official（公众号）/openim（企业微信）/stranger（陌生人）/cached（local_type=3 群缓存）/other/all"
        ))),
    }
}

fn cmd_contacts(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut kind = "friend".to_string();
    let mut search = String::new();
    let mut limit = 50usize;
    let mut offset = 0usize;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--kind" => {
                kind = parse_contact_kind_flag(need_value(args, i, "--kind")?)?;
                i += 2;
            }
            "--query" => {
                search = need_value(args, i, "--query")?.to_string();
                i += 2;
            }
            "--limit" => {
                let raw = need_value(args, i, "--limit")?;
                let n = parse_usize(raw, "--limit")?;
                if !(1..=500).contains(&n) {
                    return Err(VaultError::InvalidArgument(format!(
                        "--limit 必须在 1..=500 之间，收到 {raw:?}"
                    )));
                }
                limit = n;
                i += 2;
            }
            "--offset" => {
                offset = parse_usize(need_value(args, i, "--offset")?, "--offset")?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    let vault_path =
        vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?;
    let vault = open_vault(&vault_path)?;
    let query = ContactQuery {
        kind,
        query: search,
        limit,
        offset,
    };
    let page = query_contacts(&vault, &query)?;
    let returned = page.contacts.len();
    if json {
        return print_json(&serde_json::json!({
            "ok": true,
            "read_only": true,
            "vault_path": vault.root().display().to_string(),
            "mode": match vault.mode() {
                wxlink_vault::VaultMode::Backup => "backup",
                wxlink_vault::VaultMode::Snapshot => "snapshot",
            },
            "kind": page.kind,
            "query": query.query,
            "total": page.total,
            "returned": returned,
            "limit": page.limit,
            "offset": page.offset,
            "has_more": page.has_more,
            "contacts": page.contacts,
        }));
    }
    println!(
        "命中 {} 个联系人（kind={}），本页 {} 个",
        page.total, page.kind, returned
    );
    for item in page.contacts {
        let mut extra = Vec::new();
        if !item.alias.trim().is_empty() {
            extra.push(format!("alias={}", item.alias));
        }
        if !item.remark.trim().is_empty() {
            extra.push(format!("备注={}", item.remark));
        }
        if !item.nick_name.trim().is_empty() {
            extra.push(format!("昵称={}", item.nick_name));
        }
        let member_part = if item.is_group {
            match item.member_count {
                Some(count) => format!("（成员 {count} 人）"),
                None => String::new(),
            }
        } else {
            String::new()
        };
        println!(
            "  {}  [{}]  {}{}{}{}",
            item.display_name,
            item.category,
            item.username,
            member_part,
            if extra.is_empty() { "" } else { "｜" },
            extra.join("，")
        );
    }
    if page.has_more {
        let next_offset = page.offset.saturating_add(returned);
        println!("还有更多结果：请加 --offset {next_offset} 继续翻页");
    }
    Ok(())
}

fn cmd_decrypt_moment(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut tid = None;
    let mut media_id = None;
    let mut input = None;
    let mut output = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--tid" => {
                tid = Some(parse_i64(need_value(args, i, "--tid")?, "--tid")?);
                i += 2;
            }
            "--media-id" => {
                media_id = Some(need_value(args, i, "--media-id")?.to_string());
                i += 2;
            }
            "--input" => {
                input = Some(PathBuf::from(need_value(args, i, "--input")?));
                i += 2;
            }
            "--output" => {
                output = Some(PathBuf::from(need_value(args, i, "--output")?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    let vault = open_vault(
        &vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?,
    )?;
    let tid = tid.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --tid\n{USAGE}")))?;
    let input =
        input.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --input\n{USAGE}")))?;
    let output =
        output.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --output\n{USAGE}")))?;
    let report = decrypt_moment_media_file(&vault, tid, media_id.as_deref(), &input, &output)?;
    if json {
        return print_json(&report);
    }
    println!(
        "动态 tid={} 媒体 {}（{}）：{} 字节，格式 {}，{}",
        report.tid,
        report.media_id,
        report.media_kind,
        report.bytes,
        report.format,
        if report.decrypted {
            "已解密"
        } else {
            "原本即明文"
        }
    );
    println!("输出：{}", output.display());
    Ok(())
}

fn cmd_recall_sync(args: &[String]) -> wxlink_vault::Result<()> {
    let mut vault = None;
    let mut archive = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--archive" => {
                archive = Some(PathBuf::from(need_value(args, i, "--archive")?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    let vault = open_vault(
        &vault.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --vault\n{USAGE}")))?,
    )?;
    let archive =
        archive.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --archive\n{USAGE}")))?;
    let archive = RecallArchive::open_for_sync(&archive)?;
    let report = recall_sync(&vault, &archive)?;
    if json {
        return print_json(&report);
    }
    println!(
        "撤回同步完成：扫描 {} 个会话 / {} 条消息，看到 {} 条撤回提示，新增 {} 条归档（提示 {}，差集 {}），耗时 {:.2}s",
        report.scanned_sessions,
        report.scanned_messages,
        report.tips_seen,
        report.recalls_added,
        report.added_by_tip,
        report.added_by_diff,
        report.seconds
    );
    println!("归档：{}", report.archive_path);
    Ok(())
}

fn cmd_recalls(args: &[String]) -> wxlink_vault::Result<()> {
    let mut archive = None;
    let mut query = RecallQuery::default();
    let mut days = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--archive" => {
                archive = Some(PathBuf::from(need_value(args, i, "--archive")?));
                i += 2;
            }
            "--query" => {
                query.query = need_value(args, i, "--query")?.to_string();
                i += 2;
            }
            "--session" => {
                query.session = Some(need_value(args, i, "--session")?.to_string());
                i += 2;
            }
            "--source" => {
                query.source = Some(need_value(args, i, "--source")?.to_string());
                i += 2;
            }
            "--after" => {
                query.after_time = Some(parse_time(need_value(args, i, "--after")?, "--after")?);
                i += 2;
            }
            "--before" => {
                query.before_time = Some(parse_time(need_value(args, i, "--before")?, "--before")?);
                i += 2;
            }
            "--days" => {
                days = Some(parse_i64(need_value(args, i, "--days")?, "--days")?);
                i += 2;
            }
            "--limit" => {
                query.limit = parse_usize(need_value(args, i, "--limit")?, "--limit")?;
                i += 2;
            }
            "--offset" => {
                query.offset = parse_usize(need_value(args, i, "--offset")?, "--offset")?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(unknown(other)),
        }
    }
    query.after_time = effective_after(query.after_time, days)?;
    let archive =
        archive.ok_or_else(|| VaultError::InvalidArgument(format!("缺少 --archive\n{USAGE}")))?;
    let archive = RecallArchive::open_existing(&archive)?;
    let page = query_recalls(&archive, &query)?;
    if json {
        return print_json(&serde_json::json!({
            "archive": archive.path().display().to_string(),
            "recalls": page,
        }));
    }
    println!(
        "撤回归档：{} 条命中，本页 {} 条",
        page.total,
        page.recalls.len()
    );
    for item in page.recalls {
        println!(
            "[{}] {} {}（{}）｜{}",
            item.server_id
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            item.recalled_at_text,
            item.source,
            item.sender,
            item.content
        );
    }
    Ok(())
}

fn unknown(value: &str) -> VaultError {
    VaultError::InvalidArgument(format!("未知参数 {value:?}\n{USAGE}"))
}
