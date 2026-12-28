//! `wxlink catalog` —— 把备份仓库里的明文快照和外部聊天记录解析进统一档案库。
//!
//! 这一层完全离线，不读微信进程；`dbbackup` 负责原始保底，`catalog` 负责按范围解析。

use std::path::{Path, PathBuf};

use wxlink_catalog::external::{ExternalOptions, ImportFormat};
use wxlink_catalog::wechat::ingest_wechat;
use wxlink_catalog::{
    discover_chats, AttachmentMode, Catalog, MessageQuery, Rule, SyncMode, WechatSnapshot,
};
use wxlink_common::time::{format_unix_ts, parse_time_spec};
#[derive(Debug)]
pub struct CatalogCliError(String);

impl std::fmt::Display for CatalogCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CatalogCliError {}

const USAGE: &str = "用法:
  wxlink catalog init [--db <catalog.sqlite>] [--data-dir <数据目录>] [--json]
  wxlink catalog chats [--vault <dbbackup仓库> | --snapshot <明文快照目录>] [--account <wxid>] [--account-dir <原账号目录>] [--data-dir <数据目录>] [--json]
  wxlink catalog ingest [--db <catalog.sqlite>] [--vault <目录> | --snapshot <目录>] [--rule <规则名>] [--chats wxid1,wxid2] [--days N] [--after 时间] [--before 时间] [--kinds text,image] [--attachments none|locate|copy] [--mode merge|replace] [--name <规则名>] [--save-rule] [--auto] [--json]
  wxlink catalog import [--db <catalog.sqlite>] <文件> [--format auto|wxlink|json|csv] [--mode merge|replace] [--conversation <会话名>] [--label <来源名>] [--json]
  wxlink catalog conversations [--db <catalog.sqlite>] [--json]
  wxlink catalog list [--db <catalog.sqlite>] [--conversation <id>] [--source <id>] [--search <文本>] [--kinds text,image] [--days N] [--after 时间] [--before 时间] [--limit N] [--offset N] [--json]
  wxlink catalog rules [--db <catalog.sqlite>] [--json]
  wxlink catalog auto [--db <catalog.sqlite>] [--vault <目录> | --snapshot <目录>] [--account <wxid>] [--account-dir <目录>] [--json]
  wxlink catalog site [--db <catalog.sqlite>] --out <全新目录> [--title <标题>] [--img-key <V2图片密钥>] [--json]
  wxlink catalog gc-attachments [--db <catalog.sqlite>] [--apply] [--json]

