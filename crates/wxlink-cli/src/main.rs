//! wxlink CLI —— 实测 / 调试用。

mod access;
#[path = "cmd/archive.rs"]
mod archive;
mod catalog;
#[cfg(feature = "host")]
mod cmd;
mod dbbackup_repo;
mod diagnostics;
#[cfg(feature = "host")]
mod uia;
mod vault;

use std::path::Path;
#[cfg(feature = "host")]
use std::path::PathBuf;
use wxlink_paths::{
    migration::{Migration, MigrationError},
    RuntimePaths,
};

#[cfg(feature = "host")]
use wxlink_core::{debug, WxError};

#[cfg(feature = "host")]
fn usage() {
    eprintln!("用法:");
    eprintln!("  wxlink init [--data-dir <目录> | --use-runtime] [--json]  初始化运行目录与安全默认配置（不覆盖已有配置）");
    eprintln!("  wxlink paths [--data-dir <目录> | --use-runtime | --config <文件> | --legacy-paths] [--json]  预览实际路径，不创建文件");
    eprintln!(
        "  wxlink migrate <旧目录>... [--data-dir <新目录>] [--apply | --verify]  默认仅预览"
    );
    eprintln!("  wxlink status                    检查微信进程");
    eprintln!("  wxlink doctor [--json] [--paths-only] [--config <文件> | --use-runtime | --data-dir <目录>]  只读诊断");
    eprintln!("  wxlink engine stop [--data-dir <目录> | --config <文件>] [--timeout-secs 秒]  优雅停止后台 engine");
    eprintln!("  wxlink discover                  找 SQLite 句柄（注入并体检）");
    eprintln!("  wxlink sql <db> <SQL>            执行只读 SQL");
    eprintln!("  wxlink send <wxid> <文本> [--dry-run]  发消息（危险；--dry-run 只做目标解析与白名单预检，不发送）");
    eprintln!("  wxlink access <status|check|enable|disable|set|audit> [选项]  查看/检查/修改访问控制策略与审计日志（自管命令）");
    eprintln!(
        "  wxlink read <会话> [条数] [--resident-payload]  读历史消息（默认快照；--resident-payload 为实验，不推荐）"
    );
    eprintln!("  wxlink scan <dll> <rva>          分析 DLL 里的函数（适配新版本用）");
    eprintln!("  wxlink adapt <dll> --from <profile> [--out <profile>]  按旧 profile 生成新版本候选 profile（只读分析）");
    eprintln!("  wxlink modules [--all]           列出微信进程已加载模块（纯只读，不注入）");
    eprintln!("  wxlink resident [on|off]         常驻模式：注入 1 次持续服务（默认关）");
    eprintln!("  wxlink sessions [条数] [--resident-payload]  列出最近活跃会话（默认快照；实验开关不推荐）");
    eprintln!("  wxlink ratelimit [--use-runtime | --data-dir <目录>]  查看限流配置与状态");
    eprintln!("  wxlink types [--all] [--sample]  普查消息类型分布（写解析器前先跑这个）");
    eprintln!("  wxlink key [库路径]              从微信内存取 SQLCipher 密钥");
    eprintln!("  wxlink decrypt <加密库> <输出> [--key <hex>|auto | --passphrase <口令>] [--no-wal]  离线解密；默认自动只读微信内存取密钥（零注入）");
    eprintln!("  wxlink dbbackup <run|media|status|restore|prune|pack|schedule> [选项]  多库解密归档、媒体备份与 .wxarc 加密打包");
    eprintln!("  wxlink catalog <init|chats|ingest|import|conversations|list|rules|auto|site> [选项]  解析/查询统一档案库，或生成脱离 WxLink 的只读静态站点");
    eprintln!("  wxlink vault <list-dbs|moments|favorites|group-members|contacts|decrypt-moment|recall-sync|recalls> [选项]  离线读朋友圈/收藏夹/群成员/通讯录与撤回归档");
    eprintln!("  wxlink uia <status|chats|read|search|open|draft|clear|send> [选项]  UIA＋窗口消息路线：外部只读或备用写入，不注入");
    eprintln!("  wxlink tables <库>               列出库里的表（含行数）");
    eprintln!("  wxlink pull <库> <表> <输出>     把一张表拉成明文 SQLite（不用密钥）");
    eprintln!("  wxlink backup <会话> <输出>      备份一个会话的全部消息（跨分片合并）");
    eprintln!("  wxlink export-chat [选项]        导出 HTML/MD/JSON/CSV/SQLite（支持媒体解密与离线 .db 重导出）");
    eprintln!("  wxlink archive <list|check|search|timeline|pack|unpack> [选项]  离线个人归档：会话检索 / 时间线 / 附件检查 / 加密打包与解包");
    eprintln!("  wxlink selftest [条数]           用真实消息验证解析器覆盖率");
    eprintln!(
        "  wxlink watch [秒数] [--only a,b] [--resident-payload]  监控新消息（默认快照；实验开关不推荐）"
    );
    eprintln!("  wxlink install [--dest 目录] [--force]  安装到本地目录并生成 MCP 配置");
    eprintln!("  wxlink defender [--dir 目录] [--sign-dev] [--install-dev-cert]  产物签名/VERSIONINFO 检查与本地开发签名");
    eprintln!("  wxlink checksums [--dir 目录] [--out 文件] [--verify 文件]  生成或校验 8 个产物的 SHA256 清单（发布用）");
    eprintln!("  wxlink drafts [list] | drafts approve <id> | drafts reject <id> [--json]  审批 draft_mode 草稿（转发 engine）");
    eprintln!();
    eprintln!("调试:");
    eprintln!("  -v / --verbose                   显示详细日志（-vv 更详细，-vvv 极详细）");
    eprintln!("  WXLINK_DEBUG=1|2|3               同 -v / -vv / -vvv");
    eprintln!();
    eprintln!("环境变量: WXLINK_DLL / WXLINK_INJECTOR 可覆盖路径；WXLINK_INJECT_MODE=reflective 改走反射注入");
}

