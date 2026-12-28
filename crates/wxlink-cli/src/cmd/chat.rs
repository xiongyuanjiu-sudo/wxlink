use std::path::Path;

use wxlink_core::ratelimit::RateLimit;
use wxlink_core::service::{default_rate_limit_path, Config, Service};
use wxlink_core::watch;
use wxlink_core::WxError;

pub const SEND_USAGE: &str = "用法: wxlink send <wxid> <文本> [--dry-run]  发消息（--dry-run 只做目标解析与白名单预检，不发送）";

/// 解析 `send` 子命令参数（`args` 为 `send` 之后的切片）：`--dry-run` 可放任意位置，未知 `--xxx` 或位置参数个数不符报错。
pub fn parse_send_args(args: &[String]) -> Result<(String, String, bool), String> {
    let mut dry_run = false;
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            flag @ ("--config" | "--data-dir") => {
                let ok = args
                    .get(i + 1)
                    .is_some_and(|v| !v.is_empty() && !v.starts_with("--"));
                if !ok {
                    return Err(format!("{flag} 缺少路径\n{SEND_USAGE}"));
                }
                i += 2;
            }
            "--use-runtime" | "--legacy-paths" => i += 1,
            flag if flag.starts_with("--") => {
                return Err(format!("send 未知参数 {flag:?}\n{SEND_USAGE}"));
            }
            _ => {
                positionals.push(args[i].as_str());
                i += 1;
            }
        }
    }
    if positionals.len() != 2 {
        return Err(format!(
            "send 需要 1 个目标与 1 段文本，实际收到 {} 个位置参数\n{SEND_USAGE}",
            positionals.len()
        ));
    }
    Ok((
        positionals[0].to_string(),
        positionals[1].to_string(),
        dry_run,
    ))
}

struct SendReport {
    value: serde_json::Value,
    error: Option<WxError>,
}

/// engine 未运行时的直连发送/预检：白名单只从 bot-config.toml 读取，读取失败一律 fail-closed（空 allow）。
/// 抽出路径参数便于单测只用临时配置，不碰真实 bot-config 或真实微信。
fn direct_send_report(wxid: &str, text: &str, dry_run: bool, bot_cfg_path: &Path) -> SendReport {
    let bot_cfg = wxlink_assistant::BotConfig::load_host(bot_cfg_path);
    let (allow, load_err) = match bot_cfg {
        Ok(cfg) => (cfg.allow, None),
        Err(reason) => (Vec::new(), Some(reason)),
    };

    if let Some(reason) = load_err {
        let mut msg = format!(
            "无法读取 bot-config 的 allow 白名单（{reason}），直连发送已拒绝；请先启动 engine 或修复 {}",
            bot_cfg_path.display()
        );
        if !bot_cfg_path.exists() {
            msg.push_str(&format!(
                "（配置文件不存在，可先运行 wxlink init 生成安全配置，或启动 engine；配置路径：{}）",
                bot_cfg_path.display()
            ));
        }
        let value = serde_json::json!({
            "ok": false,
            "dry_run": dry_run,
            "target": wxid,
            "code": "not_allowed",
            "allow": allow,
            "message": msg,
        });
        return SendReport {
            value,
            error: Some(WxError::Other(msg)),
        };
    }

    let cfg = Config {
        allow,
        rate_limit: RateLimit::load_cached_or_default(&default_rate_limit_path()),
        ..Default::default()
    };
    let svc = Service::new(cfg);

    if dry_run {
        return match svc.dry_run_check(wxid) {
            Ok(resolved_wxid) => SendReport {
                value: serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "target": wxid,
                    "wxid": resolved_wxid,
                }),
                error: None,
            },
            Err(e) => {
                let is_not_allowed = matches!(e, WxError::NotAllowed { .. });
                let msg = if is_not_allowed {
                    format!("目标 {wxid} 不在 allow 白名单内，未发送任何内容（{e}）")
                } else {
                    format!("dry-run 目标解析/白名单预检未通过，未发送任何内容：{e}")
                };
                let code = e.code();
                let error = if is_not_allowed {
                    Some(WxError::Other(msg.clone()))
                } else {
                    Some(e)
                };
                SendReport {
                    value: serde_json::json!({
                        "ok": false,
                        "dry_run": true,
                        "target": wxid,
                        "code": code,
                        "message": msg,
                    }),
                    error,
                }
            }
        };
    }

    match svc.send(wxid, text) {
        Ok(o) => {
            let v = serde_json::json!({
                "ok": o.ok,
                "target": o.target,
                "wxid": o.wxid,
                "seq": o.seq,
            });
            let err = ensure_send_ok(&v, wxid).err();
            SendReport {
                value: v,
                error: err,
            }
        }
        Err(e) => {
            let msg = format!("直连发送到 {wxid} 失败：{e}");
            SendReport {
                value: serde_json::json!({
                    "ok": false,
                    "target": wxid,
                    "code": e.code(),
                    "message": msg,
                }),
                error: Some(e),
            }
        }
    }
}

