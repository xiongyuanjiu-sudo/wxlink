//! 待审批草稿审批窗口（普通 egui `Window`，不是独立原生 viewport）。
//!
//! # 为什么用普通 egui `Window`
//!
//! `request_screenshot` 只能抓主 viewport 的渲染结果，原生浮动 viewport 抓不到；
//! 而且审批草稿需要和主聊天窗口对照看上下文，普通浮层窗口最顺手。
//!
//! # 视图分层纪律
//!
//! 编辑缓冲直接写 `state.draft_edits`（用户每敲一个字都落在本地 map 里），
//! 网络动作通过返回 `DraftsAction` 交给 `app.rs` 发出，视图本身不碰网络句柄。

use eframe::egui;

use crate::dto::{DraftItem, DraftItemExt};
use crate::fmt;
use crate::state::AppState;
use crate::theme;

/// 草稿审批窗口上报给应用层的网络动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftsAction {
    Refresh,
    Approve {
        draft_id: u64,
        edited_text: Option<String>,
    },
    Reject {
        draft_id: u64,
    },
}

/// 校验编辑框内容并计算 `bot_approve` 的 `edited_text` 参数。
///
/// - 空白内容返回 `Err`（界面在卡片上提示「回复内容不能为空」，不发请求）；
/// - 与草稿原回复完全一致返回 `Ok(None)`（省略 `edited_text`，engine 发原稿，保留原始换行）；
/// - 用户改过字返回 `Ok(Some(trim 后文本))`（协议要求 `edited_text` trim 后非空）。
pub fn plan_approve_text(current: &str, original: &str) -> Result<Option<String>, &'static str> {
    let trimmed = current.trim();
    if trimmed.is_empty() {
        return Err("回复内容不能为空");
    }
    if current == original {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

/// 对方原文过长时截断前 `max_chars` 个字并加省略号，完整文本放 hover。
fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let mut it = text.chars();
    let head: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        (format!("{head}…"), true)
    } else {
        (text.to_string(), false)
    }
}

fn source_label(source: &str) -> &str {
    match source {
        "llm" => "LLM",
        "exact" => "精确匹配",
        "contains" => "包含匹配",
        "regex" => "正则匹配",
        "command" => "指令",
        "fallback" => "兜底",
        "" => "未知来源",
        other => other,
    }
}

/// 画草稿审批窗口。返回用户本帧点击产生的动作（关闭窗口直接写回 `show_drafts_window`）。
pub fn show(ctx: &egui::Context, state: &mut AppState) -> Option<DraftsAction> {
    if !state.show_drafts_window {
        return None;
    }

    let count = if state.drafts_loaded {
        state.drafts.len()
    } else {
        state
            .status_or_default()
            .bot
            .drafts_pending
            .max(state.drafts.len())
    };
    let title = format!("待审批草稿（{count}）");
    let mut action = None;
    let mut open = true;
    let pos = default_window_pos(ctx);
    let height = default_window_height(ctx);

    egui::Window::new(title)
        .open(&mut open)
        .default_pos(pos)
        .default_width(720.0)
        .default_height(height)
        .min_width(480.0)
        .min_height(300.0)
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
                .inner_margin(egui::Margin::symmetric(14, 8)),
        )
        // 截图抓的是早期帧，关淡入淡出防止半透明发虚。
        .fade_in(false)
        .fade_out(false)
        .show(ctx, |ui| {
            action = body(ui, state);
        });

    if !open {
        state.show_drafts_window = false;
    }
    action
}

/// 默认放在顶栏正下方的居中位置（用客户区本地坐标 `viewport_rect`，不受窗口屏幕位置影响）。
fn default_window_pos(ctx: &egui::Context) -> egui::Pos2 {
    let vp = ctx.viewport_rect();
    let x = ((vp.width() - 720.0) * 0.5).max(16.0);
    egui::pos2(vp.left() + x, vp.top() + 50.0)
}

/// 默认高度尽量一屏放下 3 张草稿卡片（含警告条与按钮），同时不顶穿窗口底边。
fn default_window_height(ctx: &egui::Context) -> f32 {
    (ctx.viewport_rect().height() - 90.0).clamp(480.0, 780.0)
}

