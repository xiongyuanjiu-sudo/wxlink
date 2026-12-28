//! 「数据浏览」页视图：通讯录/好友、朋友圈、收藏夹、群成员。
//!
//! 视图只就地修改筛选草稿字段，点击/翻页/切页签只返回 `BrowseAction` 交给 `app.rs` 执行。

use eframe::egui;

use crate::state::{BrowseSource, BrowseState, BrowseTab};
use crate::theme::{self, BannerKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowseAction {
    ChangeTab(BrowseTab),
    ChangeSource(BrowseSource),
    QueryTab(BrowseTab),
    SetOffset { tab: BrowseTab, offset: usize },
    JumpToGroupMembers(String),
    OpenUrl(String),
}

fn emit(action: &mut Option<BrowseAction>, next: BrowseAction) {
    if action.is_none() {
        *action = Some(next);
    }
}

fn enter_submitted(ui: &egui::Ui, resp: &egui::Response) -> bool {
    (resp.has_focus() || resp.lost_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

fn notice_box(ui: &mut egui::Ui, kind: BannerKind, text: &str) {
    egui::Frame::new()
        .fill(kind.bg())
        .stroke(egui::Stroke::new(1.0, kind.border()))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(11, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(kind.fg())).wrap());
        });
}

fn row_frame(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 5.0);
            add(ui);
        });
}

fn wrapping_label(ui: &mut egui::Ui, text: impl Into<String>, size: f32, color: egui::Color32) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(size).color(color)).wrap());
}

fn truncated_label(
    ui: &mut egui::Ui,
    text: &str,
    max_w: f32,
    font: egui::FontId,
    color: egui::Color32,
) -> egui::Response {
    let shown = theme::truncate_text(ui.painter(), text, font.clone(), max_w.max(24.0));
    ui.label(egui::RichText::new(shown).font(font).color(color))
        .on_hover_text(text)
}

fn short_pill(
    ui: &mut egui::Ui,
    text: &str,
    fg: egui::Color32,
    bg: egui::Color32,
    border: egui::Color32,
) {
    let shown = theme::truncate_text(ui.painter(), text, egui::FontId::proportional(11.5), 220.0);
    theme::pill(ui, &shown, fg, bg, border);
}

pub fn browse_page(
    ui: &mut egui::Ui,
    state: &mut BrowseState,
    offline: bool,
) -> Option<BrowseAction> {
    let mut action: Option<BrowseAction> = None;

    egui::ScrollArea::vertical()
        .id_salt("browse-page-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

            draw_header(ui, state, offline, &mut action);
            draw_tab_bar(ui, state, &mut action);
            draw_source_bar(ui, state, &mut action);
            draw_filter_card(ui, state, &mut action);
            draw_status_and_pager(ui, state, &mut action);
            draw_results(ui, state, &mut action);
        });

    action
}

fn tab_loading(state: &BrowseState, tab: BrowseTab) -> bool {
    match tab {
        BrowseTab::Contacts => state.contacts.loading,
        BrowseTab::Moments => state.moments.loading,
        BrowseTab::Favorites => state.favorites.loading,
        BrowseTab::GroupMembers => state.group_members.loading,
    }
}

fn tab_has_page(state: &BrowseState, tab: BrowseTab) -> bool {
    match tab {
        BrowseTab::Contacts => state.contacts.page.is_some(),
        BrowseTab::Moments => state.moments.page.is_some(),
        BrowseTab::Favorites => state.favorites.page.is_some(),
        BrowseTab::GroupMembers => state.group_members.page.is_some(),
    }
}

fn draw_header(
    ui: &mut egui::Ui,
    state: &BrowseState,
    offline: bool,
    action: &mut Option<BrowseAction>,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        let loading = tab_loading(state, state.tab);
        let has_page = tab_has_page(state, state.tab);

        ui.horizontal(|ui| {
            let right_w = 110.0;
            let left_w = (ui.available_width() - right_w).max(120.0);
            ui.allocate_ui_with_layout(
                egui::vec2(left_w, 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(theme::page_title("数据浏览"));
                    ui.add(egui::Label::new(theme::caption(state.source.label())).truncate());
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if has_page { "刷新" } else { "查询" };
                if theme::small_primary_btn(ui, label, !loading).clicked() {
                    emit(action, BrowseAction::QueryTab(state.tab));
                }
            });
        });

        let subtitle = match state.source {
            BrowseSource::Live => "直接读取 engine 的零注入解密快照，不注入微信、无需先跑备份",
            BrowseSource::Vault => "只读本地备份仓库或解密快照目录，不连接 engine",
        };
        wrapping_label(ui, subtitle, 12.0, theme::TEXT_SECONDARY);

        if offline {
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                theme::pill(
                    ui,
                    "离线仓库（备份）",
                    theme::ACCENT_TEXT,
                    theme::ACCENT_BG,
                    theme::ACCENT_BORDER,
                );
                ui.label(theme::caption("纯离线模式：不连接 engine"));
            });
        } else {
            let mut source = state.source;
            if theme::segmented(ui, &mut source, &BrowseSource::OPTIONS) {
                emit(action, BrowseAction::ChangeSource(source));
            }
        }
    });
}

fn draw_tab_bar(ui: &mut egui::Ui, state: &BrowseState, action: &mut Option<BrowseAction>) {
    let mut tab = state.tab;
    if theme::segmented(ui, &mut tab, &BrowseTab::OPTIONS) {
        emit(action, BrowseAction::ChangeTab(tab));
    }
}

fn draw_source_bar(ui: &mut egui::Ui, state: &mut BrowseState, action: &mut Option<BrowseAction>) {
    theme::card(ui, |ui| match state.source {
        BrowseSource::Vault => {
            ui.horizontal(|ui| {
                let label_w = 64.0;
                ui.allocate_ui_with_layout(
                    egui::vec2(label_w, 26.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            egui::RichText::new("仓库路径")
                                .size(12.5)
                                .color(theme::TEXT_SECONDARY),
                        );
                    },
                );
                let w = (ui.available_width() - 8.0).clamp(160.0, 520.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut state.vault_path)
                        .desired_width(w)
                        .hint_text("备份仓库目录、manifest.json 或解密快照目录"),
                );
                if enter_submitted(ui, &resp) {
                    emit(action, BrowseAction::QueryTab(state.tab));
                }
            });
            wrapping_label(
                    ui,
                    "支持含 manifest.json 的备份仓库目录、manifest.json 文件，或已解密的明文目录（默认读 backups/wechat-db）",
                    11.5,
                    theme::TEXT_MUTED,
                );
        }
        BrowseSource::Live => {
            wrapping_label(
                    ui,
                    "实时模式需 engine 正在运行且对应数据库已有密钥；读取走后台零注入快照，不会加载 payload。",
                    11.5,
                    theme::TEXT_MUTED,
                );
        }
    });
}