说明:
  本命令全部离线读写本地文件，不启动 engine、不连接微信、不读取微信进程（纯离线 CLI 同样可用）。
  --db 省略时取 WXLINK_CATALOG_DB 或 <数据目录>/catalog/catalog.sqlite；
  --data-dir 指定数据目录（或设 WXLINK_DATA_DIR），档案库默认路径随之改变。
  --vault 省略且未给 --snapshot 时取 WXLINK_CATALOG_VAULT 或 <数据目录>/backups/wechat-db。
  --days 是“最近 N 天”，--after/--before 支持 Unix 秒或 YYYY-MM-DD[ HH:MM:SS]。
  --chats 不传表示全部会话；--kinds 不传表示全部类型。
  --attachments copy 会把定位到的原始附件按 SHA-256 复制到 catalog 同级的 attachments/ 目录。
  入库默认 --mode merge（增量合并，只增/更新不删旧记录，多规则互不覆盖；auto 永远用这个模式）。
  只有明确要重建时才用 --mode replace（replace 本次匹配为 0 条时仍保留原记录，防止误清空）。
  gc-attachments 默认只读预览无消息引用的无主附件及占用字节；加 --apply 才真正清理（只删本库 attachments/ 下零引用文件）。
  site 只读档案库，生成不联网的静态阅读站点；--out 已存在时拒绝覆盖。--img-key 仅用于本次离线解密 V2 图片，不写入站点或 Catalog。";

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn cmd_catalog(args: &[String]) -> Result<(), CatalogCliError> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!("{USAGE}");
        return Ok(());
    }

    // 先把跨子命令通用的 --data-dir 提取出来，再交给只认 --db/--vault 的各子命令解析器。
    let mut normalized = Vec::with_capacity(args.len());
    let mut data_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--data-dir" {
            let value = args
                .get(i + 1)
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| CatalogCliError(format!("--data-dir 需要目录\n{USAGE}")))?;
            data_dir = Some(PathBuf::from(value));
            i += 2;
        } else {
            normalized.push(args[i].clone());
            i += 1;
        }
    }

    let Some(action_owned) = normalized.first().cloned() else {
        println!("{USAGE}");
        return Ok(());
    };
    let action = action_owned.as_str();
    if action == "help" {
        println!("{USAGE}");
        return Ok(());
    }

    let mut plan_args = Vec::new();
    if let Some(dir) = &data_dir {
        plan_args.push("--data-dir".to_string());
        plan_args.push(dir.display().to_string());
    }
    let plan =
        wxlink_paths::plan_for_args(&plan_args).map_err(|e| CatalogCliError(e.to_string()))?;
    let default_db = env_nonempty("WXLINK_CATALOG_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| plan.catalog_db());
    let default_vault = env_nonempty("WXLINK_CATALOG_VAULT")
        .map(PathBuf::from)
        .unwrap_or_else(|| plan.vault_dir());
    let takes_db = matches!(
        action,
        "init"
            | "ingest"
            | "import"
            | "conversations"
            | "list"
            | "rules"
            | "auto"
            | "site"
            | "gc-attachments"
    );
    let takes_source = matches!(action, "chats" | "ingest" | "auto");
    if takes_db && !normalized.iter().any(|a| a == "--db") {
        normalized.push("--db".into());
        normalized.push(default_db.display().to_string());
    }
    if takes_source
        && !normalized
            .iter()
            .any(|a| a == "--vault" || a == "--snapshot")
    {
        normalized.push("--vault".into());
        normalized.push(default_vault.display().to_string());
    }

    let tail = &normalized[1..];
    match action {
        "init" => cmd_init(tail),
        "chats" => cmd_chats(tail),
        "ingest" => cmd_ingest(tail),
        "import" => cmd_import(tail),
        "conversations" => cmd_conversations(tail),
        "list" => cmd_list(tail),
        "rules" => cmd_rules(tail),
        "auto" => cmd_auto(tail),
        "site" => cmd_site(tail),
        "gc-attachments" => cmd_gc_attachments(tail),
        other => Err(CatalogCliError(format!(
            "未知 catalog 子命令: {other}\n{USAGE}"
        ))),
    }
}

fn need_value<'a>(args: &'a [String], i: usize, flag: &str) -> Result<&'a str, CatalogCliError> {
    args.get(i + 1)
        .map(String::as_str)
        .ok_or_else(|| CatalogCliError(format!("{flag} 需要参数\n{USAGE}")))
}

fn parse_time(raw: &str, flag: &str) -> Result<i64, CatalogCliError> {
    parse_time_spec(raw).map_err(|e| CatalogCliError(format!("{flag} 时间格式不对: {e}")))
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn open_db(path: &str) -> Result<Catalog, CatalogCliError> {
    Catalog::open(Path::new(path)).map_err(|e| CatalogCliError(e.to_string()))
}

fn build_snapshot(
    vault: Option<&str>,
    snapshot: Option<&str>,
    account: Option<&str>,
    account_dir: Option<&str>,
) -> Result<WechatSnapshot, CatalogCliError> {
    let account_dir = account_dir.map(PathBuf::from);
    match (vault, snapshot) {
        (Some(v), None) => WechatSnapshot::from_vault(Path::new(v), account, account_dir)
            .map_err(|e| CatalogCliError(e.to_string())),
        (None, Some(s)) => {
            WechatSnapshot::from_dir(Path::new(s), account.unwrap_or(""), account_dir)
                .map_err(|e| CatalogCliError(e.to_string()))
        }
        (Some(_), Some(_)) => Err(CatalogCliError(
            "--vault 和 --snapshot 只能二选一（vault 是 dbbackup 仓库，snapshot 是已解密的目录）"
                .into(),
        )),
        (None, None) => Err(CatalogCliError(format!(
            "需要 --vault <dbbackup 仓库> 或 --snapshot <明文快照目录>\n{USAGE}"
        ))),
    }
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), CatalogCliError> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|e| CatalogCliError(format!("输出 JSON 失败: {e}")))?
    );
    Ok(())
}

