//! 防撤回通道2（Call-site `E8` 拦截 + Qt 原生角标）的宿主侧共享桥接。
//!
//! 供 `wxlink-engine`（后台常驻桥接循环）和 `wxlink` CLI（单次状态/受控短时实验命令）共用：
//! - payload 调用统一走 `wechat::call_payload_with_profiles`（自带 `INJECT_LOCK`、SHA256+大小精确匹配、
//!   独立 `[recall]` / `[qt]` 的 `verified` 校验分支），不绕过 engine 注入约束。
//! - 原文补全一律走零注入只读快照 `Service::sql`（`db = ""` 跨分库查指定 `Msg_` 表，单库缺表错误按行容忍），
//!   绝不通过 payload 去读消息库。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::payload_ipc as ipc;
use crate::service::{DbResult, Service};
use crate::wechat;
use crate::{Result, WxError};

/// 通道2 运行参数由 profile `[recall]` 维护（2026-12-27 起不再从 `bot-config.toml` 读取）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GuardSettings {
    pub enabled: bool,
    pub all_sessions: bool,
    pub filter_session: String,
    pub dry_run: bool,
    pub badge_enabled: bool,
    pub badge_text: String,
    pub heartbeat_timeout_ms: u64,
}

impl Default for GuardSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            all_sessions: true,
            filter_session: String::new(),
            dry_run: false,
            badge_enabled: true,
            badge_text: "已防撤回".to_string(),
            heartbeat_timeout_ms: 5_000,
        }
    }
}

/// profile `[recall]` 中允许通过运行接口改写的 7 个策略键；RVA/偏移/verified/meta 均不在内。
pub const RECALL_STRATEGY_KEYS: [&str; 7] = [
    "enabled",
    "all_sessions",
    "filter_session",
    "dry_run",
    "badge_enabled",
    "badge_text",
    "heartbeat_timeout_ms",
];

impl GuardSettings {
    pub fn from_recall_profile(p: &crate::profile::RecallProfile) -> Self {
        Self {
            enabled: p.enabled,
            all_sessions: p.all_sessions,
            filter_session: p.filter_session.clone(),
            dry_run: p.dry_run,
            badge_enabled: p.badge_enabled,
            badge_text: p.badge_text.clone(),
            heartbeat_timeout_ms: p.heartbeat_timeout_ms,
        }
    }

    /// 传给 payload 的有效过滤串：全量模式恒为空串（payload 对空过滤匹配全部会话）。
    pub fn effective_filter(&self, svc: &Service) -> crate::Result<String> {
        if self.all_sessions {
            return Ok(String::new());
        }
        let resolved = resolve_session_username(svc, &self.filter_session);
        if resolved.trim().is_empty() {
            return Err(WxError::Other(
                "all_sessions=false 单会话模式要求 filter_session 非空；全量拦截请设 all_sessions=true"
                    .to_string(),
            ));
        }
        Ok(resolved)
    }
}

fn guard_settings_from_doc(doc: &toml::Value, path: &Path) -> crate::Result<GuardSettings> {
    let rg = doc
        .get("recall")
        .cloned()
        .ok_or_else(|| WxError::Other(format!("profile {} 缺少 [recall] 段", path.display())))?;
    let p: crate::profile::RecallProfile = rg
        .try_into()
        .map_err(|e| WxError::Other(format!("[recall] 字段解析失败: {e}")))?;
    p.validate_fields()?;
    if p.enabled && !p.verified {
        return Err(WxError::Other(
            "profile [recall].enabled=true 需要 verified=true".to_string(),
        ));
    }
    Ok(GuardSettings::from_recall_profile(&p))
}

/// 从 profile TOML 文件读取 `[recall]` 通道2 策略（直读磁盘文件，不走 `ProfileSet` 缓存，保证热重载拿到最新值）。
pub fn load_guard_settings_from_profile_file(path: &Path) -> crate::Result<GuardSettings> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| WxError::Other(format!("读取 profile 文件失败 {}: {e}", path.display())))?;
    let doc: toml::Value = toml::from_str(&text)
        .map_err(|e| WxError::Other(format!("profile TOML 语法错误 {}: {e}", path.display())))?;
    guard_settings_from_doc(&doc, path)
}

