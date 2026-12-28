//! 中间消息区：会话标题栏、聊天气泡与决策标签、发送输入卡片、导出与调试抽屉。

use std::borrow::Cow;

use eframe::egui;

use crate::dto::{BotStatusExt, ContextUsageExt, DecisionEvent, DecisionEventExt, MessageItem};
use crate::fmt;
use crate::state::{AppState, BotPanelTab, Bubble, Side};
use crate::theme;

/// 消息区要触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum ChatAction {
    Send {
        target: String,
        text: String,
        dry_run: bool,
    },
    /// 用户点了重读当前会话。
    Reload,
    /// 增加拉取消息数量（60 -> 120 -> 200）。
    LoadMore,
    /// 打开或发起当前会话导出备份。
    OpenBackup,
    /// 启动后台批量/多格式聊天记录导出。
    StartExport,
    /// 取消当前后台导出任务。
    CancelExport,
    /// 将当前会话加入配置的监控与白名单。
    AddToConfig { wxid: String, display: String },
    /// 切换当前会话自动回复静音状态。
    ToggleMute { target: String, muted: bool },
    /// 提前结束人工接入暂停退避。
    ClearTakeover { target: String },
    /// 打开或关闭心情/记忆/沙盒试算面板。
    ToggleBotPanel,
    /// 刷新当前会话心情档案。
    MoodRefresh { target: String },
    /// 更新对当前好友的专属称呼。
    MoodSetNickname { target: String, nickname: String },
    /// 手动调整心情值（15..=100）。
    MoodSetValue { target: String, mood: i32 },
    /// 新增一条长期记忆。
    MoodAddFact { target: String, fact: String },
    /// 删除指定下标的长期记忆。
    MoodRemoveFact { target: String, index: usize },
    /// 重置该好友全部心情与记忆。
    MoodReset { target: String },
    /// 运行安全沙盒试算。
    TestPreview {
        target: String,
        text: String,
        sender: String,
        /// `"context_only"`（只看上下文不调模型）或 `"reply"`（调模型试回）。
        mode: String,
        include_images: bool,
    },
    /// 点击非文本消息（图片/视频/文件/链接/聊天记录等）打开实时内容预览弹窗。
    OpenMedia {
        db: String,
        local_id: String,
        title: String,
    },
    /// 打开「撤回记录」弹窗并拉取最新留档（路径 A；同时展示路径 B 预留入口状态）。
    OpenRecalls,
}

/// 画消息区 + 输入框。
///
/// scroll_to_bottom 由调用方在「刚换会话 / 来了新消息」时置位 ——
/// 这个状态属于应用层，视图只负责执行。
pub fn show(ui: &mut egui::Ui, state: &mut AppState, scroll_to_bottom: bool) -> Option<ChatAction> {
    let mut action = None;

    // ── 顶部会话标题行：去掉厚重圆角描边卡片，扁平白底细线分隔，把高度留给消息流 ──
    let header_out = egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(12, 4))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().interact_size.y = 28.0;
            ui.horizontal(|ui| {
                let right_est = header_buttons_width(state);
                let left_w = (ui.available_width() - right_est - 8.0).max(90.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 30.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| show_header_left(ui, state, &mut action),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                    draw_header_buttons(ui, state, &mut action);
                });
            });
        });
    theme::bottom_hairline(ui, header_out.response.rect);
    ui.add_space(6.0);

    if let Some(a) = show_backup_bar(ui, state) {
        action = Some(a);
    }
    if let Some(a) = show_bot_panel(ui, state) {
        action = Some(a);
    }

    // 输入区用 bottom 面板从下面切，剩下的给消息列表（避免消息区为空时输入框跑上面去）。
    let input_action = egui::Panel::bottom("chat-input")
        .frame(egui::Frame::new().inner_margin(egui::Margin {
            left: 0,
            right: 0,
            top: 8,
            bottom: 0,
        }))
        .show(ui, |ui| {
            ui.take_available_width();
            show_input(ui, state)
        })
        .inner;

    let msg_action = show_messages(ui, state, scroll_to_bottom);

    if let Some(a) = msg_action {
        action = Some(a);
    }
    if let Some(a) = input_action {
        action = Some(a);
    }
    action
}

fn show_header_left(ui: &mut egui::Ui, state: &AppState, action: &mut Option<ChatAction>) {
    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
    let title = state
        .current_session()
        .map(|s| s.title().to_string())
        .unwrap_or_else(|| state.messages_target.clone());
    let title_text = if title.is_empty() {
        "未选择会话".to_string()
    } else {
        title
    };
    let title_slot_w = (ui.available_width() * 0.55).clamp(90.0, 340.0);
    ui.allocate_ui_with_layout(
        egui::vec2(title_slot_w.min(ui.available_width()), 28.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let rt = if state.current_session().is_some() {
                theme::bold(&title_text, 15.5).color(theme::TEXT)
            } else {
                theme::bold(&title_text, 14.5).color(theme::TEXT_SECONDARY)
            };
            ui.add(egui::Label::new(rt).truncate());
        },
    );

    if state.current_session().is_some() && !state.messages_note.is_empty() {
        let note_w = ui
            .painter()
            .layout_no_wrap(
                state.messages_note.clone(),
                egui::FontId::proportional(11.5),
                theme::TEXT_MUTED,
            )
            .size()
            .x
            .min(120.0);
        if ui.available_width() > note_w + 90.0 {
            ui.add(egui::Label::new(theme::caption(&state.messages_note)).truncate());
        }
    }

    if let Some(s) = state.current_session() {
        if state.is_session_watched(s) {
            theme::pill(ui, "监控中", theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER);
        }
        if state.is_session_allowed(s) == Some(false) {
            // 编辑区加了但还没保存到磁盘时，不能悄悄消失徽标让人以为引擎已放行。
            let unsaved_only = state.config.dirty && state.is_session_allowed_in_form(s);
            let label = if unsaved_only {
                "白名单未保存"
            } else {
                "不在白名单"
            };
            theme::pill(
                ui,
                label,
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            )
            .on_hover_text(if unsaved_only {
                "发送白名单只写在配置编辑区里，还没存进 bot-config.toml；引擎发送只认已保存的配置。可点下方报错条上的“加入白名单并生效”，或到“配置”里点保存。"
            } else {
                "当前已保存配置的发送白名单 allow 中没有此会话（若刚用其他方式改过配置，可重新打开配置或点重连刷新显示）。"
            });
        }
        if let Some(st) = &state.status {
            if st.bot.is_muted(&s.username) {
                theme::pill(
                    ui,
                    "已静音",
                    theme::TEXT_SECONDARY,
                    theme::BG_SUBTLE,
                    theme::BORDER,
                );
            }
            if let Some(rem) = st.bot.takeover_secs(&s.username) {
                theme::pill(
                    ui,
                    &format!("人工接管 {rem}s"),
                    theme::WARN_TEXT,
                    theme::WARN_BG,
                    theme::WARN_BORDER,
                );
                if theme::small_btn(ui, "恢复", true).clicked() {
                    *action = Some(ChatAction::ClearTakeover {
                        target: s.username.clone(),
                    });
                }
            }
        }
    }
}

/// 与 `draw_header_buttons` 保持同一组显示条件，估算右侧按钮列宽（防止窄窗互相覆盖）。
fn header_buttons_width(state: &AppState) -> f32 {
    let has_session = state.current_session().is_some();
    let mut labels: Vec<&str> = vec!["重读", "导出"];
    if !state.offline_mode {
        labels.push(if state.bot_panel.open {
            "收起调试"
        } else {
            "Bot调试"
        });
    }
    if has_session {
        labels.push("⋯");
    }
    let sum: f32 = labels
        .iter()
        .map(|l| {
            let w: f32 = l
                .chars()
                .map(|c| if c.is_ascii() { 7.0 } else { 12.0 })
                .sum();
            w + 20.0
        })
        .sum();
    sum + (labels.len().saturating_sub(1)) as f32 * 6.0 + 12.0
}

fn draw_header_buttons(ui: &mut egui::Ui, state: &AppState, action: &mut Option<ChatAction>) {
    let has_session = state.current_session().is_some();
    let busy = state.has_pending_injecting();
    if let Some(s) = state.current_session() {
        let bot_running = state.status.as_ref().is_some_and(|st| st.bot.running);
        let is_muted = state
            .status
            .as_ref()
            .is_some_and(|st| st.bot.is_muted(&s.username));
        let can_load_more = state.chat_limit < crate::state::MAX_CHAT_LIMIT;
        ui.menu_button("⋯", |ui| {
            ui.set_min_width(140.0);
            if can_load_more
                && ui
                    .add_enabled(!busy, egui::Button::new("加载更多消息"))
                    .on_hover_text(format!(
                        "当前拉取上限 {} 条，点此扩大至 {} 条",
                        state.chat_limit,
                        (state.chat_limit + 60).min(crate::state::MAX_CHAT_LIMIT)
                    ))
                    .clicked()
            {
                *action = Some(ChatAction::LoadMore);
                ui.close();
            }
            if bot_running
                && ui
                    .button(if is_muted {
                        "取消本会话静音"
                    } else {
                        "静音本会话"
                    })
                    .clicked()
            {
                *action = Some(ChatAction::ToggleMute {
                    target: s.username.clone(),
                    muted: !is_muted,
                });
                ui.close();
            }
            if ui.button("撤回记录").clicked() {
                *action = Some(ChatAction::OpenRecalls);
                ui.close();
            }
            if ui.button("复制会话 wxid").clicked() {
                crate::copy::copy(ui.ctx(), &s.username);
                ui.close();
            }
        });
    }
    if !state.offline_mode
        && theme::small_btn(
            ui,
            if state.bot_panel.open {
                "收起调试"
            } else {
                "Bot调试"
            },
            has_session,
        )
        .on_hover_text("查看/编辑好友心情记忆，或进行不发微信的回复试算")
        .clicked()
    {
        *action = Some(ChatAction::ToggleBotPanel);
    }
    if theme::small_btn(ui, "导出", has_session && state.conn.is_connected())
        .on_hover_text("导出为 HTML / Markdown / JSON / CSV / SQLite，支持图片解密与批量导出")
        .clicked()
    {
        *action = Some(ChatAction::OpenBackup);
    }
    if theme::small_btn(ui, "重读", has_session && !busy)
        .on_hover_text("重新读取当前会话的最近消息")
        .clicked()
    {
        *action = Some(ChatAction::Reload);
    }
}

