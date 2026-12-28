//! 交互请求的访问控制门禁：主线程 `dispatch_from` 与后台只读/试算 worker 共用同一判定与审计规则。
//!
//! # 为什么每次请求重新读策略文件
//!
//! `access-policy.toml` 只有几 KB，读一次远低于一次 IPC/SQL 开销；不缓存才能保证 GUI 改完保存
//! 或本机用户用文本编辑器改完后立即热生效，不需要重启 engine。
//!
//! # 审计最小化
//!
//! 审计只写主体、能力、入口名（`op:<wire>`）、截断到 128 字符的 `target` 与结果码。
//! 绝不把 `text`（消息正文 / 配置全文）、`query`、`keyword`、`sql` 写进 `target`，避免审计文件本身变成隐私泄漏源。

use std::path::Path;

use serde_json::{Map, Value};
use wxlink_ipc::{ErrorInfo, Op};
use wxlink_paths::access::{self, AccessCapability, AccessDecision, AccessPrincipal, LoadedPolicy};

/// 参数感知的纯访问判定（不读盘、不写审计，方便单测与复用）。
///
/// 返回 `None` 表示豁免访问门禁（纯轮询/策略自查 op，或 `send` 的 `dry_run=true` 预检）：
/// 外层收到 `None` 直接放行且不记审计，`send` dry_run 仍由 engine 原有白名单预检把关。
pub fn evaluate_op(
    loaded: &LoadedPolicy,
    old_bot_toml: &str,
    principal: AccessPrincipal,
    op: Op,
    params: &Map<String, Value>,
) -> Option<(AccessCapability, AccessDecision)> {
    if op == Op::ConfigSet {
        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
        // save 必须与业务 handler 的 get_bool(p, "save", true) 同语义：
        // 若门禁把 "true"/1 当成 false，就会漏查放宽项而让业务真落盘（提权绕过）。
        let save = param_bool(params, "save", true);
        let (audit_cap, decision) =
            access::evaluate_config_save_with_cap(loaded, principal, old_bot_toml, text, save);
        return Some((audit_cap, decision));
    }

    // dry_run 豁免条件同样与 handle 的 get_bool(p, "dry_run", false) 完全一致，
    // 保证豁免的一定是业务侧也不会真实投递的请求。
    if op == Op::Send && param_bool(params, "dry_run", false) {
        return None;
    }

    op.access_capability()
        .map(|cap| (cap, access::evaluate_loaded(loaded, principal, cap)))
}

/// 读盘加载当前策略并执行门禁；按契约写访问审计。拒绝时返回 `decision.code/message` 对应的 `ErrorInfo`。
pub fn check_op_access(
    cfg_path: &Path,
    op: Op,
    params: &Map<String, Value>,
) -> Result<(), ErrorInfo> {
    let policy_path = access::access_policy_path_for_config(cfg_path);
    let loaded = access::load_policy(&policy_path);
    let principal = AccessPrincipal::from_params(params);
    let old_bot_toml = if op == Op::ConfigSet {
        std::fs::read_to_string(cfg_path).unwrap_or_default()
    } else {
        String::new()
    };

    let Some((audit_cap, decision)) = evaluate_op(&loaded, &old_bot_toml, principal, op, params)
    else {
        return Ok(());
    };

    if loaded.policy.audit_enabled && (!decision.allowed || loaded.policy.enabled) {
        let target = params
            .get("target")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(128).collect::<String>())
            .unwrap_or_default();
        let entry = access::make_audit_entry(
            principal,
            audit_cap,
            format!("op:{}", op.as_str()),
            target,
            &decision,
        );
        // record_access_audit 内部已忽略 IO 错误，审计写失败绝不影响主流程。
        access::record_access_audit(&access::access_audit_path(&loaded.path), &entry);
    }

    if decision.allowed {
        Ok(())
    } else {
        Err(ErrorInfo::new(decision.code, decision.message))
    }
}

