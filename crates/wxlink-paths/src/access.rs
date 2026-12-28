//! 跨入口共享的访问控制策略模型、文件读写（CAS 乐观锁）、配置放宽检测与审计。
//!
//! 策略文件独立于 `bot-config.toml`（默认 `access-policy.toml` 与配置文件同目录），
//! 避免触发 `BotConfig` 的严格未知字段拒绝，也避免 AI 借 `wx_config_set` 直接覆盖策略文件。
//! 本模块只依赖路径规划、`toml`/`serde` 与 `wxlink-common` 的私有权限工具，不依赖 IPC 或业务 crate，
//! 因此 CLI（含纯离线）、MCP（含纯离线）、GUI、engine 都能调用同一套判定函数。
//!
//! 现实边界：本层防的是误操作、按本策略调用的脚本与受提示词注入影响的 AI 自我提权；
//! 同一 Windows 用户下的恶意进程可直接编辑本文件，不属于纯配置型门禁能拦截的范围（由 OS DACL 管）。

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const ACCESS_DENIED_CODE: &str = "access_denied";
pub const POLICY_BROKEN_CODE: &str = "access_policy_broken";
pub const CLIENT_ORIGIN_KEY: &str = "client_origin";
pub const ACCESS_POLICY_ENV: &str = "WXLINK_ACCESS_POLICY";
pub const ACCESS_AUDIT_ENV: &str = "WXLINK_ACCESS_AUDIT";

const AUDIT_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessCapability {
    ReadChat,
    ReadContacts,
    ExportData,
    SendMessage,
    ManageConfig,
    ChangePolicy,
    InjectOps,
    ProcessControl,
}

