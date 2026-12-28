//! `wxlink access` 子命令组与 CLI 全局访问门禁。
//!
//! 本模块刻意只用 `std` / `serde_json` / `wxlink_paths::*`，不依赖 `host` feature、
//! 不引 `toml`/`wxlink-core`/`wxlink-ipc`，保证纯离线构建与完整版行为一致。

use std::path::Path;

use serde_json::{json, Value};
use wxlink_paths::access::{
    access_audit_path, access_policy_path, bot_config_path, evaluate_loaded, load_policy,
    load_policy_default, make_audit_entry, policy_snapshot_json, policy_to_toml, read_recent_audit,
    record_access_audit, save_policy, AccessAuditEntry, AccessCapability, AccessPolicy,
    AccessPrincipal, LoadedPolicy,
};

const ACCESS_USAGE: &str = "用法:\n\
  wxlink access status [--json] [--audit N]                                查看策略与最近审计（--audit 默认 10）\n\
  wxlink access check <capability> [--principal cli|mcp|gui|other] [--json] 检查某主体某能力是否放行（放行退出 0，拒绝非零）\n\
  wxlink access enable [--yes]                                             开启访问控制总开关 enabled=true\n\
  wxlink access disable [--yes]                                            关闭访问控制总开关 enabled=false\n\
  wxlink access set <cli|mcp|gui|other> <capability> <on|off> [--yes]       显式设置某主体某能力（on/off 也接受 true/false/1/0）\n\
  wxlink access audit [--limit N] [--json]                                 查看最近审计记录（默认 20 条，不含任何正文）\n\
能力名（8 个）：read_chat, read_contacts, export_data, send_message, manage_config, change_policy, inject_ops, process_control\n\
说明：enable/disable/set 在写入前会检查本机 CLI 的 change_policy 权限；若该权限已被关闭，请按提示用本机文本编辑器手动编辑策略文件。";

const CAP_NAMES: &str = "read_chat, read_contacts, export_data, send_message, manage_config, change_policy, inject_ops, process_control";
const PRINCIPAL_NAMES: &str = "cli, mcp, gui, other";

pub fn cmd_access(args: &[String]) -> Result<(), String> {
    if args.is_empty()
        || matches!(args[0].as_str(), "-h" | "--help" | "help")
        || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("{ACCESS_USAGE}");
        return Ok(());
    }
    match args[0].as_str() {
        "status" => cmd_status(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "enable" => cmd_enable_disable(&args[1..], true),
        "disable" => cmd_enable_disable(&args[1..], false),
        "set" => cmd_set(&args[1..]),
        "audit" => cmd_audit(&args[1..]),
        other => Err(format!("未知 access 子命令 {other:?}\n{ACCESS_USAGE}")),
    }
}

fn parse_usize_flag_value(raw: &str, flag: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("{flag} 需要非负整数，收到 {raw:?}"))
}

/// `access_policy_path()` 与 `bot_config_path()` 本身会读取 `--config`/`--data-dir` 等全局选择参数，
/// 因此各子命令解析器需要识别并跳过它们，返回下一个参数下标。
fn skip_selection_flag(args: &[String], i: usize) -> Result<Option<usize>, String> {
    match args[i].as_str() {
        "--config" | "--data-dir" => {
            let ok = args
                .get(i + 1)
                .is_some_and(|v| !v.is_empty() && !v.starts_with("--"));
            if !ok {
                return Err(format!("{} 缺少路径", args[i]));
            }
            Ok(Some(i + 2))
        }
        "--use-runtime" | "--legacy-paths" => Ok(Some(i + 1)),
        _ => Ok(None),
    }
}

fn status_text(loaded: &LoadedPolicy, audit_limit: usize, allow_line: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("策略文件路径：{}\n", loaded.path.display()));
    out.push_str(&format!(
        "策略文件是否存在：{}\n",
        if loaded.exists {
            "是"
        } else {
            "否（使用内置默认策略）"
        }
    ));
    if let Some(err) = &loaded.broken_error {
        out.push_str(&format!(
            "策略文件损坏提示（安全模式生效中，非只读修复类操作将被拒绝）：{err}\n  请用本机文本编辑器修复并保存：{}\n",
            loaded.path.display()
        ));
    }
    out.push_str(&format!(
        "访问控制总开关 enabled：{}（{}）\n",
        loaded.policy.enabled,
        if loaded.policy.enabled {
            "已启用，按下方主体能力表拦截"
        } else {
            "未启用，除策略文件损坏安全模式外不做额外拦截"
        }
    ));
    out.push_str(&format!(
        "审计开关 audit_enabled：{}\n",
        loaded.policy.audit_enabled
    ));
    out.push_str(&format!("bot-config allow 摘要：{allow_line}\n\n"));

    out.push_str("4 主体 × 8 能力生效表（✓=允许，✗=拒绝；已合并默认规则）：\n");
    out.push_str("| 能力 | cli | mcp | gui | other |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for cap in AccessCapability::ALL {
        let mut row = format!("| {} ({}) |", cap.label_zh(), cap.as_str());
        for p in AccessPrincipal::ALL {
            let mark = if loaded.policy.effective(p).get(cap) {
                "✓"
            } else {
                "✗"
            };
            row.push_str(&format!(" {mark} |"));
        }
        out.push('\n');
        out.push_str(&row);
        out.push('\n');
    }
    out.push_str(
        "\n默认规则说明：某能力未显式写 true/false 时，除「放宽白名单/改策略」(change_policy) 仅 cli/gui 默认允许、mcp/other 默认禁止外，其余 7 项能力全部默认允许。\n\
         总开关与安全模式说明：enabled=false 时不做额外拦截（策略文件损坏除外）；enabled=true 时按上表生效值判定。策略文件损坏时仅 ReadChat/ReadContacts/ManageConfig 放行，其余拒绝（code=access_policy_broken）。\n",
    );

    let audit_path = access_audit_path(&loaded.path);
    out.push_str(&format!("\n审计日志路径：{}\n", audit_path.display()));
    let entries = read_recent_audit(&audit_path, audit_limit);
    out.push_str(&format!(
        "最近 {audit_limit} 条审计（实际 {} 条，按时间先后排列；只含时间/主体/能力/入口/结果/目标，不含正文）：\n",
        entries.len()
    ));
    if entries.is_empty() {
        out.push_str("  （暂无审计记录）\n");
    } else {
        for e in &entries {
            out.push_str(&format!("  {}\n", format_audit_line(e)));
        }
    }
    out
}

