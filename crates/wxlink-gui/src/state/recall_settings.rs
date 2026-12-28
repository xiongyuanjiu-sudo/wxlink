//! 配置窗口「微信本体增强」面板的状态与 profile `[recall]` / `[ui_enhance]` 共享写回逻辑（两个表单共用 text/rev/dirty，绝不互相覆盖）。
//!
//! 2026-12-27 起通道2 由 profile `[recall]` 维护（不再读写 `bot-config.toml`，也不改 `resident`/`inject_mode`）：
//! 线上走 engine 的 `profile_recall_get` / `profile_recall_set`，表单只投影 7 个运行策略键，
//! 其余 RVA/偏移/`verified`/`meta` 一个值都不碰，未改动时逐字节 noop。

use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table};

use crate::dto::{ProfileRecallData, RecallItem, SessionItem};

/// `[recall]` 运行策略键缺省值（与 `RecallProfile` / `GuardSettings` 默认值一致）。
pub const DEFAULT_BADGE_TEXT: &str = "已防撤回";
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_ENABLED: bool = false;
const DEFAULT_ALL_SESSIONS: bool = true;
const DEFAULT_DRY_RUN: bool = false;
const DEFAULT_BADGE_ENABLED: bool = true;

/// 防撤回通道内部三类页面（嵌入配置窗口「微信本体增强」分类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecallSection {
    /// 通道1：只读留档（零注入快照、提示反查、滑窗差集、图片保全；无开关）。
    #[default]
    Channel1,
    /// 通道2：全量拦截与自动卸载（profile `[recall]` 参数，保存即热重配）。
    Channel2,
    /// 留档记录与通道2 实时状态汇总。
    Records,
}

impl RecallSection {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Channel1 => "通道1 · 只读留档",
            Self::Channel2 => "通道2 · 全量拦截",
            Self::Records => "留档记录与状态",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Channel1 => "零注入快照留档 · 随读取/监控自动工作（无开关）",
            Self::Channel2 => "profile [recall] 维护 · 默认全量 · 心跳自卸兜底",
            Self::Records => "通道1 与通道2 留档汇总 · 实时安装与自卸状态",
        }
    }
}

/// 配置窗口「微信本体增强」右栏顶部的二级子页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WeChatEnhanceSub {
    /// 本体增强绘制（发送秒数 / 发送者 wxid / 群主与群管理员 / 可选昵称叠加标签）。
    #[default]
    Drawing,
    /// 防撤回通道1：只读留档（无开关）。
    Channel1,
    /// 防撤回通道2：全量拦截与心跳自卸。
    Channel2,
    /// 防撤回留档记录与通道2 实时状态。
    Records,
}

impl WeChatEnhanceSub {
    pub const ALL: [Self; 4] = [Self::Drawing, Self::Channel1, Self::Channel2, Self::Records];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Drawing => "本体增强绘制",
            Self::Channel1 => "防撤回 · 通道1",
            Self::Channel2 => "防撤回 · 通道2",
            Self::Records => "留档记录与状态",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Drawing => "原生 Qt 标签叠加 · 时间精确到秒 / wxid / 群主与群管理员",
            Self::Channel1 => "零注入快照留档 · 自动工作（无开关）",
            Self::Channel2 => "profile [recall] 维护 · 默认全量 · 心跳自卸兜底",
            Self::Records => "通道1 与通道2 留档汇总 · 实时安装与自卸状态",
        }
    }

    pub const fn keywords(self) -> &'static str {
        match self {
            Self::Drawing => "绘制 本体增强 增强绘制 本体增强绘制 时间 秒数 wxid 群主 管理员 群管理 身份 标签 昵称 气泡 叠加 drawing seconds tag overlay",
            Self::Channel1 => "通道1 通道一 只读 留档 快照 提示 差集 图片 channel1",
            Self::Channel2 => "通道2 通道二 拦截 全量 心跳 自卸 卸载 角标 防撤回 撤回 guard intercept channel2",
            Self::Records => "记录 留档 来源 日志 汇总 record list",
        }
    }

    fn matches_keyword(self, kw: &str) -> bool {
        let hay =
            format!("{} {} {}", self.label(), self.subtitle(), self.keywords()).to_lowercase();
        hay.contains(kw)
    }
}

/// 左栏筛选词落到「微信本体增强」内部子页：当前子页仍匹配则保持，否则选首个匹配子页；无匹配保持原选择。
pub fn resolve_wechat_enhance_sub(current: WeChatEnhanceSub, filter: &str) -> WeChatEnhanceSub {
    let kw = filter.trim().to_lowercase();
    if kw.is_empty() {
        return current;
    }
    let matched = |s: WeChatEnhanceSub| {
        s.matches_keyword(&kw) || kw.split_whitespace().all(|part| s.matches_keyword(part))
    };
    if matched(current) {
        return current;
    }
    WeChatEnhanceSub::ALL
        .into_iter()
        .find(|s| matched(*s))
        .unwrap_or(current)
}

