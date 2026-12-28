//! 联系人选择器浮层：从最近会话或全量联系人中按昵称挑选并自动填入 wxid。

use eframe::egui;

use crate::dto::SessionItem;
use crate::state::ContactPicker;
use crate::theme;

/// 输入停顿多久后自动触发搜索（和配置校验一个节奏）。
const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);

/// 选择器要触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum PickerAction {
    Search { keyword: String },
}

pub fn show(
    ctx: &egui::Context,
    picker: &mut ContactPicker,
    sessions: &[SessionItem],
) -> Option<PickerAction> {
    if !picker.open {
        return None;
    }

    let mut action = None;
    let mut open = true;

    egui::Window::new(format!("添加 · {}", picker.title))
        .open(&mut open)
        .default_width(560.0)
        .default_height(540.0)
        .min_width(420.0)
        .min_height(320.0)
        .default_pos(picker_pos(ctx))
        .resizable(true)
        .collapsible(false)
        .title_frame(
            egui::Frame::new()
                .fill(egui::Color32::from_rgb(245, 247, 249))
                .corner_radius(egui::CornerRadius {
                    nw: 10,
                    ne: 10,
                    sw: 0,
                    se: 0,
                })
                .inner_margin(egui::Margin::symmetric(14, 10)),
        )
        // 关掉淡入：截图抓的是早期帧，动画没走完会看不见
        .fade_in(false)
        .fade_out(false)
        .show(ctx, |ui| {
            action = body(ui, picker, sessions);
        });

    if !open {
        picker.open = false;
    }

    action
}

/// 算一个一定在窗口内、靠左居中偏上的位置（避免跑出屏幕右边界被截断）。
fn picker_pos(ctx: &egui::Context) -> egui::Pos2 {
    const PICKER_W: f32 = 560.0;
    const PICKER_H: f32 = 540.0;
    let vp = ctx
        .input(|i| i.viewport().inner_rect)
        .unwrap_or(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        ));

    let x: f32 = 20.0;
    let y: f32 = ((vp.height() - PICKER_H) * 0.5).max(20.0);
    let x = x.min((vp.width() - PICKER_W - 20.0).max(8.0));
    let y = y.min((vp.height() - 120.0).max(8.0));
    egui::pos2(vp.left() + x, vp.top() + y)
}

fn body(
    ui: &mut egui::Ui,
    picker: &mut ContactPicker,
    sessions: &[SessionItem],
) -> Option<PickerAction> {
    let mut action = None;

    // ─── 搜索框 ───
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        ui.label(theme::bold("搜索", 12.5).color(theme::TEXT_SECONDARY));
        let clear_w = if picker.keyword.is_empty() { 0.0 } else { 56.0 };
        let edit_w = (ui.available_width() - clear_w - 140.0).max(120.0);
        let resp = ui.add(
            egui::TextEdit::singleline(&mut picker.keyword)
                .hint_text("输入昵称 / 备注 / 微信号 / wxid")
                .desired_width(edit_w),
        );
        if resp.changed() {
            picker.mark_input();
        }
        let enter_pressed = (resp.has_focus() || resp.lost_focus())
            && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let clicked_search = ui.button("搜索").clicked();
        let kw = picker.keyword.trim().to_string();
        if !kw.is_empty() && (enter_pressed || clicked_search) {
            action = Some(PickerAction::Search { keyword: kw });
        }
        if !picker.keyword.is_empty() && ui.button("清空").clicked() {
            picker.keyword.clear();
            picker.mark_input();
        }
    });

    // ─── 提示行 ───
    ui.horizontal(|ui| {
        if picker.searching {
            ui.label(theme::caption("正在搜索…"));
        } else if let Some(e) = &picker.error {
            ui.label(
                egui::RichText::new(format!("搜索失败：{e}"))
                    .size(12.0)
                    .color(theme::BAD_TEXT),
            );
        } else if picker.keyword.trim().is_empty() {
            ui.label(theme::caption(
                "下面是最近会话。也可以输入关键词搜整个联系人表。",
            ));
        } else {
            ui.label(theme::caption(format!(
                "找到 {} 个结果",
                picker.results.len()
            )));
        }
    });

    ui.separator();

    // ─── 列表 ───
    let list_height = (ui.available_height() - 44.0).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt("picker-list")
        .auto_shrink([false, false])
        .max_height(list_height)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
            if picker.keyword.trim().is_empty() {
                session_list(ui, picker, sessions);
            } else {
                result_list(ui, picker);
            }
        });

    ui.separator();

    // ─── 底部 ───
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        ui.label(theme::caption("点一行即添加"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("关闭").clicked() {
                picker.open = false;
            }
        });
    });

    // debounce：停手 400ms 后才真搜
    if picker.needs_search() {
        match picker.last_input_at {
            Some(at) if at.elapsed() >= SEARCH_DEBOUNCE => {
                action = Some(PickerAction::Search {
                    keyword: picker.keyword.trim().to_string(),
                });
            }
            Some(_) => {
                ui.ctx().request_repaint_after(SEARCH_DEBOUNCE);
            }
            None => {}
        }
    }

    action
}