fn format_audit_line(e: &AccessAuditEntry) -> String {
    let result = if e.allowed {
        "允许(ok)".to_string()
    } else {
        format!("拒绝({})", e.code)
    };
    format!(
        "{}  主体={}  能力={}  入口={}  结果={}  target={}",
        e.ts, e.principal, e.capability, e.entry, result, e.target
    )
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let mut json_out = false;
    let mut audit_limit = 10usize;
    let mut i = 0;
    while i < args.len() {
        if let Some(next) = skip_selection_flag(args, i)? {
            i = next;
            continue;
        }
        match args[i].as_str() {
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--audit" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "status --audit 缺少条数 N".to_string())?;
                audit_limit = parse_usize_flag_value(raw, "--audit")?;
                i += 2;
            }
            other => {
                return Err(format!(
                    "status 未知参数 {other:?}（支持 --json / --audit N）"
                ))
            }
        }
    }

    let loaded = load_policy_default();
    let allow_line = bot_config_allow_line_at(&bot_config_path());
    if json_out {
        let mut v = policy_snapshot_json(&loaded, audit_limit);
        if let Some(obj) = v.as_object_mut() {
            obj.insert(
                "bot_config_allow_line".to_string(),
                Value::String(allow_line),
            );
            obj.insert(
                "audit_path".to_string(),
                Value::String(access_audit_path(&loaded.path).display().to_string()),
            );
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&v)
                .map_err(|e| format!("序列化策略状态 JSON 失败: {e}"))?
        );
    } else {
        print!("{}", status_text(&loaded, audit_limit, &allow_line));
    }
    Ok(())
}

/// 从 bot-config 文本中只提取 `allow = [...]` 行原文（截断 200 字符），绝不输出其它配置字段。
fn extract_allow_line(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("allow") else {
            continue;
        };
        if !rest.trim_start().starts_with('=') {
            continue;
        }
        let mut parts = vec![line.trim().to_string()];
        let mut closed = line.contains(']');
        let mut next = idx + 1;
        while !closed && next < lines.len() && next - idx <= 16 {
            let l = lines[next].trim();
            closed = l.contains(']');
            parts.push(l.to_string());
            next += 1;
        }
        let mut joined = parts.join(" ");
        if let Some(end) = joined.find(']') {
            joined.truncate(end + 1);
        }
        let mut chars = joined.chars();
        let head: String = chars.by_ref().take(200).collect();
        let out = if chars.next().is_some() {
            format!("{head}…")
        } else {
            head
        };
        return Some(out);
    }
    None
}

fn bot_config_allow_line_at(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => extract_allow_line(&text).unwrap_or_else(|| {
            "配置文件中未找到 allow 行（空 allow 默认拒绝一切发送）".to_string()
        }),
        Err(e) => format!(
            "无法读取 bot-config（{}）：{e}（allow 摘要不可用）",
            path.display()
        ),
    }
}

fn parse_check_args(args: &[String]) -> Result<(AccessCapability, AccessPrincipal, bool), String> {
    let mut cap_raw: Option<&str> = None;
    let mut principal_raw = "cli";
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(next) = skip_selection_flag(args, i)? {
            i = next;
            continue;
        }
        match args[i].as_str() {
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--principal" => {
                let v = args.get(i + 1).ok_or_else(|| {
                    "check --principal 缺少主体参数（cli/mcp/gui/other）".to_string()
                })?;
                principal_raw = v.as_str();
                i += 2;
            }
            flag if flag.starts_with('-') => {
                return Err(format!(
                    "check 未知参数 {flag:?}（支持 --principal <主体>、--json）"
                ));
            }
            pos => {
                if cap_raw.is_some() {
                    return Err(format!("check 多余的位置参数 {pos:?}"));
                }
                cap_raw = Some(pos);
                i += 1;
            }
        }
    }
    let cap_raw = cap_raw
        .ok_or_else(|| format!("check 缺少 capability 参数；8 个合法能力名：{CAP_NAMES}"))?;
    let cap = AccessCapability::parse(cap_raw).ok_or_else(|| {
        format!("不认识的权限名 {cap_raw:?}；合法的 8 个能力名：{CAP_NAMES}（也支持别名 send/export/read 等）")
    })?;
    let principal = AccessPrincipal::parse(principal_raw)
        .ok_or_else(|| format!("不认识的主体 {principal_raw:?}；合法主体：{PRINCIPAL_NAMES}"))?;
    Ok((cap, principal, json_out))
}

fn cmd_check(args: &[String]) -> Result<(), String> {
    let (cap, principal, json_out) = parse_check_args(args)?;
    let loaded = load_policy(&access_policy_path());
    let decision = evaluate_loaded(&loaded, principal, cap);
    if json_out {
        let v = json!({
            "ok": decision.allowed,
            "allowed": decision.allowed,
            "code": decision.code,
            "message": decision.message,
            "principal": principal.as_str(),
            "capability": cap.as_str(),
            "capability_label": cap.label_zh(),
            "policy_enabled": loaded.policy.enabled,
            "path": loaded.path.display().to_string(),
            "broken_error": loaded.broken_error,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| format!("序列化 check JSON 失败: {e}"))?
        );
    } else {
        println!(
            "权限检查结果：{}\n主体：{} ({})\n能力：{} ({}) —— {}\n策略路径：{}（enabled={}）\n判定码：{}\n中文原因：{}",
            if decision.allowed { "放行" } else { "拒绝" },
            principal.label_zh(),
            principal.as_str(),
            cap.label_zh(),
            cap.as_str(),
            cap.description_zh(),
            loaded.path.display(),
            loaded.policy.enabled,
            decision.code,
            decision.message
        );
    }
    if decision.allowed {
        Ok(())
    } else {
        Err(format!(
            "权限检查未通过（{}）：主体「{}」的「{}」({}) 被拒绝；原因：{}；策略路径：{}",
            decision.code,
            principal.label_zh(),
            cap.label_zh(),
            cap.as_str(),
            decision.message,
            loaded.path.display()
        ))
    }
}

