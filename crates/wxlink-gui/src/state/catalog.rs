//! 离线备份/解析页面的 UI 状态。这里只存表单和查询结果，不直接做文件操作。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use wxlink_catalog::{
    AttachmentGcReport, AttachmentMode, CatalogStats, ChatInfo, ConversationView, MessageQuery,
    MessageView, Rule, SourceView, SyncMode,
};
use wxlink_vault::repository::{PruneOptions, PruneReport};

pub const KIND_OPTIONS: &[&str] = &[
    "text",
    "image",
    "file",
    "voice",
    "video",
    "quote",
    "emoji",
    "chat_record",
    "miniprogram_h5",
    "link",
    "system",
    "revoke",
    "other",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppPage {
    #[default]
    Live,
    Backup,
    Records,
    Browse,
}

impl AppPage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Live => "实时会话",
            Self::Backup => "数据与备份",
            Self::Records => "聊天档案",
            Self::Browse => "数据浏览",
        }
    }
}

/// 聊天档案里点“预览图片”后的内存结果。纹理只在本次界面会话中持有；
/// 解密后的像素不落盘、不写回归档。`TextureHandle` 本身不实现 Debug，这里手写。
#[derive(Clone)]
pub struct ArchivePreview {
    pub message_id: i64,
    pub title: String,
    pub info: String,
    pub texture: Option<eframe::egui::TextureHandle>,
    pub error: Option<String>,
}

impl std::fmt::Debug for ArchivePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchivePreview")
            .field("message_id", &self.message_id)
            .field("title", &self.title)
            .field("info", &self.info)
            .field("has_texture", &self.texture.is_some())
            .field("error", &self.error)
            .finish()
    }
}

/// 只活在本次进程里的密钥输入。故意不实现会泄露内容的 Debug/Display。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct MaskedKey(pub String);

impl std::fmt::Debug for MaskedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaskedKey(***)")
    }
}

impl MaskedKey {
    pub fn trimmed(&self) -> Option<&str> {
        let value = self.0.trim();
        (!value.is_empty()).then_some(value)
    }
}

/// 旧备份清理预览快照：绑定当时的仓库路径输入与保留参数。
/// 参数或路径一改就要求重新预览，确认按钮不会拿旧清单去清另一组参数。
#[derive(Debug, Clone)]
pub struct PrunePreviewState {
    pub vault_input: String,
    pub options: PruneOptions,
    pub report: PruneReport,
}

#[derive(Debug, Clone)]
pub struct CatalogState {
    pub page: AppPage,
    pub db_path: String,
    pub vault_path: String,
    pub account_dir: String,
    pub busy: bool,
    pub status: String,
    pub error: Option<String>,
    pub last_report: String,

    // 备份/解析范围表单
    pub chats: Vec<ChatInfo>,
    pub chat_filter: String,
    pub selected_chats: BTreeSet<String>,
    pub rule_name: String,
    pub days: String,
    pub kinds: BTreeSet<String>,
    pub attachments: AttachmentMode,
    pub rule_mode: SyncMode,
    pub auto_run: bool,
    pub rules: Vec<Rule>,

    // 档案库内容
    pub conversations: Vec<ConversationView>,
    pub sources: Vec<SourceView>,
    pub stats: Option<CatalogStats>,
    pub known_kinds: Vec<String>,
    pub selected_conversation: Option<i64>,

    // 查看筛选
    pub search: String,
    pub view_kinds: BTreeSet<String>,
    pub view_days: String,
    pub messages: Vec<MessageView>,
    pub view_note: String,

    // 离线附件预览（只存内存）与静态站点导出
    pub preview: Option<ArchivePreview>,
    /// V2 图片密钥只留在本次界面进程内存里，不写配置、不进入日志/站点文件。
    pub media_key: MaskedKey,
    pub site_out: String,

    // 外部导入
    pub import_path: String,
    pub import_format: String,
    pub import_conversation: String,
    pub import_mode: SyncMode,

    // 无主附件清理（预览→确认）与媒体文件保全/备份仓库清理（预览→确认）
    pub gc_preview: Option<AttachmentGcReport>,
    pub media_max_mib: String,
    pub prune_keep_db: String,
    pub prune_keep_media: String,
    pub prune_min_age_hours: String,
    pub prune_preview: Option<PrunePreviewState>,
}

impl Default for CatalogState {
    fn default() -> Self {
        Self::for_args(&[])
    }
}

impl CatalogState {
    /// 按启动参数（含 `--data-dir`）计算默认档案库与备份仓库位置。
    pub fn for_args(args: &[String]) -> Self {
        let base = wxlink_paths::plan_for_args(args)
            .map(|p| p.data_root)
            .ok()
            .or_else(|| wxlink_paths::resolve(None).ok().map(|(_, r)| r))
            .unwrap_or_else(|| std::env::temp_dir().join("WxLink"));
        Self::with_base(base)
    }