pub fn profile_rev(text: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(text.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// profile `[ui_enhance]` 中允许通过运行接口改写的 6 个绘制策略键。
pub const UI_ENHANCE_STRATEGY_KEYS: [&str; 6] = [
    "enabled",
    "show_seconds",
    "show_sender_wxid",
    "show_group_role",
    "show_sender_name",
    "placement",
];

fn parse_ui_enhance_from_doc(
    doc: &toml::Value,
) -> std::result::Result<crate::profile::UiEnhanceProfile, String> {
    let uie = match doc.get("ui_enhance") {
        None => crate::profile::UiEnhanceProfile::default(),
        Some(v) if v.is_table() => v
            .clone()
            .try_into::<crate::profile::UiEnhanceProfile>()
            .map_err(|e| format!("[ui_enhance] 字段类型错误: {e}"))?,
        Some(_) => return Err("profile 的 ui_enhance 不是 TOML 表".to_string()),
    };
    uie.validate_fields().map_err(|e| e.to_string())?;
    Ok(uie)
}

/// 校验提交的 profile TOML：只允许改动 `[recall]` 的 7 个策略键（向后兼容入口，丢弃 `[ui_enhance]` 部分返回值）。
pub fn validate_profile_guard_text(
    text: &str,
    base_text: &str,
) -> std::result::Result<GuardSettings, String> {
    validate_profile_policy_text(text, base_text).map(|(gs, _)| gs)
}

/// 校验提交的 profile TOML：只允许改动 `[recall]` 7 个策略键与 `[ui_enhance]` 6 个绘制策略键，
/// 其余任何键值（含 RVA/偏移/`expected_call_hex`/`ret_value`/`verified`/`meta`/`[qt]`/其它段）一律不得改变。
pub fn validate_profile_policy_text(
    text: &str,
    base_text: &str,
) -> std::result::Result<(GuardSettings, crate::profile::UiEnhanceProfile), String> {
    let new_val: toml::Value = toml::from_str(text).map_err(|e| format!("TOML 语法错误: {e}"))?;
    let base_val: toml::Value =
        toml::from_str(base_text).map_err(|e| format!("基准 profile TOML 语法错误: {e}"))?;

    let mut n_strip = new_val.clone();
    let mut b_strip = base_val.clone();
    for doc in [&mut n_strip, &mut b_strip] {
        let Some(root) = doc.as_table_mut() else {
            return Err("profile TOML 根节点不是表".to_string());
        };
        let Some(tbl) = root.get_mut("recall").and_then(|v| v.as_table_mut()) else {
            return Err("profile 缺少 [recall] 表".to_string());
        };
        for k in RECALL_STRATEGY_KEYS {
            tbl.remove(k);
        }
        if let Some(ue_item) = root.get_mut("ui_enhance") {
            let Some(ue_tbl) = ue_item.as_table_mut() else {
                return Err("profile 的 ui_enhance 不是 TOML 表".to_string());
            };
            for k in UI_ENHANCE_STRATEGY_KEYS {
                ue_tbl.remove(k);
            }
            if ue_tbl.is_empty() {
                root.remove("ui_enhance");
            }
        }
    }
    if n_strip != b_strip {
        return Err(
            "该接口只允许修改 [recall] 的 7 个运行策略键与 [ui_enhance] 的 6 个绘制策略键；\
             call_site_rva 等 RVA、偏移、expected_call_hex、ret_value、verified、meta、[qt] 与其它段配置禁止通过运行接口修改"
                .to_string(),
        );
    }

    let rg_val = new_val
        .get("recall")
        .cloned()
        .ok_or_else(|| "profile 缺少 [recall] 段".to_string())?;
    let rg: crate::profile::RecallProfile = rg_val
        .try_into()
        .map_err(|e| format!("[recall] 字段类型错误: {e}"))?;
    rg.validate_fields().map_err(|e| e.to_string())?;
    if rg.enabled && !rg.verified {
        return Err("开启通道2（[recall].enabled=true）要求 [recall].verified=true".to_string());
    }
    if !rg.all_sessions && rg.filter_session.trim().is_empty() {
        return Err(
            "all_sessions=false（单会话过滤模式）时 filter_session 不能为空；全量拦截请设 all_sessions=true"
                .to_string(),
        );
    }
    let uie = parse_ui_enhance_from_doc(&new_val)?;
    Ok((GuardSettings::from_recall_profile(&rg), uie))
}

fn ui_enhance_policy_from_doc(
    doc: &toml::Value,
) -> crate::Result<crate::profile::UiEnhanceProfile> {
    let uie = parse_ui_enhance_from_doc(doc).map_err(WxError::Other)?;
    if uie.active() {
        let qt_verified = doc
            .get("qt")
            .and_then(|q| q.get("verified"))
            .and_then(|v| v.as_bool())
            == Some(true);
        if !qt_verified {
            return Err(WxError::Other(
                "开启微信本体增强绘制需要 profile [qt].verified=true（Qt 函数表适配已验证）"
                    .to_string(),
            ));
        }
    }
    Ok(uie)
}

/// 基于已读出的 profile 文本独立解析 `[recall]` 与 `[ui_enhance]` 两段（同一份文本只解析一次 TOML）。
///
/// 两段各自返回 `Result`：`[recall]` 字段非法不会把原本合法的 `[ui_enhance]` 也拖成默认值。
pub fn parse_profile_policy_sections(
    text: &str,
    path: &Path,
) -> (
    crate::Result<GuardSettings>,
    crate::Result<crate::profile::UiEnhanceProfile>,
) {
    match toml::from_str::<toml::Value>(text) {
        Ok(doc) => (
            guard_settings_from_doc(&doc, path),
            ui_enhance_policy_from_doc(&doc),
        ),
        Err(e) => {
            let msg = format!("profile TOML 语法错误 {}: {e}", path.display());
            (Err(WxError::Other(msg.clone())), Err(WxError::Other(msg)))
        }
    }
}

/// 一次读取 profile 文件得到桥接完整策略（`[recall]` + `[ui_enhance]`），供热重载与启动共用。
pub fn load_bridge_policy_from_profile_file(
    path: &Path,
) -> crate::Result<(GuardSettings, crate::profile::UiEnhanceProfile)> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| WxError::Other(format!("读取 profile 文件失败 {}: {e}", path.display())))?;
    let doc: toml::Value = toml::from_str(&text)
        .map_err(|e| WxError::Other(format!("profile TOML 语法错误 {}: {e}", path.display())))?;
    let gs = guard_settings_from_doc(&doc, path)?;
    let uie = ui_enhance_policy_from_doc(&doc)?;
    Ok((gs, uie))
}