fn ensure_change_policy_allowed(loaded: &LoadedPolicy) -> Result<(), String> {
    let decision = evaluate_loaded(loaded, AccessPrincipal::Cli, AccessCapability::ChangePolicy);
    if decision.allowed {
        return Ok(());
    }
    if loaded.policy.audit_enabled {
        let audit_path = access_audit_path(&loaded.path);
        record_access_audit(
            &audit_path,
            &make_audit_entry(
                AccessPrincipal::Cli,
                AccessCapability::ChangePolicy,
                "cli:access",
                "",
                &decision,
            ),
        );
    }
    Err(format!(
        "拒绝修改访问控制策略：{}\n如需调整，可用本机文本编辑器编辑 {} 手动修改后保存（保存后立即生效）。",
        decision.message,
        loaded.path.display()
    ))
}

fn ensure_policy_not_broken(loaded: &LoadedPolicy) -> Result<(), String> {
    if let Some(err) = &loaded.broken_error {
        return Err(format!(
            "访问控制策略文件当前损坏或不可读，拒绝自动修改（{err}）；请先用本机文本编辑器手动修复文件：{}",
            loaded.path.display()
        ));
    }
    Ok(())
}

fn write_policy_cas(loaded: &LoadedPolicy, policy: &AccessPolicy) -> Result<bool, String> {
    let text = policy_to_toml(policy);
    let res = save_policy(&loaded.path, &text, Some(&loaded.rev))
        .map_err(|e| format!("写入策略文件失败（{}）：{e}", loaded.path.display()))?;
    if res.conflict {
        return Err(format!(
            "保存冲突：{}。本次未写入任何改动，请重新执行命令。文件：{}",
            res.problems.join("；"),
            loaded.path.display()
        ));
    }
    if !res.ok || !res.valid || !res.saved {
        return Err(format!(
            "策略保存失败（valid={}，saved={}）：{}；文件：{}",
            res.valid,
            res.saved,
            res.problems.join("；"),
            loaded.path.display()
        ));
    }
    Ok(res.unchanged)
}

fn set_policy_enabled_at(policy_path: &Path, enabled: bool) -> Result<String, String> {
    let loaded = load_policy(policy_path);
    ensure_policy_not_broken(&loaded)?;
    ensure_change_policy_allowed(&loaded)?;

    let policy = AccessPolicy {
        enabled,
        ..loaded.policy.clone()
    };
    let unchanged = write_policy_cas(&loaded, &policy)?;
    Ok(format!(
        "已执行 {}（--yes 非交互可直接执行），动作已完成：enabled={}（{}），策略文件：{}{}",
        if enabled { "enable" } else { "disable" },
        policy.enabled,
        if policy.enabled {
            "访问控制已启用"
        } else {
            "访问控制总开关已关闭，不做额外拦截"
        },
        loaded.path.display(),
        if unchanged {
            "（内容原本已是目标状态）"
        } else {
            ""
        }
    ))
}

fn cmd_enable_disable(args: &[String], enabled: bool) -> Result<(), String> {
    let mut i = 0;
    while i < args.len() {
        if let Some(next) = skip_selection_flag(args, i)? {
            i = next;
            continue;
        }
        if args[i] != "--yes" {
            return Err(format!(
                "{} 未知参数 {:?}（仅支持可选 --yes）",
                if enabled { "enable" } else { "disable" },
                args[i]
            ));
        }
        i += 1;
    }
    let msg = set_policy_enabled_at(&access_policy_path(), enabled)?;
    println!("{msg}");
    Ok(())
}

fn parse_on_off(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn set_subject_cap_at(
    policy_path: &Path,
    principal: AccessPrincipal,
    cap: AccessCapability,
    val: bool,
) -> Result<String, String> {
    let loaded = load_policy(policy_path);
    ensure_policy_not_broken(&loaded)?;
    ensure_change_policy_allowed(&loaded)?;

    let mut policy = loaded.policy.clone();
    policy.subject_mut(principal).set(cap, Some(val));
    let effective = policy.effective(principal).get(cap);
    write_policy_cas(&loaded, &policy)?;
    Ok(format!(
        "已更新策略：主体 {} ({}) 的「{}」({}) 显式设为 {}，生效值 = {}。\n当前策略总开关 enabled={}{}；策略文件：{}",
        principal.label_zh(),
        principal.as_str(),
        cap.label_zh(),
        cap.as_str(),
        val,
        effective,
        policy.enabled,
        if policy.enabled {
            ""
        } else {
            "（enabled=false 时暂不拦截，开启后按上述生效值执行）"
        },
        loaded.path.display()
    ))
}

fn cmd_set(args: &[String]) -> Result<(), String> {
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(next) = skip_selection_flag(args, i)? {
            i = next;
            continue;
        }
        let a = args[i].as_str();
        i += 1;
        if a == "--yes" {
            continue;
        }
        if a.starts_with("--") {
            return Err(format!("set 未知参数 {a:?}（仅支持可选 --yes）"));
        }
        positionals.push(a);
    }
    if positionals.len() != 3 {
        return Err(format!(
            "set 需要且仅需要 3 个位置参数 <principal> <capability> <on|off>，收到 {} 个。\n用法: wxlink access set <cli|mcp|gui|other> <capability> <on|off> [--yes]",
            positionals.len()
        ));
    }
    let principal = AccessPrincipal::parse(positionals[0]).ok_or_else(|| {
        format!(
            "不认识的主体 {:?}；合法主体：{PRINCIPAL_NAMES}",
            positionals[0]
        )
    })?;
    let cap = AccessCapability::parse(positionals[1]).ok_or_else(|| {
        format!(
            "不认识的权限名 {:?}；合法的 8 个能力名：{CAP_NAMES}",
            positionals[1]
        )
    })?;
    let val = parse_on_off(positionals[2]).ok_or_else(|| {
        format!(
            "开关值必须是 on/off（或 true/false/1/0），收到 {:?}",
            positionals[2]
        )
    })?;
    let msg = set_subject_cap_at(&access_policy_path(), principal, cap, val)?;
    println!("{msg}");
    Ok(())
}

