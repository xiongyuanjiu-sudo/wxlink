//! MCP 访问控制准入层（access gate）：工具归类、参数感知判定、列表过滤、准入审计与来源标记。
//!
//! 本模块在 live 与纯离线（`--no-default-features`）构建下都编译生效，且刻意只依赖
//! `std` / `serde_json` / `wxlink_paths`：
//! - 不引 `wxlink_core`，避免离线构建拉入注入与数据库后端；
//! - 所有判定与审计函数都接收显式 `LoadedPolicy` 或路径参数，单测无需改进程环境变量，
//!   也不会读写真实 `access-policy.toml` / `bot-config.toml` / 审计文件。
//!
//! 与 engine 访问控制的关系：MCP 本地先过一道准入（覆盖本地 UIA / catalog / vault / push /
//! bot 控制端点等不经过 engine 或走独立端点的工具）；转发给 engine 的请求再统一打上
//! `client_origin = "mcp"`（见 `with_mcp_origin`），由 engine 按同一策略文件做第二层校验。

use serde_json::{Map, Value};
use wxlink_paths::access::{
    access_audit_path, evaluate_config_save, evaluate_loaded, make_audit_entry,
    record_access_audit, AccessCapability, AccessDecision, AccessPrincipal, LoadedPolicy,
};

/// 纯状态自查/轮询工具：即使策略开启且调用被放行，也不写「允许」审计，避免周期轮询刷爆审计文件。
/// 被拒绝时仍照常记录（安全事件不能因为入口是状态接口就漏记）。
fn is_status_poll_tool(name: &str) -> bool {
    matches!(
        name,
        "wx_status" | "wx_access_status" | "wx_export_status" | "wx_watch_status"
    )
}

fn allow(note: &str) -> AccessDecision {
    AccessDecision {
        allowed: true,
        code: "ok".into(),
        message: note.to_string(),
    }
}

/// 工具名 -> 访问控制能力的固定映射；`None` 表示访问控制永不拦截、永不从列表隐藏。
///
/// 关键取舍（与 engine `Op::access_capability()` 对齐，避免两层打架）：
/// - `wx_bot_status` 归 `None`：只读查 bot 运行状态，engine 对 `bot_status` 明确不拦截；
///   关掉 `manage_config` 时仍应能自查 bot 是否在跑。`wx_bot_drafts` 才归 `ManageConfig`（engine 同）。
/// - `wx_watch_*` 与 `wx_selftest_push` 是 MCP 本地推送机制（不转发 engine op），按提示归入 `ReadChat`；
///   `wx_watch_status` 在审计里另按纯状态轮询豁免放行记录。
/// - `wx_uia_open` 只把桌面微信当前会话切到指定会话、不输入也不发送任何文字，归 `ReadContacts`；
///   engine 不管外部 UIA 调用，MCP 本地定 `ReadContacts` 不与 engine 规则冲突。
/// - `wx_uia_draft` / `wx_uia_send` 归 `SendMessage`；它们之上还叠加 `uia_policy` 的
///   `[mcp].enable_uia_write` 写门控，两道门都过才会执行。
/// - `wx_vault_*` 五个工具在 `vault_tools.rs` 全是只读查询已落盘的明文扩展库/撤回归档，
///   不做解密写盘：`wx_vault_recalls` 是撤回归档消息读取归 `ReadChat`，其余四个归 `ReadContacts`。
/// - `wx_catalog_*` 四个工具在 `catalog_tools.rs` 全是只读检索本地档案 SQLite（无导出落盘工具），
///   全部归 `ReadChat`。
/// - `wx_export_status` 归 `ExportData`：导出权限关闭时不暴露进行中的导出进度；同时它属于状态轮询，
///   放行时不写审计，避免轮询刷爆审计。
/// - `InjectOps` / `ProcessControl` 在 MCP 工具表里没有对应入口（属 CLI / engine 管理操作），
///   因此不出现在下表；`wx_access_status` 仍展示全部 8 项能力。
pub fn tool_capability(name: &str) -> Option<AccessCapability> {
    use AccessCapability::{ExportData, ManageConfig, ReadChat, ReadContacts, SendMessage};
    match name {
        "wx_status" | "wx_access_status" | "wx_bot_status" => None,

        "wx_read"
        | "wx_sessions"
        | "wx_watch_start"
        | "wx_watch_stop"
        | "wx_watch_status"
        | "wx_selftest_push"
        | "wx_vault_recalls"
        | "wx_catalog_conversations"
        | "wx_catalog_search"
        | "wx_catalog_timeline"
        | "wx_catalog_stats" => Some(ReadChat),

        "wx_search"
        | "wx_contacts"
        | "wx_moments"
        | "wx_favorites"
        | "wx_group_members"
        | "wx_tables"
        | "wx_vault_moments"
        | "wx_vault_favorites"
        | "wx_vault_group_members"
        | "wx_vault_contacts"
        | "wx_uia_status"
        | "wx_uia_conversations"
        | "wx_uia_messages"
        | "wx_uia_search"
        | "wx_uia_open" => Some(ReadContacts),

        "wx_backup" | "wx_export_start" | "wx_export_status" | "wx_export_cancel" => {
            Some(ExportData)
        }

        "wx_send" | "wx_uia_send" | "wx_uia_draft" | "wx_bot_approve" => Some(SendMessage),

        "wx_config_get" | "wx_config_set" | "wx_bot_start" | "wx_bot_stop" | "wx_bot_mute"
        | "wx_bot_mood" | "wx_bot_test" | "wx_bot_drafts" | "wx_bot_reject" => Some(ManageConfig),

        _ => None,
    }
}