/// 解析当前运行 `Weixin.dll`（经大小+SHA256 精确匹配）对应的 profile TOML 文件路径。
pub fn resolve_current_profile_file(profiles_dir: &Path) -> crate::Result<PathBuf> {
    let main = crate::wechat::main_process()?;
    let dll = crate::wechat::weixin_dll_path(main.pid)?;
    let matched = crate::profile::verify_dll_profile(&dll, profiles_dir)?;
    let ver = matched.meta.weixin_version;
    let direct = profiles_dir.join(format!("{ver}.toml"));
    if direct.is_file() {
        return Ok(direct);
    }
    let rd = std::fs::read_dir(profiles_dir).map_err(|e| {
        WxError::Other(format!(
            "读取 profile 目录失败 {}: {e}",
            profiles_dir.display()
        ))
    })?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(prof) = toml::from_str::<crate::profile::Profile>(&text) {
                if prof.meta.weixin_version == ver {
                    return Ok(p);
                }
            }
        }
    }
    Err(WxError::Other(format!(
        "在 {} 中找不到版本 {ver} 对应的 profile TOML 文件",
        profiles_dir.display()
    )))
}

pub fn payload_call(svc: &Service, op: ipc::Op, timeout: Duration) -> Result<Value> {
    let main = wechat::main_process()?;
    wechat::call_payload_with_profiles(
        main.pid,
        &svc.config.payload_dll,
        &svc.config.injector,
        &svc.config.profiles_dir,
        op,
        timeout,
    )
}