fn cmd_audit(args: &[String]) -> Result<(), String> {
    let mut limit = 20usize;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(next) = skip_selection_flag(args, i)? {
            i = next;
            continue;
        }
        match args[i].as_str() {
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--limit" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "audit --limit 缺少条数 N".to_string())?;
                limit = parse_usize_flag_value(raw, "--limit")?;
                i += 2;
            }
            other => {
                return Err(format!(
                    "audit 未知参数 {other:?}（支持 --limit N、--json）"
                ))
            }
        }
    }
    let loaded = load_policy(&access_policy_path());
    let audit_path = access_audit_path(&loaded.path);
    let entries = read_recent_audit(&audit_path, limit);
    if json_out {
        let v = json!({
            "ok": true,
            "audit_path": audit_path.display().to_string(),
            "count": entries.len(),
            "entries": entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| format!("序列化审计 JSON 失败: {e}"))?
        );
    } else {
        println!(
            "审计日志路径：{}\n最近 {limit} 条（实际 {} 条，按时间先后排列，不含任何正文）：",
            audit_path.display(),
            entries.len()
        );
        if entries.is_empty() {
            println!("  （暂无审计记录）");
        } else {
            for e in &entries {
                println!("  {}", format_audit_line(e));
            }
        }
    }
    Ok(())
}

/// 提取 `args[1..]` 里的位置参数（跳过 `--xxx` 选项；`value_flags` 中的选项连同下一个取值一起跳过）。
fn positional_args<'a>(args: &'a [String], value_flags: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(a);
        i += 1;
    }
    out
}

/// 判定 CLI 一级子命令所需的访问能力；`None` 表示豁免访问门禁。
///
/// 约定：`args` 为**去掉程序名之后**的参数切片（与 `std::env::args().skip(1)` 一致），
/// `args[0]` 是一级子命令，`args[1]` 是二级子命令或第一个子参数。
/// 未列出的未知一级子命令保守归 `ManageConfig`，绝不默认放行写命令。
pub fn required_capability_for_args(args: &[String]) -> Option<AccessCapability> {
    use AccessCapability as C;
    let first = args.first().map(String::as_str)?;
    if matches!(
        first,
        "-h" | "--help"
            | "help"
            | "access"
            | "status"
            | "doctor"
            | "paths"
            | "ratelimit"
            | "checksums"
            | "modules"
    ) {
        return None;
    }
    // 仅对确实在执行前拦截帮助参数并退出的子命令豁免 help，防止不支持 --help 的子命令借 --help 绕过访问门禁。
    let wants_help_any = args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"));
    let second = args.get(1).map(String::as_str);
    if wants_help_any
        && matches!(
            first,
            "send"
                | "migrate"
                | "init"
                | "paths"
                | "export-chat"
                | "install"
                | "dbbackup"
                | "vault"
                | "adapt"
                | "checksums"
                | "doctor"
                | "access"
                | "catalog"
        )
    {
        return None;
    }
    if matches!(second, Some("-h" | "--help" | "help"))
        && matches!(
            first,
            "archive" | "uia" | "recall-guard" | "engine" | "dbbackup" | "vault" | "catalog"
        )
    {
        return None;
    }

    match first {
        // dry_run=true 纯预检由白名单把关，豁免 send_message（与 engine access_guard 对齐）。
        "send" => {
            if args.iter().any(|a| a == "--dry-run") {
                None
            } else {
                Some(C::SendMessage)
            }
        }
        "read" | "sessions" | "watch" => Some(C::ReadChat),
        // CLI 当前无顶层 search 子命令（搜索在 archive search / uia search 下）；防御性把 search 归为搜联系人。
        "search" | "tables" | "discover" | "types" => Some(C::ReadContacts),
        "vault" => match args.get(1).map(String::as_str) {
            None => None,
            Some("recalls") => Some(C::ReadChat),
            // decrypt-moment 解密媒体落盘、recall-sync 写撤回归档库，均归 ExportData。
            Some("decrypt-moment" | "recall-sync") => Some(C::ExportData),
            // list-dbs / contacts / moments / favorites / group-members 及未知 vault 子命令默认按读通讯录处理。
            _ => Some(C::ReadContacts),
        },
        // dbbackup 统一按 ExportData（默认开启不扰民）；migrate 的 --apply 落盘复制同样归 ExportData。
        "backup" | "pull" | "export-chat" | "decrypt" | "export" | "dbbackup" | "migrate" => {
            Some(C::ExportData)
        }
        "archive" => match args.get(1).map(String::as_str) {
            None => None,
            Some("pack" | "unpack") => Some(C::ExportData),
            // list / check / info / search / timeline 只读查询；分不清的子命令默认只读优先。
            _ => Some(C::ReadChat),
        },
        "catalog" => {
            let pos = positional_args(args, &["--data-dir", "--config"]);
            match pos.first().copied() {
                None => None,
                Some("init" | "ingest" | "import" | "auto" | "site" | "gc-attachments") => {
                    Some(C::ExportData)
                }
                // chats / conversations / list / rules 为读查询；分不清的子命令默认 ReadChat。
                _ => Some(C::ReadChat),
            }
        }
        "sql" | "selftest" | "key" | "resident" | "recall-guard" | "scan" | "adapt" => {
            Some(C::InjectOps)
        }
        "uia" => match args.get(1).map(String::as_str) {
            None => None,
            Some("status" | "chats" | "read" | "messages" | "conversations") => Some(C::ReadChat),
            // send/draft/clear 写草稿或发送；open/search 会切换桌面当前会话有外部副作用，同归 SendMessage。
            _ => Some(C::SendMessage),
        },
        "drafts" => match positional_args(args, &["--data-dir", "--config"])
            .first()
            .copied()
        {
            Some("approve") => Some(C::SendMessage),
            // list（含无参默认 list）/ reject 与 proto.rs 的 BotDrafts/BotReject 一致归 ManageConfig。
            _ => Some(C::ManageConfig),
        },
        // engine 当前仅实现 stop（无参报用法错误）；stop/start 等本地后台进程生命周期统一归 ProcessControl。
        "engine" | "install" | "defender" => Some(C::ProcessControl),
        "init" => Some(C::ManageConfig),
        _ => Some(C::ManageConfig),
    }
}

/// CLI 全局访问门禁入口（两个 `main` 分发前调用，`args` 为去掉程序名后的参数切片）。
pub fn enforce_cli_command(args: &[String]) -> Result<(), String> {
    let loaded = load_policy(&access_policy_path());
    let audit_path = access_audit_path(&loaded.path);
    enforce_loaded_for_args(&loaded, &audit_path, args)
}

