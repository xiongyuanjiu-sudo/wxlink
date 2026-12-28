//! 「数据浏览」页状态与查询参数。

use serde_json::{Map, Value};
use wxlink_ipc::Op;
use wxlink_vault::{
    ContactQuery, ContactsPage, FavoriteQuery, FavoritesPage, GroupMembersView, GroupQuery,
    MomentQuery, MomentsPage, Vault, VaultError,
};

pub const CONTACT_KIND_OPTIONS: [(&str, &str); 8] = [
    ("friend", "好友"),
    ("group", "群聊"),
    ("official", "公众号"),
    ("openim", "企业微信"),
    ("stranger", "陌生人"),
    ("cached", "群成员缓存"),
    ("other", "其他"),
    ("all", "全部"),
];

pub const FAVORITE_TYPE_OPTIONS: [(&str, &str); 14] = [
    ("", "全部类型"),
    ("text", "文本"),
    ("image", "图片"),
    ("voice", "语音"),
    ("video", "视频"),
    ("link", "链接"),
    ("location", "位置"),
    ("music", "音乐"),
    ("file", "文件"),
    ("chat_log", "聊天记录"),
    ("app_msg", "应用消息"),
    ("chat_record", "合并转发"),
    ("note", "笔记"),
    ("miniprogram", "小程序"),
];

pub const DAYS_OPTIONS: [(i64, &str); 5] = [
    (0, "全部时间"),
    (7, "最近 7 天"),
    (30, "最近 30 天"),
    (90, "最近 90 天"),
    (365, "最近一年"),
];

