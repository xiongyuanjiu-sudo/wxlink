//! 日志视图：顶栏胶囊打开的浮层窗口（已取代底部半屏日志栏），支持级别筛选、关键词过滤、复制日志与清空控制。
//!
//! # 为什么浮层用主 viewport 内的普通 `egui::Window`
//!
//! 原生独立 viewport 抓不到 `PrintWindow` / `request_screenshot` 截图，也无法盖在主窗口内部对照聊天看；
//! 普通 `egui::Window` 与引擎控制面板、草稿审批窗口一样在主窗口内绘制，用户可拖动、可拉伸。

use eframe::egui;

use crate::state::{AppState, LogFilter};
use crate::theme;

/// 日志区要触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum LogAction {
    Clear,
    Close,
}

/// 级别对应的 `(标签, 标签颜色, 正文颜色)`。
///
/// 为什么不能直接用 `LogLine::is_error()` 给文字上色：那个方法把 `warn` 和 `error`
/// 归成一类（给「警告/错误」筛选器用的），直接拿它上色会让「限流等待」这种普通警告
/// 显示成刺眼的红色报错，用户分不清到底出错了还是只是在排队。
fn level_style(level: &str) -> (&'static str, egui::Color32, egui::Color32) {
    let l = level.trim();
    if l.eq_ignore_ascii_case("error") || l.eq_ignore_ascii_case("err") {
        ("[ERR ]", theme::BAD_TEXT, theme::BAD_TEXT)
    } else if l.eq_ignore_ascii_case("warn") || l.eq_ignore_ascii_case("warning") {
        ("[WARN]", theme::WARN_TEXT, theme::WARN_TEXT)
    } else if l.eq_ignore_ascii_case("debug") || l.eq_ignore_ascii_case("trace") {
        ("[DBG ]", theme::TEXT_MUTED, theme::TEXT_MUTED)
    } else {
        ("[INFO]", theme::ACCENT_TEXT, theme::TEXT)
    }
}

/// 画日志区内部内容（工具栏 + 过滤列表）。供浮层窗口或测试直接嵌入任意容器。
pub fn show(ui: &mut egui::Ui, state: &mut AppState) -> Option<LogAction> {
    let mut action = None;
    let filtered = state.filtered_log_indices();

    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        ui.label(theme::section_title("日志"));
        let count_text = if filtered.len() == state.logs.len() {
            format!("{} 行", state.logs.len())
        } else {
            format!("{}/{} 行", filtered.len(), state.logs.len())
        };
        ui.label(theme::caption(count_text));

        theme::segmented(
            ui,
            &mut state.log_filter,
            &[
                (LogFilter::Normal, "常规"),
                (LogFilter::WarnError, "警告/错误"),
                (LogFilter::All, "含调试"),
            ],
        );

        let edit_w = 160.0_f32.min((ui.available_width() - 150.0).max(70.0));
        ui.add_sized(
            egui::vec2(edit_w, 28.0),
            egui::TextEdit::singleline(&mut state.log_query).hint_text("过滤日志…"),
        );
        if !state.log_query.is_empty()
            && theme::small_btn(ui, "×", true)
                .on_hover_text("清空过滤词")
                .clicked()
        {
            state.log_query.clear();
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
            if theme::danger_button(ui, "清空", !state.logs.is_empty()).clicked() {
                action = Some(LogAction::Clear);
            }
            if theme::small_btn(ui, "复制", !filtered.is_empty())
                .on_hover_text("复制当前筛选出的全部日志")
                .clicked()
            {
                let mut text = String::new();
                for &idx in &filtered {
                    let line = &state.logs[idx];
                    text.push_str(&format!(
                        "[{} {}] {}\n",
                        crate::fmt::format_clock(line.ts, true),
                        line.level,
                        line.text
                    ));
                }
                crate::copy::copy(ui.ctx(), &text);
            }
            ui.checkbox(
                &mut state.log_auto_scroll,
                egui::RichText::new("滚底")
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
        });
    });

    ui.add_space(2.0);

    // 日志画布：浅灰底内框铺满剩余高度，避免下方露出一块没有容器边界的白板。
    egui::Frame::new()
        .fill(theme::BG_SUBTLE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            // Frame 的 total_margin 为 18px（上下内边距 16 + 描边 2），content_ui 的 max_rect 已扣除它；
            // 直接用 ui.available_height() 而非再减一次，防止内容高度超出父容器触发 Window/Resize 逐帧累加。
            let inner_h = ui.available_height().max(24.0);
            ui.set_min_height(inner_h);
            egui::ScrollArea::vertical()
                .id_salt("log-scroll")
                .max_height(inner_h)
                .auto_shrink([false, false])
                .stick_to_bottom(state.log_auto_scroll)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if filtered.is_empty() {
                        let empty_hint = if state.logs.is_empty() {
                            "暂无日志"
                        } else {
                            "当前过滤条件下无匹配日志"
                        };
                        ui.label(theme::caption(empty_hint));
                        return;
                    }
                    for &idx in &filtered {
                        let line = &state.logs[idx];
                        let (tag, tag_color, text_color) = level_style(&line.level);
                        let mono = egui::FontId::new(11.5, egui::FontFamily::Monospace);
                        let body_font = egui::FontId::new(12.5, egui::FontFamily::Proportional);

                        // 用一个 LayoutJob 画整行：时间戳与级别标签走 Consolas 等宽，
                        // 标签补齐到固定字符数后正文列严格对齐；多行时自动折行且整行可选中复制。
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            &format!("{} ", crate::fmt::format_clock(line.ts, true)),
                            0.0,
                            egui::TextFormat {
                                font_id: mono.clone(),
                                color: theme::TEXT_MUTED,
                                ..Default::default()
                            },
                        );
                        job.append(
                            &format!("{tag}  "),
                            0.0,
                            egui::TextFormat {
                                font_id: mono,
                                color: tag_color,
                                ..Default::default()
                            },
                        );
                        job.append(
                            &line.text,
                            0.0,
                            egui::TextFormat {
                                font_id: body_font,
                                color: text_color,
                                ..Default::default()
                            },
                        );
                        ui.add(egui::Label::new(job).wrap());
                    }
                });
        });

    action
}