/// 与 `dispatch.rs` 的 `get_bool` 保持同一套取值约定（true/false、1/0、"true"/"false"/"1"/"0"）。
fn param_bool(p: &Map<String, Value>, key: &str, default: bool) -> bool {
    let Some(v) = p.get(key) else {
        return default;
    };
    if let Some(b) = v.as_bool() {
        return b;
    }
    if let Some(n) = v.as_i64() {
        return n != 0;
    }
    match v.as_str() {
        Some("true") | Some("1") => true,
        Some("false") | Some("0") => false,
        _ => default,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        pub(crate) fn new(tag: &str) -> Self {
            assert!(
                std::env::var_os("WXLINK_ACCESS_POLICY").is_none(),
                "测试环境不应设置 WXLINK_ACCESS_POLICY"
            );
            assert!(
                std::env::var_os("WXLINK_ACCESS_AUDIT").is_none(),
                "测试环境不应设置 WXLINK_ACCESS_AUDIT"
            );
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-ag-{tag}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }

        pub(crate) fn cfg(&self) -> PathBuf {
            self.0.join("bot-config.toml")
        }

        pub(crate) fn policy(&self) -> PathBuf {
            wxlink_paths::access::access_policy_path_for_config(&self.cfg())
        }

        pub(crate) fn audit(&self) -> PathBuf {
            wxlink_paths::access::access_audit_path(&self.policy())
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TempDirGuard;
    use super::*;
    use serde_json::json;
    use wxlink_paths::access::{read_recent_audit, save_policy};

    fn params_with_origin(origin: Option<&str>, extra: &[(&str, Value)]) -> Map<String, Value> {
        let mut m = Map::new();
        if let Some(o) = origin {
            m.insert("client_origin".to_string(), json!(o));
        }
        for (k, v) in extra {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    fn audit_lines(dir: &TempDirGuard) -> usize {
        std::fs::read_to_string(dir.audit())
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }

    #[test]
    fn absent_or_disabled_policy_allows_everything_without_audit() {
        let dir = TempDirGuard::new("disabled");
        let cfg = dir.cfg();
        std::fs::write(&cfg, "allow = [\"wxid_a\"]\ndraft_mode = true\n").unwrap();
        assert_eq!(dir.policy(), dir.path().join("access-policy.toml"));
        assert_eq!(dir.audit(), dir.path().join("access-audit.jsonl"));

        let ops = [
            Op::Sessions,
            Op::Read,
            Op::ReadMedia,
            Op::Recalls,
            Op::WatchSet,
            Op::Search,
            Op::Tables,
            Op::Contacts,
            Op::Moments,
            Op::Favorites,
            Op::GroupMembers,
            Op::Backup,
            Op::ExportStart,
            Op::ExportCancel,
            Op::Send,
            Op::BotApprove,
            Op::BotSet,
            Op::BotMute,
            Op::BotTest,
            Op::BotMood,
            Op::BotDrafts,
            Op::BotReject,
            Op::ConfigGet,
            Op::ConfigSet,
            Op::ProfileRecallSet,
            Op::BotModels,
            Op::AccessPolicySet,
            Op::ReadModeSet,
            Op::Shutdown,
            Op::AccessPolicyGet,
            Op::Ping,
            Op::Status,
            Op::BotStatus,
            Op::WatchStatus,
            Op::ProfileRecallGet,
            Op::ExportStatus,
            Op::EngineRefresh,
        ];
        for phase_policy in [None, Some("enabled = false\naudit_enabled = true\n")] {
            if let Some(text) = phase_policy {
                std::fs::write(dir.policy(), text).unwrap();
            }
            for origin in [None, Some("cli"), Some("mcp"), Some("gui"), Some("other")] {
                let p = params_with_origin(
                    origin,
                    &[
                        ("target", json!("wxid_a")),
                        ("text", json!("allow = [\"*\"]\ndraft_mode = false\n")),
                        ("save", json!(true)),
                    ],
                );
                for op in ops {
                    assert!(
                        check_op_access(&cfg, op, &p).is_ok(),
                        "enabled=false/不存在时 {op:?} origin={origin:?} 必须放行"
                    );
                }
            }
            assert!(!dir.audit().exists(), "策略未启用放行时绝不产生审计文件");
        }
    }

    #[test]
    fn enabled_policy_principals_dry_run_polling_and_hot_reload() {
        let dir = TempDirGuard::new("enabled");
        let cfg = dir.cfg();
        std::fs::write(&cfg, "allow = [\"wxid_a\"]\n").unwrap();
        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = true\n[mcp]\nsend_message = false\n[other]\nsend_message = false\n",
        )
        .unwrap();

        // Mcp send 被拒
        let mcp_send = params_with_origin(
            Some("mcp"),
            &[
                ("target", json!("wxid_a")),
                ("text", json!("hi")),
                ("dry_run", json!(false)),
            ],
        );
        let err = check_op_access(&cfg, Op::Send, &mcp_send).unwrap_err();
        assert_eq!(err.code, "access_denied");
        assert_eq!(audit_lines(&dir), 1);

        // 同参数 dry_run=true 豁免放行且不记审计
        let mut dry_params = mcp_send.clone();
        dry_params.insert("dry_run".into(), json!(true));
        assert!(check_op_access(&cfg, Op::Send, &dry_params).is_ok());
        assert_eq!(audit_lines(&dir), 1, "dry_run=true 豁免不记审计");

        // 纯轮询 op 在 enabled=true 时也不拦截、不记审计
        for op in [
            Op::Ping,
            Op::Status,
            Op::BotStatus,
            Op::WatchStatus,
            Op::ProfileRecallGet,
            Op::ExportStatus,
            Op::EngineRefresh,
            Op::AccessPolicyGet,
        ] {
            assert!(
                check_op_access(&cfg, op, &mcp_send).is_ok(),
                "{op:?} 纯轮询不拦截"
            );
        }
        assert_eq!(audit_lines(&dir), 1, "纯轮询 op 不写审计");

        // Other（不带 client_origin）按 other 规则判
        let other_send =
            params_with_origin(None, &[("target", json!("wxid_a")), ("text", json!("hi"))]);
        let err_other = check_op_access(&cfg, Op::Send, &other_send).unwrap_err();
        assert_eq!(err_other.code, "access_denied");

        // AccessPolicySet：Mcp 默认拒，Gui/Cli 默认放行（放行在 enabled=true 下会记一条 allow 审计）
        let set_params = params_with_origin(Some("mcp"), &[("text", json!("enabled = true\n"))]);
        assert_eq!(
            check_op_access(&cfg, Op::AccessPolicySet, &set_params)
                .unwrap_err()
                .code,
            "access_denied"
        );
        for origin in ["gui", "cli"] {
            let p = params_with_origin(Some(origin), &[("text", json!("enabled = true\n"))]);
            assert!(check_op_access(&cfg, Op::AccessPolicySet, &p).is_ok());
        }

        // 用 save_policy 落盘新策略后，下一次 check_op_access 立即热生效
        let before = audit_lines(&dir);
        assert!(check_op_access(&cfg, Op::Send, &mcp_send).is_err());
        assert_eq!(audit_lines(&dir), before + 1);
        let new_policy = "enabled = true\naudit_enabled = true\n[mcp]\nsend_message = true\n";
        let saved = save_policy(&dir.policy(), new_policy, None).unwrap();
        assert!(saved.saved && saved.valid);
        assert!(
            check_op_access(&cfg, Op::Send, &mcp_send).is_ok(),
            "改完策略必须立即热生效"
        );
        // enabled=true 下的非纯轮询放行也写审计
        assert_eq!(audit_lines(&dir), before + 2);
    }

    #[test]
    fn config_set_relaxation_narrowing_and_audit_capability() {
        let dir = TempDirGuard::new("cfgset");
        let cfg = dir.cfg();
        let old = "allow=[\"wxid_a\"]\ndraft_mode=true\n";
        std::fs::write(&cfg, old).unwrap();
        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = true\n[mcp]\nchange_policy = false\nmanage_config = true\n",
        )
        .unwrap();

        let relax = params_with_origin(
            Some("mcp"),
            &[
                ("text", json!("allow=[\"*\"]\ndraft_mode=true\n")),
                ("save", json!(true)),
            ],
        );
        let err = check_op_access(&cfg, Op::ConfigSet, &relax).unwrap_err();
        assert_eq!(err.code, "access_denied");
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            old,
            "被门禁拦下时 config 原文件字节绝不变"
        );
        let entries = read_recent_audit(&dir.audit(), 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].capability, "change_policy");
        assert_eq!(entries[0].entry, "op:config_set");
        assert_eq!(entries[0].principal, "mcp");

        // 纯函数层面验证 audit_cap 选择
        let loaded = access::load_policy(&dir.policy());
        let (cap, dec) =
            evaluate_op(&loaded, old, AccessPrincipal::Mcp, Op::ConfigSet, &relax).unwrap();
        assert_eq!(cap, AccessCapability::ChangePolicy);
        assert!(!dec.allowed);

        // 收窄 allow → 放行（manage_config 能力记审计）
        let narrow = params_with_origin(
            Some("mcp"),
            &[
                ("text", json!("allow=[]\ndraft_mode=true\n")),
                ("save", json!(true)),
            ],
        );
        assert!(check_op_access(&cfg, Op::ConfigSet, &narrow).is_ok());
        let entries2 = read_recent_audit(&dir.audit(), 10);
        assert_eq!(entries2.len(), 2);
        assert_eq!(entries2[1].capability, "manage_config");
        assert!(entries2[1].allowed);

        // save=false 只预检：放宽文本也放行（且不写 config）
        let mut dry = relax.clone();
        dry.insert("save".into(), json!(false));
        assert!(check_op_access(&cfg, Op::ConfigSet, &dry).is_ok());
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), old);

        // 数字 0/1 或字符串 "true"/"false" 的 save 与业务 get_bool 对齐：save=1 仍按真实保存查放宽
        let mut numeric_save = relax.clone();
        numeric_save.insert("save".into(), json!(1));
        assert_eq!(
            check_op_access(&cfg, Op::ConfigSet, &numeric_save)
                .unwrap_err()
                .code,
            "access_denied"
        );

        // manage_config=false 时普通 ConfigGet 也被拒，AccessPolicyGet（cap None）仍放行
        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = true\n[mcp]\nmanage_config = false\n",
        )
        .unwrap();
        let mcp_origin = params_with_origin(Some("mcp"), &[]);
        assert_eq!(
            check_op_access(&cfg, Op::ConfigGet, &mcp_origin)
                .unwrap_err()
                .code,
            "access_denied"
        );
        assert!(check_op_access(&cfg, Op::AccessPolicyGet, &mcp_origin).is_ok());
    }

    #[test]
    fn broken_policy_enters_safe_mode_codes() {
        let dir = TempDirGuard::new("broken");
        let cfg = dir.cfg();
        std::fs::write(dir.policy(), "enabled = \"bad\"\n").unwrap();

        let mcp = params_with_origin(
            Some("mcp"),
            &[("target", json!("wxid_a")), ("text", json!("hi"))],
        );
        assert!(
            check_op_access(&cfg, Op::Read, &mcp).is_ok(),
            "损坏安全模式放行只读以便排查"
        );
        assert_eq!(
            check_op_access(&cfg, Op::Send, &mcp).unwrap_err().code,
            "access_policy_broken"
        );
        assert_eq!(
            check_op_access(&cfg, Op::AccessPolicySet, &mcp)
                .unwrap_err()
                .code,
            "access_policy_broken"
        );
    }

    #[test]
    fn audit_never_leaks_body_query_sql_or_config_text_and_truncates_target() {
        let dir = TempDirGuard::new("privacy");
        let cfg = dir.cfg();
        std::fs::write(&cfg, "allow=[\"wxid_old\"]\ndraft_mode=true\n").unwrap();
        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = true\n[mcp]\nsend_message = false\nchange_policy = false\n",
        )
        .unwrap();

        let send = params_with_origin(
            Some("mcp"),
            &[
                ("target", json!("wxid_target1")),
                ("text", json!("绝密正文内容")),
                ("query", json!("绝密搜索关键词")),
                ("keyword", json!("机密keyword")),
                ("sql", json!("SELECT secret FROM message")),
            ],
        );
        assert_eq!(
            check_op_access(&cfg, Op::Send, &send).unwrap_err().code,
            "access_denied"
        );

        // 长 target（含多字节中文）截断到 128 字符且不 panic
        let long_target = "会话".repeat(100); // 200 个字符
        let long_send = params_with_origin(
            Some("mcp"),
            &[("target", json!(long_target)), ("text", json!("正文X"))],
        );
        assert!(check_op_access(&cfg, Op::Send, &long_send).is_err());

        // ConfigSet 带整份 TOML（含私密字符串与 allow 目标）被拒
        let secret_marker = "wxid_PRIVATE_SECRET_MARKER_9988";
        let cfg_secret = params_with_origin(
            Some("mcp"),
            &[
                (
                    "text",
                    json!(format!("allow=[\"{secret_marker}\"]\ndraft_mode=true\n")),
                ),
                ("save", json!(true)),
            ],
        );
        assert_eq!(
            check_op_access(&cfg, Op::ConfigSet, &cfg_secret)
                .unwrap_err()
                .code,
            "access_denied"
        );

        // 纯轮询不写审计
        for op in [Op::Status, Op::ExportStatus] {
            assert!(check_op_access(&cfg, op, &send).is_ok());
        }

        let raw = std::fs::read_to_string(dir.audit()).unwrap();
        assert!(raw.contains("access_denied"));
        assert!(raw.contains("wxid_target1"));
        assert!(raw.contains("\"capability\":\"change_policy\""));
        for leak in [
            "绝密正文内容",
            "绝密搜索关键词",
            "机密keyword",
            "SELECT secret",
            secret_marker,
            "draft_mode=true",
        ] {
            assert!(!raw.contains(leak), "审计文件绝不能泄漏 {leak}: {raw}");
        }

        let entries = read_recent_audit(&dir.audit(), 10);
        assert_eq!(entries.len(), 3, "只有 3 次非豁免拒绝写审计，纯轮询不写");
        assert_eq!(entries[1].target.chars().count(), 128);
        assert!(long_target.starts_with(&entries[1].target));
    }

    #[test]
    fn audit_disabled_suppresses_even_denials() {
        let dir = TempDirGuard::new("noaudit");
        let cfg = dir.cfg();
        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = false\n[mcp]\nsend_message = false\n",
        )
        .unwrap();
        let p = params_with_origin(Some("mcp"), &[("target", json!("wxid_a"))]);
        assert_eq!(
            check_op_access(&cfg, Op::Send, &p).unwrap_err().code,
            "access_denied"
        );
        assert!(
            !dir.audit().exists(),
            "audit_enabled=false 时拒绝也不写审计文件"
        );
    }
}
