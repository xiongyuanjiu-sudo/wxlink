//! `wxlink recall-guard` —— 防撤回通道2（Call-site 拦截 + Qt 原生角标）受控验证命令。
//!
//! 安全约束：
//! - 由 main 统一前置 `require_no_engine("recall-guard")`：禁止与用户正在运行的 engine 并发抢注入。
//! - 安装拦截强制非反射标准加载模式（`inject_mode != reflective`）。
//! - `run` 单次实验时长硬限制在 1..=60 秒（`AGENTS.md` 红线）；2026-12-27 用户授权全量真拦截后，
//!   `--all-sessions`（或 `--filter ""`）可对全部会话真拦截，指定 `--filter` 则限定单会话；退出前必定清理角标、
//!   卸载拦截、回读确认 `installed=false`，并恢复调用前的常驻标志状态。
//! - 日常通道2 运行配置由 profile `[recall]` 维护；本 CLI 是受控短时验证工具（≤60 秒且要求无 engine 并发）。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wxlink_core::payload_ipc::QtBadgeSpec;
use wxlink_core::recall_guard as bridge;
use wxlink_core::service::{Config as ServiceConfig, Service};
use wxlink_core::{wechat, Result, WxError};

fn service() -> Service {
    Service::new(ServiceConfig::default())
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|a| a == flag)?;
    args.get(pos + 1).cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn usage() {
    println!("wxlink recall-guard —— 防撤回通道2（外部主动拦截 + 官方可见标记）验证工具");
    println!();
    println!("所有子命令要求 wxlink-engine / GUI 未运行（单注入器互斥约束）。");
    println!("子命令：");
    println!("  wxlink recall-guard status");
    println!("  wxlink recall-guard qt-inspect [--limit N] [--include-text] [--out <json路径>]");
    println!("  wxlink recall-guard install [--filter <会话名/wxid>] [--dry-run]  （不带 --filter 即全量拦截）");
    println!("  wxlink recall-guard uninstall");
    println!("  wxlink recall-guard drain");
    println!(
        "  wxlink recall-guard run --seconds <1..60> [--session <会话> | --filter <wxid> | --all-sessions] [--dry-run] [--badge] [--badge-text <文本>] [--out <json路径>]"
    );
    println!(
        "  wxlink recall-guard qt-badges --match <文本> [--badge-text <文本>] [--seconds <1..30>]"
    );
}

fn ensure_standard_mode() -> Result<()> {
    if wxlink_core::wechat::inject_mode().as_str() == "reflective" {
        return Err(WxError::Other(
            "当前 inject_mode 为 reflective：防撤回与 Qt GUI 回调必须使用标准 LoadLibrary（请设置环境变量 WXLINK_INJECT_MODE=standard 后重试，不修改配置文件）"
                .to_string(),
        ));
    }
    Ok(())
}

