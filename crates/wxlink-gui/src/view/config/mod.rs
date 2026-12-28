//! 图形化配置编辑界面。
//!
//! # 为什么不是「一个巨大的 TOML 文本框」
//!
//! 手改 TOML 的问题是**写错了不知道**：少一个引号、把 targets 写成字符串
//! 而不是数组、`reply_in_grup` 拼错一个字母 —— 这些在保存之前都看不出来，
//! 保存之后 bot 起不来，用户只能去翻日志。
//!
//! 所以要的是「表单」：字段是控件，类型由控件保证，改完立刻能校验。
//!
//! # 但原始 TOML 也必须能看能改
//!
//! 表单覆盖不了所有情况（用户想加注释、想用未来版本的新字段）。
//! 所以提供两个标签页：**表单** 和 **原文**，共享同一份文本。
//! 在原文页改完切回表单页会重新解析；反过来把表单投影回原文时保留注释。
//!
//! # 校验为什么要 debounce
//!
//! `config_set {save:false}` 是往 engine 发一次管道请求。用户打字时
//! 每个字符都发一次的话，一秒能发十几次，engine 那边还要跑完整的
//! `BotConfig::parse`（含结构检查），纯属浪费。
//!
//! 这里用「停止输入 400ms 后才校验」的经典 debounce。400ms 的依据：
//! 正常打字间隔 100~200ms，400ms 不会在词中间触发；而人感觉到「立刻」
//! 的阈值大约是 300ms 以内加上往返，够用。

mod access;
pub mod model;

use std::time::Duration;

use eframe::egui;

use crate::state::{ConfigState, ConfigTab};
use crate::theme;
use model::{ConfigForm, FallbackModelForm, LlmForm, PersonaPresetForm, Rule};

impl crate::brand_icon::Icon256Source for egui::IconData {
    fn shared_icon_256() -> std::sync::Arc<Self> {
        static ICON: std::sync::OnceLock<std::sync::Arc<egui::IconData>> =
            std::sync::OnceLock::new();
        std::sync::Arc::clone(ICON.get_or_init(|| {
            std::sync::Arc::new(egui::IconData {
                rgba: crate::brand_icon::render_rgba(256),
                width: 256,
                height: 256,
            })
        }))
    }
}

/// 停止输入多久后自动校验。
/// 「微信本体增强」内嵌面板引用集合（避免给 `show`/`body`/`right_pane_ui` 追加过多参数触发 clippy::too_many_arguments）。
pub struct WeChatEnhanceRefs<'a> {
    pub recall_state: &'a mut crate::state::RecallSettingsState,
    pub current_wxid: Option<&'a str>,
    pub recall_out: &'a mut Option<crate::view::recall_settings::RecallAction>,
}

/// 「访问控制」分类面板引用集合（与 `WeChatEnhanceRefs` 一样单独打包，避免 `show` 参数超上限）。
pub struct AccessControlRefs<'a> {
    pub state: &'a mut crate::state::access_control::AccessControlState,
    pub access_out: &'a mut Option<crate::state::access_control::AccessAction>,
    /// 纯离线模式：只允许本地访问控制页，其余依赖 bot-config 的分类给提示而不画可写表单。
    pub offline: bool,
}

const VALIDATE_DEBOUNCE: Duration = Duration::from_millis(400);

/// 表单行左侧标签列统一宽度（与 `theme::field_row` 默认推荐值一致）。
const LABEL_W: f32 = 112.0;

/// 表单页的二级分区：常规 bot 五组 + 末尾两个独立分类（微信本体增强、访问控制）。
///
/// 选中状态存于 [`ConfigState::form_section`] 而非 `ConfigForm`，这样切换
/// 「表单 / 原文」重新解析配置时不会把用户正在看的分区跳回第一个。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormSection {
    /// 基础与白名单
    #[default]
    Basic,
    /// 群聊与插话
    GroupChat,
    /// 模型与生成
    Model,
    /// 人设与分段
    Persona,
    /// 规则与安全
    RulesSafety,
    /// 微信本体增强（本体增强绘制 + 防撤回通道设置归入此下）
    WeChatEnhance,
    /// 访问控制（独立 access-policy.toml，不进 bot-config）
    AccessControl,
}

impl FormSection {
    /// 给左栏分类列表用的 `(枚举, 中文标签)` 表（追加在最后，保持前 5 组下标不变）。
    pub const TABS: [(Self, &'static str); 7] = [
        (Self::Basic, Self::Basic.label()),
        (Self::GroupChat, Self::GroupChat.label()),
        (Self::Model, Self::Model.label()),
        (Self::Persona, Self::Persona.label()),
        (Self::RulesSafety, Self::RulesSafety.label()),
        (Self::WeChatEnhance, Self::WeChatEnhance.label()),
        (Self::AccessControl, Self::AccessControl.label()),
    ];

    /// 分区中文标题。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "基础与白名单",
            Self::GroupChat => "群聊与插话",
            Self::Model => "模型与生成",
            Self::Persona => "人设与分段",
            Self::RulesSafety => "规则与安全",
            Self::WeChatEnhance => "微信本体增强",
            Self::AccessControl => "访问控制",
        }
    }

    /// 分区下标（用于 `push_id` 隔离不同分区的控件焦点状态与滚动位置记忆）。
    pub fn index(self) -> usize {
        match self {
            Self::Basic => 0,
            Self::GroupChat => 1,
            Self::Model => 2,
            Self::Persona => 3,
            Self::RulesSafety => 4,
            Self::WeChatEnhance => 5,
            Self::AccessControl => 6,
        }
    }

    /// 左栏/右栏顶部副标题说明。
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Basic => "会话范围、白名单、草稿模式与兜底回复",
            Self::GroupChat => "群聊回复条件、主动插话看气氛规则",
            Self::Model => "LLM 接口、备选模型、配额与多模态",
            Self::Persona => "人设提示词、预设与分段拟真发送",
            Self::RulesSafety => "关键词/正则规则、指令与内容安全",
            Self::WeChatEnhance => "本体界面绘制（秒数 / wxid / 群身份）与防撤回双通道设置",
            Self::AccessControl => "按调用主体（CLI / AI·MCP / GUI / 其它）分别控制读取、导出、发送与改策略权限，独立于 bot-config",
        }
    }

    /// 关键词匹配用的额外别名（小写英文或中文片段），让「llm」「白名单」「防撤回」「群管理员」等词都能命中。
    ///
    /// 注意：这里不能放「白名单」三个字——左栏搜「白名单」的既有约定是只命中「基础与白名单」；
    /// 也不放「群聊」，保持搜「群聊」只命中「群聊与插话」。
    pub const fn keywords(self) -> &'static str {
        match self {
            Self::Basic => "基础 白名单 targets allow 会话 草稿 兜底 resident 注入 whitelist basic",
            Self::GroupChat => "群聊 插话 气氛 艾特 at group active chat",
            Self::Model => "模型 llm api base_url key 余额 配额 多模态 图片 智能体 agent 工具 心情 记忆 model token tool",
            Self::Persona => "人设 prompt 提示词 分段 气泡 persona 心情",
            Self::RulesSafety => "规则 安全 正则 关键词 过滤 指令 屏蔽 rule safety regex",
            Self::WeChatEnhance => "微信本体增强 本体增强 增强 绘制 叠加 时间 秒数 wxid 群主 群管理员 管理员 身份 标签 防撤回 撤回 通道1 通道2 留档 心跳自卸 recall enhance overlay drawing admin",
            Self::AccessControl => "访问控制 权限 mcp ai权限 导出权限 策略 审计 access 读取权限 发送权限 change_policy 防提权",
        }
    }

    fn matches_keyword(self, kw: &str) -> bool {
        let hay = format!(
            "{} {} {} {}",
            self.label(),
            self.subtitle(),
            self.keywords(),
            self.label().replace(' ', "")
        );
        hay.to_lowercase().contains(kw)
    }
}

/// 按左栏关键词过滤常规配置分区；空白关键词返回全部 7 组（保持 `TABS` 顺序）。
pub fn filter_form_sections(filter: &str) -> Vec<FormSection> {
    let kw = filter.trim().to_lowercase();
    if kw.is_empty() {
        return FormSection::TABS.iter().map(|(s, _)| *s).collect();
    }
    FormSection::TABS
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| {
            s.matches_keyword(&kw) || kw.split_whitespace().all(|part| s.matches_keyword(part))
        })
        .collect()
}

/// 筛选后决定实际显示的分区：当前分区被筛掉时自动跳到首个匹配项；筛选为空或无匹配时保持原选择。
pub fn resolve_section(current: FormSection, filter: &str) -> FormSection {
    if filter.trim().is_empty() {
        return current;
    }
    let filtered = filter_form_sections(filter);
    if filtered.contains(&current) {
        current
    } else {
        filtered.first().copied().unwrap_or(current)
    }
}

/// 配置面板要触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigAction {
    /// 重新从 engine 拉一次配置（用户点了「重新加载」）。
    Reload,
    /// 校验当前文本（save=false，不落盘）。
    Validate { text: String },
    /// 保存（save=true）。只有校验通过的文本才允许走到这里。
    Save { text: String },
    /// 关掉配置窗口。
    Close,
    /// 打开联系人选择器往某个字段里加人。
    ///
    /// `field` 是 "targets" 或 "allow" —— 视图不直接改表单，
    /// 只告诉 app「用户要往哪个字段加」。
    OpenPicker { field: &'static str },
    /// 拉取模型目录（不注入微信、不耗 token）。
    FetchModels { base_url: String, api_key: String },
    /// 查询模型账户余额（`/user/balance`）。
    QueryBalance { base_url: String, api_key: String },
    /// 打开顶栏「引擎与读取控制」面板（常驻注入与注入方式已迁移至此）。
    OpenEnginePanel,
}

/// 常规配置独立原生窗口标题（也是自动化 `PrintWindow` 截图定位依据）。
pub const CONFIG_WINDOW_TITLE: &str = "WxLink 配置";

fn config_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("wxlink-config-native-viewport")
}

/// 把键盘/前台焦点切回常规配置独立原生窗口（例如在主窗口上的联系人选择器选完人之后）。
pub fn focus_viewport(ctx: &egui::Context) {
    ctx.send_viewport_cmd_to(config_viewport_id(), egui::ViewportCommand::Focus);
}

/// 画配置独立原生 OS 窗口（可拖出主窗口、有系统标题栏与任务栏图标、不被主窗口边缘裁切）。
///
/// 用 `show_viewport_immediate`：eframe 会在本回调内同步创建/更新子视口窗口并跑一帧 UI，
/// 关掉 `state.open` 或点系统 X（`close_requested`）都会发 `ViewportCommand::Close` 立即销毁窗口。
pub fn show(
    ctx: &egui::Context,
    state: &mut ConfigState,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    billing: &serde_json::Value,
    enhance_refs: &mut WeChatEnhanceRefs<'_>,
    access_refs: &mut AccessControlRefs<'_>,
) -> Option<ConfigAction> {
    if !state.open {
        return None;
    }

    let mut action = None;
    let mut close_requested = false;
    let icon: std::sync::Arc<egui::IconData> = crate::brand_icon::icon_256();
    let builder = egui::ViewportBuilder::default()
        .with_title(CONFIG_WINDOW_TITLE)
        .with_decorations(true)
        .with_resizable(true)
        .with_inner_size([1060.0, 780.0])
        .with_min_inner_size([780.0, 540.0])
        .with_taskbar(true)
        .with_icon(icon);

    ctx.show_viewport_immediate(config_viewport_id(), builder, |ui, _class| {
        close_requested = ui.input(|i| i.viewport().close_requested());
        ui.painter().rect_filled(ui.max_rect(), 0.0, theme::BG_APP);
        egui::Frame::new()
            .fill(theme::BG_APP)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.take_available_space();
                action = body(
                    ui,
                    state,
                    sessions,
                    known_names,
                    billing,
                    (enhance_refs, access_refs),
                );
            });
        if close_requested || action == Some(ConfigAction::Close) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    });

    if close_requested {
        Some(ConfigAction::Close)
    } else {
        action
    }
}

const SIDEBAR_W: f32 = 216.0;
const FOOTER_H: f32 = 46.0;