/// profile `[recall]` 可写运行策略表单（只含 7 个策略键，不含任何 RVA/偏移/`verified`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallGuardForm {
    pub enabled: bool,
    pub all_sessions: bool,
    pub filter_session: String,
    pub dry_run: bool,
    pub badge_enabled: bool,
    pub badge_text: String,
    pub heartbeat_timeout_ms: u64,
}

impl Default for RecallGuardForm {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_ENABLED,
            all_sessions: DEFAULT_ALL_SESSIONS,
            filter_session: String::new(),
            dry_run: DEFAULT_DRY_RUN,
            badge_enabled: DEFAULT_BADGE_ENABLED,
            badge_text: DEFAULT_BADGE_TEXT.to_string(),
            heartbeat_timeout_ms: DEFAULT_HEARTBEAT_TIMEOUT_MS,
        }
    }
}

fn rg_bool(t: Option<&Table>, key: &str, default: bool) -> bool {
    t.and_then(|tb| tb.get(key))
        .and_then(Item::as_bool)
        .unwrap_or(default)
}

fn rg_str(t: Option<&Table>, key: &str, default: &str) -> String {
    t.and_then(|tb| tb.get(key))
        .and_then(Item::as_str)
        .unwrap_or(default)
        .to_string()
}

fn rg_u64(t: Option<&Table>, key: &str, default: u64) -> u64 {
    t.and_then(|tb| tb.get(key))
        .and_then(Item::as_integer)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(default)
}

fn write_bool_item(t: &mut Table, key: &str, want: bool, default: bool) -> bool {
    if t.get(key).and_then(Item::as_bool) == Some(want) {
        return false;
    }
    if want == default && !t.contains_key(key) {
        return false;
    }
    let old_decor = t
        .get(key)
        .and_then(Item::as_value)
        .map(|v| v.decor().clone());
    let mut val = toml_edit::Value::from(want);
    if let Some(d) = old_decor {
        *val.decor_mut() = d;
    }
    t[key] = Item::Value(val);
    true
}

fn write_str_item(t: &mut Table, key: &str, want: &str, default: &str) -> bool {
    if t.get(key).and_then(Item::as_str) == Some(want) {
        return false;
    }
    if want == default && !t.contains_key(key) {
        return false;
    }
    let old_decor = t
        .get(key)
        .and_then(Item::as_value)
        .map(|v| v.decor().clone());
    let mut val = toml_edit::Value::from(want);
    if let Some(d) = old_decor {
        *val.decor_mut() = d;
    }
    t[key] = Item::Value(val);
    true
}

fn write_int_item(t: &mut Table, key: &str, want: i64, default: i64) -> bool {
    if t.get(key).and_then(Item::as_integer) == Some(want) {
        return false;
    }
    if want == default && !t.contains_key(key) {
        return false;
    }
    let old_decor = t
        .get(key)
        .and_then(Item::as_value)
        .map(|v| v.decor().clone());
    let mut val = toml_edit::Value::from(want);
    if let Some(d) = old_decor {
        *val.decor_mut() = d;
    }
    t[key] = Item::Value(val);
    true
}

