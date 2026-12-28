//! `wxlink archive` —— 离线个人归档：列出/检索导出会话，加密打包/解包。
//!
//! # 为什么完全在本地做
//!
//! 这些操作只读写用户指定的归档文件，不碰微信进程、不需要 engine 常驻。
//! 把归档能力留在本地 CLI 而不是转发给 engine，既避免「翻旧记录」也要
//! 求微信在线，也符合「一个进程注入，其余都是客户端」的边界。

use std::path::PathBuf;

use wxlink_archive::backup::{pack_encrypted_dir, unpack_encrypted_archive};
use wxlink_archive::ArchiveError as WxError;
use wxlink_archive::{
    archives_timeline, check_archives, list_archives, search_archives, ArchiveListReport,
    ArchiveSearchQuery, ArchiveSearchReport,
};
use wxlink_common::time::{format_unix_ts, parse_time_spec};

pub fn cmd_archive(args: &[String]) -> Result<(), WxError> {
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) || (args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help"))
    {
        print_help();
        return Ok(());
    }
    let Some(action) = args.first().map(String::as_str) else {
        print_help();
        return Ok(());
    };
    match action {
        "list" | "check" => cmd_overview(action, &args[1..]),
        "search" | "timeline" => cmd_search(action, &args[1..]),
        "pack" => cmd_pack(&args[1..]),
        "unpack" => cmd_unpack(&args[1..]),
        other => Err(WxError::Other(format!(
            "未知 archive 子命令: {other}（可用: list / check / search / timeline / pack / unpack）"
        ))),
    }
}

fn source_path(value: Option<&String>) -> Result<PathBuf, WxError> {
    let path = value
        .filter(|p| !p.is_empty() && !p.starts_with('-'))
        .ok_or_else(|| WxError::Other("--source 需要归档文件或目录".into()))?;
    resolve_path(path)
}

fn cmd_overview(action: &str, args: &[String]) -> Result<(), WxError> {
    let mut json_out = false;
    let mut root: Option<String> = None;
    let mut paths = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--source" => paths.push(source_path(args.next())?),
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(WxError::Other(format!("未知参数: {other}")));
            }
            other => {
                if root.is_some() {
                    return Err(WxError::Other(format!("多余的位置参数: {other}")));
                }
                root = Some(other.to_string());
            }
        }
    }
    let root = root.ok_or_else(|| {
        WxError::Other(format!(
            "用法: wxlink archive {action} <归档文件或目录> [--json]"
        ))
    })?;
    paths.insert(0, resolve_path(&root)?);
    if action == "check" {
        let report = check_archives(&paths)?;
        if json_out {
            print_json(&serde_json::to_value(&report).map_err(|e| WxError::Other(e.to_string()))?);
            return Ok(());
        }
        println!(
            "检查完成：{} 份有效归档，{} 份跳过",
            report.sources.len(),
            report.warnings.len()
        );
        for s in report.sources {
            println!(
                "{}：{} 条消息，{} 天；本地附件存在 {}/{}，比对大小 {}，异常 {}",
                s.file,
                s.messages,
                s.days.len(),
                s.present,
                s.local,
                s.size_checked,
                s.problems
            );
            println!(
                "  消息类型：{:?}，附件状态：{:?}",
                s.kinds, s.media_statuses
            );
            for issue in s.examples {
                println!("  ! {issue}");
            }
        }
        for warning in report.warnings {
            eprintln!("  ! {warning}");
        }
        return Ok(());
    }
    let rep = list_archives(&paths)?;
    if json_out {
        print_json(&serde_json::to_value(&rep).map_err(|e| WxError::Other(e.to_string()))?);
        return Ok(());
    }
    print_list(&rep);
    Ok(())
}