/// 带语义浅底/边框的可换行提示框（不用裸 `ui.label` 防止长错误串横向撑破卡片）。
fn notice_box(ui: &mut egui::Ui, kind: theme::BannerKind, text: &str) {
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

fn body(ui: &mut egui::Ui, state: &mut AppState) -> Option<DraftsAction> {
    let mut action = None;

    // 顶部工具行：左摘要 + 右「刷新」。
    // 注意不能用裸 `ui.with_layout(right_to_left)` 放在自动高度的垂直容器里：那会拿到 inf 高度，
    // 垂直居中会把子内容推飞并撑出几百像素空白。这里用显式有限高度的 allocate_ui_with_layout。
    let row_w = ui.available_width();
    ui.allocate_ui_with_layout(
        egui::vec2(row_w, 26.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().interact_size.y = 26.0;
            let mut summary = format!("共 {} 条待审批 · 批准会真的发到微信", state.drafts.len());
            if state.drafts_loading {
                summary.push_str("（刷新中…）");
            }
            ui.label(theme::caption(summary).color(theme::TEXT_SECONDARY));
            let rem_w = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::vec2(rem_w, 26.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    if theme::small_btn(ui, "刷新", !state.drafts_loading)
                        .on_hover_text("立即从 engine 重新拉取待审批草稿列表")
                        .clicked()
                    {
                        action = Some(DraftsAction::Refresh);
                    }
                },
            );
        },
    );
    ui.add_space(4.0);

    if let Some(err) = &state.drafts_error {
        notice_box(ui, theme::BannerKind::Error, err);
        ui.add_space(6.0);
    }

    let scroll_h = (ui.available_height() - 4.0).max(100.0);
    egui::ScrollArea::vertical()
        .id_salt("drafts-window-scroll")
        .auto_shrink([false, false])
        .max_height(scroll_h)
        .show(ui, |ui| {
            if state.drafts.is_empty() {
                if state.drafts_loading && !state.drafts_loaded {
                    ui.label(theme::caption("正在加载待审批草稿…"));
                } else {
                    ui.add_space(12.0);
                    ui.label(theme::bold("当前没有待审批草稿", 13.5).color(theme::TEXT_SECONDARY));
                    let draft_mode_on = state.status.as_ref().is_some_and(|s| s.bot.draft_mode)
                        || state.drafts_draft_mode;
                    if !draft_mode_on {
                        ui.add_space(4.0);
                        ui.label(theme::caption(
                            "当前草稿模式未开启，可在配置里打开 draft_mode",
                        ));
                    }
                }
                return;
            }

            let now_ts = fmt::now_unix();
            for i in 0..state.drafts.len() {
                let draft = state.drafts[i].clone();
                egui::Frame::new()
                    .fill(theme::BG_SUBTLE)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        draft_card(ui, state, &draft, now_ts, &mut action);
                    });
                ui.add_space(8.0);
            }
        });

    action
}