impl RecallGuardForm {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let doc: DocumentMut = text.parse().map_err(|e| format!("TOML 语法错误: {e}"))?;
        let rg = doc.as_table().get("recall").and_then(Item::as_table);
        Ok(Self {
            enabled: rg_bool(rg, "enabled", DEFAULT_ENABLED),
            all_sessions: rg_bool(rg, "all_sessions", DEFAULT_ALL_SESSIONS),
            filter_session: rg_str(rg, "filter_session", ""),
            dry_run: rg_bool(rg, "dry_run", DEFAULT_DRY_RUN),
            badge_enabled: rg_bool(rg, "badge_enabled", DEFAULT_BADGE_ENABLED),
            badge_text: rg_str(rg, "badge_text", DEFAULT_BADGE_TEXT),
            heartbeat_timeout_ms: rg_u64(rg, "heartbeat_timeout_ms", DEFAULT_HEARTBEAT_TIMEOUT_MS),
        })
    }

    pub fn guard_fields_at_default(&self) -> bool {
        self.enabled == DEFAULT_ENABLED
            && self.all_sessions == DEFAULT_ALL_SESSIONS
            && self.filter_session.is_empty()
            && self.dry_run == DEFAULT_DRY_RUN
            && self.badge_enabled == DEFAULT_BADGE_ENABLED
            && self.badge_text == DEFAULT_BADGE_TEXT
            && self.heartbeat_timeout_ms == DEFAULT_HEARTBEAT_TIMEOUT_MS
    }

    /// 本地保存门禁：全量模式允许空过滤；单会话模式要求非空过滤；自卸秒数与角标文字须合法。
    pub fn filter_error(&self) -> Option<String> {
        if !self.all_sessions && self.filter_session.trim().is_empty() {
            return Some(
                "当前关闭了全量拦截（all_sessions=false）：请填写非空过滤会话，或重新勾选「全量拦截所有会话」"
                    .to_string(),
            );
        }
        if self.filter_session.trim().len() > 64 {
            return Some("filter_session 长度超过 64 字节上限".to_string());
        }
        if self.badge_enabled && self.badge_text.trim().is_empty() {
            return Some("角标文字不能为空；不需要角标时请取消勾选「显示防撤回角标」".to_string());
        }
        if self.badge_text.chars().count() > 64 {
            return Some("角标文字最多 64 个字".to_string());
        }
        if self.heartbeat_timeout_ms != 0 && !(2_000..=60_000).contains(&self.heartbeat_timeout_ms)
        {
            return Some(
                "心跳超时自卸阈值须为 0（禁用心跳超时自卸）或 2000~60000 毫秒（最小 2 秒防误抖）"
                    .to_string(),
            );
        }
        None
    }

    /// 把 7 个策略键写回 profile TOML 的 `[recall]` 段，保留 RVA/偏移/注释与所有其它段；未改动逐字节 noop。
    pub fn apply(&self, base_text: &str) -> Result<String, String> {
        let mut doc: DocumentMut = base_text
            .parse()
            .map_err(|e| format!("TOML 语法错误: {e}"))?;
        let has_rg = doc
            .as_table()
            .get("recall")
            .and_then(Item::as_table)
            .is_some();
        if !has_rg {
            if self.guard_fields_at_default() {
                return Ok(base_text.to_string());
            }
            return Err(
                "profile 缺少 [recall] 表，请在原文/适配文件中确认 [recall] 段存在后再开启通道2"
                    .to_string(),
            );
        }

        {
            let root = doc.as_table_mut();
            let Some(item) = root.get_mut("recall") else {
                return Err("profile 缺少 [recall] 表".to_string());
            };
            let Some(t) = item.as_table_mut() else {
                return Err("profile 的 recall 不是 TOML 表".to_string());
            };
            write_bool_item(t, "enabled", self.enabled, DEFAULT_ENABLED);
            write_bool_item(t, "all_sessions", self.all_sessions, DEFAULT_ALL_SESSIONS);
            write_str_item(t, "filter_session", &self.filter_session, "");
            write_bool_item(t, "dry_run", self.dry_run, DEFAULT_DRY_RUN);
            write_bool_item(
                t,
                "badge_enabled",
                self.badge_enabled,
                DEFAULT_BADGE_ENABLED,
            );
            write_str_item(t, "badge_text", &self.badge_text, DEFAULT_BADGE_TEXT);
            let hb_i64 = i64::try_from(self.heartbeat_timeout_ms)
                .map_err(|_| "heartbeat_timeout_ms 超出整数范围".to_string())?;
            write_int_item(
                t,
                "heartbeat_timeout_ms",
                hb_i64,
                i64::try_from(DEFAULT_HEARTBEAT_TIMEOUT_MS).unwrap_or(5_000),
            );
        }

        Ok(doc.to_string())
    }
}

/// `[ui_enhance]` 默认策略值（与 `UiEnhanceProfile::default()` 一致）。
pub const DEFAULT_UX_PLACEMENT: &str = "beside_bubble";

/// profile `[ui_enhance]` 的 6 个绘制策略键表单（不含任何 RVA/偏移）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiEnhanceForm {
    pub enabled: bool,
    pub show_seconds: bool,
    pub show_sender_wxid: bool,
    pub show_group_role: bool,
    pub show_sender_name: bool,
    pub placement: String,
}

impl Default for UiEnhanceForm {
    fn default() -> Self {
        Self {
            enabled: false,
            show_seconds: true,
            show_sender_wxid: true,
            show_group_role: true,
            show_sender_name: false,
            placement: DEFAULT_UX_PLACEMENT.to_string(),
        }
    }
}