fn body(
    ui: &mut egui::Ui,
    state: &mut ConfigState,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    billing: &serde_json::Value,
    extra: (&mut WeChatEnhanceRefs<'_>, &mut AccessControlRefs<'_>),
) -> Option<ConfigAction> {
    let (enhance_refs, access_refs) = extra;
    let mut action = None;
    let outer_h = ui.available_height().max(260.0);
    let outer_w = ui.available_width();

    ui.spacing_mut().item_spacing.x = 12.0;
    ui.horizontal(|ui| {
        ui.set_min_height(outer_h.min(ui.available_height()));
        let left_w = SIDEBAR_W.min((outer_w * 0.32).max(156.0));
        ui.allocate_ui_with_layout(
            egui::vec2(left_w, outer_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| sidebar_ui(ui, state, &mut action),
        );
        let right_w = (outer_w - left_w - 14.0)
            .max(200.0)
            .min(ui.available_width());
        ui.allocate_ui_with_layout(
            egui::vec2(right_w, outer_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                right_pane_ui(
                    ui,
                    state,
                    sessions,
                    known_names,
                    billing,
                    &mut action,
                    (enhance_refs, access_refs),
                )
            },
        );
    });

    action
}

fn sidebar_ui(ui: &mut egui::Ui, state: &mut ConfigState, _action: &mut Option<ConfigAction>) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(10, 10))
        .show(ui, |ui| {
            ui.take_available_width();
            ui.label(theme::section_title("常规配置"));
            ui.label(theme::caption("按分类筛选，点击切换右侧表单"));
            ui.add_space(8.0);

            ui.add(
                egui::TextEdit::singleline(&mut state.sidebar_filter)
                    .hint_text("筛选分类（如 群聊/模型）")
                    .desired_width(f32::INFINITY),
            );
            if !state.sidebar_filter.is_empty() && theme::small_btn(ui, "清除筛选", true).clicked()
            {
                state.sidebar_filter.clear();
            }
            ui.add_space(8.0);

            let filtered = filter_form_sections(&state.sidebar_filter);
            let resolved = resolve_section(state.form_section, &state.sidebar_filter);
            state.form_section = resolved;
            if state.form_section == FormSection::WeChatEnhance {
                state.wechat_enhance_sub =
                    crate::state::recall_settings::resolve_wechat_enhance_sub(
                        state.wechat_enhance_sub,
                        &state.sidebar_filter,
                    );
            }

            ui.label(theme::caption(format!(
                "匹配分类 {} / {}",
                filtered.len(),
                FormSection::TABS.len()
            )));
            ui.add_space(4.0);

            if filtered.is_empty() {
                ui.label(theme::caption("没有匹配的分类，换个关键词试试"));
            }
            for sec in &filtered {
                let selected = *sec == state.form_section;
                let fill = if selected {
                    theme::ACCENT_BG
                } else {
                    theme::BG_SURFACE
                };
                let stroke = if selected {
                    egui::Stroke::new(1.0, theme::ACCENT_BORDER)
                } else {
                    egui::Stroke::new(1.0, theme::BORDER)
                };
                let fg = if selected {
                    theme::ACCENT_TEXT
                } else {
                    theme::TEXT
                };
                let btn = egui::Button::new(egui::RichText::new(sec.label()).size(13.0).color(fg))
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(7.0)
                    .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui.add(btn).on_hover_text(sec.subtitle()).clicked() {
                    state.form_section = *sec;
                }
                ui.add_space(5.0);
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            if theme::small_btn(ui, "微信本体增强 / 防撤回", true)
                .on_hover_text(
                    "切换到「微信本体增强」分类：本体增强绘制、防撤回通道1 / 通道2 与留档记录",
                )
                .clicked()
            {
                state.form_section = FormSection::WeChatEnhance;
                state.sidebar_filter.clear();
            }
        });
}

fn right_pane_ui(
    ui: &mut egui::Ui,
    state: &mut ConfigState,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    billing: &serde_json::Value,
    action: &mut Option<ConfigAction>,
    extra: (&mut WeChatEnhanceRefs<'_>, &mut AccessControlRefs<'_>),
) {
    let (enhance_refs, access_refs) = extra;
    if state.form_section == FormSection::AccessControl {
        // 访问控制读写独立 access-policy.toml，不走 bot-config 的表单/原文/保存栏。
        access::access_control_pane_ui(ui, &mut *access_refs.state, &mut *access_refs.access_out);
        return;
    }
    if access_refs.offline {
        // 纯离线模式没有 engine 可托管 bot-config 校验/热重载，只开放本地访问控制页。
        theme::card(ui, |ui| {
            ui.label(theme::section_title("纯离线模式：仅开放访问控制"));
            ui.label(theme::caption(
                "bot-config 与微信本体增强需要连接 engine 才能校验和热生效；访问控制策略可直接在本机读写，不连接 engine。",
            ));
            ui.add_space(6.0);
            if theme::primary_button(ui, "打开「访问控制」", true).clicked() {
                state.form_section = FormSection::AccessControl;
            }
        });
        return;
    }
    if state.form_section == FormSection::WeChatEnhance {
        // 微信本体增强分组：不走 bot-config.toml 的表单/原文/保存栏，直接嵌防撤回与绘制完整面板。
        crate::view::recall_settings::wechat_enhance_pane_ui(
            ui,
            &mut *enhance_refs.recall_state,
            &mut state.wechat_enhance_sub,
            sessions,
            enhance_refs.current_wxid,
            &mut *enhance_refs.recall_out,
        );
        return;
    }
    // ─── 顶部路径条 ───
    egui::Frame::new()
        .fill(theme::BG_SUBTLE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 26.0;
                ui.label(theme::bold("配置文件", 12.5).color(theme::TEXT_SECONDARY));
                if state.path.is_empty() {
                    ui.label(theme::caption("（未知）"));
                } else {
                    let path_w = (ui.available_width() - 96.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(path_w, 24.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&state.path)
                                        .monospace()
                                        .size(12.0)
                                        .color(theme::TEXT),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&state.path);
                        },
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::small_btn(ui, "重新加载", !state.saving)
                        .on_hover_text("从 engine 重新读取配置文件")
                        .clicked()
                    {
                        *action = Some(ConfigAction::Reload);
                    }
                });
            });
        });
    ui.add_space(6.0);

    if let Some(msg) = &state.conflict {
        egui::Frame::new()
            .fill(theme::BAD_BG)
            .stroke(egui::Stroke::new(1.0, theme::BAD_BORDER))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.add(
                    egui::Label::new(theme::bold(msg.as_str(), 12.5).color(theme::BAD_TEXT)).wrap(),
                );
                if ui
                    .add(egui::Button::new("重新加载最新配置（覆盖当前编辑区）"))
                    .on_hover_text("放弃当前编辑区的未保存文本，从 engine 重新拉取最新版本")
                    .clicked()
                {
                    *action = Some(ConfigAction::Reload);
                }
            });
        ui.add_space(6.0);
    }

    hints(ui, state);

    // ─── 当前分类标题 + 表单/原文切换 + 状态胶囊 ───
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        match state.tab {
            ConfigTab::Form => {
                ui.label(theme::section_title(state.form_section.label()));
                ui.label(theme::caption(state.form_section.subtitle()));
            }
            ConfigTab::Raw => {
                ui.label(theme::section_title("原文编辑（TOML）"));
                ui.label(theme::caption("保留注释与排版；切回表单会重新解析"));
            }
        }
        let mut cur = state.tab;
        if theme::segmented(
            ui,
            &mut cur,
            &[(ConfigTab::Form, "表单"), (ConfigTab::Raw, "原文")],
        ) {
            switch_tab(state, cur);
        }

        if state.dirty {
            theme::pill(
                ui,
                "有未保存的改动",
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            );
        } else {
            theme::pill(
                ui,
                "已同步",
                theme::TEXT_MUTED,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        }
        if !state.loading
            && state.valid
            && state.server_error.is_none()
            && state.problems.is_empty()
        {
            theme::pill(
                ui,
                "配置有效",
                theme::OK_TEXT,
                theme::OK_BG,
                theme::OK_BORDER,
            );
        }
        if state.loading || state.saving {
            theme::pill(
                ui,
                if state.saving {
                    "保存中…"
                } else {
                    "加载中…"
                },
                theme::TEXT_SECONDARY,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        }
    });
    ui.separator();

    // ─── 内容区（预留底部固定保存栏高度，保证「保存/关闭」永不被挤出窗口）───
    let mut edited = false;
    let max_scroll_h = (ui.available_height() - FOOTER_H - 10.0).max(120.0);
    let scroll = egui::ScrollArea::vertical()
        .id_salt(match state.tab {
            ConfigTab::Form => format!("config-section-scroll-{}", state.form_section.index()),
            ConfigTab::Raw => "config-raw-scroll".to_string(),
        })
        .auto_shrink([false, false])
        .max_height(max_scroll_h);

    scroll.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        match state.tab {
            ConfigTab::Form => {
                let panel_refs = BillingPanelRefs {
                    billing,
                    models_query: &state.models_query,
                    balance_query: &state.balance_query,
                };
                if let Some(a) = form_section_body(
                    ui,
                    &mut state.form,
                    &mut state.show_api_key,
                    state.form_section,
                    sessions,
                    known_names,
                    panel_refs,
                ) {
                    match a {
                        FormAction::Changed => edited = true,
                        FormAction::OpenEnginePanel => {
                            *action = Some(ConfigAction::OpenEnginePanel);
                        }
                        FormAction::OpenPicker { field } => {
                            *action = Some(ConfigAction::OpenPicker { field });
                        }
                        FormAction::FetchModels => {
                            let (u, k) = state
                                .form
                                .llm
                                .as_ref()
                                .map(|l| (l.base_url.clone(), l.api_key.clone()))
                                .unwrap_or_default();
                            *action = Some(ConfigAction::FetchModels {
                                base_url: u,
                                api_key: k,
                            });
                        }
                        FormAction::QueryBalance => {
                            let (u, k) = state
                                .form
                                .llm
                                .as_ref()
                                .map(|l| (l.base_url.clone(), l.api_key.clone()))
                                .unwrap_or_default();
                            *action = Some(ConfigAction::QueryBalance {
                                base_url: u,
                                api_key: k,
                            });
                        }
                    }
                }
            }
            ConfigTab::Raw => edited |= raw_ui(ui, state),
        }
    });

    if edited {
        state.mark_edited();
        match state.tab {
            ConfigTab::Form => match model::apply(&state.form, &state.text) {
                Ok(next) => {
                    state.text = next;
                    state.apply_error = None;
                }
                Err(e) => state.apply_error = Some(e),
            },
            ConfigTab::Raw => match model::from_toml(&state.text) {
                Ok(f) => {
                    state.form = f;
                    state.parse_error = None;
                    state.apply_error = None;
                }
                Err(e) => state.parse_error = Some(e),
            },
        }
    }

    ui.add_space(6.0);
    ui.separator();

    // ─── 底部固定按钮栏 ───
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let can_save = state.can_save() && !state.saving;
        if theme::primary_button(ui, "保存", can_save)
            .on_hover_text(if can_save {
                "写回文件并让 engine 立即热重载（Ctrl+S）"
            } else if state.dirty {
                "配置还有问题，未保存"
            } else {
                "没有改动"
            })
            .clicked()
        {
            *action = Some(ConfigAction::Save {
                text: state.text.clone(),
            });
        }

        if ui
            .add_enabled(state.dirty && !state.saving, egui::Button::new("放弃改动"))
            .on_hover_text("重新从 engine 读一份，丢掉当前编辑")
            .clicked()
        {
            *action = Some(ConfigAction::Reload);
        }

        if ui
            .add_enabled(
                !state.saving && !state.validating,
                egui::Button::new("立即校验"),
            )
            .clicked()
        {
            *action = Some(ConfigAction::Validate {
                text: state.text.clone(),
            });
        }

        ui.label(theme::caption("Ctrl+S 快速保存"));

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("关闭").clicked() {
                *action = Some(ConfigAction::Close);
            }
        });
    });

    // ─── 快捷键：Ctrl+S 立即保存（需满足全部保存门禁）───
    if action.is_none()
        && state.can_save()
        && !state.saving
        && ui.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.command)
    {
        *action = Some(ConfigAction::Save {
            text: state.text.clone(),
        });
    }

    // debounce：改动后停手 400ms 才发校验请求
    if state.dirty && action.is_none() && !state.validating {
        match state.last_edit_at {
            Some(at) if at.elapsed() >= VALIDATE_DEBOUNCE => {
                if state.needs_validate() {
                    *action = Some(ConfigAction::Validate {
                        text: state.text.clone(),
                    });
                }
            }
            Some(_) => {
                ui.ctx().request_repaint_after(VALIDATE_DEBOUNCE);
            }
            None => {}
        }
    }
}

/// 顶部的错误提示列表（逐条竖排放在浅红卡片里，不把多条问题横向挤成一行）。
fn hints(ui: &mut egui::Ui, state: &ConfigState) {
    // 与原逻辑一致：本地语法错误即使正在加载也照常显示，不被 loading 分支吞掉。
    let mut lines: Vec<String> = Vec::new();
    if let Some(err) = &state.apply_error {
        lines.push(format!("原文语法有问题，改动暂时无法合并：{err}"));
    }
    if let Some(err) = &state.parse_error {
        lines.push(format!("TOML 解析失败：{err}"));
    }

    if !lines.is_empty() {
        draw_error_box(ui, &lines);
    }

    // bot 严格语义校验未过（如 targets 为空）：格式仍可保存，用温和黄框提示「能存但起不来」。
    if state.bot_valid == Some(false) {
        let detail = if state.bot_problems.is_empty() {
            "未满足自动回复启动条件".to_string()
        } else {
            state
                .bot_problems
                .iter()
                .take(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("；")
        };
        egui::Frame::new()
            .fill(theme::WARN_BG)
            .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "bot 暂时无法启动：{detail}（配置格式正确可保存）"
                        ))
                        .size(12.0)
                        .color(theme::WARN_TEXT),
                    )
                    .wrap(),
                );
            });
        ui.add_space(6.0);
    }

    if state.loading {
        ui.label(theme::caption("正在读取配置…"));
        return;
    }

    if state.server_error.is_some() || !state.problems.is_empty() {
        let mut server_lines: Vec<String> =
            state.problems.iter().map(|p| format!("• {p}")).collect();
        if let Some(e) = &state.server_error {
            server_lines.push(format!("• {e}"));
        }
        draw_error_box(ui, &server_lines);
    }
}

fn draw_error_box(ui: &mut egui::Ui, lines: &[String]) {
    egui::Frame::new()
        .fill(theme::BAD_BG)
        .stroke(egui::Stroke::new(1.0, theme::BAD_BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            for line in lines {
                ui.add(
                    egui::Label::new(egui::RichText::new(line).size(12.0).color(theme::BAD_TEXT))
                        .wrap(),
                );
            }
        });
    ui.add_space(6.0);
}

fn switch_tab(state: &mut ConfigState, tab: ConfigTab) {
    if state.tab == tab {
        return;
    }
    // 切到表单页前，先把原文重新解析一遍 —— 用户可能刚在原文页改过
    if tab == ConfigTab::Form {
        if let Ok(f) = model::from_toml(&state.text) {
            state.form = f;
            state.parse_error = None;
            state.apply_error = None;
        }
    }
    state.tab = tab;
}

// ───────────── 表单页 ─────────────