fn show_messages(
    ui: &mut egui::Ui,
    state: &AppState,
    scroll_to_bottom: bool,
) -> Option<ChatAction> {
    let mut action = None;
    // 先 take_available_space 再套 Frame，保证消息少或为空时聊天底仍铺满整块剩余空间。
    ui.take_available_space();
    let frame = egui::Frame::new()
        .fill(theme::CHAT_BG)
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgb(220, 228, 223),
        ))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(14, 10));

    frame.show(ui, |ui| {
        ui.set_min_height(ui.available_height());
        if state.bubbles.is_empty() {
            show_empty_chat(ui, state);
            return;
        }

        // 锁定内容宽度等于可视宽度，防止长引用或右对齐气泡撑大 ScrollArea 后右侧溢出裁剪。
        let viewport_w = ui.available_width();
        // stick_to_bottom：新消息进来时自动贴底；用户往上翻后 egui 不会强行拽回。
        egui::ScrollArea::vertical()
            .id_salt("chat-scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_max_width(viewport_w);
                ui.set_min_width(viewport_w);
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                let now = fmt::now_unix();
                let current_session = state.current_session().map(|s| s.username.as_str());
                let has_revoke_bubble = !state.recalls.is_empty()
                    && state.bubbles.iter().any(|b| {
                        b.side() == Side::System
                            && (b.message.kind == "revoke" || b.message.type_id == 10_002)
                    });
                let recall_map: std::collections::HashMap<&str, &crate::dto::RecallItem> =
                    if has_revoke_bubble {
                        state
                            .recalls
                            .iter()
                            .filter(|r| {
                                !r.tip_local_id.is_empty()
                                    && current_session
                                        .is_none_or(|cs| r.session.is_empty() || r.session == cs)
                            })
                            .map(|r| (r.tip_local_id.as_str(), r))
                            .collect()
                    } else {
                        std::collections::HashMap::new()
                    };
                for bubble in &state.bubbles {
                    let recall = if !recall_map.is_empty()
                        && bubble.side() == Side::System
                        && (bubble.message.kind == "revoke" || bubble.message.type_id == 10_002)
                    {
                        recall_map
                            .get(bubble.message.id.to_string().as_str())
                            .copied()
                    } else {
                        None
                    };
                    if let Some(a) = draw_bubble(ui, bubble, now, recall) {
                        action = Some(a);
                    }
                }
                if scroll_to_bottom {
                    ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                }
            });
    });
    action
}

/// 聊天气泡插画（纯几何绘制：一白一绿两个圆角对话气泡，不带 emoji）。
fn draw_chat_illustration(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(96.0, 56.0), egui::Sense::hover());
    // 后方白色气泡（左上）
    let left_b = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 4.0, rect.top() + 4.0),
        egui::vec2(54.0, 34.0),
    );
    ui.painter().rect_filled(
        left_b.translate(egui::vec2(0.0, 2.0)),
        10.0,
        egui::Color32::from_rgb(214, 224, 218),
    );
    ui.painter().rect_filled(left_b, 10.0, egui::Color32::WHITE);
    for i in 0..3 {
        ui.painter().circle_filled(
            egui::pos2(left_b.left() + 15.0 + i as f32 * 12.0, left_b.center().y),
            2.6,
            theme::IDLE,
        );
    }
    // 前方浅绿气泡（右下，微微叠放）
    let right_b = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 34.0, rect.top() + 18.0),
        egui::vec2(58.0, 34.0),
    );
    ui.painter().rect_filled(
        right_b.translate(egui::vec2(0.0, 2.0)),
        10.0,
        egui::Color32::from_rgb(188, 219, 172),
    );
    ui.painter()
        .rect_filled(right_b, 10.0, egui::Color32::from_rgb(185, 238, 154));
    for w in [28.0, 18.0] {
        let y = right_b.top() + if w > 20.0 { 12.0 } else { 21.0 };
        ui.painter().line_segment(
            [
                egui::pos2(right_b.left() + 12.0, y),
                egui::pos2(right_b.left() + 12.0 + w, y),
            ],
            egui::Stroke::new(2.4, theme::ACCENT_SOLID),
        );
    }
}

fn show_empty_chat(ui: &mut egui::Ui, state: &AppState) {
    let h = ui.available_height();
    ui.add_space((h * 0.3).max(20.0));
    ui.vertical_centered(|ui| {
        draw_chat_illustration(ui);
        ui.add_space(14.0);
        if state.current_session().is_some() {
            let main = if state.messages_note.is_empty() {
                "暂无消息".to_string()
            } else {
                state.messages_note.clone()
            };
            ui.label(theme::bold(main, 15.5).color(theme::TEXT_SECONDARY));
            ui.add_space(6.0);
            ui.label(theme::caption(
                "点右上角「重读」拉取聊天记录，或点「⋯」→「加载更多消息」",
            ));
        } else {
            // 保留原提示原文「从左侧选择一个会话」，副标题补充下一步去哪
            ui.label(theme::bold("从左侧选择一个会话", 15.5).color(theme::TEXT_SECONDARY));
            ui.add_space(6.0);
            if !state.messages_note.is_empty() && state.messages_note != "从左侧选择一个会话"
            {
                ui.label(theme::caption(&state.messages_note));
                ui.add_space(3.0);
            }
            ui.label(theme::caption(
                "实时消息走零注入只读快照；已归档的历史记录可在「聊天档案」页查看",
            ));
        }
    });
}

/// 画一个气泡。
///
/// 最大宽度封顶 680（超宽屏不拉成一长条），同组气泡间距 4px、跨组 14px，
/// 拉开「谁连着说了几句」的对话节奏。
fn draw_bubble(
    ui: &mut egui::Ui,
    bubble: &Bubble,
    now: i64,
    recall: Option<&crate::dto::RecallItem>,
) -> Option<ChatAction> {
    let side = bubble.side();
    let mut action = None;

    if side == Side::System {
        ui.add_space(if bubble.show_header { 10.0 } else { 6.0 });
        ui.vertical_centered(|ui| {
            bubble_body(ui, bubble, 420.0);
            if let Some(r) = recall {
                ui.add_space(3.0);
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(255, 248, 232))
                    .stroke(egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgb(235, 210, 150),
                    ))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        let sender = if r.sender.is_empty() {
                            "原发送者"
                        } else {
                            &r.sender
                        };
                        ui.label(
                            egui::RichText::new(format!("已留档原文 · {sender}"))
                                .size(11.0)
                                .color(egui::Color32::from_rgb(148, 102, 24)),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&r.orig_text)
                                    .size(12.0)
                                    .color(theme::TEXT),
                            )
                            .wrap(),
                        );
                        if r.has_media_file && theme::small_btn(ui, "打开留档图", true).clicked()
                        {
                            #[cfg(windows)]
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(&r.orig_media_path)
                                .spawn();
                        }
                    });
            }
        });
        return None;
    }

    ui.add_space(if bubble.show_header { 11.0 } else { 3.0 });
    let row_w = ui.available_width().max(160.0);
    let max_bubble_width = (row_w * 0.68).clamp(160.0, 680.0);

    // 直接在整行宽度内按 Align::Max / Align::Min 顶部对齐，并把 max_bubble_width 传入 bubble_body，
    // 避免 right_to_left + 固定宽 allocate_ui 把右侧短气泡拉宽并顶出视口。
    let align = if side.is_self() {
        egui::Align::Max
    } else {
        egui::Align::Min
    };
    ui.allocate_ui_with_layout(
        egui::vec2(row_w, 0.0),
        egui::Layout::top_down(align),
        |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
            if bubble.show_header {
                header(ui, bubble, now, side);
            }
            action = bubble_body(ui, bubble, max_bubble_width);
            if bubble.pending_self {
                ui.label(theme::caption("发送中…"));
            }
            // 自动回复决策标签：只要气泡上有决策就画（挂在被回复的那条下面）。
            if let Some(decision) = bubble.decision.as_ref() {
                badge(ui, decision);
            }
        },
    );
    action
}

/// 气泡上方的「发送者  时间」。
///
/// 用 `LayoutJob` 放进单个 Label 绘制：既保证「名字在前、时间在后」的阅读顺序
/// 不会被外层 `right_to_left` 镜像成「时间  名字」，又让 Label 在靠右对齐列里
/// 自然右对齐、不需要手工量宽度。
fn header(ui: &mut egui::Ui, bubble: &Bubble, now: i64, side: Side) {
    if side == Side::System {
        return;
    }
    let name: &str = match side {
        Side::Mine => "我",
        _ => bubble.message.sender_label(),
    };
    let when = fmt::format_relative(bubble.message.time, now);
    let mut job = egui::text::LayoutJob::default();
    job.append(
        name,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(12.0),
            color: theme::TEXT_SECONDARY,
            ..Default::default()
        },
    );
    job.append(
        &format!("  ·  {when}"),
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.0),
            color: theme::TEXT_MUTED,
            ..Default::default()
        },
    );
    let resp = ui.add(egui::Label::new(job));
    resp.on_hover_text(fmt::format_clock(bubble.message.time, true));
}

/// `resolved_kind_label` 的零分配借用版：中文类型名与兜底「消息」均为 `'static`，
/// 未识别的 `type_name` / `kind` 直接借用消息字段，避免每个气泡每帧分配 `String`。
fn resolved_kind_label_cow(msg: &MessageItem) -> Cow<'_, str> {
    let from_kind = crate::dto::kind_zh_label(&msg.kind);
    if !from_kind.is_empty() {
        return Cow::Borrowed(from_kind);
    }
    let decoded = wxlink_message::msgtype::decode(msg.type_id as i64);
    if decoded.base == 49 && decoded.sub != 0 {
        let sub_key = wxlink_message::msgtype::app_sub_name(decoded.sub);
        let sub_zh = crate::dto::kind_zh_label(sub_key);
        if !sub_zh.is_empty() {
            return Cow::Borrowed(sub_zh);
        }
    }
    let base_key = wxlink_message::msgtype::base_name(decoded.base);
    let base_zh = crate::dto::kind_zh_label(base_key);
    if !base_zh.is_empty() {
        return Cow::Borrowed(base_zh);
    }
    if !msg.type_name.is_empty() {
        return Cow::Borrowed(msg.type_name.as_str());
    }
    if !msg.kind.is_empty() && msg.kind != "unknown" {
        return Cow::Borrowed(msg.kind.as_str());
    }
    Cow::Borrowed("消息")
}