#[cfg(not(feature = "host"))]
fn main() {
    wxlink_common::crash::install_panic_hook("cli");
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Err(e) = access::enforce_cli_command(&args) {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
    let result = match args.first().map(String::as_str) {
        Some("archive") => archive::cmd_archive(&args[1..]).map_err(|e| e.to_string()),
        Some("catalog") => catalog::cmd_catalog(&args[1..]).map_err(|e| e.to_string()),
        Some("dbbackup") => dbbackup_repo::cmd_dbbackup_pure(&args[1..]).map_err(|e| e.to_string()),
        Some("access") => access::cmd_access(&args[1..]),
        Some("init") => init_runtime(&args[1..]).map_err(|e| e.to_string()),
        Some("paths") => preview_paths(&args[1..]).map_err(|e| e.to_string()),
        Some("migrate") => migrate(&args[1..]).map_err(|e| e.to_string()),
        Some("vault") => vault::cmd_vault(&args[1..]).map_err(|e| e.to_string()),
        Some("doctor")
            if args[1..]
                .iter()
                .any(|a| matches!(a.as_str(), "--paths-only" | "--help" | "-h")) =>
        {
            let dargs = &args[1..];
            let parsed = match diagnostics::parse_doctor_args(dargs) {
                Ok(parsed) => parsed,
                Err(e) => {
                    let mut report = wxlink_common::diagnostics::Report::default();
                    report.fail(
                        "doctor.args",
                        "诊断参数",
                        e,
                        diagnostics::DOCTOR_USAGE.to_string(),
                    );
                    return diagnostics::print(dargs, Ok(report));
                }
            };
            if parsed.help {
                println!(
                    "离线版用法: wxlink doctor --paths-only [--config <文件> | --use-runtime | --data-dir <目录> | --legacy-paths] [--vault <备份仓库>] [--catalog <catalog.sqlite>] [--json]"
                );
                return;
            }
            let data_checks_only = parsed.runtime_args.is_empty()
                && (parsed.vault.is_some() || parsed.catalog.is_some());
            let mut report = match diagnostics::paths(&parsed.runtime_args, data_checks_only) {
                Ok(report) => report,
                Err(e) => {
                    let mut report = wxlink_common::diagnostics::Report::default();
                    report.fail(
                        "paths.selection",
                        "运行目录",
                        e,
                        "用 wxlink paths 核对目录和迁移结果",
                    );
                    report
                }
            };
            if let Some(vault) = &parsed.vault {
                diagnostics::check_vault(&mut report, vault);
            }
            if let Some(catalog) = &parsed.catalog {
                diagnostics::check_catalog(&mut report, catalog);
            }
            if !parsed.paths_only || parsed.vault.is_some() || parsed.catalog.is_some() {
                diagnostics::check_keyring(&mut report);
            }
            return diagnostics::print(dargs, Ok(report));
        }
        None | Some("--help" | "-h" | "help") => {
            println!("离线版用法: wxlink <archive|vault|catalog|dbbackup|access|init|paths|migrate|doctor --paths-only> [参数]");
            return;
        }
        _ => {
            eprintln!("离线版支持 archive、vault、catalog、dbbackup（media/status/restore/restore-media/prune/pack 纯文件子命令）、access、init、paths、migrate 和 doctor --paths-only");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}

#[cfg(feature = "host")]
fn main() {
    wxlink_ipc::crash::install_panic_hook("cli");

    let mut args: Vec<String> = std::env::args().collect();
    let mut verbose = 0u8;
    // 归档关键词、口令和目录名可能恰好是 -v，不能把它们当全局开关删掉。
    let mut keep_rest = false;
    args.retain(|a| match a.as_str() {
        _ if keep_rest => true,
        "archive" | "vault" | "uia" | "paths" | "migrate" | "catalog" | "init" => {
            keep_rest = true;
            true
        }
        "-v" | "--verbose" => {
            verbose = verbose.max(1);
            false
        }
        "-vv" => {
            verbose = 2;
            false
        }
        "-vvv" => {
            verbose = 3;
            false
        }
        _ => true,
    });

    use wxlink_core::debug::Level;
    if verbose > 0 {
        debug::set_level(match verbose {
            1 => Level::Info,
            2 => Level::Debug,
            _ => Level::Trace,
        });
    } else {
        debug::init_from_env();
    }

    let trace_level = if debug::trace() {
        "trace"
    } else if debug::debug() {
        "debug"
    } else if debug::info() {
        "info"
    } else {
        "warn"
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(trace_level)),
        )
        .with_writer(std::io::stderr)
        .try_init();

    if args.len() < 2 {
        usage();
        std::process::exit(2);
    }

    apply_configured_inject_mode(&args[2..]);

    if let Err(e) = access::enforce_cli_command(&args[1..]) {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }

    let r = match args[1].as_str() {
        "access" => access::cmd_access(&args[2..]).map_err(WxError::Other),
        "init" => {
            init_runtime(&args[2..]).map_err(wxlink_core::runtime::migration::migration_err_to_wx)
        }
        "paths" => {
            preview_paths(&args[2..]).map_err(wxlink_core::runtime::migration::migration_err_to_wx)
        }
        "migrate" => {
            migrate(&args[2..]).map_err(wxlink_core::runtime::migration::migration_err_to_wx)
        }
        "status" => cmd::system::cmd_status(),
        "doctor" => cmd::doctor::cmd_doctor(&args[2..]),
        "engine" => cmd::engine_ctl::cmd_engine(&args[2..]),
        "discover" => require_no_engine("discover").and_then(|_| cmd::system::cmd_discover()),
        "send" => {
            let send_args = &args[2..];
            if send_args
                .iter()
                .any(|a| matches!(a.as_str(), "--help" | "-h"))
            {
                println!("{}", cmd::chat::SEND_USAGE);
                Ok(())
            } else {
                cmd::chat::parse_send_args(send_args)
                    .map_err(WxError::Other)
                    .and_then(|(target, text, dry_run)| {
                        cmd::chat::cmd_send(&target, &text, dry_run)
                    })
            }
        }
        "scan" => {
            if args.len() < 4 {
                eprintln!("用法: wxlink scan <dll路径> <rva(十六进制)>");
                std::process::exit(2);
            }
            let rva_str = args[3].trim_start_matches("0x").trim_start_matches("0X");
            let rva = u32::from_str_radix(rva_str, 16).unwrap_or(0);
            cmd::system::cmd_scan(&args[2], rva)
        }
        "adapt" => cmd::adapt::cmd_adapt(&args[2..]),
        "modules" => cmd::system::cmd_modules(args.iter().any(|a| a == "--all")),
        "resident" => require_no_engine("resident")
            .and_then(|_| cmd::system::cmd_resident(args.get(2).map(|s| s.as_str()))),
        "recall-guard" => require_no_engine("recall-guard")
            .and_then(|_| cmd::recall_guard::cmd_recall_guard(&args[2..])),
        "types" => require_no_engine("types").and_then(|_| {
            cmd::diag::cmd_types(
                args.iter().any(|a| a == "--all"),
                args.iter().any(|a| a == "--sample"),
            )
        }),
        "ratelimit" => wxlink_paths::Selection::parse(&args[2..])
            .map_err(WxError::Other)
            .and_then(|_| cmd::system::cmd_ratelimit()),
        "sessions" => {
            let resident_payload = args.iter().any(|a| a == "--resident-payload");
            let limit: usize = args[2..]
                .iter()
                .filter(|a| a.as_str() != "--resident-payload")
                .find_map(|s| s.parse().ok())
                .unwrap_or(20);
            cmd::chat::cmd_sessions(limit, resident_payload)
        }
        "key" => {
            let db = args.get(2).cloned();
            require_no_engine("key").and_then(|_| cmd::diag::cmd_key(db))
        }
        "decrypt" => cmd::decrypt::cmd_decrypt(&args[2..]),
        "dbbackup" => cmd::dbbackup::cmd_dbbackup(&args[2..]),
        "catalog" => catalog::cmd_catalog(&args[2..]).map_err(|e| WxError::Other(e.to_string())),
        "vault" => vault::cmd_vault(&args[2..]).map_err(|e| WxError::Other(e.to_string())),
        "uia" => uia::cmd_uia(&args[2..]),
        "backup" => {
            if args.len() < 4 {
                eprintln!("用法: wxlink backup <会话> <输出路径> [--format ...] [--media] [--incremental]");
                std::process::exit(2);
            }
            if args.len() > 4 {
                let mut forwarded = vec![
                    "--format".to_string(),
                    "sqlite".to_string(),
                    "--target".to_string(),
                    args[2].clone(),
                    "--out".to_string(),
                    args[3].clone(),
                ];
                forwarded.extend_from_slice(&args[4..]);
                cmd::export_chat::cmd_export_chat(&forwarded)
            } else {
                cmd::export::cmd_backup(&args[2], &args[3])
            }
        }
        "pull" => {
            if args.len() < 5 {
                eprintln!("用法: wxlink pull <库名> <表名> <输出.db>");
                std::process::exit(2);
            }
            require_no_engine("pull")
                .and_then(|_| cmd::export::cmd_pull(&args[2], &args[3], &args[4]))
        }
        "tables" => {
            if args.len() < 3 {
                eprintln!("用法: wxlink tables <库名>");
                std::process::exit(2);
            }
            cmd::export::cmd_tables(&args[2])
        }
        "export" => {
            if args.len() < 4 {
                eprintln!("用法: wxlink export <库名> <输出绝对路径>");
                std::process::exit(2);
            }
            require_no_engine("export").and_then(|_| cmd::export::cmd_export(&args[2], &args[3]))
        }
        "selftest" => {
            let n: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3000);
            let why = args
                .iter()
                .position(|a| a == "--why")
                .and_then(|i| args.get(i + 1))
                .cloned();
            require_no_engine("selftest").and_then(|_| cmd::diag::cmd_selftest(n, why))
        }
        "read" => {
            if args.len() < 3 {
                usage();
                std::process::exit(2);
            }
            let resident_payload = args.iter().any(|a| a == "--resident-payload");
            let limit: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
            cmd::chat::cmd_read(&args[2], limit, resident_payload)
        }
        "watch" => {
            let mut secs = 10.0f64;
            let mut only: Vec<String> = Vec::new();
            let mut resident_payload = false;
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--only" && i + 1 < args.len() {
                    only = args[i + 1]
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    i += 2;
                } else if args[i] == "--resident-payload" {
                    resident_payload = true;
                    i += 1;
                } else if let Ok(v) = args[i].parse::<f64>() {
                    secs = v;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            require_no_engine("watch")
                .and_then(|_| cmd::chat::cmd_watch(secs, only, resident_payload))
        }
        "sql" => {
            if args.len() < 4 {
                usage();
                std::process::exit(2);
            }
            require_no_engine("sql").and_then(|_| cmd::system::cmd_sql(&args[2], &args[3]))
        }
        "export-chat" => cmd::export_chat::cmd_export_chat(&args[2..]),
        "archive" => archive::cmd_archive(&args[2..]).map_err(WxError::from),
        "install" => cmd::install::cmd_install(&args[2..]),
        "defender" => cmd::defender::cmd_defender(&args[2..]),
        "checksums" => cmd::checksums::cmd_checksums(&args[2..]),
        "drafts" => cmd::drafts::cmd_drafts(&args[2..]),
        other => {
            eprintln!("未知命令: {other}");
            usage();
            std::process::exit(2);
        }
    };

    if let Err(e) = r {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}

fn migrate(args: &[String]) -> Result<(), MigrationError> {
    let usage_text = "用法: wxlink migrate <旧目录>... [--data-dir <新目录>] [--apply | --verify]";
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!("{usage_text}");
        return Ok(());
    }
    let usage = || MigrationError::Other(usage_text.to_string());
    let (from, options) = args.split_at(
        args.iter()
            .position(|s| s.starts_with("--"))
            .unwrap_or(args.len()),
    );
    if from.is_empty() {
        return Err(usage());
    }
    let (options, action) = match options.split_last() {
        Some((flag, rest)) if matches!(flag.as_str(), "--apply" | "--verify") => {
            (rest, flag.as_str())
        }
        _ => (options, "preview"),
    };
    let explicit = match options {
        [] => None,
        [flag, path] if flag == "--data-dir" && !path.starts_with("--") => Some(Path::new(path)),
        _ => return Err(usage()),
    };
    let paths = RuntimePaths::resolve(explicit).map_err(MigrationError::Other)?;
    let sources: Vec<_> = from.iter().map(Path::new).collect();
    if action == "--verify" {
        let count = Migration::verify(&sources, &paths.root)?;
        println!(
            "只读复核通过：{count} 份文件与来源逐字节一致。目标：{}",
            paths.root.display()
        );
        return Ok(());
    }
    let plan = Migration::plan_many(&sources, &paths.root)?;
    println!("目标目录：{}", paths.root.display());
    for (source, relative) in plan.entries() {
        println!("  {} → {}", source.display(), relative.display());
    }
    if action == "--apply" {
        plan.copy()?;
        println!("已复制并逐字节复核。原文件保留，运行目录尚未切换。");
    } else {
        println!("仅预览。请先退出写入这些文件的程序，再加 --apply 复制。");
    }
    Ok(())
}

/// 直连 CLI（discover / send / resident …）也尊重 `bot-config.toml` 的 `inject_mode`。
///
/// 只读路径方案（`plan_for_args` 不建目录、不改全局状态）；配置文件不存在或解析失败
/// 就保持默认 LoadLibrary。环境变量 `WXLINK_INJECT_MODE` 依然优先（由 core 判定）。
#[cfg(feature = "host")]
fn apply_configured_inject_mode(args: &[String]) {
    let mut selection: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--config" | "--data-dir") => {
                if let Some(v) = args
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                {
                    selection.push(flag.to_string());
                    selection.push(v.clone());
                    i += 2;
                    continue;
                }
                i += 1;
            }
            "--use-runtime" | "--legacy-paths" => {
                selection.push(args[i].clone());
                i += 1;
            }
            _ => i += 1,
        }
    }
    let Ok(plan) = wxlink_paths::plan_for_args(&selection) else {
        return;
    };
    if let Ok(cfg) = wxlink_assistant::BotConfig::load_host(&plan.config) {
        wxlink_core::wechat::apply_config_inject_mode(&cfg.inject_mode);
    }
}

