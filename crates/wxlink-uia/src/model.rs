//! 对外的稳定数据模型。UI 元素对象不离开 crate，调用方只拿到可序列化快照。

use serde::{Deserialize, Serialize};

/// UIA 的屏幕物理像素矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn center(&self) -> (i32, i32) {
        (self.left + self.width() / 2, self.top + self.height() / 2)
    }

    pub fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }
}

/// 可见会话项。字段来自 `mmui::ChatSessionCell` 的一行无障碍名称。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConversation {
    pub title: String,
    pub preview: String,
    pub time: Option<String>,
    pub muted: bool,
    pub selected: bool,
    pub automation_id: String,
    pub bounds: ScreenRect,
}

/// 可见消息项类型。只覆盖目前观察到能稳定识别的三类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Image,
    Time,
    Other,
}

/// 一条当前在消息列表回收视图里的可见项。
///
/// 文本气泡取 `Name`；图片只暴露占位名，UIA 不提供媒体路径或内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiMessage {
    pub kind: MessageKind,
    pub text: String,
    pub class_name: String,
    pub bounds: ScreenRect,
}

impl UiMessage {
    /// 跨滚动帧识别同一项。位置会随滚动变化，不参与比较；同一文本出现多次时
    /// 由 [`merge_older_frame`] 的重叠对齐保留重复次数。
    pub(crate) fn identity(&self) -> (MessageKind, &str, &str) {
        (self.kind, self.class_name.as_str(), self.text.as_str())
    }
}

/// 当前会话可见消息列表的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSnapshot {
    pub conversation: Option<String>,
    pub messages: Vec<UiMessage>,
    pub list_bounds: Option<ScreenRect>,
}

/// 搜索结果项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSearchResult {
    pub title: String,
    pub automation_id: String,
    pub class_name: String,
    /// `function` 是可直接打开联系人的功能项；`message_hit` 是聊天记录命中。
    pub kind: String,
    pub bounds: ScreenRect,
}

/// 一次状态快照。`foreground` 只是打开 UIA 客户端所在桌面的前台判断，用于说明
/// 当前这次写入是否会抢焦点，不参与业务决策。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiStatus {
    pub hwnd: i64,
    pub pid: u32,
    pub window_title: String,
    pub conversation: Option<String>,
    pub selected: Vec<String>,
    pub has_input: bool,
    pub draft: Option<String>,
    pub send_enabled: Option<bool>,
    pub visible_conversations: usize,
    pub visible_messages: Vec<MessageKind>,
    pub search_popup: bool,
    pub foreground: bool,
    pub foreground_hwnd: i64,
    pub foreground_title: String,
    pub cursor_moved_by_api: bool,
}

/// 草稿写入结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftReceipt {
    pub conversation: String,
    pub text: String,
    pub stage: String,
    pub send_enabled: bool,
    pub draft: String,
}

impl DraftReceipt {
    pub(crate) fn new(
        conversation: String,
        text: String,
        send_enabled: bool,
        draft: String,
    ) -> Self {
        Self {
            conversation,
            text,
            stage: "draft".to_string(),
            send_enabled,
            draft,
        }
    }
}

/// 发送前的策略。默认宁可拒绝，也不覆盖用户正在写的草稿。
#[derive(Debug, Clone, Copy, Default)]
pub struct SendOptions {
    /// 只把文字放入输入框并确认发送按钮已启用，不点击发送。
    pub dry_run: bool,
    /// 显式允许覆盖输入框里已有的、不同的草稿。
    pub overwrite_draft: bool,
}

/// 发送后的界面证据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendVerification {
    pub draft_cleared: bool,
    pub send_disabled: bool,
    pub text_visible: bool,
    pub foreground_before: bool,
    pub foreground_after: bool,
    pub observed_ms: u64,
}

/// 发送回执。只有 `sent && verified` 才是肯定送达；`dry_run` 明确没有点击发送。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub ok: bool,
    pub target: String,
    pub text: String,
    pub sent: bool,
    pub dry_run: bool,
    pub opened_chat: bool,
    pub overwrote_existing_draft: bool,
    pub verification: Option<SendVerification>,
}

/// 向历史上翻的结果。`messages` 按从旧到新排列，包含重叠去重后的完整可见序列。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    pub conversation: Option<String>,
    pub messages: Vec<UiMessage>,
    /// 实际发出、界面发生变化的滚轮步数。
    pub pages_scanned: usize,
    /// 是否在达到页数上限前看到列表不再变化（到达顶部）。
    pub reached_top: bool,
    /// 是否通过反向滚动回到了起始的最新位置。
    pub restored_to_bottom: bool,
    pub visible_start: usize,
}