/// 气泡本体。点击非文本消息可触发 `ChatAction::OpenMedia` 查看真实解密图片/文件/详情。
fn bubble_body(ui: &mut egui::Ui, bubble: &Bubble, max_bubble_width: f32) -> Option<ChatAction> {
    let side = bubble.side();
    if side == Side::System {
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(225, 233, 228))
            .corner_radius(egui::CornerRadius::same(11))
            .inner_margin(egui::Margin::symmetric(10, 3))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(bubble.message.body())
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                );
            });
        return None;
    }

    let text_color = if side.is_self() {
        egui::Color32::from_rgb(22, 38, 26)
    } else {
        theme::TEXT
    };
    let corner_radius = if side.is_self() {
        egui::CornerRadius {
            nw: 9,
            ne: 3,
            sw: 9,
            se: 9,
        }
    } else {
        egui::CornerRadius {
            nw: 3,
            ne: 9,
            sw: 9,
            se: 9,
        }
    };

    let mut frame = egui::Frame::new()
        .fill(if side.is_self() {
            theme::BUBBLE_SELF
        } else {
            theme::BUBBLE_OTHER
        })
        .corner_radius(corner_radius)
        .inner_margin(egui::Margin::symmetric(12, 7));
    if !side.is_self() {
        frame = frame.stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgb(223, 231, 226),
        ));
    }

    let mut action = None;
    let inner_max_w = (max_bubble_width - 24.0).max(80.0);
    let resp = frame.show(ui, |ui| {
        ui.set_max_width(inner_max_w);
        let msg = &bubble.message;
        let kind_label = resolved_kind_label_cow(msg);
        let is_plain_text = matches!(kind_label.as_ref(), "文本" | "消息");
        let quote = msg
            .quote_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        ui.vertical(|ui| {
            ui.set_max_width(inner_max_w);
            ui.spacing_mut().item_spacing.y = 4.0;
            // 引用原文独立浅底卡片
            if let Some(q) = quote {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgba_unmultiplied(15, 23, 42, 10))
                    .stroke(egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgba_unmultiplied(15, 23, 42, 18),
                    ))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_max_width((inner_max_w - 16.0).max(60.0));
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("引用：{q}"))
                                    .size(11.5)
                                    .color(theme::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                    });
            }

            let main_resp = if !is_plain_text {
                let raw_text = if msg.text.is_empty() && msg.parse_error.is_some() {
                    String::new()
                } else {
                    msg.body()
                };
                // 上方已渲染引用卡片时，去掉正文里重复的 `[引用 ...]` 前缀。
                let stripped = if quote.is_some() && kind_label.as_ref() == "引用" {
                    strip_redundant_quote_prefix(&raw_text).to_string()
                } else {
                    strip_redundant_kind_prefix(&raw_text, kind_label.as_ref())
                };
                let (fg, bg, border) = msg_kind_colors(kind_label.as_ref());
                let open_label = match kind_label.as_ref() {
                    "图片" | "照片" | "表情" => "查看",
                    "视频" | "动态视频" | "文件" => "打开",
                    _ => "详情",
                };
                let can_open = msg.id != 0;
                // 单行紧凑排版：[类型胶囊]  [去重后的摘要如 99.4KB / 22"]  [查看]
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(7.0, 2.0);
                    theme::pill(ui, kind_label.as_ref(), fg, bg, border);
                    if !stripped.is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&stripped).size(13.0).color(text_color),
                            )
                            .wrap(),
                        );
                    }
                    if can_open
                        && ui
                            .link(
                                egui::RichText::new(open_label)
                                    .size(12.0)
                                    .color(theme::ACCENT_TEXT),
                            )
                            .on_hover_text(
                                "点击读取并查看真实内容（图片解密/本机文件/链接与完整详情）",
                            )
                            .clicked()
                    {
                        action = Some(ChatAction::OpenMedia {
                            db: msg.db.clone(),
                            local_id: msg.id.to_string(),
                            title: if stripped.is_empty() {
                                kind_label.as_ref().to_string()
                            } else {
                                format!("{kind_label} · {stripped}")
                            },
                        });
                    }
                })
                .response
            } else {
                ui.add(
                    egui::Label::new(egui::RichText::new(msg.body()).size(13.5).color(text_color))
                        .wrap(),
                )
            };

            if let Some(err) = msg.parse_error.as_deref().filter(|s| !s.is_empty()) {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("解析异常：{err}"))
                            .size(11.0)
                            .color(theme::WARN_TEXT),
                    )
                    .wrap(),
                );
            }
            main_resp
        })
        .inner
    });
    let label_resp = resp.inner;
    // context_menu 菜单未打开时闭包不执行：正文/决策 log_detail 只在点击复制时构造，
    // wxid 与发送者名只借用 &str，普通帧不再为每条气泡预分配一串 String/Vec。
    label_resp.context_menu(|ui| {
        if ui.button("复制消息正文").clicked() {
            crate::copy::copy(ui.ctx(), &bubble.message.body());
            ui.close();
        }
        if let Some(wxid) = bubble.message.sender_wxid_for_copy() {
            if ui.button(format!("复制发送者 wxid（{wxid}）")).clicked() {
                crate::copy::copy(ui.ctx(), wxid);
                ui.close();
            }
        }
        let sender_name = bubble.message.sender_label();
        if ui.button(format!("复制发送者（{sender_name}）")).clicked() {
            crate::copy::copy(ui.ctx(), sender_name);
            ui.close();
        }
        if let Some(decision) = bubble.decision.as_ref() {
            if ui.button("复制自动回复决策").clicked() {
                crate::copy::copy(ui.ctx(), &decision.log_detail());
                ui.close();
            }
        }
    });
    action
}

/// 剥离后端摘要里已经与类型胶囊重复的 `[图片 ...]` / `[视频 ...]` 外壳，避免界面同时画两次类型名。
/// 上方已渲染独立引用卡片时，去掉正文中重复的 `[引用 ...]` / `[引用]` 前缀。
fn strip_redundant_quote_prefix(text: &str) -> &str {
    let t = text.trim();
    if let Some(after_open) = t.strip_prefix("[引用") {
        if let Some(idx) = after_open.find(']') {
            let head = &after_open[..idx];
            if head.is_empty() || head.starts_with([' ', '·', ':', '：']) {
                return after_open[idx + 1..].trim_start();
            }
        }
    }
    t
}

fn strip_redundant_kind_prefix(text: &str, kind_label: &str) -> String {
    let t = text.trim();
    if let Some(inner) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let inner = inner.trim();
        if inner == kind_label {
            return String::new();
        }
        if let Some(rest) = inner.strip_prefix(kind_label) {
            let rest = rest.trim_start_matches([' ', '·', ':', '：']);
            return rest.to_string();
        }
    }
    t.to_string()
}

/// 不同非文本消息类型的轻色胶囊配色。
fn msg_kind_colors(label: &str) -> (egui::Color32, egui::Color32, egui::Color32) {
    match label {
        "图片" | "照片" | "表情" | "视频" | "动态视频" | "视频号" | "直播" => (
            egui::Color32::from_rgb(29, 78, 216),
            egui::Color32::from_rgb(239, 246, 255),
            egui::Color32::from_rgb(191, 219, 254),
        ),
        "红包" | "转账" => (theme::BAD_TEXT, theme::BAD_BG, theme::BAD_BORDER),
        "文件" | "笔记" | "收藏" | "聊天记录" => {
            (theme::WARN_TEXT, theme::WARN_BG, theme::WARN_BORDER)
        }
        "语音" | "语音提醒" | "音视频通话" => {
            (theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER)
        }
        _ => (theme::TEXT_SECONDARY, theme::BG_SUBTLE, theme::BORDER),
    }
}

/// 自动回复决策胶囊：不同动作给不同语义底色（跳过用中性灰，不再和警告一样黄）。
///
/// # 为什么不能塞进正文
///
/// 塞进正文会让人以为那就是回复内容；单独胶囊一行明确表达「这是系统对这条消息的处理记录」。
fn badge(ui: &mut egui::Ui, decision: &DecisionEvent) {
    let text = decision.badge();
    let (fg, bg, border) = if decision.is_error_like() {
        (theme::BAD_TEXT, theme::BAD_BG, theme::BAD_BORDER)
    } else {
        match decision.action.as_deref().unwrap_or("") {
            "replied" | "sent" => (theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER),
            "dry_run" => (theme::WARN_TEXT, theme::WARN_BG, theme::WARN_BORDER),
            "drafted" => (
                egui::Color32::from_rgb(29, 78, 216),
                egui::Color32::from_rgb(239, 246, 255),
                egui::Color32::from_rgb(191, 219, 254),
            ),
            _ => (theme::TEXT_MUTED, theme::BG_SUBTLE, theme::BORDER),
        }
    };
    let label = egui::Frame::new()
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(11.0).color(fg));
        })
        .response;
    if decision.reason.is_some() || decision.failure.is_some() {
        // on_hover_ui 未悬停显示 tooltip 时不执行闭包，log_detail 延迟到悬停帧再算。
        label.on_hover_ui(move |ui| {
            ui.label(decision.log_detail());
        });
    }
}

/// 底部输入框 + 发送反馈条 + 发送按钮（统一白底圆角卡片容器）。
fn show_input(ui: &mut egui::Ui, state: &mut AppState) -> Option<ChatAction> {
    let connected = state.conn.is_connected();
    let has_target = state.current_session().is_some();
    let busy = state.has_pending_injecting();
    let now = std::time::Instant::now();
    let rate_rem = state.rate_limit_remaining_secs(now);
    let mut action = None;

    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            // ── 结构化发送失败 / 限流冷却提示横幅 ──
            if let Some(fb) = state.last_send_feedback.clone() {
                let mut dismiss = false;
                let kind = if rate_rem.is_some() {
                    theme::BannerKind::Warn
                } else {
                    theme::BannerKind::Error
                };
                theme::banner(ui, kind, |ui| {
                    if let Some(rem) = rate_rem {
                        ui.label(
                            egui::RichText::new(format!(
                                "限流冷却中：{}（{} 秒后可重试）",
                                fb.message, rem
                            ))
                            .size(12.5)
                            .color(theme::WARN_TEXT)
                            .strong(),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(250));
                    } else {
                        ui.label(
                            egui::RichText::new(&fb.message)
                                .size(12.5)
                                .color(theme::BAD_TEXT),
                        );
                    }
                    if fb.code == "not_allowed" {
                        if let Some(s) = state.current_session() {
                            let busy_allow = state.allow_add.is_some();
                            let label = if busy_allow {
                                "正在写入白名单…"
                            } else {
                                "加入白名单并生效"
                            };
                            if theme::small_btn(ui, label, !busy_allow)
                                .on_hover_text("只把本会话加入发送白名单 allow（不改监控名单 targets），立即保存并让引擎生效")
                                .clicked()
                            {
                                action = Some(ChatAction::AddToConfig {
                                    wxid: s.username.clone(),
                                    display: s.title().to_string(),
                                });
                            }
                        }
                    }
                    if theme::small_btn(ui, "×", true)
                        .on_hover_text("关闭提示")
                        .clicked()
                    {
                        dismiss = true;
                    }
                });
                if dismiss {
                    state.last_send_feedback = None;
                }
                ui.add_space(6.0);
            }

            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                let hint = if !connected {
                    "未连接 engine"
                } else if !has_target {
                    "先在左侧选择会话"
                } else {
                    "输入纯文本消息（Enter 发送，Shift+Enter 换行；暂未支持图片/文件发送）"
                };

                // 输入框吃掉剩余宽度，右侧按钮列固定宽、两按钮严格同宽
                let btn_col_w = 136.0;
                let edit_width = (ui.available_width() - btn_col_w - 14.0).max(120.0);

                let edit = ui.add_sized(
                    egui::vec2(edit_width, 64.0),
                    egui::TextEdit::multiline(&mut state.input)
                        .hint_text(hint)
                        .desired_rows(2),
                );

                // Enter 直接发送（剔除输入法组字与 Shift+Enter 换行）
                let entered = edit.has_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);

                let trimmed = state.input.trim();
                let can_send = connected && has_target && !busy && !trimmed.is_empty();
                let can_real_send = can_send && rate_rem.is_none();
                let send_label = match rate_rem {
                    Some(s) => format!("冷却 {s}s"),
                    None => "发送".to_string(),
                };

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.spacing_mut().interact_size.y = 26.0;
                    let send_clicked = theme::primary_button_sized(
                        ui,
                        &send_label,
                        can_real_send,
                        egui::vec2(btn_col_w, 32.0),
                    )
                    .on_hover_text(
                        "真发默认走常驻注入复用：首次发送注入一次并持续驻留（不空闲自动卸载），后续发送不再重复注入；退出 wxlink 自动卸载干净。\n读消息仍为零注入快照，不走注入。",
                    )
                    .clicked();
                    if send_clicked || (entered && can_real_send) {
                        if let Some(session) = state.current_session() {
                            let target = session.username.clone();
                            let text = std::mem::take(&mut state.input)
                                .trim_end_matches(&['\r', '\n'][..])
                                .to_string();
                            if !text.trim().is_empty() {
                                action = Some(ChatAction::Send {
                                    target,
                                    text,
                                    dry_run: false,
                                });
                            }
                        }
                    }

                    // dry-run 入口：11.5pt 字在 136 宽按钮里单行放得下，不被框边截断
                    // 仅在可用时给浅绿强调样式；禁用时走默认白底浅灰框，避免浅绿底上字变淡。
                    let mut dry_btn = egui::Button::new(
                        egui::RichText::new("试发（不发出去）")
                            .size(11.5)
                            .color(if can_send {
                                theme::ACCENT_TEXT
                            } else {
                                theme::TEXT_MUTED
                            }),
                    )
                    .corner_radius(6.0)
                    .min_size(egui::vec2(btn_col_w, 26.0));
                    if can_send {
                        dry_btn = dry_btn
                            .fill(theme::ACCENT_BG)
                            .stroke(egui::Stroke::new(1.0, theme::ACCENT_BORDER));
                    }
                    if ui
                        .add_enabled(can_send, dry_btn)
                        .on_hover_text("走完整的限流 + 决策流程，但不真的发消息")
                        .clicked()
                    {
                        if let Some(session) = state.current_session() {
                            let target = session.username.clone();
                            let text = std::mem::take(&mut state.input)
                                .trim_end_matches(&['\r', '\n'][..])
                                .to_string();
                            if !text.trim().is_empty() {
                                action = Some(ChatAction::Send {
                                    target,
                                    text,
                                    dry_run: true,
                                });
                            }
                        }
                    }
                });
            });
        });

    action
}