fn print_report(rep: &wxlink_catalog::ImportReport) {
    println!(
        "处理完成[{}]: 来源#{} [{}] {} 个会话，处理 {} 条（新增 {} / 更新 {} / 未变 {}），附件引用 {} 次（新增归档文件 {} 个），类型过滤跳过 {} 条，耗时 {:.2}s",
        rep.mode.as_str(),
        rep.source_id,
        rep.kind,
        rep.conversations,
        rep.messages,
        rep.inserted,
        rep.updated,
        rep.unchanged,
        rep.attachments,
        rep.attachments_added,
        rep.skipped,
        rep.seconds
    );
    println!("来源: {}", rep.path);
    for warning in &rep.warnings {
        eprintln!("  ! {warning}");
    }
}

fn cmd_site(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db: Option<String> = None;
    let mut out: Option<String> = None;
    let mut title: Option<String> = None;
    let mut img_key: Option<String> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--out" => {
                out = Some(need_value(args, i, "--out")?.to_string());
                i += 2;
            }
            "--title" => {
                title = Some(need_value(args, i, "--title")?.to_string());
                i += 2;
            }
            "--img-key" => {
                img_key = Some(need_value(args, i, "--img-key")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知 site 参数: {other}\n{USAGE}"))),
        }
    }
    let db = db.ok_or_else(|| CatalogCliError(format!("site 需要 --db\n{USAGE}")))?;
    let out = out.ok_or_else(|| CatalogCliError(format!("site 需要 --out\n{USAGE}")))?;
    let v2_image_key = match img_key {
        Some(raw) => Some(
            wxlink_catalog::assets::parse_aes16_key(&raw)
                .map_err(|e| CatalogCliError(format!("--img-key 无效: {e}")))?,
        ),
        None => None,
    };
    let catalog = Catalog::open_read_only(Path::new(&db))
        .map_err(|e| CatalogCliError(format!("只读打开档案库失败: {e}")))?;
    let options = wxlink_catalog::site::SiteOptions {
        title: title.unwrap_or_else(|| "WxLink 离线聊天档案".into()),
        v2_image_key,
    };
    let report = wxlink_catalog::site::export_site(&catalog, Path::new(&out), &options)
        .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&report);
    }
    println!(
        "静态站点已生成：{}（{} 个会话 / {} 条消息 / {} 个已发布附件 / {:.1} KiB）",
        report.output,
        report.conversations,
        report.messages,
        report.media_files,
        report.bytes_written as f64 / 1024.0
    );
    println!("直接用浏览器打开输出目录下的 index.html；页面不需要服务器或网络。");
    if report.images_need_key > 0 || report.attachments_missing > 0 || report.images_skipped > 0 {
        println!(
            "未发布：缺密钥/密钥不匹配图片 {} 个，源文件缺失 {} 个，暂不可预览图片 {} 个。",
            report.images_need_key, report.attachments_missing, report.images_skipped
        );
        if report.images_need_key > 0 {
            println!("V2 图片可用 --img-key 重试；密钥只用于本次进程，不会写入站点或 Catalog。");
        }
    }
    Ok(())
}