/// 表单里可能发生的动作。
///
/// # 为什么要区分「改了」和「要开选择器」
///
/// 前者意味着要把表单投影回 TOML 文本，后者只是打开一个浮层 ——
/// 两件事的后续处理完全不同。用一个 bool 表达不了。
enum FormAction {
    FetchModels,
    QueryBalance,
    Changed,
    OpenPicker { field: &'static str },
    OpenEnginePanel,
}

fn resolve_name<'a>(
    wxid: &str,
    sessions: &'a [crate::dto::SessionItem],
    known_names: &'a std::collections::HashMap<String, String>,
) -> Option<&'a str> {
    let key = wxid.trim();
    if key.is_empty() {
        return None;
    }
    sessions
        .iter()
        .find(|s| s.username == key)
        .map(|s| s.title())
        .filter(|n| !n.is_empty() && *n != key)
        .or_else(|| {
            known_names
                .get(key)
                .map(|s| s.as_str())
                .filter(|n| !n.is_empty() && *n != key)
        })
}

/// 分组卡片：标题 + 弱色说明 + 细分隔线 + 内容区，卡片之间统一留白。
fn section_card(ui: &mut egui::Ui, title: &str, hint: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(theme::bold(title, 14.5).color(theme::TEXT));
                ui.add(egui::Label::new(theme::caption(hint)).wrap());
            });
            ui.separator();
            add(ui);
        });
    ui.add_space(10.0);
}

/// 计费面板只读的引擎侧数据引用（避免同时持有 `&ConfigState` 与 `&mut ConfigForm` 冲突）。
#[derive(Clone, Copy)]
struct BillingPanelRefs<'a> {
    billing: &'a serde_json::Value,
    models_query: &'a crate::state::ModelsQueryState,
    balance_query: &'a crate::state::BalanceQueryState,
}

fn form_section_body(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    show_api_key: &mut bool,
    section: FormSection,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    panel_refs: BillingPanelRefs<'_>,
) -> Option<FormAction> {
    let mut changed = false;
    let mut picker_field: Option<&'static str> = None;
    let mut open_engine_panel = false;
    let mut panel_action: Option<FormAction> = None;

    // 截图验证用：只看计费表单两卡 / 只看费用台账卡（保持最前优先返回）。
    #[cfg(feature = "screenshot")]
    if let Ok(bmode) = std::env::var("WXLINK_GUI_DEMO_BILLING_ONLY") {
        match bmode.as_str() {
            "ledger" => billing_ledger_card_ui(ui, panel_refs.billing),
            "catalog" | "models_err" => {
                billing_form_cards_ui(ui, form, panel_refs, &mut changed, &mut panel_action, 2)
            }
            _ => billing_form_cards_ui(ui, form, panel_refs, &mut changed, &mut panel_action, 1),
        }
        return panel_action;
    }
    // 截图验证用：只看主动插话卡及与群聊开关的联动提示横幅。
    #[cfg(feature = "screenshot")]
    if let Ok(mode) = std::env::var("WXLINK_GUI_DEMO_ACTIVE_REPLY_ONLY") {
        form.reply_in_group = true;
        form.reply_in_group_only_at = mode == "only_at";
        form.active_reply.enable = true;
        active_reply_card_ui(ui, form, &mut changed);
        return changed.then_some(FormAction::Changed);
    }
    // 截图验证用：只看多模态卡（保持在二级分区之前优先返回，不影响其它截图开关）。
    #[cfg(feature = "screenshot")]
    if std::env::var("WXLINK_GUI_DEMO_MM_ONLY").is_ok() {
        let mut c = false;
        section_card(
            ui,
            "多模态图片理解",
            "让 bot 看懂对方发来的微信图片（只读解密本地图片到内存，绝不注入；需要支持图片输入的视觉模型）。",
            |ui| {
                c = multimodal_ui(ui, &mut form.multimodal);
            },
        );
        return c.then_some(FormAction::Changed);
    }

    // 截图验证用：只看 LLM 段（保持在二级分区之前优先返回，旧截图脚本行为不变）。
    #[cfg(feature = "screenshot")]
    if std::env::var("WXLINK_GUI_DEMO_LLM_ONLY").is_ok() {
        if std::env::var("WXLINK_GUI_DEMO_QUOTA_ONLY").is_ok() {
            return match form.llm.as_mut() {
                Some(f) => {
                    section_card(
                        ui,
                        "调用配额",
                        "防止账单失控。默认就是启用的 —— 等账单出来再限制就晚了。",
                        |ui| {
                            changed |= quota_ui(ui, f);
                        },
                    );
                    changed.then_some(FormAction::Changed)
                }
                None => None,
            };
        }
        let mut c = false;
        section_card(
            ui,
            "智能回复（LLM）",
            "规则没命中时交给模型。关掉就是纯规则模式，0 成本。",
            |ui| {
                c |= llm_ui(ui, &mut form.llm, show_api_key);
                if let Some(f) = form.llm.as_mut() {
                    ui.separator();
                    c |= persona_prompts_ui(ui, &mut f.system_prompt, &mut f.persona_extra);
                }
            },
        );
        return c.then_some(FormAction::Changed);
    }

    // 分类选择已移到独立窗口左侧栏（替代旧版顶部横向 segmented 条，不再受右栏宽度挤压）。
    // 按分区隔离 egui Id：各分区里的列表行位置相近，不隔离时切分区可能把上一分区的焦点带到新分区同名行。
    let _ = ui.push_id(section.index(), |ui| match section {
        FormSection::Basic => basic_section_ui(
            ui,
            form,
            sessions,
            known_names,
            &mut changed,
            &mut picker_field,
            &mut open_engine_panel,
        ),
        FormSection::GroupChat => {
            group_chat_section_ui(ui, form, sessions, known_names, &mut changed);
        }
        FormSection::Model => {
            model_section_ui(
                ui,
                form,
                show_api_key,
                panel_refs,
                &mut changed,
                &mut panel_action,
            );
        }
        FormSection::Persona => persona_section_ui(ui, form, &mut changed),
        FormSection::RulesSafety => {
            rules_safety_section_ui(ui, form, sessions, known_names, &mut changed);
        }
        FormSection::WeChatEnhance | FormSection::AccessControl => {}
    });

    if let Some(a) = panel_action {
        return Some(a);
    }
    if open_engine_panel {
        return Some(FormAction::OpenEnginePanel);
    }
    if let Some(field) = picker_field {
        return Some(FormAction::OpenPicker { field });
    }
    changed.then_some(FormAction::Changed)
}

/// 二级分区 1：基础与白名单（会话、白名单、草稿模式、接管、忽略、兜底、常驻注入）。
fn basic_section_ui(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    changed: &mut bool,
    picker_field: &mut Option<&'static str>,
    open_engine_panel: &mut bool,
) {
    section_card(
        ui,
        "会话与白名单",
        "决定 bot 盯哪些会话、能发给谁。两处都是空的等于 bot 完全不工作。",
        |ui| {
            let (c_targets, p_targets) = people_list_ui(
                ui,
                "监控会话",
                "bot 只处理这些人/群的消息",
                &mut form.targets,
                Some("targets"),
                sessions,
                known_names,
            );
            *changed |= c_targets;
            *picker_field = p_targets.or(*picker_field);

            ui.add_space(6.0);
            ui.separator();

            let (c_allow, p_allow) = people_list_ui(
                ui,
                "发送白名单",
                "只有这些人能收到 bot 的消息（空 = 谁都不发）",
                &mut form.allow,
                Some("allow"),
                sessions,
                known_names,
            );
            *changed |= c_allow;
            *picker_field = p_allow.or(*picker_field);

            if form.allow.is_empty() {
                theme::banner(ui, theme::BannerKind::Error, |ui| {
                    ui.label(
                        egui::RichText::new("白名单是空的 —— 自动回复即使运行也发不出任何消息")
                            .size(12.0),
                    );
                });
            }

            theme::field_row(ui, "人工接管（秒）", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut form.human_takeover_secs)
                            .range(0..=86400)
                            .clamp_existing_to_range(false),
                    )
                    .on_hover_text(
                        "你在微信亲自发言后，自动暂停该会话 bot 回复指定秒数（0 = 不自动暂停）",
                    )
                    .changed();
            });

            // 草稿模式优先级高于顶栏 live/dry-run（GUI-PROTOCOL），只给顶栏切换会让用户误以为已切到直接发送。
            *changed |= ui
                .checkbox(
                    &mut form.draft_mode,
                    "草稿模式（先审后发：回复进待审批队列，批准后才发出）",
                )
                .on_hover_text("对应配置顶层 draft_mode。开启后即使顶栏切到 live，也照样先存草稿。")
                .changed();
            if form.draft_mode {
                theme::banner(ui, theme::BannerKind::Warn, |ui| {
                    ui.add(egui::Label::new("当前已开启草稿模式：生成的回复会先停在「待审批」队列，不会直接发到微信。想自动直接发出，取消勾选上方「草稿模式」再点「保存」（保存即热重载生效）。").wrap());
                });
            } else {
                ui.add(egui::Label::new(theme::caption("关闭草稿模式后按顶栏 live / dry-run 投递（live 时会直接发到微信）；[sessions] 里可对单个会话写 draft_mode 覆盖全局。")).wrap());
            }

            ui.separator();
            let (c_ignore, p_ignore) = people_list_ui(
                ui,
                "忽略发送者",
                "遇到这些 wxid 或群成员昵称时直接跳过（防其他机器人刷屏互回）",
                &mut form.ignore_senders,
                Some("ignore_senders"),
                sessions,
                known_names,
            );
            *changed |= c_ignore;
            *picker_field = p_ignore.or(*picker_field);
        },
    );

    section_card(
        ui,
        "兜底回复",
        "LLM 不可用、规则也没命中时发这句。留空表示宁可不回。",
        |ui| {
            let mut s = form.fallback.clone().unwrap_or_default();
            if ui
                .add(
                    egui::TextEdit::multiline(&mut s)
                        .hint_text("留空 = 没命中就沉默")
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                form.fallback = if s.trim().is_empty() { None } else { Some(s) };
                *changed = true;
            }

            ui.horizontal_wrapped(|ui| {
                ui.label(theme::caption("轮换兜底列表（可选，优先级高于单条兜底）："));
                if theme::small_btn(ui, "+ 添加轮换句", true).clicked() {
                    form.fallbacks.push(String::new());
                    *changed = true;
                }
            });
            if !form.fallbacks.is_empty() {
                let mut remove_fb: Option<usize> = None;
                for (i, item) in form.fallbacks.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        let edit_w = (ui.available_width() - 68.0).max(160.0);
                        if ui
                            .add(
                                egui::TextEdit::singleline(item)
                                    .desired_width(edit_w)
                                    .hint_text(format!("第 {} 条轮换兜底回复", i + 1)),
                            )
                            .changed()
                        {
                            *changed = true;
                        }
                        if ui
                            .add_sized([56.0, 28.0], egui::Button::new("删除"))
                            .clicked()
                        {
                            remove_fb = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_fb {
                    form.fallbacks.remove(i);
                    *changed = true;
                }
                ui.label(theme::caption("支持变量：{{sender}}、{{text}}、{{time}}。"));
            }
        },
    );

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
        ui.label(theme::caption(
            "「常驻注入」与「注入方式」已合并到顶栏「引擎与读取控制」面板。",
        ));
        if theme::small_btn(ui, "打开引擎与读取控制", true).clicked() {
            *open_engine_panel = true;
        }
    });
}

/// 二级分区 2：群聊与插话（群触发开关、唤醒前缀、主动插话）。
fn group_chat_section_ui(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    changed: &mut bool,
) {
    section_card(
        ui,
        "群聊回复",
        "群里的触发方式、冷却与回复投递目标；私聊不受这些开关影响。",
        |ui| {
            *changed |= ui
                .checkbox(&mut form.reply_in_group, "回复群消息")
                .changed();
            *changed |= ui
                .checkbox(
                    &mut form.ignore_at_all,
                    "忽略 @所有人（不把全体成员@当成叫我）",
                )
                .on_hover_text(
                    "@所有人 默认不算 @ 我；勾选后在「仅在被 @ 时回复」模式下也不因 @所有人 触发",
                )
                .changed();

            if form.reply_in_group {
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(22.0);
                    *changed |= ui
                        .checkbox(&mut form.reply_in_group_only_at, "仅在被 @ 时回复")
                        .changed();
                    if form.reply_in_group_only_at {
                        *changed |= ui
                            .checkbox(
                                &mut form.reply_in_group_on_name,
                                "同时响应叫名字 / 引用我的消息",
                            )
                            .changed();
                    }
                });
                theme::field_row(ui, "同群冷却（秒）", LABEL_W, |ui| {
                    *changed |= ui
                        .add(
                            egui::DragValue::new(&mut form.group_cooldown_secs)
                                .range(0..=3600)
                                .clamp_existing_to_range(false),
                        )
                        .on_hover_text("0 = 不限制；大于 0 时同一群两次自动回复至少间隔该秒数")
                        .changed();
                });
                theme::field_row(ui, "群回复目标", LABEL_W, |ui| {
                    let mut s = form.group_target.clone().unwrap_or_default();
                    if let Some(name) = resolve_name(&s, sessions, known_names) {
                        ui.label(egui::RichText::new(name).strong().size(12.5));
                    }
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut s)
                                .hint_text("留空 = 回到消息来源会话")
                                .desired_width(240.0),
                        )
                        .changed()
                    {
                        form.group_target = if s.trim().is_empty() { None } else { Some(s) };
                        *changed = true;
                    }
                });
            }

            ui.separator();
            *changed |= string_list_ui(
                ui,
                "唤醒前缀（wake_prefixes）",
                "留空 = 不要求前缀；非空时普通聊天需以这些前缀开头才触发",
                &mut form.wake_prefixes,
            );
            ui.add(
                egui::Label::new(theme::caption(
                    "精确 / 正则 / 包含规则与斜杠指令不受前缀限制；命中前缀的消息送给模型前会先剥掉前缀。",
                ))
                .wrap(),
            );
        },
    );

    active_reply_card_ui(ui, form, changed);
}