/// 参数感知的准入判定（纯函数，不读盘、不写审计）。
///
/// - `wx_status` / `wx_access_status` 永远放行（含策略损坏安全模式）。
/// - `wx_send` 且 `dry_run=true` 放行：只做目标解析预检、不发消息；实际白名单仍由 service/engine 校验。
/// - `wx_config_set` 走 `evaluate_config_save`：先查 `ManageConfig`，`save=true`（默认）且存在
///   放宽白名单/开 UIA 写/关草稿审批/开常驻注入时，再查对 MCP 默认关闭的 `ChangePolicy`。
/// - 其余按 `tool_capability` 走 `evaluate_loaded`（内部已处理策略损坏 `access_policy_broken` 与总开关 `enabled`）。
pub fn evaluate_tool(
    loaded: &LoadedPolicy,
    bot_config_old_toml: &str,
    name: &str,
    args: &Value,
) -> AccessDecision {
    if name == "wx_status" || name == "wx_access_status" {
        return allow("状态与访问控制自查接口不受拦截");
    }
    if name == "wx_send" && args.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return allow("wx_send dry_run=true 只读预检豁免 access gate（不实际发送，目标白名单仍由 service/engine 校验）");
    }
    if name == "wx_config_set" {
        let new_toml = args.get("text").and_then(Value::as_str).unwrap_or("");
        let save = args.get("save").and_then(Value::as_bool).unwrap_or(true);
        return evaluate_config_save(
            loaded,
            AccessPrincipal::Mcp,
            bot_config_old_toml,
            new_toml,
            save,
        );
    }
    match tool_capability(name) {
        Some(cap) => evaluate_loaded(loaded, AccessPrincipal::Mcp, cap),
        None => allow("该工具不在访问控制拦截范围内"),
    }
}

/// 按当前策略过滤 `tools/list` 结果（只改传入的克隆副本，不动 `tools::list_all()` 模板）。
///
/// `wx_config_set` 的可见性只看 `ManageConfig` 是否允许，不在 list 时读盘解析 `bot-config.toml`
/// 做放宽检测：列表过滤只是隐藏入口，真正的放宽拦截在每次 `call` 时结合磁盘旧配置强制执行。
pub fn filter_tools_list(mut list: Value, loaded: &LoadedPolicy) -> Value {
    let empty_args = Value::Object(Map::new());
    if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            if name == "wx_status" || name == "wx_access_status" {
                return true;
            }
            match tool_capability(name) {
                None => true,
                Some(AccessCapability::ManageConfig) if name == "wx_config_set" => {
                    evaluate_loaded(loaded, AccessPrincipal::Mcp, AccessCapability::ManageConfig)
                        .allowed
                }
                Some(_) => evaluate_tool(loaded, "", name, &empty_args).allowed,
            }
        });
    }
    list
}

/// 审计落盘判定：被拒绝必记；策略开启（`enabled=true`）时被放行的非状态轮询工具也记（准入审计）。
/// 无能力归属（`tool_capability` 为 `None`）的工具不会被拦，也不记放行审计。
pub fn should_audit(loaded: &LoadedPolicy, name: &str, decision: &AccessDecision) -> bool {
    if !loaded.policy.audit_enabled {
        return false;
    }
    if !decision.allowed {
        return true;
    }
    loaded.policy.enabled && tool_capability(name).is_some() && !is_status_poll_tool(name)
}