fn draw_filter_card(ui: &mut egui::Ui, state: &mut BrowseState, action: &mut Option<BrowseAction>) {
    match state.tab {
        BrowseTab::Contacts => draw_contacts_filter(ui, state, action),
        BrowseTab::Moments => draw_moments_filter(ui, state, action),
        BrowseTab::Favorites => draw_favorites_filter(ui, state, action),
        BrowseTab::GroupMembers => draw_group_filter(ui, state, action),
    }
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(12.0)
            .color(theme::TEXT_SECONDARY),
    );
}

fn draw_contacts_filter(
    ui: &mut egui::Ui,
    state: &mut BrowseState,
    action: &mut Option<BrowseAction>,
) {
    let tab = BrowseTab::Contacts;
    let loading = state.contacts.loading;
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            field_label(ui, "类别");
            let current_kind = state.contacts.kind.trim().to_ascii_lowercase();
            egui::ComboBox::from_id_salt("browse-contacts-kind")
                .width(120.0)
                .selected_text(BrowseState::contact_kind_label(&state.contacts.kind))
                .show_ui(ui, |ui| {
                    for (key, label) in BrowseState::contact_kind_options() {
                        if ui.selectable_label(current_kind == *key, *label).clicked() {
                            state.contacts.kind = (*key).to_string();
                        }
                    }
                });
            field_label(ui, "关键词");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.contacts.query_input)
                    .desired_width(220.0)
                    .hint_text("显示名 / 昵称 / 备注 / alias / wxid"),
            );
            if enter_submitted(ui, &resp) {
                emit(action, BrowseAction::QueryTab(tab));
            }
            if theme::small_primary_btn(ui, "查询", !loading).clicked() {
                emit(action, BrowseAction::QueryTab(tab));
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
            field_label(ui, "快捷筛选");
            for (key, label) in [
                ("friend", "好友"),
                ("group", "群聊"),
                ("official", "公众号"),
                ("all", "全部"),
            ] {
                let selected = state.contacts.kind.trim().eq_ignore_ascii_case(key);
                if theme::chip(ui, label, selected, true).clicked() {
                    state.contacts.kind = key.to_string();
                    emit(action, BrowseAction::QueryTab(tab));
                }
            }
        });
    });
}

fn draw_days_combo(ui: &mut egui::Ui, id: &str, days: &mut i64) {
    egui::ComboBox::from_id_salt(id)
        .width(110.0)
        .selected_text(BrowseState::days_label(*days))
        .show_ui(ui, |ui| {
            for (value, label) in BrowseState::days_options() {
                if ui.selectable_label(*days == *value, *label).clicked() {
                    *days = *value;
                }
            }
        });
}

fn draw_moments_filter(
    ui: &mut egui::Ui,
    state: &mut BrowseState,
    action: &mut Option<BrowseAction>,
) {
    let tab = BrowseTab::Moments;
    let loading = state.moments.loading;
    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            field_label(ui, "关键词");
            let r1 = ui.add(
                egui::TextEdit::singleline(&mut state.moments.query_input)
                    .desired_width(220.0)
                    .hint_text("正文 / 分享标题 / 链接"),
            );
            field_label(ui, "作者");
            let r2 = ui.add(
                egui::TextEdit::singleline(&mut state.moments.user_input)
                    .desired_width(160.0)
                    .hint_text("作者 wxid / 昵称"),
            );
            field_label(ui, "时间");
            draw_days_combo(ui, "browse-moments-days", &mut state.moments.days);
            if theme::small_primary_btn(ui, "查询", !loading).clicked() {
                emit(action, BrowseAction::QueryTab(tab));
            }
            if enter_submitted(ui, &r1) || enter_submitted(ui, &r2) {
                emit(action, BrowseAction::QueryTab(tab));
            }
        });
    });
}

fn draw_favorites_filter(
    ui: &mut egui::Ui,
    state: &mut BrowseState,
    action: &mut Option<BrowseAction>,
) {
    let tab = BrowseTab::Favorites;
    let loading = state.favorites.loading;
    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            field_label(ui, "类型");
            let current_type = state.favorites.type_filter.trim().to_ascii_lowercase();
            egui::ComboBox::from_id_salt("browse-favorites-type")
                .width(100.0)
                .selected_text(BrowseState::favorite_type_label(
                    &state.favorites.type_filter,
                ))
                .show_ui(ui, |ui| {
                    for (key, label) in BrowseState::favorite_type_options() {
                        if ui.selectable_label(current_type == *key, *label).clicked() {
                            state.favorites.type_filter = (*key).to_string();
                        }
                    }
                });
            field_label(ui, "标签");
            let r1 = ui.add(
                egui::TextEdit::singleline(&mut state.favorites.tag_input)
                    .desired_width(110.0)
                    .hint_text("标签"),
            );
            field_label(ui, "关键词");
            let r2 = ui.add(
                egui::TextEdit::singleline(&mut state.favorites.query_input)
                    .desired_width(180.0)
                    .hint_text("标题 / 正文 / 来源"),
            );
            field_label(ui, "时间");
            draw_days_combo(ui, "browse-favorites-days", &mut state.favorites.days);
            if theme::small_primary_btn(ui, "查询", !loading).clicked() {
                emit(action, BrowseAction::QueryTab(tab));
            }
            if enter_submitted(ui, &r1) || enter_submitted(ui, &r2) {
                emit(action, BrowseAction::QueryTab(tab));
            }
        });
    });
}