/// 发送消息（engine 优先；直连时走 Service 白名单与热重读限流，绝不默认 `"*"` 放行）。
pub fn cmd_send(wxid: &str, text: &str, dry_run: bool) -> Result<(), WxError> {
    if wxlink_ipc::pipe::probe_existing() {
        if !dry_run {
            println!("发送到 {wxid} ...");
        }
        let v = crate::engine_call(
            wxlink_ipc::proto::Op::Send,
            serde_json::json!({
                "target": wxid,
                "text": text,
                "dry_run": dry_run,
                "client_origin": "cli",
            }),
        )?;
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        if dry_run {
            if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                return Ok(());
            }
            return Err(WxError::Other(format!(
                "dry-run 预检未通过：目标 {wxid} 不在 allow 白名单内或不可发送，未发送任何内容"
            )));
        }
        // engine_call 已解开外层响应信封，这里的 ok 才是内层发送业务结果。
        ensure_send_ok(&v, wxid)?;
        return Ok(());
    }

    if !dry_run {
        println!("发送到 {wxid} ...");
    }
    let bot_cfg_path = wxlink_paths::access::bot_config_path();
    let report = direct_send_report(wxid, text, dry_run, &bot_cfg_path);
    println!(
        "{}",
        serde_json::to_string_pretty(&report.value).unwrap_or_default()
    );
    if let Some(err) = report.error {
        return Err(err);
    }
    Ok(())
}

/// 只有业务 ok 明确为 true 才算发送成功；保留诊断 JSON 后据此返回非零退出码。
fn ensure_send_ok(v: &serde_json::Value, target: &str) -> Result<(), WxError> {
    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(());
    }
    let detail = v
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| v.get("error").and_then(serde_json::Value::as_str))
        .or_else(|| v.get("reason").and_then(serde_json::Value::as_str));
    let seq = v.get("seq").and_then(serde_json::Value::as_u64);
    let suffix = match (detail, seq) {
        (Some(m), Some(s)) => format!("原因：{m}（seq={s}）"),
        (Some(m), None) => format!("原因：{m}"),
        (None, Some(s)) => format!("返回 ok 非 true（seq={s}）"),
        (None, None) => "返回 ok 非 true 或缺失 ok 字段".to_string(),
    };
    Err(WxError::Other(format!(
        "发送到 {target} 未确认成功（wxid={}）：{suffix}；请检查目标会话、限流与 payload 日志后再决定是否重试",
        v.get("wxid").and_then(serde_json::Value::as_str).unwrap_or(target)
    )))
}

fn service_for_read(resident_payload: bool) -> Service {
    let svc = Service::new(Config::default());
    if resident_payload {
        svc.with_resident_payload_reads()
    } else {
        svc
    }
}

pub fn cmd_watch(seconds: f64, only: Vec<String>, resident_payload: bool) -> Result<(), WxError> {
    let svc = service_for_read(resident_payload);
    if only.is_empty() {
        println!("监控 {seconds} 秒（全量扫描）...");
    } else {
        println!("监控 {seconds} 秒（只盯 {} 个会话）...", only.len());
    }

    let (n, tables) = watch::watch_for_sessions(
        &svc,
        seconds,
        false,
        &only,
        |batch: &[watch::WatchedMessage]| {
            for m in batch {
                let arrow = if m.is_self { "->" } else { "<-" };
                let ts = m.create_time;
                let who = m
                    .sender_name
                    .as_deref()
                    .or(m.group_sender.as_deref())
                    .unwrap_or(&m.table);
                println!("  {ts} {arrow} [{who}] {}", m.text);
            }
        },
    )?;

    println!("共收到 {n} 条（监控 {tables} 张表）");
    Ok(())
}