pub fn validate_run_plan(
    seconds: u64,
    _dry_run: bool,
    filter: &str,
    allow_all_sessions: bool,
) -> Result<u64> {
    if !(1..=60).contains(&seconds) {
        return Err(WxError::Other(format!(
            "单次实验 seconds 必须在 1..=60 秒之间（AGENTS.md 红线），收到 {seconds}"
        )));
    }
    if !allow_all_sessions && filter.trim().is_empty() {
        return Err(WxError::Other(
            "未指定 --all-sessions 时必须给出非空会话过滤（--session/--filter）；全量拦截请显式加 --all-sessions"
                .to_string(),
        ));
    }
    Ok(seconds.clamp(1, 60))
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

pub fn cmd_recall_guard(args: &[String]) -> Result<()> {
    let Some(sub) = args.first().map(String::as_str) else {
        usage();
        return Ok(());
    };
    let rest = &args[1..];
    let svc = service();

    match sub {
        "help" | "-h" | "--help" => {
            usage();
            Ok(())
        }
        "status" => {
            let v = bridge::status(&svc)?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            Ok(())
        }
        "install" => {
            ensure_standard_mode()?;
            let filter_raw = arg_value(rest, "--filter").unwrap_or_default();
            let dry = has_flag(rest, "--dry-run");
            let filter = bridge::resolve_session_username(&svc, &filter_raw);
            let v = bridge::install(&svc, &filter, dry)?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            Ok(())
        }
        "uninstall" => {
            let v = bridge::uninstall(&svc)?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            if let Some(msg) = uninstall_failure(&v) {
                return Err(WxError::Other(msg));
            }
            Ok(())
        }
        "drain" => {
            let (events, st) = bridge::drain(&svc)?;
            let mut rows = Vec::new();
            for ev in &events {
                let rec = bridge::enrich_event(&svc, ev).map(|r| {
                    json!({
                        "server_id": r.server_id,
                        "sender": r.sender,
                        "kind": r.orig_kind,
                        "orig_text": r.orig_text,
                        "orig_local_id": r.orig_local_id,
                    })
                });
                rows.push(json!({
                    "raw": { "server_id": ev.server_id, "session": ev.session, "ts": ev.ts, "intercepted": ev.intercepted },
                    "enriched": rec,
                }));
            }
            let out = json!({ "count": events.len(), "status": st, "items": rows });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            Ok(())
        }
        "qt-inspect" => {
            ensure_standard_mode()?;
            let limit: usize = arg_value(rest, "--limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(2048);
            let include_text = has_flag(rest, "--include-text");
            let out_path = arg_value(rest, "--out").map(PathBuf::from);
            let v = bridge::qt_inspect(&svc, true, limit, include_text)?;

            let mut hist = std::collections::BTreeMap::<String, usize>::new();
            if let Some(items) = v.get("items").and_then(Value::as_array) {
                for it in items {
                    let c = it.get("class").and_then(Value::as_str).unwrap_or("?");
                    *hist.entry(c.to_string()).or_insert(0) += 1;
                }
            }
            let mut top_hist: Vec<(String, usize)> = hist.into_iter().collect();
            top_hist.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let sample_titles: Vec<Value> = v
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|it| {
                            it.get("title")
                                .and_then(Value::as_str)
                                .is_some_and(|t| !t.is_empty())
                                || it
                                    .get("object_name")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| !t.is_empty())
                        })
                        .take(25)
                        .map(|it| {
                            json!({
                                "class": it.get("class"),
                                "title": it.get("title"),
                                "object_name": it.get("object_name"),
                                "rect": it.get("rect"),
                                "ptr": it.get("ptr"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            if let Some(p) = &out_path {
                std::fs::write(p, serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(
                    |e| WxError::Other(format!("写 qt-inspect 输出文件 {} 失败: {e}", p.display())),
                )?;
            }
            let summary = json!({
                "qapp": v.get("qapp"),
                "top_level_roots": v.get("top_level_roots"),
                "roots_enum_rva": v.get("roots_enum_rva"),
                "returned": v.get("returned"),
                "top_classes": top_hist.into_iter().take(40).collect::<Vec<_>>(),
                "sample_titles": sample_titles,
                "full_json_path": out_path.as_ref().map(|p| p.display().to_string()),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).unwrap_or_default()
            );
            Ok(())
        }
        "qt-badges" => {
            ensure_standard_mode()?;
            let Some(match_text) = arg_value(rest, "--match") else {
                return Err(WxError::Other(
                    "qt-badges 必须指定 --match <可见文本子串>".into(),
                ));
            };
            let badge_text =
                arg_value(rest, "--badge-text").unwrap_or_else(|| "已防撤回".to_string());
            let secs: u64 = arg_value(rest, "--seconds")
                .and_then(|s| s.parse().ok())
                .unwrap_or(5)
                .clamp(1, 30);
            let exact_match = has_flag(rest, "--exact");
            let specs = vec![QtBadgeSpec {
                id: "cli_manual_test".to_string(),
                match_text: match_text.clone(),
                badge_text: badge_text.clone(),
                exact_match,
            }];
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut rounds = Vec::new();
            let mut sync_error: Option<String> = None;
            while Instant::now() < deadline {
                match bridge::qt_sync_badges(&svc, specs.clone()) {
                    Ok(v) => {
                        let err = badge_value_error(&v);
                        let failed = err.is_some();
                        rounds.push(v);
                        if failed {
                            sync_error = err;
                            break;
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        rounds.push(json!({ "error": msg }));
                        sync_error = Some(msg);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(1000));
            }
            // 同步失败后仍必须尽力清理角标，否则会把测试角标留在用户微信界面上。
            let (cleared, cleanup_error) = match bridge::qt_sync_badges(&svc, Vec::new()) {
                Ok(v) => match badge_value_error(&v) {
                    Some(err) => (v.to_string(), Some(err)),
                    None => (v.to_string(), None),
                },
                Err(e) => (format!("清理失败: {e}"), Some(e.to_string())),
            };
            let failure = qt_badges_failure(sync_error.as_deref(), cleanup_error.as_deref());
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "rounds": rounds,
                    "cleanup": cleared,
                    "ok": failure.is_none(),
                }))
                .unwrap_or_default()
            );
            match failure {
                Some(msg) => Err(WxError::Other(msg)),
                None => Ok(()),
            }
        }
        "run" => {
            ensure_standard_mode()?;
            let session_arg = arg_value(rest, "--session").unwrap_or_default();
            let filter_flag = arg_value(rest, "--filter");
            let dry_run = has_flag(rest, "--dry-run");
            let badge = has_flag(rest, "--badge");
            let allow_all = has_flag(rest, "--all-sessions") || filter_flag.as_deref() == Some("");
            let seconds: u64 = arg_value(rest, "--seconds")
                .and_then(|s| s.parse().ok())
                .unwrap_or(45);

            // 解析过滤 wxid：优先 --filter 原值（若传名字也尝试 resolve），否则 --session 解析结果
            let filter_raw = filter_flag.clone().unwrap_or_else(|| session_arg.clone());
            let resolved_filter = if allow_all {
                String::new()
            } else {
                bridge::resolve_session_username(&svc, &filter_raw)
            };
            validate_run_plan(seconds, dry_run, &resolved_filter, allow_all)?;

            if !allow_all
                && !filter_raw.trim().is_empty()
                && resolved_filter == filter_raw.trim()
                && !resolved_filter.starts_with("wxid_")
                && !resolved_filter.contains("@chatroom")
                && resolved_filter != "filehelper"
            {
                return Err(WxError::Other(format!(
                    "无法把过滤会话 {:?} 解析成 wxid/群 id（结果仍为 {:?}），为安全起见拒绝安装过滤拦截",
                    filter_raw, resolved_filter
                )));
            }

            let badge_text =
                arg_value(rest, "--badge-text").unwrap_or_else(|| "已防撤回".to_string());
            let out_path = arg_value(rest, "--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!(
                        "wxlink-recall-guard-run-{}.json",
                        std::process::id()
                    ))
                });

            let was_resident = wechat::resident_enabled();
            let was_inject_mode = wechat::inject_mode().as_str().to_string();
            println!(
                "[plan] dry_run={} filter_session={:?} (len={}) seconds={} badge={} inject_mode={} was_resident={}",
                dry_run,
                resolved_filter,
                resolved_filter.len(),
                seconds,
                badge,
                was_inject_mode,
                was_resident
            );

            if !was_resident {
                wechat::set_resident_with_owner(true, Some(std::process::id()))?;
            }

            // 保证最终清理一定执行的闭包
            let run_result =
                run_bounded_loop(&svc, &resolved_filter, dry_run, seconds, badge, &badge_text);

            let (events_summary, records, badge_log) = match &run_result {
                Ok((summ, recs, blog)) => (summ.clone(), recs.clone(), blog.clone()),
                Err(e) => {
                    eprintln!("[run] 循环中途报错: {e}（仍执行清理还原）");
                    (json!({ "error": e.to_string() }), Vec::new(), Vec::new())
                }
            };

            let badge_cleanup_error = if badge {
                match bridge::qt_sync_badges(&svc, Vec::new()) {
                    Ok(v) => badge_value_error(&v),
                    Err(e) => Some(e.to_string()),
                }
            } else {
                None
            };
            let uninstall_res = bridge::uninstall(&svc);
            let mut installed_after = uninstall_res
                .as_ref()
                .ok()
                .and_then(|v| v.get("installed").and_then(Value::as_bool));
            if installed_after != Some(false) {
                // 再重试一次卸载并回读状态
                let _ = bridge::uninstall(&svc);
                let st = bridge::status(&svc);
                installed_after = st
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("installed").and_then(Value::as_bool));
            }

            if !was_resident {
                let _ = wechat::set_resident(false);
            }
            let resident_after = wechat::resident_enabled();

            let report = json!({
                "ok": run_result.is_ok() && installed_after == Some(false) && badge_cleanup_error.is_none(),
                "plan": {
                    "filter_session": resolved_filter,
                    "dry_run": dry_run,
                    "seconds": seconds,
                    "badge": badge,
                    "was_inject_mode": was_inject_mode,
                },
                "loop_summary": events_summary,
                "records": records,
                "badge_rounds": badge_log,
                "uninstall_status": uninstall_res.ok(),
                "installed_after": installed_after,
                "resident_after": resident_after,
                "badge_cleanup_error": badge_cleanup_error.as_deref(),
            });
            let text = serde_json::to_string_pretty(&report).unwrap_or_default();
            std::fs::write(&out_path, &text).map_err(|e| {
                WxError::Other(format!("写实验报告 {} 失败: {e}", out_path.display()))
            })?;
            println!(
                "[report] 已写报告: {} (records={}, uninstalled_installed_field={:?})",
                out_path.display(),
                records.len(),
                installed_after
            );

            match run_result {
                Ok(_) if installed_after == Some(false) && badge_cleanup_error.is_none() => Ok(()),
                Ok(_) => {
                    if let Some(be) = badge_cleanup_error {
                        Err(WxError::Other(format!(
                            "实验结束但退出前清理角标失败: {be}"
                        )))
                    } else {
                        Err(WxError::Other(
                            "实验结束但拦截 installed 字段仍为 true（已尝试两次卸载并关闭常驻）"
                                .to_string(),
                        ))
                    }
                }
                Err(e) => Err(e),
            }
        }
        other => {
            usage();
            Err(WxError::Other(format!("未知 recall-guard 子命令: {other}")))
        }
    }
}