impl UiEnhanceForm {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let doc: DocumentMut = text.parse().map_err(|e| format!("TOML 语法错误: {e}"))?;
        let t = doc.as_table().get("ui_enhance").and_then(Item::as_table);
        Ok(Self {
            enabled: rg_bool(t, "enabled", false),
            show_seconds: rg_bool(t, "show_seconds", true),
            show_sender_wxid: rg_bool(t, "show_sender_wxid", true),
            show_group_role: rg_bool(t, "show_group_role", true),
            show_sender_name: rg_bool(t, "show_sender_name", false),
            placement: rg_str(t, "placement", DEFAULT_UX_PLACEMENT),
        })
    }

    pub fn fields_at_default(&self) -> bool {
        !self.enabled
            && self.show_seconds
            && self.show_sender_wxid
            && self.show_group_role
            && !self.show_sender_name
            && self.placement == DEFAULT_UX_PLACEMENT
    }

    pub fn local_error(&self) -> Option<String> {
        if self.placement != "beside_bubble" && self.placement != "below_bubble" {
            return Some(
                "placement 只能是 beside_bubble（气泡外侧）或 below_bubble（气泡下方）".to_string(),
            );
        }
        None
    }

    pub fn active(&self) -> bool {
        self.enabled
            && (self.show_seconds
                || self.show_sender_wxid
                || self.show_group_role
                || self.show_sender_name)
    }

    /// 把 6 个策略键写回 profile TOML 的 `[ui_enhance]` 段；表不存在且全默认时逐字节 noop。
    pub fn apply(&self, base_text: &str) -> Result<String, String> {
        if let Some(e) = self.local_error() {
            return Err(e);
        }
        let mut doc: DocumentMut = base_text
            .parse()
            .map_err(|e| format!("TOML 语法错误: {e}"))?;
        let has_tbl = doc
            .as_table()
            .get("ui_enhance")
            .and_then(Item::as_table)
            .is_some();
        if !has_tbl {
            if self.fields_at_default() {
                return Ok(base_text.to_string());
            }
            doc.as_table_mut()
                .insert("ui_enhance", Item::Table(Table::new()));
        }
        let Some(t) = doc
            .as_table_mut()
            .get_mut("ui_enhance")
            .and_then(Item::as_table_mut)
        else {
            return Err("profile 的 ui_enhance 不是 TOML 表".to_string());
        };
        write_bool_item(t, "enabled", self.enabled, false);
        write_bool_item(t, "show_seconds", self.show_seconds, true);
        write_bool_item(t, "show_sender_wxid", self.show_sender_wxid, true);
        write_bool_item(t, "show_group_role", self.show_group_role, true);
        write_bool_item(t, "show_sender_name", self.show_sender_name, false);
        write_str_item(t, "placement", &self.placement, DEFAULT_UX_PLACEMENT);
        Ok(doc.to_string())
    }
}

/// 微信本体增强（防撤回 + 增强绘制）面板全部共享状态（`text`/`form`/`path`/`rev` 均对应 profile 文件，而非 `bot-config.toml`）。
#[derive(Debug, Clone)]
pub struct RecallSettingsState {
    pub section: RecallSection,
    pub sidebar_filter: String,
    pub loading: bool,
    pub saving: bool,
    pub validating: bool,
    pub path: String,
    pub version: String,
    pub text: String,
    pub form: RecallGuardForm,
    pub enhance_form: UiEnhanceForm,
    pub enhance_status: Value,
    pub valid: bool,
    pub problems: Vec<String>,
    pub server_error: Option<String>,
    pub parse_error: Option<String>,
    pub apply_error: Option<String>,
    pub dirty: bool,
    pub last_edit_at: Option<std::time::Instant>,
    pub last_validated_text: String,
    pub rev: Option<String>,
    pub conflict: Option<String>,

    pub archive_items: Vec<RecallItem>,
    pub external_items: Vec<RecallItem>,
    pub archive_loading: bool,
    pub external_loading: bool,
    pub external_available: bool,
    pub guard_status: Value,
    pub records_note: String,
    pub records_only_current: bool,
    pub records_source_filter: Option<String>,
    pub need_status_refresh: bool,
    pub last_guard_poll: Option<std::time::Instant>,
}

impl Default for RecallSettingsState {
    fn default() -> Self {
        Self {
            section: RecallSection::Channel2,
            sidebar_filter: String::new(),
            loading: false,
            saving: false,
            validating: false,
            path: String::new(),
            version: String::new(),
            text: String::new(),
            form: RecallGuardForm::default(),
            enhance_form: UiEnhanceForm::default(),
            enhance_status: Value::Null,
            valid: false,
            problems: Vec::new(),
            server_error: None,
            parse_error: None,
            apply_error: None,
            dirty: false,
            last_edit_at: None,
            last_validated_text: String::new(),
            rev: None,
            conflict: None,
            archive_items: Vec::new(),
            external_items: Vec::new(),
            archive_loading: false,
            external_loading: false,
            external_available: false,
            guard_status: Value::Null,
            records_note: String::new(),
            records_only_current: false,
            records_source_filter: None,
            need_status_refresh: false,
            last_guard_poll: None,
        }
    }
}