fn draw_group_filter(
    ui: &mut egui::Ui,
    state: &mut BrowseState,
    action: &mut Option<BrowseAction>,
) {
    let tab = BrowseTab::GroupMembers;
    let loading = state.group_members.loading;
    // 先复制出下拉候选项释放 page 借用，后面才能就地改 group_input。
    let mut group_choices: Vec<(String, String)> = Vec::new();
    if let Some(page) = &state.contacts.page {
        for c in page.contacts.iter().filter(|c| c.is_group) {
            if group_choices.iter().any(|(u, _)| u == &c.username) {
                continue;
            }
            let label = match c.member_count {
                Some(n) => format!("{}（{} 人）", c.display_name, n),
                None => c.display_name.clone(),
            };
            group_choices.push((c.username.clone(), label));
        }
    }

    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            field_label(ui, "目标群");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.group_members.group_input)
                    .desired_width(300.0)
                    .hint_text("群 wxid 或唯一精确群名/备注"),
            );
            if enter_submitted(ui, &resp) {
                emit(action, BrowseAction::QueryTab(tab));
            }
            if theme::small_primary_btn(ui, "查询", !loading).clicked() {
                emit(action, BrowseAction::QueryTab(tab));
            }
            if !group_choices.is_empty() {
                egui::ComboBox::from_id_salt("browse-group-from-contacts")
                    .width(220.0)
                    .selected_text("从已加载的群选择…")
                    .show_ui(ui, |ui| {
                        for (username, label) in &group_choices {
                            if ui.selectable_label(false, label).clicked() {
                                state.group_members.group_input = username.clone();
                                emit(action, BrowseAction::QueryTab(tab));
                            }
                        }
                    });
            }
        });
    });
}

struct PageSummary {
    total: usize,
    returned: usize,
    offset: usize,
    has_more: bool,
    page_limit: usize,
}

fn current_summary(state: &BrowseState) -> Option<PageSummary> {
    match state.tab {
        BrowseTab::Contacts => state.contacts.page.as_ref().map(|p| PageSummary {
            total: p.total,
            returned: p.contacts.len(),
            offset: p.offset,
            has_more: p.has_more,
            page_limit: if p.limit > 0 {
                p.limit
            } else {
                state.contacts.limit
            }
            .max(1),
        }),
        BrowseTab::Moments => state.moments.page.as_ref().map(|p| PageSummary {
            total: p.total,
            returned: p.posts.len(),
            offset: p.offset,
            has_more: p.has_more,
            page_limit: if p.limit > 0 {
                p.limit
            } else {
                state.moments.limit
            }
            .max(1),
        }),
        BrowseTab::Favorites => state.favorites.page.as_ref().map(|p| PageSummary {
            total: p.total,
            returned: p.favorites.len(),
            offset: p.offset,
            has_more: p.has_more,
            page_limit: if p.limit > 0 {
                p.limit
            } else {
                state.favorites.limit
            }
            .max(1),
        }),
        BrowseTab::GroupMembers => state.group_members.page.as_ref().map(|p| PageSummary {
            total: p.total,
            returned: p.members.len(),
            offset: p.offset,
            has_more: p.has_more,
            page_limit: if p.limit > 0 {
                p.limit
            } else {
                state.group_members.limit
            }
            .max(1),
        }),
    }
}

fn current_error(state: &BrowseState) -> Option<&str> {
    match state.tab {
        BrowseTab::Contacts => state.contacts.error.as_deref(),
        BrowseTab::Moments => state.moments.error.as_deref(),
        BrowseTab::Favorites => state.favorites.error.as_deref(),
        BrowseTab::GroupMembers => state.group_members.error.as_deref(),
    }
}

fn draw_status_and_pager(
    ui: &mut egui::Ui,
    state: &BrowseState,
    action: &mut Option<BrowseAction>,
) {
    let tab = state.tab;
    let loading = tab_loading(state, tab);
    if loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(theme::caption("正在读取…"));
        });
    }
    if let Some(err) = current_error(state) {
        notice_box(ui, BannerKind::Error, err);
    }
    if !state.notice.is_empty() {
        wrapping_label(ui, &state.notice, 12.0, theme::TEXT_MUTED);
    }

    if let Some(s) = current_summary(state) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);
            let can_prev = s.offset > 0 && !loading;
            if theme::small_btn(ui, "上一页", can_prev).clicked() {
                emit(
                    action,
                    BrowseAction::SetOffset {
                        tab,
                        offset: s.offset.saturating_sub(s.page_limit.max(1)),
                    },
                );
            }
            let range_text = if s.returned == 0 {
                format!("显示 0 条 / 共 {} 条", s.total)
            } else {
                let start = s.offset.saturating_add(1);
                let end = s.offset.saturating_add(s.returned);
                format!("第 {start}–{end} 条 / 共 {} 条", s.total)
            };
            ui.label(theme::caption(range_text));
            let can_next = s.has_more && !loading;
            if theme::small_btn(ui, "下一页", can_next).clicked() {
                emit(
                    action,
                    BrowseAction::SetOffset {
                        tab,
                        offset: s.offset.saturating_add(s.page_limit.max(1)),
                    },
                );
            }
        });
    }
}

fn draw_results(ui: &mut egui::Ui, state: &BrowseState, action: &mut Option<BrowseAction>) {
    let tab = state.tab;
    let loading = tab_loading(state, tab);
    let has_page = tab_has_page(state, tab);
    if !has_page {
        if !loading && current_error(state).is_none() {
            let guide = match tab {
                BrowseTab::Contacts | BrowseTab::Moments | BrowseTab::Favorites => {
                    "点右上角「查询」加载数据（实时模式自动走零注入快照，离线模式读取上方仓库路径）。"
                }
                BrowseTab::GroupMembers => {
                    "输入群 wxid 或群名后点「查询」，或到「通讯录/好友」标签点群右侧「成员」直接查看。"
                }
            };
            theme::subtle_box(ui, |ui| {
                wrapping_label(ui, guide, 12.0, theme::TEXT_SECONDARY);
            });
        }
        return;
    }

    if let Some(s) = current_summary(state).filter(|s| s.total == 0) {
        let _ = s;
        theme::subtle_box(ui, |ui| {
            ui.label(
                egui::RichText::new("没有符合条件的记录")
                    .size(12.5)
                    .color(theme::TEXT_MUTED),
            );
        });
        return;
    }

    match tab {
        BrowseTab::Contacts => {
            if let Some(page) = &state.contacts.page {
                for c in &page.contacts {
                    draw_contact_row(ui, c, action);
                }
            }
        }
        BrowseTab::Moments => {
            if let Some(page) = &state.moments.page {
                if page.skipped_malformed > 0 {
                    ui.label(theme::caption(format!(
                        "另有 {} 条朋友圈 XML 损坏或不完整，已跳过",
                        page.skipped_malformed
                    )));
                }
                for post in &page.posts {
                    draw_moment_card(ui, post, action);
                }
            }
        }
        BrowseTab::Favorites => {
            if let Some(page) = &state.favorites.page {
                if !page.contacts_available {
                    notice_box(
                        ui,
                        BannerKind::Warn,
                        "未读到 contact.db 联系人表，发送人/会话显示名暂退回 wxid（contacts_available=false）",
                    );
                }
                for fav in &page.favorites {
                    draw_favorite_card(ui, fav, action);
                }
            }
        }
        BrowseTab::GroupMembers => {
            if let Some(page) = &state.group_members.page {
                draw_group_summary(
                    ui,
                    &page.group,
                    &page.owner,
                    page.total,
                    page.unresolved_count,
                );
                for m in &page.members {
                    draw_member_row(ui, m);
                }
            }
        }
    }
}

