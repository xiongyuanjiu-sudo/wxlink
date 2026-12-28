use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use wxlink_paths::access::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-access-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        Self(dir)
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn enabled_policy() -> AccessPolicy {
    AccessPolicy {
        enabled: true,
        ..AccessPolicy::default()
    }
}

#[test]
fn default_template_parses_and_disabled_policy_allows_all() {
    let tpl = default_policy_toml();
    let policy = validate_policy_text(tpl).expect("默认模板必须可解析");
    assert!(!policy.enabled, "默认模板总开关默认关闭以保持兼容");
    assert!(policy.audit_enabled);
    let dir = TempDir::new("disabled");
    let p = dir.join("access-policy.toml");
    std::fs::write(&p, tpl).unwrap();
    let loaded = load_policy(&p);
    assert!(loaded.exists && loaded.broken_error.is_none());
    for principal in AccessPrincipal::ALL {
        for cap in AccessCapability::ALL {
            let d = evaluate_loaded(&loaded, principal, cap);
            assert!(d.allowed, "enabled=false 时全部放行: {principal:?} {cap:?}");
        }
    }
}

#[test]
fn effective_defaults_protect_ai_policy_change_only() {
    let p = enabled_policy();
    for principal in [AccessPrincipal::Mcp, AccessPrincipal::Other] {
        let eff = p.effective(principal);
        for cap in AccessCapability::ALL {
            let expected = cap != AccessCapability::ChangePolicy;
            assert_eq!(eff.get(cap), expected, "{principal:?} {cap:?} 默认值不对");
        }
    }
    for principal in [AccessPrincipal::Cli, AccessPrincipal::Gui] {
        let eff = p.effective(principal);
        for cap in AccessCapability::ALL {
            assert!(eff.get(cap), "{principal:?} {cap:?} 本机默认应开");
        }
    }
}

#[test]
fn capability_and_principal_parsing_and_params_origin() {
    assert_eq!(AccessCapability::ALL.len(), 8);
    for cap in AccessCapability::ALL {
        assert_eq!(AccessCapability::parse(cap.as_str()), Some(cap));
    }
    assert_eq!(
        AccessCapability::parse("SEND"),
        Some(AccessCapability::SendMessage)
    );
    assert_eq!(
        AccessCapability::parse("export"),
        Some(AccessCapability::ExportData)
    );
    assert_eq!(AccessCapability::parse("bogus"), None);

    assert_eq!(AccessPrincipal::parse("AI"), Some(AccessPrincipal::Mcp));
    assert_eq!(AccessPrincipal::parse("cli"), Some(AccessPrincipal::Cli));
    let params = serde_json::Map::from_iter([(CLIENT_ORIGIN_KEY.to_string(), json!("mcp"))]);
    assert_eq!(AccessPrincipal::from_params(&params), AccessPrincipal::Mcp);
    assert_eq!(
        AccessPrincipal::from_params(&serde_json::Map::new()),
        AccessPrincipal::Other
    );

    let mut sp = SubjectPolicy::default();
    assert_eq!(sp.get(AccessCapability::SendMessage), None);
    sp.set(AccessCapability::SendMessage, Some(false));
    assert_eq!(sp.get(AccessCapability::SendMessage), Some(false));
    assert!(!sp
        .resolved(AccessPrincipal::Cli)
        .get(AccessCapability::SendMessage));
}

#[test]
fn strict_validation_rejects_typos_and_wrong_types() {
    for bad in [
        "enabled = true\nsend_mesage = false\n",
        "enabled = true\nmcp = { send_mesage = false }\n",
        "enabled = \"yes\"\n",
        "[mcp]\nsend_message = \"off\"\n",
    ] {
        assert!(
            validate_policy_text(bad).is_err(),
            "非法策略应被拒绝: {bad}"
        );
    }
    let ok = "enabled = true\n[cli]\nsend_message = false\n[mcp]\nchange_policy = true\n";
    let p = validate_policy_text(ok).expect("合法部分覆盖应通过");
    assert!(p.enabled);
    assert_eq!(p.mcp.change_policy, Some(true));
    assert!(!p
        .effective(AccessPrincipal::Cli)
        .get(AccessCapability::SendMessage));
}