impl RecallSettingsState {
    pub fn absorb_profile(&mut self, d: &ProfileRecallData) {
        self.path = d.path.clone();
        self.version = d.version.clone();
        self.text = d.text.clone();
        self.valid = d.valid;
        self.problems = d.problems.clone();
        self.loading = false;
        self.server_error = None;
        self.parse_error = None;
        self.apply_error = None;
        self.conflict = None;
        self.rev = d.rev.clone().filter(|r| !r.trim().is_empty());
        self.dirty = false;
        self.last_validated_text = d.text.clone();
        if d.guard_status.is_object() {
            self.guard_status = d.guard_status.clone();
        }
        if d.ui_enhance_status.is_object() {
            self.enhance_status = d.ui_enhance_status.clone();
        }
        match RecallGuardForm::from_toml(&d.text) {
            Ok(f) => self.form = f,
            Err(e) => self.parse_error = Some(e),
        }
        match UiEnhanceForm::from_toml(&d.text) {
            Ok(f) => self.enhance_form = f,
            Err(e) => self.parse_error = Some(e),
        }
    }

    pub fn mark_edited(&mut self) {
        self.dirty = true;
        self.last_edit_at = Some(std::time::Instant::now());
    }

    pub fn needs_validate(&self) -> bool {
        self.text != self.last_validated_text
    }

    pub fn can_save(&self) -> bool {
        self.dirty
            && self.valid
            && self.parse_error.is_none()
            && self.apply_error.is_none()
            && self.form.filter_error().is_none()
            && self.enhance_form.local_error().is_none()
            && !self.saving
            && !self.loading
            && !self.validating
            && !self.needs_validate()
    }

    /// 把 `[recall]` 与 `[ui_enhance]` 两份表单依次投影到同一份共享 profile 文本（不互相覆盖）。
    pub fn apply_form_to_text(&mut self) {
        match self
            .form
            .apply(&self.text)
            .and_then(|next| self.enhance_form.apply(&next))
        {
            Ok(next) => {
                self.text = next;
                self.apply_error = None;
            }
            Err(e) => self.apply_error = Some(e),
        }
        self.mark_edited();
    }

    pub fn records_loading(&self) -> bool {
        self.archive_loading || self.external_loading
    }

    pub fn channel1_records(&self, current_session_wxid: Option<&str>) -> Vec<RecallItem> {
        filter_records(
            &self.archive_items,
            &[],
            self.records_only_current,
            current_session_wxid,
            None,
            Some(&["tip", "diff"]),
        )
    }

    pub fn all_records(&self, current_session_wxid: Option<&str>) -> Vec<RecallItem> {
        filter_records(
            &self.archive_items,
            &self.external_items,
            self.records_only_current,
            current_session_wxid,
            self.records_source_filter.as_deref(),
            None,
        )
    }
}

pub fn recall_source_label(source: &str) -> &str {
    match source {
        "tip" => "精确提示",
        "diff" => "滑窗差集",
        "external" => "主动拦截",
        "dry_run" => "试拦探针",
        "" => "留档",
        other => other,
    }
}

pub fn session_display_label(sessions: &[SessionItem], session_wxid: &str) -> String {
    sessions
        .iter()
        .find(|s| s.username == session_wxid)
        .map(|s| s.title().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| {
            if session_wxid.is_empty() {
                "（未知会话）".to_string()
            } else {
                session_wxid.to_string()
            }
        })
}

pub fn filter_records(
    archive: &[RecallItem],
    external: &[RecallItem],
    only_current: bool,
    current_session_wxid: Option<&str>,
    source_filter: Option<&str>,
    sources_allow: Option<&[&str]>,
) -> Vec<RecallItem> {
    let mut out: Vec<RecallItem> = archive
        .iter()
        .chain(external.iter())
        .filter(|r| {
            if !only_current {
                return true;
            }
            current_session_wxid.is_some_and(|cur| !cur.is_empty() && r.session == cur)
        })
        .filter(|r| source_filter.is_none_or(|f| r.source == f))
        .filter(|r| sources_allow.is_none_or(|allow| allow.contains(&r.source.as_str())))
        .cloned()
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.recalled_at));
    out.truncate(200);
    out
}

fn unload_reason_label(reason: &str) -> &'static str {
    match reason {
        "heartbeat_timeout" => "桥接心跳超时自卸（失联保护）",
        "bridge_stop" => "手动关闭 / 配置变更 / 停机",
        _ => "关闭卸载",
    }
}