pub fn resolve_session_username(svc: &Service, name_or_id: &str) -> String {
    let raw = name_or_id.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with("Msg_") || raw.contains("@chatroom") || raw.starts_with("wxid_") {
        return raw.to_string();
    }
    match svc.resolve(raw) {
        Ok(c) if !c.username.is_empty() => c.username,
        _ => raw.to_string(),
    }
}

pub fn install(svc: &Service, filter_session: &str, dry_run: bool) -> Result<Value> {
    payload_call(
        svc,
        ipc::Op::RecallGuardInstall {
            filter_session: filter_session.to_string(),
            dry_run,
        },
        Duration::from_secs(15),
    )
}

pub fn uninstall(svc: &Service) -> Result<Value> {
    payload_call(svc, ipc::Op::RecallGuardUninstall, Duration::from_secs(10))
}

pub fn status(svc: &Service) -> Result<Value> {
    payload_call(svc, ipc::Op::RecallGuardStatus, Duration::from_secs(10))
}

#[derive(Debug, Clone)]
pub struct GuardEvent {
    pub server_id: String,
    pub session: String,
    pub ts: i64,
    pub intercepted: bool,
}

pub fn drain(svc: &Service) -> Result<(Vec<GuardEvent>, Value)> {
    let v = payload_call(svc, ipc::Op::RecallGuardDrain, Duration::from_secs(10))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("events").and_then(Value::as_array) {
        for item in arr {
            let server_id = item
                .get("server_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let session = item
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ts = item.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let intercepted = item
                .get("intercepted")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !server_id.is_empty() {
                out.push(GuardEvent {
                    server_id,
                    session,
                    ts,
                    intercepted,
                });
            }
        }
    }
    let st = v.get("status").cloned().unwrap_or_else(|| json!({}));
    Ok((out, st))
}

pub fn qt_inspect(
    svc: &Service,
    allow_unverified: bool,
    limit: usize,
    include_text: bool,
) -> Result<Value> {
    payload_call(
        svc,
        ipc::Op::QtInspect {
            allow_unverified,
            limit: limit.clamp(1, 32768),
            include_text,
        },
        Duration::from_secs(20),
    )
}

pub fn qt_sync_badges(svc: &Service, badges: Vec<ipc::QtBadgeSpec>) -> Result<Value> {
    payload_call(
        svc,
        ipc::Op::QtSyncBadges { badges },
        Duration::from_secs(20),
    )
}

/// 只读拉取当前可见消息行摘要（走常驻 standard 泵，不在每次调用里新起模块）。
pub fn qt_query_chat_rows(svc: &Service) -> Result<Value> {
    payload_call(svc, ipc::Op::QtQueryChatRows, Duration::from_secs(12))
}

/// 下发本体增强标签同步（只创建/原地更新/删除带本工具前缀的 `QLabel`）。
pub fn qt_sync_enhance(svc: &Service, tags: &[ipc::QtEnhanceTagSpec]) -> Result<Value> {
    payload_call(
        svc,
        ipc::Op::QtSyncEnhance {
            tags: tags.to_vec(),
        },
        Duration::from_secs(15),
    )
}

#[derive(Debug, Clone)]
pub struct GuardRecord {
    pub server_id: String,
    pub session: String,
    pub sender: String,
    pub sender_wxid: String,
    pub orig_kind: String,
    pub orig_text: String,
    pub orig_local_id: String,
    pub orig_db: String,
    pub orig_created_at: i64,
    pub recalled_at: i64,
    pub intercepted: bool,
}

fn build_lookup_sql(table: &str, server_id: &str) -> Result<String> {
    let sid = server_id.trim();
    if sid.is_empty() || sid.len() > 25 || !sid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WxError::Other(format!(
            "防撤回事件 server_id 非纯数字，拒绝拼 SQL: {server_id:?}"
        )));
    }
    if !crate::session::is_msg_table(table) {
        return Err(WxError::Other(format!("非法消息表名: {table}")));
    }
    Ok(format!(
        "SELECT m.local_id, m.server_id, m.local_type, m.create_time, hex(m.message_content), \
         m.real_sender_id, n.user_name \
         FROM \"{table}\" AS m LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
         WHERE m.server_id = {sid} LIMIT 2"
    ))
}

