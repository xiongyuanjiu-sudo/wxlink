//! MCP 工具入口分发：离线档案/扩展库本地处理，实时链路按 `live` feature 编译或拒绝。

use serde_json::Value;

#[cfg(any(not(feature = "live"), test))]
const INVALID_PARAMS: i32 = -32602;

/// 纯离线构建中不可用的实时/界面工具名（即 `list_all()` 去掉 `is_offline_tool` 命中的离线工具）。
/// 离线拒绝路径只需查名字，不再为此构建整份 `list_all()` 巨型 DOM；与声明表的同步由单测保证。
/// 这里只写纯字符串字面量，刻意不带 `"name":` 前缀，避免 `doc_lint` 源码扫描误计工具数。
#[cfg(any(not(feature = "live"), test))]
const NON_OFFLINE_TOOLS: &[&str] = &[
    "wx_search",
    "wx_send",
    "wx_read",
    "wx_sessions",
    "wx_contacts",
    "wx_moments",
    "wx_favorites",
    "wx_group_members",
    "wx_uia_status",
    "wx_uia_conversations",
    "wx_uia_messages",
    "wx_uia_search",
    "wx_uia_open",
    "wx_uia_draft",
    "wx_uia_send",
    "wx_watch_start",
    "wx_watch_stop",
    "wx_watch_status",
    "wx_selftest_push",
    "wx_tables",
    "wx_backup",
    "wx_export_start",
    "wx_export_status",
    "wx_export_cancel",
    "wx_bot_start",
    "wx_bot_stop",
    "wx_bot_status",
    "wx_bot_mute",
    "wx_bot_test",
    "wx_bot_mood",
    "wx_bot_drafts",
    "wx_bot_approve",
    "wx_bot_reject",
    "wx_config_get",
    "wx_config_set",
];

/// 生产入口的 access gate：从默认策略路径实时读盘，拒绝时返回 `Ok(isError content)`。
///
/// 选定「gate 在业务参数解析之前」：工具已被策略隐藏/禁用时直接回 `access_denied` /
/// `access_policy_broken`，不先做参数报错分流；策略放行时原有 `-32602` 参数错误完全不变。
pub(crate) fn check_access_gate(name: &str, args: &Value) -> Option<Value> {
    let policy_path = wxlink_paths::access::access_policy_path();
    let bot_path = wxlink_paths::access::bot_config_path();
    check_access_gate_at(&policy_path, &bot_path, name, args)
}

/// 显式路径版 access gate（单测传临时目录路径，绝不读写真实策略/配置/审计文件）。
pub(crate) fn check_access_gate_at(
    policy_path: &std::path::Path,
    bot_config_path: &std::path::Path,
    name: &str,
    args: &Value,
) -> Option<Value> {
    let loaded = wxlink_paths::access::load_policy(policy_path);
    // 只有 wx_config_set 需要磁盘旧配置做放宽对比；其余工具零 bot-config 读盘。
    let bot_old = if name == "wx_config_set" {
        std::fs::read_to_string(bot_config_path).unwrap_or_default()
    } else {
        String::new()
    };
    let decision = crate::access_gate::evaluate_tool(&loaded, &bot_old, name, args);
    // 准入审计记录的是「是否允许进入该工具」，不代表业务已执行或消息已送达。
    crate::access_gate::record_gate_audit(&loaded, name, args, &decision);
    if decision.allowed {
        None
    } else {
        Some(crate::content::error_to_content(
            &wxlink_ipc::ErrorInfo::new(decision.code, decision.message),
        ))
    }
}

pub(crate) fn access_status_tool() -> Value {
    let loaded = wxlink_paths::access::load_policy_default();
    crate::content::ok_to_content(&crate::access_gate::status_value(&loaded))
}

pub fn call(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    match name {
        "wx_catalog_conversations"
        | "wx_catalog_search"
        | "wx_catalog_timeline"
        | "wx_catalog_stats" => {
            if let Some(denied) = check_access_gate(name, args) {
                return Ok(denied);
            }
            crate::catalog_tools::call(name, args)
        }

        "wx_vault_moments"
        | "wx_vault_favorites"
        | "wx_vault_group_members"
        | "wx_vault_contacts"
        | "wx_vault_recalls" => {
            if let Some(denied) = check_access_gate(name, args) {
                return Ok(denied);
            }
            crate::vault_tools::call(name, args)
        }

        // wx_access_status 与 wx_status 都是永不拦截的自查入口，live 与纯离线都本地直接回答。
        "wx_access_status" => Ok(access_status_tool()),

        #[cfg(not(feature = "live"))]
        "wx_status" => Ok(offline_status()),

        // live 分支统一在 impl_tools_live::call 顶部过一次 gate（那里也覆盖 UIA/watch/bot_control 与
        // 直接调 impl_tools_live::call 的调用方），这里不重复 gate，避免双重判定与重复审计。
        #[cfg(feature = "live")]
        other => crate::impl_tools_live::call(other, args),

        #[cfg(not(feature = "live"))]
        other => {
            // 离线工具（is_offline_tool）均已在上方分支处理；走到这里的离线同名工具直接报未知，
            // 非离线/未知工具先过 access gate，策略拒绝时优先返回 access_denied。
            if !crate::tools::is_offline_tool(other) {
                if let Some(denied) = check_access_gate(name, args) {
                    return Ok(denied);
                }
            }
            let known_live = NON_OFFLINE_TOOLS.contains(&other);
            if known_live {
                Err((
                    INVALID_PARAMS,
                    format!("当前 MCP 为纯离线构建（未启用 live feature），不支持实时/界面工具: {other}"),
                ))
            } else {
                Err((INVALID_PARAMS, format!("未知工具: {other}")))
            }
        }
    }
}

