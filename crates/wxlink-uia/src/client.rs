//! 外部 UIA 客户端。整个 crate 不加载 DLL、不注入、不读写微信数据库。
//!
//! ## 路线
//!
//! - **读取**：`IUIAutomation::RawViewWalker`。Qt 会把真正的会话项、消息项放在
//!   原始视图里，并夹杂读取属性就报“无效指针”的占位节点，遍历时逐个跳过。
//! - **打开**：搜索框 `ValuePattern` 写前半段，`PostMessage(WM_CHAR)` 补一个字符
//!   触发实时搜索；结果项的 `LegacyIAccessible.DoDefaultAction` 能打开会话。
//! - **写入**：聊天输入框用 `ValuePattern.SetValue`，发送点击用顶层 HWND 的
//!   `PostMessage` 鼠标消息。Qt 自定义按钮的 `InvokePattern` 只报成功不做事，
//!   不能作为发送手段。
//! - **确认**：每一步都回读界面；发送后必须在同一目标会话看到输入框清空、
//!   按钮禁用、同文本可见条数超过点击前基线。只有清空/禁用迹象但确认不足时返回
//!   `SendUncertain`，禁止自动重试，避免重复发消息。

use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, BSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, HANDLE, HWND, RPC_E_CHANGED_MODE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationLegacyIAccessiblePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    UIA_LegacyIAccessiblePatternId, UIA_SelectionItemPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::error::{Result, UiaError};
use crate::input::{self, foreground, is_foreground, window_title};
use crate::model::{
    DraftReceipt, History, MessageKind, MessageSnapshot, ScreenRect, SendOptions, SendReceipt,
    SendVerification, UiConversation, UiMessage, UiSearchResult, UiStatus,
};
use crate::parse::{merge_older_frame, message_kind, parse_conversation};

const SESSION_CLASS: &str = "mmui::ChatSessionCell";
const TITLE_CLASS: &str = "mmui::XTextView";
const SEARCH_EDIT_CLASS: &str = "mmui::XValidatorTextEdit";
const INPUT_CLASS: &str = "mmui::ChatInputField";
const SEND_BUTTON_CLASS: &str = "mmui::XOutlineButton";
const SEARCH_POPUP_CLASS: &str = "mmui::SearchContentPopover";
const MESSAGE_LIST_AID: &str = "chat_message_list";
const MAX_TREE_DEPTH: usize = 32;
const SEND_CONFIRM_TIMEOUT: Duration = Duration::from_millis(3_000);
const POLL_INTERVAL: Duration = Duration::from_millis(35);
// 翻历史全程持有全局写锁，必须有总墙钟上限；恢复单独给小预算，避免预算外再滚几十轮。
const HISTORY_TOTAL_BUDGET: Duration = Duration::from_secs(30);
const HISTORY_RESTORE_BUDGET: Duration = Duration::from_secs(5);
const INTERFACE_LOCK_WAIT_MS: u32 = 15_000;

/// 当前线程的 COM 初始化。MTA 已在别处初始化时不算错误，也不重复反初始化。
struct ComScope {
    owned: bool,
}

impl ComScope {
    fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            return Ok(Self { owned: true });
        }
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self { owned: false });
        }
        Err(UiaError::windows(
            "CoInitializeEx",
            windows::core::Error::from(hr),
        ))
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owned {
            unsafe { CoUninitialize() };
        }
    }
}

/// 所有会改变 UIA 界面状态的 `wxlink` 进程共用的会话内互斥量。
///
/// 两个 CLI/MCP 同时发送时，如果都看到同一个空草稿并各自点一次发送，就可能
/// 重复发消息。这里把“打开会话→写草稿→确认→点击→回滚历史”串行化；它只约束
/// 配合使用本 crate 的进程，管不到用户手动操作或 engine 注入发送。
struct InterfaceLease {
    handle: HANDLE,
}

impl InterfaceLease {
    fn acquire() -> Result<Self> {
        // Local\ 限定当前登录会话；不申请全局权限，也不创建任何文件。
        let handle =
            unsafe { CreateMutexW(None, BOOL(0), w!("Local\\WxLink.Uia.Interface.Writer")) }
                .map_err(|error| UiaError::windows("CreateMutexW(UIA 写入锁)", error))?;
        let waited = unsafe { WaitForSingleObject(handle, INTERFACE_LOCK_WAIT_MS) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            Ok(Self { handle })
        } else {
            // 包括 WAIT_TIMEOUT 和 WAIT_FAILED；不持有锁的句柄要自己关掉。
            let _ = unsafe { CloseHandle(handle) };
            Err(UiaError::Timeout(
                "另一个 wxlink UIA 操作正在使用微信界面，等待写入锁超时".into(),
            ))
        }
    }
}

impl Drop for InterfaceLease {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(self.handle) };
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[derive(Debug)]
struct RawNode {
    element: IUIAutomationElement,
    name: String,
    class_name: String,
    automation_id: String,
    #[allow(dead_code)]
    control_type: i32,
    bounds: Option<ScreenRect>,
    depth: usize,
}

impl RawNode {
    fn read(element: &IUIAutomationElement, depth: usize) -> Option<Self> {
        // 控制类型是节点是否真实可用的探针：Qt 的占位节点在这一步就报错。
        let control_type = unsafe { element.CurrentControlType().ok()? }.0;
        let name = unsafe { element.CurrentName() }
            .map(|value| bstr_to_string_lossy(&value))
            .unwrap_or_default();
        let class_name = unsafe { element.CurrentClassName() }
            .map(|value| bstr_to_string_lossy(&value))
            .unwrap_or_default();
        let automation_id = unsafe { element.CurrentAutomationId() }
            .map(|value| bstr_to_string_lossy(&value))
            .unwrap_or_default();
        let bounds = unsafe { element.CurrentBoundingRectangle() }
            .ok()
            .map(|rect| ScreenRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        Some(Self {
            element: element.clone(),
            name,
            class_name,
            automation_id,
            control_type,
            bounds,
            depth,
        })
    }
}

/// 打开结果。`already_open` 为真时没有产生任何界面动作。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OpenReceipt {
    pub conversation: String,
    pub already_open: bool,
    pub used_search: bool,
    pub matched_class: Option<String>,
    pub matched_automation_id: Option<String>,
}

/// UIA 自动化会话。构造时绑定一个微信主窗口；所有方法都通过该 HWND。
pub struct Uia {
    // 字段顺序就是析构顺序：先释放 COM 接口，最后 CoUninitialize。
    automation: IUIAutomation,
    root: IUIAutomationElement,
    hwnd: HWND,
    _com: ComScope,
}

