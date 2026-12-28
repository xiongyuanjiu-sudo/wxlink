//! 访问控制（`access-policy.toml`）独立状态与本地读写。
//!
//! 为什么不放进 `ConfigState` / `bot-config.toml`：策略文件刻意与 bot 配置分离，
//! 防止 AI 通过 `wx_config_set` 顺带篡改自己的门禁；GUI 这里也单独维护草稿、
//! 磁盘基线与 CAS `rev`，不与 bot 配置编辑器的 `dirty`/`saving` 互相干扰。

use std::path::PathBuf;

use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table};
use wxlink_paths::access::{
    access_audit_path, access_policy_path, default_policy_toml, evaluate_loaded, load_policy,
    read_recent_audit, save_policy, validate_policy_text, AccessAuditEntry, AccessCapability,
    AccessDecision, AccessPolicy, AccessPrincipal, LoadedPolicy, SavePolicyResult,
};

pub const CONFLICT_MESSAGE: &str = "策略文件已被外部修改，请点击重新加载后再保存，本次未覆盖";
pub const BROKEN_TOML_HINT: &str = "策略文件 TOML 损坏，请先在下方原文框修复或点击恢复默认模板";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessAction {
    /// 重新读取策略（在线走 `access_policy_get`，离线本地读文件）。
    Load,
    /// 保存或仅校验（`save=false` 只校验不写盘）。
    Save {
        text: String,
        base_rev: Option<String>,
        save: bool,
    },
}

#[derive(Debug, Clone)]
pub struct AccessControlState {
    /// 至少完成过一次读取（含本地读取），供进入分类自动拉取去重。
    pub loaded: bool,
    pub loading: bool,
    pub saving: bool,
    pub path: String,
    pub exists: bool,
    pub broken_error: Option<String>,
    /// 当前磁盘版本号（CAS `base_rev`）。
    pub rev: String,
    /// 最近一次读到的磁盘策略：权限基线只能取磁盘已生效版本，绝不能用草稿给自己放权。
    pub saved_policy: AccessPolicy,
    /// 最近一次读到的磁盘原文，用于 `dirty` 比较与「放弃更改」。
    pub disk_text: String,
    pub draft_text: String,
    pub draft_policy: AccessPolicy,
    /// 草稿 TOML/字段校验错误；非空时禁保存，同时勾选控件也禁改（避免与过期 `draft_policy` 不同步）。
    pub draft_error: Option<String>,
    pub selected_principal: AccessPrincipal,
    pub check_principal: AccessPrincipal,
    pub check_cap: AccessCapability,
    pub check_result: Option<AccessDecision>,
    pub recent: Vec<AccessAuditEntry>,
    /// `(true, msg)` 成功绿条；`(false, msg)` 失败红条。
    pub status_msg: Option<(bool, String)>,
    pub dirty: bool,
    /// 本轮进入「访问控制」分类是否已自动触发过加载（防止加载失败后每帧重发刷爆管道）。
    pub auto_load_done: bool,
    /// 本次在途保存对应的文本：回包时若用户又改了草稿，只更新 `disk_text` 不清新草稿的 `dirty`。
    pub pending_save_text: Option<String>,
}

impl Default for AccessControlState {
    fn default() -> Self {
        let template = default_policy_toml().to_string();
        Self {
            loaded: false,
            loading: false,
            saving: false,
            path: String::new(),
            exists: false,
            broken_error: None,
            rev: String::new(),
            saved_policy: AccessPolicy::default(),
            disk_text: template.clone(),
            draft_text: template,
            draft_policy: AccessPolicy::default(),
            draft_error: None,
            selected_principal: AccessPrincipal::Mcp,
            check_principal: AccessPrincipal::Mcp,
            check_cap: AccessCapability::ChangePolicy,
            check_result: None,
            recent: Vec::new(),
            status_msg: None,
            dirty: false,
            auto_load_done: false,
            pending_save_text: None,
        }
    }
}

fn parse_recent(value: Option<&Value>) -> Vec<AccessAuditEntry> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value::<AccessAuditEntry>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn write_bool_preserving_decor(table: &mut Table, key: &str, want: bool) {
    let old_decor = table
        .get(key)
        .and_then(Item::as_value)
        .map(|v| v.decor().clone());
    let mut val = toml_edit::Value::from(want);
    if let Some(d) = old_decor {
        *val.decor_mut() = d;
    }
    table[key] = Item::Value(val);
}

fn ensure_subject_table<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut Table, String> {
    let root = doc.as_table_mut();
    if root.get(key).is_none_or(Item::is_none) {
        let mut table = Table::new();
        table.set_implicit(false);
        root[key] = Item::Table(table);
    }
    root.get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| format!("策略里的 [{key}] 不是标准 TOML 子表，请先在下方原文框修正"))
}