/// 通道2 `recall_guard` 实时状态 JSON 转成可读键值行。
pub fn guard_status_rows(v: &Value) -> Vec<(String, String)> {
    let b = |k: &str| v.get(k).and_then(Value::as_bool);
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let yn = |val: Option<bool>, t: &str, f: &str| match val {
        Some(true) => t.to_string(),
        Some(false) => f.to_string(),
        None => "未知".to_string(),
    };
    let mut rows = vec![
        ("桥接线程".to_string(), yn(b("running"), "运行中", "未运行")),
        (
            "E8 拦截".to_string(),
            yn(b("installed"), "已安装", "未安装"),
        ),
        ("配置开关".to_string(), yn(b("enabled"), "启用", "关闭")),
    ];
    if let Some(as_all) = b("all_sessions") {
        rows.push((
            "拦截范围".to_string(),
            if as_all {
                "全量拦截所有会话".to_string()
            } else {
                "单会话过滤".to_string()
            },
        ));
    }
    if b("all_sessions") != Some(true) {
        if let Some(fs) = s("filter_session") {
            rows.push(("过滤会话".to_string(), fs.to_string()));
        }
    }
    if let Some(dr) = b("dry_run") {
        rows.push((
            "模式".to_string(),
            if dr {
                "dry-run（只记录不拦截）".to_string()
            } else {
                "真实拦截".to_string()
            },
        ));
    }
    if let Some(be) = b("badges_enabled") {
        rows.push((
            "气泡角标".to_string(),
            if be {
                "已启用".to_string()
            } else {
                "关闭或停用中".to_string()
            },
        ));
    }
    if let Some(hb_ms) = v
        .get("heartbeat_timeout_ms")
        .and_then(Value::as_u64)
        .filter(|_| b("running") == Some(true))
    {
        let active_now = v
            .get("active_secs_now")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        rows.push((
            "心跳保活状态".to_string(),
            if hb_ms == 0 {
                format!("持续拦截中（已值守 {active_now}s，心跳超时自卸已关）")
            } else {
                format!("心跳正常续命中（已值守 {active_now}s，断心跳 {hb_ms}ms 自卸）")
            },
        ));
    }
    if b("auto_unloaded") == Some(true) {
        let reason = s("unload_reason")
            .map(unload_reason_label)
            .unwrap_or("心跳超时保护");
        rows.push(("自动自卸触发".to_string(), format!("已自卸（{reason}）")));
    }
    if let Some(du) = b("dll_unloaded") {
        rows.push((
            "DLL 自卸状态".to_string(),
            if du {
                "已 FreeLibrary 卸载（0 模块残留）".to_string()
            } else {
                "模块未完全卸载（见下方说明）".to_string()
            },
        ));
    }
    if let Some(dropped) = v.get("payload_dropped") {
        rows.push(("payload 丢弃计数".to_string(), dropped.to_string()));
    }
    if b("unsafe_unload_refused") == Some(true) {
        rows.push((
            "安全保护".to_string(),
            "E8 未还原，按防 UAF 红线保留纯放行驻留".to_string(),
        ));
    }
    if let Some(err) = s("error") {
        rows.push(("错误".to_string(), err.to_string()));
    }
    if let Some(le) = s("last_error") {
        rows.push(("最近安装错误".to_string(), le.to_string()));
    }
    if let Some(pe) = s("profile_error").or_else(|| s("profile_load_error")) {
        rows.push(("profile 读取错误".to_string(), pe.to_string()));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile_text() -> &'static str {
        r#"# profile 头注释
[meta]
weixin_version = "4.2.1.57"
dll_size = 211900976
dll_sha256 = "ABCD"

[recall]
verified = true
call_site_rva = 0x17AAF3A
target_fn_rva = 0x17AAF90
expected_call_hex = "e8 51 00 00 00" # 原指令注释
newmsgid_offset = 0x248
session_offset = 0x270
ret_value = 1
xml_ptr_offset = 0x150
enabled = false # 默认关闭
all_sessions = true
filter_session = ""
dry_run = false
badge_enabled = true
badge_text = "已防撤回"
heartbeat_timeout_ms = 5000 # 心跳超时自卸

[qt]
verified = true
qcore_self_global = 0xC27D710
"#
    }

    #[test]
    fn default_form_is_full_with_heartbeat_timeout_unload() {
        let f = RecallGuardForm::default();
        assert!(!f.enabled && f.all_sessions);
        assert_eq!(f.heartbeat_timeout_ms, 5000);
        assert_eq!(f.filter_error(), None);
    }

    #[test]
    fn apply_is_byte_identical_noop_and_preserves_layout_fields() {
        let src = sample_profile_text();
        let form = RecallGuardForm::from_toml(src).unwrap();
        assert_eq!(
            form.apply(src).unwrap(),
            src,
            "未改动 profile 必须逐字节不变"
        );
        assert_eq!(RecallGuardForm::default().apply("").unwrap(), "");

        let mut f2 = form.clone();
        f2.enabled = true;
        f2.heartbeat_timeout_ms = 8000;
        let out = f2.apply(src).unwrap();
        assert!(out.contains("call_site_rva = 0x17AAF3A"));
        assert!(out.contains("expected_call_hex = \"e8 51 00 00 00\" # 原指令注释"));
        assert!(out.contains("heartbeat_timeout_ms = 8000 # 心跳超时自卸"));
        assert!(out.contains("enabled = true # 默认关闭"));
    }

    #[test]
    fn filter_error_allows_full_empty_filter_and_checks_heartbeat_range() {
        let mut f = RecallGuardForm::default();
        assert!(
            f.filter_error().is_none(),
            "全量模式空 filter_session 完全合法"
        );
        f.all_sessions = false;
        assert!(f.filter_error().is_some(), "单会话模式空 filter 必须提示");
        f.all_sessions = true;
        f.heartbeat_timeout_ms = 500;
        assert!(f.filter_error().is_some(), "<2000ms 心跳超时要拦截");
        f.heartbeat_timeout_ms = 0;
        assert!(f.filter_error().is_none(), "0 禁用心跳超时自卸合法");
        f.badge_text = " ".into();
        assert!(f.filter_error().is_some());
    }

    #[test]
    fn can_save_allows_full_intercept() {
        let st = RecallSettingsState {
            dirty: true,
            valid: true,
            ..RecallSettingsState::default()
        };
        assert!(st.can_save());
    }

    #[test]
    fn status_rows_show_heartbeat_and_unload_reason() {
        let running = serde_json::json!({
            "running": true, "enabled": true, "installed": true, "all_sessions": true,
            "active_secs_now": 120, "heartbeat_timeout_ms": 5000
        });
        let r1 = guard_status_rows(&running);
        assert!(r1.iter().any(|(k, v)| k == "心跳保活状态"
            && v.contains("已值守 120s")
            && v.contains("断心跳 5000ms 自卸")));

        let unloaded = serde_json::json!({
            "running": false, "enabled": true, "installed": false,
            "auto_unloaded": true, "unload_reason": "heartbeat_timeout",
            "dll_unloaded": true, "modules_left": 0
        });
        let r2 = guard_status_rows(&unloaded);
        assert!(r2
            .iter()
            .any(|(k, v)| k == "自动自卸触发" && v.contains("桥接心跳超时自卸")));
        assert!(r2
            .iter()
            .any(|(k, v)| k == "DLL 自卸状态" && v.contains("0 模块残留")));
    }

    #[test]
    fn absorb_profile_keeps_isolated_state() {
        let d = ProfileRecallData {
            path: "C:/profiles/4.2.1.57.toml".into(),
            version: "4.2.1.57".into(),
            text: sample_profile_text().into(),
            valid: true,
            rev: Some("rev-1".into()),
            guard_status: serde_json::json!({"running": false, "installed": false}),
            ..Default::default()
        };
        let mut st = RecallSettingsState::default();
        st.absorb_profile(&d);
        assert_eq!(st.version, "4.2.1.57");
        assert_eq!(st.form.heartbeat_timeout_ms, 5000);
    }

    #[test]
    fn source_labels_and_session_display_match_expected() {
        assert_eq!(recall_source_label("tip"), "精确提示");
        assert_eq!(recall_source_label("diff"), "滑窗差集");
        assert_eq!(recall_source_label("external"), "主动拦截");
        assert_eq!(recall_source_label("dry_run"), "试拦探针");
        let sessions = vec![SessionItem {
            username: "wxid_a".into(),
            display: "好友甲".into(),
            is_group: false,
            table: "Msg_x".into(),
            last_time: 0,
            idle_seconds: -1,
            total: 1,
            dbs: vec![],
        }];
        assert_eq!(session_display_label(&sessions, "wxid_a"), "好友甲");
    }
}