fn active_reply_card_ui(ui: &mut egui::Ui, form: &mut ConfigForm, changed: &mut bool) {
    section_card(
        ui,
        "主动插话（看气氛说话）",
        "群里没人 @ 我时按气氛和概率接话，配独立冷却与每小时上限防刷屏。",
        |ui| {
            let reply_in_group = form.reply_in_group;
            let reply_in_group_only_at = form.reply_in_group_only_at;
            let ar = &mut form.active_reply;
            *changed |= ui.checkbox(&mut ar.enable, "启用主动插话").changed();

            // active_reply 只在 reply_in_group_only_at=false 时接管未 @ 消息；与两个上游开关的真实联动必须写在界面上，
            // 否则用户开着「逢话必回」又开主动插话，会以为 bot 坏了（其实消息全被概率/冷却跳过了）。
            if ar.enable {
                if !reply_in_group {
                    theme::banner(ui, theme::BannerKind::Warn, |ui| {
                        ui.add(egui::Label::new("当前未勾选上方「回复群消息」：主动插话只对群聊生效，现在不会触发。").wrap());
                    });
                } else if reply_in_group_only_at {
                    theme::banner(ui, theme::BannerKind::Warn, |ui| {
                        ui.add(egui::Label::new("当前勾选了「仅在被 @ 时回复」：未 @ 消息会在门禁直接跳过，主动插话不会触发。想让未 @ 消息按概率接话，请先取消勾选「仅在被 @ 时回复」。").wrap());
                    });
                } else {
                    theme::banner(ui, theme::BannerKind::Warn, |ui| {
                        ui.add(egui::Label::new("当前组合的实际效果：群里未 @ / 点名 / 引用的普通消息不再「逢话必回」，而是按下方概率掷骰 + 冷却接话；未掷中或冷却中的消息会标记「已跳过：主动插话…」。想恢复逢话必回，请关闭「启用主动插话」。").wrap());
                    });
                }
            }

            theme::field_row(ui, "基础插话概率", LABEL_W, |ui| {
                ui.spacing_mut().slider_width = 180.0;
                *changed |= ui
                    .add(
                        egui::Slider::new(&mut ar.probability, 0.0..=1.0)
                            .fixed_decimals(2)
                            .clamping(egui::SliderClamping::Never),
                    )
                    .on_hover_text("普通未唤醒群消息的触发概率（0.0~1.0）")
                    .changed();
            });

            *changed |= string_list_ui(
                ui,
                "兴趣关键词（interest_keywords）",
                "消息包含任一兴趣词时改用下方兴趣概率",
                &mut ar.interest_keywords,
            );
            theme::field_row(ui, "兴趣命中概率", LABEL_W, |ui| {
                ui.spacing_mut().slider_width = 180.0;
                *changed |= ui
                    .add(
                        egui::Slider::new(&mut ar.interest_probability, 0.0..=1.0)
                            .fixed_decimals(2)
                            .clamping(egui::SliderClamping::Never),
                    )
                    .on_hover_text("命中兴趣关键词时的触发概率（0.0~1.0）")
                    .changed();
            });

            theme::field_row(ui, "插话冷却（秒）", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut ar.cooldown_secs)
                            .range(0..=3600)
                            .clamp_existing_to_range(false)
                            .suffix(" 秒"),
                    )
                    .on_hover_text("两次主动插话之间的最小间隔，独立于同群冷却")
                    .changed();
            });
            theme::field_row(ui, "每小时上限", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut ar.hourly_limit)
                            .range(0..=1000)
                            .clamp_existing_to_range(false)
                            .suffix(" 次"),
                    )
                    .on_hover_text("滚动一小时内最多主动插话次数，0 = 不主动插话")
                    .changed();
            });

            ui.add(
                egui::Label::new(theme::caption(
                    "仅作用于群里未 @ 我的消息；被 @ / 点名 / 命中规则时不受概率限制；每小时上限 0 = 不主动插话",
                ))
                .wrap(),
            );
            ui.add(
                egui::Label::new(theme::caption(
                    "提示：[sessions] 里可写 active_reply = false 单独关掉某个群；表单暂只编全局参数，原文里的 sessions 会原样保留。",
                ))
                .wrap(),
            );
        },
    );
}

/// 二级分区 3：模型与生成（LLM 核心参数、采样参数、备选模型、跟进方式、配额）。
fn billing_form_cards_ui(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    panel_refs: BillingPanelRefs<'_>,
    changed: &mut bool,
    panel_action: &mut Option<FormAction>,
    show_part: u8,
) {
    if show_part == 0 || show_part == 1 {
        section_card(
            ui,
            "计费、台账与单价",
            "按量模式按真实 usage 记账；包月订阅与本地免费模式现金成本记 0。",
            |ui| {
                if let Some(l) = form.llm.as_mut() {
                    const LW: f32 = 96.0;
                    // 若 engine 返回了今日费用台账，直接以紧凑一行展示在顶部。
                    if let Some(q) = panel_refs.billing.get("quota") {
                        let cost_today =
                            q.get("cost_today").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let cost_limit =
                            q.get("cost_limit").and_then(|v| v.as_f64()).unwrap_or(5.0);
                        let month_cost =
                            q.get("month_cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let pt = q
                            .get("prompt_tokens_today")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let ct = q
                            .get("completion_tokens_today")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let near = cost_limit > 0.0 && cost_today / cost_limit > 0.8;
                        theme::subtle_box(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "今日 ¥{cost_today:.4} / ¥{cost_limit:.2}  ·  本月 ¥{month_cost:.2}  ·  输入 {pt} / 输出 {ct} tokens"
                                ))
                                .size(12.0)
                                .color(if near { theme::WARN_TEXT } else { theme::TEXT }),
                            );
                        });
                    }

                    theme::field_row(ui, "计费模式", LW, |ui| {
                        let mut idx = match l.billing_mode.as_str() {
                            "subscription" => 1,
                            "free" => 2,
                            _ => 0,
                        };
                        if theme::segmented(
                            ui,
                            &mut idx,
                            &[(0, "按量"), (1, "包月订阅"), (2, "本地免费")],
                        ) {
                            l.billing_mode = match idx {
                                1 => "subscription".to_string(),
                                2 => "free".to_string(),
                                _ => "metered".to_string(),
                            };
                            *changed = true;
                        }
                    });

                    let has_custom_price = l.price_input.is_some()
                        || l.price_cache_hit.is_some()
                        || l.price_output.is_some();
                    egui::CollapsingHeader::new("单价覆盖（元/百万 tokens，可选）")
                        .id_salt("cfg-billing-price-overrides")
                        .default_open(has_custom_price)
                        .show(ui, |ui| {
                            theme::field_row(ui, "输入未命中价", LW, |ui| {
                                let mut custom = l.price_input.is_some();
                                if ui.checkbox(&mut custom, "自定义").changed() {
                                    l.price_input = if custom { Some(2.0) } else { None };
                                    *changed = true;
                                }
                                if let Some(v) = l.price_input.as_mut() {
                                    *changed |= ui
                                        .add(
                                            egui::DragValue::new(v)
                                                .range(0.0..=1000.0)
                                                .speed(0.1)
                                                .clamp_existing_to_range(false),
                                        )
                                        .changed();
                                } else {
                                    ui.label(theme::caption("内置参考价"));
                                }
                            });
                            theme::field_row(ui, "缓存命中价", LW, |ui| {
                                let mut custom = l.price_cache_hit.is_some();
                                if ui.checkbox(&mut custom, "自定义").changed() {
                                    l.price_cache_hit = if custom { Some(0.2) } else { None };
                                    *changed = true;
                                }
                                if let Some(v) = l.price_cache_hit.as_mut() {
                                    *changed |= ui
                                        .add(
                                            egui::DragValue::new(v)
                                                .range(0.0..=1000.0)
                                                .speed(0.05)
                                                .clamp_existing_to_range(false),
                                        )
                                        .changed();
                                } else {
                                    ui.label(theme::caption("内置命中价"));
                                }
                            });
                            theme::field_row(ui, "输出单价", LW, |ui| {
                                let mut custom = l.price_output.is_some();
                                if ui.checkbox(&mut custom, "自定义").changed() {
                                    l.price_output = if custom { Some(3.0) } else { None };
                                    *changed = true;
                                }
                                if let Some(v) = l.price_output.as_mut() {
                                    *changed |= ui
                                        .add(
                                            egui::DragValue::new(v)
                                                .range(0.0..=1000.0)
                                                .speed(0.1)
                                                .clamp_existing_to_range(false),
                                        )
                                        .changed();
                                } else {
                                    ui.label(theme::caption("内置参考价"));
                                }
                            });
                        });
                } else {
                    ui.label(theme::caption(
                        "当前为纯规则模式（无 [llm] 段）。启用上方 LLM 后可配置计费模式与单价。",
                    ));
                }
            },
        );
    }

    // 卡片 2：模型目录拉取与账户余额查询
    if show_part == 0 || show_part == 2 {
        section_card(
        ui,
        "模型目录与账户余额",
        "从接口 /models 拉取当前密钥可用的模型清单（不发送聊天消息、不耗 token），或查询官方账户余额。",
        |ui| {
            let has_llm = form.llm.is_some();

            ui.horizontal(|ui| {
                let m_busy = panel_refs.models_query.busy;
                if ui
                    .add_enabled(has_llm && !m_busy, egui::Button::new(if m_busy { "正在拉取模型…" } else { "从端点拉取可用模型" }))
                    .clicked()
                {
                    *panel_action = Some(FormAction::FetchModels);
                }
                let b_busy = panel_refs.balance_query.busy;
                if ui
                    .add_enabled(has_llm && !b_busy, egui::Button::new(if b_busy { "正在查询…" } else { "查询账户余额" }))
                    .on_hover_text("查询 DeepSeek 等支持 /user/balance 平台的官方账户余额（部分平台不支持该接口，以官网为准）")
                    .clicked()
                {
                    *panel_action = Some(FormAction::QueryBalance);
                }
            });

            if !has_llm {
                ui.label(theme::caption("需要先开启 LLM 配置接口地址后才能拉取。"));
            }
            if let Some(err) = &panel_refs.models_query.error {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("拉取失败：{err}"))
                            .color(theme::BAD_TEXT)
                            .size(12.0),
                    )
                    .wrap(),
                );
            }
            if !panel_refs.models_query.models.is_empty() {
                ui.label(
                    egui::RichText::new(format!("可用模型 {} 个（点击「选用」填入上方主模型名）：", panel_refs.models_query.models.len()))
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                );
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for m in &panel_refs.models_query.models {
                            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            if id.is_empty() {
                                continue;
                            }
                            let vision = m.get("supports_vision_hint").and_then(|v| v.as_bool()).unwrap_or(false);
                            let pi = m.get("price_input").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            let pc = m.get("price_cache_hit").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            let po = m.get("price_output").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(id).strong());
                                    if vision {
                                        ui.label(egui::RichText::new("视觉").size(11.0).color(theme::OK_TEXT));
                                    }
                                    if ui.button("选用").clicked() {
                                        if let Some(l) = form.llm.as_mut() {
                                            l.model = id.to_string();
                                            *changed = true;
                                        }
                                    }
                                });
                                ui.label(
                                    theme::caption(format!("参考单价：输入 {pi:.2} · 命中 {pc:.2} · 输出 {po:.2} 元/百万 tokens")),
                                );
                            });
                        }
                    });
            }
            if let Some(bt) = &panel_refs.balance_query.text {
                ui.separator();
                ui.add(egui::Label::new(egui::RichText::new(bt).size(12.0).color(theme::TEXT)).wrap());
            }
        },
    );
    }
    let _ = panel_action;
}