impl AccessControlState {
    /// 本地读写路径：首次未加载时用 `access_policy_path()` 统一入口
    /// （内部走 `bot_config_path()` → `plan_for_args`，与 engine 同样尊重 `WXLINK_ACCESS_POLICY`
    /// 与 `--config`/`--data-dir`）；已加载过则沿用当前路径，避免掉线回退本地时跳到另一份文件。
    pub fn local_policy_path(&self) -> PathBuf {
        if self.path.trim().is_empty() {
            access_policy_path()
        } else {
            PathBuf::from(&self.path)
        }
    }

    pub fn can_edit_draft(&self) -> bool {
        self.loaded && self.draft_error.is_none() && !self.loading && !self.saving
    }

    pub fn can_save(&self) -> bool {
        self.loaded && !self.saving && !self.loading && self.draft_error.is_none()
    }

    /// 从 engine `access_policy_get` 的 `data` 填充。
    pub fn apply_get_data(&mut self, data: &Value) {
        self.loading = false;
        self.saving = false;
        self.pending_save_text = None;
        if data.get("ok").and_then(Value::as_bool) == Some(false) {
            let msg = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("engine 读取访问策略返回失败");
            self.status_msg = Some((false, format!("读取访问策略失败：{msg}")));
            return;
        }
        let Some(text) = data.get("text").and_then(Value::as_str) else {
            self.status_msg = Some((
                false,
                "读取访问策略响应缺少 text 字段，请点「重新加载」重试".into(),
            ));
            return;
        };
        if let Some(p) = data
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            self.path = p.to_string();
        }
        self.exists = data.get("exists").and_then(Value::as_bool).unwrap_or(false);
        self.rev = data
            .get("rev")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.broken_error = data
            .get("broken_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.recent = parse_recent(data.get("recent"));
        self.loaded = true;
        self.disk_text = text.to_string();
        self.draft_text = text.to_string();
        self.saved_policy = validate_policy_text(text).unwrap_or_default();
        self.draft_policy = self.saved_policy.clone();
        self.reparse_draft();
        self.check_result = None;
        self.status_msg = None;
    }

    /// 从本地 `load_policy` 结果填充（纯离线或 engine 不可用时的本地回退路径）。
    pub fn apply_loaded(&mut self, loaded: &LoadedPolicy) {
        self.loading = false;
        self.saving = false;
        self.pending_save_text = None;
        self.path = loaded.path.display().to_string();
        self.exists = loaded.exists;
        self.rev = loaded.rev.clone();
        self.broken_error = loaded.broken_error.clone();
        self.loaded = true;
        self.disk_text = loaded.raw_text.clone();
        self.draft_text = loaded.raw_text.clone();
        self.saved_policy = if loaded.broken_error.is_some() {
            AccessPolicy::default()
        } else {
            loaded.policy.clone()
        };
        self.draft_policy = loaded.policy.clone();
        self.reparse_draft();
        if self.draft_error.is_none() && loaded.broken_error.is_some() {
            // 读取 IO 失败时 raw_text 可能为空串（空 TOML 语法上能解析成默认策略），不能因此放开勾选框。
            self.draft_error = loaded.broken_error.clone();
        }
        self.recent = read_recent_audit(&access_audit_path(&loaded.path), 20);
        self.check_result = None;
        self.status_msg = None;
    }

    pub fn apply_save_data(&mut self, data: &Value) {
        match serde_json::from_value::<SavePolicyResult>(data.clone()) {
            Ok(res) => self.apply_save_result(&res),
            Err(e) => self.apply_error(format!(
                "保存策略响应解析失败（文件可能已写入，请点「重新加载」核对后再保存）：{e}"
            )),
        }
    }

    pub fn apply_save_result(&mut self, res: &SavePolicyResult) {
        self.saving = false;
        if !res.valid {
            self.pending_save_text = None;
            let detail = if res.problems.is_empty() {
                "策略内容不符合字段要求".to_string()
            } else {
                res.problems.join("\n")
            };
            self.status_msg = Some((false, format!("策略校验未通过，未保存：\n{detail}")));
            return;
        }
        if res.conflict {
            self.pending_save_text = None;
            // 保留旧 rev：用户重载前再次点保存仍会因旧 base_rev 被拦下，绝不静默覆盖外部改动。
            let msg = if res.problems.is_empty() {
                CONFLICT_MESSAGE.to_string()
            } else {
                format!("{CONFLICT_MESSAGE}\n{}", res.problems.join("\n"))
            };
            self.status_msg = Some((false, msg));
            return;
        }
        if res.saved {
            let saved_text = self
                .pending_save_text
                .take()
                .unwrap_or_else(|| self.draft_text.clone());
            self.rev = res.rev.clone();
            if !res.path.trim().is_empty() {
                self.path = res.path.clone();
            }
            self.exists = true;
            self.broken_error = None;
            if let Ok(p) = validate_policy_text(&saved_text) {
                self.saved_policy = p;
            }
            self.disk_text = saved_text;
            self.dirty = self.draft_text != self.disk_text;
            self.check_result = None;
            let msg = if res.unchanged {
                "策略内容未变化，磁盘已是最新"
            } else if self.dirty {
                "上一版策略已保存生效；编辑区还有新的未保存修改"
            } else {
                "访问控制策略已保存并立即生效"
            };
            self.status_msg = Some((true, msg.to_string()));
            return;
        }
        // `save=false` 仅校验通过：saved=false、valid=true、conflict=false。
        self.pending_save_text = None;
        self.status_msg = Some((true, "策略校验通过（仅校验，未写盘）".into()));
    }