fn show_backup_bar(ui: &mut egui::Ui, state: &mut AppState) -> Option<ChatAction> {
    let prompt = state.backup_prompt.as_mut()?;
    let panel = &mut state.export_panel;
    let mut action = None;
    let mut close = false;

    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 28.0;
            // 第 1 行：标题 + 模式切换 + 格式选择胶囊
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                let title = if panel.batch_mode {
                    format!("批量导出 ({} 个会话)", panel.selected_targets.len())
                } else {
                    format!("导出「{}」", prompt.title)
                };
                ui.label(theme::bold(title, 13.0).color(theme::TEXT));
                ui.separator();
                if ui
                    .add_enabled(
                        !prompt.running,
                        egui::Checkbox::new(&mut panel.batch_mode, "批量选择"),
                    )
                    .changed()
                {
                    if panel.batch_mode
                        && panel.selected_targets.is_empty()
                        && !prompt.target.is_empty()
                    {
                        panel.selected_targets.insert(prompt.target.clone());
                    }
                    crate::state::sync_export_out_path_ext(
                        &mut prompt.out_path,
                        &panel.format,
                        panel.batch_mode,
                    );
                }
                ui.label(theme::caption("格式："));
                for (id, label) in [
                    ("html", "HTML(推荐)"),
                    ("markdown", "Markdown"),
                    ("json", "JSON"),
                    ("csv", "CSV"),
                    ("sqlite", "SQLite"),
                ] {
                    let selected = panel.format == id;
                    if theme::chip(ui, label, selected, !prompt.running).clicked() && !selected {
                        panel.format = id.to_string();
                        crate::state::sync_export_out_path_ext(
                            &mut prompt.out_path,
                            &panel.format,
                            panel.batch_mode,
                        );
                    }
                }
            });

            // 批量模式下展开会话多选芯片
            if panel.batch_mode {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    if theme::small_btn(ui, "全选", !prompt.running).clicked() {
                        for s in &state.sessions {
                            panel.selected_targets.insert(s.username.clone());
                        }
                    }
                    if theme::small_btn(ui, "清空", !prompt.running).clicked() {
                        panel.selected_targets.clear();
                    }
                    for s in state.sessions.iter().take(18) {
                        let picked = panel.selected_targets.contains(&s.username);
                        if theme::chip(ui, s.title(), picked, !prompt.running).clicked() {
                            if picked {
                                panel.selected_targets.remove(&s.username);
                            } else {
                                panel.selected_targets.insert(s.username.clone());
                            }
                        }
                    }
                });
            }

            // 第 2 行：高级选项 + 筛选参数
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);
                ui.add_enabled(
                    !prompt.running,
                    egui::Checkbox::new(&mut panel.include_media, "解密/复制媒体"),
                );
                ui.add_enabled(
                    !prompt.running,
                    egui::Checkbox::new(&mut panel.incremental, "增量续传"),
                );
                ui.add_enabled(
                    !prompt.running,
                    egui::Checkbox::new(&mut panel.overwrite, "允许覆盖"),
                );
                ui.label(
                    egui::RichText::new("起始：")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_enabled(
                    !prompt.running,
                    egui::TextEdit::singleline(&mut panel.after_text)
                        .desired_width(104.0)
                        .hint_text("YYYY-MM-DD"),
                );
                ui.label(
                    egui::RichText::new("V2密钥：")
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_enabled(
                    !prompt.running,
                    egui::TextEdit::singleline(&mut panel.img_key)
                        .desired_width(118.0)
                        .hint_text("可选16位ASCII"),
                );
            });

            // 第 3 行：输出路径 + 开始/取消/关闭
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let w = (ui.available_width() - 210.0).max(160.0);
                let hint = if panel.batch_mode {
                    "输出目录路径，例如 backups/"
                } else {
                    "导出文件路径，例如 backups/chat.html"
                };
                ui.add_enabled(
                    !prompt.running,
                    egui::TextEdit::singleline(&mut prompt.out_path)
                        .desired_width(w)
                        .hint_text(hint),
                );
                let has_target = if panel.batch_mode {
                    !panel.selected_targets.is_empty()
                } else {
                    !prompt.target.is_empty() || !panel.from_db.trim().is_empty()
                };
                let can_start = !prompt.running && has_target && !prompt.out_path.trim().is_empty();
                let start_label = if prompt.running {
                    "导出中…"
                } else {
                    "开始导出"
                };
                if theme::primary_button(ui, start_label, can_start).clicked() {
                    action = Some(ChatAction::StartExport);
                }
                if prompt.running
                    && theme::danger_button(
                        ui,
                        if panel.canceling {
                            "取消中…"
                        } else {
                            "取消"
                        },
                        !panel.canceling,
                    )
                    .clicked()
                {
                    action = Some(ChatAction::CancelExport);
                }
                if theme::small_btn(ui, "关闭", true).clicked() {
                    close = true;
                }
            });

            // 第 4 行：实时进度或结果反馈
            if prompt.running {
                ui.add_space(6.0);
                let frac = if panel.rows_total > 0 {
                    (panel.rows_done as f32 / panel.rows_total as f32).clamp(0.05, 1.0)
                } else {
                    0.25
                };
                let label = if panel.progress_msg.is_empty() {
                    "准备中…".to_string()
                } else {
                    format!(
                        "[{}/{}] {}",
                        panel.target_index.max(1),
                        panel.target_total.max(1),
                        panel.progress_msg
                    )
                };
                ui.scope(|ui| {
                    // ProgressBar 默认填充取 selection.bg_fill、文字取 selection.stroke.color；
                    // 这里显式给品牌绿条 + 白字，轨道用浅灰底，避免默认浅绿条上深绿字看不清。
                    ui.visuals_mut().extreme_bg_color = egui::Color32::from_rgb(229, 234, 240);
                    ui.visuals_mut().selection.stroke.color = egui::Color32::WHITE;
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .text(label)
                            .fill(theme::ACCENT_SOLID),
                    );
                });
            } else if let Some(res) = &prompt.last_result {
                ui.add_space(6.0);
                theme::subtle_box(ui, |ui| {
                    ui.horizontal_wrapped(|ui| match res {
                        Ok(msg) => {
                            ui.label(egui::RichText::new(msg).size(12.0).color(theme::OK_TEXT));
                            if !panel.media_summary.is_empty() {
                                ui.label(theme::caption(format!("({})", panel.media_summary)));
                            }
                            let open_target = if !panel.last_out_path.is_empty() {
                                panel.last_out_path.as_str()
                            } else {
                                prompt.out_path.as_str()
                            };
                            if theme::small_btn(ui, "复制路径", true).clicked() {
                                crate::copy::copy(ui.ctx(), open_target);
                            }
                            #[cfg(windows)]
                            if theme::small_btn(ui, "定位文件", true).clicked() {
                                let arg = format!("/select,{open_target}");
                                let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
                            }
                            #[cfg(windows)]
                            if (open_target.ends_with(".html")
                                || open_target.ends_with(".md")
                                || open_target.ends_with(".json")
                                || open_target.ends_with(".csv"))
                                && theme::small_btn(ui, "打开预览", true).clicked()
                            {
                                open_with_default_app(open_target);
                            }
                        }
                        Err(err) => {
                            ui.label(
                                egui::RichText::new(format!("导出失败：{err}"))
                                    .size(12.0)
                                    .color(theme::BAD_TEXT),
                            );
                        }
                    });
                });
            }
        });
    ui.add_space(8.0);

    if close {
        state.backup_prompt = None;
    }
    action
}

/// 用系统默认程序打开文件（等价于资源管理器里双击）。
#[cfg(windows)]
fn open_with_default_app(path: &str) {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // ShellExecuteW 要求 UTF-16 且以 0 结尾；路径里可能有非 ASCII（中文导出文件名很常见）
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            HWND(std::ptr::null_mut()),
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn show_bot_panel(ui: &mut egui::Ui, state: &mut AppState) -> Option<ChatAction> {
    if !state.bot_panel.open || state.offline_mode {
        return None;
    }
    let target = state.current_session()?.username.clone();
    let mut action = None;

    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                theme::segmented(
                    ui,
                    &mut state.bot_panel.tab,
                    &[
                        (BotPanelTab::Mood, "心情与记忆"),
                        (BotPanelTab::Test, "回复试算沙盒"),
                    ],
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if theme::small_btn(ui, "关闭", true).clicked() {
                        state.bot_panel.open = false;
                    }
                    if state.bot_panel.tab == BotPanelTab::Mood
                        && theme::small_btn(ui, "刷新", !state.bot_panel.mood_busy).clicked()
                    {
                        action = Some(ChatAction::MoodRefresh {
                            target: target.clone(),
                        });
                    }
                });
            });
            ui.separator();

            match state.bot_panel.tab {
                BotPanelTab::Mood => {
                    if let Some(a) = show_mood_tab(ui, state, &target) {
                        action = Some(a);
                    }
                }
                BotPanelTab::Test => {
                    if let Some(a) = show_test_tab(ui, state, &target) {
                        action = Some(a);
                    }
                }
            }
        });
    ui.add_space(8.0);
    action
}