/// 提取审计 `target`：只取 `target` / `wxid` / `username` 字符串的前 128 个字符。
/// 绝不把 `text` / `query` / `keyword` / `sql` / `path` 等正文或敏感参数写进审计。
pub fn audit_target(args: &Value) -> String {
    args.get("target")
        .or_else(|| args.get("wxid"))
        .or_else(|| args.get("username"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(128)
        .collect()
}

/// 记录准入审计（entry 语义是「是否允许进入该工具」，不代表消息已送达或业务执行成功）。
pub fn record_gate_audit(
    loaded: &LoadedPolicy,
    name: &str,
    args: &Value,
    decision: &AccessDecision,
) {
    if !should_audit(loaded, name, decision) {
        return;
    }
    let cap = tool_capability(name).unwrap_or(AccessCapability::ManageConfig);
    let entry = make_audit_entry(
        AccessPrincipal::Mcp,
        cap,
        name,
        audit_target(args),
        decision,
    );
    record_access_audit(&access_audit_path(&loaded.path), &entry);
}

/// `wx_access_status` 的内层 JSON 载荷（纯函数，供 `ok_to_content` 包装）。
pub fn status_value(loaded: &LoadedPolicy) -> Value {
    let subject = loaded.policy.subject(AccessPrincipal::Mcp);
    let effective = loaded.policy.effective(AccessPrincipal::Mcp);
    let capabilities: Vec<Value> = AccessCapability::ALL
        .iter()
        .map(|cap| {
            let gate = evaluate_loaded(loaded, AccessPrincipal::Mcp, *cap);
            serde_json::json!({
                "name": cap.as_str(),
                "label": cap.label_zh(),
                "allowed": effective.get(*cap),
                "explicit": subject.get(*cap),
                "gate_allowed": gate.allowed,
                "gate_code": gate.code,
                "description": cap.description_zh(),
            })
        })
        .collect();

    let message = if let Some(err) = &loaded.broken_error {
        format!(
            "访问控制策略文件损坏，当前处于损坏安全模式（{err}）：只读聊天、读通讯录/扩展与配置管理临时放行以便修复，\
             发送/导出/放宽策略等其余受控能力返回 access_policy_broken（看各项 gate_allowed / gate_code）。\
             请用文本编辑器修复 {} 并保存，立即生效；本工具与 wx_status 不受拦截。",
            loaded.path.display()
        )
    } else if !loaded.policy.enabled {
        "访问控制总开关未开启，当前所有能力按原规则放行；change_policy 默认对 MCP 关闭仅在 enabled=true 后生效。\
         本工具与 wx_status 不受访问控制拦截。"
            .to_string()
    } else {
        let denied: Vec<&str> = AccessCapability::ALL
            .iter()
            .filter(|cap| !effective.get(**cap))
            .map(|cap| cap.label_zh())
            .collect();
        if denied.is_empty() {
            "访问控制总开关已开启（enabled=true），当前 MCP 主体 8 项能力均处于允许状态；本工具与 wx_status 不受拦截。"
                .to_string()
        } else {
            format!(
                "访问控制总开关已开启（enabled=true），当前 MCP 主体被关闭的能力：{}。\
                 收到 access_denied 时不要反复重试对应工具；wx_send 的 dry_run=true 预检仍豁免。\
                 如需调整请由本机用户在 GUI「配置 → 访问控制」或策略文件中开启。",
                denied.join("、")
            )
        }
    };

    serde_json::json!({
        "ok": true,
        "enabled": loaded.policy.enabled,
        "audit_enabled": loaded.policy.audit_enabled,
        "path": loaded.path.display().to_string(),
        "exists": loaded.exists,
        "broken_error": loaded.broken_error,
        "rev": loaded.rev,
        "principal": AccessPrincipal::Mcp.as_str(),
        "capabilities": capabilities,
        "message": message,
    })
}

/// 给发往 engine 的请求参数 Map 打上 `client_origin = "mcp"`（覆盖已有值），供 engine 侧同源策略判定主体。
#[cfg(feature = "live")]
pub fn with_mcp_origin(mut map: Map<String, Value>) -> Map<String, Value> {
    map.insert(
        wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
        Value::String(AccessPrincipal::Mcp.as_str().to_string()),
    );
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use wxlink_paths::access::{policy_to_toml, AccessPolicy};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-mcp-gate-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("创建临时目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn policy_file(dir: &Path, policy: &AccessPolicy) -> LoadedPolicy {
        let p = dir.join("access-policy.toml");
        std::fs::write(&p, policy_to_toml(policy)).expect("写临时策略文件");
        wxlink_paths::access::load_policy(&p)
    }

    fn default_loaded(dir: &Path) -> LoadedPolicy {
        wxlink_paths::access::load_policy(&dir.join("access-policy.toml"))
    }

    fn listed_names(v: &Value) -> Vec<String> {
        v["tools"]
            .as_array()
            .expect("tools 必须是数组")
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn all_46_declared_tools_have_explicit_capability_mapping() {
        use AccessCapability::{ExportData, ManageConfig, ReadChat, ReadContacts, SendMessage};
        let expected: [(&str, Option<AccessCapability>); 46] = [
            ("wx_status", None),
            ("wx_access_status", None),
            ("wx_bot_status", None),
            ("wx_read", Some(ReadChat)),
            ("wx_sessions", Some(ReadChat)),
            ("wx_watch_start", Some(ReadChat)),
            ("wx_watch_stop", Some(ReadChat)),
            ("wx_watch_status", Some(ReadChat)),
            ("wx_selftest_push", Some(ReadChat)),
            ("wx_vault_recalls", Some(ReadChat)),
            ("wx_catalog_conversations", Some(ReadChat)),
            ("wx_catalog_search", Some(ReadChat)),
            ("wx_catalog_timeline", Some(ReadChat)),
            ("wx_catalog_stats", Some(ReadChat)),
            ("wx_search", Some(ReadContacts)),
            ("wx_contacts", Some(ReadContacts)),
            ("wx_moments", Some(ReadContacts)),
            ("wx_favorites", Some(ReadContacts)),
            ("wx_group_members", Some(ReadContacts)),
            ("wx_tables", Some(ReadContacts)),
            ("wx_vault_moments", Some(ReadContacts)),
            ("wx_vault_favorites", Some(ReadContacts)),
            ("wx_vault_group_members", Some(ReadContacts)),
            ("wx_vault_contacts", Some(ReadContacts)),
            ("wx_uia_status", Some(ReadContacts)),
            ("wx_uia_conversations", Some(ReadContacts)),
            ("wx_uia_messages", Some(ReadContacts)),
            ("wx_uia_search", Some(ReadContacts)),
            ("wx_uia_open", Some(ReadContacts)),
            ("wx_backup", Some(ExportData)),
            ("wx_export_start", Some(ExportData)),
            ("wx_export_status", Some(ExportData)),
            ("wx_export_cancel", Some(ExportData)),
            ("wx_send", Some(SendMessage)),
            ("wx_uia_send", Some(SendMessage)),
            ("wx_uia_draft", Some(SendMessage)),
            ("wx_bot_approve", Some(SendMessage)),
            ("wx_config_get", Some(ManageConfig)),
            ("wx_config_set", Some(ManageConfig)),
            ("wx_bot_start", Some(ManageConfig)),
            ("wx_bot_stop", Some(ManageConfig)),
            ("wx_bot_mute", Some(ManageConfig)),
            ("wx_bot_mood", Some(ManageConfig)),
            ("wx_bot_test", Some(ManageConfig)),
            ("wx_bot_drafts", Some(ManageConfig)),
            ("wx_bot_reject", Some(ManageConfig)),
        ];

        let all = crate::tools::list_all();
        let declared = listed_names(&all);
        assert_eq!(declared.len(), 46, "声明工具总数应为 46");
        assert_eq!(expected.len(), 46);
        for (name, cap) in expected {
            assert!(
                declared.iter().any(|n| n == name),
                "期望表里的 {name} 未在 list_all 声明"
            );
            assert_eq!(tool_capability(name), cap, "{name} 能力归类不符");
        }
        for name in &declared {
            assert!(
                expected.iter().any(|(n, _)| n == name),
                "list_all 里的 {name} 漏了期望归类"
            );
        }
        assert_eq!(tool_capability("wx_not_a_real_tool"), None);
    }

    #[test]
    fn filter_tools_list_default_policy_keeps_everything_and_never_pollutes_template() {
        let tmp = TempDir::new("default-list");
        let loaded = default_loaded(tmp.path());
        assert!(!loaded.exists && !loaded.policy.enabled);

        let full = crate::tools::list_all();
        let filtered = filter_tools_list(full.clone(), &loaded);
        assert_eq!(listed_names(&filtered).len(), 46);
        assert_eq!(crate::tools::list_all(), full, "过滤不得污染 list_all 模板");
        assert!(listed_names(&filtered).contains(&"wx_access_status".to_string()));
    }

    #[cfg(feature = "live")]
    #[test]
    fn live_tools_list_counts_under_uia_gate_and_default_access_policy() {
        let hidden = crate::tools::list_with_uia_write(false);
        let hidden_names = listed_names(&hidden);
        assert_eq!(hidden_names.len(), 44, "UIA 写关 + 默认策略应为 44 个工具");
        assert!(hidden_names.contains(&"wx_access_status".to_string()));
        assert!(!hidden_names.contains(&"wx_uia_send".to_string()));
        assert!(!hidden_names.contains(&"wx_uia_draft".to_string()));

        let full = crate::tools::list_with_uia_write(true);
        assert_eq!(
            listed_names(&full).len(),
            46,
            "UIA 写开 + 默认策略应为 46 个工具"
        );
    }

    #[cfg(not(feature = "live"))]
    #[test]
    fn offline_tools_list_has_11_tools_including_access_status() {
        let v = crate::tools::list();
        let names = listed_names(&v);
        assert_eq!(names.len(), 11, "纯离线默认应为 11 个工具: {names:?}");
        assert!(names.contains(&"wx_access_status".to_string()));
        assert!(names.contains(&"wx_status".to_string()));
        assert!(names.iter().all(|n| crate::tools::is_offline_tool(n)));
    }

    #[test]
    fn filter_tools_list_hides_denied_tools_but_keeps_status_selfcheck() {
        let tmp = TempDir::new("filter-deny");
        let mut policy = AccessPolicy {
            enabled: true,
            ..AccessPolicy::default()
        };
        policy.mcp.send_message = Some(false);
        policy.mcp.read_contacts = Some(false);
        policy.mcp.manage_config = Some(false);
        let loaded = policy_file(tmp.path(), &policy);

        let mut base = crate::tools::list_all();
        if let Some(arr) = base["tools"].as_array_mut() {
            arr.retain(|t| {
                !matches!(
                    t["name"].as_str(),
                    Some("wx_uia_send") | Some("wx_uia_draft")
                )
            });
        }
        let filtered = filter_tools_list(base, &loaded);
        let names = listed_names(&filtered);

        assert!(!names.contains(&"wx_send".to_string()));
        assert!(!names.contains(&"wx_bot_approve".to_string()));
        assert!(!names.contains(&"wx_search".to_string()));
        assert!(!names.contains(&"wx_contacts".to_string()));
        assert!(!names.contains(&"wx_config_get".to_string()));
        assert!(!names.contains(&"wx_config_set".to_string()));
        assert!(
            !names.contains(&"wx_uia_send".to_string()),
            "UIA 写门控关闭时两道门叠加仍隐藏"
        );

        for must in [
            "wx_status",
            "wx_access_status",
            "wx_bot_status",
            "wx_read",
            "wx_sessions",
            "wx_backup",
        ] {
            assert!(
                names.contains(&must.to_string()),
                "{must} 应保留: {names:?}"
            );
        }
    }

    #[test]
    fn send_message_gate_blocks_real_send_but_exempts_dry_run() {
        let tmp = TempDir::new("send-deny");
        let mut policy = AccessPolicy {
            enabled: true,
            ..AccessPolicy::default()
        };
        policy.mcp.send_message = Some(false);
        let loaded = policy_file(tmp.path(), &policy);

        let d = evaluate_tool(
            &loaded,
            "",
            "wx_send",
            &json!({"target": "wxid_a", "text": "hi"}),
        );
        assert!(!d.allowed);
        assert_eq!(d.code, wxlink_paths::access::ACCESS_DENIED_CODE);

        let d = evaluate_tool(
            &loaded,
            "",
            "wx_send",
            &json!({"target": "wxid_a", "text": "hi", "dry_run": true}),
        );
        assert!(d.allowed && d.code == "ok", "dry_run=true 必须豁免: {d:?}");

        let d = evaluate_tool(
            &loaded,
            "",
            "wx_send",
            &json!({"target": "wxid_a", "text": "hi", "dry_run": false}),
        );
        assert!(!d.allowed);

        assert!(!evaluate_tool(&loaded, "", "wx_uia_send", &json!({})).allowed);
        assert!(!evaluate_tool(&loaded, "", "wx_uia_draft", &json!({})).allowed);
        assert!(!evaluate_tool(&loaded, "", "wx_bot_approve", &json!({"id": 1})).allowed);
    }

    #[test]
    fn export_data_gate_blocks_backup_and_status_visibility() {
        let tmp = TempDir::new("export-deny");
        let mut policy = AccessPolicy {
            enabled: true,
            ..AccessPolicy::default()
        };
        policy.mcp.export_data = Some(false);
        let loaded = policy_file(tmp.path(), &policy);

        assert!(!evaluate_tool(&loaded, "", "wx_backup", &json!({"out_path": "x"})).allowed);
        assert!(!evaluate_tool(&loaded, "", "wx_export_start", &json!({})).allowed);
        assert!(!evaluate_tool(&loaded, "", "wx_export_cancel", &json!({})).allowed);

        let filtered = filter_tools_list(crate::tools::list_all(), &loaded);
        let names = listed_names(&filtered);
        assert!(!names.contains(&"wx_backup".to_string()));
        assert!(!names.contains(&"wx_export_start".to_string()));
        assert!(!names.contains(&"wx_export_status".to_string()));
        assert!(names.contains(&"wx_status".to_string()));
        assert!(names.contains(&"wx_access_status".to_string()));
    }

    #[test]
    fn change_policy_default_false_blocks_all_relaxations_but_allows_narrowing() {
        let tmp = TempDir::new("relax");
        let policy = AccessPolicy {
            enabled: true,
            ..AccessPolicy::default()
        };
        let loaded = policy_file(tmp.path(), &policy);
        assert!(!loaded.policy.effective(AccessPrincipal::Mcp).change_policy);

        let old = "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = false\n";

        for new_toml in [
            "allow = [\"*\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = false\n",
            "allow = [\"wxid_a\", \"wxid_b\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = false\n",
        ] {
            let d = evaluate_tool(
                &loaded,
                old,
                "wx_config_set",
                &json!({"text": new_toml}),
            );
            assert!(!d.allowed, "放宽 allow 必须被拒: {new_toml}");
            assert_eq!(d.code, "access_denied");
            assert!(d.message.contains("allow"), "message 应点名 allow: {}", d.message);
        }

        let uia_new = "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = true\n";
        let d = evaluate_tool(&loaded, old, "wx_config_set", &json!({"text": uia_new}));
        assert!(!d.allowed && d.message.contains("enable_uia_write"));

        let draft_new = "allow = [\"wxid_a\"]\ndraft_mode = false\nresident = false\n[mcp]\nenable_uia_write = false\n";
        let d = evaluate_tool(&loaded, old, "wx_config_set", &json!({"text": draft_new}));
        assert!(!d.allowed && d.message.contains("draft_mode"));

        let resident_new = "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = true\n[mcp]\nenable_uia_write = false\n";
        let d = evaluate_tool(
            &loaded,
            old,
            "wx_config_set",
            &json!({"text": resident_new}),
        );
        assert!(!d.allowed && d.message.contains("resident"));

        // 收窄 allow、保留 draft_mode=true：安全收窄不是放宽，必须放行
        let narrow =
            "allow = []\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = false\n";
        assert!(evaluate_tool(&loaded, old, "wx_config_set", &json!({"text": narrow})).allowed);

        // 只改普通字段放行
        let normal = "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\nreply_in_group = true\n[mcp]\nenable_uia_write = false\n";
        assert!(evaluate_tool(&loaded, old, "wx_config_set", &json!({"text": normal})).allowed);

        // save=false 纯校验即使包含放宽也放行
        let d = evaluate_tool(
            &loaded,
            old,
            "wx_config_set",
            &json!({"text": "allow = [\"*\"]\n", "save": false}),
        );
        assert!(d.allowed, "save=false 纯校验只查 ManageConfig: {d:?}");

        // save 省略默认 true
        let default_save_relax = evaluate_tool(
            &loaded,
            old,
            "wx_config_set",
            &json!({"text": "allow = [\"*\"]\n"}),
        );
        assert!(
            !default_save_relax.allowed,
            "省略 save 默认 true，放宽仍须被拒"
        );

        // manage_config=false 时连 save=false 也拒绝
        let mut p2 = policy;
        p2.mcp.manage_config = Some(false);
        let loaded2 = policy_file(tmp.path(), &p2);
        let d = evaluate_tool(
            &loaded2,
            old,
            "wx_config_set",
            &json!({"text": normal, "save": false}),
        );
        assert!(!d.allowed && d.code == "access_denied");

        // 列表可见性取舍：manage_config 允许但 change_policy 默认 false 时，wx_config_set 仍出现在列表
        let loaded_default_cp = policy_file(
            tmp.path(),
            &AccessPolicy {
                enabled: true,
                ..AccessPolicy::default()
            },
        );
        let names = listed_names(&filter_tools_list(
            crate::tools::list_all(),
            &loaded_default_cp,
        ));
        assert!(names.contains(&"wx_config_set".to_string()));
    }

    #[test]
    fn broken_policy_safe_mode_denies_send_and_write_but_allows_selfcheck() {
        let tmp = TempDir::new("broken");
        let p = tmp.path().join("access-policy.toml");
        std::fs::write(&p, "enabled = true\n[mcp\nbad toml").unwrap();
        let loaded = wxlink_paths::access::load_policy(&p);
        assert!(loaded.broken_error.is_some());

        let d = evaluate_tool(&loaded, "", "wx_send", &json!({"target": "a", "text": "b"}));
        assert!(!d.allowed && d.code == wxlink_paths::access::POLICY_BROKEN_CODE);
        assert!(evaluate_tool(&loaded, "", "wx_read", &json!({})).allowed);
        assert!(evaluate_tool(&loaded, "", "wx_status", &json!({})).allowed);
        assert!(evaluate_tool(&loaded, "", "wx_access_status", &json!({})).allowed);
    }

    #[test]
    fn audit_records_denials_without_leaking_text_or_keyword_and_skips_status_polls() {
        let tmp = TempDir::new("audit-leak");
        let mut policy = AccessPolicy {
            enabled: true,
            audit_enabled: true,
            ..AccessPolicy::default()
        };
        policy.mcp.send_message = Some(false);
        policy.mcp.read_contacts = Some(false);
        let loaded = policy_file(tmp.path(), &policy);
        let bot_cfg = tmp.path().join("bot-config.toml");
        std::fs::write(&bot_cfg, "allow = []\n").unwrap();

        let send_args = json!({
            "target": "wxid_target_ok_to_log",
            "text": "机密正文",
            "keyword": "秘密关键词",
            "path": "C:\\secret\\path",
        });
        let denied =
            crate::impl_tools::check_access_gate_at(&loaded.path, &bot_cfg, "wx_send", &send_args)
                .expect("send_message=false 必须拒绝并返回错误 content");
        assert_eq!(denied["isError"], true);
        let inner: Value =
            serde_json::from_str(denied["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["code"], "access_denied");

        let search_args = json!({"keyword": "秘密关键词"});
        let denied_search = crate::impl_tools::check_access_gate_at(
            &loaded.path,
            &bot_cfg,
            "wx_search",
            &search_args,
        )
        .expect("read_contacts=false 必须拒绝 wx_search");
        assert_eq!(denied_search["isError"], true);

        // 策略开启时放行的普通工具记一条 allowed=true 准入审计；纯状态轮询不记放行审计
        assert!(crate::impl_tools::check_access_gate_at(
            &loaded.path,
            &bot_cfg,
            "wx_read",
            &json!({"target": "wxid_reader"})
        )
        .is_none());
        for poll in [
            "wx_status",
            "wx_access_status",
            "wx_export_status",
            "wx_watch_status",
        ] {
            assert!(crate::impl_tools::check_access_gate_at(
                &loaded.path,
                &bot_cfg,
                poll,
                &json!({})
            )
            .is_none());
        }

        let audit_file = wxlink_paths::access::access_audit_path(&loaded.path);
        assert!(
            audit_file.starts_with(tmp.path()),
            "审计文件必须落在临时目录: {audit_file:?}"
        );
        let raw = std::fs::read_to_string(&audit_file).expect("读临时审计文件");
        assert!(raw.contains("wx_send"), "审计应含工具名: {raw}");
        assert!(raw.contains("access_denied"), "审计应含拒绝码: {raw}");
        assert!(raw.contains("wx_search"), "审计应含被拒的 wx_search: {raw}");
        assert!(!raw.contains("机密正文"), "审计绝不能泄漏 text 正文: {raw}");
        assert!(!raw.contains("秘密关键词"), "审计绝不能泄漏 keyword: {raw}");
        assert!(!raw.contains("secret"), "审计绝不能泄漏 path: {raw}");

        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // wx_send 拒绝 + wx_search 拒绝 + wx_read 放行 = 3 条（4 个状态轮询均不写）
        assert_eq!(lines.len(), 3, "状态轮询不得刷放行审计: {raw}");
        assert_eq!(lines[0]["target"], "wxid_target_ok_to_log");
        assert_eq!(lines[0]["principal"], "mcp");
        assert_eq!(lines[1]["entry"], "wx_search");
        assert_eq!(lines[1]["target"], "", "keyword 不能充当 target");
        assert_eq!(lines[2]["entry"], "wx_read");
        assert_eq!(lines[2]["allowed"], true);
    }

    #[test]
    fn audit_target_truncates_to_128_chars_and_respects_audit_enabled_false() {
        let long = "a".repeat(200);
        let args = json!({"target": long});
        assert_eq!(audit_target(&args).chars().count(), 128);
        assert_eq!(audit_target(&json!({"target": 123})), "");
        assert_eq!(audit_target(&json!({"text": "正文"})), "");

        let tmp = TempDir::new("audit-off");
        let mut policy = AccessPolicy {
            enabled: true,
            audit_enabled: false,
            ..AccessPolicy::default()
        };
        policy.mcp.send_message = Some(false);
        let loaded = policy_file(tmp.path(), &policy);
        let d = evaluate_tool(&loaded, "", "wx_send", &json!({}));
        assert!(!d.allowed);
        assert!(!should_audit(&loaded, "wx_send", &d));
        record_gate_audit(&loaded, "wx_send", &json!({}), &d);
        assert!(!wxlink_paths::access::access_audit_path(&loaded.path).exists());
    }

    #[test]
    fn access_status_value_reports_effective_and_explicit_and_broken_hints() {
        let tmp = TempDir::new("status-val");
        let loaded_off = default_loaded(tmp.path());
        let v = status_value(&loaded_off);
        assert_eq!(v["ok"], true);
        assert_eq!(v["enabled"], false);
        assert_eq!(v["principal"], "mcp");
        assert_eq!(v["exists"], false);
        assert_eq!(v["broken_error"], Value::Null);
        let msg = v["message"].as_str().unwrap();
        assert!(
            msg.contains("访问控制总开关未开启，当前所有能力按原规则放行"),
            "{msg}"
        );
        assert!(
            msg.contains("change_policy") && msg.contains("enabled=true"),
            "{msg}"
        );
        let caps = v["capabilities"].as_array().unwrap();
        assert_eq!(caps.len(), 8);
        for item in caps {
            assert!(item["name"].is_string());
            assert!(item["label"].is_string());
            assert!(item["allowed"].is_boolean());
            assert!(item.get("explicit").is_some());
        }
        let cp = caps.iter().find(|c| c["name"] == "change_policy").unwrap();
        assert_eq!(cp["explicit"], Value::Null);
        assert_eq!(cp["allowed"], false, "change_policy 对 MCP 默认 false");

        let mut policy = AccessPolicy {
            enabled: true,
            ..AccessPolicy::default()
        };
        policy.mcp.send_message = Some(false);
        let loaded_on = policy_file(tmp.path(), &policy);
        let v = status_value(&loaded_on);
        assert_eq!(v["enabled"], true);
        let caps = v["capabilities"].as_array().unwrap();
        let send = caps.iter().find(|c| c["name"] == "send_message").unwrap();
        assert_eq!(send["allowed"], false);
        assert_eq!(send["explicit"], false);
        let read = caps.iter().find(|c| c["name"] == "read_chat").unwrap();
        assert_eq!(read["allowed"], true);
        assert_eq!(read["explicit"], Value::Null);

        let p = tmp.path().join("access-policy.toml");
        std::fs::write(&p, "enabled = not_bool").unwrap();
        let loaded_broken = wxlink_paths::access::load_policy(&p);
        let v = status_value(&loaded_broken);
        assert!(v["broken_error"].is_string());
        assert!(v["message"].as_str().unwrap().contains("损坏安全模式"));
    }

    #[cfg(feature = "live")]
    #[test]
    fn with_mcp_origin_sets_and_overrides_client_origin() {
        let mut m = Map::new();
        m.insert("target".into(), json!("wxid_a"));
        let m = with_mcp_origin(m);
        assert_eq!(m[wxlink_paths::access::CLIENT_ORIGIN_KEY], "mcp");
        assert_eq!(m["target"], "wxid_a");

        let mut m2 = Map::new();
        m2.insert("client_origin".into(), json!("gui"));
        let m2 = with_mcp_origin(m2);
        assert_eq!(m2["client_origin"], "mcp");
    }
}