pub fn cmd_read(target: &str, limit: usize, resident_payload: bool) -> Result<(), WxError> {
    if wxlink_ipc::pipe::probe_existing() {
        if resident_payload {
            return Err(WxError::Other(
                "--resident-payload 不能在 engine 运行时覆盖读取路线；请直连运行，或设置 WXLINK_READ_BACKEND=resident_payload 后启动 engine"
                    .to_string(),
            ));
        }
        let v = crate::engine_call(
            wxlink_ipc::proto::Op::Read,
            serde_json::json!({ "target": target, "limit": limit }),
        )?;
        let msgs = v
            .get("messages")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        println!("{target} 最近 {} 条:", msgs.len());
        println!();
        for m in &msgs {
            let who = m.get("sender").and_then(|x| x.as_str()).unwrap_or("");
            let ts = m.get("time").and_then(|x| x.as_i64()).unwrap_or(0);
            let txt = m.get("text").and_then(|x| x.as_str()).unwrap_or("");
            if who.is_empty() {
                println!("  [{ts}] {txt}");
            } else {
                println!("  [{ts}] {who}: {txt}");
            }
            if let Some(e) = m.get("parse_error").and_then(|x| x.as_str()) {
                println!("        (解析失败: {e})");
            }
        }
        return Ok(());
    }

    let svc = service_for_read(resident_payload);
    let rows = svc.read_messages(target, limit)?;

    println!("{target} 最近 {} 条:", rows.len());
    println!();
    for m in &rows {
        let who = if m.sender_display.is_empty() {
            m.display_sender()
        } else {
            m.sender_display.clone()
        };
        let ts = m.create_time;
        if who.is_empty() {
            println!("  [{ts}] {}", m.text);
        } else {
            println!("  [{ts}] {who}: {}", m.text);
        }
        if let Some(e) = &m.error {
            println!("        (解析失败: {e})");
        }
    }
    Ok(())
}