fn first_nonempty_row(results: &[DbResult]) -> Option<&DbResult> {
    results
        .iter()
        .find(|r| r.error.is_none() && !r.rows.is_empty())
}

/// 用零注入只读快照按 `server_id` 补全原文；拦截生效时原行仍在库里可直接查到。
pub fn enrich_event(svc: &Service, ev: &GuardEvent) -> Option<GuardRecord> {
    let session = ev.session.trim();
    if session.is_empty()
        || !session.starts_with("wxid_")
            && !session.contains("@chatroom")
            && session != "filehelper"
    {
        // session 可能是其它标准 username；只要不是空/表名也允许 table_of 哈希查，但不拒绝非 wxid 形态
        if session.is_empty() || session.starts_with("Msg_") {
            return None;
        }
    }
    let table = crate::session::table_of(session);
    let sql = build_lookup_sql(&table, &ev.server_id).ok()?;
    let results = svc.sql("", &sql).ok()?;
    let r = first_nonempty_row(&results)?;
    let row = r.rows.first()?;
    if row.len() < 7 {
        return None;
    }
    let local_type: i64 = row[2].parse().unwrap_or(0);
    let create_time: i64 = row[3].parse().unwrap_or(0);
    let body_bytes =
        crate::parse::decode_hex(&row[4]).unwrap_or_else(|| row[4].as_bytes().to_vec());
    let parsed = crate::parse_message(local_type, &body_bytes);

    // 发送者展示：Name2Id 的 user_name 是 wxid；优先用 contact 显示名（零注入）
    let sender_wxid = row[6].clone();
    let sender_id = row[5].parse::<i64>().unwrap_or(0);
    let sender_display = if !sender_wxid.is_empty() {
        svc.resolve(&sender_wxid)
            .ok()
            .map(|c| c.display().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sender_wxid.clone())
    } else {
        format!("id={sender_id}")
    };

    Some(GuardRecord {
        server_id: row[1].clone(),
        session: session.to_string(),
        sender: sender_display,
        sender_wxid,
        orig_kind: parsed.kind,
        orig_text: parsed.text,
        orig_local_id: row[0].clone(),
        orig_db: r.db.clone(),
        orig_created_at: create_time,
        recalled_at: if ev.ts > 0 { ev.ts } else { create_time },
        intercepted: ev.intercepted,
    })
}