#[cfg(feature = "screenshot")]
fn billing_ledger_card_ui(ui: &mut egui::Ui, billing: &serde_json::Value) {
    section_card(
        ui,
        "今日模型费用（本地台账）",
        "按成功调用返回的 usage 与模型单价精确记账，跨进程重启保留；包月订阅与本地免费模式现金成本记 0。",
        |ui| {
            if billing.is_null() {
                ui.label(theme::caption("当前 engine 未返回费用台账（升级并重启 engine 后自动显示）。"));
                return;
            }
            if let Some(q) = billing.get("quota") {
                let cost_today = q.get("cost_today").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let cost_limit = q.get("cost_limit").and_then(|v| v.as_f64()).unwrap_or(5.0);
                let month_cost = q.get("month_cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let near = cost_limit > 0.0 && cost_today / cost_limit > 0.8;
                let head = format!("今日现金花费 ¥{cost_today:.4} / 上限 ¥{cost_limit:.2}    本月按量 ¥{month_cost:.2}");
                ui.label(
                    egui::RichText::new(if near { format!("{head}（接近上限）") } else { head })
                        .size(13.0)
                        .color(if near { theme::WARN_TEXT } else { theme::TEXT }),
                );

                let pt = q.get("prompt_tokens_today").and_then(|v| v.as_u64()).unwrap_or(0);
                let ct = q.get("completion_tokens_today").and_then(|v| v.as_u64()).unwrap_or(0);
                let mut tok_line = format!("输入 {pt} tokens · 输出 {ct} tokens");
                if let Some(rate) = q.get("cache_hit_rate_percent").and_then(|v| v.as_f64()) {
                    tok_line.push_str(&format!(" · 缓存命中率 {rate:.1}%"));
                }
                ui.label(egui::RichText::new(tok_line).size(11.5).color(theme::TEXT_SECONDARY));

                let jcalls = q.get("judge_calls_today").and_then(|v| v.as_u64()).unwrap_or(0);
                let jcost = q.get("judge_cost_today").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if jcalls > 0 {
                    ui.label(
                        egui::RichText::new(format!("其中心情/记忆判断 judge：{jcalls} 次 · 花费 ¥{jcost:.4}"))
                            .size(11.5)
                            .color(theme::TEXT_MUTED),
                    );
                }

                if let Some(by) = q.get("by_model").and_then(|v| v.as_object()) {
                    if !by.is_empty() {
                        ui.label(egui::RichText::new("今日按模型拆分：").size(11.5).color(theme::TEXT_SECONDARY));
                        for (name, st) in by.iter().take(6) {
                            let c = st.get("calls").and_then(|v| v.as_u64()).unwrap_or(0);
                            let m = st.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            ui.label(
                                egui::RichText::new(format!("· {name}：{c} 次 · ¥{m:.4}"))
                                    .size(11.0)
                                    .color(theme::TEXT_SECONDARY),
                            );
                        }
                    }
                }
            }
        },
    );
}
fn model_section_ui(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    show_api_key: &mut bool,
    panel_refs: BillingPanelRefs<'_>,
    changed: &mut bool,
    panel_action: &mut Option<FormAction>,
) {
    section_card(
        ui,
        "智能回复（LLM）",
        "规则没命中时交给模型；关闭即纯规则 0 成本模式。",
        |ui| {
            *changed |= llm_ui_with_actions(ui, form, show_api_key, panel_refs, panel_action);
        },
    );

    if form.llm.is_some() {
        billing_form_cards_ui(ui, form, panel_refs, changed, panel_action, 1);
    }

    section_card(
        ui,
        "多模态图片理解",
        "只读解密本地图片到内存发送给视觉模型（绝不注入）。",
        |ui| {
            *changed |= multimodal_ui(ui, &mut form.multimodal);
        },
    );

    section_card(
        ui,
        "智能体工具模式（Agent）",
        "开启后模型可通过原生 tool_calls 多步查证时间、记忆、历史、心情与只读扩展库（全部零注入、受会话作用域隔离）。",
        |ui| {
            *changed |= agent_ui(ui, &mut form.agent);
        },
    );
}

fn agent_ui(ui: &mut egui::Ui, ag: &mut model::AgentForm) -> bool {
    let mut changed = false;
    changed |= ui
        .checkbox(&mut ag.enabled, "启用智能体工具循环（[agent].enabled）")
        .on_hover_text("默认关闭；开启后自动携带受控工具定义，不支持 tools 的端点会自动降级纯对话")
        .changed();

    ui.add_enabled_ui(ag.enabled, |ui| {
        const LW: f32 = 128.0;
        changed |= ui
            .checkbox(
                &mut ag.allow_mood_adjust,
                "允许本轮自动微调心情（adjust_mood，调过即跳过冗余后台 MoodJudge）",
            )
            .on_hover_text("复用软膝阻尼与 -8..=8 边界限制，保存进当前会话情绪账本")
            .changed();
        changed |= ui
            .checkbox(
                &mut ag.allow_memory_write,
                "允许主动记录长期事实（remember_fact，仅限当前会话作用域）",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut ag.allow_history_search,
                "允许检索当前会话历史消息（search_chat_history，绝不跨会话）",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut ag.allow_group_info,
                "群聊允许查询当前群成员与群主（get_group_members，零注入快照）",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut ag.allow_moments,
                "允许只读检索朋友圈摘要（跨会话隐私，建议按需开启）",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut ag.allow_favorites,
                "允许只读检索收藏夹摘要（跨会话隐私，建议按需开启）",
            )
            .changed();

        theme::field_row(ui, "单轮最多推理步数", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut ag.max_steps)
                        .range(1..=8)
                        .suffix(" 步"),
                )
                .on_hover_text("超过上限后自动剥离 tools 做最后一次自然语言收尾汇总")
                .changed();
        });
        theme::field_row(ui, "单轮最多工具调用", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut ag.max_tool_calls_per_turn)
                        .range(1..=16)
                        .suffix(" 次"),
                )
                .changed();
        });
        theme::field_row(ui, "单次返回截断上限", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut ag.tool_result_max_chars)
                        .range(200..=8000)
                        .speed(50.0)
                        .suffix(" 字符"),
                )
                .changed();
        });

        ui.label(theme::caption(
            "安全边界：不提供发送消息、改配置、改白名单或执行命令等写权限工具；最终回复仍统一过 allow / draft_mode / safety / 限流。",
        ));
    });
    changed
}

fn multimodal_ui(ui: &mut egui::Ui, mm: &mut model::MultimodalForm) -> bool {
    let mut changed = false;
    changed |= ui
        .checkbox(&mut mm.enable, "启用图片理解（多模态输入）")
        .on_hover_text(
            "开启后符合门禁的图片消息会把像素发给模型；token 消耗高于纯文本，请确认模型支持图片",
        )
        .changed();

    ui.add_enabled_ui(mm.enable, |ui| {
        const LW: f32 = 112.0;
        changed |= ui
            .checkbox(&mut mm.trigger_on_image, "对方直接发图片时自动回复（仍需过白名单与群门禁）")
            .changed();
        changed |= ui
            .checkbox(&mut mm.include_recent_images, "同时参考最近上下文里刚发的图片（默认关，防翻旧图费钱）")
            .changed();

        theme::field_row(ui, "每轮最多图数", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut mm.max_images_per_turn).range(1..=4).suffix(" 张"))
                .on_hover_text("一轮回复最多附几张图片像素（1~4，防一次连发几十张图烧爆 token）")
                .changed();
        });
        theme::field_row(ui, "图片最长边", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut mm.max_image_edge).range(256..=4096).suffix(" px"))
                .on_hover_text("超过该像素尺寸等比缩小后再编码，默认 1280（更小图不放大）")
                .changed();
        });
        theme::field_row(ui, "JPEG 质量", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut mm.jpeg_quality).range(50..=95))
                .changed();
        });
        ui.label(
            egui::RichText::new("只发图片没配文字时的提示：")
                .size(12.0)
                .color(theme::TEXT_SECONDARY),
        );
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut mm.image_only_prompt)
                    .hint_text("留空用默认提示（≤200 字）")
                    .desired_width(f32::INFINITY),
            )
            .changed();

        changed |= ui
            .checkbox(&mut mm.vision_fallback_text_only, "模型不支持图片时自动降级纯文本再试一次")
            .on_hover_text("若模型返回 400 明确不支持图片输入，自动剥离图片只用文字上下文重试一次，不直接走兜底装死")
            .changed();

        ui.label(
            theme::caption("提示：JPG/PNG/BMP 自动缩放重编码为 JPEG；WebP/GIF 在 6MB 以内原样透传给支持它的视觉接口。"),
        );
    });

    if !mm.trigger_on_image && mm.enable {
        ui.label(
            theme::caption("已关闭「直接发图片自动回复」：对方先发图 bot 不回，随后追问图片相关问题时仍会参考刚发的图。"),
        );
    }
    changed
}

/// 二级分区 4：人设与分段（全局提示词、预设切换、人设预设列表、分段回复）。
fn persona_section_ui(ui: &mut egui::Ui, form: &mut ConfigForm, changed: &mut bool) {
    section_card(
        ui,
        "人设提示词",
        "全局提示词、默认预设与可切换的人设预设列表。",
        |ui| {
            if let Some(f) = form.llm.as_mut() {
                *changed |= persona_prompts_ui(ui, &mut f.system_prompt, &mut f.persona_extra);
            } else {
                ui.add(
                    egui::Label::new(theme::caption(
                        "当前没有 [llm] 段（纯规则模式）。到「模型与生成」开启 LLM 后可编辑全局 system_prompt / persona_extra；下方默认预设名与人设预设仍可正常配置。",
                    ))
                    .wrap(),
                );
            }

            ui.separator();
            theme::field_row(ui, "默认人设预设", LABEL_W, |ui| {
                let mut s = form.persona.clone().unwrap_or_default();
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut s)
                            .hint_text("填 [personas] 里的预设名，留空用上方提示词")
                            .desired_width(280.0),
                    )
                    .changed()
                {
                    form.persona = if s.trim().is_empty() { None } else { Some(s) };
                    *changed = true;
                }
            });
            theme::field_hint(
                ui,
                LABEL_W,
                "默认使用的 [personas] 预设名（如 可爱）；留空 = 用上方提示词逻辑",
            );

            ui.add(
                egui::Label::new(theme::caption(
                    "在已允许的白名单会话里发送 /persona <预设名> 可随时切换该会话人设，发 /persona default 恢复默认",
                ))
                .wrap(),
            );

            let mut remove_preset: Option<usize> = None;
            for (i, p) in form.personas.iter_mut().enumerate() {
                theme::subtle_box(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::bold("预设名", 12.5).color(theme::TEXT));
                        *changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut p.name)
                                    .desired_width(180.0)
                                    .hint_text("如 可爱（切换指令 /persona 名字）"),
                            )
                            .changed();
                        if theme::small_btn(ui, "删除此预设", true).clicked() {
                            remove_preset = Some(i);
                        }
                    });
                    if p.name.trim().is_empty()
                        || p.name.trim() != p.name
                        || p.name.contains(['\n', '\r'])
                    {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "预设名不能为空、不能首尾带空格或含换行；全空白名字暂不写入 TOML。",
                                )
                                .size(11.5)
                                .color(theme::WARN_TEXT),
                            )
                            .wrap(),
                        );
                    }

                    ui.label(theme::caption("system_prompt（核心人设，空 = 内置活人设）"));
                    *changed |= ui
                        .add(
                            egui::TextEdit::multiline(&mut p.system_prompt)
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        )
                        .changed();

                    ui.label(theme::caption(
                        "persona_extra（叠加在该预设末尾的补充要求）",
                    ));
                    *changed |= ui
                        .add(
                            egui::TextEdit::multiline(&mut p.persona_extra)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY),
                        )
                        .changed();

                    if p.system_prompt.trim().is_empty() && p.persona_extra.trim().is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "提示：system_prompt 和 persona_extra 不能同时为空，否则 bot 严格校验会拒绝启动。",
                                )
                                .size(11.5)
                                .color(theme::WARN_TEXT),
                            )
                            .wrap(),
                        );
                    }
                });
                ui.add_space(4.0);
            }
            if let Some(i) = remove_preset {
                form.personas.remove(i);
                *changed = true;
            }

            if theme::small_btn(ui, "+ 新增人设预设", true).clicked() {
                // 给个不重名的初始预设名，点添加立刻能在原文看到 [personas."名字"] 子表。
                let mut n = form.personas.len() + 1;
                let mut name = format!("人设{n}");
                while form.personas.iter().any(|p| p.name == name) {
                    n += 1;
                    name = format!("人设{n}");
                }
                form.personas.push(PersonaPresetForm {
                    name,
                    ..PersonaPresetForm::default()
                });
                *changed = true;
            }
        },
    );

    section_card(
        ui,
        "分段回复（多气泡拟真发送）",
        "开启后模型用分隔词把回复拆成 1~5 个短气泡，按设定间隔逐条发出（走定时器，不卡主界面）。",
        |ui| {
            let seg = &mut form.segmented_reply;
            *changed |= ui
                .checkbox(&mut seg.enable, "启用分段回复（多气泡发送）")
                .changed();
            *changed |= string_list_ui(
                ui,
                "分段词（split_words）",
                "模型输出里出现这些分隔词时拆成下一个气泡（默认 ||、｜｜）",
                &mut seg.split_words,
            );
            if seg.split_words.is_empty() || seg.split_words.iter().any(|w| w.is_empty()) {
                theme::banner(ui, theme::BannerKind::Warn, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "split_words 至少要保留一个分隔词，且不能含空字符串（空分隔词会切碎每个字，严格校验会拦截）",
                        )
                        .size(12.0),
                    );
                });
            }

            *changed |= ui
                .checkbox(
                    &mut seg.only_llm,
                    "只对 LLM 结果分段（规则/兜底/指令保持单条原样发出）",
                )
                .changed();

            theme::field_row(ui, "最多气泡数", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut seg.max_segments)
                            .range(1..=5)
                            .clamp_existing_to_range(false),
                    )
                    .on_hover_text("单次回复最多拆成几个气泡，超出部分并入最后一段（1~5，默认 3）")
                    .changed();
            });
            theme::field_row(ui, "碎片合并字数", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut seg.min_chars)
                            .range(0..=20)
                            .clamp_existing_to_range(false),
                    )
                    .on_hover_text("短于该字符数的碎片段并入相邻段，避免单独发一个「哈」（默认 2）")
                    .changed();
            });
            theme::field_row(ui, "整发阈值字数", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut seg.max_split_chars)
                            .range(50..=2000)
                            .clamp_existing_to_range(false),
                    )
                    .on_hover_text(
                        "整条回复超过该字数时不分段直接整发，避免长代码/长说明被切碎（50~2000，默认 200）",
                    )
                    .changed();
            });

            theme::field_row(ui, "气泡间隔模式", LABEL_W, |ui| {
                let mut idx: usize = if seg.interval_mode == "length" { 1 } else { 0 };
                if theme::segmented(ui, &mut idx, &[(0, "随机间隔"), (1, "按字数长度")]) {
                    seg.interval_mode = if idx == 1 { "length" } else { "random" }.to_string();
                    *changed = true;
                }
            });
            theme::field_hint(
                ui,
                LABEL_W,
                "random：在最小~最大间隔间随机取值；length：按各段字数占比计算间隔",
            );
            theme::field_row(ui, "最小间隔 ms", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut seg.interval_ms_min)
                            .range(0..=5000)
                            .clamp_existing_to_range(false)
                            .suffix(" ms"),
                    )
                    .on_hover_text("气泡间最小等待毫秒数（默认 400）")
                    .changed();
            });
            theme::field_row(ui, "最大间隔 ms", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::DragValue::new(&mut seg.interval_ms_max)
                            .range(0..=10000)
                            .clamp_existing_to_range(false)
                            .suffix(" ms"),
                    )
                    .on_hover_text("气泡间最大等待毫秒数（默认 1200，后端上限 30000）")
                    .changed();
            });
            if seg.interval_ms_min > seg.interval_ms_max || seg.interval_ms_max > 30_000 {
                theme::banner(ui, theme::BannerKind::Warn, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "分段间隔需满足：最小间隔 <= 最大间隔，且最大间隔 <= 30000 毫秒",
                        )
                        .size(12.0),
                    );
                });
            }
        },
    );
}