fn cmd_init(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db =
        db.ok_or_else(|| CatalogCliError(format!("init 需要 --db <catalog.sqlite>\n{USAGE}")))?;
    let cat = open_db(&db)?;
    let stats = cat.stats().map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&serde_json::json!({
            "db": db,
            "sources": stats.sources,
            "conversations": stats.conversations,
            "messages": stats.messages,
        }));
    }
    println!(
        "档案库已就绪: {}（sources={} conversations={} messages={}）",
        db, stats.sources, stats.conversations, stats.messages,
    );
    Ok(())
}

fn cmd_chats(args: &[String]) -> Result<(), CatalogCliError> {
    let mut vault = None;
    let mut snapshot = None;
    let mut account = None;
    let mut account_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--snapshot" => {
                snapshot = Some(need_value(args, i, "--snapshot")?.to_string());
                i += 2;
            }
            "--account" => {
                account = Some(need_value(args, i, "--account")?.to_string());
                i += 2;
            }
            "--account-dir" => {
                account_dir = Some(need_value(args, i, "--account-dir")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let snapshot = build_snapshot(
        vault.as_deref(),
        snapshot.as_deref(),
        account.as_deref(),
        account_dir.as_deref(),
    )?;
    let chats = discover_chats(&snapshot).map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&chats);
    }
    println!(
        "来源: {}（账号 {}，{} 个分片）",
        snapshot.path,
        snapshot.account,
        snapshot.message_shards.len()
    );
    println!("共 {} 个候选会话：", chats.len());
    for (idx, c) in chats.iter().enumerate() {
        println!(
            "  {:>3}. {:<24} {:<32} {:<8} {:>7} 条  {} ~ {}",
            idx + 1,
            c.display_name.chars().take(22).collect::<String>(),
            c.chat_wxid,
            c.chat_type,
            c.message_count,
            if c.first_time > 0 {
                format_unix_ts(c.first_time)
            } else {
                "-".into()
            },
            if c.last_time > 0 {
                format_unix_ts(c.last_time)
            } else {
                "-".into()
            }
        );
    }
    Ok(())
}