pub fn category_label(category: &str) -> &'static str {
    match category {
        "friend" => "好友",
        "group" => "群聊",
        "official" => "公众号",
        "openim" => "企业微信",
        "stranger" => "陌生人",
        "cached" => "群成员缓存",
        _ => "其他",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseTab {
    Contacts,
    Moments,
    Favorites,
    GroupMembers,
}

impl BrowseTab {
    pub const OPTIONS: [(BrowseTab, &str); 4] = [
        (BrowseTab::Contacts, "通讯录/好友"),
        (BrowseTab::Moments, "朋友圈"),
        (BrowseTab::Favorites, "收藏夹"),
        (BrowseTab::GroupMembers, "群成员"),
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Contacts => "通讯录/好友",
            Self::Moments => "朋友圈",
            Self::Favorites => "收藏夹",
            Self::GroupMembers => "群成员",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseSource {
    Live,
    Vault,
}

impl BrowseSource {
    pub const OPTIONS: [(BrowseSource, &str); 2] = [
        (BrowseSource::Live, "实时快照（engine）"),
        (BrowseSource::Vault, "离线仓库（备份）"),
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Live => "实时快照（engine）",
            Self::Vault => "离线仓库（备份）",
        }
    }
}

#[derive(Debug, Clone)]
pub enum BrowseQuery {
    Contacts(ContactQuery),
    Moments(MomentQuery),
    Favorites(FavoriteQuery),
    GroupMembers(GroupQuery),
}

impl BrowseQuery {
    pub fn tab(&self) -> BrowseTab {
        match self {
            Self::Contacts(_) => BrowseTab::Contacts,
            Self::Moments(_) => BrowseTab::Moments,
            Self::Favorites(_) => BrowseTab::Favorites,
            Self::GroupMembers(_) => BrowseTab::GroupMembers,
        }
    }

    pub fn wire_op(&self) -> Op {
        match self {
            Self::Contacts(_) => Op::Contacts,
            Self::Moments(_) => Op::Moments,
            Self::Favorites(_) => Op::Favorites,
            Self::GroupMembers(_) => Op::GroupMembers,
        }
    }

    pub fn params(&self) -> Map<String, Value> {
        let mut p = Map::new();
        match self {
            Self::Contacts(q) => {
                p.insert("kind".into(), Value::from(q.kind.clone()));
                p.insert("query".into(), Value::from(q.query.clone()));
                p.insert("limit".into(), Value::from(q.limit));
                p.insert("offset".into(), Value::from(q.offset));
            }
            Self::Moments(q) => {
                p.insert("query".into(), Value::from(q.query.clone()));
                if let Some(user) = q.user.as_ref().filter(|u| !u.is_empty()) {
                    p.insert("user".into(), Value::from(user.clone()));
                }
                if let Some(after) = q.after_time {
                    p.insert("after_time".into(), Value::from(after));
                }
                if let Some(before) = q.before_time {
                    p.insert("before_time".into(), Value::from(before));
                }
                p.insert("limit".into(), Value::from(q.limit));
                p.insert("offset".into(), Value::from(q.offset));
            }
            Self::Favorites(q) => {
                p.insert("query".into(), Value::from(q.query.clone()));
                if let Some(t) = q.fav_type {
                    p.insert("type".into(), Value::from(t));
                }
                if let Some(tag) = q.tag.as_ref().filter(|t| !t.is_empty()) {
                    p.insert("tag".into(), Value::from(tag.clone()));
                }
                if let Some(after) = q.after_time {
                    p.insert("after_time".into(), Value::from(after));
                }
                if let Some(before) = q.before_time {
                    p.insert("before_time".into(), Value::from(before));
                }
                p.insert("limit".into(), Value::from(q.limit));
                p.insert("offset".into(), Value::from(q.offset));
            }
            Self::GroupMembers(q) => {
                p.insert("group".into(), Value::from(q.group.clone()));
                p.insert("limit".into(), Value::from(q.limit));
                p.insert("offset".into(), Value::from(q.offset));
            }
        }
        p
    }

    pub fn run_vault(&self, vault: &Vault) -> Result<BrowseData, VaultError> {
        match self {
            Self::Contacts(q) => wxlink_vault::query_contacts(vault, q).map(BrowseData::Contacts),
            Self::Moments(q) => wxlink_vault::query_moments(vault, q).map(BrowseData::Moments),
            Self::Favorites(q) => {
                wxlink_vault::query_favorites(vault, q).map(BrowseData::Favorites)
            }
            Self::GroupMembers(q) => {
                wxlink_vault::group_members(vault, q).map(BrowseData::GroupMembers)
            }
        }
    }

    fn offset(&self) -> usize {
        match self {
            Self::Contacts(q) => q.offset,
            Self::Moments(q) => q.offset,
            Self::Favorites(q) => q.offset,
            Self::GroupMembers(q) => q.offset,
        }
    }
}

impl PartialEq for BrowseQuery {
    fn eq(&self, other: &Self) -> bool {
        self.wire_op() == other.wire_op() && self.params() == other.params()
    }
}

impl Eq for BrowseQuery {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowseData {
    Contacts(ContactsPage),
    Moments(MomentsPage),
    Favorites(FavoritesPage),
    GroupMembers(GroupMembersView),
}

impl BrowseData {
    pub fn from_engine_json(q: &BrowseQuery, data: Value) -> Result<Self, String> {
        // engine 在 Page 字段外还附带 ok/source/read_only/returned/query 等键；
        // serde 默认忽略未声明字段，直接按对应 Page 反序列化即可。
        let page_name = q.tab().label();
        match q {
            BrowseQuery::Contacts(_) => serde_json::from_value::<ContactsPage>(data)
                .map(Self::Contacts)
                .map_err(|e| format!("{page_name} 返回数据解析失败：{e}")),
            BrowseQuery::Moments(_) => serde_json::from_value::<MomentsPage>(data)
                .map(Self::Moments)
                .map_err(|e| format!("{page_name} 返回数据解析失败：{e}")),
            BrowseQuery::Favorites(_) => serde_json::from_value::<FavoritesPage>(data)
                .map(Self::Favorites)
                .map_err(|e| format!("{page_name} 返回数据解析失败：{e}")),
            BrowseQuery::GroupMembers(_) => serde_json::from_value::<GroupMembersView>(data)
                .map(Self::GroupMembers)
                .map_err(|e| format!("{page_name} 返回数据解析失败：{e}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContactsTabState {
    pub kind: String,
    pub query_input: String,
    pub limit: usize,
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub page: Option<ContactsPage>,
    pub(crate) last_query: Option<BrowseQuery>,
}

impl Default for ContactsTabState {
    fn default() -> Self {
        Self {
            kind: "friend".into(),
            query_input: String::new(),
            limit: 50,
            offset: 0,
            loading: false,
            error: None,
            page: None,
            last_query: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MomentsTabState {
    pub query_input: String,
    pub user_input: String,
    pub days: i64,
    pub limit: usize,
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub page: Option<MomentsPage>,
    pub(crate) last_query: Option<BrowseQuery>,
}

impl Default for MomentsTabState {
    fn default() -> Self {
        Self {
            query_input: String::new(),
            user_input: String::new(),
            days: 0,
            limit: 20,
            offset: 0,
            loading: false,
            error: None,
            page: None,
            last_query: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FavoritesTabState {
    pub type_filter: String,
    pub tag_input: String,
    pub query_input: String,
    pub days: i64,
    pub limit: usize,
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub page: Option<FavoritesPage>,
    pub(crate) last_query: Option<BrowseQuery>,
}

impl Default for FavoritesTabState {
    fn default() -> Self {
        Self {
            type_filter: String::new(),
            tag_input: String::new(),
            query_input: String::new(),
            days: 0,
            limit: 20,
            offset: 0,
            loading: false,
            error: None,
            page: None,
            last_query: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupMembersTabState {
    pub group_input: String,
    pub limit: usize,
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub page: Option<GroupMembersView>,
    pub(crate) last_query: Option<BrowseQuery>,
}

impl Default for GroupMembersTabState {
    fn default() -> Self {
        Self {
            group_input: String::new(),
            limit: 100,
            offset: 0,
            loading: false,
            error: None,
            page: None,
            last_query: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowseState {
    pub source: BrowseSource,
    pub tab: BrowseTab,
    pub vault_path: String,
    pub contacts: ContactsTabState,
    pub moments: MomentsTabState,
    pub favorites: FavoritesTabState,
    pub group_members: GroupMembersTabState,
    pub auto_load_done: bool,
    pub notice: String,
}

impl BrowseState {
    pub fn new(vault_path: String, offline: bool) -> Self {
        Self {
            source: if offline {
                BrowseSource::Vault
            } else {
                BrowseSource::Live
            },
            vault_path,
            ..Default::default()
        }
    }

    pub fn set_offline(&mut self, offline: bool) {
        if offline {
            self.set_source(BrowseSource::Vault, true);
        }
    }

    pub fn set_source(&mut self, source: BrowseSource, offline: bool) {
        let target = if offline { BrowseSource::Vault } else { source };
        if target == self.source {
            return;
        }
        self.source = target;
        // 切换数据源后旧结果必须清掉：否则「实时快照」的旧列表会留在屏幕上冒充「离线仓库」数据。
        self.contacts.page = None;
        self.contacts.last_query = None;
        self.contacts.loading = false;
        self.contacts.error = None;
        self.contacts.offset = 0;

        self.moments.page = None;
        self.moments.last_query = None;
        self.moments.loading = false;
        self.moments.error = None;
        self.moments.offset = 0;

        self.favorites.page = None;
        self.favorites.last_query = None;
        self.favorites.loading = false;
        self.favorites.error = None;
        self.favorites.offset = 0;

        self.group_members.page = None;
        self.group_members.last_query = None;
        self.group_members.loading = false;
        self.group_members.error = None;
        self.group_members.offset = 0;

        self.notice.clear();
    }

    pub fn switch_tab(&mut self, tab: BrowseTab) {
        self.tab = tab;
        self.notice.clear();
    }

    pub fn set_offset(&mut self, tab: BrowseTab, offset: usize) {
        match tab {
            BrowseTab::Contacts => self.contacts.offset = offset,
            BrowseTab::Moments => self.moments.offset = offset,
            BrowseTab::Favorites => self.favorites.offset = offset,
            BrowseTab::GroupMembers => self.group_members.offset = offset,
        }
    }

    pub fn jump_to_group_members(&mut self, group: &str) {
        self.group_members.group_input = group.trim().to_string();
        self.group_members.offset = 0;
        self.group_members.error = None;
        self.tab = BrowseTab::GroupMembers;
        self.notice.clear();
    }

    pub fn build_tab_query(&self, tab: BrowseTab, now_unix: i64) -> Result<BrowseQuery, String> {
        match tab {
            BrowseTab::Contacts => {
                let mut kind = self.contacts.kind.trim().to_ascii_lowercase();
                if kind.is_empty() {
                    kind = "friend".into();
                }
                if !CONTACT_KIND_OPTIONS.iter().any(|(k, _)| *k == kind) {
                    let options = CONTACT_KIND_OPTIONS
                        .iter()
                        .map(|(k, label)| format!("{k}（{label}）"))
                        .collect::<Vec<_>>()
                        .join("、");
                    return Err(format!("未知通讯录类别 {kind}；可选 kind：{options}"));
                }
                let limit = if self.contacts.limit == 0 {
                    50
                } else {
                    self.contacts.limit.min(500)
                };
                Ok(BrowseQuery::Contacts(ContactQuery {
                    kind,
                    query: self.contacts.query_input.trim().to_string(),
                    limit,
                    offset: self.contacts.offset,
                }))
            }
            BrowseTab::Moments => {
                let limit = if self.moments.limit == 0 {
                    20
                } else {
                    self.moments.limit.min(200)
                };
                let user = self.moments.user_input.trim();
                Ok(BrowseQuery::Moments(MomentQuery {
                    query: self.moments.query_input.trim().to_string(),
                    user: (!user.is_empty()).then(|| user.to_string()),
                    after_time: days_after_time(self.moments.days, now_unix),
                    before_time: None,
                    limit,
                    offset: self.moments.offset,
                }))
            }
            BrowseTab::Favorites => {
                let type_filter = self.favorites.type_filter.trim();
                let fav_type = if type_filter.is_empty() {
                    None
                } else {
                    match wxlink_vault::FavoriteType::parse(type_filter) {
                        Some(t) => Some(t),
                        None => {
                            return Err(format!(
                                "未知收藏类型 {type_filter}；请从类型下拉框选择，或填写整数类型编号"
                            ));
                        }
                    }
                };
                let tag = self.favorites.tag_input.trim();
                let limit = if self.favorites.limit == 0 {
                    20
                } else {
                    self.favorites.limit.min(500)
                };
                Ok(BrowseQuery::Favorites(FavoriteQuery {
                    query: self.favorites.query_input.trim().to_string(),
                    fav_type,
                    tag: (!tag.is_empty()).then(|| tag.to_string()),
                    after_time: days_after_time(self.favorites.days, now_unix),
                    before_time: None,
                    limit,
                    offset: self.favorites.offset,
                }))
            }
            BrowseTab::GroupMembers => {
                let group = self.group_members.group_input.trim();
                if group.is_empty() {
                    return Err("请先填写群 wxid 或群名".into());
                }
                let limit = if self.group_members.limit == 0 {
                    100
                } else {
                    self.group_members.limit.min(1000)
                };
                Ok(BrowseQuery::GroupMembers(GroupQuery {
                    group: group.to_string(),
                    limit,
                    offset: self.group_members.offset,
                }))
            }
        }
    }

    pub fn mark_loading(&mut self, q: &BrowseQuery) {
        let offset = q.offset();
        match q.tab() {
            BrowseTab::Contacts => {
                self.contacts.loading = true;
                self.contacts.error = None;
                self.contacts.offset = offset;
                self.contacts.last_query = Some(q.clone());
            }
            BrowseTab::Moments => {
                self.moments.loading = true;
                self.moments.error = None;
                self.moments.offset = offset;
                self.moments.last_query = Some(q.clone());
            }
            BrowseTab::Favorites => {
                self.favorites.loading = true;
                self.favorites.error = None;
                self.favorites.offset = offset;
                self.favorites.last_query = Some(q.clone());
            }
            BrowseTab::GroupMembers => {
                self.group_members.loading = true;
                self.group_members.error = None;
                self.group_members.offset = offset;
                self.group_members.last_query = Some(q.clone());
            }
        }
        self.notice.clear();
    }

    pub fn mark_local_error(&mut self, tab: BrowseTab, msg: String) {
        match tab {
            BrowseTab::Contacts => {
                self.contacts.loading = false;
                self.contacts.error = Some(msg);
            }
            BrowseTab::Moments => {
                self.moments.loading = false;
                self.moments.error = Some(msg);
            }
            BrowseTab::Favorites => {
                self.favorites.loading = false;
                self.favorites.error = Some(msg);
            }
            BrowseTab::GroupMembers => {
                self.group_members.loading = false;
                self.group_members.error = Some(msg);
            }
        }
    }

    pub fn clear_loading_for_tab(&mut self, tab: BrowseTab) {
        match tab {
            BrowseTab::Contacts => self.contacts.loading = false,
            BrowseTab::Moments => self.moments.loading = false,
            BrowseTab::Favorites => self.favorites.loading = false,
            BrowseTab::GroupMembers => self.group_members.loading = false,
        }
    }

    pub fn clear_loading_all(&mut self) {
        for tab in [
            BrowseTab::Contacts,
            BrowseTab::Moments,
            BrowseTab::Favorites,
            BrowseTab::GroupMembers,
        ] {
            self.clear_loading_for_tab(tab);
        }
    }

    pub fn apply_result(&mut self, q: &BrowseQuery, res: Result<BrowseData, String>) -> bool {
        let tab = q.tab();
        let last_query = match tab {
            BrowseTab::Contacts => &self.contacts.last_query,
            BrowseTab::Moments => &self.moments.last_query,
            BrowseTab::Favorites => &self.favorites.last_query,
            BrowseTab::GroupMembers => &self.group_members.last_query,
        };
        // 只认当前最新一次请求的响应：乱序到达的旧响应绝不清新请求的 loading 或覆盖新结果。
        if last_query.as_ref() != Some(q) {
            return false;
        }

        self.clear_loading_for_tab(tab);
        match (tab, res) {
            (BrowseTab::Contacts, Ok(BrowseData::Contacts(page))) => {
                self.contacts.page = Some(page);
                self.contacts.error = None;
            }
            (BrowseTab::Moments, Ok(BrowseData::Moments(page))) => {
                self.moments.page = Some(page);
                self.moments.error = None;
            }
            (BrowseTab::Favorites, Ok(BrowseData::Favorites(page))) => {
                self.favorites.page = Some(page);
                self.favorites.error = None;
            }
            (BrowseTab::GroupMembers, Ok(BrowseData::GroupMembers(page))) => {
                self.group_members.page = Some(page);
                self.group_members.error = None;
            }
            (_, Ok(_)) => {
                self.set_tab_error(tab, "返回数据类别与请求不一致".into());
            }
            (_, Err(msg)) => {
                // 保留上一次成功加载的 page，刷新失败时用户仍能对照旧结果与错误原因。
                self.set_tab_error(tab, msg);
            }
        }
        true
    }

    fn set_tab_error(&mut self, tab: BrowseTab, msg: String) {
        match tab {
            BrowseTab::Contacts => self.contacts.error = Some(msg),
            BrowseTab::Moments => self.moments.error = Some(msg),
            BrowseTab::Favorites => self.favorites.error = Some(msg),
            BrowseTab::GroupMembers => self.group_members.error = Some(msg),
        }
    }

    pub fn tab_needs_auto_query(&self, tab: BrowseTab) -> bool {
        match tab {
            BrowseTab::Contacts => self.contacts.page.is_none() && !self.contacts.loading,
            BrowseTab::Moments => self.moments.page.is_none() && !self.moments.loading,
            BrowseTab::Favorites => self.favorites.page.is_none() && !self.favorites.loading,
            BrowseTab::GroupMembers => {
                self.group_members.page.is_none()
                    && !self.group_members.loading
                    && !self.group_members.group_input.trim().is_empty()
            }
        }
    }

    pub fn any_loading(&self) -> bool {
        self.contacts.loading
            || self.moments.loading
            || self.favorites.loading
            || self.group_members.loading
    }

    // `state/mod.rs` 只重导出类型、不导出本模块常量；pub(crate) 包装供视图复用同一份选项与文案。
    pub(crate) fn contact_kind_options() -> &'static [(&'static str, &'static str); 8] {
        &CONTACT_KIND_OPTIONS
    }

    pub(crate) fn favorite_type_options() -> &'static [(&'static str, &'static str); 14] {
        &FAVORITE_TYPE_OPTIONS
    }

    pub(crate) fn days_options() -> &'static [(i64, &'static str); 5] {
        &DAYS_OPTIONS
    }

    pub(crate) fn category_label_of(category: &str) -> &'static str {
        category_label(category)
    }

    pub(crate) fn contact_kind_label(kind: &str) -> &'static str {
        let normalized = kind.trim().to_ascii_lowercase();
        CONTACT_KIND_OPTIONS
            .iter()
            .find(|(k, _)| *k == normalized)
            .map(|(_, label)| *label)
            .unwrap_or("好友")
    }

    pub(crate) fn favorite_type_label(type_filter: &str) -> &'static str {
        let normalized = type_filter.trim().to_ascii_lowercase();
        FAVORITE_TYPE_OPTIONS
            .iter()
            .find(|(k, _)| *k == normalized)
            .map(|(_, label)| *label)
            .unwrap_or("全部类型")
    }

    pub(crate) fn days_label(days: i64) -> &'static str {
        DAYS_OPTIONS
            .iter()
            .find(|(d, _)| *d == days)
            .map(|(_, label)| *label)
            .unwrap_or("自定义时间")
    }
}

fn days_after_time(days: i64, now_unix: i64) -> Option<i64> {
    if days > 0 {
        Some(now_unix.saturating_sub(days.saturating_mul(86_400)))
    } else {
        None
    }
}

impl Default for BrowseState {
    fn default() -> Self {
        Self {
            source: BrowseSource::Vault,
            tab: BrowseTab::Contacts,
            vault_path: String::new(),
            contacts: ContactsTabState::default(),
            moments: MomentsTabState::default(),
            favorites: FavoritesTabState::default(),
            group_members: GroupMembersTabState::default(),
            auto_load_done: false,
            notice: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use wxlink_vault::{ContactView, FavoriteView, GroupMemberView, MomentView};

    fn contacts_q(kind: &str, query: &str, limit: usize, offset: usize) -> BrowseQuery {
        BrowseQuery::Contacts(ContactQuery {
            kind: kind.into(),
            query: query.into(),
            limit,
            offset,
        })
    }

    fn sample_contacts_page(total: usize) -> ContactsPage {
        ContactsPage {
            contacts: vec![ContactView {
                id: 1,
                username: "wxid_alice".into(),
                display_name: "阿丽丝".into(),
                local_type: 1,
                flag: 1,
                category: "friend".into(),
                is_friend: true,
                ..Default::default()
            }],
            total,
            limit: 50,
            offset: 0,
            has_more: false,
            kind: "friend".into(),
        }
    }

    fn with_engine_envelope(mut value: Value, returned: usize) -> Value {
        value["ok"] = json!(true);
        value["source"] = json!("readonly_snapshot");
        value["read_only"] = json!(true);
        value["returned"] = json!(returned);
        value
    }

    #[test]
    fn contacts_kind_normalization_and_limits() {
        let mut st = BrowseState::default();
        st.contacts.kind = "  GROUP ".into();
        st.contacts.query_input = "  产品群  ".into();
        st.contacts.limit = 0;
        st.contacts.offset = 12;
        let q = st
            .build_tab_query(BrowseTab::Contacts, 1_700_000_000)
            .expect("group kind 合法");
        let BrowseQuery::Contacts(cq) = &q else {
            panic!("应为 Contacts 查询");
        };
        assert_eq!(cq.kind, "group");
        assert_eq!(cq.query, "产品群");
        assert_eq!(cq.limit, 50);
        assert_eq!(cq.offset, 12);

        st.contacts.kind = "   ".into();
        st.contacts.limit = 9999;
        let BrowseQuery::Contacts(cq) = st
            .build_tab_query(BrowseTab::Contacts, 0)
            .expect("空 kind 回退 friend")
        else {
            panic!("应为 Contacts 查询");
        };
        assert_eq!(cq.kind, "friend");
        assert_eq!(cq.limit, 500);

        st.contacts.kind = "unknown_kind".into();
        let err = st
            .build_tab_query(BrowseTab::Contacts, 0)
            .expect_err("非法 kind 必须报错");
        assert!(err.contains("unknown_kind"), "{err}");
        assert!(err.contains("friend") && err.contains("openim"), "{err}");
    }

    #[test]
    fn moments_days_and_user_normalization() {
        let now = 1_700_000_000i64;
        let mut st = BrowseState::default();
        st.moments.days = 7;
        st.moments.query_input = " 咖啡 ".into();
        st.moments.user_input = "  张三  ".into();
        st.moments.limit = 0;
        st.moments.offset = 40;
        let BrowseQuery::Moments(mq) = st
            .build_tab_query(BrowseTab::Moments, now)
            .expect("moments 查询")
        else {
            panic!("应为 Moments 查询");
        };
        assert_eq!(mq.after_time, Some(now - 604_800));
        assert_eq!(mq.before_time, None);
        assert_eq!(mq.query, "咖啡");
        assert_eq!(mq.user.as_deref(), Some("张三"));
        assert_eq!(mq.limit, 20);
        assert_eq!(mq.offset, 40);

        for days in [0, -7] {
            st.moments.days = days;
            st.moments.user_input = "   ".into();
            st.moments.limit = 500;
            let BrowseQuery::Moments(mq) = st
                .build_tab_query(BrowseTab::Moments, now)
                .expect("moments 查询")
            else {
                panic!("应为 Moments 查询");
            };
            assert_eq!(mq.after_time, None);
            assert_eq!(mq.user, None);
            assert_eq!(mq.limit, 200);
        }

        st.moments.days = i64::MAX;
        assert!(st
            .build_tab_query(BrowseTab::Moments, now)
            .expect("极大 days 不溢出")
            .params()
            .contains_key("after_time"));
    }

    #[test]
    fn favorites_type_tag_days_and_error() {
        let now = 1_700_000_000i64;
        let mut st = BrowseState::default();
        st.favorites.type_filter = " link ".into();
        st.favorites.tag_input = " 工作 ".into();
        st.favorites.query_input = " 报销 ".into();
        st.favorites.days = 30;
        st.favorites.limit = 0;
        let BrowseQuery::Favorites(fq) = st
            .build_tab_query(BrowseTab::Favorites, now)
            .expect("link 类型可识别")
        else {
            panic!("应为 Favorites 查询");
        };
        assert_eq!(fq.fav_type, Some(5));
        assert_eq!(fq.tag.as_deref(), Some("工作"));
        assert_eq!(fq.query, "报销");
        assert_eq!(fq.after_time, Some(now - 30 * 86_400));
        assert_eq!(fq.limit, 20);

        st.favorites.type_filter = "8".into();
        st.favorites.tag_input = "  ".into();
        st.favorites.limit = 900;
        let BrowseQuery::Favorites(fq) = st
            .build_tab_query(BrowseTab::Favorites, now)
            .expect("数字类型可识别")
        else {
            panic!("应为 Favorites 查询");
        };
        assert_eq!(fq.fav_type, Some(8));
        assert_eq!(fq.tag, None);
        assert_eq!(fq.limit, 500);

        st.favorites.type_filter = "不存在的类型".into();
        let err = st
            .build_tab_query(BrowseTab::Favorites, now)
            .expect_err("未知类型必须报错");
        assert!(err.contains("未知收藏类型"), "{err}");

        st.favorites.type_filter = "   ".into();
        let BrowseQuery::Favorites(fq) = st
            .build_tab_query(BrowseTab::Favorites, now)
            .expect("空类型为全部")
        else {
            panic!("应为 Favorites 查询");
        };
        assert_eq!(fq.fav_type, None);
        assert!(!BrowseQuery::Favorites(fq.clone())
            .params()
            .contains_key("type"));
    }

    #[test]
    fn group_members_requires_group_input() {
        let mut st = BrowseState::default();
        st.group_members.group_input = "   ".into();
        let err = st
            .build_tab_query(BrowseTab::GroupMembers, 0)
            .expect_err("空群输入必须报错");
        assert!(err.contains("请先填写群"), "{err}");

        st.group_members.group_input = " room1@chatroom ".into();
        st.group_members.limit = 0;
        let BrowseQuery::GroupMembers(gq) = st
            .build_tab_query(BrowseTab::GroupMembers, 0)
            .expect("群查询")
        else {
            panic!("应为 GroupMembers 查询");
        };
        assert_eq!(gq.group, "room1@chatroom");
        assert_eq!(gq.limit, 100);

        st.group_members.limit = 5000;
        let BrowseQuery::GroupMembers(gq) = st
            .build_tab_query(BrowseTab::GroupMembers, 0)
            .expect("群查询")
        else {
            panic!("应为 GroupMembers 查询");
        };
        assert_eq!(gq.limit, 1000);
    }

    #[test]
    fn params_keys_and_equality_contract() {
        let cases = [
            (
                contacts_q("friend", "张", 50, 5),
                vec!["kind", "query", "limit", "offset"],
                Op::Contacts,
            ),
            (
                BrowseQuery::Moments(MomentQuery {
                    query: "q".into(),
                    user: None,
                    after_time: None,
                    before_time: None,
                    limit: 20,
                    offset: 0,
                }),
                vec!["query", "limit", "offset"],
                Op::Moments,
            ),
            (
                BrowseQuery::Favorites(FavoriteQuery {
                    query: "q".into(),
                    fav_type: Some(3),
                    tag: Some("tag1".into()),
                    after_time: Some(10),
                    before_time: Some(20),
                    limit: 20,
                    offset: 40,
                }),
                vec![
                    "query",
                    "type",
                    "tag",
                    "after_time",
                    "before_time",
                    "limit",
                    "offset",
                ],
                Op::Favorites,
            ),
            (
                BrowseQuery::GroupMembers(GroupQuery {
                    group: "r@chatroom".into(),
                    limit: 100,
                    offset: 0,
                }),
                vec!["group", "limit", "offset"],
                Op::GroupMembers,
            ),
        ];
        for (q, expected_keys, op) in cases {
            assert_eq!(q.wire_op(), op);
            let p = q.params();
            let mut actual: Vec<&str> = p.keys().map(String::as_str).collect();
            actual.sort_unstable();
            let mut expected = expected_keys.clone();
            expected.sort_unstable();
            assert_eq!(actual, expected, "keys mismatch for {q:?}");
            for reserved in ["id", "v", "op", "days"] {
                assert!(!p.contains_key(reserved), "{reserved} 不应出现");
            }
        }

        // user 非空 Some 才插入，tag 空 Some 不插入
        let m_none = BrowseQuery::Moments(MomentQuery {
            query: "q".into(),
            user: Some(String::new()),
            after_time: Some(100),
            before_time: Some(200),
            limit: 20,
            offset: 0,
        });
        let mp = m_none.params();
        assert!(!mp.contains_key("user"));
        assert_eq!(mp["after_time"].as_i64(), Some(100));
        assert_eq!(mp["before_time"].as_i64(), Some(200));

        let f_num = BrowseQuery::Favorites(FavoriteQuery {
            query: String::new(),
            fav_type: Some(14),
            tag: Some(String::new()),
            after_time: None,
            before_time: None,
            limit: 20,
            offset: 0,
        });
        let fp = f_num.params();
        assert_eq!(fp["type"].as_i64(), Some(14));
        assert!(!fp.contains_key("tag"));

        assert_eq!(
            contacts_q("friend", "a", 50, 0),
            contacts_q("friend", "a", 50, 0)
        );
        assert_ne!(
            contacts_q("friend", "a", 50, 0),
            contacts_q("friend", "b", 50, 0)
        );
        assert_ne!(
            contacts_q("friend", "a", 50, 0),
            contacts_q("friend", "a", 50, 50)
        );
        assert_ne!(
            contacts_q("friend", "a", 50, 0),
            contacts_q("all", "a", 50, 0)
        );
    }

    fn fill_all_tabs(state: &mut BrowseState) {
        state.contacts.page = Some(sample_contacts_page(3));
        state.moments.page = Some(MomentsPage {
            posts: vec![MomentView {
                tid: 1,
                text: "hello".into(),
                ..Default::default()
            }],
            total: 1,
            limit: 20,
            offset: 0,
            has_more: false,
            skipped_malformed: 0,
        });
        state.favorites.page = Some(FavoritesPage {
            favorites: vec![FavoriteView {
                local_id: 1,
                type_name: "text".into(),
                ..Default::default()
            }],
            total: 1,
            limit: 20,
            offset: 0,
            has_more: false,
            contacts_available: true,
        });
        state.group_members.page = Some(GroupMembersView {
            group: "r@chatroom".into(),
            owner: "wxid_alice".into(),
            members: vec![GroupMemberView {
                member_id: 1,
                username: "wxid_alice".into(),
                display_name: "阿丽丝".into(),
                is_owner: true,
                ..Default::default()
            }],
            total: 1,
            unresolved_count: 0,
            limit: 100,
            offset: 0,
            has_more: false,
        });
        state.contacts.offset = 10;
        state.moments.offset = 20;
        state.favorites.offset = 30;
        state.group_members.offset = 40;
        state.contacts.loading = true;
        state.moments.loading = true;
        state.favorites.loading = true;
        state.group_members.loading = true;
        state.contacts.error = Some("旧错".into());
        state.moments.error = Some("旧错".into());
        state.favorites.error = Some("旧错".into());
        state.group_members.error = Some("旧错".into());
        state.contacts.last_query = Some(contacts_q("friend", "x", 50, 10));
        state.notice = "旧提示".into();
    }

    fn assert_all_tabs_cleared(state: &BrowseState) {
        assert!(state.contacts.page.is_none());
        assert!(state.moments.page.is_none());
        assert!(state.favorites.page.is_none());
        assert!(state.group_members.page.is_none());
        assert!(state.contacts.last_query.is_none());
        assert!(state.moments.last_query.is_none());
        assert!(state.favorites.last_query.is_none());
        assert!(state.group_members.last_query.is_none());
        assert!(!state.any_loading());
        assert!(state.contacts.error.is_none());
        assert!(state.moments.error.is_none());
        assert!(state.favorites.error.is_none());
        assert!(state.group_members.error.is_none());
        assert_eq!(state.contacts.offset, 0);
        assert_eq!(state.moments.offset, 0);
        assert_eq!(state.favorites.offset, 0);
        assert_eq!(state.group_members.offset, 0);
        assert!(state.notice.is_empty());
    }

    #[test]
    fn set_source_only_clears_when_changed_and_offline_forces_vault() {
        let mut st = BrowseState::new(String::new(), false);
        assert_eq!(st.source, BrowseSource::Live);
        fill_all_tabs(&mut st);

        st.set_source(BrowseSource::Live, false);
        assert!(st.contacts.page.is_some(), "相同数据源不应清空结果");
        assert_eq!(st.contacts.offset, 10);

        st.set_source(BrowseSource::Vault, false);
        assert_eq!(st.source, BrowseSource::Vault);
        assert_all_tabs_cleared(&st);

        st.source = BrowseSource::Live;
        fill_all_tabs(&mut st);
        st.set_source(BrowseSource::Live, true);
        assert_eq!(st.source, BrowseSource::Vault, "offline 时强制 Vault");
        assert_all_tabs_cleared(&st);

        st.set_source(BrowseSource::Live, true);
        assert_eq!(st.source, BrowseSource::Vault, "offline 拒绝切到 Live");

        st.set_offline(true);
        assert_eq!(st.source, BrowseSource::Vault);
        st.set_offline(false);
        assert_eq!(
            st.source,
            BrowseSource::Vault,
            "set_offline(false) 不强改 source"
        );

        st.switch_tab(BrowseTab::Moments);
        assert_eq!(st.tab, BrowseTab::Moments);
        st.notice = "提示".into();
        st.switch_tab(BrowseTab::Contacts);
        assert_eq!(st.tab, BrowseTab::Contacts);
        assert!(st.notice.is_empty());

        st.jump_to_group_members("  g@chatroom ");
        assert_eq!(st.tab, BrowseTab::GroupMembers);
        assert_eq!(st.group_members.group_input, "g@chatroom");
        assert_eq!(st.group_members.offset, 0);
    }

    #[test]
    fn apply_result_handles_stale_error_mismatch_and_success() {
        let mut st = BrowseState {
            notice: "注意".into(),
            ..Default::default()
        };
        st.contacts.offset = 99;
        st.contacts.error = Some("旧错误".into());
        let q1 = contacts_q("friend", "旧", 50, 0);
        st.mark_loading(&q1);
        assert!(st.contacts.loading);
        assert!(st.contacts.error.is_none());
        assert_eq!(st.contacts.offset, 0);
        assert!(st.notice.is_empty());
        assert_eq!(st.contacts.last_query.as_ref(), Some(&q1));

        let q2 = contacts_q("friend", "新", 50, 50);
        st.mark_loading(&q2);
        assert_eq!(st.contacts.offset, 50);
        assert!(!st.apply_result(&q1, Ok(BrowseData::Contacts(sample_contacts_page(77)))));
        assert!(st.contacts.loading, "过期响应不得清掉新请求的 loading");
        assert!(st.contacts.page.is_none());

        assert!(st.apply_result(&q2, Err("engine 超时".into())));
        assert!(!st.contacts.loading);
        assert_eq!(st.contacts.error.as_deref(), Some("engine 超时"));
        assert!(st.contacts.page.is_none());

        assert!(st.apply_result(&q2, Ok(BrowseData::Contacts(sample_contacts_page(5)))));
        assert_eq!(st.contacts.page.as_ref().map(|p| p.total), Some(5));
        assert!(st.contacts.error.is_none());

        // 刷新失败保留旧 page 并显示错误
        st.mark_loading(&q2);
        assert!(st.apply_result(&q2, Err("刷新失败".into())));
        assert!(!st.contacts.loading);
        assert_eq!(st.contacts.error.as_deref(), Some("刷新失败"));
        assert_eq!(st.contacts.page.as_ref().map(|p| p.total), Some(5));

        // 类别不匹配保留旧 page 并报错
        st.mark_loading(&q2);
        assert!(st.apply_result(
            &q2,
            Ok(BrowseData::Moments(MomentsPage {
                total: 1,
                ..Default::default()
            })),
        ));
        assert!(!st.contacts.loading);
        assert_eq!(
            st.contacts.error.as_deref(),
            Some("返回数据类别与请求不一致")
        );
        assert_eq!(st.contacts.page.as_ref().map(|p| p.total), Some(5));

        // 正常恢复清 error
        assert!(st.apply_result(&q2, Ok(BrowseData::Contacts(sample_contacts_page(8)))));
        assert_eq!(st.contacts.page.as_ref().map(|p| p.total), Some(8));
        assert!(st.contacts.error.is_none());

        st.moments.loading = true;
        st.favorites.loading = true;
        assert!(st.any_loading());
        st.clear_loading_for_tab(BrowseTab::Moments);
        assert!(!st.moments.loading && st.favorites.loading);
        st.clear_loading_all();
        assert!(!st.any_loading());
        st.mark_local_error(BrowseTab::Favorites, "本地错误".into());
        assert_eq!(st.favorites.error.as_deref(), Some("本地错误"));
    }

    #[test]
    fn tab_needs_auto_query_rules() {
        let mut st = BrowseState::default();
        assert!(st.tab_needs_auto_query(BrowseTab::Contacts));
        assert!(st.tab_needs_auto_query(BrowseTab::Moments));
        assert!(st.tab_needs_auto_query(BrowseTab::Favorites));
        assert!(!st.tab_needs_auto_query(BrowseTab::GroupMembers));

        st.group_members.group_input = "  ".into();
        assert!(!st.tab_needs_auto_query(BrowseTab::GroupMembers));
        st.group_members.group_input = "r@chatroom".into();
        assert!(st.tab_needs_auto_query(BrowseTab::GroupMembers));
        st.group_members.loading = true;
        assert!(!st.tab_needs_auto_query(BrowseTab::GroupMembers));
        st.group_members.loading = false;
        st.group_members.page = Some(GroupMembersView::default());
        assert!(!st.tab_needs_auto_query(BrowseTab::GroupMembers));

        st.contacts.loading = true;
        assert!(!st.tab_needs_auto_query(BrowseTab::Contacts));
        st.contacts.loading = false;
        st.contacts.page = Some(ContactsPage::default());
        assert!(!st.tab_needs_auto_query(BrowseTab::Contacts));
    }

    #[test]
    fn from_engine_json_parses_four_variants_with_extra_keys() {
        let cp = sample_contacts_page(1);
        let cq = contacts_q("friend", "", 50, 0);
        let v = with_engine_envelope(serde_json::to_value(&cp).unwrap(), 1);
        assert_eq!(
            BrowseData::from_engine_json(&cq, v).unwrap(),
            BrowseData::Contacts(cp)
        );

        let mp = MomentsPage {
            posts: vec![MomentView {
                tid: 42,
                nickname: "Alice".into(),
                text: "早安".into(),
                ..Default::default()
            }],
            total: 1,
            limit: 20,
            offset: 0,
            has_more: false,
            skipped_malformed: 0,
        };
        let mq = BrowseQuery::Moments(MomentQuery {
            limit: 20,
            ..Default::default()
        });
        let v = with_engine_envelope(serde_json::to_value(&mp).unwrap(), 1);
        assert_eq!(
            BrowseData::from_engine_json(&mq, v).unwrap(),
            BrowseData::Moments(mp)
        );

        let fp = FavoritesPage {
            favorites: vec![FavoriteView {
                local_id: 9,
                type_name: "link".into(),
                title: "链接".into(),
                ..Default::default()
            }],
            total: 1,
            limit: 20,
            offset: 0,
            has_more: false,
            contacts_available: true,
        };
        let fq = BrowseQuery::Favorites(FavoriteQuery {
            limit: 20,
            ..Default::default()
        });
        let v = with_engine_envelope(serde_json::to_value(&fp).unwrap(), 1);
        assert_eq!(
            BrowseData::from_engine_json(&fq, v).unwrap(),
            BrowseData::Favorites(fp)
        );

        let gp = GroupMembersView {
            group: "r@chatroom".into(),
            owner: String::new(),
            members: vec![GroupMemberView {
                member_id: 1,
                username: "wxid_a".into(),
                display_name: "A".into(),
                ..Default::default()
            }],
            total: 1,
            unresolved_count: 0,
            limit: 100,
            offset: 0,
            has_more: false,
        };
        let gq = BrowseQuery::GroupMembers(GroupQuery {
            group: "r@chatroom".into(),
            limit: 100,
            offset: 0,
        });
        let v = with_engine_envelope(serde_json::to_value(&gp).unwrap(), 1);
        assert_eq!(
            BrowseData::from_engine_json(&gq, v).unwrap(),
            BrowseData::GroupMembers(gp)
        );

        for q in [&cq, &mq, &fq, &gq] {
            let err = BrowseData::from_engine_json(q, json!({"total": "bad_type"}))
                .expect_err("缺必需字段必须解析失败");
            assert!(err.contains("返回数据解析失败"), "{err}");
        }
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "wxlink-browse-state-{tag}-{}-{seq}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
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

    #[test]
    fn run_vault_queries_synthetic_sqlite_databases() {
        let tmp = TempDir::new("vault");
        std::fs::create_dir_all(tmp.path().join("contact")).unwrap();
        std::fs::create_dir_all(tmp.path().join("sns")).unwrap();
        std::fs::create_dir_all(tmp.path().join("favorite")).unwrap();

        {
            let conn =
                rusqlite::Connection::open(tmp.path().join("contact").join("contact.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, nick_name TEXT, remark TEXT);
                 CREATE TABLE chat_room(id INTEGER PRIMARY KEY, username TEXT, owner TEXT, ext_buffer BLOB);
                 CREATE TABLE chatroom_member(room_id INTEGER, member_id INTEGER);
                 INSERT INTO contact VALUES
                   (1,'wxid_friend_a',1,'alice_a',1,0,0,'AliceNick','AliceRemark'),
                   (2,'wxid_cache_b',3,'',4,0,0,'CacheNick',''),
                   (3,'room_demo@chatroom',2,'',2,0,0,'演示讨论群','');
                 INSERT INTO chat_room VALUES (100,'room_demo@chatroom','wxid_friend_a',NULL);
                 INSERT INTO chatroom_member VALUES (100,1),(100,2),(100,999);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(tmp.path().join("sns").join("sns.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT);
                 INSERT INTO SnsTimeLine VALUES
                   (10, 'wxid_friend_a', '<SnsDataItem><TimelineObject><id>10</id><username>wxid_friend_a</username><createTime>1700000100</createTime><contentDesc>周末爬山记录</contentDesc></TimelineObject><LocalExtraInfo><nickname>Alice</nickname></LocalExtraInfo></SnsDataItem>'),
                   (9, 'wxid_other', '<SnsDataItem><TimelineObject><id>9</id><username>wxid_other</username><createTime>1700000000</createTime><contentDesc>今天喝咖啡</contentDesc></TimelineObject></SnsDataItem>');",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(tmp.path().join("favorite").join("favorite.db"))
                .unwrap();
            conn.execute_batch(
                "CREATE TABLE fav_db_item(local_id INTEGER PRIMARY KEY, server_id INTEGER, type INTEGER, update_time INTEGER, content TEXT, source_id TEXT, fromusr TEXT, realchatname TEXT, star INTEGER);
                 INSERT INTO fav_db_item(local_id, server_id, type, update_time, content, fromusr, star) VALUES
                   (1, 1001, 5, 1700000200, '<favitem type=\"5\"><title>设计文档</title><desc>只读架构</desc><link>https://example.com/doc</link></favitem>', 'wxid_friend_a', 1),
                   (2, 1002, 1, 1700000100, '<favitem type=\"1\"><desc>纯文本备忘</desc></favitem>', 'wxid_other', 0);",
            )
            .unwrap();
        }

        let vault = Vault::open(tmp.path()).unwrap();

        let res = BrowseQuery::Contacts(ContactQuery {
            kind: "friend".into(),
            query: String::new(),
            limit: 50,
            offset: 0,
        })
        .run_vault(&vault)
        .unwrap();
        let BrowseData::Contacts(cp) = res else {
            panic!("应为 Contacts 结果");
        };
        assert_eq!(cp.total, 1);
        assert_eq!(cp.contacts[0].username, "wxid_friend_a");

        let res = BrowseQuery::Contacts(ContactQuery {
            kind: "cached".into(),
            query: String::new(),
            limit: 50,
            offset: 0,
        })
        .run_vault(&vault)
        .unwrap();
        let BrowseData::Contacts(cp) = res else {
            panic!("应为 Contacts 结果");
        };
        assert_eq!(cp.total, 1);
        assert_eq!(cp.contacts[0].username, "wxid_cache_b");

        let res = BrowseQuery::GroupMembers(GroupQuery {
            group: "演示讨论群".into(),
            limit: 100,
            offset: 0,
        })
        .run_vault(&vault)
        .unwrap();
        let BrowseData::GroupMembers(gp) = res else {
            panic!("应为 GroupMembers 结果");
        };
        assert_eq!(gp.group, "room_demo@chatroom");
        assert_eq!(gp.total, 3);
        assert_eq!(gp.unresolved_count, 1);
        assert!(gp
            .members
            .iter()
            .any(|m| m.username == "wxid_friend_a" && m.is_owner));

        let res = BrowseQuery::Moments(MomentQuery {
            query: "爬山".into(),
            limit: 20,
            ..Default::default()
        })
        .run_vault(&vault)
        .unwrap();
        let BrowseData::Moments(mp) = res else {
            panic!("应为 Moments 结果");
        };
        assert_eq!(mp.total, 1);
        assert_eq!(mp.posts[0].nickname, "Alice");
        assert_eq!(mp.posts[0].text, "周末爬山记录");

        let res = BrowseQuery::Favorites(FavoriteQuery {
            fav_type: Some(5),
            limit: 20,
            ..Default::default()
        })
        .run_vault(&vault)
        .unwrap();
        let BrowseData::Favorites(fp) = res else {
            panic!("应为 Favorites 结果");
        };
        assert_eq!(fp.total, 1);
        assert!(fp.contacts_available);
        assert_eq!(fp.favorites[0].title, "设计文档");
        assert_eq!(fp.favorites[0].from_name, "AliceRemark");
        assert!(fp.favorites[0].starred);

        // run_vault 的数据错误原样以 VaultError 返回
        let err = BrowseQuery::GroupMembers(GroupQuery {
            group: "不存在的群".into(),
            limit: 100,
            offset: 0,
        })
        .run_vault(&vault)
        .expect_err("不存在的群应返回 Err");
        assert!(err.to_string().contains("不存在的群"), "{err}");
    }
}