fn cmd_search(action: &str, args: &[String]) -> Result<(), WxError> {
    let timeline = action == "timeline";
    let mut json_out = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut paths = Vec::new();
    let mut target: Option<String> = None;
    let mut sender: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut after_raw: Option<String> = None;
    let mut before_raw: Option<String> = None;
    let mut day = None;
    let mut limit: usize = ArchiveSearchQuery::DEFAULT_LIMIT;
    let mut details = false;
    let mut dedup = false;
    let mut media_status = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |idx: usize, flag: &str| -> Result<String, WxError> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| WxError::Other(format!("{flag} 需要参数")))
        };
        match a {
            "--source" => {
                paths.push(source_path(args.get(i + 1))?);
                i += 2;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--dedup" => {
                dedup = true;
                i += 1;
            }
            "--media-status" => {
                media_status = Some(next(i, a)?);
                i += 2;
            }
            "--details" if !timeline => {
                details = true;
                i += 1;
            }
            "--target" => {
                target = Some(next(i, a)?);
                i += 2;
            }
            "--sender" => {
                sender = Some(next(i, a)?);
                i += 2;
            }
            "--kind" => {
                kind = Some(next(i, a)?);
                i += 2;
            }
            "--day" => {
                day = Some(next(i, a)?);
                i += 2;
            }
            "--after" => {
                after_raw = Some(next(i, a)?);
                i += 2;
            }
            "--before" => {
                before_raw = Some(next(i, a)?);
                i += 2;
            }
            "--limit" => {
                let raw = next(i, a)?;
                limit = raw
                    .parse::<usize>()
                    .map_err(|_| WxError::Other(format!("--limit 需要正整数: {raw}")))?;
                if limit == 0 {
                    return Err(WxError::Other("--limit 需要正整数".into()));
                }
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(WxError::Other(format!("未知参数: {other}")));
            }
            other => {
                positionals.push(other.to_string());
                i += 1;
            }
        }
    }
    if timeline && positionals.len() != 1 {
        return Err(WxError::Other(
            "用法: wxlink archive timeline <归档文件或目录> [选项]".into(),
        ));
    }
    if !timeline && positionals.len() != 2 {
        return Err(WxError::Other(
            "用法: wxlink archive search <归档文件或目录> <关键词> [选项]".into(),
        ));
    }
    paths.insert(0, resolve_path(&positionals[0])?);
    let (after_time, before_time) = if let Some(day) = day {
        if after_raw.is_some() || before_raw.is_some() {
            return Err(WxError::Other(
                "--day 不能与 --after 或 --before 同时使用".into(),
            ));
        }
        // 与现有时间过滤共用本地时区；通过回读排除会自动进位的日期。
        let invalid = || WxError::Other("--day 需要有效日期，格式为 YYYY-MM-DD".into());
        if day.len() != 10 || !day.is_ascii() {
            return Err(invalid());
        }
        let start = parse_time_spec(&day).map_err(|_| invalid())?;
        if format_unix_ts(start) != format!("{day} 00:00:00") {
            return Err(invalid());
        }
        (Some(start), Some(start + 86_399))
    } else {
        (
            after_raw
                .as_deref()
                .map(parse_time_spec)
                .transpose()
                .map_err(WxError::Other)?,
            before_raw
                .as_deref()
                .map(parse_time_spec)
                .transpose()
                .map_err(WxError::Other)?,
        )
    };
    let query = ArchiveSearchQuery {
        text: positionals.get(1).cloned().unwrap_or_default(),
        details,
        dedup,
        media_status,
        target,
        sender,
        kind,
        after_time,
        before_time,
        limit,
    };
    let rep = if timeline {
        archives_timeline(&paths, &query)?
    } else {
        search_archives(&paths, &query)?
    };
    if json_out {
        print_json(&serde_json::to_value(&rep).map_err(|e| WxError::Other(e.to_string()))?);
        return Ok(());
    }
    print_search(&rep);
    Ok(())
}

fn cmd_pack(args: &[String]) -> Result<(), WxError> {
    let mut input: Option<String> = None;
    let mut out: Option<String> = None;
    let mut password: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--out" | "-o" => {
                out = Some(take_value(args, i, a)?);
                i += 2;
            }
            "--password" | "-p" => {
                password = Some(take_value(args, i, a)?);
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(WxError::Other(format!("未知参数: {other}")));
            }
            other => {
                if input.is_some() {
                    return Err(WxError::Other(format!("多余的位置参数: {other}")));
                }
                input = Some(other.to_string());
                i += 1;
            }
        }
    }
    let input = input.ok_or_else(|| {
        WxError::Other("用法: wxlink archive pack <文件或目录> --out <文件.wxarc>".into())
    })?;
    let out = out.ok_or_else(|| WxError::Other("pack 需要 --out <输出文件>".into()))?;
    let password = resolve_password(password)?;
    let input_path = resolve_path(&input)?;
    let out_path = resolve_path(&out)?;
    let rep = pack_encrypted_dir(&input_path, &out_path, &password)?;
    println!(
        "已加密打包: {} 个文件, {} -> {}（{} 个数据块）",
        rep.files,
        human_bytes(rep.plain_bytes),
        human_bytes(rep.archive_bytes),
        rep.chunks
    );
    println!("归档: {}", rep.out_path);
    Ok(())
}