/// 关键词为空时显示的「最近会话」列表（只读借用 picker，不克隆向量）。
fn session_list(ui: &mut egui::Ui, picker: &mut ContactPicker, sessions: &[SessionItem]) {
    let mut picked: Option<(String, String)> = None;
    let mut shown = 0usize;

    for s in sessions {
        if picker.existing.iter().any(|x| x == &s.username) {
            continue;
        }
        shown += 1;
        if picker_row(
            ui,
            s.title(),
            &s.subtitle_for_picker(),
            s.is_group,
            &s.username,
        ) {
            picked = Some((s.username.clone(), s.title().to_string()));
            break;
        }
    }

    if let Some((id, name)) = picked {
        picker.pick(id, name);
        return;
    }

    if shown == 0 {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            if sessions.is_empty() {
                ui.add(
                    egui::Label::new(theme::caption(
                        "还没有会话数据。先在主界面点「刷新」拉一次会话列表，或者直接输入关键词搜索。",
                    ))
                    .wrap(),
                );
            } else {
                ui.label(theme::caption("最近会话里的人都已经加过了"));
            }
        });
    }
}

/// 有关键词时显示的搜索结果（直接借用 slice + 只记录命中项，零 Vec 克隆）。
fn result_list(ui: &mut egui::Ui, picker: &mut ContactPicker) {
    if picker.results.is_empty() && !picker.searching {
        ui.label(theme::caption("没找到匹配的联系人"));
        return;
    }

    let mut picked: Option<(String, String)> = None;
    for c in &picker.results {
        let already = picker.existing.iter().any(|x| x == &c.wxid);
        if picker_row_with_state(ui, c.title(), &c.subtitle(), c.is_group, already, &c.wxid)
            && !already
        {
            picked = Some((c.wxid.clone(), c.title().to_string()));
            break;
        }
    }
    if let Some((id, name)) = picked {
        picker.pick(id, name);
    }
}

/// 一行可点的联系人。
fn picker_row(ui: &mut egui::Ui, title: &str, subtitle: &str, is_group: bool, wxid: &str) -> bool {
    picker_row_with_state(ui, title, subtitle, is_group, false, wxid)
}