fn validate_selection_flags(args: &[String]) -> Result<Vec<String>, String> {
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" | "--config" => {
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{} 缺少路径", args[i]))?;
                filtered.extend([args[i].clone(), value.clone()]);
                i += 2;
            }
            "--use-runtime" | "--legacy-paths" => {
                filtered.push(args[i].clone());
                i += 1;
            }
            "--json" => i += 1,
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(filtered)
}

fn preview_paths(args: &[String]) -> Result<(), MigrationError> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!(
            "用法: wxlink paths [--data-dir <目录> | --use-runtime | --config <文件> | --legacy-paths] [--json]"
        );
        return Ok(());
    }
    let json = args.iter().any(|a| a == "--json");
    let filtered = validate_selection_flags(args).map_err(MigrationError::Other)?;
    let plan = wxlink_paths::plan_for_args(&filtered).map_err(MigrationError::Other)?;
    let mode = match &plan.selection {
        wxlink_paths::Selection::Runtime { mode, .. } => *mode,
        wxlink_paths::Selection::Config(_) => "config",
        wxlink_paths::Selection::Legacy => "legacy",
    };
    if json {
        let value = serde_json::json!({
            "mode": mode,
            "root": plan.data_root,
            "config": plan.config,
            "rate_config": plan.rate_limit_path(),
            "drafts": plan.state_path("drafts", None),
            "mood": plan.state_path("state", None),
            "runtime": plan.bot_runtime_path(),
            "tables": plan.table_cache_path(),
            "catalog_db": plan.catalog_db(),
            "vault_dir": plan.vault_dir(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|e| MigrationError::Other(format!("序列化路径失败: {e}")))?
        );
        return Ok(());
    }
    println!(
        "目录预览（与实际启动一致，未创建文件）：{mode}  {}",
        plan.data_root.display()
    );
    println!("配置：{}", plan.config.display());
    println!("限流配置候选：{}", plan.rate_limit_path().display());
    println!(
        "草稿与心情状态：{}",
        plan.state_path("state", None).display()
    );
    println!("默认档案库：{}", plan.catalog_db().display());
    println!("默认备份仓库：{}", plan.vault_dir().display());
    Ok(())
}