fn cmd_unpack(args: &[String]) -> Result<(), WxError> {
    let mut archive: Option<String> = None;
    let mut out: Option<String> = None;
    let mut password: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--out" | "-o" => {
                out = Some(take_value(args, i, a)?);
                i += 2;
            }
            "--password" | "-p" => {
                password = Some(take_value(args, i, a)?);
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(WxError::Other(format!("未知参数: {other}")));
            }
            other => {
                if archive.is_some() {
                    return Err(WxError::Other(format!("多余的位置参数: {other}")));
                }
                archive = Some(other.to_string());
                i += 1;
            }
        }
    }
    let archive = archive.ok_or_else(|| {
        WxError::Other("用法: wxlink archive unpack <文件.wxarc> --out <目录>".into())
    })?;
    let out = out.ok_or_else(|| WxError::Other("unpack 需要 --out <目录>".into()))?;
    let password = resolve_password(password)?;
    let archive_path = resolve_path(&archive)?;
    let out_path = resolve_path(&out)?;
    let rep = unpack_encrypted_archive(&archive_path, &out_path, &password)?;
    println!(
        "已解密解包: {} 个文件, {} -> {}（归档 {}）",
        rep.files,
        human_bytes(rep.plain_bytes),
        rep.out_dir,
        human_bytes(rep.archive_bytes)
    );
    Ok(())
}

fn print_list(rep: &ArchiveListReport) {
    println!("归档: {}", rep.root);
    if rep.sources.is_empty() {
        println!("没有找到可用的归档导出（支持 .db / .json / .html）");
    } else {
        println!("共找到 {} 个会话来源:", rep.sources.len());
        for (idx, s) in rep.sources.iter().enumerate() {
            let wxid = if s.session_wxid.is_empty() {
                "-"
            } else {
                s.session_wxid.as_str()
            };
            let last = if s.max_create_time > 0 {
                format_unix_ts(s.max_create_time)
            } else {
                "—".to_string()
            };
            let exported = if s.exported_at.is_empty() {
                "—"
            } else {
                s.exported_at.as_str()
            };
            println!(
                "  {}. {} ({}) [{}] {} 条 · 最近 {} · 导出 {} · {}",
                idx + 1,
                s.session_display,
                wxid,
                s.format,
                s.message_count,
                last,
                exported,
                s.file
            );
        }
    }
    for w in &rep.warnings {
        eprintln!("  ! 警告: {w}");
    }
}

fn print_search(rep: &ArchiveSearchReport) {
    let timeline = rep.query.text.is_empty();
    let title = if timeline {
        "时间线".into()
    } else {
        format!("搜索 \"{}\"", rep.query.text)
    };
    println!(
        "{title}：命中 {} 条（返回 {} 条，扫描 {} 个来源，{} 个来源命中）· {:.2}s",
        rep.total_matches,
        rep.hits.len(),
        rep.scanned_sources,
        rep.matched_sources,
        rep.seconds
    );
    if rep.truncated {
        println!(
            "（结果已截断，仅显示最近 {} 条；可用 --limit 调整，上限 {}）",
            rep.query.limit,
            ArchiveSearchQuery::MAX_LIMIT
        );
    }
    for (idx, h) in rep.hits.iter().enumerate() {
        let wxid = if h.session_wxid.is_empty() {
            "-"
        } else {
            h.session_wxid.as_str()
        };
        let sender = if h.sender_display.is_empty() {
            if h.sender_wxid.is_empty() {
                "未知发送者"
            } else {
                h.sender_wxid.as_str()
            }
        } else {
            h.sender_display.as_str()
        };
        let time = if h.time_text.is_empty() {
            format_unix_ts(h.create_time)
        } else {
            h.time_text.clone()
        };
        println!(
            "{}. [{}] {} ({}) · {} [{}]",
            idx + 1,
            time,
            h.session_display,
            wxid,
            sender,
            h.kind
        );
        println!("   {}", truncate_chars(&one_line(&h.text), 200));
        if let Some(q) = &h.quote_text {
            println!("   引用: {}", truncate_chars(&one_line(q), 120));
        }
        if let Some(value) = &h.matched_detail {
            println!("   详情: {}", one_line(value));
        }
        println!("   — {} · {}/{}", h.source_file, h.shard, h.local_id);
    }
    for w in &rep.warnings {
        eprintln!("  ! 警告: {w}");
    }
}