/// 画顶栏「日志」胶囊对应的日志浮层窗口。未打开时返回 `None`。
pub fn show_overlay(ctx: &egui::Context, state: &mut AppState) -> Option<LogAction> {
    if !state.log_panel_open {
        return None;
    }

    let mut open = state.log_panel_open;
    let mut action = None;

    let viewport = ctx.input(|i| i.viewport_rect());
    let win_w = (viewport.width() - 48.0).clamp(380.0, 840.0);
    let win_h = (viewport.height() * 0.44).clamp(240.0, 460.0);
    let pos = egui::pos2(
        (viewport.right() - win_w - 18.0).max(8.0),
        (viewport.top() + 56.0).max(8.0),
    );
    let max_w = (viewport.width() - 24.0).max(360.0);
    let max_h = (viewport.height() - 80.0).max(240.0);

    egui::Window::new(theme::bold("运行日志", 14.0).color(theme::TEXT))
        .id(egui::Id::unique("wxlink-log-overlay"))
        .open(&mut open)
        .title_bar(true)
        .default_pos(pos)
        .default_size(egui::vec2(win_w, win_h))
        .min_size(egui::vec2(340.0, 200.0))
        .max_size(egui::vec2(max_w, max_h))
        .resizable(true)
        .collapsible(false)
        .frame(
            egui::Frame::new()
                .fill(theme::BG_SURFACE)
                .stroke(egui::Stroke::new(1.0, theme::BORDER))
                .corner_radius(12.0)
                .shadow(egui::Shadow {
                    offset: [0, 8],
                    blur: 24,
                    spread: 0,
                    color: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 32),
                })
                .inner_margin(egui::Margin::symmetric(14, 10)),
        )
        .show(ctx, |ui| {
            if let Some(a) = show(ui, state) {
                action = Some(a);
            }
        });

    // 用户点标题栏自带 X 时 `open` 变 false，上报 Close 由 app 统一关闭状态并清零未读。
    if !open {
        action = Some(LogAction::Close);
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_logs_are_amber_not_error_red() {
        let (_, warn_tag_fg, warn_body_fg) = level_style("warn");
        assert_eq!(warn_tag_fg, theme::WARN_TEXT);
        assert_eq!(warn_body_fg, theme::WARN_TEXT);
        assert_ne!(warn_body_fg, theme::BAD_TEXT);

        let (err_tag, err_fg, _) = level_style("ERROR");
        assert_eq!(err_tag, "[ERR ]");
        assert_eq!(err_fg, theme::BAD_TEXT);

        let (_, dbg_fg, _) = level_style("debug");
        assert_eq!(dbg_fg, theme::TEXT_MUTED);
    }

    #[test]
    fn level_tags_have_fixed_display_width_for_column_alignment() {
        for level in ["info", "warn", "error", "debug"] {
            let (tag, _, _) = level_style(level);
            assert_eq!(tag.chars().count(), 6, "{tag} 宽度必须固定为 6 字符");
        }
    }

    #[test]
    fn overlay_window_size_does_not_grow_across_many_frames() {
        let ctx = egui::Context::default();
        let mut state = AppState::default();
        for i in 0..50 {
            state.log(
                if i % 7 == 0 {
                    "error"
                } else if i % 5 == 0 {
                    "warn"
                } else {
                    "info"
                },
                format!("第 {i} 条测试日志：模拟引擎连接、会话同步与消息收发的长文本详情，验证折行也不会撑高窗口"),
            );
        }
        state.log_panel_open = true;

        let window_id = egui::Id::unique("wxlink-log-overlay");
        let mut rects = Vec::new();
        for frame in 0..20 {
            let mut action = None;
            let full = ctx.run_ui(Default::default(), |ui| {
                action = show_overlay(ui.ctx(), &mut state);
            });
            assert_eq!(
                action, None,
                "没有点击时不应产生动作，且窗口自身不应报关闭（第 {frame} 帧）"
            );
            assert!(state.log_panel_open);
            let rect = ctx
                .memory(|m| m.area_rect(window_id))
                .unwrap_or_else(|| panic!("第 {frame} 帧应能查到日志浮层矩形"));
            rects.push(rect);
            let mut tex = full.textures_delta;
            tex.clear();
        }

        let (h3, h10, h20) = (rects[3].height(), rects[10].height(), rects[19].height());
        assert!(
            (h10 - h3).abs() < 2.0,
            "日志浮层高度在逐帧膨胀：第 3 帧 {h3}，第 10 帧 {h10}（全部高度：{:?}）",
            rects.iter().map(|r| r.height()).collect::<Vec<_>>()
        );
        assert!(
            (h20 - h10).abs() < 2.0,
            "日志浮层高度后期仍在膨胀：第 10 帧 {h10}，第 20 帧 {h20}"
        );
        assert!(
            (rects[10].width() - rects[3].width()).abs() < 2.0,
            "日志浮层宽度不应逐帧膨胀：{:?}",
            rects.iter().map(|r| r.width()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn overlay_window_size_stays_stable_at_desktop_viewports() {
        for (vw, vh) in [(1280.0_f32, 800.0_f32), (800.0, 600.0)] {
            let ctx = egui::Context::default();
            let mut state = AppState::default();
            for i in 0..50 {
                state.log(
                    "info",
                    format!("第 {i} 条普通日志，用来验证常规桌面分辨率下尺寸稳定"),
                );
            }
            state.log_panel_open = true;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(vw, vh),
                )),
                ..Default::default()
            };
            let mut sizes = Vec::new();
            for _ in 0..15 {
                let full = ctx.run_ui(raw.clone(), |ui| {
                    assert_eq!(show_overlay(ui.ctx(), &mut state), None);
                });
                let r = ctx
                    .memory(|m| m.area_rect(egui::Id::unique("wxlink-log-overlay")))
                    .expect("浮层矩形存在");
                sizes.push(r.size());
                let mut tex = full.textures_delta;
                tex.clear();
            }
            assert!(
                (sizes[14].y - sizes[3].y).abs() < 2.0 && (sizes[14].x - sizes[3].x).abs() < 2.0,
                "视口 {vw}x{vh} 下日志浮层尺寸漂移：第 3 帧 {:?}，第 15 帧 {:?}",
                sizes[3],
                sizes[14]
            );
        }
    }

    #[test]
    fn overlay_closed_returns_none_and_close_button_reports_close() {
        let ctx = egui::Context::default();
        let mut state = AppState::default();
        state.log("info", "一条本地日志");

        // 关闭状态下不渲染。
        let full = ctx.run_ui(Default::default(), |ui| {
            assert_eq!(show_overlay(ui.ctx(), &mut state), None);
        });
        let mut tex = full.textures_delta;
        tex.clear();

        // 打开后扫描标题栏右上角找到自带关闭 X，验证上报 LogAction::Close。
        state.log_panel_open = true;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 900.0),
            )),
            ..Default::default()
        };
        for _ in 0..3 {
            let full = ctx.run_ui(raw.clone(), |ui| {
                show_overlay(ui.ctx(), &mut state);
            });
            let mut tex = full.textures_delta;
            tex.clear();
        }
        let rect = ctx
            .memory(|m| m.area_rect(egui::Id::unique("wxlink-log-overlay")))
            .expect("窗口已打开");

        let mut got_close = false;
        for dx in (6..70).step_by(2) {
            let pos = egui::pos2(rect.right() - dx as f32, rect.top() + 22.0);
            let frames: Vec<Vec<egui::Event>> = vec![
                vec![egui::Event::PointerMoved(pos)],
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
            ];
            for events in frames {
                let mut input = raw.clone();
                input.events = events;
                let mut action = None;
                let full = ctx.run_ui(input, |ui| {
                    action = show_overlay(ui.ctx(), &mut state);
                });
                if action == Some(LogAction::Close) {
                    got_close = true;
                }
                let mut tex = full.textures_delta;
                tex.clear();
            }
            if got_close {
                break;
            }
            state.log_panel_open = true;
        }
        assert!(got_close, "点击日志浮层标题栏 X 必须返回 LogAction::Close");
    }
}