fn init_runtime(args: &[String]) -> Result<(), MigrationError> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!("用法: wxlink init [--data-dir <目录> | --use-runtime] [--json]");
        return Ok(());
    }
    let json = args.iter().any(|a| a == "--json");
    let filtered = validate_selection_flags(args).map_err(MigrationError::Other)?;
    if filtered
        .iter()
        .any(|a| a == "--config" || a == "--legacy-paths")
    {
        return Err(MigrationError::Other(
            "init 初始化数据根目录；请用 --data-dir <目录>，或不传参数使用默认数据目录（--config 请指向 init 后的 config/bot-config.toml）"
                .into(),
        ));
    }
    let plan = wxlink_paths::plan_for_args(&filtered).map_err(MigrationError::Other)?;
    let created =
        wxlink_paths::init_runtime_root(&plan.data_root).map_err(MigrationError::Other)?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "root": plan.data_root,
                "config": plan.data_root.join("config/bot-config.toml"),
                "data_dir": plan.data_root.join("data"),
                "config_created": created,
            })
        );
    } else {
        println!("运行目录已就绪：{}", plan.data_root.display());
        println!(
            "配置：{}（{}）",
            plan.data_root.join("config/bot-config.toml").display(),
            if created {
                "已创建安全默认配置，自动回复关闭"
            } else {
                "保留已有配置未改动"
            }
        );
        println!(
            "提示：确认配置后可通过 --data-dir {} 启动各组件；默认不传参数也会使用该目录。",
            plan.data_root.display()
        );
    }
    Ok(())
}