fn cmd_ingest(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut vault = None;
    let mut snapshot_dir = None;
    let mut account = None;
    let mut account_dir = None;
    let mut rule_name = None;
    let mut chats: Option<Vec<String>> = None;
    let mut days = None;
    let mut after = None;
    let mut before = None;
    let mut kinds: Vec<String> = Vec::new();
    let mut attachments = None;
    let mut name = None;
    let mut save_rule = false;
    let mut auto_run = false;
    let mut mode = SyncMode::Merge;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--snapshot" => {
                snapshot_dir = Some(need_value(args, i, "--snapshot")?.to_string());
                i += 2;
            }
            "--account" => {
                account = Some(need_value(args, i, "--account")?.to_string());
                i += 2;
            }
            "--account-dir" => {
                account_dir = Some(need_value(args, i, "--account-dir")?.to_string());
                i += 2;
            }
            "--rule" => {
                rule_name = Some(need_value(args, i, "--rule")?.to_string());
                i += 2;
            }
            "--chats" => {
                chats = Some(split_csv(need_value(args, i, "--chats")?));
                i += 2;
            }
            "--days" => {
                let raw = need_value(args, i, "--days")?;
                let n: i64 = raw
                    .parse()
                    .map_err(|_| CatalogCliError(format!("--days 需要正整数: {raw}")))?;
                if n <= 0 {
                    return Err(CatalogCliError("--days 需要正整数".into()));
                }
                days = Some(n);
                i += 2;
            }
            "--after" => {
                after = Some(parse_time(need_value(args, i, "--after")?, "--after")?);
                i += 2;
            }
            "--before" => {
                before = Some(parse_time(need_value(args, i, "--before")?, "--before")?);
                i += 2;
            }
            "--kinds" => {
                kinds = split_csv(need_value(args, i, "--kinds")?);
                i += 2;
            }
            "--attachments" => {
                attachments = Some(
                    AttachmentMode::parse(need_value(args, i, "--attachments")?)
                        .map_err(|e| CatalogCliError(e.to_string()))?,
                );
                i += 2;
            }
            "--name" => {
                name = Some(need_value(args, i, "--name")?.to_string());
                i += 2;
            }
            "--save-rule" => {
                save_rule = true;
                i += 1;
            }
            "--auto" => {
                auto_run = true;
                i += 1;
            }
            "--mode" => {
                mode = SyncMode::parse(need_value(args, i, "--mode")?)
                    .map_err(|e| CatalogCliError(e.to_string()))?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db =
        db.ok_or_else(|| CatalogCliError(format!("ingest 需要 --db <catalog.sqlite>\n{USAGE}")))?;
    let mut cat = open_db(&db)?;
    let snapshot = build_snapshot(
        vault.as_deref(),
        snapshot_dir.as_deref(),
        account.as_deref(),
        account_dir.as_deref(),
    )?;
    let mut rule = if let Some(rname) = &rule_name {
        cat.find_rule(rname)
            .map_err(|e| CatalogCliError(e.to_string()))?
            .ok_or_else(|| CatalogCliError(format!("找不到已保存的规则: {rname}")))?
    } else {
        Rule {
            name: name.unwrap_or_else(|| "临时解析".into()),
            chats,
            days,
            after_time: after,
            before_time: before,
            kinds,
            attachments: attachments.unwrap_or_default(),
            auto_run,
            ..Default::default()
        }
    };
    if save_rule {
        if rule_name.is_some() {
            return Err(CatalogCliError("--rule 与 --save-rule 不能同时使用".into()));
        }
        cat.save_rule(&mut rule)
            .map_err(|e| CatalogCliError(e.to_string()))?;
        println!("已保存规则: {} (id={})", rule.name, rule.id.unwrap_or(0));
    }
    let report = wxlink_catalog::wechat::ingest_wechat_with_mode(
        &mut cat,
        &snapshot,
        &rule,
        mode,
        &mut |msg| {
            eprintln!("  {msg}");
        },
    )
    .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        print_json(&report)?;
    } else {
        print_report(&report);
    }
    Ok(())
}

fn cmd_import(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut positional: Vec<String> = Vec::new();
    let mut format = ImportFormat::Auto;
    let mut conversation = None;
    let mut label = None;
    let mut mode = SyncMode::Merge;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--mode" => {
                mode = SyncMode::parse(need_value(args, i, "--mode")?)
                    .map_err(|e| CatalogCliError(e.to_string()))?;
                i += 2;
            }
            "--format" => {
                format = ImportFormat::parse(need_value(args, i, "--format")?)
                    .map_err(|e| CatalogCliError(e.to_string()))?;
                i += 2;
            }
            "--conversation" => {
                conversation = Some(need_value(args, i, "--conversation")?.to_string());
                i += 2;
            }
            "--label" => {
                label = Some(need_value(args, i, "--label")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}")));
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let db =
        db.ok_or_else(|| CatalogCliError(format!("import 需要 --db <catalog.sqlite>\n{USAGE}")))?;
    if positional.len() != 1 {
        return Err(CatalogCliError(format!("import 需要 <文件>\n{USAGE}")));
    }
    let mut cat = open_db(&db)?;
    let rep = wxlink_catalog::external::import_file_with_mode(
        &mut cat,
        Path::new(&positional[0]),
        format,
        &ExternalOptions {
            conversation,
            label,
        },
        mode,
    )
    .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        print_json(&rep)?;
    } else {
        print_report(&rep);
    }
    Ok(())
}