#[test]
fn evaluate_rules_enforced_and_broken_file_safe_mode() {
    let mut policy = enabled_policy();
    policy.mcp.send_message = Some(false);
    policy.cli.send_message = Some(false);
    let dir = TempDir::new("eval");
    let path = dir.join("access-policy.toml");
    std::fs::write(&path, toml::to_string(&policy).unwrap()).unwrap();
    let loaded = load_policy(&path);
    assert!(loaded.broken_error.is_none(), "{:?}", loaded.broken_error);

    let deny_mcp = evaluate_loaded(&loaded, AccessPrincipal::Mcp, AccessCapability::SendMessage);
    assert!(!deny_mcp.allowed);
    assert_eq!(deny_mcp.code, ACCESS_DENIED_CODE);
    assert!(
        deny_mcp.message.contains("发送") || deny_mcp.message.contains("消息"),
        "{}",
        deny_mcp.message
    );
    assert!(
        deny_mcp.message.contains(path.to_str().unwrap()),
        "拒绝原因应给出策略文件路径: {}",
        deny_mcp.message
    );

    assert!(evaluate_loaded(&loaded, AccessPrincipal::Mcp, AccessCapability::ReadChat).allowed);
    // 默认 mcp.change_policy=false 单独验证：
    assert!(
        !evaluate_loaded(
            &loaded,
            AccessPrincipal::Mcp,
            AccessCapability::ChangePolicy
        )
        .allowed
    );
    assert!(!evaluate_loaded(&loaded, AccessPrincipal::Cli, AccessCapability::SendMessage).allowed);
    assert!(evaluate_loaded(&loaded, AccessPrincipal::Gui, AccessCapability::SendMessage).allowed);

    // 损坏策略文件的安全模式：只读与修复配置可用，写/导出/注入/进程/改策略全部拒绝
    std::fs::write(&path, "[mcp]\nsend_message = \"bad-bool\"\n").unwrap();
    let broken = load_policy(&path);
    assert!(broken.broken_error.is_some());
    for cap in [
        AccessCapability::ReadChat,
        AccessCapability::ReadContacts,
        AccessCapability::ManageConfig,
    ] {
        assert!(
            evaluate_loaded(&broken, AccessPrincipal::Mcp, cap).allowed,
            "损坏时 {cap:?} 应可用以读或修复"
        );
    }
    for cap in [
        AccessCapability::SendMessage,
        AccessCapability::ExportData,
        AccessCapability::ChangePolicy,
        AccessCapability::InjectOps,
        AccessCapability::ProcessControl,
    ] {
        let d = evaluate_loaded(&broken, AccessPrincipal::Mcp, cap);
        assert!(
            !d.allowed && d.code == POLICY_BROKEN_CODE,
            "损坏时 MCP {cap:?} 应拒绝: {d:?}"
        );
    }
    for principal in [AccessPrincipal::Cli, AccessPrincipal::Gui] {
        let d = evaluate_loaded(&broken, principal, AccessCapability::ChangePolicy);
        assert!(
            d.allowed,
            "损坏时本机 {principal:?} 必须能修复策略文件，否则形成死锁"
        );
        assert!(!evaluate_loaded(&broken, principal, AccessCapability::SendMessage).allowed);
    }
}