    pub fn apply_error(&mut self, msg: String) {
        self.loading = false;
        self.saving = false;
        self.pending_save_text = None;
        self.status_msg = Some((false, msg));
    }

    pub fn discard_changes(&mut self) {
        self.draft_text = self.disk_text.clone();
        self.draft_policy = self.saved_policy.clone();
        self.reparse_draft();
        self.dirty = false;
        self.check_result = None;
        self.status_msg = None;
    }

    pub fn restore_default_template(&mut self) {
        self.set_draft_text(default_policy_toml().to_string());
        self.status_msg = Some((
            true,
            "已把默认模板载入草稿（enabled=false）；确认权限后点「保存访问控制」才会写盘".into(),
        ));
    }

    pub fn set_draft_text(&mut self, text: String) {
        self.draft_text = text;
        self.reparse_draft();
        self.check_result = None;
    }

    fn reparse_draft(&mut self) {
        match validate_policy_text(&self.draft_text) {
            Ok(p) => {
                self.draft_policy = p;
                self.draft_error = None;
            }
            Err(problems) => {
                self.draft_error = Some(problems.join("\n"));
            }
        }
        self.dirty = self.draft_text != self.disk_text;
    }

    pub fn set_root_bool(&mut self, key: &str, value: bool) -> bool {
        if !matches!(key, "enabled" | "audit_enabled") {
            return false;
        }
        self.update_draft_toml(|doc| {
            write_bool_preserving_decor(doc.as_table_mut(), key, value);
            Ok(())
        })
    }

    pub fn set_capability(
        &mut self,
        principal: AccessPrincipal,
        cap: AccessCapability,
        value: bool,
    ) -> bool {
        self.update_draft_toml(|doc| {
            let table = ensure_subject_table(doc, principal.as_str())?;
            write_bool_preserving_decor(table, cap.as_str(), value);
            Ok(())
        })
    }

    pub fn clear_subject_overrides(&mut self, principal: AccessPrincipal) -> bool {
        self.update_draft_toml(|doc| {
            if let Some(table) = doc
                .as_table_mut()
                .get_mut(principal.as_str())
                .and_then(Item::as_table_mut)
            {
                // 只删 8 个能力键、保留子表头与其上的说明注释，比整段删表更能保住用户写的注释。
                for cap in AccessCapability::ALL {
                    table.remove(cap.as_str());
                }
            }
            Ok(())
        })
    }

    fn update_draft_toml(
        &mut self,
        edit: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
    ) -> bool {
        let mut doc: DocumentMut = match self.draft_text.parse() {
            Ok(d) => d,
            Err(e) => {
                self.status_msg = Some((false, format!("{BROKEN_TOML_HINT}（{e}）")));
                return false;
            }
        };
        if let Err(msg) = edit(&mut doc) {
            self.status_msg = Some((false, msg));
            return false;
        }
        self.set_draft_text(doc.to_string());
        true
    }

    /// 自检针对「草稿本身」：草稿修好（`draft_error=None`）即按新草稿判定，不再沿用磁盘损坏标记，
    /// 否则用户在保存修复前永远无法预览修复后的放行效果。
    pub fn broken_error_for_draft(&self) -> Option<String> {
        self.draft_error.clone()
    }

    pub fn run_self_check(&mut self) {
        let loaded = LoadedPolicy {
            path: PathBuf::from(&self.path),
            exists: true,
            policy: self.draft_policy.clone(),
            broken_error: self.broken_error_for_draft(),
            raw_text: self.draft_text.clone(),
            rev: String::new(),
        };
        self.check_result = Some(evaluate_loaded(
            &loaded,
            self.check_principal,
            self.check_cap,
        ));
    }

