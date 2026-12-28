//! 联系人选择器模态状态。

use crate::dto::ContactItem;

/// 联系人选择器的状态。
#[derive(Debug, Clone, Default)]
pub struct ContactPicker {
    pub open: bool,
    pub title: String,
    pub existing: Vec<String>,
    pub keyword: String,
    pub results: Vec<ContactItem>,
    pub searching: bool,
    pub error: Option<String>,
    pub last_input_at: Option<std::time::Instant>,
    pub last_searched_keyword: String,
    /// 最近一次真正成功交给网络线程的搜索词；发不出去时不能更新，否则重连后 `needs_search` 为假。
    pub last_queried_keyword: String,
    pub picked: Option<(String, String)>,
}

impl ContactPicker {
    /// 打开选择器。
    pub fn open_for(&mut self, title: &str, existing: Vec<String>) {
        self.open = true;
        self.title = title.to_string();
        self.existing = existing;
        self.keyword.clear();
        self.results.clear();
        self.searching = false;
        self.error = None;
        self.last_input_at = None;
        self.last_searched_keyword.clear();
        self.last_queried_keyword.clear();
        self.picked = None;
    }

    /// 记一次输入。
    pub fn mark_input(&mut self) {
        self.last_input_at = Some(std::time::Instant::now());
    }

    /// 记一次「请求已成功交给网络线程」的查询基准（结果列表要等匹配响应回来才更新）。
    pub fn mark_queried(&mut self, keyword: &str) {
        self.last_queried_keyword = keyword.trim().to_string();
    }

    /// 当前关键词是否需要再搜一次。
    pub fn needs_search(&self) -> bool {
        let kw = self.keyword.trim();
        !kw.is_empty() && kw != self.last_queried_keyword
    }

    /// 用户选中了一个联系人。
    pub fn pick(&mut self, wxid: String, display: String) {
        self.picked = Some((wxid, display));
        self.open = false;
    }

    /// 取走选中结果。
    pub fn take_picked(&mut self) -> Option<(String, String)> {
        self.picked.take()
    }
}