#[test]
fn relaxations_detect_allow_widening_and_safety_toggles() {
    let old = "targets = []\nallow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = false\n";
    let add_allow =
        "targets = []\nallow = [\"wxid_a\", \"wxid_b\"]\ndraft_mode = true\nresident = false\n";
    assert!(
        !config_policy_relaxations(old, add_allow).is_empty(),
        "新增 allow 目标算放宽"
    );
    let star_allow = "allow = [\"*\"]\n";
    assert!(
        !config_policy_relaxations(old, star_allow).is_empty(),
        "allow 加 * 算放宽"
    );
    let shrink_allow = "targets = []\nallow = []\ndraft_mode = true\nresident = false\n";
    assert!(
        config_policy_relaxations(old, shrink_allow).is_empty(),
        "收窄 allow 不算放宽"
    );
    let same_allow = "targets = []\nallow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\n";
    assert!(
        config_policy_relaxations(old, same_allow).is_empty(),
        "白名单未变不算放宽"
    );

    for relaxed in [
        "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = false\n[mcp]\nenable_uia_write = true\n",
        "allow = [\"wxid_a\"]\ndraft_mode = false\nresident = false\n",
        "allow = [\"wxid_a\"]\ndraft_mode = true\nresident = true\n",
    ] {
        assert!(!config_policy_relaxations(old, relaxed).is_empty(), "安全开关放宽应被识别: {relaxed}");
    }
    assert!(
        !config_policy_relaxations("broken [", add_allow).is_empty(),
        "解析失败保守按有放宽处理"
    );
}

#[test]
fn evaluate_config_save_blocks_ai_self_escalation_but_allows_narrowing_and_dry_validate() {
    let dir = TempDir::new("self-escalate");
    let path = dir.join("access-policy.toml");
    std::fs::write(&path, toml::to_string(&enabled_policy()).unwrap()).unwrap();
    let loaded = load_policy(&path);
    let old = "allow = [\"wxid_a\"]\ndraft_mode = true\n[mcp]\nenable_uia_write = false\n";

    let deny_widen = evaluate_config_save(
        &loaded,
        AccessPrincipal::Mcp,
        old,
        "allow = [\"*\"]\ndraft_mode = true\n",
        true,
    );
    assert!(!deny_widen.allowed && deny_widen.code == ACCESS_DENIED_CODE);
    assert!(
        deny_widen.message.contains("allow"),
        "{}",
        deny_widen.message
    );

    assert!(
        evaluate_config_save(
            &loaded,
            AccessPrincipal::Mcp,
            old,
            "allow = [\"*\"]\n",
            false
        )
        .allowed,
        "纯校验不落盘应放行"
    );

    assert!(
        evaluate_config_save(
            &loaded,
            AccessPrincipal::Mcp,
            old,
            "allow = []\ndraft_mode = true\n",
            true
        )
        .allowed,
        "收窄白名单且不动其它安全开关应允许"
    );
    assert!(
        !evaluate_config_save(
            &loaded,
            AccessPrincipal::Mcp,
            old,
            "allow = [\"wxid_a\"]\nenable_uia_write = true\n",
            true
        )
        .allowed
    );
    assert!(
        evaluate_config_save(
            &loaded,
            AccessPrincipal::Cli,
            old,
            "allow = [\"*\"]\n",
            true
        )
        .allowed,
        "CLI 默认允许改白名单"
    );

    // 关掉 mcp.manage_config 后普通配置也不给改
    let mut strict_p = enabled_policy();
    strict_p.mcp.manage_config = Some(false);
    std::fs::write(&path, toml::to_string(&strict_p).unwrap()).unwrap();
    let strict_loaded = load_policy(&path);
    assert!(
        !evaluate_config_save(
            &strict_loaded,
            AccessPrincipal::Mcp,
            old,
            "reply_in_group = true\n",
            true
        )
        .allowed
    );

    // 总开关关闭时即使有放宽也不拦
    std::fs::write(&path, default_policy_toml()).unwrap();
    let disabled_loaded = load_policy(&path);
    assert!(
        evaluate_config_save(
            &disabled_loaded,
            AccessPrincipal::Mcp,
            old,
            "allow = [\"*\"]\n",
            true
        )
        .allowed
    );
}