/// 二级分区 5：规则与安全（关键词、正则、包含规则，指令与管理员，内容安全过滤）。
fn rules_safety_section_ui(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
    changed: &mut bool,
) {
    section_card(
        ui,
        "关键词与正则规则",
        "优先级：精确 → 正则（字典序）→ 包含 → LLM → 兜底；支持变量 {{sender}} / {{text}} / {{time}}。",
        |ui| {
            ui.label(theme::bold("精确匹配", 13.0).color(theme::TEXT));
            *changed |= rules_ui(ui, &mut form.keywords, "触发词", 180.0);

            ui.separator();
            ui.label(theme::bold("正则规则", 13.0).color(theme::TEXT));
            *changed |= rules_ui(ui, &mut form.regex, "正则表达式", 240.0);

            ui.separator();
            ui.label(theme::bold("包含匹配", 13.0).color(theme::TEXT));
            *changed |= rules_ui(ui, &mut form.contains, "触发词", 180.0);
        },
    );

    section_card(
        ui,
        "会话指令与管理员",
        "在聊天里发斜杠指令查状态、切人设与模型；敏感写指令需要管理员权限。",
        |ui| {
            theme::field_row(ui, "指令前缀", LABEL_W, |ui| {
                *changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut form.command_prefix)
                            .desired_width(120.0)
                            .hint_text("/"),
                    )
                    .on_hover_text("默认 /；空串 = 关闭指令")
                    .changed();
            });
            theme::field_hint(
                ui,
                LABEL_W,
                "默认 /；不能含空白字符且最长 4 个字符；留空（空字符串）= 关闭会话指令",
            );
            if form.command_prefix.chars().count() > 4
                || form.command_prefix.chars().any(char::is_whitespace)
            {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "指令前缀不能含空白字符且长度不能超过 4 个字符（否则严格校验不通过）",
                        )
                        .size(11.5)
                        .color(theme::WARN_TEXT),
                    )
                    .wrap(),
                );
            }

            ui.separator();
            let (c_admins, _) = people_list_ui(
                ui,
                "管理员",
                "只有管理员能执行 /model 切换模型、/memory 改记忆、群里 /new 清上下文",
                &mut form.admins,
                None,
                sessions,
                known_names,
            );
            *changed |= c_admins;
            ui.add(
                egui::Label::new(theme::caption(
                    "填管理员 wxid（可让对方发 /sid 查到）；空列表 = 不开放任何需要管理员权限的远程写指令。",
                ))
                .wrap(),
            );

            let p = if form.command_prefix.is_empty() {
                "/"
            } else {
                form.command_prefix.as_str()
            };
            egui::CollapsingHeader::new("查看可用会话指令说明")
                .id_salt("cfg-cmd-help")
                .default_open(false)
                .show(ui, |ui| {
                    let lines = [
                        format!("{p}help — 查看指令帮助"),
                        format!("{p}sid — 查看当前会话 ID 与你的 wxid"),
                        format!("{p}status — 查看 bot 模式、模型、上下文与心情状态"),
                        format!("{p}new — 开启新话题（群聊仅限管理员）"),
                        format!("{p}persona — 查看/切换人设预设"),
                        format!("{p}model — 查看/切换备选模型（需管理员）"),
                        format!("{p}memory — 查看/增删记忆（增删需管理员）"),
                    ];
                    for line in lines {
                        ui.label(theme::caption(line));
                    }
                });
        },
    );

    section_card(
        ui,
        "内容安全过滤",
        "入站命中直接跳过；出站命中拦截不发（不进草稿队列）。",
        |ui| {
            *changed |= string_list_ui(
                ui,
                "入站屏蔽词",
                "不区分大小写（input_block_words）",
                &mut form.safety.input_block_words,
            );
            ui.separator();
            *changed |= string_list_ui(
                ui,
                "出站拦截词",
                "不区分大小写（output_block_words）",
                &mut form.safety.output_block_words,
            );
            ui.separator();
            *changed |= string_list_ui(
                ui,
                "出站拦截正则",
                "须为合法正则（output_block_regex）",
                &mut form.safety.output_block_regex,
            );
        },
    );
}

/// 一栏「联系人列表 + 添加按钮」。
///
/// 三列对齐：左列昵称固定槽宽，中间 wxid 等宽输入框占满剩余，右列删除按钮固定宽 ——
/// 所有行左缘和按钮列严格对齐，不再出现昵称和输入框挤成一团、删除按钮乱飘。
fn people_list_ui(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    items: &mut Vec<String>,
    field: Option<&'static str>,
    sessions: &[crate::dto::SessionItem],
    known_names: &std::collections::HashMap<String, String>,
) -> (bool, Option<&'static str>) {
    let mut open_picker: Option<&'static str> = None;
    let mut changed = false;

    // field 为 None 时（如管理员 admins）不显示联系人选择器按钮：
    // 选择器回写在 app.rs 只认 targets / allow / ignore_senders，传别的 field 点了也没反应。
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::bold(label, 13.0).color(theme::TEXT));
        ui.label(theme::caption(hint));
    });

    if items.is_empty() {
        ui.label(theme::caption("（还没有）"));
    } else {
        let mut remove: Option<usize> = None;
        for (i, item) in items.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                const NAME_COL: f32 = 128.0;
                theme::fixed_cell(
                    ui,
                    egui::vec2(NAME_COL, 28.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| match resolve_name(item, sessions, known_names) {
                        Some(name) => {
                            ui.add(
                                egui::Label::new(theme::bold(name, 12.5).color(theme::TEXT))
                                    .truncate(),
                            );
                        }
                        None => {
                            ui.label(theme::caption("（未知联系人）"));
                        }
                    },
                );
                let edit_w = (ui.available_width() - 64.0).max(140.0);
                if ui
                    .add(
                        egui::TextEdit::singleline(item)
                            .desired_width(edit_w)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("wxid_xxx 或 群 id"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add_sized([56.0, 28.0], egui::Button::new("删除"))
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            items.remove(i);
            changed = true;
        }
    }

    ui.horizontal(|ui| {
        if let Some(f) = field {
            if ui
                .button("+ 从联系人选择")
                .on_hover_text("按昵称/备注挑人，自动填入 wxid —— 不用手打 id")
                .clicked()
            {
                open_picker = Some(f);
            }
        }
        if ui
            .button("+ 手动输入")
            .on_hover_text("已经知道 wxid 时可以直接粘贴")
            .clicked()
        {
            items.push(String::new());
            changed = true;
        }
    });

    (changed, open_picker)
}

fn rules_ui(ui: &mut egui::Ui, rules: &mut Vec<Rule>, key_label: &str, key_w: f32) -> bool {
    let mut changed = false;
    let mut remove: Option<usize> = None;

    // 固定列宽 + 统一可用宽度算出的回复列宽（不用 Grid：Grid 第一行短表头会把列宽钉死，
    // 导致后面的输入框被压成 0 宽）。
    const BTN_W: f32 = 56.0;
    let reply_w = (ui.available_width() - key_w - BTN_W - 28.0).clamp(160.0, 460.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        theme::fixed_cell(
            ui,
            egui::vec2(key_w, 20.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(theme::caption(key_label));
            },
        );
        theme::fixed_cell(
            ui,
            egui::vec2(reply_w, 20.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(theme::caption("回复"));
            },
        );
    });

    for (i, rule) in rules.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 28.0;
            ui.spacing_mut().item_spacing.x = 8.0;
            if ui
                .add(egui::TextEdit::singleline(&mut rule.key).desired_width(key_w))
                .changed()
            {
                changed = true;
            }
            if ui
                .add(egui::TextEdit::singleline(&mut rule.reply).desired_width(reply_w))
                .changed()
            {
                changed = true;
            }
            if ui
                .add_sized([BTN_W, 28.0], egui::Button::new("删除"))
                .clicked()
            {
                remove = Some(i);
            }
        });
    }

    if let Some(i) = remove {
        rules.remove(i);
        changed = true;
    }
    if theme::small_btn(ui, "+ 添加规则", true).clicked() {
        rules.push(Rule {
            key: String::new(),
            reply: String::new(),
        });
        changed = true;
    }

    changed
}

/// 通用字符串列表行编辑（唤醒前缀、兴趣词、分段词、安全词表）。
///
/// 直接改 `Vec<String>` 里的每一项，不用「拼接成文本再 split」的局部字符串缓冲：
/// 每次重绘从 Vec join 再 split 会吞掉用户刚打出来、还没闭合的逗号或换行。
fn string_list_ui(ui: &mut egui::Ui, label: &str, hint: &str, items: &mut Vec<String>) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::bold(label, 13.0).color(theme::TEXT));
        ui.label(theme::caption(hint));
    });

    if items.is_empty() {
        ui.label(theme::caption("（还没有）"));
    } else {
        let mut remove: Option<usize> = None;
        for (i, item) in items.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                ui.label(theme::caption((i + 1).to_string()));
                let edit_w = (ui.available_width() - 68.0).max(120.0);
                if ui
                    .add(egui::TextEdit::singleline(item).desired_width(edit_w))
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add_sized([56.0, 28.0], egui::Button::new("删除"))
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            items.remove(i);
            changed = true;
        }
    }

    if theme::small_btn(ui, "+ 添加一项", true).clicked() {
        items.push(String::new());
        changed = true;
    }
    changed
}

fn llm_ui_with_actions(
    ui: &mut egui::Ui,
    form: &mut ConfigForm,
    show_api_key: &mut bool,
    panel_refs: BillingPanelRefs<'_>,
    panel_action: &mut Option<FormAction>,
) -> bool {
    let mut changed = false;

    let mut on = form.llm.is_some();
    if ui.checkbox(&mut on, "启用 LLM").changed() {
        form.llm = if on { Some(LlmForm::default()) } else { None };
        changed = true;
    }

    let Some(f) = form.llm.as_mut() else {
        ui.label(theme::caption("当前是纯规则模式"));
        return changed;
    };

    const LW: f32 = 112.0;
    theme::field_row(ui, "接口地址", LW, |ui| {
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut f.base_url)
                    .hint_text("https://host/v1")
                    .desired_width(f32::INFINITY),
            )
            .changed();
    });

    theme::field_row(ui, "API Key", LW, |ui| {
        let edit_w = (ui.available_width() - 64.0).max(160.0);
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut f.api_key)
                    .password(!*show_api_key)
                    .hint_text("或 ${WXLINK_LLM_KEY}")
                    .desired_width(edit_w),
            )
            .changed();
        if ui
            .button(if *show_api_key { "隐藏" } else { "显示" })
            .on_hover_text("切换 API Key 明文/掩码显示")
            .clicked()
        {
            *show_api_key = !*show_api_key;
        }
    });

    theme::field_row(ui, "模型", LW, |ui| {
        let btn_w = 148.0;
        let edit_w = (ui.available_width() - btn_w).max(140.0);
        changed |= ui
            .add(egui::TextEdit::singleline(&mut f.model).desired_width(edit_w))
            .changed();
        let m_busy = panel_refs.models_query.busy;
        if ui
            .add_enabled(
                !m_busy,
                egui::Button::new(if m_busy { "拉取中…" } else { "拉取" }),
            )
            .on_hover_text("从 /models 拉取当前密钥可用模型（不耗 token）")
            .clicked()
        {
            *panel_action = Some(FormAction::FetchModels);
        }
        let b_busy = panel_refs.balance_query.busy;
        if ui
            .add_enabled(
                !b_busy,
                egui::Button::new(if b_busy { "查询中…" } else { "余额" }),
            )
            .on_hover_text("查询支持 /user/balance 平台的官方账户余额")
            .clicked()
        {
            *panel_action = Some(FormAction::QueryBalance);
        }
    });

    if let Some(err) = &panel_refs.models_query.error {
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("拉取失败：{err}"))
                    .color(theme::BAD_TEXT)
                    .size(12.0),
            )
            .wrap(),
        );
    }
    if let Some(bt) = &panel_refs.balance_query.text {
        theme::subtle_box(ui, |ui| {
            ui.add(egui::Label::new(egui::RichText::new(bt).size(12.0).color(theme::TEXT)).wrap());
        });
    }
    if !panel_refs.models_query.models.is_empty() {
        theme::subtle_box(ui, |ui| {
            ui.label(theme::caption(format!(
                "可用模型 {} 个（点「选用」填入上方模型名）：",
                panel_refs.models_query.models.len()
            )));
            egui::ScrollArea::vertical()
                .id_salt("cfg-inline-models")
                .max_height(200.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for m in &panel_refs.models_query.models {
                        let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if id.is_empty() {
                            continue;
                        }
                        let vision = m
                            .get("supports_vision_hint")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(id).strong().size(12.0));
                            if vision {
                                ui.label(
                                    egui::RichText::new("视觉").size(11.0).color(theme::OK_TEXT),
                                );
                            }
                            if theme::small_btn(ui, "选用", true).clicked() {
                                f.model = id.to_string();
                                changed = true;
                            }
                        });
                    }
                });
        });
    }

    // 高级采样与上下文参数默认折叠，常用配置一屏直达
    let follow_label = if form.follow_up_mode == "steer" {
        "插话合并"
    } else {
        "排队等待"
    };
    egui::CollapsingHeader::new(format!(
        "采样与上下文（temp {:.2} · {}k ctx · {}）",
        f.temperature,
        f.context_tokens / 1000,
        follow_label
    ))
    .id_salt("cfg-llm-advanced")
    .default_open(false)
    .show(ui, |ui| {
        theme::field_row(ui, "连发跟进方式", LW, |ui| {
            let mut idx: usize = if form.follow_up_mode == "steer" { 1 } else { 0 };
            if theme::segmented(ui, &mut idx, &[(0, "排队等待"), (1, "插话合并")]) {
                form.follow_up_mode = if idx == 1 { "steer" } else { "queue" }.to_string();
                changed = true;
            }
        });
        theme::field_row(ui, "最大 token", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut f.max_tokens).range(1..=8192))
                .changed();
        });
        theme::field_row(ui, "温度", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut f.temperature)
                        .range(0.0..=2.0)
                        .speed(0.01),
                )
                .changed();
        });
        theme::field_row(ui, "top_p", LW, |ui| {
            let mut custom = f.top_p.is_some();
            if ui.checkbox(&mut custom, "自定义").changed() {
                f.top_p = if custom { Some(0.9) } else { None };
                changed = true;
            }
            if let Some(v) = f.top_p.as_mut() {
                changed |= ui
                    .add(
                        egui::DragValue::new(v)
                            .range(0.0..=1.0)
                            .speed(0.01)
                            .clamp_existing_to_range(false),
                    )
                    .changed();
            } else {
                ui.label(theme::caption("跟随模型默认"));
            }
        });
        theme::field_row(ui, "存在惩罚", LW, |ui| {
            let mut custom = f.presence_penalty.is_some();
            if ui.checkbox(&mut custom, "自定义").changed() {
                f.presence_penalty = if custom { Some(0.0) } else { None };
                changed = true;
            }
            if let Some(v) = f.presence_penalty.as_mut() {
                changed |= ui
                    .add(
                        egui::DragValue::new(v)
                            .range(-2.0..=2.0)
                            .speed(0.05)
                            .clamp_existing_to_range(false),
                    )
                    .changed();
            } else {
                ui.label(theme::caption("跟随模型默认"));
            }
        });
        theme::field_row(ui, "超时（秒）", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut f.timeout_secs).range(1..=300))
                .changed();
        });
        theme::field_row(ui, "上下文上限", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut f.context_tokens)
                        .range(1_000..=model::MAX_CONTEXT_TOKENS)
                        .speed(1_000.0)
                        .suffix(" token"),
                )
                .changed();
        });
        theme::field_row(ui, "保原文条数", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut f.context_recent).range(0..=50))
                .changed();
        });
        theme::field_row(ui, "回复字数上限", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut f.max_reply_chars)
                        .range(50..=2000)
                        .suffix(" 字"),
                )
                .changed();
        });
    });

    // 备选模型默认折叠（有配置项时自动展开），标题常驻便于发现
    egui::CollapsingHeader::new(if f.fallback_models.is_empty() {
        "备选模型（故障转移）".to_string()
    } else {
        format!("备选模型（故障转移 · {}）", f.fallback_models.len())
    })
    .id_salt("cfg-llm-fallbacks")
    .default_open(!f.fallback_models.is_empty())
    .show(ui, |ui| {
        if f.fallback_models.is_empty() {
            ui.label(theme::caption("（还没有备选模型）"));
        } else {
            let mut remove_fb: Option<usize> = None;
            for (i, m) in f.fallback_models.iter_mut().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    ui.label(theme::caption("模型"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.model)
                                .desired_width(130.0)
                                .hint_text("模型名(必填)"),
                        )
                        .changed();
                    ui.label(theme::caption("接口"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.base_url)
                                .desired_width(160.0)
                                .hint_text("留空继承"),
                        )
                        .changed();
                    ui.label(theme::caption("Key"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.api_key)
                                .password(!*show_api_key)
                                .desired_width(110.0)
                                .hint_text("留空继承"),
                        )
                        .changed();
                    ui.label(theme::caption("超时"));
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut m.timeout_secs)
                                .range(0..=600)
                                .clamp_existing_to_range(false),
                        )
                        .changed();
                    if theme::small_btn(ui, "删除", true).clicked() {
                        remove_fb = Some(i);
                    }
                });
            }
            if let Some(i) = remove_fb {
                f.fallback_models.remove(i);
                changed = true;
            }
        }
        if theme::small_btn(ui, "+ 添加备选模型", true).clicked() {
            f.fallback_models.push(FallbackModelForm::default());
            changed = true;
        }
    });

    theme::subtle_box(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(theme::bold("调用配额", 13.0).color(theme::TEXT));
        changed |= quota_ui(ui, f);
    });

    changed
}