    /// GUI 本人点保存前（本地或在线发送前共用）的 `Gui/change_policy` 预检。
    ///
    /// 损坏修复例外：文件损坏时 `evaluate_loaded` 对 `ChangePolicy` 一律回 `access_policy_broken`，
    /// 若连修复保存也拦，策略文件就永远锁死在损坏态（AI 又无 `change_policy` 权限）。
    /// 因此损坏时允许 GUI 本人写入「已通过 validate_policy_text 的新文本」完成修复。
    pub fn change_policy_block_reason(current: &LoadedPolicy) -> Option<String> {
        if current.broken_error.is_some() {
            return None;
        }
        let d = evaluate_loaded(
            current,
            AccessPrincipal::Gui,
            AccessCapability::ChangePolicy,
        );
        if d.allowed {
            return None;
        }
        Some(format!(
            "当前策略禁止桌面界面 GUI 修改访问控制（{}）：{}。本次未保存；请用本机文本编辑器修改 {} 后点击「重新加载」，或用本机 CLI 执行 wxlink access 命令调整。",
            d.code,
            d.message,
            current.path.display()
        ))
    }

    pub fn local_load(&mut self) {
        let path = self.local_policy_path();
        let loaded = load_policy(&path);
        self.apply_loaded(&loaded);
    }

    /// 纯离线 / engine 不可用时的本地保存。
    ///
    /// 策略文件只有几 KB，同步读写毫秒级完成，不会卡住 UI；不经过 engine 管道不等于绕过权限：
    /// 本机用户在 GUI 点保存对应 `principal=Gui` 的 `change_policy`，这里先用磁盘最新策略做
    /// `evaluate_loaded` 门禁，再调带 CAS 乐观锁与原子写的 `save_policy`。
    pub fn local_save(&mut self, text: &str, base_rev: Option<&str>, save: bool) {
        if let Err(problems) = validate_policy_text(text) {
            let detail = if problems.is_empty() {
                "策略内容不符合字段要求".to_string()
            } else {
                problems.join("\n")
            };
            self.apply_error(format!("策略校验未通过，未保存：\n{detail}"));
            return;
        }
        let path = self.local_policy_path();
        self.path = path.display().to_string();
        let current = load_policy(&path);
        if let Some(reason) = Self::change_policy_block_reason(&current) {
            self.apply_error(reason);
            return;
        }

        self.saving = true;
        self.status_msg = None;
        self.pending_save_text = Some(text.to_string());
        if !save {
            self.apply_save_result(&SavePolicyResult {
                ok: true,
                saved: false,
                valid: true,
                conflict: false,
                unchanged: false,
                problems: Vec::new(),
                rev: current.rev.clone(),
                path: path.display().to_string(),
            });
            return;
        }

        match save_policy(&path, text, base_rev) {
            Ok(res) => {
                let saved = res.saved;
                self.apply_save_result(&res);
                if saved {
                    let after = load_policy(&path);
                    self.exists = after.exists;
                    self.rev = after.rev;
                    self.broken_error = after.broken_error;
                    self.saved_policy = after.policy;
                    self.disk_text = after.raw_text;
                    self.dirty = self.draft_text != self.disk_text;
                    self.recent = read_recent_audit(&access_audit_path(&path), 20);
                }
            }
            Err(e) => {
                self.apply_error(format!(
                    "写入策略文件失败：{e}（草稿已保留，请检查目录权限后重试）"
                ));
            }
        }
    }