fn take_value(args: &[String], i: usize, flag: &str) -> Result<String, WxError> {
    args.get(i + 1)
        .filter(|value| {
            !value.is_empty() && !matches!(value.as_str(), "--out" | "-o" | "--password" | "-p")
        })
        .cloned()
        .ok_or_else(|| WxError::Other(format!("{flag} 需要参数")))
}

pub(crate) fn resolve_password(flag_value: Option<String>) -> Result<String, WxError> {
    if let Some(p) = flag_value {
        if p.is_empty() {
            return Err(WxError::Other("归档密码不能为空".into()));
        }
        return Ok(p);
    }
    match std::env::var("WXLINK_ARCHIVE_PASSWORD") {
        Ok(p) if !p.is_empty() => Ok(p),
        _ => Err(WxError::Other(
            "缺少归档口令：请用 --password <口令>，或设置环境变量 WXLINK_ARCHIVE_PASSWORD（推荐，避免进入命令历史）".into(),
        )),
    }
}

fn resolve_path(raw: &str) -> Result<PathBuf, WxError> {
    std::path::absolute(raw).map_err(|e| WxError::Other(format!("解析路径失败：{e}")))
}

fn print_json(v: &serde_json::Value) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("JSON 输出失败: {e}"),
    }
}

fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if n < 1024 {
        format!("{n} B")
    } else if (n as f64) < MIB {
        format!("{:.1} KiB", n as f64 / KIB)
    } else {
        format!("{:.2} MiB", n as f64 / MIB)
    }
}

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

fn truncate_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut out: String = chars[..max].iter().collect();
        out.push('…');
        out
    }
}

fn print_help() {
    println!("用法: wxlink archive <子命令>");
    println!();
    println!("子命令:");
    println!("  list、check、timeline、search 均可重复添加 --source <其他归档文件或目录>");
    println!("  list <归档文件或目录> [--json]");
    println!("      列出可用的已导出会话（支持 .db / .json / .html，目录递归扫描）");
    println!("  check <归档文件或目录> [--json]");
    println!("      统计消息并核对本地附件路径与大小，最多列出每份归档的前 20 个异常");
    println!("  timeline <归档文件或目录> [选项] [--json]");
    println!("      取最近的消息，按时间先后展示；支持下列搜索筛选项，除 --details 外");
    println!("  search <归档文件或目录> <关键词> [选项] [--json]");
    println!("      跨来源检索消息正文与引用（不区分 ASCII 大小写）");
    println!("      选项: --target <词> --sender <词> --kind <类型>");
    println!("            --details 同时查转写、嵌套条目、文件名和图文摘要");
    println!("            --dedup 按账号、会话和消息标识去重");
    println!("            --media-status <状态> 如 copied、not_downloaded、none");
    println!("            --day <YYYY-MM-DD> 或 --after <时间> --before <时间>，--limit <条数>");
    println!("  pack <文件或目录> --out <文件.wxarc> [--password <口令>]");
    println!("      把归档目录/单文件压缩并加密成一个 .wxarc 文件");
    println!("  unpack <文件.wxarc> --out <目录> [--password <口令>]");
    println!("      校验并解密解包（目标目录必须不存在）");
    println!();
    println!("口令也可用环境变量 WXLINK_ARCHIVE_PASSWORD 提供（推荐，避免进入命令历史）。");
    println!("时间格式: Unix 秒 / YYYY-MM-DD / YYYY-MM-DD HH:MM:SS（本地时间）。");
}
