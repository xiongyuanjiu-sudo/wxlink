//! MCP 外部 UIA 写入安全门：默认关闭并从工具表隐藏；显式开启后强制 `allow`、限流预占与审计。
//!
//! 与 `wx_uia_*` 只读工具不同，`wx_uia_send` / `wx_uia_draft` 会改桌面输入框或发消息。
//! 本模块只在 `live` feature 下编译；不依赖 `wxlink-assistant`，直接解析 `[mcp]` 与 `allow`。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};
use wxlink_core::ratelimit;
use wxlink_core::send_audit::{record, SendAuditInput};
use wxlink_core::service::ReadBackend;
use wxlink_ipc::ErrorInfo;
use wxlink_uia::{SendOptions, Uia, UiaError};

use crate::content::{error_to_content, ok_to_content};

const INVALID_PARAMS: i32 = -32602;

struct PolicyPaths {
    config: PathBuf,
    rate_limit: PathBuf,
}

fn policy_paths() -> &'static PolicyPaths {
    static PATHS: OnceLock<PolicyPaths> = OnceLock::new();
    PATHS.get_or_init(|| {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match wxlink_paths::plan_for_args(&args) {
            Ok(plan) => {
                let rate_limit = plan.rate_limit_path();
                PolicyPaths {
                    config: plan.config,
                    rate_limit,
                }
            }
            Err(_) => PolicyPaths {
                config: PathBuf::from("bot-config.toml"),
                rate_limit: wxlink_paths::default_rate_limit_path(),
            },
        }
    })
}

#[derive(Debug, Clone, serde::Deserialize)]
struct PolicyFileConfig {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    mcp: PolicyMcpSection,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
struct PolicyMcpSection {
    enable_uia_write: bool,
}

fn parse_policy_text(text: &str) -> Result<PolicyFileConfig, String> {
    toml::from_str(text).map_err(|e| format!("解析配置失败：{e}"))
}

fn load_policy_file(path: &Path) -> Result<PolicyFileConfig, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    parse_policy_text(&text)
}

pub fn uia_write_enabled() -> bool {
    load_policy_file(&policy_paths().config)
        .map(|c| c.mcp.enable_uia_write)
        .unwrap_or(false)
}

/// 身份门禁纯函数（注入解析闭包以便单测，不触碰桌面或数据库）：
/// - `allow` 含 `"*"` 时保持原通配放行；`is_draft && text.is_empty()` 保持清草稿豁免；
/// - 其余情况只按解析出的去重候选 wxid 判定：必须**恰好 1 个候选且该 wxid 在 `allow` 中**才放行，
///   返回已验证 wxid 供限流与审计统一使用。标题字符串本身出现在 `allow` 中不再放行，
///   否则白名单 `["wxid_A"]` 与同名 B 共享显示名「小明」时会被 `any` 冒名绕过。
/// - 候选 >1 一律 fail-closed `uia_target_ambiguous`；候选 0 个或未命中白名单保持 `not_allowed`，
///   无有效标题保持 `uia_target_unknown`。
fn evaluate_gate_with<R>(
    enabled: bool,
    is_draft: bool,
    text: &str,
    label: Option<&str>,
    allow: &[String],
    resolve: R,
) -> Result<Option<String>, (&'static str, String)>
where
    R: FnOnce(&str) -> Vec<String>,
{
    if !enabled {
        return Err((
            "uia_write_disabled",
            "MCP 外部 UIA 写入默认关闭（[mcp].enable_uia_write=false）。为防止 wx_send 被白名单拒绝后自动回退到 UIA 发送，需由用户手动在 bot-config.toml 开启；开启后仍强制 allow 白名单、发送限流与审计".into(),
        ));
    }
    // 清空草稿是安全清理动作，开关开启即可，不要求白名单；非空写入必须过 allow。
    if is_draft && text.is_empty() {
        return Ok(None);
    }
    let Some(lbl) = label.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err((
            "uia_target_unknown",
            "无法确认当前会话标题，为安全起见拒绝写入".into(),
        ));
    };
    if allow.iter().any(|a| a.trim() == "*") {
        return Ok(None);
    }

    let mut candidates: Vec<String> = resolve(lbl)
        .into_iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    candidates.sort();
    candidates.dedup();

    match candidates.as_slice() {
        [only] => {
            if allow.iter().any(|a| a.trim() == only.as_str()) {
                Ok(Some(only.clone()))
            } else {
                Err((
                    "not_allowed",
                    format!(
                        "目标 {lbl:?} 对应的 wxid {only} 不在 bot-config.toml allow 白名单内（与 wx_send 使用同一白名单文件）"
                    ),
                ))
            }
        }
        [] => Err((
            "not_allowed",
            format!(
                "目标 {lbl:?} 未能从只读快照解析到联系人 wxid（不在 bot-config.toml allow 白名单可确认范围）；为防止同名误发已拒绝写入，请在 allow 中填写目标 wxid"
            ),
        )),
        _ => Err((
            "uia_target_ambiguous",
            "目标显示名对应多个联系人，请在微信中改用不重名的备注后重试".into(),
        )),
    }
}