#[cfg(not(feature = "live"))]
fn offline_status() -> Value {
    crate::content::ok_to_content(&serde_json::json!({
        "ok": true,
        "mode": "offline-only",
        "engine_running": Value::Null,
        "available_tool_groups": ["catalog", "vault"],
        "note": "纯离线 MCP：仅提供本地档案库、离线扩展库与状态说明；不连接 engine、不探测微信进程、不注入或发送消息",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn non_offline_tools_array_matches_declared_non_offline_set() {
        let v = crate::tools::list_all();
        let mut expected: Vec<&str> = v["tools"]
            .as_array()
            .expect("tools 必须是数组")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .filter(|n| !crate::tools::is_offline_tool(n))
            .collect();
        expected.sort_unstable();

        let mut actual: Vec<&str> = NON_OFFLINE_TOOLS.to_vec();
        actual.sort_unstable();
        assert_eq!(
            actual, expected,
            "离线不可用工具数组必须与声明表非离线集合一致"
        );
        assert_eq!(
            actual.len(),
            35,
            "46 个声明工具减去 11 个离线工具应为 35 个非离线工具"
        );
    }

    #[test]
    fn unknown_tool_is_rejected_cleanly() {
        let err = call("wx_frobnicate", &json!({})).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
        assert!(err.1.contains("frobnicate"));
    }

    #[cfg(not(feature = "live"))]
    #[test]
    fn offline_only_rejects_live_and_uia_tools_without_engine_or_desktop_access() {
        for name in [
            "wx_send",
            "wx_bot_start",
            "wx_uia_send",
            "wx_uia_draft",
            "wx_watch_start",
            "wx_contacts",
            "wx_moments",
        ] {
            let err = call(name, &json!({})).unwrap_err();
            assert_eq!(err.0, INVALID_PARAMS);
            assert!(err.1.contains("纯离线"), "{name}: {err:?}");
        }
    }

    #[cfg(not(feature = "live"))]
    #[test]
    fn offline_status_needs_no_engine() {
        let v = call("wx_status", &json!({})).unwrap();
        let text = v["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("offline-only"), "{v}");
    }

    #[test]
    fn access_status_tool_is_local_and_needs_no_engine() {
        let v = call("wx_access_status", &json!({})).unwrap();
        assert_eq!(v["isError"], false, "{v}");
        let text = v["content"][0]["text"].as_str().unwrap();
        let inner: Value = serde_json::from_str(text).unwrap();
        assert_eq!(inner["ok"], true);
        assert_eq!(inner["principal"], "mcp");
        assert_eq!(inner["capabilities"].as_array().unwrap().len(), 8);
    }

    #[test]
    fn config_set_gate_denial_produces_iserror_content_with_access_denied_code() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-mcp-cfg-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let policy_path = dir.join("access-policy.toml");
        let bot_path = dir.join("bot-config.toml");
        std::fs::write(
            &policy_path,
            wxlink_paths::access::policy_to_toml(&wxlink_paths::access::AccessPolicy {
                enabled: true,
                ..Default::default()
            }),
        )
        .unwrap();
        std::fs::write(&bot_path, "allow = [\"wxid_a\"]\ndraft_mode = true\n").unwrap();

        let out = check_access_gate_at(
            &policy_path,
            &bot_path,
            "wx_config_set",
            &json!({"text": "allow = [\"*\"]\ndraft_mode = true\n"}),
        )
        .expect("change_policy 默认对 MCP 关闭，放宽 allow 必须被 gate 拒绝");
        assert_eq!(out["isError"], true);
        let inner: Value =
            serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["ok"], false);
        assert_eq!(inner["code"], "access_denied");

        // 收窄 allow 放行：返回 None 交给后续业务分发（测试不继续调 forward）
        let ok = check_access_gate_at(
            &policy_path,
            &bot_path,
            "wx_config_set",
            &json!({"text": "allow = []\ndraft_mode = true\n"}),
        );
        assert!(ok.is_none(), "收窄配置不应被 gate 拦截");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