#[test]
fn save_policy_cas_validation_noop_and_backup_work() {
    let dir = TempDir::new("save");
    let path = dir.join("nested").join("access-policy.toml");

    let missing = load_policy(&path);
    assert!(!missing.exists && missing.rev.is_empty() && missing.broken_error.is_none());
    assert!(
        validate_policy_text(&missing.raw_text).is_ok(),
        "不存在时提供可编辑的默认模板文本"
    );

    let bad = save_policy(&path, "enabled = \"bad\"\n", None).unwrap();
    assert!(!bad.saved && !bad.valid && !bad.problems.is_empty() && !bad.conflict);
    assert!(!path.exists(), "非法策略绝不创建目标文件");

    let first_text = "enabled = true\naudit_enabled = true\n";
    let first = save_policy(&path, first_text, None).unwrap();
    assert!(first.saved && first.valid && !first.conflict && !first.unchanged);
    assert_eq!(first.rev, policy_rev(first_text));
    assert!(path.is_file());
    assert!(
        !dir.join("nested").join("access-policy.toml.bak").exists(),
        "首次创建无需备份"
    );

    // 错误 base_rev 冲突：不改文件也不生成备份
    let conflict = save_policy(&path, "enabled = false\n", Some("wrong-rev")).unwrap();
    assert!(conflict.conflict && !conflict.saved);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), first_text);
    assert!(!dir.join("nested").join("access-policy.toml.bak").exists());

    // 正确 base_rev 写入生成备份；相同内容 noop 不改 mtime
    let second_text = "enabled = true\n";
    let second = save_policy(&path, second_text, Some(&first.rev)).unwrap();
    assert!(second.saved && !second.conflict && !second.unchanged);
    let bak = dir.join("nested").join("access-policy.toml.bak");
    assert!(bak.is_file(), "覆盖旧文件前应生成 .bak");
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), first_text);

    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let noop = save_policy(&path, second_text, Some(&second.rev)).unwrap();
    assert!(noop.saved && noop.unchanged);
    let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after, "noop 不应改动文件 mtime");

    let reload = load_policy(&path);
    assert!(reload.policy.enabled && reload.broken_error.is_none());
    let leftover_tmp: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "保存后不应残留临时文件: {leftover_tmp:?}"
    );
}

#[test]
fn paths_and_audit_roundtrip_and_corrupt_line_tolerance() {
    let cfg = Path::new(r"C:\root\config\bot-config.toml");
    let expected = PathBuf::from(r"C:\root\config\access-policy.toml");
    assert_eq!(policy_path_for_config(cfg), expected);

    let dir = TempDir::new("audit");
    let audit = dir.join("sub").join("access-audit.jsonl");
    for i in 0..4 {
        record_access_audit(
            &audit,
            &AccessAuditEntry {
                ts: format!("2026-12-28 10:00:0{i}"),
                principal: "mcp".into(),
                capability: "send_message".into(),
                entry: "wx_send".into(),
                target: "wxid_demo".into(),
                allowed: i % 2 == 1,
                code: if i % 2 == 1 { "ok" } else { ACCESS_DENIED_CODE }.into(),
            },
        );
    }
    // 混入坏行后读取应跳过坏行不 panic
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&audit)
        .unwrap();
    writeln!(f, "{{not valid json").unwrap();
    drop(f);

    let all = read_recent_audit(&audit, 10);
    assert_eq!(all.len(), 4);
    let last2 = read_recent_audit(&audit, 2);
    assert_eq!(last2.len(), 2);
    assert_eq!(last2[0].ts, "2026-12-28 10:00:02");
    assert_eq!(last2[1].ts, "2026-12-28 10:00:03");
    assert!(read_recent_audit(&audit, 0).is_empty());
}

#[test]
fn policy_to_toml_and_snapshot_json_shapes() {
    let mut p = enabled_policy();
    p.mcp.send_message = Some(false);
    p.mcp.change_policy = Some(false);
    p.cli.export_data = Some(true);
    let text = policy_to_toml(&p);
    let back = validate_policy_text(&text).expect("policy_to_toml 必须可解析");
    assert_eq!(back, p, "policy_to_toml 往返后策略一致");

    let dir = TempDir::new("snapshot");
    let path = dir.join("config").join("access-policy.toml");
    save_policy(&path, &text, None).unwrap();
    let loaded = load_policy(&path);
    let snap = policy_snapshot_json(&loaded, 5);
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["enabled"], true);
    assert_eq!(snap["exists"], true);
    assert_eq!(snap["mcp_missing"], serde_json::Value::Null);
    assert_eq!(snap["effective"]["mcp"]["send_message"], false);
    assert_eq!(snap["effective"]["mcp"]["read_chat"], true);
    assert_eq!(snap["effective"]["gui"]["change_policy"], true);
    assert_eq!(snap["broken_error"], serde_json::Value::Null);
    assert!(snap["recent"].is_array());
}