#[cfg(feature = "screenshot")]
fn llm_ui(ui: &mut egui::Ui, llm: &mut Option<LlmForm>, show_api_key: &mut bool) -> bool {
    let mut changed = false;

    let mut on = llm.is_some();
    if ui.checkbox(&mut on, "启用 LLM").changed() {
        *llm = if on { Some(LlmForm::default()) } else { None };
        changed = true;
    }

    let Some(f) = llm.as_mut() else {
        ui.label(theme::caption("当前是纯规则模式"));
        return changed;
    };

    const LW: f32 = 112.0;
    theme::field_row(ui, "接口地址", LW, |ui| {
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut f.base_url)
                    .hint_text("https://host/v1")
                    .desired_width(f32::INFINITY),
            )
            .changed();
    });

    theme::field_row(ui, "API Key", LW, |ui| {
        let edit_w = (ui.available_width() - 64.0).max(160.0);
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut f.api_key)
                    // 默认掩码，按需切换明文以便核对环境变量占位符或粘贴结果
                    .password(!*show_api_key)
                    .hint_text("或 ${WXLINK_LLM_KEY}")
                    .desired_width(edit_w),
            )
            .changed();
        if ui
            .button(if *show_api_key { "隐藏" } else { "显示" })
            .on_hover_text("切换 API Key 明文/掩码显示")
            .clicked()
        {
            *show_api_key = !*show_api_key;
        }
    });
    theme::field_hint(ui, LW, "推荐用 ${环境变量} 占位，配置文件就可以公开");

    theme::field_row(ui, "模型", LW, |ui| {
        changed |= ui
            .add(egui::TextEdit::singleline(&mut f.model).desired_width(360.0))
            .changed();
    });

    theme::field_row(ui, "最大 token", LW, |ui| {
        changed |= ui
            .add(egui::DragValue::new(&mut f.max_tokens).range(1..=8192))
            .changed();
    });

    theme::field_row(ui, "温度", LW, |ui| {
        changed |= ui
            .add(
                egui::DragValue::new(&mut f.temperature)
                    .range(0.0..=2.0)
                    .speed(0.01),
            )
            .on_hover_text("越高越随机。0.7~0.9 适合聊天，0 适合要稳定输出")
            .changed();
    });

    theme::field_row(ui, "top_p", LW, |ui| {
        let mut custom = f.top_p.is_some();
        if ui.checkbox(&mut custom, "自定义 top_p").changed() {
            f.top_p = if custom { Some(0.9) } else { None };
            changed = true;
        }
        if let Some(v) = f.top_p.as_mut() {
            changed |= ui
                .add(
                    egui::DragValue::new(v)
                        .range(0.0..=1.0)
                        .speed(0.01)
                        .clamp_existing_to_range(false),
                )
                .on_hover_text("核采样阈值（0.0~1.0），调小可减少同义词乱跳；取消勾选跟随模型默认")
                .changed();
        } else {
            ui.label(theme::caption("未设置（跟随模型默认，不写进配置）"));
        }
    });

    theme::field_row(ui, "存在惩罚", LW, |ui| {
        let mut custom = f.presence_penalty.is_some();
        if ui
            .checkbox(&mut custom, "自定义 presence_penalty")
            .changed()
        {
            f.presence_penalty = if custom { Some(0.0) } else { None };
            changed = true;
        }
        if let Some(v) = f.presence_penalty.as_mut() {
            changed |= ui
                .add(
                    egui::DragValue::new(v)
                        .range(-2.0..=2.0)
                        .speed(0.05)
                        .clamp_existing_to_range(false),
                )
                .on_hover_text("-2.0~2.0，适度正值减少翻来覆去说同一件事；取消勾选跟随模型默认")
                .changed();
        } else {
            ui.label(theme::caption("未设置（跟随模型默认，不写进配置）"));
        }
    });

    theme::field_row(ui, "超时（秒）", LW, |ui| {
        changed |= ui
            .add(egui::DragValue::new(&mut f.timeout_secs).range(1..=300))
            .changed();
    });

    theme::field_row(ui, "上下文上限", LW, |ui| {
        changed |= ui
            .add(
                egui::DragValue::new(&mut f.context_tokens)
                    .range(1_000..=model::MAX_CONTEXT_TOKENS)
                    .speed(1_000.0)
                    .suffix(" token"),
            )
            .on_hover_text(
                "prompt 的硬预算。超了会自动压缩老消息，绝不会超过 15 万。\n调小可以省钱，但模型能看到的上下文也变少。",
            )
            .changed();
    });

    theme::field_row(ui, "保原文条数", LW, |ui| {
        changed |= ui
            .add(egui::DragValue::new(&mut f.context_recent).range(0..=50))
            .on_hover_text(
                "最近这么多条消息压缩时保留完整原文，更早的会被截断。\n群聊里人多时调大一点，模型才跟得上谁说了什么。",
            )
            .changed();
    });

    theme::field_row(ui, "回复字数上限", LW, |ui| {
        changed |= ui
            .add(
                egui::DragValue::new(&mut f.max_reply_chars)
                    .range(50..=2000)
                    .suffix(" 字"),
            )
            .on_hover_text("发出到微信前按字符截断，防止单条消息过长（默认 500 字）")
            .changed();
    });

    theme::subtle_box(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(theme::bold("备选模型（故障转移）", 13.5).color(theme::TEXT));
            ui.add(
                egui::Label::new(theme::caption(
                    "主模型超时/限流/5xx 等失败时按顺序自动切换备选模型；每个备选独立熔断，用户取消请求不切换",
                ))
                .wrap(),
            );
        });

        if f.fallback_models.is_empty() {
            ui.label(theme::caption("（还没有备选模型）"));
        } else {
            let mut remove_fb: Option<usize> = None;
            for (i, m) in f.fallback_models.iter_mut().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    ui.spacing_mut().interact_size.y = 26.0;
                    ui.label(theme::caption("模型"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.model)
                                .desired_width(130.0)
                                .hint_text("模型名(必填)"),
                        )
                        .changed();
                    ui.label(theme::caption("接口"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.base_url)
                                .desired_width(165.0)
                                .hint_text("接口(留空继承)"),
                        )
                        .on_hover_text("留空 = 继承主接口地址；填写需以 http:// 或 https:// 开头")
                        .changed();
                    ui.label(theme::caption("Key"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut m.api_key)
                                .password(!*show_api_key)
                                .desired_width(115.0)
                                .hint_text("Key(留空继承)"),
                        )
                        .on_hover_text("留空 = 继承主 API Key，支持 ${环境变量} 占位")
                        .changed();
                    ui.label(theme::caption("超时"));
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut m.timeout_secs)
                                .range(0..=600)
                                .clamp_existing_to_range(false),
                        )
                        .on_hover_text(
                            "超时秒数：0 = 继承主接口超时（不写键）；1~600 = 该备选单独超时",
                        )
                        .changed();
                    if theme::small_btn(ui, "删除", true).clicked() {
                        remove_fb = Some(i);
                    }
                });
            }
            if let Some(i) = remove_fb {
                f.fallback_models.remove(i);
                changed = true;
            }
        }
        if theme::small_btn(ui, "+ 添加备选模型", true).clicked() {
            f.fallback_models.push(FallbackModelForm::default());
            changed = true;
        }
        ui.add(
            egui::Label::new(theme::caption(
                "超时填 0 = 继承主接口超时（省略 timeout_secs 键）；接口/Key 留空同理继承。",
            ))
            .wrap(),
        );
    });

    // LLM 卡片内的调用配额子区块：用浅灰内框再分组，避免嵌套两张同级白卡片
    theme::subtle_box(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(theme::bold("调用配额", 13.5).color(theme::TEXT));
            ui.label(theme::caption(
                "防止账单失控。默认就是启用的 —— 等账单出来再限制就晚了。",
            ));
        });
        changed |= quota_ui(ui, f);
    });

    changed
}

/// 全局人设提示词（`[llm].system_prompt` 与 `[llm].persona_extra`），在「人设与分段」分区编辑。
fn persona_prompts_ui(
    ui: &mut egui::Ui,
    system_prompt: &mut String,
    persona_extra: &mut String,
) -> bool {
    let mut changed = false;
    ui.label(
        egui::RichText::new("系统提示词（留空则自动启用内置「阿宁」原创人设）")
            .size(12.5)
            .color(theme::TEXT_SECONDARY),
    );
    changed |= ui
        .add(
            egui::TextEdit::multiline(system_prompt)
                .desired_rows(5)
                .desired_width(f32::INFINITY)
                .hint_text(
                    "留空 = 用默认活人版；填写则会覆盖核心人设（仍保留微信纯文本防跑偏约束）",
                ),
        )
        .changed();

    ui.label(
        egui::RichText::new("补充人设 / 对话要求（叠加在上方人设末尾）")
            .size(12.5)
            .color(theme::TEXT_SECONDARY),
    );
    changed |= ui
        .add(
            egui::TextEdit::multiline(persona_extra)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("推荐写法：只补充专属禁忌、口癖或称呼要求，不破坏内置活人版铁律"),
        )
        .changed();
    changed
}

fn quota_ui(ui: &mut egui::Ui, llm: &mut LlmForm) -> bool {
    let mut changed = false;

    changed |= ui.checkbox(&mut llm.quota.enabled, "启用配额").changed();

    ui.add_enabled_ui(llm.quota.enabled, |ui| {
        const LW: f32 = 112.0;
        theme::field_row(ui, "每小时上限", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut llm.quota.calls_per_hour).range(1..=10000))
                .changed();
        });
        theme::field_row(ui, "每天上限", LW, |ui| {
            changed |= ui
                .add(egui::DragValue::new(&mut llm.quota.calls_per_day).range(1..=100000))
                .changed();
        });
        theme::field_row(ui, "每天花费（元）", LW, |ui| {
            changed |= ui
                .add(
                    egui::DragValue::new(&mut llm.quota.daily_cost)
                        .range(0.1..=1000.0)
                        .speed(0.1),
                )
                .on_hover_text("按字符数估算，偏保守（宁可高估）")
                .changed();
        });
    });

    changed
}

// ───────────── 原文页 ─────────────