/// 本体增强绘制 `ui_enhance` 实时状态 JSON 转成可读键值行。
pub fn enhance_status_rows(v: &Value) -> Vec<(String, String)> {
    let b = |k: &str| v.get(k).and_then(Value::as_bool);
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let running = b("running") == Some(true);
    let phase = s("phase").unwrap_or("");
    let state_text = if !running {
        "未运行（开启绘制并保存后自动拉起标准泵）".to_string()
    } else if b("auto_unloaded") == Some(true) {
        "已心跳自卸（桥接失联超时，已清标签并自卸模块）".to_string()
    } else {
        match phase {
            "ok" => "绘制中（心跳正常续命中）".to_string(),
            "window_minimized" => "窗口最小化中 · 已暂停绘制同步（零控件遍历）".to_string(),
            "no_visible_chat" => "运行中 · 当前无可见聊天窗口".to_string(),
            "session_unresolved" => {
                "运行中 · 当前会话暂无文本/时间锚点（已清标签不猜测）".to_string()
            }
            "query_error" | "sync_error" => {
                "运行中 · Qt 同步重试中（拦截/心跳不受影响）".to_string()
            }
            _ => "桥接运行中 · 正在同步".to_string(),
        }
    };
    let mut rows = vec![
        ("增强绘制状态".to_string(), state_text),
        (
            "共用标准泵".to_string(),
            if running {
                "标准 LoadLibrary 常驻泵运行中（内存覆盖注入方式，不改配置文件）".to_string()
            } else {
                "未拉起".to_string()
            },
        ),
    ];
    if let Some(sess) = s("session") {
        let tag = if b("is_group") == Some(true) {
            format!("{sess}（群聊）")
        } else {
            sess.to_string()
        };
        rows.push(("当前识别会话".to_string(), tag));
    }
    if v.get("visible_rows").and_then(Value::as_u64).is_some() {
        let vr = v.get("visible_rows").and_then(Value::as_u64).unwrap_or(0);
        let mr = v.get("matched_rows").and_then(Value::as_u64).unwrap_or(0);
        let dt = v.get("drawn_tags").and_then(Value::as_u64).unwrap_or(0);
        rows.push((
            "行匹配与标签".to_string(),
            format!("可见 {vr} 行 · 置信对齐 {mr} 行 · 已贴 {dt} 个标签"),
        ));
    }
    if b("is_group") == Some(true) {
        let owner = s("owner").unwrap_or("未读到");
        let ac = v.get("admin_count").and_then(Value::as_u64).unwrap_or(0);
        rows.push((
            "群身份信息".to_string(),
            format!("群主 {owner} · 群管理员 {ac} 人"),
        ));
    }
    if let Some(note) = s("note") {
        rows.push(("说明".to_string(), note.to_string()));
    }
    if let Some(err) = s("last_error") {
        rows.push(("最近同步提示".to_string(), err.to_string()));
    }
    rows
}