    pub fn with_base(base: PathBuf) -> Self {
        let pick_path = |key: &str, fallback: PathBuf| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or(fallback)
        };
        let page = match std::env::var("WXLINK_GUI_START_PAGE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "backup" | "data" => AppPage::Backup,
            "records" | "archive" => AppPage::Records,
            "browse" | "explore" => AppPage::Browse,
            _ => AppPage::Live,
        };
        Self {
            page,
            db_path: pick_path(
                "WXLINK_CATALOG_DB",
                base.join("catalog").join("catalog.sqlite"),
            )
            .display()
            .to_string(),
            vault_path: pick_path(
                "WXLINK_CATALOG_VAULT",
                base.join("backups").join("wechat-db"),
            )
            .display()
            .to_string(),
            account_dir: String::new(),
            busy: false,
            status: "请选择备份仓库，扫描聊天列表后勾选要解析的会话。".into(),
            error: None,
            last_report: String::new(),
            chats: Vec::new(),
            chat_filter: String::new(),
            selected_chats: BTreeSet::new(),
            rule_name: "默认解析范围".into(),
            days: String::new(),
            kinds: BTreeSet::new(),
            attachments: AttachmentMode::None,
            rule_mode: SyncMode::Merge,
            auto_run: false,
            rules: Vec::new(),
            conversations: Vec::new(),
            sources: Vec::new(),
            stats: None,
            known_kinds: Vec::new(),
            selected_conversation: None,
            search: String::new(),
            view_kinds: BTreeSet::new(),
            view_days: String::new(),
            messages: Vec::new(),
            view_note: "还没有解析记录。可先导入外部聊天记录，或在“数据与备份”里扫描并解析。"
                .into(),
            preview: None,
            media_key: MaskedKey::default(),
            site_out: suggest_site_out(&base).display().to_string(),
            import_path: String::new(),
            import_format: "auto".into(),
            import_conversation: String::new(),
            import_mode: SyncMode::Merge,
            gc_preview: None,
            media_max_mib: "512".into(),
            prune_keep_db: "5".into(),
            prune_keep_media: "3".into(),
            prune_min_age_hours: "24".into(),
            prune_preview: None,
        }
    }

    /// 给下一次导出建议一个全新目录（站点本身拒绝覆盖旧目录）。
    pub fn suggest_next_site_dir(&mut self) {
        if let Some(base) = Path::new(self.db_path.trim())
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
        {
            self.site_out = suggest_site_out(&base).display().to_string();
        }
    }

    pub fn media_options(&self) -> Result<wxlink_vault::repository::MediaBackupOptions, String> {
        let raw = self.media_max_mib.trim();
        let mib: u64 = if raw.is_empty() {
            512
        } else {
            raw.parse()
                .map_err(|_| format!("单文件上限 MiB 需要非负整数（0=不限）：{raw}"))?
        };
        Ok(wxlink_vault::repository::MediaBackupOptions {
            max_file_bytes: mib.saturating_mul(1024 * 1024),
            ..Default::default()
        })
    }

    pub fn current_prune_options(&self) -> Result<PruneOptions, String> {
        let keep_db: usize = self
            .prune_keep_db
            .trim()
            .parse()
            .map_err(|_| "数据库保留版本数需要正整数（>=1）".to_string())?;
        let keep_media: usize = self
            .prune_keep_media
            .trim()
            .parse()
            .map_err(|_| "媒体保留版本数需要正整数（>=1）".to_string())?;
        if keep_db == 0 || keep_media == 0 {
            return Err("保留版本数必须 >= 1（当前最新版本永不清理）".into());
        }
        let min_age_hours: u64 = self
            .prune_min_age_hours
            .trim()
            .parse()
            .map_err(|_| "最小对象年龄小时需要非负整数".to_string())?;
        Ok(PruneOptions {
            keep_db_versions: keep_db,
            keep_media_versions: keep_media,
            min_object_age_hours: min_age_hours,
        })
    }

    pub fn prune_preview_matches(&self) -> bool {
        let Some(p) = &self.prune_preview else {
            return false;
        };
        p.vault_input == self.vault_path.trim()
            && self.current_prune_options().ok().as_ref() == Some(&p.options)
    }

    pub fn kind_choices(&self) -> Vec<String> {
        let mut out: Vec<String> = KIND_OPTIONS.iter().map(|s| (*s).to_string()).collect();
        for kind in &self.known_kinds {
            if !out.iter().any(|k| k == kind) {
                out.push(kind.clone());
            }
        }
        out
    }

    pub fn build_rule(&self) -> Result<Rule, String> {
        let name = self.rule_name.trim();
        if name.is_empty() {
            return Err("规则名不能为空".into());
        }
        let days = if self.days.trim().is_empty() {
            None
        } else {
            let n: i64 = self
                .days
                .trim()
                .parse()
                .map_err(|_| format!("最近天数需要正整数：{}", self.days.trim()))?;
            if n <= 0 {
                return Err("最近天数需要正整数".into());
            }
            Some(n)
        };
        let chats = if self.chats.is_empty() {
            // 还没扫描过会话列表时，不把空勾选误解成“不要任何会话”。
            None
        } else {
            Some(self.selected_chats.iter().cloned().collect())
        };
        Ok(Rule {
            id: None,
            name: name.to_string(),
            chats,
            days,
            after_time: None,
            before_time: None,
            kinds: self.kinds.iter().cloned().collect(),
            attachments: self.attachments,
            auto_run: self.auto_run,
        })
    }

    pub fn apply_rule(&mut self, rule: &Rule) {
        self.rule_name = rule.name.clone();
        self.selected_chats = rule
            .chats
            .as_ref()
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();
        // chats 还没扫描时无法显示勾选状态；只填能填的。
        self.days = rule.days.map(|d| d.to_string()).unwrap_or_default();
        self.kinds = rule.kinds.iter().map(|s| s.to_ascii_lowercase()).collect();
        self.attachments = rule.attachments;
        self.auto_run = rule.auto_run;
    }

    pub fn view_query(&self) -> MessageQuery {
        let after_time = self
            .view_days
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
            .map(|n| {
                wxlink_common::time::now_ts_and_text()
                    .0
                    .saturating_sub(n.saturating_mul(86_400))
            });
        MessageQuery {
            conversation_id: self.selected_conversation,
            source_id: None,
            search: self.search.clone(),
            kinds: self.view_kinds.iter().cloned().collect(),
            after_time,
            before_time: None,
            limit: 300,
            offset: 0,
            order: Default::default(),
        }
    }
}