fn show_mood_tab(ui: &mut egui::Ui, state: &mut AppState, target: &str) -> Option<ChatAction> {
    let mut action = None;
    let busy = state.bot_panel.mood_busy;
    if busy {
        ui.label(theme::caption("正在读取/同步心情与记忆…"));
    }

    match &state.bot_panel.mood_data {
        Some(Ok(d)) => {
            ui.horizontal_wrapped(|ui| {
                let fallback_title = state
                    .current_session()
                    .map(|s| s.title())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("该联系人");
                let who_label = if d.nickname.is_empty() {
                    format!(
                        "{fallback_title}（未设专属称呼 · {} · {}/100）",
                        d.tone, d.mood
                    )
                } else {
                    format!("{}（{} · {}/100）", d.nickname, d.tone, d.mood)
                };
                ui.label(theme::bold(who_label, 13.0).color(theme::TEXT));
                if !d.intimacy.is_empty() {
                    let short = d.intimacy.split('（').next().unwrap_or(&d.intimacy);
                    theme::pill(
                        ui,
                        short,
                        theme::ACCENT_TEXT,
                        theme::ACCENT_BG,
                        theme::ACCENT_BORDER,
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::danger_button(ui, "重置档案", !busy).clicked() {
                        action = Some(ChatAction::MoodReset {
                            target: target.to_string(),
                        });
                    }
                });
            });
            if !d.last_reason.is_empty() {
                ui.label(theme::caption(&d.last_reason));
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                ui.label(
                    egui::RichText::new("专属称呼：")
                        .size(12.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.bot_panel.nick_draft)
                        .desired_width(110.0)
                        .hint_text("例如 蒹葭"),
                );
                if theme::small_btn(ui, "保存", !busy).clicked() {
                    action = Some(ChatAction::MoodSetNickname {
                        target: target.to_string(),
                        nickname: state.bot_panel.nick_draft.clone(),
                    });
                }
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("心情值：")
                        .size(12.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add(egui::DragValue::new(&mut state.bot_panel.mood_slider).range(15..=100));
                if theme::small_btn(ui, "调校", !busy).clicked() {
                    action = Some(ChatAction::MoodSetValue {
                        target: target.to_string(),
                        mood: state.bot_panel.mood_slider,
                    });
                }
            });

            ui.add_space(6.0);
            let facts = d.facts.clone();
            if !facts.is_empty() {
                theme::subtle_box(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("bot-mood-facts")
                        .max_height(96.0)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for (idx, fact) in facts.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(theme::caption("•"));
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(fact).size(12.5).color(theme::TEXT),
                                        )
                                        .wrap(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::small_btn(ui, "删", !busy).clicked() {
                                                action = Some(ChatAction::MoodRemoveFact {
                                                    target: target.to_string(),
                                                    index: idx,
                                                });
                                            }
                                        },
                                    );
                                });
                            }
                        });
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let edit_w = (ui.available_width() - 92.0).max(160.0);
                ui.add(
                    egui::TextEdit::singleline(&mut state.bot_panel.fact_draft)
                        .desired_width(edit_w)
                        .hint_text("新增长期记忆（至少 4 字，如：对方忌口香菜）"),
                );
                let can_add = !busy && state.bot_panel.fact_draft.trim().chars().count() >= 4;
                if theme::small_btn(ui, "添加记忆", can_add).clicked() {
                    action = Some(ChatAction::MoodAddFact {
                        target: target.to_string(),
                        fact: state.bot_panel.fact_draft.trim().to_string(),
                    });
                }
            });
        }
        Some(Err(err)) => {
            ui.label(egui::RichText::new(err).color(theme::BAD_TEXT).size(12.5));
        }
        None => {
            ui.label(theme::caption("点右上角「刷新」加载该会话的心情与记忆"));
        }
    }
    action
}

fn show_test_tab(ui: &mut egui::Ui, state: &mut AppState, target: &str) -> Option<ChatAction> {
    let mut action = None;
    let busy = state.bot_panel.test_busy;
    // 沙盒试算要发 `bot_test` 给 engine：纯离线（无 host 特性或运行时 --offline）或断线时不画联网按钮。
    let online = !state.offline_mode && cfg!(feature = "host");

    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        ui.label(
            egui::RichText::new("发言人：")
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.bot_panel.test_sender)
                .desired_width(100.0)
                .hint_text("可选"),
        );
        ui.add_space(10.0);
        ui.label(
            egui::RichText::new("模拟消息：")
                .size(12.5)
                .color(theme::TEXT_SECONDARY),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.bot_panel.test_input)
                .desired_width(ui.available_width())
                .hint_text("输入模拟收到的消息…"),
        );
    });

    if !online {
        ui.label(theme::caption(
            "纯离线模式不支持沙盒试算（不连接 engine，不发送任何网络请求）",
        ));
        return None;
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
        ui.spacing_mut().interact_size.y = 26.0;
        let can_run = !busy && !state.bot_panel.test_input.trim().is_empty();
        let label = if busy {
            "试算中…"
        } else {
            "只看上下文（免费）"
        };
        if theme::small_btn(ui, label, can_run)
            .on_hover_text(
                "只跑门禁判定与上下文组装，不调用模型：零 token 消耗、不计 LLM 配额，不改心情/记忆",
            )
            .clicked()
        {
            action = Some(ChatAction::TestPreview {
                target: target.to_string(),
                text: state.bot_panel.test_input.trim().to_string(),
                sender: state.bot_panel.test_sender.trim().to_string(),
                mode: "context_only".into(),
                include_images: false,
            });
        }
        let reply_label = if busy {
            "试算中…"
        } else {
            "调模型试回（计配额）"
        };
        if theme::small_primary_btn(ui, reply_label, can_run)
            .on_hover_text("调用当前配置的模型生成试算回复（计入 LLM 配额）；绝不向微信发消息")
            .clicked()
        {
            action = Some(ChatAction::TestPreview {
                target: target.to_string(),
                text: state.bot_panel.test_input.trim().to_string(),
                sender: state.bot_panel.test_sender.trim().to_string(),
                mode: "reply".into(),
                include_images: state.bot_panel.test_include_images,
            });
        }
    });
    ui.add_enabled(
        !busy,
        egui::Checkbox::new(
            &mut state.bot_panel.test_include_images,
            "附带本地最近图片像素（仅「调模型试回」生效，需已开启多模态）",
        ),
    )
    .on_hover_text(
        "真实读取当前会话最近图片解密编码后发给模型试看（沙盒内处理，绝不向微信发消息）；结果区会显示实际附图张数",
    );
    ui.label(theme::caption(
        "两种试算都不会向微信发消息；「只看上下文」不调模型，「调模型试回」走配额与熔断",
    ));

    match &state.bot_panel.test_result {
        Some(Ok(res)) => {
            ui.add_space(4.0);
            theme::subtle_box(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                if let Some(note) = &res.note {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(note).color(theme::WARN_TEXT).size(12.0),
                        )
                        .wrap(),
                    );
                }
                if let Some(g) = &res.gate {
                    if !g.would_trigger {
                        let why = g
                            .reason
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or(g.blocked_by.as_deref().filter(|s| !s.trim().is_empty()))
                            .unwrap_or("未满足触发条件");
                        test_notice(
                            ui,
                            theme::BannerKind::Warn,
                            &format!(
                                "注意：按当前配置，真实消息会被门禁拦下（{why}）；下面仅为沙盒上下文/试算，不代表线上会自动触发"
                            ),
                        );
                    }
                }

                if res.images_attached > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "已真实附带 {} 张本地图片像素给模型",
                            res.images_attached
                        ))
                        .size(12.0)
                        .color(theme::ACCENT_TEXT),
                    );
                }

                let is_fallback = res.source.as_deref() == Some("fallback");
                if is_fallback || res.failure.is_some() {
                    let detail = res
                        .failure
                        .as_ref()
                        .map(|f| {
                            if f.message.trim().is_empty() {
                                f.kind.clone()
                            } else {
                                f.message.clone()
                            }
                        })
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            res.llm_disabled_reason
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                        })
                        .unwrap_or_else(|| "模型未成功返回有效输出".to_string());
                    let head = if is_fallback {
                        "当前显示的是兜底话术而非模型生成"
                    } else {
                        "模型调用失败（本次结果不代表模型实际输出）"
                    };
                    let kind = if res.failure.is_some() {
                        theme::BannerKind::Error
                    } else {
                        theme::BannerKind::Warn
                    };
                    test_notice(ui, kind, &format!("{head}。失败原因：{detail}"));
                }

                if res.llm_enabled == Some(false) {
                    if let Some(why) = res
                        .llm_disabled_reason
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        // 若上面 failure 提示已经逐字带出了同一原因，就不重复刷屏。
                        let already_shown = res
                            .failure
                            .as_ref()
                            .is_some_and(|f| f.message.contains(why));
                        if !already_shown {
                            test_notice(ui, theme::BannerKind::Warn, &format!("LLM 未启用：{why}"));
                        }
                    }
                }

                if state.bot_panel.test_result_mode.as_deref() == Some("context_only") {
                    ui.label(theme::caption(format!(
                        "本次为「只看上下文」模式：未调用模型（零配额） · 识别发言人: {}",
                        res.speaker
                    )));
                } else {
                    ui.horizontal_wrapped(|ui| {
                        let src = res.source.as_deref().unwrap_or("无命中");
                        ui.label(theme::caption(format!(
                            "判定[{src} · 识别发言人: {}]:",
                            res.speaker
                        )));
                        let reply = res.reply.as_deref().unwrap_or("（沉默，未命中规则/兜底）");
                        ui.label(theme::bold(reply, 13.0).color(theme::TEXT));
                        if let Some(ms) = res.llm_ms {
                            ui.label(theme::caption(format!(
                                "（{}）",
                                fmt::format_duration_ms(ms)
                            )));
                        }
                    });
                }
                if !res.system_preview.is_empty() {
                    ui.collapsing("查看上下文组装与 System Prompt 预览", |ui| {
                        if let Some(c) = &res.context {
                            ui.label(theme::caption(c.summary()));
                        }
                        egui::ScrollArea::vertical()
                            .id_salt("bot-test-sys-preview")
                            .max_height(90.0)
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(&res.system_preview)
                                        .monospace()
                                        .size(12.0),
                                );
                            });
                    });
                }
                if !res.messages_preview.is_empty() {
                    egui::CollapsingHeader::new(
                        egui::RichText::new(format!(
                            "查看完整模型消息（{} 条）",
                            res.messages_preview.len()
                        ))
                        .size(12.5)
                        .color(theme::TEXT),
                    )
                    .id_salt("bot-test-full-messages")
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("bot-test-messages-list")
                            .max_height(112.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                for (idx, m) in res.messages_preview.iter().enumerate() {
                                    egui::Frame::new()
                                        .fill(theme::BG_SURFACE)
                                        .stroke(egui::Stroke::new(1.0, theme::BORDER))
                                        .corner_radius(6.0)
                                        .inner_margin(egui::Margin::symmetric(8, 3))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            let role_color = match m.role.as_str() {
                                                "system" => theme::ACCENT_TEXT,
                                                "user" => theme::TEXT,
                                                "assistant" => theme::WARN_TEXT,
                                                _ => theme::TEXT_SECONDARY,
                                            };
                                            ui.label(
                                                egui::RichText::new(format!("[{}]", m.role))
                                                    .monospace()
                                                    .size(11.5)
                                                    .color(role_color),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&m.content)
                                                        .size(12.0)
                                                        .color(theme::TEXT),
                                                )
                                                .wrap(),
                                            );
                                        });
                                    if idx + 1 < res.messages_preview.len() {
                                        ui.add_space(4.0);
                                    }
                                }
                            });
                    });
                }
            });
        }
        Some(Err(err)) => {
            ui.add(
                egui::Label::new(egui::RichText::new(err).color(theme::BAD_TEXT).size(12.5)).wrap(),
            );
        }
        None => {
            ui.label(theme::caption(
                "安全试算模式：结合当前会话历史、好友记忆与人设预览回复，不会发出消息",
            ));
        }
    }
    action
}

/// 试算结果里的语义提示条（内部用可换行 `Label`，避免长门禁原因或模型错误撑破面板宽度）。
fn test_notice(ui: &mut egui::Ui, kind: theme::BannerKind, text: &str) {
    egui::Frame::new()
        .fill(kind.bg())
        .stroke(egui::Stroke::new(1.0, kind.border()))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(kind.fg())).wrap());
        });
}

#[cfg(test)]
mod tests {
    use super::strip_redundant_kind_prefix;