fn category_pill_colors(category: &str) -> (egui::Color32, egui::Color32, egui::Color32) {
    match category {
        "friend" => (theme::ACCENT_TEXT, theme::ACCENT_BG, theme::ACCENT_BORDER),
        "group" => {
            let (bg, fg) = theme::avatar_palette("group", true);
            (fg, bg, theme::BORDER)
        }
        "cached" => (theme::TEXT_MUTED, theme::BG_SUBTLE, theme::BORDER),
        _ => (theme::TEXT_SECONDARY, theme::BG_SUBTLE, theme::BORDER),
    }
}

fn draw_contact_row(
    ui: &mut egui::Ui,
    c: &wxlink_vault::ContactView,
    action: &mut Option<BrowseAction>,
) {
    row_frame(ui, |ui| {
        ui.horizontal(|ui| {
            let right_w = if c.is_group { 156.0 } else { 92.0 };
            let left_w = (ui.available_width() - right_w).max(120.0);
            ui.allocate_ui_with_layout(
                egui::vec2(left_w, 26.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                    let (fg, bg, border) = category_pill_colors(&c.category);
                    theme::pill(
                        ui,
                        BrowseState::category_label_of(&c.category),
                        fg,
                        bg,
                        border,
                    );
                    let name_max = (ui.available_width() * 0.45).clamp(60.0, 240.0);
                    truncated_label(
                        ui,
                        &c.display_name,
                        name_max,
                        theme::bold_font(13.0),
                        theme::TEXT,
                    );
                    if !c.username.is_empty() {
                        ui.add(egui::Label::new(theme::caption(&c.username)).truncate());
                    }
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                if theme::small_btn(ui, "复制 wxid", true).clicked() {
                    crate::copy::copy(ui.ctx(), &c.username);
                }
                if c.is_group && theme::small_btn(ui, "成员", true).clicked() {
                    emit(action, BrowseAction::JumpToGroupMembers(c.username.clone()));
                }
            });
        });

        let mut parts: Vec<String> = Vec::new();
        if !c.remark.is_empty() && c.remark != c.display_name {
            parts.push(format!("备注：{}", c.remark));
        }
        if !c.nick_name.is_empty() && c.nick_name != c.remark && c.nick_name != c.display_name {
            parts.push(format!("昵称：{}", c.nick_name));
        }
        if !c.alias.is_empty() && c.alias != c.display_name {
            parts.push(format!("alias：{}", c.alias));
        }
        if c.is_group {
            if !c.owner.is_empty() {
                parts.push(format!("群主 {}", c.owner));
            }
            if let Some(n) = c.member_count {
                parts.push(format!("成员 {} 人", n));
            }
        }
        parts.push(format!("local_type={}", c.local_type));
        wrapping_label(ui, parts.join(" · "), 11.5, theme::TEXT_MUTED);
    });
}

fn draw_moment_card(
    ui: &mut egui::Ui,
    post: &wxlink_vault::MomentView,
    action: &mut Option<BrowseAction>,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            let author = if post.nickname.is_empty() {
                post.user_name.as_str()
            } else {
                post.nickname.as_str()
            };
            truncated_label(ui, author, 220.0, theme::bold_font(13.5), theme::TEXT);
            if !post.nickname.is_empty() {
                truncated_label(
                    ui,
                    &post.user_name,
                    200.0,
                    egui::FontId::proportional(11.5),
                    theme::TEXT_MUTED,
                );
            }
            if post.is_top {
                theme::pill(
                    ui,
                    "置顶",
                    theme::ACCENT_TEXT,
                    theme::ACCENT_BG,
                    theme::ACCENT_BORDER,
                );
            }
            if post.private {
                theme::pill(
                    ui,
                    "私密",
                    theme::TEXT_SECONDARY,
                    theme::BG_SUBTLE,
                    theme::BORDER,
                );
            }
            if !post.time_text.is_empty() {
                ui.label(theme::caption(&post.time_text));
            }
        });

        if !post.text.is_empty() {
            wrapping_label(ui, &post.text, 13.0, theme::TEXT);
        }

        if !post.share_title.is_empty() || !post.share_desc.is_empty() || !post.share_url.is_empty()
        {
            theme::subtle_box(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 5.0);
                if !post.share_title.is_empty() {
                    wrapping_label(ui, &post.share_title, 12.5, theme::TEXT);
                }
                if !post.share_desc.is_empty() {
                    wrapping_label(ui, &post.share_desc, 12.0, theme::TEXT_SECONDARY);
                }
                if !post.share_url.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                        truncated_label(
                            ui,
                            &post.share_url,
                            (ui.available_width() - 170.0).clamp(120.0, 520.0),
                            egui::FontId::proportional(11.5),
                            theme::TEXT_MUTED,
                        );
                        if theme::small_btn(ui, "打开链接", true).clicked() {
                            emit(action, BrowseAction::OpenUrl(post.share_url.clone()));
                        }
                        if theme::small_btn(ui, "复制链接", true).clicked() {
                            crate::copy::copy(ui.ctx(), &post.share_url);
                        }
                    });
                }
            });
        }

        if !post.media.is_empty() {
            let mut images = 0usize;
            let mut videos = 0usize;
            let mut others = 0usize;
            for m in &post.media {
                match m.kind.as_str() {
                    "image" => images += 1,
                    "video" => videos += 1,
                    _ => others += 1,
                }
            }
            let mut parts = Vec::new();
            if images > 0 {
                parts.push(format!("图片 {images}"));
            }
            if videos > 0 {
                parts.push(format!("视频 {videos}"));
            }
            if others > 0 {
                parts.push(format!("其它 {others}"));
            }
            ui.label(theme::caption(format!(
                "媒体 {} 项（{}）· 仅本地元数据，不下载图片",
                post.media.len(),
                parts.join(" · ")
            )));
        }

        if let Some(loc) = &post.location {
            let mut parts: Vec<&str> = Vec::new();
            if !loc.name.is_empty() {
                parts.push(loc.name.as_str());
            }
            if !loc.address.is_empty() && loc.address != loc.name {
                parts.push(loc.address.as_str());
            }
            let mut line = parts.join(" · ");
            if !loc.latitude.is_empty() || !loc.longitude.is_empty() {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(&format!("（{}, {}）", loc.latitude, loc.longitude));
            }
            if !line.is_empty() {
                wrapping_label(ui, format!("位置：{line}"), 11.5, theme::TEXT_MUTED);
            }
        }
    });
}