/// 构造只读反查 SQL（纯函数便于单测）：显式 wxid 形状只查 `username`，不扩到昵称/备注。
fn title_lookup_sql(title: &str) -> Option<String> {
    let t = title.trim();
    if t.is_empty() || t.contains('\0') {
        return None;
    }
    let esc = t.replace('\'', "''");
    if wxlink_message::looks_like_wxid(t) {
        Some(format!(
            "SELECT username FROM contact WHERE username = '{esc}' LIMIT 2"
        ))
    } else {
        Some(format!(
            "SELECT username FROM contact WHERE remark = '{esc}' OR nick_name = '{esc}' OR alias = '{esc}' LIMIT 10"
        ))
    }
}

/// 只读快照反查显示标题对应的 wxid/room id（直接操作 LiveReadBackend，绝不走注入路径）。
fn resolve_title_wxids(title: &str) -> Vec<String> {
    let Some(sql) = title_lookup_sql(title) else {
        return Vec::new();
    };
    let backend = wxlink_core::live_read::LiveReadBackend::from_default_account();
    let op = wxlink_core::payload_ipc::Op::Sql {
        db: "contact.db".to_string(),
        query: sql,
    };
    let Ok(v) = backend.call(&op) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    if let Some(results) = v.get("results").and_then(Value::as_array) {
        for item in results {
            if let Some(rows) = item.get("rows").and_then(Value::as_array) {
                for row in rows {
                    if let Some(u) = row
                        .as_array()
                        .and_then(|r| r.first())
                        .and_then(Value::as_str)
                    {
                        if !u.is_empty() && !out.iter().any(|x| x == u) {
                            out.push(u.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn audit(
    source: &str,
    target: &str,
    resolved_wxid: Option<&str>,
    text: &str,
    dry_run: bool,
    ok: bool,
    sent: bool,
    code: &str,
) {
    record(&SendAuditInput {
        source,
        route: "mcp_uia",
        target,
        resolved_wxid,
        text,
        dry_run,
        ok,
        sent,
        code,
    });
}

fn gate_failure(
    name: &str,
    target: &str,
    resolved_wxid: Option<&str>,
    text: &str,
    dry_run: bool,
    code: &str,
    message: String,
) -> Result<Value, (i32, String)> {
    audit(
        name,
        target,
        resolved_wxid,
        text,
        dry_run,
        false,
        false,
        code,
    );
    Ok(error_to_content(&ErrorInfo::new(code, message)))
}

pub fn call_write(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    if !args.is_object() {
        return Err((INVALID_PARAMS, "arguments 必须是 JSON 对象".into()));
    }
    let hwnd = optional_i64(args, "hwnd")?;
    enum Req {
        Send {
            target: String,
            text: String,
            options: SendOptions,
        },
        Draft {
            text: String,
        },
    }
    let req = match name {
        "wx_uia_send" => {
            let target = req_str(args, "target")?;
            let text = req_str(args, "text")?;
            if text.is_empty() {
                return Err((INVALID_PARAMS, "发送文本不能为空".into()));
            }
            Req::Send {
                target,
                text: text.clone(),
                options: SendOptions {
                    dry_run: args
                        .get("dry_run")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    overwrite_draft: args
                        .get("overwrite_draft")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            }
        }
        "wx_uia_draft" => Req::Draft {
            text: req_str(args, "text")?,
        },
        other => return Err((INVALID_PARAMS, format!("未知 UIA 写入工具: {other}"))),
    };

    let paths = policy_paths();
    let cfg = match load_policy_file(&paths.config) {
        Ok(c) => c,
        Err(e) => {
            return gate_failure(
                name,
                "<配置未加载>",
                None,
                "",
                false,
                "uia_config_error",
                format!("读取/解析 bot-config.toml 失败，按安全默认拒绝 UIA 写入：{e}"),
            );
        }
    };
    let is_draft = matches!(req, Req::Draft { .. });
    let dry_run_flag = match &req {
        Req::Send { options, .. } => options.dry_run,
        Req::Draft { .. } => false,
    };
    let (text_ref, target_hint) = match &req {
        Req::Send { target, text, .. } => (text.as_str(), target.clone()),
        Req::Draft { text } => (text.as_str(), "<当前会话>".to_string()),
    };
    if !cfg.mcp.enable_uia_write {
        if let Err((code, msg)) =
            evaluate_gate_with(false, is_draft, text_ref, None, &cfg.allow, |_| Vec::new())
        {
            return gate_failure(name, &target_hint, None, text_ref, dry_run_flag, code, msg);
        }
    }

    let uia = match Uia::attach(hwnd) {
        Ok(u) => u,
        Err(e) => {
            audit(
                name,
                &target_hint,
                None,
                text_ref,
                dry_run_flag,
                false,
                false,
                e.code(),
            );
            return uia_err_result(&e);
        }
    };

    let label = match &req {
        Req::Send { target, .. } => target.clone(),
        Req::Draft { text } => {
            let status = match uia.status() {
                Ok(s) => s,
                Err(e) => {
                    audit(
                        name,
                        &target_hint,
                        None,
                        text,
                        false,
                        false,
                        false,
                        e.code(),
                    );
                    return uia_err_result(&e);
                }
            };
            status.conversation.unwrap_or_else(|| target_hint.clone())
        }
    };

    let mut resolved_candidates: Vec<String> = Vec::new();
    let gate = evaluate_gate_with(
        cfg.mcp.enable_uia_write,
        is_draft,
        text_ref,
        Some(&label),
        &cfg.allow,
        |title| {
            let found = resolve_title_wxids(title);
            resolved_candidates = found.clone();
            found
        },
    );
    let verified_wxid = match gate {
        Ok(w) => w,
        Err((code, msg)) => {
            // 门禁失败时不拿任意候选 wxid 记账（多候选时可能属于别人），仅唯一候选可归属。
            let fail_wxid = if resolved_candidates.len() == 1 {
                resolved_candidates.first().map(String::as_str)
            } else {
                None
            };
            return gate_failure(name, &label, fail_wxid, text_ref, dry_run_flag, code, msg);
        }
    };

    match req {
        Req::Draft { text } => match uia.set_draft(&text) {
            Ok(receipt) => {
                audit(
                    name,
                    &label,
                    verified_wxid.as_deref(),
                    &text,
                    false,
                    true,
                    false,
                    "ok",
                );
                Ok(ok_to_content(&json!({
                    "ok": true,
                    "route": "uia_external",
                    "foreground_side_effect": true,
                    "sent": false,
                    "draft": receipt,
                })))
            }
            Err(e) => {
                audit(
                    name,
                    &label,
                    verified_wxid.as_deref(),
                    &text,
                    false,
                    false,
                    false,
                    e.code(),
                );
                uia_err_result(&e)
            }
        },
        Req::Send {
            target,
            text,
            options,
        } => {
            let rl = ratelimit::RateLimit::load_cached_or_default(&paths.rate_limit);
            // 限流键与已验证白名单 wxid 绑定：不能取候选列表第一个（同名多候选时可能是别人）。
            // 通配 "*" 没有单一验证 wxid 时退回显示标题，避免不同目标共享同一个 wxid 限流桶。
            let rate_key = verified_wxid.clone().unwrap_or_else(|| target.clone());
            let rate_guard = if options.dry_run {
                None
            } else {
                match ratelimit::try_reserve(&rl, &rate_key, ratelimit::local_minute_of_day_now()) {
                    Ok(g) => Some(g),
                    Err(d) => {
                        audit(
                            name,
                            &label,
                            verified_wxid.as_deref(),
                            &text,
                            false,
                            false,
                            false,
                            "rate_limited",
                        );
                        let mut ei =
                            ErrorInfo::new("rate_limited", format!("发送太快：{}", d.message));
                        ei.retry_after_ms = Some(d.retry_after_ms);
                        return Ok(error_to_content(&ei));
                    }
                }
            };

            // 这里仍传显示标题 target 供 UIA 按昵称/备注搜索并打开会话：
            // 门禁已保证非通配时该显示名只解析出唯一一个且在 allow 内的已验证 wxid，
            // 同名冒名风险在门禁层根除；若改传 wxid，按显示名搜索会话的 UIA 打开流程会失效。
            match uia.send_text(&target, &text, options) {
                Ok(receipt) => {
                    let sent = receipt.sent;
                    if !options.dry_run {
                        if sent {
                            if let Some(g) = rate_guard {
                                g.keep();
                            }
                        } else {
                            drop(rate_guard);
                        }
                    }
                    audit(
                        name,
                        &label,
                        verified_wxid.as_deref(),
                        &text,
                        options.dry_run,
                        true,
                        sent,
                        "ok",
                    );
                    Ok(ok_to_content(&json!({
                        "ok": true,
                        "route": "uia_external",
                        "injects": false,
                        "may_activate_foreground": true,
                        "receipt": receipt,
                    })))
                }
                Err(e) => {
                    // 只有确认零副作用的 WindowNotFound 可回滚限流占位；其余错误保守保留窗口防重发。
                    let safe_rollback = e.retryable();
                    if let Some(g) = rate_guard {
                        if safe_rollback {
                            drop(g);
                        } else {
                            g.keep();
                        }
                    }
                    audit(
                        name,
                        &label,
                        verified_wxid.as_deref(),
                        &text,
                        options.dry_run,
                        false,
                        false,
                        e.code(),
                    );
                    uia_err_result(&e)
                }
            }
        }
    }
}

fn uia_err_result(e: &UiaError) -> Result<Value, (i32, String)> {
    match e {
        UiaError::InvalidArgument(m) => Err((INVALID_PARAMS, m.clone())),
        other => Ok(error_to_content(&ErrorInfo::new(
            other.code(),
            other.to_string(),
        ))),
    }
}

fn req_str(args: &Value, key: &str) -> Result<String, (i32, String)> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| (INVALID_PARAMS, format!("缺少必填字符串参数 {key:?}")))
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, (i32, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| (INVALID_PARAMS, format!("{key} 必须是整数"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn gate_truth_table_default_off_and_allow_semantics() {
        let allow_a = strs(&["wxid_a"]);
        assert!(
            evaluate_gate_with(false, false, "x", Some("t"), &allow_a, |_| {
                strs(&["wxid_a"])
            })
            .is_err()
        );
        assert!(
            evaluate_gate_with(false, true, "", None, &[], |_| Vec::new()).is_err(),
            "开关关闭时清草稿也不执行"
        );
        assert_eq!(
            evaluate_gate_with(true, true, "", None, &[], |_| Vec::new()),
            Ok(None),
            "开启后清草稿可安全放行（豁免保留）"
        );
        assert_eq!(
            evaluate_gate_with(true, true, "hi", None, &allow_a, |_| strs(&["wxid_a"]))
                .unwrap_err()
                .0,
            "uia_target_unknown"
        );
        assert_eq!(
            evaluate_gate_with(true, true, "hi", Some("   "), &allow_a, |_| {
                strs(&["wxid_a"])
            })
            .unwrap_err()
            .0,
            "uia_target_unknown"
        );

        // 唯一候选且在 allow 内：放行并返回该已验证 wxid。
        assert_eq!(
            evaluate_gate_with(true, false, "hi", Some("小明"), &allow_a, |_| {
                strs(&["wxid_a"])
            }),
            Ok(Some("wxid_a".to_string()))
        );
        // 重复候选去重后仍是同一个 wxid：不算歧义。
        assert_eq!(
            evaluate_gate_with(true, false, "hi", Some(" 小明 "), &allow_a, |_| {
                strs(&["wxid_a", "wxid_a"])
            }),
            Ok(Some("wxid_a".to_string()))
        );
        // 通配 "*" 保持原通配行为（不强制解析 wxid）。
        assert_eq!(
            evaluate_gate_with(true, false, "hi", Some("任意"), &strs(&["*"]), |_| {
                Vec::new()
            }),
            Ok(None)
        );
    }

    #[test]
    fn gate_same_name_multiple_candidates_fail_closed_even_if_one_in_allow() {
        let allow_a = strs(&["wxid_a"]);
        // 原漏洞：allow=["wxid_A"]，A 与陌生人 B 同名「小明」时 extra_ids 含两者但 any 命中即放行。
        for resolver_out in [strs(&["wxid_a", "wxid_b"]), strs(&["wxid_b", "wxid_a"])] {
            let (code, msg) =
                evaluate_gate_with(true, false, "hi", Some("小明"), &allow_a, move |_| {
                    resolver_out.clone()
                })
                .unwrap_err();
            assert_eq!(code, "uia_target_ambiguous");
            assert!(msg.contains("目标显示名对应多个联系人，请在微信中改用不重名的备注后重试"));
        }

        // 非空 wx_uia_draft 同样拒绝同名多候选；清空草稿仍豁免。
        let (code, _) =
            evaluate_gate_with(true, true, "非空草稿", Some("小明"), &allow_a, |_| {
                strs(&["wxid_a", "wxid_b"])
            })
            .unwrap_err();
        assert_eq!(code, "uia_target_ambiguous");
        assert_eq!(
            evaluate_gate_with(true, true, "", Some("小明"), &allow_a, |_| {
                strs(&["wxid_a", "wxid_b"])
            }),
            Ok(None)
        );
    }

    #[test]
    fn gate_zero_candidates_or_title_string_in_allow_is_not_allowed() {
        let allow_a = strs(&["wxid_a"]);
        // 候选 0 个保持 not_allowed。
        let (code, _) = evaluate_gate_with(true, false, "hi", Some("陌生人"), &allow_a, |_| {
            Vec::new()
        })
        .unwrap_err();
        assert_eq!(code, "not_allowed");

        // 候选 1 个但不在 allow 内 -> not_allowed。
        let (code, _) = evaluate_gate_with(true, false, "hi", Some("小明"), &allow_a, |_| {
            strs(&["wxid_b"])
        })
        .unwrap_err();
        assert_eq!(code, "not_allowed");

        // allow 里写昵称/备注字符串而非 wxid，不能绕过 wxid 身份核验放行。
        let allow_nick = strs(&["小明"]);
        let (code, _) = evaluate_gate_with(true, false, "hi", Some("小明"), &allow_nick, |_| {
            strs(&["wxid_a"])
        })
        .unwrap_err();
        assert_eq!(code, "not_allowed");
    }

    #[test]
    fn title_lookup_sql_uses_exact_username_for_wxid_shapes() {
        for wxid in ["wxid_abc123", "123456@chatroom", "gh_abcdef", "filehelper"] {
            let sql = title_lookup_sql(wxid).unwrap();
            assert!(sql.contains(&format!("WHERE username = '{wxid}'")), "{sql}");
            assert!(!sql.contains("nick_name"), "wxid 查询不得扩到昵称: {sql}");
            assert!(!sql.contains("remark"), "wxid 查询不得扩到备注: {sql}");
        }

        let nick_sql = title_lookup_sql("小明").unwrap();
        assert!(nick_sql.contains("remark = '小明'"));
        assert!(nick_sql.contains("nick_name = '小明'"));
        assert!(nick_sql.contains("alias = '小明'"));

        // 单引号转义防 SQL 注入；空串/NUL 直接拒绝构造查询。
        let quoted = title_lookup_sql("wxid_o'neil").unwrap();
        assert!(quoted.contains("username = 'wxid_o''neil'"), "{quoted}");
        assert!(title_lookup_sql("  ").is_none());
        assert!(title_lookup_sql("wxid_a\0b").is_none());
    }

    #[test]
    fn policy_config_defaults_false_and_type_errors_fail_closed() {
        let a = parse_policy_text("targets=[]\nallow=[]\n").unwrap();
        assert!(!a.mcp.enable_uia_write);
        let b = parse_policy_text("allow=['wxid_a']\n[mcp]\nenable_uia_write=true\n").unwrap();
        assert!(b.mcp.enable_uia_write);
        assert_eq!(b.allow, vec!["wxid_a".to_string()]);
        assert!(parse_policy_text("[mcp]\nenable_uia_write='yes'\n").is_err());
    }

    #[test]
    fn invalid_arguments_rejected_before_config_or_desktop_access() {
        let err = call_write("wx_uia_send", &json!({"target": "x"})).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
        assert!(err.1.contains("text"));
        let err = call_write("wx_uia_send", &json!({"target": "x", "text": ""})).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
        assert!(call_write("wx_uia_draft", &json!([])).is_err());
    }
}