impl AccessCapability {
    pub const ALL: [Self; 8] = [
        Self::ReadChat,
        Self::ReadContacts,
        Self::ExportData,
        Self::SendMessage,
        Self::ManageConfig,
        Self::ChangePolicy,
        Self::InjectOps,
        Self::ProcessControl,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadChat => "read_chat",
            Self::ReadContacts => "read_contacts",
            Self::ExportData => "export_data",
            Self::SendMessage => "send_message",
            Self::ManageConfig => "manage_config",
            Self::ChangePolicy => "change_policy",
            Self::InjectOps => "inject_ops",
            Self::ProcessControl => "process_control",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read_chat" | "read" | "chat" => Some(Self::ReadChat),
            "read_contacts" | "contacts" | "extended" => Some(Self::ReadContacts),
            "export_data" | "export" | "backup" => Some(Self::ExportData),
            "send_message" | "send" => Some(Self::SendMessage),
            "manage_config" | "config" => Some(Self::ManageConfig),
            "change_policy" | "policy" => Some(Self::ChangePolicy),
            "inject_ops" | "inject" => Some(Self::InjectOps),
            "process_control" | "process" => Some(Self::ProcessControl),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::ReadChat => "读聊天消息",
            Self::ReadContacts => "读通讯录/扩展",
            Self::ExportData => "导出/备份/解密",
            Self::SendMessage => "发消息/写草稿",
            Self::ManageConfig => "配置与运行开关",
            Self::ChangePolicy => "放宽白名单/改策略",
            Self::InjectOps => "直连注入维护",
            Self::ProcessControl => "进程与安装操作",
        }
    }

    pub fn description_zh(self) -> &'static str {
        match self {
            Self::ReadChat => {
                "会话列表、聊天消息读取、watch 监控查询与撤回归档查询（不含导出落盘）"
            }
            Self::ReadContacts => {
                "好友/通讯录/群成员/朋友圈/收藏读取、联系人关键字搜索（wx_search）、wx_tables 与 vault 查询等"
            }
            Self::ExportData => {
                "导出明文库或聊天记录、dbbackup 备份落盘/恢复/打包/prune、解密落盘、媒体解密写出与数据迁移"
            }
            Self::SendMessage => {
                "真实发送消息、批准发送草稿、UIA 写入/清空草稿（engine send dry_run=true 纯预检除外）"
            }
            Self::ManageConfig => {
                "读取完整 bot-config（含 api_key 等字段）、保存普通配置改动、启停 bot/静音/记忆等运行开关"
            }
            Self::ChangePolicy => {
                "放宽 allow 白名单、开启 UIA 写/常驻注入、关闭 draft_mode，或读写本访问控制策略文件"
            }
            Self::InjectOps => {
                "CLI 直连 payload 执行 sql、内存扫密钥 selftest/key、预热常驻或安装防撤回拦截、切换注入读取后端"
            }
            Self::ProcessControl => {
                "停止 engine 后台服务、install 覆盖安装升级、defender 排除项/证书变更等系统级操作"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessPrincipal {
    Cli,
    Mcp,
    Gui,
    Other,
}

impl AccessPrincipal {
    pub const ALL: [Self; 4] = [Self::Cli, Self::Mcp, Self::Gui, Self::Other];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Mcp => "mcp",
            Self::Gui => "gui",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cli" => Some(Self::Cli),
            "mcp" | "ai" => Some(Self::Mcp),
            "gui" => Some(Self::Gui),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Cli => "本机命令行 CLI",
            Self::Mcp => "AI / MCP 客户端",
            Self::Gui => "桌面界面 GUI",
            Self::Other => "其它管道客户端",
        }
    }

    pub fn from_params(params: &Map<String, Value>) -> Self {
        params
            .get(CLIENT_ORIGIN_KEY)
            .and_then(Value::as_str)
            .and_then(Self::parse)
            .unwrap_or(Self::Other)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubjectPolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_chat: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_contacts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_message: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manage_config: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_policy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_ops: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_control: Option<bool>,
}

impl SubjectPolicy {
    pub fn resolved(&self, principal: AccessPrincipal) -> EffectiveSubjectPolicy {
        let policy_default = |cap: AccessCapability| match cap {
            AccessCapability::ChangePolicy => {
                matches!(principal, AccessPrincipal::Cli | AccessPrincipal::Gui)
            }
            _ => true,
        };
        EffectiveSubjectPolicy {
            read_chat: self
                .read_chat
                .unwrap_or_else(|| policy_default(AccessCapability::ReadChat)),
            read_contacts: self
                .read_contacts
                .unwrap_or_else(|| policy_default(AccessCapability::ReadContacts)),
            export_data: self
                .export_data
                .unwrap_or_else(|| policy_default(AccessCapability::ExportData)),
            send_message: self
                .send_message
                .unwrap_or_else(|| policy_default(AccessCapability::SendMessage)),
            manage_config: self
                .manage_config
                .unwrap_or_else(|| policy_default(AccessCapability::ManageConfig)),
            change_policy: self
                .change_policy
                .unwrap_or_else(|| policy_default(AccessCapability::ChangePolicy)),
            inject_ops: self
                .inject_ops
                .unwrap_or_else(|| policy_default(AccessCapability::InjectOps)),
            process_control: self
                .process_control
                .unwrap_or_else(|| policy_default(AccessCapability::ProcessControl)),
        }
    }

    pub fn get(&self, cap: AccessCapability) -> Option<bool> {
        match cap {
            AccessCapability::ReadChat => self.read_chat,
            AccessCapability::ReadContacts => self.read_contacts,
            AccessCapability::ExportData => self.export_data,
            AccessCapability::SendMessage => self.send_message,
            AccessCapability::ManageConfig => self.manage_config,
            AccessCapability::ChangePolicy => self.change_policy,
            AccessCapability::InjectOps => self.inject_ops,
            AccessCapability::ProcessControl => self.process_control,
        }
    }

    pub fn set(&mut self, cap: AccessCapability, value: Option<bool>) {
        match cap {
            AccessCapability::ReadChat => self.read_chat = value,
            AccessCapability::ReadContacts => self.read_contacts = value,
            AccessCapability::ExportData => self.export_data = value,
            AccessCapability::SendMessage => self.send_message = value,
            AccessCapability::ManageConfig => self.manage_config = value,
            AccessCapability::ChangePolicy => self.change_policy = value,
            AccessCapability::InjectOps => self.inject_ops = value,
            AccessCapability::ProcessControl => self.process_control = value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSubjectPolicy {
    pub read_chat: bool,
    pub read_contacts: bool,
    pub export_data: bool,
    pub send_message: bool,
    pub manage_config: bool,
    pub change_policy: bool,
    pub inject_ops: bool,
    pub process_control: bool,
}

impl EffectiveSubjectPolicy {
    pub fn get(&self, cap: AccessCapability) -> bool {
        match cap {
            AccessCapability::ReadChat => self.read_chat,
            AccessCapability::ReadContacts => self.read_contacts,
            AccessCapability::ExportData => self.export_data,
            AccessCapability::SendMessage => self.send_message,
            AccessCapability::ManageConfig => self.manage_config,
            AccessCapability::ChangePolicy => self.change_policy,
            AccessCapability::InjectOps => self.inject_ops,
            AccessCapability::ProcessControl => self.process_control,
        }
    }

    pub fn set(&mut self, cap: AccessCapability, value: bool) {
        match cap {
            AccessCapability::ReadChat => self.read_chat = value,
            AccessCapability::ReadContacts => self.read_contacts = value,
            AccessCapability::ExportData => self.export_data = value,
            AccessCapability::SendMessage => self.send_message = value,
            AccessCapability::ManageConfig => self.manage_config = value,
            AccessCapability::ChangePolicy => self.change_policy = value,
            AccessCapability::InjectOps => self.inject_ops = value,
            AccessCapability::ProcessControl => self.process_control = value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccessPolicy {
    pub enabled: bool,
    pub audit_enabled: bool,
    pub cli: SubjectPolicy,
    pub mcp: SubjectPolicy,
    pub gui: SubjectPolicy,
    pub other: SubjectPolicy,
}

impl Default for AccessPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            audit_enabled: true,
            cli: SubjectPolicy::default(),
            mcp: SubjectPolicy::default(),
            gui: SubjectPolicy::default(),
            other: SubjectPolicy::default(),
        }
    }
}

impl AccessPolicy {
    pub fn subject(&self, p: AccessPrincipal) -> &SubjectPolicy {
        match p {
            AccessPrincipal::Cli => &self.cli,
            AccessPrincipal::Mcp => &self.mcp,
            AccessPrincipal::Gui => &self.gui,
            AccessPrincipal::Other => &self.other,
        }
    }

    pub fn subject_mut(&mut self, p: AccessPrincipal) -> &mut SubjectPolicy {
        match p {
            AccessPrincipal::Cli => &mut self.cli,
            AccessPrincipal::Mcp => &mut self.mcp,
            AccessPrincipal::Gui => &mut self.gui,
            AccessPrincipal::Other => &mut self.other,
        }
    }

    pub fn effective(&self, p: AccessPrincipal) -> EffectiveSubjectPolicy {
        self.subject(p).resolved(p)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPolicy {
    pub path: PathBuf,
    pub exists: bool,
    pub policy: AccessPolicy,
    pub broken_error: Option<String>,
    pub raw_text: String,
    pub rev: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessDecision {
    pub allowed: bool,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavePolicyResult {
    pub ok: bool,
    pub saved: bool,
    pub valid: bool,
    pub conflict: bool,
    pub unchanged: bool,
    pub problems: Vec<String>,
    pub rev: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessAuditEntry {
    pub ts: String,
    pub principal: String,
    pub capability: String,
    pub entry: String,
    pub target: String,
    pub allowed: bool,
    pub code: String,
}

const DEFAULT_POLICY_TEMPLATE: &str = "\
# WxLink 访问控制策略（独立于 bot-config.toml，防 AI 用 wx_config_set 篡改本文件）。
# 生效范围：交互式入口（CLI、MCP、GUI 手动操作与管道客户端）。bot 自动回复沿用自身的 targets/allow/draft_mode/限流治理。
# enabled=false（默认）：不做额外拦截，保持原有行为；wxlink send 直连白名单与限流热重读属于独立修复，始终生效。
enabled = false
# 记录每次访问决策到 access-audit.jsonl（只记主体/能力/入口名/目标标识与结果码，绝不记录正文或搜索词原文）。
audit_enabled = true

# 默认规则（某能力留空不写时）：读聊天/读扩展/导出/发送/配置管理/直连注入/进程操作默认允许；
# 「放宽白名单/改策略」(change_policy) 对 cli/gui 默认允许，对 mcp/other 默认禁止（防 AI 自我提权）。
# 各主体子表可按需显式写 true 或 false 覆盖任意一项，例如：
# [mcp]
# send_message = false      # 禁止 AI 发消息（wx_send 的 dry_run=true 纯预检仍可用）
# export_data = false       # 禁止 AI 导出明文或触发备份落盘
# read_contacts = false     # 禁止 AI 拉取通讯录/朋友圈/收藏列表

# [cli]   # 本机 wxlink 命令行
# [gui]   # 桌面界面手动操作
# [other] # 未声明 client_origin 的其它命名管道客户端
";

pub fn default_policy_toml() -> &'static str {
    DEFAULT_POLICY_TEMPLATE
}

pub fn policy_rev(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn policy_path_for_config(config: &Path) -> PathBuf {
    config.with_file_name("access-policy.toml")
}

pub fn access_policy_path_for_config(config: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os(ACCESS_POLICY_ENV).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    policy_path_for_config(config)
}

pub fn bot_config_path_for_args(args: &[String]) -> PathBuf {
    crate::plan_for_args(args)
        .map(|p| p.config)
        .unwrap_or_else(|_| crate::default_config())
}

pub fn bot_config_path() -> PathBuf {
    let args: Vec<String> = std::env::args().skip(1).collect();
    bot_config_path_for_args(&args)
}

pub fn access_policy_path() -> PathBuf {
    access_policy_path_for_config(&bot_config_path())
}

pub fn access_audit_path(policy_path: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os(ACCESS_AUDIT_ENV).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(parent) = policy_path.parent() {
        if parent.file_name().and_then(|s| s.to_str()) == Some("config") {
            if let Some(root) = parent.parent() {
                return root.join("data").join("access-audit.jsonl");
            }
        }
    }
    policy_path.with_file_name("access-audit.jsonl")
}

pub fn validate_policy_text(text: &str) -> Result<AccessPolicy, Vec<String>> {
    toml::from_str::<AccessPolicy>(text)
        .map_err(|e| vec![format!("访问控制策略 TOML 不合法（{e}）")])
}

pub fn load_policy(path: &Path) -> LoadedPolicy {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let rev = policy_rev(&text);
            match validate_policy_text(&text) {
                Ok(policy) => LoadedPolicy {
                    path: path.to_path_buf(),
                    exists: true,
                    policy,
                    broken_error: None,
                    raw_text: text,
                    rev,
                },
                Err(problems) => LoadedPolicy {
                    path: path.to_path_buf(),
                    exists: true,
                    policy: AccessPolicy::default(),
                    broken_error: Some(problems.join("；")),
                    raw_text: text,
                    rev,
                },
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LoadedPolicy {
            path: path.to_path_buf(),
            exists: false,
            policy: AccessPolicy::default(),
            broken_error: None,
            raw_text: default_policy_toml().to_string(),
            rev: String::new(),
        },
        Err(e) => LoadedPolicy {
            path: path.to_path_buf(),
            exists: true,
            policy: AccessPolicy::default(),
            broken_error: Some(format!("读取策略文件失败：{e}")),
            raw_text: String::new(),
            rev: String::new(),
        },
    }
}

pub fn load_policy_default() -> LoadedPolicy {
    load_policy(&access_policy_path())
}

fn allow_decision(note: &str) -> AccessDecision {
    AccessDecision {
        allowed: true,
        code: "ok".into(),
        message: note.to_string(),
    }
}

pub fn evaluate_loaded(
    loaded: &LoadedPolicy,
    principal: AccessPrincipal,
    cap: AccessCapability,
) -> AccessDecision {
    if let Some(err) = &loaded.broken_error {
        match cap {
            AccessCapability::ReadChat
            | AccessCapability::ReadContacts
            | AccessCapability::ManageConfig => {
                return allow_decision(&format!(
                    "策略文件存在错误（{err}），当前临时放行只读/配置修复操作以便修复：{}",
                    loaded.path.display()
                ));
            }
            AccessCapability::ChangePolicy
                if matches!(principal, AccessPrincipal::Cli | AccessPrincipal::Gui) =>
            {
                // 文件已损坏时若连修复也按 ChangePolicy 拒掉会形成死锁；本机用户可修，AI 不可借修复篡改策略。
                return allow_decision(&format!(
                    "策略文件存在错误（{err}），允许本机用户（CLI/GUI）保存合法新策略完成修复（MCP/其它来源无权修复）：{}",
                    loaded.path.display()
                ));
            }
            _ => {
                return AccessDecision {
                    allowed: false,
                    code: POLICY_BROKEN_CODE.into(),
                    message: format!(
                        "访问控制策略文件解析失败，为保护安全已拒绝「{}」（{err}）。请检查并用文本编辑器修复 {}，修复保存后立即生效。",
                        cap.label_zh(),
                        loaded.path.display()
                    ),
                };
            }
        }
    }

    if !loaded.policy.enabled {
        return allow_decision("访问控制总开关未启用（enabled=false）");
    }

    if loaded.policy.effective(principal).get(cap) {
        allow_decision("符合访问控制策略")
    } else {
        AccessDecision {
            allowed: false,
            code: ACCESS_DENIED_CODE.into(),
            message: format!(
                "访问控制已拦截：主体「{}」的「{}」权限为关闭状态。如需调整，请由本机用户在 GUI「配置 → 访问控制」中开启，或编辑策略文件 {}（AI/MCP 默认无权自行修改策略或放宽白名单）。",
                principal.label_zh(),
                cap.label_zh(),
                loaded.path.display()
            ),
        }
    }
}

fn toml_bool(doc: &toml::Value, keys: &[&str]) -> bool {
    let mut cur = doc;
    for k in keys {
        let Some(next) = cur.get(*k) else {
            return false;
        };
        cur = next;
    }
    cur.as_bool().unwrap_or(false)
}

fn allow_items(doc: &toml::Value) -> Vec<String> {
    doc.get("allow")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                // 与 Service::assert_allowed 的精确字符串语义保持一致，不能 trim，
                // 否则 " * " -> "*" 或 " wxid_a " -> "wxid_a" 的真实放宽会被漏判。
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn config_policy_relaxations(old_toml: &str, new_toml: &str) -> Vec<String> {
    let Ok(new_doc) = toml::from_str::<toml::Value>(new_toml) else {
        return vec!["新配置文本无法解析为有效 TOML，出于安全保守按潜在放宽处理".into()];
    };
    let old_doc = if old_toml.trim().is_empty() {
        toml::Value::Table(Default::default())
    } else {
        match toml::from_str::<toml::Value>(old_toml) {
            Ok(doc) => doc,
            Err(_) => {
                return vec!["现有配置无法解析为有效 TOML，出于安全保守按潜在放宽处理".into()];
            }
        }
    };

    let mut reasons = Vec::new();
    let old_allow = allow_items(&old_doc);
    let new_allow = allow_items(&new_doc);

    if new_allow.iter().any(|s| s == "*") && !old_allow.iter().any(|s| s == "*") {
        reasons.push("allow 白名单新增通配符 \"*\"（会放行所有目标）".into());
    }
    let added: Vec<&String> = new_allow
        .iter()
        .filter(|item| !old_allow.contains(item))
        .collect();
    if !added.is_empty() {
        reasons.push(format!(
            "allow 白名单新增 {} 个目标（首个新增：{}）",
            added.len(),
            added[0]
        ));
    }

    if !toml_bool(&old_doc, &["mcp", "enable_uia_write"])
        && toml_bool(&new_doc, &["mcp", "enable_uia_write"])
    {
        reasons.push("开启外部 UIA 写工具开关 [mcp].enable_uia_write".into());
    }
    let old_global_draft = toml_bool(&old_doc, &["draft_mode"]);
    let new_global_draft = toml_bool(&new_doc, &["draft_mode"]);
    if old_global_draft && !new_global_draft {
        reasons.push("关闭草稿审批模式 draft_mode（由先审后发变为直接投递）".into());
    }
    // 还要检查单会话覆盖 [sessions."<target>"].draft_mode：
    // 即使全局 draft_mode 未变，新增/修改为 false 或删掉 true 覆盖同样会关闭该会话审批。
    let old_sessions = old_doc.get("sessions").and_then(toml::Value::as_table);
    let new_sessions = new_doc.get("sessions").and_then(toml::Value::as_table);
    let mut session_keys = std::collections::BTreeSet::new();
    if let Some(t) = old_sessions {
        session_keys.extend(t.keys().cloned());
    }
    if let Some(t) = new_sessions {
        session_keys.extend(t.keys().cloned());
    }
    for key in session_keys {
        let old_eff = old_sessions
            .and_then(|t| t.get(&key))
            .and_then(|v| v.get("draft_mode"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(old_global_draft);
        let new_eff = new_sessions
            .and_then(|t| t.get(&key))
            .and_then(|v| v.get("draft_mode"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(new_global_draft);
        if old_eff && !new_eff {
            reasons.push(format!("关闭会话 [{key}] 的草稿审批模式 draft_mode"));
            break;
        }
    }
    if !toml_bool(&old_doc, &["resident"]) && toml_bool(&new_doc, &["resident"]) {
        reasons.push("开启常驻注入开关 resident=true".into());
    }

    reasons
}

pub fn evaluate_config_save(
    loaded: &LoadedPolicy,
    principal: AccessPrincipal,
    old_bot_toml: &str,
    new_bot_toml: &str,
    save: bool,
) -> AccessDecision {
    evaluate_config_save_with_cap(loaded, principal, old_bot_toml, new_bot_toml, save).1
}

/// 与 [`evaluate_config_save`] 同判定，同时返回实际触发判定的能力（避免调用方靠文案子串猜审计能力）。
pub fn evaluate_config_save_with_cap(
    loaded: &LoadedPolicy,
    principal: AccessPrincipal,
    old_bot_toml: &str,
    new_bot_toml: &str,
    save: bool,
) -> (AccessCapability, AccessDecision) {
    let manage = evaluate_loaded(loaded, principal, AccessCapability::ManageConfig);
    if !manage.allowed {
        return (AccessCapability::ManageConfig, manage);
    }
    if !save {
        return (AccessCapability::ManageConfig, manage);
    }
    let relaxations = config_policy_relaxations(old_bot_toml, new_bot_toml);
    if relaxations.is_empty() {
        return (AccessCapability::ManageConfig, manage);
    }
    let cp = evaluate_loaded(loaded, principal, AccessCapability::ChangePolicy);
    if cp.allowed {
        (AccessCapability::ManageConfig, manage)
    } else {
        (
            AccessCapability::ChangePolicy,
            AccessDecision {
                allowed: false,
                code: cp.code,
                message: format!(
                    "本次配置包含受保护的安全项变更：{}。{}",
                    relaxations.join("；"),
                    cp.message
                ),
            },
        )
    }
}

#[cfg(windows)]
fn restrict_private(path: &Path) {
    let _ = wxlink_common::win_acl::restrict_private_dacl(path);
}

#[cfg(not(windows))]
fn restrict_private(_path: &Path) {}

pub fn save_policy(
    path: &Path,
    text: &str,
    base_rev: Option<&str>,
) -> std::io::Result<SavePolicyResult> {
    let shown = path.display().to_string();
    let (exists, current_bytes) = match std::fs::read(path) {
        Ok(b) => (true, b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, Vec::new()),
        Err(e) => return Err(e),
    };
    let current_text = String::from_utf8_lossy(&current_bytes);
    let current_rev = if exists {
        policy_rev(&current_text)
    } else {
        String::new()
    };

    // 区分 None（不校验）与 Some("")（期望文件尚不存在，防止两个并发首创互相覆盖）。
    if let Some(base) = base_rev.map(str::trim) {
        if current_rev != base {
            return Ok(SavePolicyResult {
                ok: true,
                saved: false,
                valid: true,
                conflict: true,
                unchanged: false,
                problems: vec!["访问控制策略文件已被其它窗口或进程修改，请重新加载后再保存".into()],
                rev: current_rev,
                path: shown,
            });
        }
    }

    if let Err(problems) = validate_policy_text(text) {
        return Ok(SavePolicyResult {
            ok: true,
            saved: false,
            valid: false,
            conflict: false,
            unchanged: false,
            problems,
            rev: current_rev,
            path: shown,
        });
    }

    if exists && current_bytes == text.as_bytes() {
        return Ok(SavePolicyResult {
            ok: true,
            saved: true,
            valid: true,
            conflict: false,
            unchanged: true,
            problems: Vec::new(),
            rev: current_rev,
            path: shown,
        });
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        #[cfg(windows)]
        wxlink_common::win_acl::ensure_private_dir_all(parent)?;
        #[cfg(not(windows))]
        std::fs::create_dir_all(parent)?;
    }

    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "access-policy.toml".into());

    if exists {
        // 在完整文件名后追加 .bak，避免 WXLINK_ACCESS_POLICY 使用非 .toml 后缀时被改写扩展名。
        let bak = path.with_file_name(format!("{fname}.bak"));
        std::fs::write(&bak, &current_bytes)?;
        restrict_private(&bak);
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(".{fname}.tmp-{}-{stamp}", std::process::id()));
    std::fs::write(&tmp, text.as_bytes())?;
    restrict_private(&tmp);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    restrict_private(path);

    Ok(SavePolicyResult {
        ok: true,
        saved: true,
        valid: true,
        conflict: false,
        unchanged: false,
        problems: Vec::new(),
        rev: policy_rev(text),
        path: shown,
    })
}

pub fn record_access_audit(path: &Path, entry: &AccessAuditEntry) {
    static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Ok(_guard) = WRITE_LOCK.lock() else {
        return;
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        #[cfg(windows)]
        if wxlink_common::win_acl::ensure_private_dir_all(parent).is_err() {
            return;
        }
        #[cfg(not(windows))]
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let meta = std::fs::metadata(path).ok();
    let mut need_acl = meta.is_none();
    if meta.is_some_and(|m| m.len() >= AUDIT_MAX_BYTES) {
        let rotated = path.with_file_name(format!(
            "{}.1",
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "access-audit.jsonl".into())
        ));
        let _ = std::fs::remove_file(&rotated);
        if std::fs::rename(path, &rotated).is_ok() {
            need_acl = true;
        }
    }
    let Ok(line) = serde_json::to_string(entry) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
        // 只在新建或滚动后设置私有 DACL，避免每次追加都走一次 Windows ACL 系统调用。
        if need_acl {
            restrict_private(path);
        }
    }
}

pub fn read_recent_audit(path: &Path, limit: usize) -> Vec<AccessAuditEntry> {
    use std::io::{Read, Seek, SeekFrom};
    if limit == 0 {
        return Vec::new();
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    const TAIL_CAP: u64 = 512 * 1024;
    let start = len.saturating_sub(TAIL_CAP);
    if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let mut out: Vec<AccessAuditEntry> = lines
        .into_iter()
        .rev()
        .filter_map(|l| serde_json::from_str::<AccessAuditEntry>(l.trim()).ok())
        .take(limit)
        .collect();
    out.reverse();
    out
}

pub fn now_audit_ts() -> String {
    wxlink_common::time::now_ts_and_text().1
}

pub fn make_audit_entry(
    principal: AccessPrincipal,
    cap: AccessCapability,
    entry: impl Into<String>,
    target: impl Into<String>,
    decision: &AccessDecision,
) -> AccessAuditEntry {
    AccessAuditEntry {
        ts: now_audit_ts(),
        principal: principal.as_str().to_string(),
        capability: cap.as_str().to_string(),
        entry: entry.into(),
        target: target.into(),
        allowed: decision.allowed,
        code: decision.code.clone(),
    }
}

pub fn policy_to_toml(policy: &AccessPolicy) -> String {
    let body = toml::to_string_pretty(policy).unwrap_or_default();
    format!(
        "# WxLink 访问控制策略（access-policy.toml）\n\
         # 说明：enabled=false 时不做额外拦截；开启后按下方各主体子表覆盖对应能力。\n\
         # 未写出的能力键走默认规则：除 change_policy 仅 cli/gui 默认允许外，其余全部默认允许。\n\
         # 字段含义见 docs/ACCESS-CONTROL.md。\n{body}"
    )
}

pub fn policy_snapshot_json(loaded: &LoadedPolicy, audit_limit: usize) -> Value {
    let mut effective = Map::new();
    for p in AccessPrincipal::ALL {
        effective.insert(
            p.as_str().to_string(),
            serde_json::to_value(loaded.policy.effective(p)).unwrap_or(Value::Null),
        );
    }
    let recent: Vec<Value> = read_recent_audit(&access_audit_path(&loaded.path), audit_limit)
        .into_iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect();
    serde_json::json!({
        "ok": true,
        "path": loaded.path.display().to_string(),
        "exists": loaded.exists,
        "text": loaded.raw_text,
        "rev": loaded.rev,
        "enabled": loaded.policy.enabled,
        "audit_enabled": loaded.policy.audit_enabled,
        "broken_error": loaded.broken_error,
        "effective": Value::Object(effective),
        "recent": recent,
    })
}