    #[test]
    fn strip_redundant_kind_prefix_removes_duplicate_bracketed_type_name() {
        assert_eq!(
            strip_redundant_kind_prefix("[图片 99.4KB]", "图片"),
            "99.4KB"
        );
        assert_eq!(strip_redundant_kind_prefix("[视频 22\"]", "视频"), "22\"");
        assert_eq!(strip_redundant_kind_prefix("[语音 5\"]", "语音"), "5\"");
        assert_eq!(strip_redundant_kind_prefix("[图片]", "图片"), "");
        assert_eq!(
            strip_redundant_kind_prefix("[链接] 标题", "链接"),
            "[链接] 标题"
        );
        assert_eq!(strip_redundant_kind_prefix("合同.pdf", "文件"), "合同.pdf");
    }

    #[test]
    fn strip_redundant_quote_prefix_removes_duplicate_bracketed_quote_header() {
        assert_eq!(
            super::strip_redundant_quote_prefix(
                "[引用 卢玮纲 旅管] 你这路线手打的还是怎么操作ai给你生成"
            ),
            "你这路线手打的还是怎么操作ai给你生成"
        );
        assert_eq!(super::strip_redundant_quote_prefix("[引用] 好的"), "好的");
        assert_eq!(super::strip_redundant_quote_prefix("[引用]"), "");
        assert_eq!(super::strip_redundant_quote_prefix("普通文本"), "普通文本");
    }
}

#[cfg(test)]
mod perf_tests {
    use std::borrow::Cow;
    use std::hint::black_box;
    use std::time::Instant;

    use eframe::egui;
    use wxlink_ipc::dto::DecisionFailureDto;

    use super::{draw_bubble, resolved_kind_label_cow};
    use crate::dto::{DecisionEvent, DecisionEventExt, MessageItem};
    use crate::state::{Bubble, Side};

    const KNOWN_KINDS: &[&str] = &[
        "text",
        "image",
        "video",
        "video_link",
        "voice",
        "voice_remind",
        "emoji",
        "wxlink_emoji",
        "file",
        "link",
        "wxlink",
        "music",
        "location",
        "card",
        "quote",
        "chat_record",
        "miniprogram",
        "miniprogram_h5",
        "miniprogram_video",
        "miniprogram_finder",
        "miniprogram_card",
        "miniprogram_shop",
        "miniprogram_notice",
        "redpacket",
        "redpacket_cover",
        "redpacket_exclusive",
        "funds",
        "revoke",
        "pat",
        "system",
        "voip",
        "friend_request",
        "finder_feed",
        "live",
        "sns_video",
        "group_invite",
        "note",
        "collect",
        "pushmail",
        "product",
        "product_pin",
        "product_view",
        "wxphoto",
        "postage_stamp",
        "app",
        "app_other",
        "misc",
    ];

    const TYPE_IDS: &[u64] = &[
        0,
        1,
        3,
        34,
        37,
        42,
        43,
        47,
        48,
        49,
        50,
        66,
        10000,
        10002,
        999_999,
        (1_u64 << 32) | 49,
        (3_u64 << 32) | 49,
        (4_u64 << 32) | 49,
        (5_u64 << 32) | 49,
        (47_u64 << 32) | 49,
        (57_u64 << 32) | 49,
        (99999_u64 << 32) | 49,
        244_813_135_921,
        u64::MAX,
        (u64::MAX >> 1) | 3,
    ];

    type CopyQuad = (String, String, Option<String>, Option<String>);