#[cfg(test)]
mod ui_enhance_form_tests {
    use super::*;
    use crate::dto::ProfileRecallData;

    #[test]
    fn ui_enhance_form_default_noop_and_shared_text_no_clobber() {
        let base = "[recall]\nverified = true\nenabled = false\nall_sessions = true\nfilter_session = \"\"\ndry_run = false\nbadge_enabled = true\nbadge_text = \"已防撤回\"\nheartbeat_timeout_ms = 5000\n";
        let udef = UiEnhanceForm::default();
        assert_eq!(
            udef.apply(base).unwrap(),
            base,
            "缺 [ui_enhance] 且全默认时必须逐字节 noop"
        );

        let mut st = RecallSettingsState {
            text: base.to_string(),
            form: RecallGuardForm::from_toml(base).unwrap(),
            enhance_form: UiEnhanceForm::default(),
            ..Default::default()
        };
        st.enhance_form.enabled = true;
        st.enhance_form.placement = "below_bubble".to_string();
        st.apply_form_to_text();
        let after_u = st.text.clone();
        assert!(after_u.contains("[ui_enhance]"));
        assert_eq!(st.form.apply(&after_u).unwrap(), after_u);

        // 再改通道2 的字段：增强表单的改动必须原样保留，反之亦然
        st.form.enabled = true;
        st.apply_form_to_text();
        let both = st.text.clone();
        let uf = UiEnhanceForm::from_toml(&both).unwrap();
        let rf = RecallGuardForm::from_toml(&both).unwrap();
        assert!(uf.enabled && uf.placement == "below_bubble");
        assert!(rf.enabled);
        assert!(st.dirty, "apply_form_to_text 必须标脏");
    }

    #[test]
    fn resolve_wechat_enhance_sub_filters_naturally() {
        assert_eq!(
            resolve_wechat_enhance_sub(WeChatEnhanceSub::Drawing, "通道2"),
            WeChatEnhanceSub::Channel2
        );
        assert_eq!(
            resolve_wechat_enhance_sub(WeChatEnhanceSub::Channel2, "群主"),
            WeChatEnhanceSub::Drawing
        );
        assert_eq!(
            resolve_wechat_enhance_sub(WeChatEnhanceSub::Channel2, "通道1"),
            WeChatEnhanceSub::Channel1
        );
        assert_eq!(
            resolve_wechat_enhance_sub(WeChatEnhanceSub::Channel2, ""),
            WeChatEnhanceSub::Channel2
        );
    }

    #[test]
    fn absorb_and_records_update_enhance_status() {
        let mut st = RecallSettingsState::default();
        st.absorb_profile(&ProfileRecallData {
            text:
                "[recall]\nenabled = false\n\n[ui_enhance]\nenabled = true\nshow_seconds = true\n"
                    .into(),
            path: "p.toml".into(),
            version: "4.2.1.57".into(),
            valid: true,
            ui_enhance_status: serde_json::json!({"running": true, "phase": "ok", "drawn_tags": 5}),
            ..Default::default()
        });
        assert!(st.enhance_form.enabled);
        assert_eq!(
            st.enhance_status.get("drawn_tags").and_then(Value::as_u64),
            Some(5)
        );
        let rows = enhance_status_rows(&st.enhance_status);
        assert!(rows
            .iter()
            .any(|(k, v)| k == "增强绘制状态" && v.contains("绘制中")));
    }
}