#[test]
fn relaxations_cover_session_draft_mode_raw_allow_and_corrupt_old_toml() {
    let old_global_on = "allow = []\ndraft_mode = true\n";
    let add_session_off = "allow = []\ndraft_mode = true\n[sessions.wxid_a]\ndraft_mode = false\n";
    assert!(
        !config_policy_relaxations(old_global_on, add_session_off).is_empty(),
        "单会话覆盖 draft_mode = false 必须视为放宽"
    );

    let old_sess_on = "allow = []\ndraft_mode = false\n[sessions.wxid_a]\ndraft_mode = true\n";
    let drop_sess_on = "allow = []\ndraft_mode = false\n";
    assert!(
        !config_policy_relaxations(old_sess_on, drop_sess_on).is_empty(),
        "全局 draft_mode=false 时删掉单会话 draft_mode=true 覆盖必须视为放宽"
    );

    let old_ws_allow = "allow = [\" * \"]\ndraft_mode = true\n";
    let new_star_allow = "allow = [\"*\"]\ndraft_mode = true\n";
    assert!(
        !config_policy_relaxations(old_ws_allow, new_star_allow).is_empty(),
        "allow 不应 trim，\" * \" 改为 \"*\" 是真实放宽"
    );

    assert!(
        !config_policy_relaxations("not = [valid toml", "allow = []\ndraft_mode = false\n")
            .is_empty(),
        "现有配置损坏时必须保守按潜在放宽处理"
    );

    let loaded = LoadedPolicy {
        path: PathBuf::from("access-policy.toml"),
        exists: true,
        policy: enabled_policy(),
        broken_error: None,
        raw_text: String::new(),
        rev: String::new(),
    };
    let (cap, d) = evaluate_config_save_with_cap(
        &loaded,
        AccessPrincipal::Mcp,
        old_global_on,
        add_session_off,
        true,
    );
    assert!(!d.allowed);
    assert_eq!(cap, AccessCapability::ChangePolicy);
}

#[test]
fn save_policy_first_create_cas_and_custom_extension_backup_and_tail_read() {
    let dir = TempDir::new("cas-ext-tail");
    let path = dir.join("access.custom");
    let v1 = default_policy_toml();
    let v2 = v1.replace("enabled = false", "enabled = true");

    let r1 = save_policy(&path, v1, Some("")).unwrap();
    assert!(r1.saved && !r1.conflict);

    // 文件已存在时，携带 Some("")（首创期望不存在）必须报冲突而非覆盖。
    let race = save_policy(&path, &v2, Some("")).unwrap();
    assert!(!race.saved && race.conflict);

    let r2 = save_policy(&path, &v2, Some(&r1.rev)).unwrap();
    assert!(r2.saved);
    let bak = dir.join("access.custom.bak");
    assert!(bak.is_file(), "非 .toml 后缀应保留完整文件名后追加 .bak");
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), v1);

    // > 512 KiB 审计文件经 seek 只读尾部仍能准确取回最后 2 条。
    let audit = dir.join("big-audit.jsonl");
    let mut content = String::new();
    let pad = "p".repeat(120);
    for i in 0..3000 {
        let entry = AccessAuditEntry {
            ts: format!("2026-12-28 12:{:02}:{:02}", (i / 60) % 60, i % 60),
            principal: "mcp".into(),
            capability: "read_chat".into(),
            entry: "op:read".into(),
            target: pad.clone(),
            allowed: true,
            code: "ok".into(),
        };
        content.push_str(&serde_json::to_string(&entry).unwrap());
        content.push('\n');
    }
    assert!(content.len() > 512 * 1024);
    std::fs::write(&audit, content).unwrap();
    let tail = read_recent_audit(&audit, 2);
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].ts, "2026-12-28 12:49:58");
    assert_eq!(tail[1].ts, "2026-12-28 12:49:59");
}