/// payload 卸载失败时返回 Ok(status_value("uninstall_failed")) 且 installed 仍为 true，
/// 不能只看 IPC 调用是否 Ok；未明确 installed=false 一律视为未确认卸载。
fn uninstall_failure(v: &Value) -> Option<String> {
    let installed = v.get("installed").and_then(Value::as_bool);
    let reason = v
        .get("reason")
        .and_then(Value::as_str)
        .or_else(|| v.get("status").and_then(Value::as_str));
    if installed == Some(false) && reason != Some("uninstall_failed") {
        None
    } else {
        Some(format!(
            "防撤回卸载未确认完成（installed={installed:?}，reason={reason:?}）；为防 UAF 未强制释放模块，请检查占用或日志后重试"
        ))
    }
}

fn badge_value_error(v: &Value) -> Option<String> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        Some(format!("Qt 角标接口返回 ok=false: {v}"))
    } else {
        None
    }
}

fn qt_badges_failure(sync_error: Option<&str>, cleanup_error: Option<&str>) -> Option<String> {
    match (sync_error, cleanup_error) {
        (None, None) => None,
        (Some(s), None) => Some(format!("Qt 角标同步失败：{s}（退出前已尝试清理）")),
        (None, Some(c)) => Some(format!("Qt 角标清理失败：{c}")),
        (Some(s), Some(c)) => Some(format!("Qt 角标同步失败：{s}；且角标清理也失败：{c}")),
    }
}