/// 一行可点的联系人（带「已添加」状态）。
///
/// 所有行左侧统一放 36×36 头像块，文字列从头像右侧同一 x 坐标开始 ——
/// 避免旧版「群聊多一个蓝标导致标题右缩、普通行没蓝标」造成的左缘参差不齐。
fn picker_row_with_state(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    is_group: bool,
    already: bool,
    wxid: &str,
) -> bool {
    let row_h = 56.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), row_h),
        if already {
            egui::Sense::hover()
        } else {
            egui::Sense::click()
        },
    );

    let hovered = resp.hovered() && !already;
    if hovered {
        ui.painter().rect_filled(rect, 8.0, theme::BG_HOVER);
    }

    let text_color = if already {
        theme::TEXT_MUTED
    } else {
        theme::TEXT
    };
    let avatar = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 8.0, rect.center().y - 18.0),
        egui::vec2(36.0, 36.0),
    );
    theme::draw_avatar(ui, avatar, title, wxid, is_group);

    let x = avatar.right() + 12.0;
    let right_limit = rect.right() - 12.0;
    let status_font = egui::FontId::proportional(12.0);
    let status_text = if already {
        "已添加"
    } else if hovered {
        "+ 添加"
    } else {
        ""
    };
    let status_w = if status_text.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(status_text.to_owned(), status_font.clone(), text_color)
            .size()
            .x
    };
    let text_w = (right_limit - x - status_w - 12.0).max(40.0);

    if subtitle.is_empty() {
        let t = theme::truncate_text(
            ui.painter(),
            title,
            egui::FontId::proportional(13.5),
            text_w,
        );
        ui.painter().text(
            egui::pos2(x, rect.center().y - 10.0),
            egui::Align2::LEFT_TOP,
            t,
            egui::FontId::proportional(13.5),
            text_color,
        );
    } else {
        let t = theme::truncate_text(
            ui.painter(),
            title,
            egui::FontId::proportional(13.5),
            text_w,
        );
        ui.painter().text(
            egui::pos2(x, rect.top() + 8.0),
            egui::Align2::LEFT_TOP,
            t,
            egui::FontId::proportional(13.5),
            text_color,
        );
        let s = theme::truncate_text(
            ui.painter(),
            subtitle,
            egui::FontId::proportional(11.5),
            text_w,
        );
        ui.painter().text(
            egui::pos2(x, rect.top() + 31.0),
            egui::Align2::LEFT_TOP,
            s,
            egui::FontId::proportional(11.5),
            theme::TEXT_MUTED,
        );
    }

    if !status_text.is_empty() {
        ui.painter().text(
            egui::pos2(right_limit, rect.center().y - 9.0),
            egui::Align2::RIGHT_TOP,
            status_text,
            status_font,
            if already {
                theme::TEXT_MUTED
            } else {
                theme::ACCENT_TEXT
            },
        );
    }

    resp.clicked() && !already
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::ContactItem;

    fn contact(wxid: &str, nick: &str, remark: &str) -> ContactItem {
        ContactItem {
            wxid: wxid.into(),
            nick_name: nick.into(),
            remark: remark.into(),
            display: if remark.is_empty() {
                nick.into()
            } else {
                remark.into()
            },
            ..Default::default()
        }
    }

    #[test]
    fn subtitle_always_shows_wxid() {
        // ★ 这条是整个功能的核心价值：用户必须能看见 wxid，
        // 否则他不知道"要填的那串东西"是什么。
        let c = contact("wxid_abc", "小满", "");
        assert_eq!(c.title(), "小满");
        assert!(
            c.subtitle().contains("wxid_abc"),
            "副标题必须带 wxid: {}",
            c.subtitle()
        );
    }

    #[test]
    fn subtitle_does_not_repeat_title() {
        // 备注和昵称都叫同一个名字时不要显示两遍
        let c = contact("wxid_abc", "张三", "");
        let sub = c.subtitle();
        assert_eq!(
            sub.matches("张三").count(),
            0,
            "主标题已经是张三，副标题不该重复: {sub}"
        );
    }

    #[test]
    fn subtitle_shows_nick_and_alias_when_remark_is_the_title() {
        // 真实场景：有备注时 display 就是备注（engine 的优先级是备注最高），
        // 所以主标题 = 备注，副标题该补上昵称、微信号、wxid ——
        // 这三样是用户确认「是不是同一个人」的依据。
        let mut c = contact("wxid_abc", "昵称A", "备注B");
        c.alias = "aliasC".into();
        assert_eq!(c.title(), "备注B");

        let sub = c.subtitle();
        assert!(sub.contains("昵称A"), "要显示昵称: {sub}");
        assert!(sub.contains("aliasC"), "要显示微信号: {sub}");
        assert!(
            sub.contains("wxid_abc"),
            "要显示 wxid（这是要填进配置的值）: {sub}"
        );
        assert!(
            !sub.contains("备注B"),
            "备注已经是主标题了，不该重复: {sub}"
        );
    }

    #[test]
    fn subtitle_shows_remark_when_nick_is_the_title() {
        // 没有备注时 display = 昵称，此时如果 remark 有值（老数据）要补出来
        let mut c = contact("wxid_abc", "昵称A", "");
        c.remark = "备注B".into();
        // 注意：display 已经是"昵称A"，remark 不同，所以要显示
        let sub = c.subtitle();
        assert!(sub.contains("备注B"), "{sub}");
    }

    #[test]
    fn group_is_marked_first() {
        let mut c = contact("123@chatroom", "技术群", "");
        c.is_group = true;
        assert!(
            c.subtitle().starts_with("群"),
            "群的标记要在最前面: {}",
            c.subtitle()
        );
    }

    #[test]
    fn title_falls_back_to_wxid() {
        let c = ContactItem {
            wxid: "wxid_only".into(),
            ..Default::default()
        };
        assert_eq!(c.title(), "wxid_only");
    }

    #[test]
    fn empty_contact_does_not_panic() {
        let c = ContactItem::default();
        assert_eq!(c.title(), "(未知)");
        assert_eq!(c.subtitle(), "");
    }

    #[test]
    fn debounce_interval_is_sane() {
        // 太短：打字时疯狂注入微信
        // 太长：用户觉得"卡住了"
        assert_eq!(SEARCH_DEBOUNCE.as_millis(), 400);
    }
}