    /// 截图 demo 纯内存夹具：绝不读真实用户磁盘或环境路径。
    #[cfg(any(test, feature = "screenshot"))]
    pub fn fill_demo_fixture(&mut self) {
        use wxlink_paths::access::{policy_to_toml, SubjectPolicy};

        let policy = AccessPolicy {
            enabled: true,
            audit_enabled: true,
            mcp: SubjectPolicy {
                send_message: Some(false),
                export_data: Some(false),
                ..Default::default()
            },
            other: SubjectPolicy {
                export_data: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let text = policy_to_toml(&policy);
        self.path = "C:/Users/demo/AppData/Roaming/wxlink/config/access-policy.toml".to_string();
        self.exists = true;
        self.rev =
            "9b7d0c2f6a1e4d8f0c3b5a7981e2f4d6c8b0a2e4f6c8d0b2a4e6f8c0d2b4a6f8c0d2".to_string();
        self.broken_error = None;
        self.saved_policy = policy.clone();
        self.draft_policy = policy;
        self.disk_text = text.clone();
        self.draft_text = text;
        self.draft_error = None;
        self.selected_principal = AccessPrincipal::Mcp;
        self.check_principal = AccessPrincipal::Mcp;
        self.check_cap = AccessCapability::ChangePolicy;
        self.check_result = None;
        self.recent = vec![
            AccessAuditEntry {
                ts: "2026-12-28 11:59:50".into(),
                principal: "mcp".into(),
                capability: "read_chat".into(),
                entry: "op:read".into(),
                target: "wxid_demo_a".into(),
                allowed: true,
                code: "ok".into(),
            },
            AccessAuditEntry {
                ts: "2026-12-28 11:59:53".into(),
                principal: "mcp".into(),
                capability: "export_data".into(),
                entry: "wx_backup".into(),
                target: "wxid_demo_a".into(),
                allowed: false,
                code: "access_denied".into(),
            },
            AccessAuditEntry {
                ts: "2026-12-28 11:59:56".into(),
                principal: "mcp".into(),
                capability: "send_message".into(),
                entry: "wx_send".into(),
                target: "wxid_demo_a".into(),
                allowed: false,
                code: "access_denied".into(),
            },
            AccessAuditEntry {
                ts: "2026-12-28 11:59:59".into(),
                principal: "other".into(),
                capability: "change_policy".into(),
                entry: "wx_config_set".into(),
                target: String::new(),
                allowed: false,
                code: "access_denied".into(),
            },
        ];
        self.status_msg = None;
        self.loading = false;
        self.saving = false;
        self.loaded = true;
        self.dirty = false;
        self.auto_load_done = true;
        self.pending_save_text = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    use crate::net::{Cmd, NetEvent};
    use crate::state::AppState;
    use wxlink_ipc::proto::ErrorInfo;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-gui-access-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn loaded_from_text(path: PathBuf, text: &str) -> LoadedPolicy {
        let rev = wxlink_paths::access::policy_rev(text);
        match validate_policy_text(text) {
            Ok(policy) => LoadedPolicy {
                path,
                exists: true,
                policy,
                broken_error: None,
                raw_text: text.to_string(),
                rev,
            },
            Err(probs) => LoadedPolicy {
                path,
                exists: true,
                policy: AccessPolicy::default(),
                broken_error: Some(probs.join("；")),
                raw_text: text.to_string(),
                rev,
            },
        }
    }

    #[test]
    fn checkbox_edits_preserve_comments_and_none_semantics() {
        let src = "\
# 顶部说明：访问控制总开关
enabled = false  # 总开关注释
audit_enabled = true

# AI 客户端专属规则说明
[mcp]
send_message = false  # 禁止 AI 发消息（注释要留住）
# 其它能力故意不写，走默认值
";
        let mut st = AccessControlState::default();
        st.apply_loaded(&loaded_from_text(PathBuf::from("p.toml"), src));
        assert!(!st.dirty);
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ChangePolicy),
            None
        );
        assert!(!st
            .draft_policy
            .effective(AccessPrincipal::Mcp)
            .get(AccessCapability::ChangePolicy));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ReadContacts),
            None
        );
        assert!(st
            .draft_policy
            .effective(AccessPrincipal::Mcp)
            .get(AccessCapability::ReadContacts));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::SendMessage),
            Some(false)
        );

        assert!(st.set_capability(AccessPrincipal::Mcp, AccessCapability::ChangePolicy, true));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ChangePolicy),
            Some(true)
        );
        assert!(st.dirty);
        assert!(st.set_capability(AccessPrincipal::Mcp, AccessCapability::ReadContacts, false));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ReadContacts),
            Some(false)
        );
        assert!(st.set_capability(AccessPrincipal::Mcp, AccessCapability::SendMessage, true));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::SendMessage),
            Some(true)
        );
        assert!(st.draft_text.contains("# 顶部说明：访问控制总开关"));
        assert!(
            st.draft_text.contains("enabled = false  # 总开关注释")
                || st.draft_text.contains("enabled = true  # 总开关注释")
        );
        assert!(st.draft_text.contains("# 禁止 AI 发消息（注释要留住）"));
        assert!(st.draft_text.contains("# 其它能力故意不写，走默认值"));

        assert!(st.set_root_bool("enabled", true));
        assert!(st.draft_policy.enabled);
        assert!(st.draft_text.contains("enabled = true  # 总开关注释"));

        assert!(st.clear_subject_overrides(AccessPrincipal::Mcp));
        for cap in AccessCapability::ALL {
            assert_eq!(
                st.draft_policy.mcp.get(cap),
                None,
                "{cap:?} 应恢复未显式覆盖"
            );
        }
        assert!(st.draft_policy.enabled, "清主体覆盖不能动根开关");
        assert!(st.draft_text.contains("# AI 客户端专属规则说明"));

        st.discard_changes();
        assert_eq!(st.draft_text, src);
        assert!(!st.dirty);
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::SendMessage),
            Some(false)
        );
    }

    #[test]
    fn broken_toml_blocks_toggles_and_template_recovers() {
        let broken = "enabled = [\nnot toml = ???\n";
        let mut st = AccessControlState::default();
        st.apply_loaded(&loaded_from_text(PathBuf::from("broken.toml"), broken));
        assert!(st.broken_error.is_some());
        assert!(st.draft_error.is_some());
        assert!(!st.can_edit_draft());
        assert!(!st.can_save());
        assert!(!st.set_capability(AccessPrincipal::Mcp, AccessCapability::ReadChat, false));
        assert!(!st.set_root_bool("enabled", true));
        assert_eq!(st.draft_text, broken);

        st.restore_default_template();
        assert!(st.draft_error.is_none());
        assert!(
            st.broken_error.is_some(),
            "磁盘损坏标记在保存落盘前保留，用于修复例外判定"
        );
        assert!(
            !st.draft_policy.enabled,
            "恢复模板默认 enabled=false，防误开拦截"
        );
        assert!(st.dirty);
        assert!(st.can_save());
        assert!(st.set_capability(AccessPrincipal::Mcp, AccessCapability::ExportData, false));
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ExportData),
            Some(false)
        );
    }

    #[test]
    fn conflict_and_invalid_save_results_preserve_draft() {
        let src = "enabled = false\n[mcp]\nsend_message = false\n";
        let mut st = AccessControlState::default();
        st.apply_loaded(&loaded_from_text(PathBuf::from("p.toml"), src));
        assert!(st.set_capability(AccessPrincipal::Mcp, AccessCapability::ReadChat, false));
        let draft_before = st.draft_text.clone();

        let rev_before = st.rev.clone();
        st.saving = true;
        st.pending_save_text = Some(draft_before.clone());
        st.apply_save_data(&json!({
            "ok": true, "saved": false, "valid": true, "conflict": true,
            "unchanged": false, "problems": ["外部版本 rev2"], "rev": "rev2", "path": "p.toml"
        }));
        assert!(!st.saving);
        assert_eq!(st.draft_text, draft_before, "冲突时绝不能覆盖用户草稿");
        assert_eq!(
            st.rev, rev_before,
            "冲突时不能更新 base_rev，避免下次保存绕过 CAS"
        );
        assert!(st.dirty);
        let (ok, msg) = st.status_msg.clone().unwrap();
        assert!(!ok);
        assert!(msg.contains(CONFLICT_MESSAGE), "{msg}");

        st.apply_save_result(&SavePolicyResult {
            ok: true,
            saved: false,
            valid: false,
            conflict: false,
            unchanged: false,
            problems: vec!["未知字段 foo".into(), "类型错误：bar".into()],
            rev: "rev2".into(),
            path: "p.toml".into(),
        });
        assert_eq!(st.draft_text, draft_before);
        assert!(st.dirty);
        let (ok, msg) = st.status_msg.clone().unwrap();
        assert!(!ok);
        assert!(
            msg.contains("未知字段 foo") && msg.contains("类型错误：bar"),
            "{msg}"
        );

        // 保存成功时若用户又敲了字，只推进磁盘基线，不冲掉新输入。
        st.pending_save_text = Some(draft_before.clone());
        st.draft_text = format!("{draft_before}audit_enabled = false\n");
        st.apply_save_result(&SavePolicyResult {
            ok: true,
            saved: true,
            valid: true,
            conflict: false,
            unchanged: false,
            problems: vec![],
            rev: "rev3".into(),
            path: "p.toml".into(),
        });
        assert_eq!(st.rev, "rev3");
        assert!(st.dirty, "在途保存完成后又有新编辑，dirty 必须保留");
        assert!(st.draft_text.contains("audit_enabled = false"));
        assert_eq!(
            st.saved_policy.mcp.get(AccessCapability::ReadChat),
            Some(false)
        );

        st.pending_save_text = None;
        st.apply_save_result(&SavePolicyResult {
            ok: true,
            saved: false,
            valid: true,
            conflict: false,
            unchanged: false,
            problems: vec![],
            rev: "rev3".into(),
            path: "p.toml".into(),
        });
        assert_eq!(st.status_msg.as_ref().map(|m| m.0), Some(true));
        assert!(st.status_msg.as_ref().unwrap().1.contains("未写盘"));
    }

    #[test]
    fn apply_get_data_handles_broken_and_business_error() {
        let mut st = AccessControlState {
            loading: true,
            saving: true,
            ..Default::default()
        };
        let broken_text = "enabled = \"not-a-bool\"\n";
        st.apply_get_data(&json!({
            "ok": true,
            "path": "C:/demo/access-policy.toml",
            "exists": true,
            "text": broken_text,
            "rev": "rev-broken",
            "broken_error": "类型错误",
            "recent": [
                {"ts":"2026-12-28 12:00:01","principal":"mcp","capability":"change_policy","entry":"op:config_set","target":"","allowed":false,"code":"access_denied"}
            ]
        }));
        assert!(!st.loading && !st.saving);
        assert_eq!(st.draft_text, broken_text);
        assert_eq!(st.broken_error.as_deref(), Some("类型错误"));
        assert!(st.draft_error.is_some());
        assert_eq!(st.recent.len(), 1);

        st.loading = true;
        st.apply_get_data(&json!({"ok": false, "message": "读取失败原因"}));
        assert!(!st.loading);
        assert_eq!(st.status_msg.as_ref().map(|m| m.0), Some(false));
        assert_eq!(st.draft_text, broken_text, "失败响应不能清空已有原文");
    }

    #[test]
    fn local_save_permission_gate_and_broken_repair() {
        let dir = TempDir::new("perm");
        let path = dir.join("access-policy.toml");
        let locked = "enabled = true\naudit_enabled = true\n\n[gui]\nchange_policy = false\n";
        std::fs::write(&path, locked).unwrap();

        let mut st = AccessControlState {
            path: path.display().to_string(),
            ..Default::default()
        };
        st.local_load();
        assert!(st.loaded);
        assert_eq!(
            st.saved_policy.gui.get(AccessCapability::ChangePolicy),
            Some(false)
        );

        st.restore_default_template();
        let good_text = st.draft_text.clone();
        let rev_locked = st.rev.clone();
        st.local_save(&good_text, Some(&rev_locked), true);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            locked,
            "gui.change_policy=false 时本地不得写盘"
        );
        let (ok, msg) = st.status_msg.clone().unwrap();
        assert!(!ok);
        assert!(
            msg.contains("access_denied") && msg.contains("本机文本编辑器"),
            "{msg}"
        );
        assert!(st.dirty, "被拦下时草稿必须保留");

        // 总开关未启用时，即使写了 gui.change_policy=false 也不生效（与 engine evaluate_loaded 一致）。
        let unlocked = "enabled = false\n[gui]\nchange_policy = false\n";
        std::fs::write(&path, unlocked).unwrap();
        st.local_load();
        st.set_root_bool("audit_enabled", false);
        let off_audit_text = st.draft_text.clone();
        let rev_unlocked = st.rev.clone();
        st.local_save(&off_audit_text, Some(&rev_unlocked), true);
        assert!(
            !validate_policy_text(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .audit_enabled
        );
        assert!(!st.dirty);

        // 本地 CAS 冲突：外部改盘后旧 base_rev 保存必须被拦。
        std::fs::write(&path, "enabled = false\n# 外部刚改过\n").unwrap();
        st.restore_default_template();
        let draft_cas = st.draft_text.clone();
        let stale_rev = st.rev.clone();
        st.local_save(&draft_cas, Some(&stale_rev), true);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "enabled = false\n# 外部刚改过\n"
        );
        assert!(st.status_msg.as_ref().unwrap().1.contains("外部修改"));

        // 文件损坏：允许 GUI 写入合法新文本完成修复（并生成 .bak）。
        std::fs::write(&path, "enabled = [\nbroken").unwrap();
        st.local_load();
        assert!(st.broken_error.is_some());
        st.restore_default_template();
        assert!(st.set_root_bool("enabled", true));
        st.set_capability(AccessPrincipal::Mcp, AccessCapability::ChangePolicy, false);
        let repair_text = st.draft_text.clone();
        st.local_save(&repair_text, None, true);
        assert_eq!(st.broken_error, None);
        assert_eq!(st.draft_error, None);
        assert!(!st.dirty);
        let repaired = std::fs::read_to_string(&path).unwrap();
        let parsed = validate_policy_text(&repaired).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.mcp.get(AccessCapability::ChangePolicy), Some(false));
        assert!(
            path.with_extension("toml.bak").is_file(),
            "覆盖损坏文件前应备份 .bak"
        );

        // 仅校验模式绝不写盘。
        let before_validate = std::fs::read_to_string(&path).unwrap();
        assert!(st.set_root_bool("audit_enabled", false));
        let changed = st.draft_text.clone();
        st.local_save(&changed, None, false);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_validate);
        assert!(st.dirty);
        assert_eq!(st.status_msg.as_ref().map(|m| m.0), Some(true));
    }

    #[test]
    fn self_check_uses_current_draft() {
        let mut st = AccessControlState::default();
        st.set_draft_text("enabled = true\n[mcp]\nsend_message = false\n".into());
        st.loaded = true;
        st.check_principal = AccessPrincipal::Mcp;
        st.check_cap = AccessCapability::SendMessage;
        st.run_self_check();
        let d = st.check_result.clone().unwrap();
        assert!(!d.allowed);
        assert_eq!(d.code, "access_denied");

        st.check_principal = AccessPrincipal::Cli;
        st.run_self_check();
        assert!(st.check_result.as_ref().unwrap().allowed);

        st.check_principal = AccessPrincipal::Mcp;
        assert!(st.set_root_bool("enabled", false));
        st.run_self_check();
        assert!(
            st.check_result.as_ref().unwrap().allowed,
            "总开关关闭时全部放行"
        );
    }

    #[test]
    fn demo_fixture_has_mixed_toggles_and_synthetic_audit() {
        let mut st = AccessControlState::default();
        st.fill_demo_fixture();
        assert!(st.loaded && !st.loading && !st.saving && !st.dirty);
        assert_eq!(st.selected_principal, AccessPrincipal::Mcp);
        assert!(st.path.ends_with("access-policy.toml"));
        assert!(st.exists && !st.rev.is_empty() && st.broken_error.is_none());
        assert!(st.draft_policy.enabled && st.draft_policy.audit_enabled);
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::SendMessage),
            Some(false)
        );
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ExportData),
            Some(false)
        );
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ChangePolicy),
            None
        );
        assert_eq!(
            st.draft_policy.mcp.get(AccessCapability::ReadContacts),
            None
        );
        assert_eq!(
            st.draft_policy.other.get(AccessCapability::ExportData),
            Some(false)
        );
        assert!(!st
            .draft_policy
            .effective(AccessPrincipal::Mcp)
            .get(AccessCapability::ChangePolicy));
        assert!(st
            .draft_policy
            .effective(AccessPrincipal::Mcp)
            .get(AccessCapability::ReadContacts));
        assert_eq!(st.recent.len(), 4);
        assert!(st.recent.iter().any(|e| e.allowed) && st.recent.iter().any(|e| !e.allowed));
        assert!(
            st.recent.iter().any(|e| e.code == "access_denied")
                && st.recent.iter().any(|e| e.code == "ok")
        );
        assert!(
            st.recent.iter().any(|e| e.target.is_empty())
                && st.recent.iter().any(|e| !e.target.is_empty())
        );
        assert_eq!(
            validate_policy_text(&st.draft_text).unwrap(),
            st.draft_policy
        );
    }

    #[test]
    fn app_state_dispatches_access_responses_and_clears_busy() {
        let mut st = AppState::default();
        let text = "enabled = true\n[mcp]\nexport_data = false\n";
        let gid = st.begin_request(Cmd::AccessPolicyGet);
        st.access_control.loading = true;
        assert!(st.apply(NetEvent::Response {
            id: gid,
            ok: true,
            data: Some(json!({
                "ok": true, "path": "C:/demo/access-policy.toml", "exists": true,
                "text": text, "rev": "r1", "broken_error": null, "recent": []
            })),
            error: None,
        }));
        assert!(!st.access_control.loading && st.access_control.loaded);
        assert_eq!(st.access_control.rev, "r1");

        let sid = st.begin_request(Cmd::AccessPolicySet {
            text: text.into(),
            base_rev: Some("r1".into()),
            save: true,
        });
        st.access_control.saving = true;
        assert!(st.apply(NetEvent::Response {
            id: sid,
            ok: false,
            data: None,
            error: Some(ErrorInfo::new("access_denied", "AI 禁止修改策略")),
        }));
        assert!(!st.access_control.saving);
        let (ok, msg) = st.access_control.status_msg.clone().unwrap();
        assert!(
            !ok && msg.contains("access_denied") && msg.contains("AI 禁止修改策略"),
            "{msg}"
        );

        // 超时回收必须同时清 saving 并给出 status_msg。
        let tid = st.begin_request(Cmd::AccessPolicySet {
            text: text.into(),
            base_rev: None,
            save: true,
        });
        st.access_control.saving = true;
        st.pending_since
            .insert(tid, Instant::now() - Duration::from_secs(30));
        assert_eq!(st.expire_stale_pending(Instant::now()), 1);
        assert!(!st.access_control.saving);
        assert!(st
            .access_control
            .status_msg
            .as_ref()
            .unwrap()
            .1
            .contains("超时"));

        // 断线无条件清 loading/saving，在途任务给出提示。
        st.access_control.loading = true;
        st.access_control.saving = true;
        assert!(st.apply(NetEvent::Disconnected {
            reason: "测试断线".into(),
        }));
        assert!(!st.access_control.loading && !st.access_control.saving);
        assert_eq!(
            st.access_control.status_msg.as_ref().map(|m| m.0),
            Some(false)
        );

        st.access_control.loading = true;
        st.fail_unsent_request(&Cmd::AccessPolicyGet);
        assert!(!st.access_control.loading);
        assert!(st
            .access_control
            .status_msg
            .as_ref()
            .unwrap()
            .1
            .contains("未发出"));
    }
}