fn cmd_conversations(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db =
        db.ok_or_else(|| CatalogCliError("conversations 需要 --db <catalog.sqlite>".into()))?;
    let cat = open_db(&db)?;
    let list = cat
        .list_conversations()
        .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&list);
    }
    println!("共 {} 个已解析会话：", list.len());
    for c in &list {
        println!(
            "  #{:<4} [{}] {:<24} {:<32} {:>7} 条  最近 {}",
            c.id,
            c.source_label,
            c.display_name.chars().take(22).collect::<String>(),
            c.chat_wxid,
            c.message_count,
            if c.last_time_text.is_empty() {
                "-"
            } else {
                &c.last_time_text
            }
        );
    }
    Ok(())
}

fn cmd_list(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut query = MessageQuery::default();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--conversation" => {
                query.conversation_id = Some(
                    need_value(args, i, "--conversation")?
                        .parse()
                        .map_err(|_| CatalogCliError("--conversation 需要数字 id".into()))?,
                );
                i += 2;
            }
            "--source" => {
                query.source_id = Some(
                    need_value(args, i, "--source")?
                        .parse()
                        .map_err(|_| CatalogCliError("--source 需要数字 id".into()))?,
                );
                i += 2;
            }
            "--search" => {
                query.search = need_value(args, i, "--search")?.to_string();
                i += 2;
            }
            "--kinds" => {
                query.kinds = split_csv(need_value(args, i, "--kinds")?);
                i += 2;
            }
            "--days" => {
                let raw = need_value(args, i, "--days")?;
                let n: i64 = raw
                    .parse()
                    .map_err(|_| CatalogCliError(format!("--days 需要正整数: {raw}")))?;
                if n <= 0 {
                    return Err(CatalogCliError("--days 需要正整数".into()));
                }
                let now = wxlink_common::time::now_ts_and_text().0;
                query.after_time = Some(now.saturating_sub(n.saturating_mul(86_400)));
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
            "--limit" => {
                query.limit = need_value(args, i, "--limit")?
                    .parse()
                    .map_err(|_| CatalogCliError("--limit 需要正整数".into()))?;
                i += 2;
            }
            "--offset" => {
                query.offset = need_value(args, i, "--offset")?
                    .parse()
                    .map_err(|_| CatalogCliError("--offset 需要数字".into()))?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db = db.ok_or_else(|| CatalogCliError("list 需要 --db <catalog.sqlite>".into()))?;
    let cat = open_db(&db)?;
    let messages = cat
        .query_messages(&query)
        .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&messages);
    }
    println!("返回 {} 条消息：", messages.len());
    for m in &messages {
        let sender = if m.sender_display.is_empty() {
            "-"
        } else {
            &m.sender_display
        };
        let text = m.text.replace(['\r', '\n'], " ");
        let preview: String = text.chars().take(120).collect();
        println!(
            "[{}] [{}] {} · {} · {}{}",
            m.source_label,
            m.kind,
            m.time_text,
            m.conversation_display,
            sender,
            if m.quote_text.is_empty() {
                String::new()
            } else {
                format!("（引用: {}）", m.quote_text.replace(['\r', '\n'], " "))
            }
        );
        println!("  {preview}");
        if !m.media_status.is_empty() {
            println!("  媒体: {}", m.media_status);
        }
    }
    Ok(())
}