/// 列出最近活跃会话（安全：不查 SessionTable）。
pub fn cmd_sessions(limit: usize, resident_payload: bool) -> Result<(), WxError> {
    use wxlink_core::discover::discover_sessions;

    if wxlink_ipc::pipe::probe_existing() {
        if resident_payload {
            return Err(WxError::Other(
                "--resident-payload 不能在 engine 运行时覆盖读取路线；请直连运行，或设置 WXLINK_READ_BACKEND=resident_payload 后启动 engine"
                    .to_string(),
            ));
        }
        let v = crate::engine_call(
            wxlink_ipc::proto::Op::Sessions,
            serde_json::json!({ "limit": limit }),
        )?;
        let list = v
            .get("sessions")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        println!("最近活跃的 {} 个会话（经 engine）:", list.len());
        println!();
        for s in &list {
            let disp = s.get("display").and_then(|x| x.as_str()).unwrap_or("");
            let is_group = s.get("is_group").and_then(|x| x.as_bool()).unwrap_or(false);
            let total = s.get("total").and_then(|x| x.as_i64()).unwrap_or(0);
            let idle = s.get("idle_seconds").and_then(|x| x.as_i64()).unwrap_or(-1);
            let ago = crate::format_idle(idle);
            let tag = if is_group { "[群]" } else { "" };
            println!("  {disp:<28} {tag:<10} {total:>6} 条  {ago:<12}");
        }
        return Ok(());
    }

    eprintln!("正在扫描消息表（约 10-15 秒）...");
    let svc = service_for_read(resident_payload);
    let t = std::time::Instant::now();
    let d = discover_sessions(&svc, limit, false)?;
    let elapsed = t.elapsed().as_secs_f64();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|x| x.as_secs() as i64)
        .unwrap_or(0);

    println!(
        "最近活跃的 {} 个会话（扫了 {} 张表，{} 张能反查到会话）:",
        d.sessions.len(),
        d.tables_scanned,
        d.resolved
    );
    println!();
    for s in &d.sessions {
        let idle = s.idle_secs(now);
        let ago = crate::format_idle(if idle == i64::MAX { -1 } else { idle });
        let tag = if s.is_group { "[群]" } else { "" };
        println!(
            "  {:<28} {:<10} {:>6} 条  {:<12} {}",
            s.display,
            tag,
            s.total,
            ago,
            if s.dbs.len() > 1 {
                format!("跨{}个分片", s.dbs.len())
            } else {
                String::new()
            }
        );
        println!("       {}", s.username);
    }

    if !d.failed_dbs.is_empty() {
        println!();
        println!("查询失败的库: {}", d.failed_dbs.join(", "));
    }
    if !d.closed_dbs.is_empty() {
        println!();
        println!("注意：以下库微信当前没打开，其中的会话查不到：");
        for db in &d.closed_dbs {
            println!("  {db}");
        }
        println!("（微信按需开关库，这是已知局限）");
    }
    println!();
    println!("耗时 {elapsed:.1} 秒   （此功能不查询 SessionTable，安全）");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn send_ok_true_passes() {
        assert!(
            ensure_send_ok(&json!({ "ok": true, "target": "filehelper" }), "filehelper").is_ok()
        );
    }

    #[test]
    fn send_ok_false_returns_err_with_message() {
        let err = ensure_send_ok(
            &json!({ "ok": false, "target": "wxid_a", "message": "对方拒绝接收" }),
            "wxid_a",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("wxid_a"), "{err}");
        assert!(err.contains("对方拒绝接收"), "{err}");
    }

    #[test]
    fn send_missing_ok_is_failure() {
        assert!(ensure_send_ok(&json!({ "running": true }), "wxid_a").is_err());
        assert!(ensure_send_ok(&json!({ "ok": "true" }), "wxid_a").is_err());
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_send_args_supports_dry_run_anywhere_and_rejects_unknown_or_extra() {
        assert_eq!(
            parse_send_args(&strings(&["wxid_a", "你好"])).unwrap(),
            ("wxid_a".to_string(), "你好".to_string(), false)
        );
        assert_eq!(
            parse_send_args(&strings(&["--dry-run", "wxid_a", "你好"])).unwrap(),
            ("wxid_a".to_string(), "你好".to_string(), true)
        );
        assert_eq!(
            parse_send_args(&strings(&["wxid_a", "--dry-run", "你好"])).unwrap(),
            ("wxid_a".to_string(), "你好".to_string(), true)
        );
        assert_eq!(
            parse_send_args(&strings(&["wxid_a", "你好", "--dry-run"])).unwrap(),
            ("wxid_a".to_string(), "你好".to_string(), true)
        );
        assert!(parse_send_args(&strings(&["wxid_a"])).is_err());
        assert!(parse_send_args(&strings(&["wxid_a", "你好", "多余"])).is_err());
        assert!(parse_send_args(&strings(&["wxid_a", "你好", "--bogus"])).is_err());
    }

    #[test]
    fn direct_send_fails_closed_when_bot_config_missing_or_broken() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-cli-send-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("nonexistent").join("bot-config.toml");

        let r1 = direct_send_report("wxid_victim", "秘密正文", false, &missing);
        let e1 = r1.error.unwrap().to_string();
        assert!(e1.contains("无法读取 bot-config 的 allow 白名单"), "{e1}");
        assert!(e1.contains("直连发送已拒绝"), "{e1}");
        assert!(e1.contains("请先启动 engine 或修复"), "{e1}");
        assert!(e1.contains("wxlink init"), "{e1}");
        assert!(e1.contains(missing.to_str().unwrap()), "{e1}");
        assert!(!r1.value["ok"].as_bool().unwrap());

        let r1_dry = direct_send_report("wxid_victim", "秘密正文", true, &missing);
        assert!(!r1_dry.value["ok"].as_bool().unwrap());
        assert!(r1_dry.value["dry_run"].as_bool().unwrap());
        assert!(r1_dry.error.is_some());

        let broken = dir.join("bot-config.toml");
        std::fs::write(&broken, "[broken_toml\n").unwrap();
        let r2 = direct_send_report("wxid_victim", "秘密正文", false, &broken);
        let e2 = r2.error.unwrap().to_string();
        assert!(e2.contains("无法读取 bot-config 的 allow 白名单"), "{e2}");
        assert!(e2.contains("直连发送已拒绝"), "{e2}");
        assert!(e2.contains(broken.to_str().unwrap()), "{e2}");

        // 白名单内 dry_run 放行（wxid 直给无需 SQL/注入）；白名单外 dry_run=false 也在白名单闸门拒绝，绝不进注入。
        let ok_cfg = dir.join("ok-bot-config.toml");
        std::fs::write(&ok_cfg, "targets = []\nallow = [\"wxid_allowed\"]\n").unwrap();
        let ok_dry = direct_send_report("wxid_allowed", "正文", true, &ok_cfg);
        assert!(ok_dry.error.is_none(), "{:?}", ok_dry.error);
        assert_eq!(ok_dry.value["ok"].as_bool(), Some(true));
        assert_eq!(ok_dry.value["dry_run"].as_bool(), Some(true));
        assert_eq!(ok_dry.value["wxid"].as_str(), Some("wxid_allowed"));

        let deny_dry = direct_send_report("wxid_other", "正文", true, &ok_cfg);
        assert!(deny_dry.error.is_some());
        assert!(deny_dry
            .error
            .unwrap()
            .to_string()
            .contains("不在 allow 白名单内"));
        assert!(!deny_dry.value["ok"].as_bool().unwrap());
        assert!(deny_dry.value["dry_run"].as_bool().unwrap());

        let deny_real = direct_send_report("wxid_other", "正文", false, &ok_cfg);
        assert!(matches!(deny_real.error, Some(WxError::NotAllowed { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