    struct SplitMix64 {
        state: u64,
    }

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn index(&mut self, len: usize) -> usize {
            (self.next_u64() % len as u64) as usize
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.index(items.len())]
        }

        fn coin(&mut self) -> bool {
            self.next_u64() & 1 != 0
        }
    }

    fn random_opt_text(rng: &mut SplitMix64, choices: &[&str]) -> Option<String> {
        if rng.coin() {
            Some(rng.pick(choices).to_string())
        } else {
            None
        }
    }

    fn random_decision(rng: &mut SplitMix64) -> DecisionEvent {
        let action = random_opt_text(
            rng,
            &[
                "replied",
                "skipped",
                "failed",
                "dry_run",
                "drafted",
                "rejected",
                "",
                "other_action",
            ],
        );
        let source = random_opt_text(
            rng,
            &[
                "llm",
                "exact",
                "contains",
                "regex",
                "command",
                "fallback",
                "none",
                "other_src",
                "",
            ],
        );
        let reason = random_opt_text(
            rng,
            &[
                "",
                "   ",
                "正常跳过原因",
                "模型调用失败：请求超时",
                "与失败详情完全相同的一段文字内容",
                "这是一段明显超过四十个字符上限的长原因说明，用来覆盖截断省略号与去重判断分支",
            ],
        );
        let failure = if rng.coin() {
            Some(DecisionFailureDto {
                kind: rng.pick(&["timeout", "http", "network", ""]).to_string(),
                message: rng
                    .pick(&[
                        "",
                        "   ",
                        "与失败详情完全相同的一段文字内容",
                        "网络超时（重试 3 次）",
                        "错误码 500 \"internal\"",
                    ])
                    .to_string(),
            })
        } else {
            None
        };
        DecisionEvent {
            action,
            source,
            reason,
            llm_ms: if rng.coin() {
                Some(rng.next_u64() % 30_000)
            } else {
                None
            },
            failure,
            ..Default::default()
        }
    }

    fn legacy_prebuilt_quad(msg: &MessageItem, decision: Option<&DecisionEvent>) -> CopyQuad {
        (
            msg.body(),
            msg.sender_label().to_string(),
            msg.sender_wxid_for_copy().map(str::to_string),
            decision.map(|d| d.log_detail()),
        )
    }

    fn legacy_menu_items(quad: &CopyQuad) -> Vec<(String, String)> {
        let (body_text, sender_name, sender_wxid, dec_copy) = quad;
        let mut items = Vec::with_capacity(4);
        items.push(("复制消息正文".to_string(), body_text.clone()));
        if let Some(wxid) = sender_wxid {
            items.push((format!("复制发送者 wxid（{wxid}）"), wxid.clone()));
        }
        items.push((format!("复制发送者（{sender_name}）"), sender_name.clone()));
        if let Some(dec) = dec_copy {
            items.push(("复制自动回复决策".to_string(), dec.clone()));
        }
        items
    }

    /// 菜单刚打开（未点任何按钮）时闭包需要算出的按钮文案：不触发 body() 或 log_detail()。
    fn lazy_menu_labels_on_open(bubble: &Bubble) -> Vec<String> {
        let mut labels = Vec::with_capacity(4);
        labels.push("复制消息正文".to_string());
        if let Some(wxid) = bubble.message.sender_wxid_for_copy() {
            labels.push(format!("复制发送者 wxid（{wxid}）"));
        }
        let sender_name = bubble.message.sender_label();
        labels.push(format!("复制发送者（{sender_name}）"));
        if bubble.decision.is_some() {
            labels.push("复制自动回复决策".to_string());
        }
        labels
    }

    /// 模拟菜单打开后依次触发每个可见按钮的复制分支，返回按顺序排列的 (按钮文案, 复制文本)。
    fn lazy_menu_click_entries(bubble: &Bubble) -> Vec<(String, String)> {
        let mut items = Vec::with_capacity(4);
        items.push(("复制消息正文".to_string(), bubble.message.body()));
        if let Some(wxid) = bubble.message.sender_wxid_for_copy() {
            items.push((format!("复制发送者 wxid（{wxid}）"), wxid.to_string()));
        }
        let sender_name = bubble.message.sender_label();
        items.push((
            format!("复制发送者（{sender_name}）"),
            sender_name.to_string(),
        ));
        if let Some(decision) = bubble.decision.as_ref() {
            items.push(("复制自动回复决策".to_string(), decision.log_detail()));
        }
        items
    }

    #[test]
    fn context_menu_lazy_values_match_legacy_prebuilt_20000_cases() {
        let mut rng = SplitMix64 {
            state: 0x2026_1227_4B1B_5EED,
        };
        let mut kind_pool: Vec<&str> = KNOWN_KINDS.to_vec();
        for extra in [
            "",
            "unknown",
            "custom_kind",
            "app_47",
            "text ",
            "TEXT",
            "文本",
        ] {
            kind_pool.push(extra);
        }
        let text_samples = [
            "",
            "你好，世界",
            "首行\n第二行\r\n第三行\t制表符",
            "带 \"英文双引号\" 与「中文引号」的文本",
            "[图片 99.4KB]",
            "一二三四五六七八九十，正文长度测试：abcdef0123456789，重复片段用于覆盖多字节边界。一二三四五六七八九十。",
        ];
        let mut coverage_empty_text = 0usize;
        let mut coverage_parse_error = 0usize;
        let mut coverage_quote = 0usize;
        let mut coverage_wxid_none = 0usize;
        let mut coverage_dec = 0usize;

        for _ in 0..2_000 {
            let is_self = rng.coin();
            let kind = rng.pick(&kind_pool).to_string();
            let text = rng.pick(&text_samples).to_string();
            let parse_error =
                random_opt_text(&mut rng, &["", "zstd 解压失败", "bad \"xml\"", "  "]);
            let quote_text =
                random_opt_text(&mut rng, &["", "  ", "引用原文片段", "  首尾空白引用  "]);
            let sender_wxid = random_opt_text(
                &mut rng,
                &["", "   ", "wxid_copy_001", "  wxid_trimmed  ", "filehelper"],
            );
            let group_sender = random_opt_text(
                &mut rng,
                &["", "wxid_groupmember_9", "群昵称张三", "  李四  "],
            );
            let msg = MessageItem {
                id: (rng.next_u64() % 100_000) as i64,
                time: 1_700_000_000 + (rng.next_u64() % 1_000_000) as i64,
                type_id: TYPE_IDS[rng.index(TYPE_IDS.len())],
                type_name: String::new(),
                kind,
                text,
                is_self,
                sender_id: format!("sender_{}", rng.next_u64() % 10),
                sender_wxid,
                sender: rng
                    .pick(&["", "我", "对方昵称", "wxid_raw_sender", "成员昵称"])
                    .to_string(),
                group_sender,
                db: "Msg_perf".to_string(),
                quote_text,
                parse_error,
            };
            if msg.text.is_empty() {
                coverage_empty_text += 1;
            }
            if msg.parse_error.is_some() {
                coverage_parse_error += 1;
            }
            if msg.quote_text.is_some() {
                coverage_quote += 1;
            }
            if msg.sender_wxid_for_copy().is_none() {
                coverage_wxid_none += 1;
            }
            let side = if msg.is_self || msg.sender == "我" {
                Side::Mine
            } else if msg.is_system_message() {
                Side::System
            } else {
                Side::Other
            };
            let decision = if rng.index(100) < 55 {
                coverage_dec += 1;
                Some(random_decision(&mut rng))
            } else {
                None
            };
            let bubble = Bubble {
                message: msg,
                decision,
                show_header: rng.coin(),
                side,
                pending_self: rng.coin(),
            };

            let legacy_quad = legacy_prebuilt_quad(&bubble.message, bubble.decision.as_ref());
            let legacy_items = legacy_menu_items(&legacy_quad);
            let lazy_items = lazy_menu_click_entries(&bubble);

            let lazy_quad: CopyQuad = (
                bubble.message.body(),
                bubble.message.sender_label().to_string(),
                bubble.message.sender_wxid_for_copy().map(str::to_string),
                bubble.decision.as_ref().map(|d| d.log_detail()),
            );
            assert_eq!(lazy_quad, legacy_quad, "闭包内四件套与旧预构造四元组不一致");
            assert_eq!(
                lazy_items, legacy_items,
                "菜单按钮顺序/条件/文案/复制文本不一致"
            );

            let legacy_labels: Vec<String> = legacy_items.iter().map(|(l, _)| l.clone()).collect();
            let lazy_labels_vec: Vec<String> = lazy_items.iter().map(|(l, _)| l.clone()).collect();
            let legacy_copies: Vec<String> = legacy_items.iter().map(|(_, p)| p.clone()).collect();
            let lazy_copies: Vec<String> = lazy_items.iter().map(|(_, p)| p.clone()).collect();
            assert_eq!(
                lazy_menu_labels_on_open(&bubble),
                legacy_labels,
                "菜单打开未点击时文案不一致"
            );
            assert_eq!(lazy_labels_vec, legacy_labels, "Vec<String> 菜单文案不一致");
            assert_eq!(
                lazy_copies, legacy_copies,
                "Vec<String> 复制内容逐字节不一致"
            );

            if let Some(d) = bubble
                .decision
                .as_ref()
                .filter(|d| d.reason.is_some() || d.failure.is_some())
            {
                let precomputed_detail = d.log_detail();
                let hover_closure = || d.log_detail();
                assert_eq!(
                    hover_closure(),
                    precomputed_detail,
                    "badge 悬停闭包 log_detail 不一致"
                );
            }

            for side_case in [Side::Mine, Side::Other, Side::System] {
                let legacy_name = match side_case {
                    Side::Mine => "我".to_string(),
                    _ => bubble.message.sender_label().to_string(),
                };
                let lazy_name: &str = match side_case {
                    Side::Mine => "我",
                    _ => bubble.message.sender_label(),
                };
                assert_eq!(lazy_name, legacy_name.as_str(), "header 借用发送者名不一致");
            }
        }

        assert!(
            coverage_empty_text > 100,
            "空 text 覆盖不足: {coverage_empty_text}"
        );
        assert!(
            coverage_parse_error > 500,
            "parse_error 覆盖不足: {coverage_parse_error}"
        );
        assert!(
            coverage_quote > 500,
            "quote_text 覆盖不足: {coverage_quote}"
        );
        assert!(
            coverage_wxid_none > 500,
            "无 wxid 覆盖不足: {coverage_wxid_none}"
        );
        assert!(coverage_dec > 800, "DecisionEvent 覆盖不足: {coverage_dec}");
        println!("2,000 组 MessageItem/DecisionEvent 菜单与悬停延迟取值逐字节对拍全部通过");
    }

    #[test]
    fn kind_label_cow_matches_resolved_for_known_and_unknown_kinds() {
        let mut kinds: Vec<String> = KNOWN_KINDS.iter().map(|s| (*s).to_string()).collect();
        for extra in [
            "",
            "unknown",
            "custom_kind",
            "app_47",
            "app_999",
            "TEXT",
            " text",
            "文本",
        ] {
            kinds.push(extra.to_string());
        }
        let type_ids = [
            0_u64,
            1,
            3,
            34,
            49,
            10000,
            10002,
            999_999,
            (1_u64 << 32) | 49,
            (3_u64 << 32) | 49,
            (5_u64 << 32) | 49,
            (19_u64 << 32) | 49,
            (47_u64 << 32) | 49,
            (57_u64 << 32) | 49,
            (99999_u64 << 32) | 49,
            244_813_135_921,
            u64::MAX,
            u64::MAX >> 1,
        ];
        let type_names = ["", "自定义类型", "unknown", "图片", "  带空格类型名  "];
        let mut checked = 0usize;

        for kind in &kinds {
            for type_id in type_ids {
                for type_name in type_names {
                    let msg = MessageItem {
                        kind: kind.clone(),
                        type_id,
                        type_name: type_name.to_string(),
                        ..Default::default()
                    };
                    let expected = msg.resolved_kind_label();
                    let cow: Cow<'_, str> = resolved_kind_label_cow(&msg);
                    assert_eq!(
                        cow.as_ref(),
                        expected.as_str(),
                        "kind={kind:?} type_id={type_id} type_name={type_name:?} 不一致"
                    );
                    assert!(
                        matches!(&cow, Cow::Borrowed(_)),
                        "Cow 应始终借用而不分配堆内存: {cow:?}"
                    );
                    checked += 1;
                }
            }
        }

        let bases = [
            0_i64, 1, 3, 34, 37, 42, 43, 47, 48, 49, 50, 66, 35, 10000, 10002, 12345,
        ];
        let subs = [
            0_i64, 1, 3, 4, 5, 6, 7, 8, 9, 10, 13, 17, 19, 20, 21, 33, 44, 47, 57, 62, 124, 2000,
            2001, 9999,
        ];
        for base in bases {
            for sub in subs {
                let raw_type = ((sub as u64) << 32) | (base as u64);
                for kind in ["", "unknown", "text"] {
                    let msg = MessageItem {
                        kind: kind.to_string(),
                        type_id: raw_type,
                        type_name: String::new(),
                        ..Default::default()
                    };
                    let cow = resolved_kind_label_cow(&msg);
                    assert_eq!(cow.as_ref(), msg.resolved_kind_label());
                    checked += 1;
                }
            }
        }
        assert_eq!(
            checked,
            kinds.len() * type_ids.len() * type_names.len() + bases.len() * subs.len() * 3
        );
        for known in KNOWN_KINDS {
            assert!(
                !crate::dto::kind_zh_label(known).is_empty(),
                "已知 kind 未命中映射: {known}"
            );
        }
        println!("kind_label Cow 与 resolved_kind_label 全组合对拍通过，共 {checked} 组（全部零分配 Borrowed）");
    }

    fn make_render_bubbles() -> Vec<Bubble> {
        let kinds = [
            "text",
            "image",
            "video",
            "file",
            "quote",
            "unknown_custom",
            "",
            "app",
        ];
        let mut bubbles = Vec::with_capacity(24);
        for i in 0..24 {
            let kind = kinds[i % kinds.len()];
            let is_self = i % 5 == 0;
            let is_system = i % 7 == 6;
            let type_id: u64 = if is_system {
                10000
            } else if kind == "quote" {
                (57_u64 << 32) | 49
            } else {
                49
            };
            let text = if is_system {
                "张三邀请李四加入了群聊".to_string()
            } else if i % 3 == 0 {
                format!("唯一正文标记PERF_TEST_BODY_{i} 第 {i} 条消息")
            } else if kind == "image" {
                String::new()
            } else {
                format!("消息内容 {i} [图片] 前缀测试")
            };
            let msg = MessageItem {
                id: (i as i64) + 1,
                time: 1_700_000_000 + (i as i64) * 65,
                type_id,
                type_name: if kind == "unknown_custom" {
                    "自定义卡片".to_string()
                } else {
                    String::new()
                },
                kind: if is_system {
                    "system".to_string()
                } else {
                    kind.to_string()
                },
                text,
                is_self,
                sender_id: format!("sender_{i}"),
                sender: if is_self {
                    "我".to_string()
                } else {
                    format!("测试昵称{i}")
                },
                sender_wxid: if is_self {
                    None
                } else {
                    Some(format!("wxid_test_{i}"))
                },
                group_sender: if i % 4 == 1 {
                    Some(format!("wxid_group_{i}"))
                } else {
                    None
                },
                db: "Msg_000".to_string(),
                quote_text: if i % 4 == 0 && !is_system {
                    Some("引用原文标记".to_string())
                } else {
                    None
                },
                parse_error: if i % 6 == 2 {
                    Some("模拟解析失败".to_string())
                } else {
                    None
                },
            };
            let decision = match i % 6 {
                0 => None,
                1 => Some(DecisionEvent {
                    action: Some("replied".to_string()),
                    source: Some("llm".to_string()),
                    llm_ms: Some(1234),
                    ..Default::default()
                }),
                2 => Some(DecisionEvent {
                    action: Some("skipped".to_string()),
                    source: Some("exact".to_string()),
                    reason: Some(format!("命中关键词规则 {i}")),
                    ..Default::default()
                }),
                3 => Some(DecisionEvent {
                    action: Some("failed".to_string()),
                    source: Some("llm".to_string()),
                    failure: Some(DecisionFailureDto {
                        kind: "http".to_string(),
                        message: format!("模型接口返回错误 {i}"),
                    }),
                    ..Default::default()
                }),
                4 => Some(DecisionEvent {
                    action: Some("skipped".to_string()),
                    source: Some("llm".to_string()),
                    reason: Some("模型调用失败：网络超时".to_string()),
                    failure: Some(DecisionFailureDto {
                        kind: "network".to_string(),
                        message: format!("连接超时 {i}"),
                    }),
                    ..Default::default()
                }),
                _ => Some(DecisionEvent {
                    action: Some("dry_run".to_string()),
                    source: Some("fallback".to_string()),
                    ..Default::default()
                }),
            };
            let side = if is_self {
                Side::Mine
            } else if is_system {
                Side::System
            } else {
                Side::Other
            };
            bubbles.push(Bubble {
                message: msg,
                decision,
                show_header: i % 3 != 1,
                side,
                pending_self: is_self && i % 2 == 0,
            });
        }
        bubbles
    }

    #[test]
    fn bubble_render_60_unclicked_frames_has_no_action_or_menu_labels() {
        let ctx = egui::Context::default();
        let bubbles = make_render_bubbles();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 3600.0),
            )),
            ..Default::default()
        };
        let now = 1_700_000_500_i64;
        let mut marker_rects = Vec::with_capacity(60);

        for frame in 0..60 {
            let mut action = None;
            let full = ctx.run_ui(raw.clone(), |ui| {
                for b in &bubbles {
                    let got = draw_bubble(ui, b, now, None);
                    if got.is_some() {
                        action = got;
                    }
                }
            });
            assert_eq!(
                action, None,
                "第 {frame} 帧未点击菜单时不应产生任何 ChatAction"
            );

            let mut texts = Vec::new();
            let mut marker_rect = None;
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    let text = t.galley.text();
                    texts.push(text.to_string());
                    if text == "唯一正文标记PERF_TEST_BODY_0 第 0 条消息" {
                        marker_rect = Some(t.visual_bounding_rect());
                    }
                }
            }
            for text in &texts {
                assert!(
                    text != "复制消息正文"
                        && text != "复制自动回复决策"
                        && !text.starts_with("复制发送者 wxid（")
                        && !text.starts_with("复制发送者（"),
                    "菜单未打开时不应渲染右键菜单项: {text}"
                );
            }
            let joined = texts.join("\n");
            assert!(
                joined.contains("引用：引用原文标记"),
                "引用卡片文案应照常绘制"
            );
            assert!(
                joined.contains("解析异常：模拟解析失败"),
                "解析异常提示应照常绘制"
            );
            assert!(
                joined.contains("测试昵称2"),
                "对方 header 发送者名应照常绘制"
            );
            let Some(rect) = marker_rect else {
                panic!("第 {frame} 帧应能找到正文标签矩形");
            };
            marker_rects.push(rect);

            let mut tex = full.textures_delta;
            tex.clear();
        }

        let r3 = marker_rects[3];
        let r59 = marker_rects[59];
        assert!(
            (r3.left() - r59.left()).abs() < 0.01
                && (r3.top() - r59.top()).abs() < 0.01
                && (r3.width() - r59.width()).abs() < 0.01
                && (r3.height() - r59.height()).abs() < 0.01,
            "60 帧无输入下气泡位置尺寸应稳定: 第3帧 {r3:?} vs 第59帧 {r59:?}"
        );
    }

    fn bench_closed_legacy_prebuild(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let body_text = b.message.body();
            let sender_name = b.message.sender_label().to_string();
            let sender_wxid = b.message.sender_wxid_for_copy().map(str::to_string);
            let dec_copy = b.decision.as_ref().map(|d| d.log_detail());
            checksum = checksum.wrapping_add(
                body_text.len()
                    + sender_name.len()
                    + sender_wxid.as_deref().map_or(0, str::len)
                    + dec_copy.as_deref().map_or(0, str::len),
            );
            black_box((body_text, sender_name, sender_wxid, dec_copy));
        }
        checksum
    }

    fn bench_closed_lazy_zero_prebuild(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            // context_menu 菜单未打开时闭包不执行：只捕获 &Bubble 引用，0 次 String/Vec 分配。
            let captured = black_box(b);
            checksum = checksum.wrapping_add(captured.message.text.len());
        }
        checksum
    }

    fn bench_open_legacy_no_click(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let body_text = b.message.body();
            let sender_name = b.message.sender_label().to_string();
            let sender_wxid = b.message.sender_wxid_for_copy().map(str::to_string);
            let dec_copy = b.decision.as_ref().map(|d| d.log_detail());
            let label_body = "复制消息正文".to_string();
            let label_wxid = sender_wxid
                .as_deref()
                .map(|w| format!("复制发送者 wxid（{w}）"));
            let label_sender = format!("复制发送者（{sender_name}）");
            let label_dec = dec_copy.as_ref().map(|_| "复制自动回复决策".to_string());
            checksum = checksum.wrapping_add(
                body_text.len()
                    + sender_name.len()
                    + sender_wxid.as_deref().map_or(0, str::len)
                    + dec_copy.as_deref().map_or(0, str::len)
                    + label_body.len()
                    + label_wxid.as_deref().map_or(0, str::len)
                    + label_sender.len()
                    + label_dec.as_deref().map_or(0, str::len),
            );
            black_box((
                body_text,
                sender_name,
                sender_wxid,
                dec_copy,
                label_body,
                label_wxid,
                label_sender,
                label_dec,
            ));
        }
        checksum
    }

    fn bench_open_lazy_no_click(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let label_body = "复制消息正文".to_string();
            let label_wxid = b
                .message
                .sender_wxid_for_copy()
                .map(|w| format!("复制发送者 wxid（{w}）"));
            let sender_name = b.message.sender_label();
            let label_sender = format!("复制发送者（{sender_name}）");
            let label_dec = b.decision.as_ref().map(|_| "复制自动回复决策".to_string());
            checksum = checksum.wrapping_add(
                label_body.len()
                    + label_wxid.as_deref().map_or(0, str::len)
                    + label_sender.len()
                    + label_dec.as_deref().map_or(0, str::len),
            );
            black_box((label_body, label_wxid, label_sender, label_dec));
        }
        checksum
    }

    fn bench_open_lazy_click_all(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let label_body = "复制消息正文".to_string();
            let wxid = b.message.sender_wxid_for_copy();
            let label_wxid = wxid.map(|w| format!("复制发送者 wxid（{w}）"));
            let sender_name = b.message.sender_label();
            let label_sender = format!("复制发送者（{sender_name}）");
            let label_dec = b.decision.as_ref().map(|_| "复制自动回复决策".to_string());

            // 点击分支内才构造 body() 与 log_detail()；wxid 与 sender 直接借用 &str 传给 copy。
            let click_body = b.message.body();
            let click_dec = b.decision.as_ref().map(|d| d.log_detail());
            checksum = checksum.wrapping_add(
                label_body.len()
                    + label_wxid.as_deref().map_or(0, str::len)
                    + label_sender.len()
                    + label_dec.as_deref().map_or(0, str::len)
                    + click_body.len()
                    + wxid.map_or(0, str::len)
                    + sender_name.len()
                    + click_dec.as_deref().map_or(0, str::len),
            );
            black_box((
                label_body,
                label_wxid,
                label_sender,
                label_dec,
                click_body,
                click_dec,
            ));
        }
        checksum
    }

    fn bench_kind_label_owned(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let label = b.message.resolved_kind_label();
            checksum = checksum.wrapping_add(label.len());
            black_box(label);
        }
        checksum
    }

    fn bench_kind_label_cow(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let label = resolved_kind_label_cow(&b.message);
            checksum = checksum.wrapping_add(label.len());
            black_box(label);
        }
        checksum
    }

    fn bench_header_name_owned(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let name = match b.side() {
                Side::Mine => "我".to_string(),
                _ => b.message.sender_label().to_string(),
            };
            checksum = checksum.wrapping_add(name.len());
            black_box(name);
        }
        checksum
    }

    fn bench_header_name_borrowed(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            let name: &str = match b.side() {
                Side::Mine => "我",
                _ => b.message.sender_label(),
            };
            checksum = checksum.wrapping_add(name.len());
            black_box(name);
        }
        checksum
    }

    fn bench_badge_hover_prebuild(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            if let Some(d) = b
                .decision
                .as_ref()
                .filter(|d| d.reason.is_some() || d.failure.is_some())
            {
                let detail = d.log_detail();
                checksum = checksum.wrapping_add(detail.len());
                black_box(detail);
            }
        }
        checksum
    }

    fn bench_badge_hover_lazy(bubbles: &[Bubble]) -> usize {
        let mut checksum = 0usize;
        for b in bubbles {
            // 未悬停时 on_hover_ui 闭包不执行：只借用已有引用元数据，0 次 log_detail()。
            let borrowed_len = b
                .decision
                .as_ref()
                .filter(|d| d.reason.is_some() || d.failure.is_some())
                .and_then(|d| d.reason.as_deref())
                .map_or(0, str::len);
            checksum = checksum.wrapping_add(borrowed_len);
        }
        checksum
    }

    fn make_bench_bubbles(n: usize) -> Vec<Bubble> {
        let kinds = ["text", "image", "quote", "unknown_custom"];
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let unit = format!("msg-{i:04}-0123456789abcdef-");
            let repeated = unit.repeat(8);
            let text = repeated[..200].to_string();
            let has_decision = (i * 7 % 20) < 9;
            let decision = if has_decision {
                Some(DecisionEvent {
                    action: Some(if i % 2 == 0 {
                        "skipped".to_string()
                    } else {
                        "failed".to_string()
                    }),
                    source: Some("llm".to_string()),
                    llm_ms: Some(850 + (i as u64) * 3),
                    reason: Some(format!(
                        "规则命中原因 {i}：需要展开查看完整自动回复决策详情"
                    )),
                    failure: if i % 3 == 0 {
                        Some(DecisionFailureDto {
                            kind: "timeout".to_string(),
                            message: format!("模型接口超时 {i} ms，未返回有效响应"),
                        })
                    } else {
                        None
                    },
                    ..Default::default()
                })
            } else {
                None
            };
            let kind = kinds[i % kinds.len()];
            let is_self = i % 2 == 0;
            out.push(Bubble {
                message: MessageItem {
                    id: (i as i64) + 1,
                    time: 1_700_000_000 + (i as i64),
                    type_id: 1,
                    type_name: String::new(),
                    kind: kind.to_string(),
                    text,
                    is_self,
                    sender: format!("基准发送者昵称_{i}"),
                    sender_wxid: if i % 4 != 1 {
                        Some(format!("wxid_bench_{i:04}"))
                    } else {
                        None
                    },
                    group_sender: if i % 3 == 0 {
                        Some("群成员显示昵称".to_string())
                    } else {
                        None
                    },
                    quote_text: if kind == "quote" {
                        Some("被引用的原始消息片段".to_string())
                    } else {
                        None
                    },
                    ..Default::default()
                },
                decision,
                show_header: i % 4 == 0,
                side: if is_self { Side::Mine } else { Side::Other },
                pending_self: false,
            });
        }
        out
    }

    fn compare_alloc_bench(
        title: &str,
        bubbles: &[Bubble],
        legacy: fn(&[Bubble]) -> usize,
        lazy: fn(&[Bubble]) -> usize,
    ) {
        const FRAMES: usize = 2_000;
        const ROUNDS: usize = 3;
        println!("== {title}（200 气泡，预热 200 帧 + {ROUNDS}×{FRAMES} 帧，black_box） ==");
        for _ in 0..200 {
            black_box(legacy(black_box(bubbles)));
            black_box(lazy(black_box(bubbles)));
        }
        let mut old_total_ms = 0.0_f64;
        let mut new_total_ms = 0.0_f64;
        for round in 1..=ROUNDS {
            let old_start = Instant::now();
            let mut old_sum = 0usize;
            for _ in 0..FRAMES {
                old_sum = old_sum.wrapping_add(black_box(legacy(black_box(bubbles))));
            }
            let old_ms = old_start.elapsed().as_secs_f64() * 1_000.0;

            let new_start = Instant::now();
            let mut new_sum = 0usize;
            for _ in 0..FRAMES {
                new_sum = new_sum.wrapping_add(black_box(lazy(black_box(bubbles))));
            }
            let new_ms = new_start.elapsed().as_secs_f64() * 1_000.0;

            black_box((old_sum, new_sum));
            assert!(old_sum != 0 && new_sum != 0, "基准结果必须非零以防优化消除");
            old_total_ms += old_ms;
            new_total_ms += new_ms;
            println!("  第 {round}/{ROUNDS} 轮：旧 {old_ms:.3} ms | 新 {new_ms:.3} ms");
        }
        let old_avg = old_total_ms / ROUNDS as f64;
        let new_avg = new_total_ms / ROUNDS as f64;
        let ratio = if new_avg > 0.0 {
            old_avg / new_avg
        } else {
            f64::INFINITY
        };
        println!("  平均耗时：旧 {old_avg:.3} ms vs 新 {new_avg:.3} ms，旧/新 = {ratio:.2}x");
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bubble_hotpaths_allocation_benchmark_200_bubbles_2000_frames() {
        let bubbles = make_bench_bubbles(200);
        let dec_count = bubbles.iter().filter(|b| b.decision.is_some()).count();
        assert_eq!(bubbles.len(), 200);
        assert!(
            (60..=120).contains(&dec_count),
            "决策气泡占比需在 30%~60% 内，实际 {dec_count}/200"
        );

        compare_alloc_bench(
            "右键菜单关闭（旧：预构造四件套丢弃 vs 新：0 预构造）",
            &bubbles,
            bench_closed_legacy_prebuild,
            bench_closed_lazy_zero_prebuild,
        );
        compare_alloc_bench(
            "右键菜单打开未点击（旧：预构造四件套+按钮文案 vs 新：仅借用构造按钮文案）",
            &bubbles,
            bench_open_legacy_no_click,
            bench_open_lazy_no_click,
        );
        compare_alloc_bench(
            "右键菜单打开且复制全点击（旧：预构造复制文本 vs 新：点击分支内构造/借用）",
            &bubbles,
            bench_open_legacy_no_click,
            bench_open_lazy_click_all,
        );
        compare_alloc_bench(
            "badge 悬停未触发（旧：闭包外预构造 log_detail vs 新：闭包内按需 log_detail）",
            &bubbles,
            bench_badge_hover_prebuild,
            bench_badge_hover_lazy,
        );
        compare_alloc_bench(
            "kind_label（旧：resolved_kind_label 返回 String vs 新：零分配 Cow<str>）",
            &bubbles,
            bench_kind_label_owned,
            bench_kind_label_cow,
        );
        compare_alloc_bench(
            "header 发送者名（旧：to_string 分配 String vs 新：&str 借用）",
            &bubbles,
            bench_header_name_owned,
            bench_header_name_borrowed,
        );
    }
}