fn favorite_type_label(type_name: &str) -> &str {
    match type_name {
        "text" => "文本",
        "image" => "图片",
        "voice" => "语音",
        "video" => "视频",
        "link" => "链接",
        "location" => "位置",
        "music" => "音乐",
        "file" => "文件",
        "chat_log" => "聊天记录",
        "app_msg" => "应用消息",
        "chat_record" => "合并转发",
        "note" => "笔记",
        "miniprogram" => "小程序",
        other => other,
    }
}

fn format_file_size(bytes: i64) -> String {
    if bytes < 0 {
        return format!("{bytes} B");
    }
    let b = bytes as f64;
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn draw_favorite_card(
    ui: &mut egui::Ui,
    fav: &wxlink_vault::FavoriteView,
    action: &mut Option<BrowseAction>,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            let type_label = if fav.type_name.is_empty() {
                "未知类型".to_string()
            } else {
                favorite_type_label(&fav.type_name).to_string()
            };
            theme::pill(
                ui,
                &type_label,
                theme::ACCENT_TEXT,
                theme::ACCENT_BG,
                theme::ACCENT_BORDER,
            );
            if fav.parse_error {
                theme::pill(
                    ui,
                    "解析异常",
                    theme::BAD_TEXT,
                    theme::BAD_BG,
                    theme::BAD_BORDER,
                );
            }
            if fav.starred {
                theme::pill(
                    ui,
                    "星标",
                    theme::WARN_TEXT,
                    theme::WARN_BG,
                    theme::WARN_BORDER,
                );
            }
            if !fav.update_time_text.is_empty() {
                ui.label(theme::caption(&fav.update_time_text));
            }
        });

        if !fav.title.is_empty() {
            ui.add(egui::Label::new(theme::bold(&fav.title, 13.0).color(theme::TEXT)).wrap());
        }

        if !fav.description.is_empty() && fav.description != fav.title {
            wrapping_label(ui, &fav.description, 12.5, theme::TEXT_SECONDARY);
        } else if fav.title.is_empty() && fav.description.is_empty() && !fav.text.is_empty() {
            wrapping_label(ui, &fav.text, 12.5, theme::TEXT);
        }

        if !fav.tags.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                for tag in &fav.tags {
                    short_pill(
                        ui,
                        tag,
                        theme::TEXT_SECONDARY,
                        theme::BG_SUBTLE,
                        theme::BORDER,
                    );
                }
            });
        }

        let mut parts: Vec<String> = Vec::new();
        if !fav.source.is_empty() {
            parts.push(format!("来源 {}", fav.source));
        }
        let sender = if !fav.from_name.is_empty() {
            fav.from_name.as_str()
        } else {
            fav.from_user.as_str()
        };
        if !sender.is_empty() {
            parts.push(format!("发送人 {sender}"));
        }
        if !fav.chat_name.is_empty() && fav.chat_name != sender && fav.chat_name != fav.from_user {
            parts.push(format!("会话 {}", fav.chat_name));
        }
        if !fav.data_format.is_empty() {
            parts.push(format!("格式 {}", fav.data_format));
        }
        if let Some(size) = fav.file_size {
            if size >= 0 {
                parts.push(format!("大小 {}", format_file_size(size)));
            }
        }
        if let Some(duration) = fav.duration {
            if duration > 0 {
                parts.push(format!("时长 {duration} 秒"));
            }
        }
        if !parts.is_empty() {
            wrapping_label(ui, parts.join(" · "), 11.5, theme::TEXT_MUTED);
        }

        let is_http = fav.url.starts_with("https://") || fav.url.starts_with("http://");
        if is_http || !fav.from_user.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                if is_http {
                    if theme::small_btn(ui, "打开链接", true).clicked() {
                        emit(action, BrowseAction::OpenUrl(fav.url.clone()));
                    }
                    if theme::small_btn(ui, "复制链接", true).clicked() {
                        crate::copy::copy(ui.ctx(), &fav.url);
                    }
                }
                if !fav.from_user.is_empty()
                    && theme::small_btn(ui, "复制发送人 wxid", true).clicked()
                {
                    crate::copy::copy(ui.ctx(), &fav.from_user);
                }
            });
        }

        if !fav.items.is_empty() {
            theme::subtle_box(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                for sub in fav.items.iter().take(3) {
                    let mut text = String::new();
                    if !sub.title.is_empty() {
                        text.push_str(&sub.title);
                    }
                    if !sub.description.is_empty() {
                        if !text.is_empty() {
                            text.push_str(" · ");
                        }
                        text.push_str(&sub.description);
                    }
                    if text.is_empty() {
                        text = sub.data_format.clone();
                    }
                    wrapping_label(ui, text, 12.0, theme::TEXT_SECONDARY);
                }
                if fav.items.len() > 3 {
                    ui.label(theme::caption(format!(
                        "…另有 {} 个子条目",
                        fav.items.len() - 3
                    )));
                }
            });
        }
    });
}

fn draw_group_summary(
    ui: &mut egui::Ui,
    group: &str,
    owner: &str,
    total: usize,
    unresolved_count: usize,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
        let mut line = format!("群 {group}");
        if !owner.is_empty() {
            line.push_str(&format!(" · 群主 {owner}"));
        }
        line.push_str(&format!(" · 共 {total} 人"));
        wrapping_label(ui, line, 13.0, theme::TEXT);
        if unresolved_count > 0 {
            wrapping_label(
                ui,
                format!("未解析 {unresolved_count} 人（保留 member_id，不做猜测）"),
                12.0,
                theme::WARN_TEXT,
            );
        }
    });
}