fn cli_audit_target(args: &[String]) -> String {
    let Some(sub) = args.first().map(String::as_str) else {
        return String::new();
    };
    if !matches!(sub, "send" | "read" | "backup") {
        // sql/query/搜索词/草稿正文绝不进审计 target，宁可留空也不泄露内容。
        return String::new();
    }
    let mut skip_next = false;
    for a in &args[1..] {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(a.as_str(), "--data-dir" | "--config") {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        return a.chars().take(128).collect();
    }
    String::new()
}

fn enforce_loaded_for_args(
    loaded: &LoadedPolicy,
    audit_path: &Path,
    args: &[String],
) -> Result<(), String> {
    let Some(cap) = required_capability_for_args(args) else {
        return Ok(());
    };
    let principal = AccessPrincipal::Cli;
    let decision = evaluate_loaded(loaded, principal, cap);
    let entry_name = format!("cli:{}", args.first().map(String::as_str).unwrap_or(""));
    let target = cli_audit_target(args);

    if !decision.allowed {
        eprintln!(
            "访问控制已拦截（{}）：{} 的「{}」权限为关闭状态。原因：{}",
            decision.code,
            principal.label_zh(),
            cap.label_zh(),
            decision.message
        );
        if loaded.policy.audit_enabled {
            record_access_audit(
                audit_path,
                &make_audit_entry(
                    principal,
                    cap,
                    entry_name.as_str(),
                    target.as_str(),
                    &decision,
                ),
            );
        }
        return Err(format!(
            "访问控制已拦截（能力 {}「{}」，错误码 {}）：{}。策略文件：{}",
            cap.as_str(),
            cap.label_zh(),
            decision.code,
            decision.message,
            loaded.path.display()
        ));
    }

    if loaded.policy.enabled && loaded.policy.audit_enabled {
        record_access_audit(
            audit_path,
            &make_audit_entry(
                principal,
                cap,
                entry_name.as_str(),
                target.as_str(),
                &decision,
            ),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wxlink_paths::access::{policy_rev, ACCESS_DENIED_CODE, POLICY_BROKEN_CODE};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wxlink-access-unit-{tag}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn policy_path(&self) -> PathBuf {
            self.0.join("access-policy.toml")
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn loaded_from_policy(path: &Path, policy: &AccessPolicy) -> LoadedPolicy {
        let text = policy_to_toml(policy);
        LoadedPolicy {
            path: path.to_path_buf(),
            exists: true,
            policy: policy.clone(),
            broken_error: None,
            rev: policy_rev(&text),
            raw_text: text,
        }
    }

    #[test]
    fn required_capability_exemptions_and_help() {
        let exempt_cases: Vec<Vec<String>> = vec![
            vec![],
            strings(&["-h"]),
            strings(&["--help"]),
            strings(&["help"]),
            strings(&["access"]),
            strings(&["access", "enable"]),
            strings(&["access", "set", "cli", "send_message", "off"]),
            strings(&["status"]),
            strings(&["doctor"]),
            strings(&["doctor", "--paths-only"]),
            strings(&["paths", "--json"]),
            strings(&["ratelimit"]),
            strings(&["checksums"]),
            strings(&["modules"]),
            strings(&["send", "--dry-run", "wxid_a", "秘密正文"]),
            strings(&["send", "wxid_a", "秘密正文", "--dry-run"]),
            strings(&["send", "--help"]),
            strings(&["vault", "contacts", "--help"]),
            strings(&["catalog", "import", "--help"]),
            strings(&["vault", "help"]),
            strings(&["vault"]),
            strings(&["archive"]),
            strings(&["uia"]),
            strings(&["catalog"]),
        ];
        for c in exempt_cases {
            assert_eq!(
                required_capability_for_args(&c),
                None,
                "期望豁免门禁：{c:?}"
            );
        }
        // 不拦截 --help/-h 的子命令绝不能借帮助参数绕过访问门禁。
        let non_exempt_help = vec![
            (strings(&["sql", "--help"]), AccessCapability::InjectOps),
            (
                strings(&["sql", "msg.db", "SELECT 1", "--help"]),
                AccessCapability::InjectOps,
            ),
            (strings(&["sessions", "--help"]), AccessCapability::ReadChat),
            (
                strings(&["read", "wxid_a", "-h"]),
                AccessCapability::ReadChat,
            ),
            (
                strings(&["drafts", "approve", "1", "--help"]),
                AccessCapability::SendMessage,
            ),
            (
                strings(&["export", "msg.db", "out.db", "--help"]),
                AccessCapability::ExportData,
            ),
        ];
        for (c, expected) in non_exempt_help {
            assert_eq!(
                required_capability_for_args(&c),
                Some(expected),
                "不支持 help 的子命令加 --help/-h 不得绕过门禁：{c:?}"
            );
        }
    }

    #[test]
    fn every_documented_top_level_subcommand_has_explicit_mapping() {
        use AccessCapability as C;
        // 与 main.rs 两个入口的全部一级子命令字面量一一对应（含 access）。
        let documented: Vec<(&str, Option<C>)> = vec![
            ("access", None),
            ("adapt", Some(C::InjectOps)),
            ("archive", None),
            ("backup", Some(C::ExportData)),
            ("catalog", None),
            ("checksums", None),
            ("dbbackup", Some(C::ExportData)),
            ("decrypt", Some(C::ExportData)),
            ("defender", Some(C::ProcessControl)),
            ("discover", Some(C::ReadContacts)),
            ("doctor", None),
            ("drafts", Some(C::ManageConfig)),
            ("engine", Some(C::ProcessControl)),
            ("export", Some(C::ExportData)),
            ("export-chat", Some(C::ExportData)),
            ("init", Some(C::ManageConfig)),
            ("install", Some(C::ProcessControl)),
            ("key", Some(C::InjectOps)),
            ("migrate", Some(C::ExportData)),
            ("modules", None),
            ("paths", None),
            ("pull", Some(C::ExportData)),
            ("ratelimit", None),
            ("read", Some(C::ReadChat)),
            ("recall-guard", Some(C::InjectOps)),
            ("resident", Some(C::InjectOps)),
            ("scan", Some(C::InjectOps)),
            ("selftest", Some(C::InjectOps)),
            ("send", Some(C::SendMessage)),
            ("sessions", Some(C::ReadChat)),
            ("sql", Some(C::InjectOps)),
            ("status", None),
            ("tables", Some(C::ReadContacts)),
            ("types", Some(C::ReadContacts)),
            ("uia", None),
            ("vault", None),
            ("watch", Some(C::ReadChat)),
        ];
        assert_eq!(documented.len(), 37);
        for (cmd, expected) in documented {
            assert_eq!(
                required_capability_for_args(&strings(&[cmd])),
                expected,
                "裸一级子命令 {cmd} 的分类不符合预期"
            );
        }
    }

    #[test]
    fn subcommand_level_mappings_and_unknown_fallback() {
        use AccessCapability as C;
        let cases: Vec<(Vec<&str>, Option<C>)> = vec![
            (vec!["read", "wxid_a"], Some(C::ReadChat)),
            (vec!["sessions"], Some(C::ReadChat)),
            (vec!["watch", "5"], Some(C::ReadChat)),
            (vec!["search", "张三"], Some(C::ReadContacts)),
            (vec!["tables", "contact.db"], Some(C::ReadContacts)),
            (vec!["discover"], Some(C::ReadContacts)),
            (vec!["types"], Some(C::ReadContacts)),
            (vec!["vault", "list-dbs"], Some(C::ReadContacts)),
            (vec!["vault", "contacts"], Some(C::ReadContacts)),
            (vec!["vault", "moments"], Some(C::ReadContacts)),
            (vec!["vault", "favorites"], Some(C::ReadContacts)),
            (vec!["vault", "group-members"], Some(C::ReadContacts)),
            (vec!["vault", "recalls"], Some(C::ReadChat)),
            (vec!["vault", "decrypt-moment"], Some(C::ExportData)),
            (vec!["vault", "recall-sync"], Some(C::ExportData)),
            (vec!["vault", "unknown-vault-sub"], Some(C::ReadContacts)),
            (vec!["archive", "list"], Some(C::ReadChat)),
            (vec!["archive", "check"], Some(C::ReadChat)),
            (vec!["archive", "info"], Some(C::ReadChat)),
            (vec!["archive", "search"], Some(C::ReadChat)),
            (vec!["archive", "pack"], Some(C::ExportData)),
            (vec!["archive", "unpack"], Some(C::ExportData)),
            (vec!["catalog", "list"], Some(C::ReadChat)),
            (vec!["catalog", "conversations"], Some(C::ReadChat)),
            (vec!["catalog", "chats"], Some(C::ReadChat)),
            (vec!["catalog", "rules"], Some(C::ReadChat)),
            (
                vec!["catalog", "--data-dir", "D", "list"],
                Some(C::ReadChat),
            ),
            (
                vec!["catalog", "--data-dir", "D", "import", "f"],
                Some(C::ExportData),
            ),
            (vec!["catalog", "init"], Some(C::ExportData)),
            (vec!["catalog", "ingest"], Some(C::ExportData)),
            (vec!["catalog", "auto"], Some(C::ExportData)),
            (vec!["catalog", "site"], Some(C::ExportData)),
            (vec!["catalog", "gc-attachments"], Some(C::ExportData)),
            (vec!["catalog", "future-sub"], Some(C::ReadChat)),
            (vec!["sql", "message_0.db", "SELECT 1"], Some(C::InjectOps)),
            (vec!["selftest"], Some(C::InjectOps)),
            (vec!["key"], Some(C::InjectOps)),
            (vec!["resident", "on"], Some(C::InjectOps)),
            (vec!["recall-guard", "on"], Some(C::InjectOps)),
            (vec!["scan", "dll", "0x1"], Some(C::InjectOps)),
            (vec!["adapt"], Some(C::InjectOps)),
            (vec!["uia", "status"], Some(C::ReadChat)),
            (vec!["uia", "chats"], Some(C::ReadChat)),
            (vec!["uia", "read"], Some(C::ReadChat)),
            (vec!["uia", "conversations"], Some(C::ReadChat)),
            (vec!["uia", "messages"], Some(C::ReadChat)),
            (vec!["uia", "send"], Some(C::SendMessage)),
            (vec!["uia", "draft"], Some(C::SendMessage)),
            (vec!["uia", "clear"], Some(C::SendMessage)),
            (vec!["uia", "open"], Some(C::SendMessage)),
            (vec!["uia", "search"], Some(C::SendMessage)),
            (vec!["engine", "stop"], Some(C::ProcessControl)),
            (vec!["engine", "start"], Some(C::ProcessControl)),
            (vec!["defender"], Some(C::ProcessControl)),
            (vec!["install"], Some(C::ProcessControl)),
            (vec!["init"], Some(C::ManageConfig)),
            (vec!["drafts"], Some(C::ManageConfig)),
            (vec!["drafts", "list"], Some(C::ManageConfig)),
            (vec!["drafts", "reject", "1"], Some(C::ManageConfig)),
            (vec!["drafts", "approve", "1"], Some(C::SendMessage)),
            (vec!["dbbackup", "list"], Some(C::ExportData)),
            (vec!["migrate", "old"], Some(C::ExportData)),
            // 漏网未知一级子命令保守归 ManageConfig，绝不静默放行。
            (vec!["totally_unknown_cmd", "x"], Some(C::ManageConfig)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                required_capability_for_args(&strings(&input)),
                expected,
                "子命令映射不符：{input:?}"
            );
        }
    }

    #[test]
    fn cli_audit_target_never_leaks_body_query_or_sql() {
        assert_eq!(
            cli_audit_target(&strings(&[
                "send",
                "wxid_target",
                "SECRET_BODY",
                "--dry-run"
            ])),
            "wxid_target"
        );
        assert_eq!(
            cli_audit_target(&strings(&[
                "send",
                "--data-dir",
                "D:\\somewhere",
                "--dry-run",
                "wxid_after_flag",
                "SECRET_BODY",
            ])),
            "wxid_after_flag"
        );
        assert_eq!(
            cli_audit_target(&strings(&["sql", "message_0.db", "SELECT secret FROM t"])),
            ""
        );
        assert_eq!(
            cli_audit_target(&strings(&["archive", "search", "秘密关键词"])),
            ""
        );
        assert_eq!(cli_audit_target(&strings(&["uia", "send", "正文"])), "");
        let long_target = "w".repeat(300);
        assert_eq!(
            cli_audit_target(&strings(&["read", &long_target]))
                .chars()
                .count(),
            128
        );
    }

    #[test]
    fn enforce_loaded_gates_denials_and_records_only_expected_audits() {
        let dir = TempDirGuard::new("enforce");
        let policy_path = dir.policy_path();
        let audit_path = dir.0.join("access-audit.jsonl");

        let mut sub = wxlink_paths::access::SubjectPolicy::default();
        sub.set(AccessCapability::SendMessage, Some(false));
        sub.set(AccessCapability::ReadChat, Some(false));
        let policy = AccessPolicy {
            enabled: true,
            cli: sub,
            ..AccessPolicy::default()
        };
        let loaded = loaded_from_policy(&policy_path, &policy);

        // send 被拒：正文绝不进审计，target 截断记录 wxid。
        let err = enforce_loaded_for_args(
            &loaded,
            &audit_path,
            &strings(&["send", "wxid_victim", "TOP_SECRET_BODY_MARKER"]),
        )
        .unwrap_err();
        assert!(err.contains("访问控制已拦截"), "{err}");
        assert!(audit_path.exists());

        // dry-run 豁免：不拦截、不新增审计。
        assert!(enforce_loaded_for_args(
            &loaded,
            &audit_path,
            &strings(&["send", "wxid_victim", "TOP_SECRET_BODY_MARKER", "--dry-run"])
        )
        .is_ok());

        // sql 被拒（inject_ops 未显式 false 时默认允许，先把 inject_ops 也关掉）。
        let mut policy2 = policy.clone();
        policy2
            .subject_mut(AccessPrincipal::Cli)
            .set(AccessCapability::InjectOps, Some(false));
        let loaded2 = loaded_from_policy(&policy_path, &policy2);
        assert!(enforce_loaded_for_args(
            &loaded2,
            &audit_path,
            &strings(&[
                "sql",
                "message_0.db",
                "SELECT SECRET_SQL_MARKER FROM message"
            ])
        )
        .is_err());

        let audit_raw = std::fs::read_to_string(&audit_path).unwrap();
        assert!(!audit_raw.contains("TOP_SECRET_BODY_MARKER"));
        assert!(!audit_raw.contains("SECRET_SQL_MARKER"));
        let entries = read_recent_audit(&audit_path, 10);
        assert_eq!(entries.len(), 2);
        assert!(!entries[0].allowed);
        assert_eq!(entries[0].code, ACCESS_DENIED_CODE);
        assert_eq!(entries[0].entry, "cli:send");
        assert_eq!(entries[0].target, "wxid_victim");
        assert_eq!(entries[1].entry, "cli:sql");
        assert_eq!(entries[1].target, "");

        // 策略 enabled=false 时默认放行且不记允许审计。
        let disabled_policy = AccessPolicy::default();
        let loaded_off = loaded_from_policy(&policy_path, &disabled_policy);
        let audit2 = dir.0.join("audit-off.jsonl");
        assert!(enforce_loaded_for_args(
            &loaded_off,
            &audit2,
            &strings(&["send", "wxid_victim", "hi"])
        )
        .is_ok());
        assert!(!audit2.exists());

        // 策略 enabled=true 且放行：记一条 allowed 审计；audit_enabled=false 则不记。
        let mut allow_sub = wxlink_paths::access::SubjectPolicy::default();
        allow_sub.set(AccessCapability::SendMessage, Some(true));
        let allow_policy = AccessPolicy {
            enabled: true,
            cli: allow_sub,
            ..AccessPolicy::default()
        };
        let loaded_allow = loaded_from_policy(&policy_path, &allow_policy);
        let audit3 = dir.0.join("audit-allow.jsonl");
        assert!(enforce_loaded_for_args(
            &loaded_allow,
            &audit3,
            &strings(&["send", "wxid_ok", "hi"])
        )
        .is_ok());
        assert_eq!(read_recent_audit(&audit3, 10).len(), 1);
        assert!(read_recent_audit(&audit3, 10)[0].allowed);

        let audit_off = AccessPolicy {
            enabled: true,
            audit_enabled: false,
            cli: allow_policy.cli.clone(),
            ..AccessPolicy::default()
        };
        let loaded_audit_off = loaded_from_policy(&policy_path, &audit_off);
        let audit4 = dir.0.join("audit-disabled.jsonl");
        assert!(enforce_loaded_for_args(
            &loaded_audit_off,
            &audit4,
            &strings(&["send", "wxid_ok", "hi"])
        )
        .is_ok());
        assert!(!audit4.exists());
        // 拒绝时 audit_enabled=false 同样不写审计。
        assert!(enforce_loaded_for_args(
            &loaded_audit_off,
            &audit4,
            &strings(&["send", "wxid_ok", "hi"])
        )
        .is_ok());
        let mut deny_no_audit = audit_off;
        deny_no_audit
            .subject_mut(AccessPrincipal::Cli)
            .set(AccessCapability::SendMessage, Some(false));
        let loaded_deny_na = loaded_from_policy(&policy_path, &deny_no_audit);
        assert!(enforce_loaded_for_args(
            &loaded_deny_na,
            &audit4,
            &strings(&["send", "wxid_ok", "hi"])
        )
        .is_err());
        assert!(!audit4.exists());

        // 策略损坏：send 拒绝（code=access_policy_broken），read_chat 临时放行。
        let broken_loaded = LoadedPolicy {
            path: policy_path.clone(),
            exists: true,
            policy: AccessPolicy::default(),
            broken_error: Some("bad toml".into()),
            raw_text: "bad".into(),
            rev: String::new(),
        };
        let err_broken = enforce_loaded_for_args(
            &broken_loaded,
            &audit_path,
            &strings(&["send", "wxid_x", "hi"]),
        )
        .unwrap_err();
        assert!(err_broken.contains(POLICY_BROKEN_CODE), "{err_broken}");
        assert!(enforce_loaded_for_args(
            &broken_loaded,
            &audit_path,
            &strings(&["read", "wxid_x"])
        )
        .is_ok());
    }

    #[test]
    fn enable_disable_set_check_lifecycle_and_self_protection_on_temp_files() {
        let dir = TempDirGuard::new("lifecycle");
        let policy_path = dir.policy_path();

        // 初始不存在 -> enable 成功
        let msg = set_policy_enabled_at(&policy_path, true).unwrap();
        assert!(msg.contains("enabled=true"), "{msg}");
        assert!(msg.contains(policy_path.to_str().unwrap()));
        let loaded = load_policy(&policy_path);
        assert!(loaded.policy.enabled);
        assert!(loaded.exists);
        assert!(loaded.broken_error.is_none());
        assert!(loaded.raw_text.contains("# WxLink 访问控制策略"));

        // set 允许时修改 mcp.send_message=off
        let msg = set_subject_cap_at(
            &policy_path,
            AccessPrincipal::Mcp,
            AccessCapability::SendMessage,
            false,
        )
        .unwrap();
        assert!(msg.contains("生效值 = false"), "{msg}");
        let loaded = load_policy(&policy_path);
        assert_eq!(loaded.policy.mcp.send_message, Some(false));
        assert!(!loaded
            .policy
            .effective(AccessPrincipal::Mcp)
            .get(AccessCapability::SendMessage));

        // 用 CLI 关闭自己的 change_policy（默认 cli change_policy=true，允许改）
        set_subject_cap_at(
            &policy_path,
            AccessPrincipal::Cli,
            AccessCapability::ChangePolicy,
            false,
        )
        .unwrap();

        // 之后 set / disable / enable 全部被拒，文件不变，审计记录拒绝
        let before_text = std::fs::read_to_string(&policy_path).unwrap();
        let audit_path = access_audit_path(&policy_path);
        let before_audits = read_recent_audit(&audit_path, 100).len();

        let err_set = set_subject_cap_at(
            &policy_path,
            AccessPrincipal::Mcp,
            AccessCapability::SendMessage,
            true,
        )
        .unwrap_err();
        assert!(err_set.contains("可用本机文本编辑器编辑"), "{err_set}");
        assert!(err_set.contains(policy_path.to_str().unwrap()));

        let err_disable = set_policy_enabled_at(&policy_path, false).unwrap_err();
        assert!(
            err_disable.contains("可用本机文本编辑器编辑"),
            "{err_disable}"
        );
        let err_enable = set_policy_enabled_at(&policy_path, true).unwrap_err();
        assert!(
            err_enable.contains("可用本机文本编辑器编辑"),
            "{err_enable}"
        );

        assert_eq!(
            std::fs::read_to_string(&policy_path).unwrap(),
            before_text,
            "权限拒绝时绝不能写策略文件"
        );
        let audits = read_recent_audit(&audit_path, 100);
        assert_eq!(audits.len(), before_audits + 3);
        for a in &audits[before_audits..] {
            assert!(!a.allowed);
            assert_eq!(a.entry, "cli:access");
            assert_eq!(a.target, "");
            assert_eq!(a.capability, "change_policy");
            assert_eq!(a.principal, "cli");
        }

        // 损坏文件拒绝修改且不覆盖原文
        std::fs::write(&policy_path, "enabled = \"not_bool\"\n").unwrap();
        let err_broken = set_policy_enabled_at(&policy_path, false).unwrap_err();
        assert!(err_broken.contains("手动修复"), "{err_broken}");
        assert_eq!(
            std::fs::read_to_string(&policy_path).unwrap(),
            "enabled = \"not_bool\"\n"
        );
        let broken_loaded = load_policy(&policy_path);
        assert!(broken_loaded.broken_error.is_some());
        let st = status_text(&broken_loaded, 5, "allow = []");
        assert!(st.contains("策略文件损坏"), "{st}");
    }

    #[test]
    fn parse_check_set_and_allow_summary_validation() {
        let (cap, principal, json_out) =
            parse_check_args(&strings(&["send", "--principal", "mcp", "--json"])).unwrap();
        assert_eq!(cap, AccessCapability::SendMessage);
        assert_eq!(principal, AccessPrincipal::Mcp);
        assert!(json_out);

        let err_cap = parse_check_args(&strings(&["nonsense_cap"])).unwrap_err();
        for name in CAP_NAMES.split(", ") {
            assert!(err_cap.contains(name), "错误提示缺少 {name}: {err_cap}");
        }
        let err_p = parse_check_args(&strings(&["read_chat", "--principal", "root"])).unwrap_err();
        for name in PRINCIPAL_NAMES.split(", ") {
            assert!(err_p.contains(name), "错误提示缺少 {name}: {err_p}");
        }
        assert!(parse_check_args(&strings(&["read_chat", "extra"])).is_err());
        assert!(parse_check_args(&strings(&[])).is_err());

        assert_eq!(parse_on_off("on"), Some(true));
        assert_eq!(parse_on_off("TRUE"), Some(true));
        assert_eq!(parse_on_off("1"), Some(true));
        assert_eq!(parse_on_off("off"), Some(false));
        assert_eq!(parse_on_off("false"), Some(false));
        assert_eq!(parse_on_off("0"), Some(false));
        assert_eq!(parse_on_off("yes"), None);

        let long_wxid = "wxid_".to_string() + &"a".repeat(300);
        let cfg_text = format!(
            "targets = []\nallow = [\n  \"{long_wxid}\",\n  \"wxid_b\",\n] # trailing comment\n"
        );
        let line = extract_allow_line(&cfg_text).unwrap();
        assert!(line.starts_with("allow = ["), "{line}");
        assert!(
            line.chars().count() <= 201,
            "截断 200 字符（含省略号）: {line}"
        );
        assert!(extract_allow_line("disallow = [\"x\"]").is_none());
        assert!(extract_allow_line("allow_extra = [\"x\"]").is_none());

        let dir = TempDirGuard::new("allow-summary");
        let bot_cfg = dir.0.join("bot-config.toml");
        std::fs::write(&bot_cfg, "targets = []\nallow = [\"wxid_ok\"]\n").unwrap();
        assert_eq!(bot_config_allow_line_at(&bot_cfg), "allow = [\"wxid_ok\"]");
        let missing_summary = bot_config_allow_line_at(&dir.0.join("missing.toml"));
        assert!(missing_summary.contains("无法读取 bot-config"));
    }

    #[test]
    fn cmd_access_help_and_bad_subcommand_work_offline_without_disk() {
        assert!(cmd_access(&[]).is_ok());
        assert!(cmd_access(&strings(&["--help"])).is_ok());
        assert!(cmd_access(&strings(&["set", "--help"])).is_ok());
        assert!(cmd_access(&strings(&["bogus"])).is_err());
        assert!(cmd_access(&strings(&["status", "--bogus"])).is_err());
        assert!(cmd_access(&strings(&["enable", "--bogus"])).is_err());
        assert!(cmd_access(&strings(&["audit", "--limit", "abc"])).is_err());
        assert!(cmd_access(&strings(&["set", "badp", "read_chat", "on"])).is_err());
        assert!(cmd_access(&strings(&["set", "cli", "badc", "on"])).is_err());
        assert!(cmd_access(&strings(&["set", "cli", "read_chat", "maybe"])).is_err());
    }
}