fn cmd_gc_attachments(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut apply = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--apply" => {
                apply = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db = db.ok_or_else(|| CatalogCliError("gc-attachments 需要 --db".into()))?;
    if !Path::new(&db).is_file() {
        return Err(CatalogCliError(format!(
            "档案库不存在: {db}（不会自动创建空库）"
        )));
    }
    // 预览直接用只读连接；执行模式才以读写方式打开。
    let report = if apply {
        Catalog::open(Path::new(&db))
            .map_err(|e| CatalogCliError(e.to_string()))?
            .gc_unreferenced_attachments(true)
    } else {
        Catalog::open_read_only(Path::new(&db))
            .map_err(|e| CatalogCliError(e.to_string()))?
            .gc_unreferenced_attachments(false)
    }
    .map_err(|e| CatalogCliError(e.to_string()))?;

    if json {
        return print_json(&report);
    }
    if !report.applied {
        println!(
            "无主附件预览（未做任何修改）：{} 个，约 {} 字节",
            report.candidates, report.total_bytes
        );
        for item in report.items.iter().take(30) {
            println!(
                "  #{} {} · {} 字节 · {}",
                item.id, item.original_name, item.size, item.stored_path
            );
        }
        if report.items.len() > 30 {
            println!(
                "  … 其余 {} 个（加 --json 看完整清单）",
                report.items.len() - 30
            );
        }
        if report.candidates > 0 {
            println!("确认无误后加 --apply 执行清理。");
        }
        return Ok(());
    }
    println!(
        "无主附件清理完成：移除记录 {} 行、删除文件 {} 个，释放约 {} 字节",
        report.removed_rows, report.removed_files, report.total_bytes
    );
    for w in &report.warnings {
        eprintln!("  ! {w}");
    }
    Ok(())
}

fn cmd_rules(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db = db.ok_or_else(|| CatalogCliError("rules 需要 --db <catalog.sqlite>".into()))?;
    let cat = open_db(&db)?;
    let rules = cat
        .list_rules()
        .map_err(|e| CatalogCliError(e.to_string()))?;
    if json {
        return print_json(&rules);
    }
    for r in &rules {
        println!(
            "#{:?} {} | 会话={} | 最近{}天 | 类型={} | 附件={} | 自动={}",
            r.id,
            r.name,
            match &r.chats {
                None => "全部".to_string(),
                Some(v) => format!("{} 个", v.len()),
            },
            r.days
                .map(|d| d.to_string())
                .unwrap_or_else(|| "全部".into()),
            if r.kinds.is_empty() {
                "全部".to_string()
            } else {
                r.kinds.join(",")
            },
            r.attachments.as_str(),
            if r.auto_run { "是" } else { "否" }
        );
    }
    Ok(())
}

fn cmd_auto(args: &[String]) -> Result<(), CatalogCliError> {
    let mut db = None;
    let mut vault = None;
    let mut snapshot_dir = None;
    let mut account = None;
    let mut account_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                db = Some(need_value(args, i, "--db")?.to_string());
                i += 2;
            }
            "--vault" => {
                vault = Some(need_value(args, i, "--vault")?.to_string());
                i += 2;
            }
            "--snapshot" => {
                snapshot_dir = Some(need_value(args, i, "--snapshot")?.to_string());
                i += 2;
            }
            "--account" => {
                account = Some(need_value(args, i, "--account")?.to_string());
                i += 2;
            }
            "--account-dir" => {
                account_dir = Some(need_value(args, i, "--account-dir")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(CatalogCliError(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let db = db.ok_or_else(|| CatalogCliError("auto 需要 --db <catalog.sqlite>".into()))?;
    let snapshot = build_snapshot(
        vault.as_deref(),
        snapshot_dir.as_deref(),
        account.as_deref(),
        account_dir.as_deref(),
    )?;
    let mut cat = open_db(&db)?;
    let rules: Vec<Rule> = cat
        .list_rules()
        .map_err(|e| CatalogCliError(e.to_string()))?
        .into_iter()
        .filter(|r| r.auto_run)
        .collect();
    if rules.is_empty() {
        println!("没有启用了自动执行的规则");
        return Ok(());
    }
    let mut reports = Vec::new();
    for rule in &rules {
        let rep = ingest_wechat(&mut cat, &snapshot, rule, &mut |msg| {
            eprintln!("  {msg}");
        })
        .map_err(|e| CatalogCliError(e.to_string()))?;
        if !json {
            print!("规则 {}: ", rule.name);
            print_report(&rep);
        }
        reports.push(rep);
    }
    if json {
        print_json(&reports)?;
    }
    Ok(())
}