#[cfg(feature = "host")]
fn require_no_engine(cmd: &str) -> Result<(), WxError> {
    if wxlink_ipc::pipe::probe_existing() {
        return Err(WxError::Other(format!(
            "检测到 wxlink-engine 正在运行，不能在外部同时运行底层命令 {cmd}（单注入器互斥约束）—— 请先停止 engine/GUI 再试"
        )));
    }
    Ok(())
}

/// 通过命名管道把高级命令转发给正在运行的 `wxlink-engine`，避免双进程争抢微信注入权。
#[cfg(feature = "host")]
pub fn engine_call(
    op: wxlink_ipc::proto::Op,
    params: serde_json::Value,
) -> Result<serde_json::Value, WxError> {
    let pipe = wxlink_ipc::pipe::active_pipe_name();
    let mut map = params.as_object().cloned().unwrap_or_default();
    map.insert(
        wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
        serde_json::json!("cli"),
    );
    wxlink_ipc::pipe::call_once_named(
        &pipe,
        1,
        op,
        map,
        2000,
        Some(std::time::Duration::from_secs(120)),
        None,
    )
    .map_err(|e| WxError::Other(e.to_string()))
}

#[cfg(feature = "host")]
pub fn format_idle(idle: i64) -> String {
    if idle < 0 {
        "从未".to_string()
    } else if idle < 60 {
        format!("{idle}秒前")
    } else if idle < 3600 {
        format!("{}分钟前", idle / 60)
    } else if idle < 86400 {
        format!("{}小时前", idle / 3600)
    } else {
        format!("{}天前", idle / 86400)
    }
}

#[cfg(feature = "host")]
pub fn resolve_abs_out(out_path: &str) -> Result<PathBuf, WxError> {
    if Path::new(out_path).is_absolute() {
        Ok(PathBuf::from(out_path))
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| WxError::Other(format!("取当前目录失败: {e}")))?
            .join(out_path))
    }
}

#[cfg(feature = "host")]
pub fn dll_path() -> PathBuf {
    wxlink_core::service::default_payload_dll()
}

#[cfg(feature = "host")]
pub fn injector_path() -> PathBuf {
    wxlink_core::service::default_injector()
}