pub fn suggest_site_out(base: &Path) -> PathBuf {
    let dir = base.join("exports");
    let stamp = wxlink_common::time::now_ts_and_text().0;
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            dir.join(format!("archive-site-{stamp}"))
        } else {
            dir.join(format!("archive-site-{stamp}-{n}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!(
        "archive-site-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_rule_carries_chat_time_and_kind_scope() {
        let mut state = CatalogState {
            chats: vec![ChatInfo {
                chat_wxid: "wxid_a".into(),
                display_name: "甲".into(),
                chat_type: "direct".into(),
                message_count: 3,
                first_time: 1,
                last_time: 2,
                table_name: "Msg_a".into(),
            }],
            rule_name: "测试规则".into(),
            days: "30".into(),
            attachments: AttachmentMode::Copy,
            auto_run: true,
            ..Default::default()
        };
        state.selected_chats.insert("wxid_a".into());
        state.kinds.insert("text".into());
        state.kinds.insert("image".into());
        let rule = state.build_rule().unwrap();
        assert_eq!(rule.name, "测试规则");
        assert_eq!(rule.chats, Some(vec!["wxid_a".into()]));
        assert_eq!(rule.days, Some(30));
        assert_eq!(rule.kinds, vec!["image".to_string(), "text".to_string()]);
        assert_eq!(rule.attachments, AttachmentMode::Copy);
        assert!(rule.auto_run);
        assert_eq!(state.rule_mode, SyncMode::Merge);
        assert_eq!(state.import_mode, SyncMode::Merge);

        state.days = "0".into();
        assert!(state.build_rule().is_err());
        state.days.clear();
        state.rule_name.clear();
        assert!(state.build_rule().is_err());
    }

    #[test]
    fn data_dir_drives_default_catalog_vault_and_site_paths() {
        let root =
            std::env::temp_dir().join(format!("wxlink-gui-data-dir-test-{}", std::process::id()));
        let custom = root.join("D盘数据");
        let args = vec!["--data-dir".to_string(), custom.display().to_string()];
        let state = CatalogState::for_args(&args);
        assert_eq!(
            Path::new(&state.db_path),
            custom.join("catalog").join("catalog.sqlite")
        );
        assert_eq!(
            Path::new(&state.vault_path),
            custom.join("backups").join("wechat-db")
        );
        assert!(Path::new(&state.site_out).starts_with(custom.join("exports")));
    }

    #[test]
    fn prune_confirmation_invalidated_by_parameter_or_repo_edit() {
        let mut s = CatalogState::with_base(PathBuf::from("D:/demo-root"));
        s.vault_path = "D:/demo-repo".into();
        let opts = s.current_prune_options().unwrap();
        s.prune_preview = Some(PrunePreviewState {
            vault_input: s.vault_path.trim().to_string(),
            options: opts,
            report: PruneReport::default(),
        });
        assert!(s.prune_preview_matches());
        s.prune_keep_db = "2".into();
        assert!(!s.prune_preview_matches(), "改保留参数后必须重新预览");
        s.prune_keep_db = "5".into();
        assert!(s.prune_preview_matches());
        s.vault_path = "D:/other-repo".into();
        assert!(!s.prune_preview_matches(), "换仓库路径后必须重新预览");
        assert!(s.media_options().is_ok());
        s.media_max_mib = "0".into();
        assert_eq!(s.media_options().unwrap().max_file_bytes, 0);
        assert!(s.prune_keep_db.parse::<usize>().is_ok());
    }
}