pub fn record_to_recall_json(rec: &GuardRecord) -> Value {
    json!({
        "server_id": rec.server_id,
        "tip_local_id": "",
        "tip_text": format!("{} 撤回消息（主动拦截通道）", rec.sender),
        "session": rec.session,
        "sender": rec.sender,
        "sender_wxid": rec.sender_wxid,
        "orig_kind": rec.orig_kind,
        "orig_text": rec.orig_text,
        "orig_local_id": rec.orig_local_id,
        "orig_db": rec.orig_db,
        "orig_created_at": rec.orig_created_at,
        "recalled_at": rec.recalled_at,
        "source": if rec.intercepted { "external" } else { "dry_run" },
        "orig_media_path": "",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_profile_text() -> &'static str {
        r#"meta_test = 1
[meta]
weixin_version = "4.2.1.57"
dll_size = 211900976
dll_sha256 = "ABCD"

[recall]
verified = true
call_site_rva = 0x17AAF3A
target_fn_rva = 0x17AAF90
expected_call_hex = "e8 51 00 00 00"
newmsgid_offset = 0x248
session_offset = 0x270
ret_value = 1
xml_ptr_offset = 0x150
enabled = false
all_sessions = true
filter_session = ""
dry_run = false
badge_enabled = true
badge_text = "已防撤回"
heartbeat_timeout_ms = 5000
"#
    }

    #[test]
    fn guard_settings_from_profile_defaults_and_strategy_validation() {
        let d = GuardSettings::default();
        assert!(!d.enabled && d.badge_enabled && d.all_sessions);
        assert_eq!(d.heartbeat_timeout_ms, 5000);

        let dir = std::env::temp_dir().join(format!(
            "wxlink-guard-prof-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("4.2.1.57.toml");
        std::fs::write(&p, base_profile_text()).unwrap();
        let s = load_guard_settings_from_profile_file(&p).unwrap();
        assert!(!s.enabled && s.all_sessions);
        std::fs::remove_dir_all(&dir).unwrap();

        // 允许改策略键：开启全量 + 心跳超时 8 秒自卸
        let next = base_profile_text()
            .replace("enabled = false", "enabled = true")
            .replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 8000");
        let gs = validate_profile_guard_text(&next, base_profile_text()).unwrap();
        assert!(gs.enabled && gs.all_sessions && gs.heartbeat_timeout_ms == 8000);
        assert_eq!(gs.filter_session, "");

        // 禁止改 RVA / expected_call_hex / verified / meta
        for bad in [
            base_profile_text().replace("call_site_rva = 0x17AAF3A", "call_site_rva = 0x17AAF3B"),
            base_profile_text().replace("verified = true", "verified = false"),
            base_profile_text().replace("dll_size = 211900976", "dll_size = 123"),
            base_profile_text().replace("ret_value = 1", "ret_value = 0"),
        ] {
            let err = validate_profile_guard_text(&bad, base_profile_text()).unwrap_err();
            assert!(
                err.contains("运行策略键"),
                "篡改受保护字段必须被拦截: {err}"
            );
        }

        // all_sessions=false 空过滤拒绝；心跳超时 <2000ms 拒绝；0 禁用超时合法；废弃 idle 键不在白名单
        let bad_filter = base_profile_text().replace("all_sessions = true", "all_sessions = false");
        assert!(validate_profile_guard_text(&bad_filter, base_profile_text()).is_err());
        let bad_hb = base_profile_text()
            .replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 500");
        assert!(validate_profile_guard_text(&bad_hb, base_profile_text()).is_err());
        let hb_off =
            base_profile_text().replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 0");
        assert!(validate_profile_guard_text(&hb_off, base_profile_text()).is_ok());

        let with_legacy_idle = base_profile_text().to_owned() + "auto_unload_idle_secs = 120\n";
        let edited_legacy_idle =
            with_legacy_idle.replace("auto_unload_idle_secs = 120", "auto_unload_idle_secs = 10");
        assert!(
            validate_profile_guard_text(&edited_legacy_idle, &with_legacy_idle).is_err(),
            "已废弃的 auto_unload_idle_secs 不属于可写策略键，改动必须拒绝"
        );
    }

    #[test]
    fn ui_enhance_strategy_keys_allowed_and_rva_or_recall_rva_still_locked() {
        let base = base_profile_text().to_owned()
            + "\n[ui_enhance]\nenabled = false\nshow_seconds = true\nshow_sender_wxid = true\nshow_group_role = true\nshow_sender_name = false\nplacement = \"beside_bubble\"\n";

        // 允许改 [ui_enhance] 6 个策略键
        let next = base
            .replace(
                "[ui_enhance]\nenabled = false",
                "[ui_enhance]\nenabled = true",
            )
            .replace(
                "placement = \"beside_bubble\"",
                "placement = \"below_bubble\"",
            );
        let (gs, uie) = validate_profile_policy_text(&next, &base).unwrap();
        assert!(uie.enabled && uie.show_seconds);
        assert_eq!(uie.placement, "below_bubble");
        assert!(!gs.enabled);

        // 禁止通过该接口改 [ui_enhance] 未知键或 [recall] 的 RVA，也不能偷改 placement 为非白名单值
        let bad_extra = next.replace(
            "placement = \"below_bubble\"",
            "placement = \"below_bubble\"\nevil_rva = 1234",
        );
        assert!(validate_profile_policy_text(&bad_extra, &base).is_err());
        let bad_place = next.replace("below_bubble", "middle_of_screen");
        assert!(validate_profile_policy_text(&bad_place, &base).is_err());
        let bad_recall_rva = next.replace("call_site_rva = 0x17AAF3A", "call_site_rva = 0x17AAF3B");
        assert!(validate_profile_policy_text(&bad_recall_rva, &base).is_err());
        let bad_qt = next.replace("[ui_enhance]", "[qt]\nverified = true\n[ui_enhance]");
        assert!(validate_profile_policy_text(&bad_qt, &base).is_err());
    }

    #[test]
    fn ui_enhance_section_can_be_added_when_absent_in_base() {
        let base = base_profile_text();
        assert!(!base.contains("[ui_enhance]"));
        let next = base.to_owned()
            + "\n[ui_enhance]\nenabled = true\nshow_seconds = true\nshow_sender_wxid = true\n";
        let (_, uie) = validate_profile_policy_text(&next, base).unwrap();
        assert!(uie.enabled && uie.show_sender_wxid);
    }

    #[test]
    fn lookup_sql_rejects_non_numeric_server_id() {
        assert!(build_lookup_sql("Msg_0123456789abcdef0123456789abcdef", "12345").is_ok());
        assert!(build_lookup_sql("Msg_0123456789abcdef0123456789abcdef", "1 OR 1=1").is_err());
        assert!(build_lookup_sql("SessionTable", "123").is_err());
    }

    #[test]
    fn profile_policy_sections_parse_independently_from_one_text() {
        let base = base_profile_text().to_owned()
            + "\n[qt]\nverified = true\n\n[ui_enhance]\nenabled = true\nplacement = \"below_bubble\"\nshow_sender_name = true\n";
        let path = Path::new("fixture.toml");

        let (gs_ok, uie_ok) = parse_profile_policy_sections(&base, path);
        assert!(gs_ok.is_ok());
        let u = uie_ok.expect("合法 [ui_enhance] 必须解析成功");
        assert!(u.enabled && u.show_sender_name);
        assert_eq!(u.placement, "below_bubble");

        // [recall] 字段类型/数值非法时，[ui_enhance] 仍独立解析成功
        for bad_recall in [
            base.replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 100"),
            base.replace("enabled = false", "enabled = \"yes\""),
        ] {
            let (gs_err, uie_still_ok) = parse_profile_policy_sections(&bad_recall, path);
            assert!(gs_err.is_err(), "[recall] 非法必须返回 Err");
            assert!(
                uie_still_ok.is_ok(),
                "[ui_enhance] 合法不应受 [recall] 牵连"
            );

            // 组合接口签名要求两段同时有效，仍应报错；文件加载版也只读一次后走同一判定
            let dir = std::env::temp_dir().join(format!(
                "wxlink-guard-sec-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|t| t.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let fp = dir.join("fixture.toml");
            std::fs::write(&fp, &bad_recall).unwrap();
            assert!(load_bridge_policy_from_profile_file(&fp).is_err());
            assert!(load_guard_settings_from_profile_file(&fp).is_err());
            std::fs::remove_dir_all(&dir).unwrap();
        }

        // [ui_enhance] 非法不影响 [recall] 单独解析成功
        let bad_uie = base.replace("placement = \"below_bubble\"", "placement = \"nowhere\"");
        let (gs_still_ok, uie_err) = parse_profile_policy_sections(&bad_uie, path);
        assert!(gs_still_ok.is_ok());
        assert!(uie_err.is_err());

        // [ui_enhance].active 但 [qt].verified 非 true 时增强段仍按原策略拒绝
        let no_qt_verified = base.replace("[qt]\nverified = true\n", "");
        let (_, uie_unverified) = parse_profile_policy_sections(&no_qt_verified, path);
        assert!(uie_unverified.is_err());

        // 整份 TOML 语法错误时两段都报同一语法错误
        let (gs_syn, uie_syn) = parse_profile_policy_sections("not [ valid", path);
        assert!(gs_syn.unwrap_err().to_string().contains("TOML 语法错误"));
        assert!(uie_syn.unwrap_err().to_string().contains("TOML 语法错误"));
    }
}