/// 返回 true 表示用户改了文本。
fn raw_ui(ui: &mut egui::Ui, state: &mut ConfigState) -> bool {
    ui.add(
        egui::Label::new(theme::caption(
            "直接编辑 TOML。表单页和这一页共享同一份文本，改完切回去会自动重新解析。",
        ))
        .wrap(),
    );
    ui.add_space(6.0);
    let resp = ui.add(
        egui::TextEdit::multiline(&mut state.text)
            .code_editor()
            .desired_rows(28)
            .desired_width(f32::INFINITY),
    );
    resp.changed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_section_labels_and_indices_are_consistent() {
        let expected = [
            (FormSection::Basic, "基础与白名单"),
            (FormSection::GroupChat, "群聊与插话"),
            (FormSection::Model, "模型与生成"),
            (FormSection::Persona, "人设与分段"),
            (FormSection::RulesSafety, "规则与安全"),
            (FormSection::WeChatEnhance, "微信本体增强"),
            (FormSection::AccessControl, "访问控制"),
        ];
        assert_eq!(FormSection::default(), FormSection::Basic);
        assert_eq!(FormSection::TABS.len(), 7);
        for (i, (variant, label)) in expected.into_iter().enumerate() {
            assert_eq!(FormSection::TABS[i].0, variant);
            assert_eq!(variant.label(), label);
            assert_eq!(FormSection::TABS[i], (variant, label));
            assert_eq!(variant.index(), i);
            assert_eq!(
                FormSection::TABS.get(variant.index()).map(|(v, _)| *v),
                Some(variant),
                "标签列表下标与分区枚举必须能互相转换"
            );
        }
        assert!(FormSection::TABS.get(7).is_none());
    }

    #[test]
    fn filter_form_sections_matches_keywords_and_resolves_current() {
        assert_eq!(filter_form_sections("").len(), 7);
        assert_eq!(filter_form_sections("   ").len(), 7);
        assert!(filter_form_sections("访问控制").contains(&FormSection::AccessControl));
        assert!(filter_form_sections("权限").contains(&FormSection::AccessControl));
        assert!(filter_form_sections("MCP").contains(&FormSection::AccessControl));
        assert!(filter_form_sections("审计").contains(&FormSection::AccessControl));
        assert!(filter_form_sections("防撤回").contains(&FormSection::WeChatEnhance));
        assert!(filter_form_sections("群管理员").contains(&FormSection::WeChatEnhance));
        assert!(filter_form_sections("通道2").contains(&FormSection::WeChatEnhance));
        let llm_hits = filter_form_sections("LLM");
        assert!(llm_hits.contains(&FormSection::Model));
        let group_hits = filter_form_sections("群聊");
        assert_eq!(group_hits, vec![FormSection::GroupChat]);
        let white_hits = filter_form_sections("白名单");
        assert_eq!(white_hits, vec![FormSection::Basic]);

        assert_eq!(
            resolve_section(FormSection::Model, "群聊"),
            FormSection::GroupChat
        );
        assert_eq!(
            resolve_section(FormSection::Model, "模型"),
            FormSection::Model
        );
        assert_eq!(
            resolve_section(FormSection::RulesSafety, ""),
            FormSection::RulesSafety
        );
        assert_eq!(
            resolve_section(FormSection::Basic, "完全不存在的词xyz"),
            FormSection::Basic
        );
        assert!(filter_form_sections("完全不存在的词xyz").is_empty());
    }

    #[test]
    fn switch_tab_rebuilds_form_without_resetting_form_section() {
        let mut state = ConfigState {
            tab: ConfigTab::Form,
            text: "targets = [\"wxid_new\"]\nallow = [\"wxid_new\"]\ncommand_prefix = \"!\"\n"
                .into(),
            form_section: FormSection::RulesSafety,
            ..ConfigState::default()
        };
        // 切到原文再切回表单：form 重新 from_toml，form_section 保持用户当前选择
        switch_tab(&mut state, ConfigTab::Raw);
        assert_eq!(state.tab, ConfigTab::Raw);
        switch_tab(&mut state, ConfigTab::Form);
        assert_eq!(state.tab, ConfigTab::Form);
        assert_eq!(state.form_section, FormSection::RulesSafety);
        assert_eq!(state.form.command_prefix, "!");
        assert_eq!(state.form.targets, vec!["wxid_new".to_string()]);
    }

    /// 纯内存 egui 帧（不开窗口、不启动 exe）：五个分区在默认 780 宽与最小 560 宽下
    /// 都必须能画出来，关键卡片标题齐全，且没有任何控件在「无人点击」时擅自改动表单。
    #[test]
    fn all_five_sections_render_without_panic_or_silent_form_mutation() {
        let src = "targets = [\"wxid_a\"]\nallow = [\"wxid_a\"]\n\n\
                   [llm]\nenabled = true\nbase_url = \"http://x/v1\"\napi_key = \"k\"\n\
                   model = \"m\"\nmax_tokens = 300\ntemperature = 0.85\ntimeout_secs = 30\n\
                   system_prompt = \"hi\"\n";
        let mut form = model::from_toml(src).unwrap();
        // 放一些合法但超出 UI 推荐 DragValue 区间的值，确认没被 clamp_existing_to_range 偷改。
        form.active_reply.cooldown_secs = 9_999;
        form.segmented_reply.interval_ms_max = 25_000;
        form.segmented_reply.min_chars = 40;
        form.personas.push(model::PersonaPresetForm {
            name: "可爱".into(),
            system_prompt: "甜".into(),
            persona_extra: "乖".into(),
        });

        let expected_in_section = [
            (
                FormSection::Basic,
                vec!["会话与白名单", "兜底回复", "打开引擎与读取控制"],
            ),
            (
                FormSection::GroupChat,
                vec!["群聊回复", "主动插话（看气氛说话）"],
            ),
            (
                FormSection::Model,
                vec![
                    "智能回复（LLM）",
                    "备选模型（故障转移）",
                    "调用配额",
                    "多模态图片理解",
                ],
            ),
            (
                FormSection::Persona,
                vec!["人设提示词", "分段回复（多气泡拟真发送）"],
            ),
            (
                FormSection::RulesSafety,
                vec!["关键词与正则规则", "会话指令与管理员", "内容安全过滤"],
            ),
        ];

        for width in [780.0_f32, 560.0_f32] {
            let ctx = egui::Context::default();
            for (section, needles) in &expected_in_section {
                let mut state = ConfigState {
                    open: true,
                    tab: ConfigTab::Form,
                    text: src.into(),
                    form: form.clone(),
                    valid: true,
                    form_section: *section,
                    models_query: Default::default(),
                    balance_query: Default::default(),
                    ..ConfigState::default()
                };
                let before_form = state.form.clone();
                let mut texts = Vec::new();
                let mut last_action = None;
                let mut recall_state = crate::state::RecallSettingsState::default();
                let mut recall_out = None;
                let mut access_state = crate::state::access_control::AccessControlState::default();
                let mut access_out = None;
                for _ in 0..3 {
                    texts.clear();
                    let full = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 3200.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default()
                                .frame(egui::Frame::new().inner_margin(egui::Margin::ZERO))
                                .show(ctx, |ui| {
                                    last_action = body(
                                        ui,
                                        &mut state,
                                        &[],
                                        &std::collections::HashMap::new(),
                                        &serde_json::Value::Null,
                                        (
                                            &mut WeChatEnhanceRefs {
                                                recall_state: &mut recall_state,
                                                current_wxid: None,
                                                recall_out: &mut recall_out,
                                            },
                                            &mut AccessControlRefs {
                                                state: &mut access_state,
                                                access_out: &mut access_out,
                                                offline: false,
                                            },
                                        ),
                                    );
                                });
                        },
                    );
                    for cs in &full.shapes {
                        if let egui::epaint::Shape::Text(t) = &cs.shape {
                            texts.push(t.galley.text().to_string());
                        }
                    }
                    // epaint 的 textures_delta 必须消费掉再丢弃，否则 Drop 会 panic（不开 GPU 也要 clear）。
                    let mut tex = full.textures_delta;
                    tex.clear();
                }
                let joined = texts.join("\n");
                for tab_label in [
                    "基础与白名单",
                    "群聊与插话",
                    "模型与生成",
                    "人设与分段",
                    "规则与安全",
                ] {
                    assert!(
                        joined.contains(tab_label),
                        "宽度 {width} 分区 {section:?} 缺少二级标签 {tab_label}"
                    );
                }
                for needle in needles {
                    assert!(
                        joined.contains(needle),
                        "宽度 {width} 分区 {section:?} 缺少卡片内容 {needle}\n实际文本：{joined}"
                    );
                }
                assert!(last_action.is_none(), "纯渲染不能产生任何配置动作");
                assert!(recall_out.is_none(), "纯渲染不能产生任何增强/防撤回动作");
                assert_eq!(
                    state.form, before_form,
                    "宽度 {width} 分区 {section:?} 未点击时控件不得擅自改动表单"
                );
                assert!(!state.dirty, "纯渲染不能把配置标脏");
            }
        }
    }
    #[test]
    fn wechat_enhance_config_section_embeds_recall_and_drawing_under_config_window() {
        let src = "[recall]\nenabled = false\nall_sessions = true\nfilter_session = \"\"\ndry_run = false\nbadge_enabled = true\nbadge_text = \"已防撤回\"\nheartbeat_timeout_ms = 5000\n\n[ui_enhance]\nenabled = true\nshow_seconds = true\nshow_sender_wxid = true\nshow_group_role = true\nshow_sender_name = false\nplacement = \"beside_bubble\"\n";
        let mut recall_state = crate::state::RecallSettingsState {
            text: src.to_string(),
            form: crate::state::recall_settings::RecallGuardForm::from_toml(src).unwrap(),
            enhance_form: crate::state::recall_settings::UiEnhanceForm::from_toml(src).unwrap(),
            valid: true,
            last_validated_text: src.to_string(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        for sub in crate::state::recall_settings::WeChatEnhanceSub::ALL {
            let mut state = ConfigState {
                open: true,
                tab: ConfigTab::Form,
                text: "targets = []\n".into(),
                form_section: FormSection::WeChatEnhance,
                wechat_enhance_sub: sub,
                valid: true,
                ..ConfigState::default()
            };
            let mut recall_out = None;
            let mut action = None;
            let before_text = recall_state.text.clone();
            let out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1060.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut access_state =
                            crate::state::access_control::AccessControlState::default();
                        let mut access_out = None;
                        action = body(
                            ui,
                            &mut state,
                            &[],
                            &std::collections::HashMap::new(),
                            &serde_json::Value::Null,
                            (
                                &mut WeChatEnhanceRefs {
                                    recall_state: &mut recall_state,
                                    current_wxid: None,
                                    recall_out: &mut recall_out,
                                },
                                &mut AccessControlRefs {
                                    state: &mut access_state,
                                    access_out: &mut access_out,
                                    offline: false,
                                },
                            ),
                        );
                    });
                },
            );
            let mut shapes_text = Vec::new();
            for cs in &out.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    shapes_text.push(t.galley.text().to_string());
                }
            }
            let mut tex = out.textures_delta;
            tex.clear();
            let joined = shapes_text.join("\n");
            assert!(joined.contains("微信本体增强"), "{joined}");
            assert!(joined.contains("增强绘制"), "{joined}");
            assert!(joined.contains("防撤回 · 通道1"), "{joined}");
            assert!(joined.contains("防撤回 · 通道2"), "{joined}");
            assert!(action.is_none(), "纯渲染无 ConfigAction");
            assert!(recall_out.is_none(), "纯渲染无 RecallAction");
            assert_eq!(recall_state.text, before_text, "纯渲染不改 profile 文本");
            assert!(!recall_state.dirty);
        }
    }
}

#[cfg(test)]
mod access_control_geometry_tests {
    use super::*;

    #[test]
    fn access_section_has_no_horizontal_overflow_and_footer_stays_visible() {
        for (w, h) in [(1060.0_f32, 780.0_f32), (706.7_f32, 530.0_f32)] {
            let ctx = egui::Context::default();
            let mut state = ConfigState {
                open: true,
                tab: ConfigTab::Form,
                form_section: FormSection::AccessControl,
                ..ConfigState::default()
            };
            let mut access = crate::state::access_control::AccessControlState::default();
            access.fill_demo_fixture();
            let mut access_out = None;
            let mut recall_state = crate::state::RecallSettingsState::default();
            let mut recall_out = None;
            let mut body_max = egui::Rect::NOTHING;
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(w, h),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(egui::Margin::ZERO))
                        .show(ctx, |ui| {
                            egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(14, 12))
                                .show(ui, |ui| {
                                    ui.take_available_space();
                                    body_max = ui.max_rect();
                                    body(
                                        ui,
                                        &mut state,
                                        &[],
                                        &std::collections::HashMap::new(),
                                        &serde_json::Value::Null,
                                        (
                                            &mut WeChatEnhanceRefs {
                                                recall_state: &mut recall_state,
                                                current_wxid: None,
                                                recall_out: &mut recall_out,
                                            },
                                            &mut AccessControlRefs {
                                                state: &mut access,
                                                access_out: &mut access_out,
                                                offline: false,
                                            },
                                        ),
                                    );
                                });
                        });
                },
            );
            let mut max_shape_right = 0.0_f32;
            let mut save_rect = None;
            for cs in &full.shapes {
                let r = cs.shape.visual_bounding_rect();
                if r.width() > 0.0 {
                    max_shape_right = max_shape_right.max(r.right());
                }
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    if t.galley.text().contains("保存访问控制") {
                        save_rect = Some(cs.shape.visual_bounding_rect());
                    }
                }
            }
            assert!(
                max_shape_right <= body_max.right() + 1.0,
                "{w}x{h} 下绘制形状右边界 {max_shape_right} 超出右栏右边界 {}",
                body_max.right()
            );
            let sr = save_rect.expect("底部必须画出保存按钮");
            assert!(
                sr.bottom() <= body_max.bottom(),
                "{w}x{h} 下保存按钮 {sr:?} 超出配置窗口底边 {}",
                body_max.bottom()
            );
            let mut tex = full.textures_delta;
            tex.clear();
        }
    }
}