fn run_bounded_loop(
    svc: &Service,
    filter_wxid: &str,
    dry_run: bool,
    seconds: u64,
    badge: bool,
    badge_text: &str,
) -> Result<(Value, Vec<Value>, Vec<Value>)> {
    let inst = bridge::install(svc, filter_wxid, dry_run)?;
    if inst.get("installed").and_then(Value::as_bool) != Some(true) {
        return Err(WxError::Other(format!(
            "安装返回未处于 installed 状态: {inst}"
        )));
    }
    println!("[install-ok] {inst}");

    let start = Instant::now();
    let deadline = start + Duration::from_secs(seconds.clamp(1, 60));
    let mut last_badge = Instant::now() - Duration::from_secs(5);
    let mut records: Vec<Value> = Vec::new();
    let mut badge_specs: Vec<QtBadgeSpec> = Vec::new();
    let mut badge_rounds: Vec<Value> = Vec::new();
    let mut badge_failures = 0u32;
    let mut last_seen_keys = std::collections::HashSet::new();

    while Instant::now() < deadline {
        match bridge::drain(svc) {
            Ok((events, st)) => {
                if !events.is_empty() {
                    println!(
                        "[drain] +{} 事件 (dropped={})",
                        events.len(),
                        st.get("dropped").and_then(Value::as_i64).unwrap_or(0)
                    );
                }
                for ev in events {
                    let rec = bridge::enrich_event(svc, &ev);
                    let mut text_summary = String::new();
                    let mut kind_s = String::new();
                    if let Some(r) = &rec {
                        text_summary = r.orig_text.clone();
                        kind_s = r.orig_kind.clone();
                    }
                    println!(
                        "[event] t={}s intercepted={} session={} server_id={} kind={} text={:?}",
                        start.elapsed().as_secs_f64().round() as u64,
                        ev.intercepted,
                        ev.session,
                        ev.server_id,
                        kind_s,
                        truncate_chars(&text_summary, 80)
                    );

                    let dedup_key = format!("{}|{}", ev.session, ev.server_id);
                    let is_new = last_seen_keys.insert(dedup_key);
                    if is_new {
                        let rec_json = rec
                            .as_ref()
                            .map(bridge::record_to_recall_json)
                            .unwrap_or_else(|| {
                                json!({
                                    "server_id": ev.server_id,
                                    "session": ev.session,
                                    "recalled_at": ev.ts,
                                    "source": if ev.intercepted { "external_unenriched" } else { "dry_run_unenriched" },
                                    "note": "只读快照暂未查到该 server_id 对应行（dry-run 下撤回已原生执行时预期内）",
                                })
                            });
                        records.push(rec_json);
                    }

                    if badge && ev.intercepted {
                        if let Some(r) = &rec {
                            if !r.orig_text.trim().is_empty() {
                                badge_specs.retain(|b| b.id != r.server_id);
                                badge_specs.push(QtBadgeSpec {
                                    id: r.server_id.clone(),
                                    match_text: r.orig_text.clone(),
                                    badge_text: badge_text.to_string(),
                                    exact_match: false,
                                });
                                if badge_specs.len() > 20 {
                                    badge_specs.remove(0);
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                println!("[drain-err] {e}");
            }
        }

        if badge && badge_failures < 2 && (last_badge.elapsed() >= Duration::from_secs(2)) {
            last_badge = Instant::now();
            match bridge::qt_sync_badges(svc, badge_specs.clone()) {
                Ok(v) => {
                    badge_rounds.push(json!({
                        "t_ms": start.elapsed().as_millis() as u64,
                        "result": v,
                    }));
                    println!(
                        "[badge] created={} deleted={} matched_now={} submitted={}",
                        v.get("created").and_then(Value::as_u64).unwrap_or(0),
                        v.get("deleted").and_then(Value::as_u64).unwrap_or(0),
                        v.get("specs_matched_now")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        v.get("cmds_submitted").and_then(Value::as_u64).unwrap_or(0),
                    );
                }
                Err(e) => {
                    badge_failures += 1;
                    badge_rounds.push(json!({
                        "t_ms": start.elapsed().as_millis() as u64,
                        "error": e.to_string(),
                    }));
                    println!("[badge-err #{badge_failures}] {e}");
                    if badge_failures >= 2 {
                        println!("[badge] 连续 2 次失败，触发熔断：本轮不再调用 Qt 角标接口（拦截继续正常执行）");
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(250));
    }

    let final_status = bridge::status(svc).unwrap_or_else(|_| json!({}));
    Ok((
        json!({
            "events_records": records.len(),
            "duration_ms": start.elapsed().as_millis() as u64,
            "final_status": final_status,
        }),
        records,
        badge_rounds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_plan_enforces_time_and_filter_guards() {
        assert!(validate_run_plan(45, false, "wxid_abc", false).is_ok());
        assert!(validate_run_plan(0, false, "wxid_abc", false).is_err());
        assert!(
            validate_run_plan(61, false, "wxid_abc", false).is_err(),
            "超过 60s 必须拒绝"
        );
        assert!(
            validate_run_plan(30, false, "", false).is_err(),
            "未显式声明全量时空过滤必须拒绝，防误开全量"
        );
        assert!(
            validate_run_plan(30, true, "", true).is_ok(),
            "dry-run 配合 --all-sessions 合法"
        );
        assert!(
            validate_run_plan(30, false, "", true).is_ok(),
            "2026-12-27 授权后显式 --all-sessions 允许真拦截"
        );
    }

    #[test]
    fn uninstall_failure_checks_installed_and_reason() {
        assert!(
            uninstall_failure(&json!({ "installed": false, "reason": "uninstalled" })).is_none()
        );
        assert!(
            uninstall_failure(&json!({ "installed": true, "reason": "uninstall_failed" }))
                .is_some()
        );
        assert!(
            uninstall_failure(&json!({ "installed": true, "reason": "uninstalled" })).is_some()
        );
        assert!(
            uninstall_failure(&json!({ "installed": false, "reason": "uninstall_failed" }))
                .is_some()
        );
        assert!(
            uninstall_failure(&json!({ "status": "uninstall_failed", "installed": false }))
                .is_some()
        );
        assert!(
            uninstall_failure(&json!({})).is_some(),
            "缺 installed 不得视为卸载成功"
        );
    }

    #[test]
    fn qt_badges_failure_combines_sync_and_cleanup_errors() {
        assert!(qt_badges_failure(None, None).is_none());
        let sync_only = qt_badges_failure(Some("同步超时"), None).unwrap_or_default();
        assert!(sync_only.contains("同步超时") && sync_only.contains("同步失败"));
        let clean_only = qt_badges_failure(None, Some("清理超时")).unwrap_or_default();
        assert!(clean_only.contains("清理超时") && clean_only.contains("清理失败"));
        let both = qt_badges_failure(Some("E1"), Some("E2")).unwrap_or_default();
        assert!(both.contains("E1") && both.contains("E2"));
        assert!(badge_value_error(&json!({ "ok": true })).is_none());
        assert!(badge_value_error(&json!({ "ok": false })).is_some());
    }
}