impl Uia {
    /// 绑定微信主窗口；`hwnd` 为 None 时按类名和标题查找当前桌面的主窗口。
    pub fn attach(hwnd: Option<i64>) -> Result<Self> {
        let com = ComScope::new()?;
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| UiaError::windows("创建 UIAutomation 客户端", error))?;
        let hwnd = match hwnd {
            Some(value) => {
                // 负值/零转成空指针，IsWindow 会给出明确失败。
                HWND(value as isize as *mut core::ffi::c_void)
            }
            None => find_main_window(&automation)?,
        };
        if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err(UiaError::InvalidWindow(match hwnd.0.is_null() {
                true => "0".to_string(),
                false => format!("{}", hwnd.0 as isize),
            }));
        }
        let root =
            unsafe { automation.ElementFromHandle(hwnd) }.map_err(|_| UiaError::WindowNotFound)?;
        Ok(Self {
            automation,
            root,
            hwnd,
            _com: com,
        })
    }

    /// 原始 HWND 的整数值，诊断/日志用。
    pub fn hwnd(&self) -> i64 {
        self.hwnd.0 as isize as i64
    }

    /// 主窗口在当前窗口里的标题，仅诊断用。
    pub fn window_title(&self) -> String {
        window_title(self.hwnd)
    }

    fn read_tree_from(&self, root: &IUIAutomationElement) -> Result<Vec<RawNode>> {
        let walker: IUIAutomationTreeWalker = unsafe { self.automation.RawViewWalker() }
            .map_err(|error| UiaError::windows("获取 RawViewWalker", error))?;
        let mut out = Vec::new();
        visit_raw(&walker, root, 0, &mut out);
        Ok(out)
    }

    fn read_tree(&self) -> Result<Vec<RawNode>> {
        self.read_tree_from(&self.root)
    }

    /// 只读状态汇总。除 COM 初始化外不改任何状态，也不移动指针。
    pub fn status(&self) -> Result<UiStatus> {
        let nodes = self.read_tree()?;
        let title = current_title(&nodes);
        let conversations = self.conversations_from(&nodes);
        let selected = conversations
            .iter()
            .filter(|c| c.selected)
            .map(|c| c.title.clone())
            .collect::<Vec<_>>();
        let input = find_input(&nodes);
        let draft = input.and_then(|node| read_value(node).ok());
        let send_enabled = find_send_button(&nodes)
            .and_then(|node| unsafe { node.element.CurrentIsEnabled().ok() })
            .map(|value| value.as_bool());
        let visible_messages = visible_message_kinds(&nodes);
        let search_popup = nodes
            .iter()
            .any(|node| node.class_name == SEARCH_POPUP_CLASS);
        let pid = unsafe { self.root.CurrentProcessId() }.unwrap_or(0);
        let (fg_hwnd, fg_title) = foreground();
        Ok(UiStatus {
            hwnd: self.hwnd(),
            pid: pid as u32,
            window_title: self.window_title(),
            conversation: title,
            selected,
            has_input: input.is_some(),
            draft,
            send_enabled,
            visible_conversations: conversations.len(),
            visible_messages,
            search_popup,
            foreground: is_foreground(self.hwnd),
            foreground_hwnd: fg_hwnd,
            foreground_title: fg_title,
            cursor_moved_by_api: false,
        })
    }

    fn conversations_from(&self, nodes: &[RawNode]) -> Vec<UiConversation> {
        let mut out = Vec::new();
        for node in nodes.iter().filter(|node| node.class_name == SESSION_CLASS) {
            let Some(bounds) = node.bounds else {
                continue;
            };
            let selected = selection_item_pattern(&node.element)
                .and_then(|pattern| unsafe { pattern.CurrentIsSelected().ok() })
                .map(|value| value.as_bool())
                .unwrap_or(false);
            out.push(parse_conversation(
                &node.name,
                &node.automation_id,
                selected,
                bounds,
            ));
        }
        out.sort_by_key(|item| (item.bounds.top, item.bounds.left, item.bounds.bottom));
        out
    }

    /// 当前原始树里能直接读到的可见会话，按屏幕从上到下排列。
    pub fn conversations(&self) -> Result<Vec<UiConversation>> {
        let nodes = self.read_tree()?;
        Ok(self.conversations_from(&nodes))
    }

    fn messages_from_tree(&self, nodes: &[RawNode]) -> Vec<UiMessage> {
        let mut out = Vec::new();
        for item in message_subtree_slice(nodes) {
            if !item.class_name.starts_with("mmui::Chat") || !item.class_name.ends_with("ItemView")
            {
                continue;
            }
            let Some(bounds) = item.bounds else {
                continue;
            };
            out.push(UiMessage {
                kind: message_kind(&item.class_name),
                text: item.name.clone(),
                class_name: item.class_name.clone(),
                bounds,
            });
        }
        out.sort_by_key(|item| (item.bounds.top, item.bounds.left));
        out
    }

    fn send_confirm_sample(&self, text: &str) -> Result<SendConfirmSample> {
        // 会话标题、草稿、按钮和消息条数必须取自同一帧快照；分两次读树时用户中途切会话会把
        // 甲会话的空草稿和乙会话的同文气泡拼成一次“已送达”。
        let nodes = self.read_tree()?;
        let conversation = current_title(&nodes);
        let draft = find_input(&nodes).and_then(|node| read_value(node).ok());
        let send_enabled = find_send_button(&nodes)
            .and_then(|node| unsafe { node.element.CurrentIsEnabled().ok() })
            .map(|value| value.as_bool());
        let matching_text_count = count_text_matches(
            message_subtree_slice(&nodes).iter().map(|node| {
                (
                    node.class_name.as_str(),
                    node.bounds.is_some(),
                    node.name.as_str(),
                )
            }),
            text,
        );
        Ok(SendConfirmSample {
            conversation,
            draft,
            send_enabled,
            matching_text_count,
        })
    }

    /// 当前会话可见消息。图片只有占位名，回收列表只会暴露视口里的项。
    pub fn messages(&self) -> Result<MessageSnapshot> {
        let nodes = self.read_tree()?;
        let list_bounds = nodes
            .iter()
            .find(|node| node.automation_id == MESSAGE_LIST_AID)
            .and_then(|node| node.bounds);
        Ok(MessageSnapshot {
            conversation: current_title(&nodes),
            messages: self.messages_from_tree(&nodes),
            list_bounds,
        })
    }

    fn value_pattern(node: &RawNode, what: &str) -> Result<IUIAutomationValuePattern> {
        unsafe {
            node.element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        }
        .map_err(|_| UiaError::PatternUnavailable(format!("{what} 的 ValuePattern")))
    }

    fn search_edit(nodes: &[RawNode]) -> Option<&RawNode> {
        nodes
            .iter()
            .find(|node| node.class_name == SEARCH_EDIT_CLASS)
    }

    fn send_search_char(&self, keyword: &str) -> Result<()> {
        if keyword.is_empty() {
            return Err(UiaError::InvalidArgument("搜索词不能为空".into()));
        }
        if keyword.chars().any(|ch| ch.is_control()) {
            return Err(UiaError::InvalidArgument(
                "搜索词不能包含换行或控制字符".into(),
            ));
        }
        let first = keyword
            .chars()
            .next()
            .ok_or_else(|| UiaError::InvalidArgument("搜索词不能为空".into()))?;
        if first.len_utf16() != 1 {
            return Err(UiaError::InvalidArgument(
                "搜索词首字符必须位于 BMP（UIA 路线目前用单个 WM_CHAR 触发查询）".into(),
            ));
        }
        let rest = &keyword[first.len_utf8()..];
        let nodes = self.read_tree()?;
        let edit = Self::search_edit(&nodes).ok_or_else(|| {
            UiaError::ControlNotFound("搜索框（mmui::XValidatorTextEdit）".into())
        })?;
        let value = Self::value_pattern(edit, "搜索框")?;
        unsafe { value.SetValue(&BSTR::from(rest)) }
            .map_err(|error| UiaError::windows("ValuePattern.SetValue(搜索框)", error))?;
        thread::sleep(Duration::from_millis(90));
        // ValuePattern 只改底层文本，不建立搜索会话。补一个真实字符，让 Qt
        // 收到编辑变更并拉出结果浮层。SetValue 后光标在开头，这个字符会被
        // 插到 rest 前面，合起来正好是完整 keyword。
        input::post_text_unit(self.hwnd, first as u16)?;
        let deadline = Instant::now() + Duration::from_millis(1_800);
        loop {
            let nodes = self.read_tree()?;
            if nodes
                .iter()
                .any(|node| node.class_name == SEARCH_POPUP_CLASS)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn search_results_from(&self, nodes: &[RawNode]) -> Vec<UiSearchResult> {
        let mut out = Vec::new();
        for node in nodes {
            let Some(bounds) = node.bounds else {
                continue;
            };
            let (kind, title) = if node.class_name == "mmui::XTableCell"
                && node.automation_id.starts_with("search_item_")
            {
                let title = node.name.trim().to_string();
                (Some("function".to_string()), Some(title))
            } else if node.class_name == "mmui::SearchMessageCellView" {
                (Some("message_hit".to_string()), Some(node.name.clone()))
            } else {
                (None, None)
            };
            if let (Some(kind), Some(title)) = (kind, title) {
                out.push(UiSearchResult {
                    title,
                    automation_id: node.automation_id.clone(),
                    class_name: node.class_name.clone(),
                    kind,
                    bounds,
                });
            }
        }
        out.sort_by_key(|item| (item.bounds.top, item.bounds.left));
        out
    }

    fn clear_search_field(&self) -> Result<()> {
        let nodes = self.read_tree()?;
        if let Some(edit) = Self::search_edit(&nodes) {
            let value = Self::value_pattern(edit, "搜索框")?;
            unsafe { value.SetValue(&BSTR::from("")) }
                .map_err(|error| UiaError::windows("ValuePattern.SetValue(清空搜索框)", error))?;
        }
        let deadline = Instant::now() + Duration::from_millis(700);
        loop {
            let nodes = self.read_tree()?;
            if !nodes
                .iter()
                .any(|node| node.class_name == SEARCH_POPUP_CLASS)
            {
                return Ok(());
            }
            // 实测仅 SetValue("") 会清掉文字但浮层还挂着；投递 Esc 才关闭。
            // 只在浮层还在时发，避免在普通聊天里误按 Esc。
            if Instant::now() >= deadline {
                return Err(UiaError::StateMismatch(
                    "清空搜索框后结果浮层仍未关闭".into(),
                ));
            }
            input::post_escape(self.hwnd)?;
            thread::sleep(Duration::from_millis(90));
        }
    }

    /// 触发一次真实搜索并返回结果，结束后清空搜索框。
    ///
    /// 会改变微信界面并激活它，不移动系统指针。需要保留结果去打开时用
    /// [`Self::open_chat`]，它会自己完成一次搜索。
    pub fn search(&self, keyword: &str) -> Result<Vec<UiSearchResult>> {
        let _lease = InterfaceLease::acquire()?;
        self.search_unlocked(keyword)
    }

    fn search_unlocked(&self, keyword: &str) -> Result<Vec<UiSearchResult>> {
        self.send_search_char(keyword)?;
        let nodes = self.read_tree()?;
        let results = self.search_results_from(&nodes);
        // 独立搜索必须把界面恢复干净；清理失败要让调用方知道，不能假装无副作用。
        self.clear_search_field()?;
        Ok(results)
    }

    /// 打开会话。当前已经是目标时零动作；否则搜索精准标题并触发功能项的默认动作。
    pub fn open_chat(&self, title: &str) -> Result<OpenReceipt> {
        if title.is_empty() || title.chars().any(|ch| ch.is_control()) {
            return Err(UiaError::InvalidArgument(
                "会话标题不能为空或包含控制字符".into(),
            ));
        }
        let _lease = InterfaceLease::acquire()?;
        self.open_chat_unlocked(title)
    }

    fn open_chat_unlocked(&self, title: &str) -> Result<OpenReceipt> {
        let nodes = self.read_tree()?;
        if current_title(&nodes).as_deref() == Some(title) {
            return Ok(OpenReceipt {
                conversation: title.to_string(),
                already_open: true,
                used_search: false,
                matched_class: None,
                matched_automation_id: None,
            });
        }
        self.send_search_char(title)?;
        let nodes = self.read_tree()?;
        let Some(target) = self
            .search_results_from(&nodes)
            .into_iter()
            .find(|item| item.kind == "function" && item.title == title)
        else {
            let _ = self.clear_search_field();
            return Err(UiaError::ControlNotFound(format!(
                "搜索结果里没有标题完全等于 {title:?} 的功能项"
            )));
        };
        let Some(node) = nodes.iter().find(|node| {
            node.class_name == target.class_name
                && node.automation_id == target.automation_id
                && node.name.trim() == title
        }) else {
            let _ = self.clear_search_field();
            return Err(UiaError::ControlNotFound(format!(
                "搜索结果 {title:?} 已出现但无法重新定位元素"
            )));
        };
        let legacy = unsafe {
            node.element
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )
        }
        .map_err(|_| {
            UiaError::PatternUnavailable("搜索结果项的 LegacyIAccessiblePattern".into())
        })?;
        // 不要换成 InvokePattern：Qt 对这类列表项只实现了默认动作“双击”。
        unsafe { legacy.DoDefaultAction() }
            .map_err(|error| UiaError::windows("Legacy.DoDefaultAction(搜索结果)", error))?;
        let deadline = Instant::now() + Duration::from_millis(2_000);
        loop {
            // 这里只判断会话标题与搜索浮层；全量 status() 会多跑会话选择、输入框、按钮等 COM 读取。
            let nodes = self.read_tree()?;
            let (conv, popup) = title_and_popup(&nodes);
            if conv.as_deref() == Some(title) && !popup {
                return Ok(OpenReceipt {
                    conversation: title.to_string(),
                    already_open: false,
                    used_search: true,
                    matched_class: Some(target.class_name),
                    matched_automation_id: Some(target.automation_id),
                });
            }
            if Instant::now() >= deadline {
                let _ = self.clear_search_field();
                return Err(UiaError::StateMismatch(format!(
                    "执行默认动作后当前会话仍是 {:?}，未切到 {title:?}",
                    conv.unwrap_or_default()
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn require_input<'a>(&self, nodes: &'a [RawNode]) -> Result<&'a RawNode> {
        find_input(nodes).ok_or_else(|| {
            UiaError::ControlNotFound(
                "聊天输入框（当前可能是公众号/服务号网页或没有打开会话）".into(),
            )
        })
    }

    /// 通过 `ValuePattern` 写草稿并读回确认，不发送。会激活微信到前台。
    pub fn set_draft(&self, text: &str) -> Result<DraftReceipt> {
        let _lease = InterfaceLease::acquire()?;
        self.set_draft_unlocked(text)
    }

    fn set_draft_unlocked(&self, text: &str) -> Result<DraftReceipt> {
        if text.contains('\0') {
            return Err(UiaError::InvalidArgument("草稿不能包含 NUL".into()));
        }
        let nodes = self.read_tree()?;
        let conversation = current_title(&nodes)
            .ok_or_else(|| UiaError::ControlNotFound("当前会话标题（没有打开普通聊天）".into()))?;
        let input = self.require_input(&nodes)?;
        let value = Self::value_pattern(input, "聊天输入框")?;
        unsafe { value.SetValue(&BSTR::from(text)) }
            .map_err(|error| UiaError::windows("ValuePattern.SetValue(聊天输入框)", error))?;
        let deadline = Instant::now() + Duration::from_millis(1_200);
        loop {
            let nodes = self.read_tree()?;
            let Some(input) = find_input(&nodes) else {
                return Err(UiaError::StateMismatch("写入草稿后输入框消失了".into()));
            };
            let draft = read_value(input)?;
            let enabled = find_send_button(&nodes)
                .and_then(|node| unsafe { node.element.CurrentIsEnabled().ok() })
                .map(|value| value.as_bool())
                .unwrap_or(false);
            if draft == text {
                return Ok(DraftReceipt::new(
                    conversation,
                    text.to_string(),
                    enabled,
                    draft,
                ));
            }
            if Instant::now() >= deadline {
                return Err(UiaError::StateMismatch(format!(
                    "草稿读回不一致：期望 {} 字符，实际 {} 字符",
                    text.chars().count(),
                    draft.chars().count()
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// 把当前聊天输入框清空（`ValuePattern.SetValue("")`）。
    pub fn clear_draft(&self) -> Result<DraftReceipt> {
        self.set_draft("")
    }

    /// 发送文本。默认不覆盖已有草稿；`dry_run` 只写入草稿不点击。
    ///
    /// 先用 `ValuePattern` 写草稿，再用顶层窗口 `PostMessage` 点发送按钮。
    /// 本函数可能移动微信到前台，但不会移动系统鼠标指针，也不使用物理键盘。
    pub fn send_text(&self, target: &str, text: &str, options: SendOptions) -> Result<SendReceipt> {
        if text.is_empty() {
            return Err(UiaError::InvalidArgument("发送文本不能为空".into()));
        }
        if text.contains('\0') {
            return Err(UiaError::InvalidArgument("发送文本不能包含 NUL".into()));
        }
        // 锁覆盖打开目标、写草稿、点击和确认全过程；内部只调用 unlocked 版本，
        // 避免同一线程再次等待自己持有的互斥量。
        let _lease = InterfaceLease::acquire()?;
        let opened = self.open_chat_unlocked(target)?;
        let opened_chat = !opened.already_open;
        let nodes = self.read_tree()?;
        let conversation = current_title(&nodes);
        if conversation.as_deref() != Some(target) {
            return Err(UiaError::StateMismatch(format!(
                "目标校验失败：当前会话 {:?}，拒绝发送给 {target:?}",
                conversation
            )));
        }
        // 读值失败仍走下面的 ControlNotFound 文案，不能把 read_value 的 Err 提前抛出去。
        let draft = find_input(&nodes).and_then(|node| read_value(node).ok());
        let before = draft
            .ok_or_else(|| UiaError::ControlNotFound("当前会话没有可写入的聊天输入框".into()))?;
        if !before.is_empty() && before != text && !options.overwrite_draft {
            return Err(UiaError::StateMismatch(
                "输入框里已有不同的草稿，拒绝覆盖；先用 uia draft 查看/清空或显式允许覆盖".into(),
            ));
        }
        let overwrote_existing_draft = !before.is_empty() && before != text;
        if before != text {
            let staged = self.set_draft_unlocked(text)?;
            if staged.draft != text || !staged.send_enabled {
                return Err(UiaError::StateMismatch(
                    "草稿没有正确写入，发送按钮也不可用".into(),
                ));
            }
        }
        let nodes = self.read_tree()?;
        let input = self.require_input(&nodes)?;
        if read_value(input)? != text {
            return Err(UiaError::StateMismatch(
                "点击发送前读回的草稿不一致，已中止".into(),
            ));
        }
        let send_button = find_send_button(&nodes)
            .ok_or_else(|| UiaError::ControlNotFound("发送按钮（mmui::XOutlineButton）".into()))?;
        let button_enabled = unsafe { send_button.element.CurrentIsEnabled() }
            .map(|value| value.as_bool())
            .unwrap_or(false);
        if !button_enabled {
            return Err(UiaError::StateMismatch("发送按钮处于禁用状态".into()));
        }
        let send_rect = send_button
            .bounds
            .ok_or_else(|| UiaError::StateMismatch("发送按钮没有可用的屏幕矩形".into()))?;
        if options.dry_run {
            return Ok(SendReceipt {
                ok: true,
                target: target.to_string(),
                text: text.to_string(),
                sent: false,
                dry_run: true,
                opened_chat,
                overwrote_existing_draft,
                verification: None,
            });
        }
        if current_title(&nodes).as_deref() != Some(target) {
            return Err(UiaError::StateMismatch(
                "点击发送前当前会话已离开目标会话，已中止".into(),
            ));
        }
        // 基线直接复用点击前这帧已读出的树快照，不额外发起 COM 遍历；
        // 点击前屏幕上已有的同名文本（如“好的”）不能把发送后的确认伪装成新增气泡。
        let baseline_text_count = count_text_matches(
            message_subtree_slice(&nodes).iter().map(|node| {
                (
                    node.class_name.as_str(),
                    node.bounds.is_some(),
                    node.name.as_str(),
                )
            }),
            text,
        );
        let foreground_before = is_foreground(self.hwnd);
        input::post_click_screen(self.hwnd, send_rect)?;
        let started = Instant::now();
        let deadline = started + SEND_CONFIRM_TIMEOUT;
        let mut consecutive_read_failures = 0usize;
        loop {
            let sample = match self.send_confirm_sample(text) {
                Ok(sample) => {
                    consecutive_read_failures = 0;
                    sample
                }
                Err(_) => {
                    // 列表重建时偶发一帧读失败很常见；连续失败说明界面状态已不可知，
                    // 必须报 SendUncertain，绝不能在点后猜“未发出”。
                    consecutive_read_failures += 1;
                    if consecutive_read_failures >= 3 || budget_exceeded(Instant::now(), deadline) {
                        return Err(UiaError::SendUncertain(
                            "发送确认期间连续读取微信界面状态失败，无法排除消息已送达；请先人工核对，禁止自动重试"
                                .into(),
                        ));
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(poll_sleep_duration(remaining));
                    continue;
                }
            };
            match eval_send_confirm(
                target,
                text,
                baseline_text_count,
                &sample,
                started.elapsed(),
            ) {
                SendConfirmDecision::ConfirmedSent => {
                    return Ok(SendReceipt {
                        ok: true,
                        target: target.to_string(),
                        text: text.to_string(),
                        sent: true,
                        dry_run: false,
                        opened_chat,
                        overwrote_existing_draft,
                        verification: Some(SendVerification {
                            draft_cleared: true,
                            send_disabled: true,
                            text_visible: true,
                            foreground_before,
                            foreground_after: is_foreground(self.hwnd),
                            observed_ms: started.elapsed().as_millis() as u64,
                        }),
                    });
                }
                SendConfirmDecision::NotSentConfirmed => {
                    return Err(UiaError::StateMismatch(
                        "投递点击后输入框和发送按钮都没有变化，消息应未发出".into(),
                    ));
                }
                SendConfirmDecision::Uncertain => {
                    if sample.conversation.as_deref() != Some(target) {
                        return Err(UiaError::SendUncertain(format!(
                            "发送确认期间当前会话变为 {:?}（目标 {target:?}），无法确认投递结果；请先人工核对，禁止自动重试",
                            sample.conversation
                        )));
                    }
                    let cleared = sample.draft.as_deref() == Some("");
                    let disabled = sample.send_enabled == Some(false);
                    return Err(UiaError::SendUncertain(format!(
                        "发送后未能确认目标会话内新增目标文本（清空={cleared}，禁用={disabled}，同文可见 {} 条，点击前基线 {baseline_text_count} 条）；请先人工核对，禁止自动重试",
                        sample.matching_text_count
                    )));
                }
                SendConfirmDecision::Pending => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(poll_sleep_duration(remaining));
        }
        Err(UiaError::SendUncertain(
            "发送确认超时仍未取得确定结论，结果不确定；请先人工核对，禁止自动重试".into(),
        ))
    }

    fn wait_for_messages_change(
        &self,
        previous: &[UiMessage],
        hard_deadline: Instant,
    ) -> Result<Option<MessageSnapshot>> {
        let deadline = (Instant::now() + Duration::from_millis(1_600)).min(hard_deadline);
        loop {
            // 先查截止时间再跑 messages()：一次全树 COM 遍历本身有耗时，
            // 超时才查会把单页和总预算都拖过去。
            if budget_exceeded(Instant::now(), deadline) {
                return Ok(None);
            }
            let snapshot = self.messages()?;
            if !same_sequence(&snapshot.messages, previous) {
                return Ok(Some(snapshot));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            thread::sleep(poll_sleep_duration(remaining));
        }
    }

    /// 用投递滚轮向上翻看当前会话更早的可见消息，再把列表滚回最新位置。
    ///
    /// `max_pages` 是界面实际变化的滚轮步数上限；`pause` 是每步后的最短等待，
    /// 默认 180 ms 足够慢机器；传 Duration::ZERO 也可用（内部仍有变更轮询）。
    /// 总扫描墙钟不超过 30 秒，到点提前返回已合并部分并回滚。
    /// 只读：不改会话、不点击消息、不发送。滚轮消息的坐标是屏幕坐标。
    pub fn history(&self, max_pages: usize, pause: Duration) -> Result<History> {
        let total_deadline = Instant::now() + HISTORY_TOTAL_BUDGET;
        if max_pages > 100 {
            return Err(UiaError::InvalidArgument(
                "max_pages 上限为 100，避免一次调用占住界面太久".into(),
            ));
        }
        // 翻历史会改变共享窗口的滚动位置；与发送/草稿串行，防止另一方在
        // 半滚动状态下读错目标或点到漂移的按钮。
        let _lease = InterfaceLease::acquire()?;
        let baseline = self.messages()?;
        let Some(bounds) = baseline.list_bounds else {
            return Ok(History {
                conversation: baseline.conversation,
                messages: baseline.messages,
                pages_scanned: 0,
                reached_top: false,
                restored_to_bottom: true,
                visible_start: 0,
            });
        };
        let (screen_x, screen_y) = bounds.center();
        let mut merged = baseline.messages.clone();
        let mut pages_scanned = 0usize;
        let mut reached_top = false;
        let mut latest = baseline.messages.clone();
        let mut scan_error = None;
        if max_pages > 0 && !baseline.messages.is_empty() {
            for _ in 0..max_pages {
                if budget_exceeded(Instant::now(), total_deadline) {
                    break;
                }
                if let Err(error) = input::post_wheel_screen(self.hwnd, screen_x, screen_y, 120) {
                    scan_error = Some(error);
                    break;
                }
                let remaining = total_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                if !pause.is_zero() {
                    thread::sleep(pause.min(remaining));
                }
                match self.wait_for_messages_change(&latest, total_deadline) {
                    Ok(Some(snapshot)) => {
                        let added = merge_older_frame(&mut merged, &snapshot.messages);
                        pages_scanned += 1;
                        if added == 0 {
                            reached_top = true;
                            break;
                        }
                        latest = snapshot.messages;
                    }
                    Ok(None) => {
                        // 预算耗尽引起的 Ok(None) 不是“列表不再变化”，不能谎报到达顶部。
                        if budget_exceeded(Instant::now(), total_deadline) {
                            break;
                        }
                        reached_top = true;
                        break;
                    }
                    Err(error) => {
                        scan_error = Some(error);
                        break;
                    }
                }
            }
        }
        // 不论扫描是否出错或预算耗尽都尝试回到最新；恢复本身另设小预算，避免再拖 80 轮。
        let mut restored = same_sequence(&latest, &baseline.messages);
        if !restored {
            let restore_deadline = Instant::now() + HISTORY_RESTORE_BUDGET;
            let attempts = (pages_scanned.saturating_mul(3) + 8).min(80);
            for _ in 0..attempts {
                if budget_exceeded(Instant::now(), restore_deadline) {
                    break;
                }
                let _ = input::post_wheel_screen(self.hwnd, screen_x, screen_y, -120);
                let remaining = restore_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let pause_for = if pause.is_zero() {
                    POLL_INTERVAL
                } else {
                    pause.min(Duration::from_millis(120))
                };
                thread::sleep(pause_for.min(remaining));
                let Ok(snapshot) = self.messages() else {
                    break;
                };
                if same_sequence(&snapshot.messages, &baseline.messages) {
                    restored = true;
                    break;
                }
            }
            // 有的驱动在最后一条消息处只滚动到“包含最新一屏”，再做一次精确确认。
            if !restored && !budget_exceeded(Instant::now(), restore_deadline) {
                restored = self
                    .messages()
                    .ok()
                    .is_some_and(|snapshot| same_sequence(&snapshot.messages, &baseline.messages));
            }
        }
        if let Some(error) = scan_error {
            return Err(error);
        }
        if !restored {
            return Err(UiaError::StateMismatch(
                "翻看历史后未能把消息列表滚回调用前的最新位置，请人工检查滚动条".into(),
            ));
        }
        let visible_start = merged.len().saturating_sub(baseline.messages.len());
        Ok(History {
            conversation: baseline.conversation,
            messages: merged,
            pages_scanned,
            reached_top,
            restored_to_bottom: restored,
            visible_start,
        })
    }
}

/// 找默认微信主窗口。
///
/// 不能用 Win32 `FindWindowW("mmui::MainWindow")`：`mmui::MainWindow` 是 Qt
/// 无障碍提供者报告的 UIA ClassName，实际 HWND 的 Win32 类名是
/// `Qt51514QWindowIcon`。这里从 UIA 根的直接子窗口里按 UIA 类名找，和
/// `uiautomation.WindowControl(searchDepth=1, ClassName="mmui::MainWindow")`
/// 等价，同时拿到真实 HWND 供后续投递消息。
fn find_main_window(automation: &IUIAutomation) -> Result<HWND> {
    let root = unsafe { automation.GetRootElement() }
        .map_err(|error| UiaError::windows("GetRootElement", error))?;
    let walker = unsafe { automation.RawViewWalker() }
        .map_err(|error| UiaError::windows("获取 RawViewWalker", error))?;
    let Ok(mut current) = (unsafe { walker.GetFirstChildElement(&root) }) else {
        return Err(UiaError::WindowNotFound);
    };
    loop {
        if let Ok(class_name) = unsafe { current.CurrentClassName() } {
            if class_name == "mmui::MainWindow" {
                if let Ok(hwnd) = unsafe { current.CurrentNativeWindowHandle() } {
                    if !hwnd.0.is_null() {
                        return Ok(hwnd);
                    }
                }
            }
        }
        match unsafe { walker.GetNextSiblingElement(&current) } {
            Ok(next) => current = next,
            Err(_) => return Err(UiaError::WindowNotFound),
        }
    }
}

fn visit_raw(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    depth: usize,
    out: &mut Vec<RawNode>,
) {
    let Some(node) = RawNode::read(element, depth) else {
        return;
    };
    out.push(node);
    if depth >= MAX_TREE_DEPTH {
        return;
    }
    let Ok(mut child) = (unsafe { walker.GetFirstChildElement(element) }) else {
        return;
    };
    loop {
        // 先取下一兄弟再递归：占位节点的下一个调用会报无效指针，但已经拿到
        // 的 next 仍然有效。错误直接停止这一层，和实际观察到的 Qt 原始树一致。
        let next = unsafe { walker.GetNextSiblingElement(&child) }.ok();
        visit_raw(walker, &child, depth + 1, out);
        match next {
            Some(next) => child = next,
            None => break,
        }
    }
}

// BSTR 只实现了 Display（core::write! 逐 char 写进零容量 String），不走 Display 直接按 UTF-16 切片解码，
// 一次按长度预留 String 容量；孤立代理项同样替换为 U+FFFD，内嵌 NUL 按长度保留不截断。
fn bstr_to_string_lossy(b: &BSTR) -> String {
    String::from_utf16_lossy(b.as_wide())
}

fn title_and_popup(nodes: &[RawNode]) -> (Option<String>, bool) {
    (
        current_title(nodes),
        nodes
            .iter()
            .any(|node| node.class_name == SEARCH_POPUP_CLASS),
    )
}

fn message_subtree_slice(nodes: &[RawNode]) -> &[RawNode] {
    // visit_raw 是前序 DFS 且先 push 根自己：列表子树就是列表节点之后 depth 严格更大的
    // 连续段。旧实现对 read_tree_from(list) 的结果 skip(1) 跳过列表根，这里同样从 start 开始切。
    let Some(idx) = nodes
        .iter()
        .position(|node| node.automation_id == MESSAGE_LIST_AID)
    else {
        return &[];
    };
    let start = idx + 1;
    let count = subtree_descendant_count(
        nodes[idx].depth,
        nodes[start..].iter().map(|node| node.depth),
    );
    &nodes[start..start + count]
}

fn count_text_matches<'a>(
    items: impl Iterator<Item = (&'a str, bool, &'a str)>,
    text: &str,
) -> usize {
    items
        .filter(|&(class_name, has_bounds, name)| {
            // ChatTextItemView 本身满足 mmui::Chat 前缀和 ItemView 后缀，且 message_kind 只对
            // 这一类名返回 Text；因此 class_name 精确相等 + bounds 存在与旧两段过滤完全等价。
            class_name == "mmui::ChatTextItemView" && has_bounds && name == text
        })
        .count()
}

fn visible_message_kinds(nodes: &[RawNode]) -> Vec<MessageKind> {
    // visible_messages 的 Vec<MessageKind> 顺序属于对外语义，必须与旧 UiMessage 一样按
    // (top, left) 稳定排序后再取 kind；只存元组和 Copy 的 kind，不物化 UiMessage、不克隆文本。
    let mut kinds = Vec::new();
    for item in message_subtree_slice(nodes) {
        if !item.class_name.starts_with("mmui::Chat") || !item.class_name.ends_with("ItemView") {
            continue;
        }
        let Some(bounds) = item.bounds else {
            continue;
        };
        kinds.push((bounds.top, bounds.left, message_kind(&item.class_name)));
    }
    kinds.sort_by_key(|(top, left, _)| (*top, *left));
    kinds.into_iter().map(|(_, _, kind)| kind).collect()
}

fn current_title(nodes: &[RawNode]) -> Option<String> {
    nodes
        .iter()
        .find(|node| {
            node.class_name == TITLE_CLASS
                && node.automation_id.contains("current_chat_name_label")
                && !node.name.trim().is_empty()
        })
        .map(|node| node.name.clone())
}

fn find_input(nodes: &[RawNode]) -> Option<&RawNode> {
    nodes.iter().find(|node| node.class_name == INPUT_CLASS)
}

fn find_send_button(nodes: &[RawNode]) -> Option<&RawNode> {
    nodes
        .iter()
        .find(|node| node.class_name == SEND_BUTTON_CLASS && node.name == "发送")
}

fn read_value(node: &RawNode) -> Result<String> {
    let pattern = Uia::value_pattern(node, "文本控件")?;
    unsafe { pattern.CurrentValue() }
        .map(|value| bstr_to_string_lossy(&value))
        .map_err(|error| UiaError::windows("ValuePattern.CurrentValue", error))
}

fn selection_item_pattern(
    element: &IUIAutomationElement,
) -> Option<IUIAutomationSelectionItemPattern> {
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .ok()
    }
}

fn same_sequence(left: &[UiMessage], right: &[UiMessage]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.identity() == b.identity())
}

struct SendConfirmSample {
    conversation: Option<String>,
    draft: Option<String>,
    send_enabled: Option<bool>,
    matching_text_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendConfirmDecision {
    Pending,
    ConfirmedSent,
    NotSentConfirmed,
    Uncertain,
}

fn eval_send_confirm(
    target: &str,
    text: &str,
    baseline_text_count: usize,
    sample: &SendConfirmSample,
    elapsed: Duration,
) -> SendConfirmDecision {
    // 切到别的会话后，空草稿、禁用按钮和同文气泡都属于新会话，既不能算送达也不能算未发出。
    if sample.conversation.as_deref() != Some(target) {
        return SendConfirmDecision::Uncertain;
    }
    let cleared = sample.draft.as_deref() == Some("");
    let disabled = sample.send_enabled == Some(false);
    if cleared && disabled && sample.matching_text_count > baseline_text_count {
        return SendConfirmDecision::ConfirmedSent;
    }
    // 超时前草稿未变只是点击消息可能还没被 Qt 处理，必须继续观察；超时后只有原投递文字
    // 还在输入框且按钮仍可用，才敢确认零投递。草稿被改过或按钮禁用都可能已产生副作用。
    if sample.draft.as_deref() == Some(text) && sample.send_enabled == Some(true) {
        return if elapsed >= SEND_CONFIRM_TIMEOUT {
            SendConfirmDecision::NotSentConfirmed
        } else {
            SendConfirmDecision::Pending
        };
    }
    if elapsed >= SEND_CONFIRM_TIMEOUT {
        SendConfirmDecision::Uncertain
    } else {
        SendConfirmDecision::Pending
    }
}

fn subtree_descendant_count(
    root_depth: usize,
    following_depths: impl Iterator<Item = usize>,
) -> usize {
    following_depths
        .take_while(|&depth| depth > root_depth)
        .count()
}

fn budget_exceeded(now: Instant, deadline: Instant) -> bool {
    now >= deadline
}

fn poll_sleep_duration(remaining: Duration) -> Duration {
    POLL_INTERVAL.min(remaining)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TreeSpec {
        id: usize,
        children: Vec<TreeSpec>,
    }

    fn push_preorder(node: &TreeSpec, depth: usize, out: &mut Vec<(usize, usize)>) {
        out.push((depth, node.id));
        for child in &node.children {
            push_preorder(child, depth + 1, out);
        }
    }

    fn assert_subtree_matches_standalone_dfs(node: &TreeSpec, depths: &[usize], ids: &[usize]) {
        let Some(idx) = ids.iter().position(|&id| id == node.id) else {
            panic!("测试树节点 {} 不在前序展开序列里", node.id);
        };
        let count = subtree_descendant_count(depths[idx], depths[idx + 1..].iter().copied());
        let mut standalone = Vec::new();
        push_preorder(node, 0, &mut standalone);
        let expected_with_root: Vec<usize> = standalone.iter().map(|(_, id)| *id).collect();
        let expected_without_root: Vec<usize> =
            standalone.iter().skip(1).map(|(_, id)| *id).collect();
        // 不含根区间对应旧代码 read_tree_from(list) 后 skip(1) 的输入序列。
        assert_eq!(
            &ids[idx + 1..idx + 1 + count],
            expected_without_root.as_slice()
        );
        assert_eq!(&ids[idx..idx + 1 + count], expected_with_root.as_slice());
        for child in &node.children {
            assert_subtree_matches_standalone_dfs(child, depths, ids);
        }
    }

    #[test]
    fn subtree_slice_matches_standalone_dfs_root_and_leaf_cases() {
        let forest = vec![TreeSpec {
            id: 1,
            children: vec![
                TreeSpec {
                    id: 2,
                    children: vec![
                        TreeSpec {
                            id: 3,
                            children: vec![TreeSpec {
                                id: 4,
                                children: vec![],
                            }],
                        },
                        TreeSpec {
                            id: 5,
                            children: vec![],
                        },
                    ],
                },
                TreeSpec {
                    id: 6,
                    children: vec![
                        TreeSpec {
                            id: 7,
                            children: vec![TreeSpec {
                                id: 8,
                                children: vec![],
                            }],
                        },
                        TreeSpec {
                            id: 9,
                            children: vec![],
                        },
                    ],
                },
                TreeSpec {
                    id: 10,
                    children: vec![TreeSpec {
                        id: 11,
                        children: vec![],
                    }],
                },
            ],
        }];
        let mut flat = Vec::new();
        for node in &forest {
            push_preorder(node, 0, &mut flat);
        }
        let depths: Vec<usize> = flat.iter().map(|(depth, _)| *depth).collect();
        let ids: Vec<usize> = flat.iter().map(|(_, id)| *id).collect();
        for node in &forest {
            assert_subtree_matches_standalone_dfs(node, &depths, &ids);
        }
        let Some(list_idx) = ids.iter().position(|&id| id == 6) else {
            panic!("测试列表节点应在序列里");
        };
        let list_count =
            subtree_descendant_count(depths[list_idx], depths[list_idx + 1..].iter().copied());
        assert_eq!(&ids[list_idx + 1..list_idx + 1 + list_count], &[7, 8, 9]);

        assert_eq!(subtree_descendant_count(1, [2, 3, 2, 1, 2].into_iter()), 3);
        assert_eq!(subtree_descendant_count(1, [0, 2].into_iter()), 0);
        assert_eq!(subtree_descendant_count(2, [3, 4].into_iter()), 2);
        assert_eq!(subtree_descendant_count(1, std::iter::empty::<usize>()), 0);
    }

    fn confirm_sample(
        conversation: Option<&str>,
        draft: Option<&str>,
        send_enabled: Option<bool>,
        matching_text_count: usize,
    ) -> SendConfirmSample {
        SendConfirmSample {
            conversation: conversation.map(str::to_string),
            draft: draft.map(str::to_string),
            send_enabled,
            matching_text_count,
        }
    }

    #[test]
    fn send_confirm_other_conversation_is_uncertain_not_sent_or_not_sent_confirmed() {
        let sample = confirm_sample(Some("别的会话"), Some(""), Some(false), 2);
        let early = eval_send_confirm("目标", "好的", 0, &sample, Duration::from_millis(80));
        assert_eq!(early, SendConfirmDecision::Uncertain);
        assert_ne!(early, SendConfirmDecision::ConfirmedSent);
        assert_ne!(early, SendConfirmDecision::NotSentConfirmed);
        let late = eval_send_confirm(
            "目标",
            "好的",
            0,
            &sample,
            SEND_CONFIRM_TIMEOUT + Duration::from_millis(10),
        );
        assert_eq!(late, SendConfirmDecision::Uncertain);
        let missing_title = confirm_sample(None, Some(""), Some(false), 1);
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &missing_title, Duration::from_millis(80)),
            SendConfirmDecision::Uncertain
        );
    }

    #[test]
    fn send_confirm_not_sent_only_when_target_draft_intact_after_timeout() {
        let intact = confirm_sample(Some("目标"), Some("好的"), Some(true), 0);
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &intact, Duration::from_millis(50)),
            SendConfirmDecision::Pending
        );
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &intact, SEND_CONFIRM_TIMEOUT),
            SendConfirmDecision::NotSentConfirmed
        );
        let edited = confirm_sample(Some("目标"), Some("用户后来输入的字"), Some(true), 0);
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &edited, SEND_CONFIRM_TIMEOUT),
            SendConfirmDecision::Uncertain
        );
        let draft_missing = confirm_sample(Some("目标"), None, Some(true), 0);
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &draft_missing, SEND_CONFIRM_TIMEOUT),
            SendConfirmDecision::Uncertain
        );
        let enabled_missing = confirm_sample(Some("目标"), Some("好的"), None, 0);
        assert_eq!(
            eval_send_confirm("目标", "好的", 0, &enabled_missing, SEND_CONFIRM_TIMEOUT),
            SendConfirmDecision::Uncertain
        );
    }

    #[test]
    fn send_confirm_requires_matching_count_above_baseline() {
        let same_count = confirm_sample(Some("目标"), Some(""), Some(false), 1);
        assert_ne!(
            eval_send_confirm("目标", "好的", 1, &same_count, Duration::from_millis(60)),
            SendConfirmDecision::ConfirmedSent
        );
        assert_eq!(
            eval_send_confirm("目标", "好的", 1, &same_count, Duration::from_millis(60)),
            SendConfirmDecision::Pending
        );
        assert_eq!(
            eval_send_confirm("目标", "好的", 1, &same_count, SEND_CONFIRM_TIMEOUT),
            SendConfirmDecision::Uncertain
        );

        let grown = confirm_sample(Some("目标"), Some(""), Some(false), 2);
        assert_eq!(
            eval_send_confirm("目标", "好的", 1, &grown, Duration::from_millis(60)),
            SendConfirmDecision::ConfirmedSent
        );
    }

    #[test]
    fn budget_helpers_respect_deadline_boundaries_without_sleeping() {
        let start = Instant::now();
        let deadline = start + HISTORY_TOTAL_BUDGET;
        assert!(!budget_exceeded(start, deadline));
        assert!(!budget_exceeded(
            deadline - Duration::from_millis(1),
            deadline
        ));
        assert!(budget_exceeded(deadline, deadline));
        assert!(budget_exceeded(deadline + HISTORY_RESTORE_BUDGET, deadline));
        assert_eq!(
            poll_sleep_duration(Duration::from_millis(500)),
            POLL_INTERVAL
        );
        assert_eq!(
            poll_sleep_duration(Duration::from_millis(7)),
            Duration::from_millis(7)
        );
        assert_eq!(poll_sleep_duration(Duration::ZERO), Duration::ZERO);
    }

    // ---- 以下为第 4 波性能改造新增的离线对拍与计时测试 ----
    // 合成 RawNode 使用带静态 IUnknown 虚表的哑 COM 对象：Clone/Drop 只走空桩函数，
    // 测试绝不调用 element 的 UIA 接口，也不连接真实微信或 UIA 服务。

    unsafe extern "system" fn fake_query_interface(
        _this: *mut core::ffi::c_void,
        _iid: *const windows::core::GUID,
        _interface: *mut *mut core::ffi::c_void,
    ) -> windows::core::HRESULT {
        // E_NOINTERFACE (0x80004002)
        windows::core::HRESULT(-2_147_467_262)
    }

    unsafe extern "system" fn fake_add_ref(_this: *mut core::ffi::c_void) -> u32 {
        1
    }

    unsafe extern "system" fn fake_release(_this: *mut core::ffi::c_void) -> u32 {
        1
    }

    #[repr(C)]
    struct FakeComElement {
        vtbl: *const windows::core::IUnknown_Vtbl,
    }

    // 字段仅指向不可变静态虚表，无线程间可变状态。
    unsafe impl Sync for FakeComElement {}

    static FAKE_VTBL: windows::core::IUnknown_Vtbl = windows::core::IUnknown_Vtbl {
        QueryInterface: fake_query_interface,
        AddRef: fake_add_ref,
        Release: fake_release,
    };
    static FAKE_ELEMENT: FakeComElement = FakeComElement { vtbl: &FAKE_VTBL };

    fn dummy_element() -> IUIAutomationElement {
        // SAFETY: FAKE_ELEMENT 首字段就是 IUnknown_Vtbl 指针，满足 IUnknown 内存布局且永久存活；
        // 测试期间只读 RawNode 的普通字段，从不通过 element 调任何 COM 方法。
        unsafe {
            <IUIAutomationElement as windows::core::Interface>::from_raw(
                core::ptr::from_ref(&FAKE_ELEMENT)
                    .cast_mut()
                    .cast::<core::ffi::c_void>(),
            )
        }
    }

    fn test_node(
        class_name: &str,
        automation_id: &str,
        name: &str,
        bounds: Option<ScreenRect>,
        depth: usize,
    ) -> RawNode {
        RawNode {
            element: dummy_element(),
            name: name.to_string(),
            class_name: class_name.to_string(),
            automation_id: automation_id.to_string(),
            control_type: 50000,
            bounds,
            depth,
        }
    }

    fn test_rect(left: i32, top: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right: left + 100,
            bottom: top + 20,
        }
    }

    struct PerfRng(u64);

    impl PerfRng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % n.max(1) as u64) as usize
        }

        fn range(&mut self, lo: usize, hi: usize) -> usize {
            lo + self.below(hi.saturating_sub(lo))
        }
    }

    fn median_min_ms(times: &mut [Duration]) -> (f64, f64) {
        times.sort();
        let med = times[times.len() / 2].as_secs_f64() * 1_000.0;
        let min = times[0].as_secs_f64() * 1_000.0;
        (med, min)
    }

    fn make_bstr(wide: &[u16]) -> BSTR {
        BSTR::from_wide(wide).expect("本地 SysAllocString 分配不应失败")
    }

    fn utf16_vec(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn bstr_test_vectors() -> Vec<Vec<u16>> {
        vec![
            Vec::new(),
            utf16_vec("中文会话标题"),
            utf16_vec("mmui::ChatTextItemView"),
            utf16_vec("😀"),
            utf16_vec("🙂🚀🧪混合中文abc"),
            vec![0xD800],
            vec![0xDC00],
            vec![0xD800, 0xD801],
            vec![0xD800, 0xD800, 0xDC00],
            vec![0xD800, 0x0041],
            vec![0xDC00, 0xD83D, 0xDE00],
            vec![0x0041, 0x0000, 0x0042],
            vec![0x0000, 0x0000],
            vec![0xD800, 0x0000, 0xDC00],
            vec![0xDBFF, 0xDFFF],
            vec![0xD7FF, 0xE000, 0xFFFD],
            utf16_vec("带内嵌\u{0}NUL的中文🙂与孤立代理测试前缀"),
            vec![
                0x4F60, 0x597D, 0xD800, 0xDC00, 0xD800, 0x0000, 0xDC00, 0x0061,
            ],
        ]
    }

    #[test]
    fn bstr_to_string_lossy_matches_bstr_display_matrix() {
        let null_bstr = BSTR::new();
        assert_eq!(bstr_to_string_lossy(&null_bstr), "");
        assert_eq!(bstr_to_string_lossy(&null_bstr), null_bstr.to_string());

        for wide in bstr_test_vectors() {
            let b = make_bstr(&wide);
            assert_eq!(
                b.as_wide(),
                wide.as_slice(),
                "BSTR 长度前缀不应在 NUL 处截断"
            );
            assert_eq!(
                bstr_to_string_lossy(&b),
                b.to_string(),
                "UTF-16 序列 {wide:04x?} 新旧转换结果不一致"
            );
        }

        // 再补 20,000 组随机代理项/ NUL 混合序列，覆盖两两相邻代理组合。
        let mut rng = PerfRng(0xB572_0001_2026_1227);
        let pool = [
            0xD800u16, 0xDBFF, 0xDC00, 0xDFFF, 0xD83D, 0xDE00, 0x0000, 0x0041, 0x4F60, 0xFFFD,
            0xD7FF, 0xE000,
        ];
        for _ in 0..20_000 {
            let len = rng.range(0, 24);
            let wide: Vec<u16> = (0..len)
                .map(|_| {
                    if rng.below(4) != 0 {
                        pool[rng.below(pool.len())]
                    } else {
                        rng.below(0x1_0000) as u16
                    }
                })
                .collect();
            let b = make_bstr(&wide);
            assert_eq!(bstr_to_string_lossy(&b), b.to_string());
        }
    }

    fn bstr_pass_display(bstrs: &[BSTR], rounds: usize) -> usize {
        let mut acc = 0usize;
        for _ in 0..rounds {
            for b in bstrs {
                let s = std::hint::black_box(b).to_string();
                std::hint::black_box(&s);
                acc = acc.wrapping_add(s.len());
            }
        }
        acc
    }

    fn bstr_pass_lossy(bstrs: &[BSTR], rounds: usize) -> usize {
        let mut acc = 0usize;
        for _ in 0..rounds {
            for b in bstrs {
                let s = bstr_to_string_lossy(std::hint::black_box(b));
                std::hint::black_box(&s);
                acc = acc.wrapping_add(s.len());
            }
        }
        acc
    }

    #[test]
    fn bstr_to_string_lossy_bench_2000_bstr_500_rounds() {
        let vectors = bstr_test_vectors();
        // 加入几条贴近真实会话/消息长度的代表串，凑满 2,000 个本地 BSTR。
        let extra: Vec<Vec<u16>> = vec![
            utf16_vec("文件传输助手"),
            utf16_vec("[3条] 张三: 收到，我马上看一下这个问题"),
            utf16_vec("周一 14:30 群公告：今天下午开版本对齐会，请大家提前准备进度。"),
            utf16_vec("😀😀😀 连发三个表情 + 标点符号，！？～"),
        ];
        let all_vecs: Vec<Vec<u16>> = vectors.into_iter().chain(extra).collect();
        let bstrs: Vec<BSTR> = (0..2_000)
            .map(|i| make_bstr(&all_vecs[i % all_vecs.len()]))
            .collect();
        assert_eq!(bstrs.len(), 2_000);
        for b in &bstrs {
            assert_eq!(bstr_to_string_lossy(b), b.to_string());
        }

        // 预热分配器与指令缓存，并校验两种实现的批量校验和一致。
        assert_eq!(bstr_pass_display(&bstrs, 20), bstr_pass_lossy(&bstrs, 20));

        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        let mut checksum = 0usize;
        for _ in 0..3 {
            let t_old = Instant::now();
            let old_sum = bstr_pass_display(&bstrs, 500);
            old_times.push(t_old.elapsed());
            let t_new = Instant::now();
            let new_sum = bstr_pass_lossy(&bstrs, 500);
            new_times.push(t_new.elapsed());
            assert_eq!(old_sum, new_sum);
            checksum = checksum.wrapping_add(old_sum).wrapping_add(new_sum);
        }
        std::hint::black_box(checksum);
        let (old_med, old_min) = median_min_ms(&mut old_times);
        let (new_med, new_min) = median_min_ms(&mut new_times);
        let speedup = old_med / new_med.max(1e-9);
        println!(
            "BSTR 转换 (2,000 个 BSTR × 500 轮 = 1,000,000 次/样本): 旧 Display 中位 {old_med:.3} ms (最小 {old_min:.3} ms) vs 新 from_utf16_lossy 中位 {new_med:.3} ms (最小 {new_min:.3} ms), 加速 {speedup:.2}x"
        );
    }

    fn ref_current_title_triples(triples: &[(String, String, String)]) -> Option<String> {
        triples
            .iter()
            .find(|(cls, aid, name)| {
                cls == TITLE_CLASS
                    && aid.contains("current_chat_name_label")
                    && !name.trim().is_empty()
            })
            .map(|(_, _, name)| name.clone())
    }

    #[test]
    fn title_and_popup_and_input_match_reference_50k_triples() {
        let mut rng = PerfRng(0x71E1_E50F_0000_0001);
        let classes = [
            TITLE_CLASS,
            SEARCH_POPUP_CLASS,
            INPUT_CLASS,
            SESSION_CLASS,
            SEND_BUTTON_CLASS,
            "mmui::ChatTextItemView",
        ];
        let aids = [
            "current_chat_name_label",
            "prefix_current_chat_name_label_suffix",
            "current_chat_name",
            "",
            MESSAGE_LIST_AID,
        ];
        let names = [
            "",
            "   ",
            "\n\t",
            "会话甲",
            " 会话乙 ",
            "张三 (3)",
            "发送",
            "  前后空格保留  ",
        ];
        for case_idx in 0..50_000usize {
            let len = rng.range(0, 32);
            let mut triples = Vec::with_capacity(len);
            let mut nodes = Vec::with_capacity(len);
            for i in 0..len {
                let cls = classes[rng.below(classes.len())];
                let aid = aids[rng.below(aids.len())];
                let name = names[rng.below(names.len())];
                triples.push((cls.to_string(), aid.to_string(), name.to_string()));
                let bounds = if rng.below(3) == 0 {
                    None
                } else {
                    Some(test_rect(rng.range(0, 50) as i32, rng.range(0, 50) as i32))
                };
                nodes.push(test_node(cls, aid, name, bounds, i % 6));
            }
            let ref_title = ref_current_title_triples(&triples);
            let ref_popup = triples.iter().any(|(cls, _, _)| cls == SEARCH_POPUP_CLASS);
            let ref_has_input = triples.iter().any(|(cls, _, _)| cls == INPUT_CLASS);

            let (conv, popup) = title_and_popup(&nodes);
            assert_eq!(conv, ref_title, "case {case_idx} conversation 标题不一致");
            assert_eq!(popup, ref_popup, "case {case_idx} search_popup 不一致");
            assert_eq!(
                current_title(&nodes),
                ref_current_title_triples(&triples),
                "case {case_idx} current_title 不一致"
            );
            let input = find_input(&nodes);
            assert_eq!(
                input.is_some(),
                ref_has_input,
                "case {case_idx} status input/has_input 共用结果不一致"
            );
        }
    }

    // 独立用 depth 位置求子树右端，不调用 subtree_descendant_count，交叉验证切片边界公式。
    fn ref_message_subtree_range(nodes: &[RawNode]) -> (usize, usize) {
        let Some(idx) = nodes
            .iter()
            .position(|node| node.automation_id == MESSAGE_LIST_AID)
        else {
            return (0, 0);
        };
        let start = idx + 1;
        let root_depth = nodes[idx].depth;
        let rel_len = nodes[start..]
            .iter()
            .position(|node| node.depth <= root_depth)
            .unwrap_or(nodes.len() - start);
        (start, start + rel_len)
    }

    fn ref_messages_from_tree(nodes: &[RawNode]) -> Vec<UiMessage> {
        let (start, end) = ref_message_subtree_range(nodes);
        let mut out = Vec::new();
        for item in &nodes[start..end] {
            if !item.class_name.starts_with("mmui::Chat") || !item.class_name.ends_with("ItemView")
            {
                continue;
            }
            let Some(bounds) = item.bounds else {
                continue;
            };
            out.push(UiMessage {
                kind: message_kind(&item.class_name),
                text: item.name.clone(),
                class_name: item.class_name.clone(),
                bounds,
            });
        }
        out.sort_by_key(|item| (item.bounds.top, item.bounds.left));
        out
    }

    fn rand_raw_nodes(rng: &mut PerfRng, max_len: usize) -> Vec<RawNode> {
        let classes = [
            "mmui::ChatTextItemView",
            "mmui::ChatTextItemView",
            "mmui::ChatImageItemView",
            "mmui::ChatItemView",
            "mmui::ChatOtherItemView",
            "mmui::ChatCustomItemView",
            "mmui::ChatTextItemViewExtra",
            "mmui::XTextView",
            "OtherChatTextItemView",
            TITLE_CLASS,
            INPUT_CLASS,
            SEARCH_POPUP_CLASS,
            SESSION_CLASS,
            "",
        ];
        let aids = [
            MESSAGE_LIST_AID,
            MESSAGE_LIST_AID,
            "aid_other",
            "current_chat_name_label",
            "",
        ];
        let names = [
            "好的",
            "好的",
            "OK",
            "",
            "文本甲",
            "文本乙",
            "   ",
            " [图片]",
        ];
        let len = rng.range(0, max_len);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let cls = classes[rng.below(classes.len())];
            let aid = aids[rng.below(aids.len())];
            let name = names[rng.below(names.len())];
            // top/left 取值范围故意收窄制造大量并列键，检验稳定排序后的 kind 顺序。
            let bounds = if rng.below(4) == 0 {
                None
            } else {
                Some(test_rect(rng.range(0, 5) as i32, rng.range(0, 8) as i32))
            };
            let depth = rng.range(0, 8);
            out.push(test_node(cls, aid, name, bounds, depth));
        }
        out
    }

    #[test]
    fn message_subtree_slice_boundaries_match_subtree_test_fixture() {
        let make_forest = || {
            vec![TreeSpec {
                id: 1,
                children: vec![
                    TreeSpec {
                        id: 2,
                        children: vec![
                            TreeSpec {
                                id: 3,
                                children: vec![TreeSpec {
                                    id: 4,
                                    children: vec![],
                                }],
                            },
                            TreeSpec {
                                id: 5,
                                children: vec![],
                            },
                        ],
                    },
                    TreeSpec {
                        id: 6,
                        children: vec![
                            TreeSpec {
                                id: 7,
                                children: vec![TreeSpec {
                                    id: 8,
                                    children: vec![],
                                }],
                            },
                            TreeSpec {
                                id: 9,
                                children: vec![],
                            },
                        ],
                    },
                    TreeSpec {
                        id: 10,
                        children: vec![TreeSpec {
                            id: 11,
                            children: vec![],
                        }],
                    },
                ],
            }]
        };

        fn find_spec(node: &TreeSpec, id: usize) -> Option<&TreeSpec> {
            if node.id == id {
                return Some(node);
            }
            node.children.iter().find_map(|c| find_spec(c, id))
        }

        fn push_raw_spec(spec: &TreeSpec, depth: usize, list_id: usize, out: &mut Vec<RawNode>) {
            let aid = if spec.id == list_id {
                MESSAGE_LIST_AID
            } else {
                "other_aid"
            };
            out.push(test_node(
                "mmui::ChatTextItemView",
                aid,
                &format!("node_{}", spec.id),
                Some(test_rect(spec.id as i32, depth as i32)),
                depth,
            ));
            for child in &spec.children {
                push_raw_spec(child, depth + 1, list_id, out);
            }
        }

        for list_id in [1usize, 2, 6, 5, 4, 999] {
            let forest = make_forest();
            let mut flat = Vec::new();
            for root in &forest {
                push_preorder(root, 0, &mut flat);
            }
            let mut raw = Vec::new();
            for root in &forest {
                push_raw_spec(root, 0, list_id, &mut raw);
            }
            let slice = message_subtree_slice(&raw);
            if let Some(spec) = find_spec(&forest[0], list_id) {
                let mut standalone = Vec::new();
                push_preorder(spec, 0, &mut standalone);
                let expected_ids: Vec<usize> =
                    standalone.iter().skip(1).map(|(_, id)| *id).collect();
                assert_eq!(
                    slice.len(),
                    expected_ids.len(),
                    "list_id={list_id} 长度不符"
                );
                for (node, expected_id) in slice.iter().zip(expected_ids.iter()) {
                    assert_eq!(node.name, format!("node_{expected_id}"));
                }
                // 同时验证返回的就是原切片对应区间的子切片（指针元素逐一相同）。
                let (start, end) = ref_message_subtree_range(&raw);
                assert_eq!(slice.len(), end - start);
                assert!(slice
                    .iter()
                    .zip(&raw[start..end])
                    .all(|(a, b)| std::ptr::eq(a, b)));
            } else {
                assert!(
                    slice.is_empty(),
                    "找不到列表时 message_subtree_slice 应为空"
                );
                assert_eq!(ref_message_subtree_range(&raw), (0, 0));
            }
        }

        // 显式覆盖边界：空输入、列表在最后且无子节点、列表后紧跟同深度兄弟、多列表取首个。
        assert!(message_subtree_slice(&[]).is_empty());
        let leaf_list = vec![test_node(INPUT_CLASS, MESSAGE_LIST_AID, "", None, 3)];
        assert!(message_subtree_slice(&leaf_list).is_empty());
        let sibling_after = vec![
            test_node(INPUT_CLASS, MESSAGE_LIST_AID, "", None, 2),
            test_node(INPUT_CLASS, "sib", "兄弟", None, 2),
            test_node(INPUT_CLASS, "child", "子", None, 3),
        ];
        assert!(message_subtree_slice(&sibling_after).is_empty());
        let first_empty_second_nonempty = vec![
            test_node(INPUT_CLASS, MESSAGE_LIST_AID, "", None, 1),
            test_node(INPUT_CLASS, "sib", "打断深度", None, 1),
            test_node(INPUT_CLASS, MESSAGE_LIST_AID, "", None, 1),
            test_node(INPUT_CLASS, "c2", "第二列表子节点", None, 2),
        ];
        assert!(message_subtree_slice(&first_empty_second_nonempty).is_empty());
    }

    #[test]
    fn count_and_visible_kinds_match_reference_50k_trees() {
        let mut rng = PerfRng(0xC047_75EC_50A0_0001);
        let targets = ["好的", "OK", "", "文本甲", "不存在的文本"];
        for case_idx in 0..50_000usize {
            let nodes = rand_raw_nodes(&mut rng, 48);
            let (start, end) = ref_message_subtree_range(&nodes);
            let slice = message_subtree_slice(&nodes);
            assert_eq!(
                slice.len(),
                end - start,
                "case {case_idx} 子树切片长度不一致"
            );
            assert!(
                slice
                    .iter()
                    .zip(&nodes[start..end])
                    .all(|(a, b)| std::ptr::eq(a, b)),
                "case {case_idx} 子树切片元素区间不一致"
            );

            let old_msgs = ref_messages_from_tree(&nodes);
            let old_kinds: Vec<MessageKind> = old_msgs.iter().map(|m| m.kind).collect();
            assert_eq!(
                visible_message_kinds(&nodes),
                old_kinds,
                "case {case_idx} status visible_messages kind 序列（含并列排序稳定性）不一致"
            );

            for target in targets {
                let old_count = old_msgs
                    .iter()
                    .filter(|item| item.kind == MessageKind::Text && item.text == target)
                    .count();
                let new_count = count_text_matches(
                    slice
                        .iter()
                        .map(|n| (n.class_name.as_str(), n.bounds.is_some(), n.name.as_str())),
                    target,
                );
                assert_eq!(
                    new_count, old_count,
                    "case {case_idx} target {target:?} 计数不一致"
                );
            }
        }
    }

    fn count_slice_legacy_style(nodes: &[RawNode], text: &str) -> usize {
        ref_messages_from_tree(nodes)
            .into_iter()
            .filter(|item| item.kind == MessageKind::Text && item.text == text)
            .count()
    }

    fn count_slice_narrow_style(nodes: &[RawNode], text: &str) -> usize {
        count_text_matches(
            message_subtree_slice(nodes)
                .iter()
                .map(|n| (n.class_name.as_str(), n.bounds.is_some(), n.name.as_str())),
            text,
        )
    }

    #[test]
    fn count_text_matches_bench_60_item_slice_50k_iters() {
        let mut nodes = vec![test_node(
            INPUT_CLASS,
            MESSAGE_LIST_AID,
            "消息列表",
            None,
            1,
        )];
        // 列表内恰好 60 项：约一半文本气泡（含重复“好的”）、不同 Chat*ItemView 与 None bounds，乱序 top/left。
        for i in 0..60usize {
            let cls = match i % 6 {
                0..=2 => "mmui::ChatTextItemView",
                3 => "mmui::ChatImageItemView",
                4 => "mmui::ChatItemView",
                _ => "mmui::ChatOtherItemView",
            };
            let name = match i % 7 {
                0 | 3 => "好的",
                1 => "OK",
                2 => "",
                _ => "另一条消息文本",
            };
            let bounds = if i % 9 == 0 {
                None
            } else {
                Some(test_rect((i % 13) as i32, ((60 - i) % 17) as i32))
            };
            let depth = 2 + (i % 3);
            nodes.push(test_node(cls, "msg_item", name, bounds, depth));
        }
        for i in 0..8 {
            nodes.push(test_node(
                "mmui::ChatTextItemView",
                "outside_list",
                "列表外同名文本",
                Some(test_rect(i, i)),
                1,
            ));
        }
        assert_eq!(message_subtree_slice(&nodes).len(), 60);
        for target in ["好的", "OK", ""] {
            assert_eq!(
                count_slice_narrow_style(&nodes, target),
                count_slice_legacy_style(&nodes, target)
            );
        }

        assert_eq!(
            count_slice_legacy_style(&nodes, "好的"),
            count_slice_narrow_style(&nodes, "好的")
        );
        for _ in 0..5_000 {
            std::hint::black_box(count_slice_legacy_style(
                std::hint::black_box(&nodes),
                "好的",
            ));
            std::hint::black_box(count_slice_narrow_style(
                std::hint::black_box(&nodes),
                "好的",
            ));
        }

        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        let mut checksum_old = 0usize;
        let mut checksum_new = 0usize;
        for _ in 0..3 {
            let t_old = Instant::now();
            let mut c_old = 0usize;
            for _ in 0..50_000 {
                c_old = c_old.wrapping_add(count_slice_legacy_style(
                    std::hint::black_box(&nodes),
                    "好的",
                ));
            }
            old_times.push(t_old.elapsed());

            let t_new = Instant::now();
            let mut c_new = 0usize;
            for _ in 0..50_000 {
                c_new = c_new.wrapping_add(count_slice_narrow_style(
                    std::hint::black_box(&nodes),
                    "好的",
                ));
            }
            new_times.push(t_new.elapsed());

            assert_eq!(c_old, c_new);
            checksum_old = checksum_old.wrapping_add(c_old);
            checksum_new = checksum_new.wrapping_add(c_new);
        }
        assert_eq!(checksum_old, checksum_new);
        assert!(checksum_old > 0);
        let (old_med, old_min) = median_min_ms(&mut old_times);
        let (new_med, new_min) = median_min_ms(&mut new_times);
        let speedup = old_med / new_med.max(1e-9);
        println!(
            "发送确认文本计数 (60 项列表切片 × 50,000 次/样本): 旧物化 Vec<UiMessage> 中位 {old_med:.3} ms (最小 {old_min:.3} ms) vs 新 count_text_matches 中位 {new_med:.3} ms (最小 {new_min:.3} ms), 加速 {speedup:.2}x"
        );
    }

    // 复刻旧 status() 中纯 Rust 后处理部分（不含 COM 会话选中态/读值/按钮使能/进程号），
    // 用于离线对拍与纯后处理新旧耗时对比。
    fn legacy_status_pure_postprocess(
        nodes: &[RawNode],
    ) -> (Option<String>, usize, bool, usize, Vec<MessageKind>, bool) {
        let title = current_title(nodes);
        let mut conversations = Vec::new();
        for (i, node) in nodes
            .iter()
            .filter(|n| n.class_name == SESSION_CLASS)
            .enumerate()
        {
            let Some(bounds) = node.bounds else {
                continue;
            };
            // 纯函数替代 CurrentIsSelected 的 COM 结果，避免测试调用哑 element。
            let selected = i % 3 == 0;
            conversations.push(parse_conversation(
                &node.name,
                &node.automation_id,
                selected,
                bounds,
            ));
        }
        conversations.sort_by_key(|item| (item.bounds.top, item.bounds.left, item.bounds.bottom));
        let selected: Vec<String> = conversations
            .iter()
            .filter(|c| c.selected)
            .map(|c| c.title.clone())
            .collect();
        let has_input = find_input(nodes).is_some();
        let visible_messages: Vec<MessageKind> = ref_messages_from_tree(nodes)
            .into_iter()
            .map(|item| item.kind)
            .collect();
        let search_popup = nodes
            .iter()
            .any(|node| node.class_name == SEARCH_POPUP_CLASS);
        (
            title,
            selected.len(),
            has_input,
            conversations.len(),
            visible_messages,
            search_popup,
        )
    }

    fn narrow_status_pure_fields(
        nodes: &[RawNode],
    ) -> (Option<String>, bool, bool, Vec<MessageKind>) {
        let (conv, popup) = title_and_popup(nodes);
        let input = find_input(nodes);
        let has_input = input.is_some();
        let kinds = visible_message_kinds(nodes);
        (conv, popup, has_input, kinds)
    }

    #[test]
    fn status_pure_postprocess_fields_match_legacy_and_bench() {
        let mut rng = PerfRng(0x57A7_0002_9A6E_0002);
        for _ in 0..3_000usize {
            let mut nodes = rand_raw_nodes(&mut rng, 64);
            // 混入带合法会话名的 SESSION_CLASS 节点，覆盖 parse_conversation 与排序路径。
            for i in 0..rng.range(0, 10) {
                nodes.push(test_node(
                    SESSION_CLASS,
                    &format!("session_item_群{i}"),
                    &format!(
                        "群{i}\n[{}条] 张三: 预览摘要\n10:0{}\n消息免打扰\n",
                        i % 9,
                        i % 10
                    ),
                    Some(test_rect(rng.range(0, 20) as i32, rng.range(0, 200) as i32)),
                    rng.range(1, 5),
                ));
            }
            let (old_title, _sel_len, old_has_input, old_vis_conv, old_kinds, old_popup_mix) =
                legacy_status_pure_postprocess(&nodes);
            let (new_conv, new_popup, new_has_input, new_kinds) = narrow_status_pure_fields(&nodes);
            assert_eq!(new_conv, old_title);
            assert_eq!(new_has_input, old_has_input);
            assert_eq!(new_kinds, old_kinds);
            let pure_popup = nodes
                .iter()
                .any(|node| node.class_name == SEARCH_POPUP_CLASS);
            assert_eq!(new_popup, pure_popup);
            assert_eq!(old_popup_mix, pure_popup);
            let expected_conv_count = nodes
                .iter()
                .filter(|n| n.class_name == SESSION_CLASS && n.bounds.is_some())
                .count();
            assert_eq!(old_vis_conv, expected_conv_count);
        }

        // 构造接近真实主窗口规模的合成快照做纯后处理计时（新旧路径均不含 COM 调用本身；
        // 新路径在线上还省掉全部会话选择/输入框/按钮/进程号 COM 调用，这里只测纯 Rust 部分）。
        let mut bench_nodes = Vec::new();
        bench_nodes.push(test_node(
            TITLE_CLASS,
            "current_chat_name_label",
            "性能测试会话",
            Some(test_rect(100, 10)),
            2,
        ));
        bench_nodes.push(test_node(
            INPUT_CLASS,
            "chat_input",
            "",
            Some(test_rect(120, 700)),
            3,
        ));
        for i in 0..80usize {
            bench_nodes.push(test_node(
                SESSION_CLASS,
                &format!("session_item_会话{i}"),
                &format!(
                    "会话{i}\n[{}条] 成员: 最后一条预览消息正文\n12:3{}\n",
                    i % 7,
                    i % 10
                ),
                Some(test_rect(0, i as i32 * 50)),
                4,
            ));
        }
        bench_nodes.push(test_node(
            INPUT_CLASS,
            MESSAGE_LIST_AID,
            "chat_message_list",
            Some(test_rect(300, 80)),
            2,
        ));
        for i in 0..200usize {
            bench_nodes.push(test_node(
                "mmui::ChatTextItemView",
                "",
                "可见消息正文样本",
                Some(test_rect((i % 5) as i32, (200 - i) as i32)),
                3,
            ));
        }

        let (bench_conv, bench_popup, _, _) = narrow_status_pure_fields(&bench_nodes);
        let (old_conv, _, _, _, _, old_popup_mix) = legacy_status_pure_postprocess(&bench_nodes);
        assert_eq!(bench_conv, old_conv);
        assert_eq!(old_popup_mix, bench_popup);
        assert!(!bench_popup);
        assert_eq!(bench_conv.is_some(), old_conv.is_some());

        for _ in 0..200 {
            std::hint::black_box(legacy_status_pure_postprocess(std::hint::black_box(
                &bench_nodes,
            )));
            std::hint::black_box(title_and_popup(std::hint::black_box(&bench_nodes)));
        }

        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        for _ in 0..5 {
            let t_old = Instant::now();
            for _ in 0..2_000 {
                let r = legacy_status_pure_postprocess(std::hint::black_box(&bench_nodes));
                std::hint::black_box(&r);
            }
            old_times.push(t_old.elapsed());

            let t_new = Instant::now();
            for _ in 0..2_000 {
                let r = title_and_popup(std::hint::black_box(&bench_nodes));
                std::hint::black_box(&r);
            }
            new_times.push(t_new.elapsed());
        }
        let (old_med, old_min) = median_min_ms(&mut old_times);
        let (new_med, new_min) = median_min_ms(&mut new_times);
        let speedup = old_med / new_med.max(1e-9);
        println!(
            "open_chat 轮询纯后处理 (不含 COM 调用本身): 旧全量 status 后处理中位 {old_med:.3} ms (最小 {old_min:.3} ms) vs 新 title_and_popup 窄读中位 {new_med:.3} ms (最小 {new_min:.3} ms), 纯后处理加速 {speedup:.2}x"
        );
    }
}