fn draft_card(
    ui: &mut egui::Ui,
    state: &mut AppState,
    draft: &DraftItem,
    now_ts: i64,
    action: &mut Option<DraftsAction>,
) {
    // engine 已认领为 approving（发送中）或本地有在飞请求时禁用两个操作按钮，双保险防连点。
    let busy = state.draft_busy_ids.contains(&draft.id) || draft.is_approving();

    // ── 标题行：会话名（wxid）+ 来源 + 时间 + 状态胶囊（允许折行，窄窗口不重叠）──
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
        ui.spacing_mut().interact_size.y = 22.0;
        let target_text = match state.resolve_display_name(&draft.target) {
            Some(name) => format!("{name}（{}）", draft.target),
            None => draft.target.clone(),
        };
        ui.label(theme::bold(target_text, 13.0).color(theme::TEXT));
        ui.label(theme::caption(format!(
            "来源 {}",
            source_label(&draft.source)
        )));
        if draft.created_at > 0 {
            let ts = i64::try_from(draft.created_at).unwrap_or(now_ts);
            ui.label(theme::caption(format!(
                "{}（{}）",
                fmt::format_clock(ts, false),
                fmt::format_relative(ts, now_ts)
            )));
        }
        if draft.is_approving() {
            theme::pill(
                ui,
                "发送中…",
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            );
        } else if state.draft_busy_ids.contains(&draft.id) {
            theme::pill(
                ui,
                "处理中…",
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            );
        }
    });

    // ── 对方原文（前 300 字内联显示，超长截断并 hover 看全文）──
    let (incoming_preview, truncated) = truncate_chars(&draft.incoming_text, 300);
    let incoming_label = ui.add(
        egui::Label::new(
            egui::RichText::new(format!("收到：{incoming_preview}"))
                .size(12.5)
                .color(theme::TEXT),
        )
        .wrap(),
    );
    if truncated {
        incoming_label.on_hover_text(&draft.incoming_text);
    }

    // ── 可编辑回复框（绑定 state.draft_edits 中该草稿的缓冲）──
    ui.label(theme::caption("回复（可编辑）：").color(theme::TEXT_SECONDARY));
    let edit_w = ui.available_width();
    let buf = state
        .draft_edits
        .entry(draft.id)
        .or_insert_with(|| draft.reply.clone());
    ui.add(
        egui::TextEdit::multiline(buf)
            .desired_width(edit_w)
            .desired_rows(2),
    );
    if state
        .draft_edits
        .get(&draft.id)
        .is_some_and(|cur| cur != &draft.reply)
    {
        ui.label(
            egui::RichText::new("已改字（批准时将发送上方修改后的内容）")
                .size(11.5)
                .color(theme::ACCENT_TEXT),
        );
    }

    // ── 校验/操作错误、上次失败或孤儿核对警告、过期语境提示 ──
    if let Some(err) = state.draft_edit_errors.get(&draft.id) {
        notice_box(ui, theme::BannerKind::Error, err);
    }
    if let Some(last_err) = draft.last_error.as_deref().filter(|s| !s.trim().is_empty()) {
        notice_box(ui, theme::BannerKind::Warn, last_err);
    }
    if draft.stale.unwrap_or(false) {
        notice_box(
            ui,
            theme::BannerKind::Warn,
            &format!(
                "语境可能已变：对方在草稿后又发了 {} 条消息，或草稿已较久，请确认后再发",
                draft.newer_incoming_count.unwrap_or(0)
            ),
        );
    }

    // ── 操作按钮行：ui.horizontal 自带有限高度（用 interact_size.y），不继承外部右向布局 ──
    ui.spacing_mut().interact_size.y = 26.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
        ui.spacing_mut().interact_size.y = 26.0;

        if theme::small_primary_btn(ui, "批准并发送", !busy)
            .on_hover_text("把当前编辑框内容真正发到微信（未改字则发草稿原文）；只有发送成功才出队")
            .clicked()
        {
            let current = state
                .draft_edits
                .get(&draft.id)
                .cloned()
                .unwrap_or_else(|| draft.reply.clone());
            match plan_approve_text(&current, &draft.reply) {
                Ok(edited_text) => {
                    state.draft_edit_errors.remove(&draft.id);
                    *action = Some(DraftsAction::Approve {
                        draft_id: draft.id,
                        edited_text,
                    });
                }
                Err(msg) => {
                    state.draft_edit_errors.insert(draft.id, msg.to_string());
                }
            }
        }

        if theme::danger_button(ui, "拒绝", !busy)
            .on_hover_text("丢弃这条草稿，不会向微信发送任何消息")
            .clicked()
        {
            *action = Some(DraftsAction::Reject { draft_id: draft.id });
        }

        if theme::small_btn(ui, "还原原文", !busy)
            .on_hover_text("把编辑框恢复为草稿最初生成的回复")
            .clicked()
        {
            state.draft_edits.insert(draft.id, draft.reply.clone());
            state.draft_edit_errors.remove(&draft.id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_approve_text_rules() {
        assert_eq!(
            plan_approve_text("  \n\t ", "原回复"),
            Err("回复内容不能为空")
        );
        assert_eq!(plan_approve_text("原回复", "原回复"), Ok(None));
        assert_eq!(plan_approve_text("原回复\n", "原回复\n"), Ok(None));
        assert_eq!(
            plan_approve_text("  改后的内容 \n", "原回复"),
            Ok(Some("改后的内容".to_string()))
        );
    }

    #[test]
    fn truncate_chars_counts_chars_not_bytes() {
        let s = "汉".repeat(305);
        let (out, cut) = truncate_chars(&s, 300);
        assert!(cut);
        assert_eq!(out.chars().count(), 301);
        assert!(out.ends_with('…'));
        let (short, cut2) = truncate_chars("短文本", 300);
        assert!(!cut2 && short == "短文本");
    }

    /// 把草稿窗口真正画几帧，断言关键文案确实出现在渲染结果里（不只是状态字段存在）。
    #[test]
    fn drafts_window_draws_cards_warnings_and_buttons() {
        let mut st = AppState {
            show_drafts_window: true,
            drafts_loaded: true,
            drafts_draft_mode: true,
            drafts: vec![
                DraftItem {
                    id: 1,
                    target: "wxid_demo_friend".into(),
                    incoming_text: "今天加班好累".into(),
                    reply: "先休息一下".into(),
                    source: "llm".into(),
                    created_at: 1_731_200_000,
                    status: Some("pending".into()),
                    ..Default::default()
                },
                DraftItem {
                    id: 2,
                    target: "88888888@chatroom".into(),
                    incoming_text: "在吗".into(),
                    reply: "在的".into(),
                    source: "llm".into(),
                    created_at: 1_731_200_000,
                    stale: Some(true),
                    newer_incoming_count: Some(5),
                    last_error: Some("上次发送被限流，草稿已保留，可重试".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        st.draft_edits.insert(1, "先休息一下".into());
        st.draft_edits.insert(2, "在的".into());

        let ctx = egui::Context::default();
        let mut rendered: Vec<String> = Vec::new();
        for _ in 0..3 {
            rendered.clear();
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    show(ctx, &mut st);
                },
            );
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    rendered.push(t.galley.text().to_string());
                }
            }
            let mut tex = full.textures_delta;
            tex.clear();
        }
        let joined = rendered.join(" | ");
        assert!(
            rendered.iter().any(|t| t.contains("待审批草稿（2）")),
            "窗口标题要带待批数量: {joined}"
        );
        for needle in [
            "收到：今天加班好累",
            "批准并发送",
            "拒绝",
            "还原原文",
            "语境可能已变",
            "上次发送被限流，草稿已保留，可重试",
        ] {
            assert!(
                rendered.iter().any(|t| t.contains(needle)),
                "界面必须真的画出「{needle}」，实际: {joined}"
            );
        }
    }
}