fn draw_member_row(ui: &mut egui::Ui, m: &wxlink_vault::GroupMemberView) {
    row_frame(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            truncated_label(
                ui,
                &m.display_name,
                240.0,
                theme::bold_font(13.0),
                theme::TEXT,
            );
            if m.is_owner {
                theme::pill(
                    ui,
                    "群主",
                    theme::ACCENT_TEXT,
                    theme::ACCENT_BG,
                    theme::ACCENT_BORDER,
                );
            }
            if !m.group_nick.is_empty() {
                let nick = format!("群昵称：{}", m.group_nick);
                truncated_label(
                    ui,
                    &nick,
                    220.0,
                    egui::FontId::proportional(11.5),
                    theme::TEXT_MUTED,
                );
            }
            if !m.username.is_empty() && theme::small_btn(ui, "复制", true).clicked() {
                crate::copy::copy(ui.ctx(), &m.username);
            }
        });

        let mut parts: Vec<String> = Vec::new();
        if !m.remark.is_empty() && m.remark != m.display_name {
            parts.push(format!("备注：{}", m.remark));
        }
        if !m.nick_name.is_empty() && m.nick_name != m.display_name {
            parts.push(format!("昵称：{}", m.nick_name));
        }
        if !m.alias.is_empty() {
            parts.push(format!("alias：{}", m.alias));
        }
        if !m.username.is_empty() {
            parts.push(m.username.clone());
        } else {
            parts.push(format!("member_id = {}", m.member_id));
        }
        wrapping_label(ui, parts.join(" · "), 11.5, theme::TEXT_MUTED);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wxlink_vault::favorites::{FavoriteLocation, FavoriteSubItem};
    use wxlink_vault::{
        ContactView, ContactsPage, FavoriteView, FavoritesPage, GroupMemberView, GroupMembersView,
        MomentLocation, MomentMediaView, MomentView, MomentsPage,
    };

    fn rich_state() -> BrowseState {
        let mut st = BrowseState::new("C:\\demo\\backups\\wechat-db".into(), false);
        st.source = BrowseSource::Live;
        st.vault_path = "D:\\备份\\manifest 仓库".into();
        st.contacts.kind = "all".into();
        st.contacts.offset = 10;
        st.contacts.page = Some(ContactsPage {
            contacts: vec![
                ContactView {
                    id: 1,
                    username: "wxid_alice".into(),
                    alias: "alice_alias".into(),
                    nick_name: "Alice".into(),
                    remark: "阿丽丝".into(),
                    display_name: "阿丽丝".into(),
                    local_type: 1,
                    category: "friend".into(),
                    is_friend: true,
                    ..Default::default()
                },
                ContactView {
                    id: 2,
                    username: "room_1234567890@chatroom".into(),
                    nick_name: "超长群名用来测试截断与横向布局是否稳妥不会溢出卡片边界讨论群"
                        .into(),
                    display_name: "超长群名用来测试截断与横向布局是否稳妥不会溢出卡片边界讨论群"
                        .into(),
                    local_type: 2,
                    category: "group".into(),
                    is_group: true,
                    owner: "wxid_alice".into(),
                    member_count: Some(88),
                    ..Default::default()
                },
                ContactView {
                    id: 3,
                    username: "wxid_cached_member_with_a_very_long_username_0123456789".into(),
                    display_name: "群成员缓存昵称".into(),
                    local_type: 3,
                    category: "cached".into(),
                    ..Default::default()
                },
            ],
            total: 128,
            limit: 50,
            offset: 10,
            has_more: true,
            kind: "all".into(),
        });

        st.moments.query_input = "复盘".into();
        st.moments.user_input = "wxid_alice".into();
        st.moments.days = 7;
        st.moments.page = Some(MomentsPage {
            posts: vec![
                MomentView {
                    tid: 11,
                    user_name: "wxid_alice".into(),
                    nickname: "阿丽丝".into(),
                    text: "正文内容：新版数据浏览页渲染测试。".into(),
                    create_time: 1_700_000_000,
                    time_text: "2023-11-14 22:13:20".into(),
                    share_title: "分享文章标题".into(),
                    share_desc: "分享摘要：一段描述".into(),
                    share_url:
                        "https://example.com/a?very_long_query_string=1234567890abcdef&token=xxx"
                            .into(),
                    is_top: true,
                    private: true,
                    ..Default::default()
                },
                MomentView {
                    tid: 12,
                    user_name: "wxid_bob".into(),
                    nickname: String::new(),
                    text: String::new(),
                    time_text: "2023-11-14 20:00:00".into(),
                    media: vec![
                        MomentMediaView {
                            kind: "image".into(),
                            ..Default::default()
                        },
                        MomentMediaView {
                            kind: "image".into(),
                            ..Default::default()
                        },
                        MomentMediaView {
                            kind: "video".into(),
                            ..Default::default()
                        },
                        MomentMediaView {
                            kind: "live_photo".into(),
                            ..Default::default()
                        },
                    ],
                    location: Some(MomentLocation {
                        latitude: "31.23".into(),
                        longitude: "121.47".into(),
                        name: "示例咖啡馆".into(),
                        address: "示例路 1 号".into(),
                    }),
                    ..Default::default()
                },
            ],
            total: 2,
            limit: 20,
            offset: 0,
            has_more: false,
            skipped_malformed: 3,
        });

        st.favorites.type_filter = "link".into();
        st.favorites.tag_input = "架构".into();
        st.favorites.days = 30;
        st.favorites.page = Some(FavoritesPage {
            favorites: vec![
                FavoriteView {
                    local_id: 1,
                    item_type: 5,
                    type_name: "link".into(),
                    title: "设计文档标题".into(),
                    description: "设计文档摘要".into(),
                    url: "https://example.com/design".into(),
                    tags: vec!["架构".into(), "标签二".into()],
                    source: "示例公众号".into(),
                    from_user: "wxid_sender".into(),
                    from_name: "发送人甲".into(),
                    chat: "chatroom_1".into(),
                    chat_name: "会话甲".into(),
                    update_time_text: "2026-12-20 10:00:00".into(),
                    starred: true,
                    ..Default::default()
                },
                FavoriteView {
                    local_id: 2,
                    item_type: 8,
                    type_name: "file".into(),
                    title: "走查清单.pdf".into(),
                    from_user: "wxid_sender2".into(),
                    file_size: Some(2_560_000),
                    duration: Some(75),
                    data_format: "pdf".into(),
                    parse_error: true,
                    items: vec![
                        FavoriteSubItem {
                            title: "子项1".into(),
                            description: "描述1".into(),
                            ..Default::default()
                        },
                        FavoriteSubItem {
                            title: "子项2".into(),
                            ..Default::default()
                        },
                        FavoriteSubItem {
                            title: String::new(),
                            description: "只有描述".into(),
                            ..Default::default()
                        },
                        FavoriteSubItem {
                            title: "子项4".into(),
                            ..Default::default()
                        },
                        FavoriteSubItem {
                            title: "子项5".into(),
                            ..Default::default()
                        },
                    ],
                    location: Some(FavoriteLocation {
                        name: "地名".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            total: 18,
            limit: 20,
            offset: 0,
            has_more: true,
            contacts_available: false,
        });

        st.group_members.group_input = "room_1234567890@chatroom".into();
        st.group_members.page = Some(GroupMembersView {
            group: "room_1234567890@chatroom".into(),
            owner: "wxid_alice".into(),
            members: vec![
                GroupMemberView {
                    member_id: 1,
                    username: "wxid_alice".into(),
                    nick_name: "Alice".into(),
                    remark: "阿丽丝".into(),
                    alias: "al".into(),
                    group_nick: "群主小号".into(),
                    display_name: "阿丽丝".into(),
                    is_owner: true,
                },
                GroupMemberView {
                    member_id: 99,
                    username: String::new(),
                    display_name: "99".into(),
                    ..Default::default()
                },
            ],
            total: 3,
            unresolved_count: 1,
            limit: 100,
            offset: 0,
            has_more: true,
        });
        st
    }

    fn run_frames(
        state: &mut BrowseState,
        offline: bool,
        size: egui::Vec2,
        frames: usize,
    ) -> Option<BrowseAction> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut last_action = None;
        for _ in 0..frames {
            let mut action = None;
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = browse_page(ui, state, offline);
                    });
                },
            );
            last_action = action;
            let mut tex = full.textures_delta;
            tex.clear();
        }
        last_action
    }

    #[test]
    fn browse_page_smoke_all_tabs_sources_and_sizes() {
        for offline in [false, true] {
            for source in [BrowseSource::Live, BrowseSource::Vault] {
                for tab in [
                    BrowseTab::Contacts,
                    BrowseTab::Moments,
                    BrowseTab::Favorites,
                    BrowseTab::GroupMembers,
                ] {
                    let mut st = rich_state();
                    st.source = if offline { BrowseSource::Vault } else { source };
                    st.tab = tab;
                    assert_eq!(
                        run_frames(&mut st, offline, egui::vec2(1280.0, 800.0), 2),
                        None,
                        "无交互渲染不得 emit 动作"
                    );
                    assert_eq!(
                        run_frames(&mut st, offline, egui::vec2(640.0, 480.0), 2),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn browse_page_smoke_loading_error_empty_and_blank_vault() {
        for tab in [
            BrowseTab::Contacts,
            BrowseTab::Moments,
            BrowseTab::Favorites,
            BrowseTab::GroupMembers,
        ] {
            for source in [BrowseSource::Live, BrowseSource::Vault] {
                for mode in 0..5 {
                    let mut st = rich_state();
                    st.tab = tab;
                    st.source = source;
                    st.notice = if mode == 3 {
                        "打开链接失败：测试提示".into()
                    } else {
                        String::new()
                    };
                    if source == BrowseSource::Vault && mode == 4 {
                        st.vault_path = String::new();
                    }
                    let long_err =
                        "snapshot_unavailable: 数据库密钥缺失，请先打开微信并保持窗口运行 "
                            .to_string()
                            + &"wxid_very_long_error_detail_".repeat(12);
                    match mode {
                        0 => match tab {
                            BrowseTab::Contacts => st.contacts.loading = true,
                            BrowseTab::Moments => st.moments.loading = true,
                            BrowseTab::Favorites => st.favorites.loading = true,
                            BrowseTab::GroupMembers => st.group_members.loading = true,
                        },
                        1 => match tab {
                            BrowseTab::Contacts => {
                                st.contacts.loading = true;
                                st.contacts.page = None;
                                st.contacts.error = Some(long_err);
                            }
                            BrowseTab::Moments => {
                                st.moments.loading = true;
                                st.moments.page = None;
                                st.moments.error = Some(long_err);
                            }
                            BrowseTab::Favorites => {
                                st.favorites.loading = true;
                                st.favorites.page = None;
                                st.favorites.error = Some(long_err);
                            }
                            BrowseTab::GroupMembers => {
                                st.group_members.loading = true;
                                st.group_members.page = None;
                                st.group_members.error = Some(long_err);
                            }
                        },
                        2 => match tab {
                            BrowseTab::Contacts => {
                                st.contacts.page = Some(ContactsPage {
                                    total: 0,
                                    contacts: vec![],
                                    limit: 0,
                                    ..Default::default()
                                })
                            }
                            BrowseTab::Moments => {
                                st.moments.page = Some(MomentsPage {
                                    total: 0,
                                    posts: vec![],
                                    limit: 0,
                                    ..Default::default()
                                })
                            }
                            BrowseTab::Favorites => {
                                st.favorites.page = Some(FavoritesPage {
                                    total: 0,
                                    favorites: vec![],
                                    limit: 0,
                                    ..Default::default()
                                })
                            }
                            BrowseTab::GroupMembers => {
                                st.group_members.page = Some(GroupMembersView {
                                    total: 0,
                                    members: vec![],
                                    limit: 0,
                                    ..Default::default()
                                })
                            }
                        },
                        _ => match tab {
                            BrowseTab::Contacts => st.contacts.page = None,
                            BrowseTab::Moments => st.moments.page = None,
                            BrowseTab::Favorites => st.favorites.page = None,
                            BrowseTab::GroupMembers => {
                                st.group_members.page = None;
                                st.group_members.group_input = String::new();
                            }
                        },
                    }
                    assert_eq!(
                        run_frames(&mut st, false, egui::vec2(1280.0, 800.0), 2),
                        None
                    );
                }
            }
        }
    }

    fn text_rects(full: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        let mut out = Vec::new();
        for cs in &full.shapes {
            if let egui::epaint::Shape::Text(t) = &cs.shape {
                out.push((
                    t.galley.text().to_string(),
                    egui::Rect::from_min_size(t.pos, t.galley.size()),
                ));
            }
        }
        out
    }

    fn draw_once(
        ctx: &egui::Context,
        state: &mut BrowseState,
        offline: bool,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> (Option<BrowseAction>, egui::FullOutput) {
        let mut action = None;
        let full = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = browse_page(ui, state, offline);
                });
            },
        );
        (action, full)
    }

    fn click_text(
        state: &mut BrowseState,
        offline: bool,
        label: &str,
        index: usize,
    ) -> Option<BrowseAction> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let size = egui::vec2(1280.0, 900.0);
        for _ in 0..2 {
            let (_, full) = draw_once(&ctx, state, offline, size, Vec::new());
            let mut tex = full.textures_delta;
            tex.clear();
        }
        let (_, warm) = draw_once(&ctx, state, offline, size, Vec::new());
        let rects = text_rects(&warm);
        let mut matches: Vec<egui::Pos2> = rects
            .iter()
            .filter(|(t, _)| t == label)
            .map(|(_, r)| r.center())
            .collect();
        matches.sort_by(|a, b| {
            a.y.partial_cmp(&b.y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
        });
        let pos = *matches.get(index).unwrap_or_else(|| {
            panic!(
                "找不到第 {index} 个文本 {label:?}；当前可见文本：{:?}",
                rects.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
            )
        });

        let mut last_action = None;
        for events in [
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ] {
            let (action, full) = draw_once(&ctx, state, offline, size, events);
            if action.is_some() {
                last_action = action;
            }
            let mut tex = full.textures_delta;
            tex.clear();
        }
        last_action
    }

    #[test]
    fn browse_click_actions_emit_without_mutating_navigation_or_offset() {
        let mut st = rich_state();
        st.source = BrowseSource::Live;
        st.tab = BrowseTab::Contacts;
        st.contacts.offset = 0;

        assert_eq!(
            click_text(&mut st, false, "查询", 0),
            Some(BrowseAction::QueryTab(BrowseTab::Contacts))
        );
        assert_eq!(
            click_text(&mut st, false, "朋友圈", 0),
            Some(BrowseAction::ChangeTab(BrowseTab::Moments))
        );
        assert_eq!(
            st.tab,
            BrowseTab::Contacts,
            "切页签只能 emit，不能就地改 state.tab"
        );

        assert_eq!(
            click_text(&mut st, false, "离线仓库（备份）", 0),
            Some(BrowseAction::ChangeSource(BrowseSource::Vault))
        );
        assert_eq!(
            st.source,
            BrowseSource::Live,
            "切数据源只能 emit，不能就地改 state.source"
        );

        // index 0 是筛选行里的「群聊」chip（在结果列表分类 pill 上方）
        assert_eq!(
            click_text(&mut st, false, "群聊", 0),
            Some(BrowseAction::QueryTab(BrowseTab::Contacts))
        );
        assert_eq!(st.contacts.kind, "group", "chip 允许就地改筛选草稿 kind");
        assert_eq!(st.contacts.offset, 0);

        st.contacts.kind = "all".into();
        st.contacts.page.as_mut().unwrap().has_more = true;
        let prev_offset = st.contacts.offset;
        assert_eq!(
            click_text(&mut st, false, "下一页", 0),
            Some(BrowseAction::SetOffset {
                tab: BrowseTab::Contacts,
                offset: 60
            })
        );
        assert_eq!(
            st.contacts.offset, prev_offset,
            "翻页只能 emit SetOffset，不能就地改 offset"
        );

        // 群列表行「成员」按钮
        assert_eq!(
            click_text(&mut st, false, "成员", 0),
            Some(BrowseAction::JumpToGroupMembers(
                "room_1234567890@chatroom".into()
            ))
        );

        // 离线模式下不画数据源切换入口
        st.source = BrowseSource::Vault;
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let (_, off_full) = draw_once(&ctx, &mut st, true, egui::vec2(1280.0, 900.0), Vec::new());
        let (_, on_full) = draw_once(&ctx, &mut st, false, egui::vec2(1280.0, 900.0), Vec::new());
        assert!(!text_rects(&off_full)
            .iter()
            .any(|(t, _)| t == "实时快照（engine）"));
        assert!(text_rects(&on_full)
            .iter()
            .any(|(t, _)| t == "实时快照（engine）"));
        let mut tex = off_full.textures_delta;
        tex.clear();
        let mut tex2 = on_full.textures_delta;
        tex2.clear();
    }

    #[test]
    fn browse_rich_layout_has_no_text_overlap_or_horizontal_overflow() {
        for offline in [false, true] {
            for tab in [
                BrowseTab::Contacts,
                BrowseTab::Moments,
                BrowseTab::Favorites,
                BrowseTab::GroupMembers,
            ] {
                let mut st = rich_state();
                st.tab = tab;
                st.source = if offline {
                    BrowseSource::Vault
                } else {
                    BrowseSource::Live
                };
                for width in [1280.0f32, 860.0, 640.0] {
                    let size = egui::vec2(width, 900.0);
                    let ctx = egui::Context::default();
                    theme::apply(&ctx);
                    let mut last = None;
                    for _ in 0..2 {
                        let (_, mut full) = draw_once(&ctx, &mut st, offline, size, Vec::new());
                        full.textures_delta.clear();
                        last = Some(full);
                    }
                    let full = last.unwrap();
                    let texts = text_rects(&full);
                    assert!(!texts.is_empty(), "tab={tab:?} 应有文本绘制");
                    for (i, (ta, ra)) in texts.iter().enumerate() {
                        assert!(
                            ra.left() >= -1.0 && ra.right() <= size.x + 1.0,
                            "tab={tab:?} 文本横向越界: {ta:?} rect={ra:?} width={width}"
                        );
                        for (tb, rb) in texts.iter().skip(i + 1) {
                            let inter = ra.intersect(*rb);
                            let bad =
                                inter.is_positive() && inter.width() > 3.0 && inter.height() > 3.0;
                            assert!(
                                !bad,
                                "tab={tab:?} width={width} 文本重叠: {ta:?}({ra:?}) vs {tb:?}({rb:?})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn browse_label_and_size_helpers_cover_known_and_unknown() {
        assert_eq!(favorite_type_label("chat_record"), "合并转发");
        assert_eq!(favorite_type_label("miniprogram"), "小程序");
        assert_eq!(favorite_type_label("type_99"), "type_99");
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2.0 KB");
        assert_eq!(format_file_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_file_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}
