//! 左侧会话列表：支持关键词筛选、监控状态标记与右键快捷控制。

use eframe::egui;

use crate::fmt;
use crate::state::{AppState, SessionFilter};
use crate::theme;

/// 会话列表要触发的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum SessionAction {
    /// 用户点了某个会话，切过去读它的消息。
    Select { index: usize, target: String },
    /// 用户点了刷新（强制重扫，会注入）。
    Refresh,
    /// 将会话快速加入配置（targets + allow）并打开配置弹窗确认。
    AddToConfig { wxid: String, display: String },
}

/// 虚拟滚动步长（含上下留白间隙）。
///
/// `show_rows` 按这个固定步长计算总高度和可见区间，因此闭包里必须把
/// `item_spacing.y` 清零，由 `draw_row` 内部自己控制卡片间距 —— 否则
/// 「步长 60 但每行实际占 60+6」会让列表越往下偏得越多。
const ROW_STEP: f32 = 60.0;

/// 画会话列表。
pub fn show(ui: &mut egui::Ui, state: &mut AppState) -> Option<SessionAction> {
    let mut action = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let title_resp = ui.label(theme::section_title("会话"));
        if !state.sessions.is_empty() {
            let count_text = theme::format_count(state.sessions.len() as u64);
            theme::pill(
                ui,
                &count_text,
                theme::TEXT_SECONDARY,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // 刷新会触发一次全量重扫，正在飞的时候不能再点
            let note_suffix = if state.sessions_note.is_empty() {
                String::new()
            } else {
                format!("\n上次扫描：{}", state.sessions_note)
            };
            if theme::small_btn(
                ui,
                "刷新",
                state.conn.is_connected() && !state.has_pending_injecting(),
            )
            .on_hover_text(format!("重新扫描会话列表（强制全量刷新）{note_suffix}"))
            .clicked()
            {
                action = Some(SessionAction::Refresh);
            }
        });
        // 原先「200 个会话 · 本次扫描 647 张表…」单独占一整行，和标题旁的「200」重复计数；
        // 改为挂到标题悬停提示里，把这一行高度还给会话列表。
        if !state.sessions_note.is_empty() {
            title_resp.on_hover_text(&state.sessions_note);
        }
    });

    if state.sessions.is_empty() {
        ui.add_space(32.0);
        ui.vertical_centered(|ui| {
            if state.conn.is_connected() {
                ui.label(egui::RichText::new("还没有会话数据").color(theme::TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.label(theme::caption("点上面的「刷新」扫一次"));
            } else {
                ui.label(egui::RichText::new("未连接到 engine").color(theme::TEXT_SECONDARY));
            }
        });
        return action;
    }

    ui.add_space(4.0);
    // ── 本地筛选（纯内存，零 IPC 开销）──
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let clear_w = if state.session_filter.is_empty() {
            0.0
        } else {
            44.0
        };
        let edit_w = (ui.available_width() - clear_w).max(80.0);
        ui.add_sized(
            egui::vec2(edit_w, 28.0),
            egui::TextEdit::singleline(&mut state.session_filter).hint_text("筛选名称 / wxid"),
        );
        if !state.session_filter.is_empty()
            && theme::small_btn(ui, "×", true)
                .on_hover_text("清空筛选")
                .clicked()
        {
            state.session_filter.clear();
        }
    });

    ui.horizontal(|ui| {
        theme::segmented(
            ui,
            &mut state.session_kind_filter,
            &[
                (SessionFilter::All, "全部"),
                (SessionFilter::Watched, "仅监控"),
                (SessionFilter::Groups, "群聊"),
            ],
        );
    });

    ui.separator();

    let filtered = state.filtered_session_indices();
    if filtered.is_empty() {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.label(theme::caption("没有匹配的会话"));
            ui.add_space(6.0);
            if theme::small_btn(ui, "重置筛选", true).clicked() {
                state.session_filter.clear();
                state.session_kind_filter = SessionFilter::All;
            }
        });
        return action;
    }

    // 不限制高度的话大列表会撑爆左栏 —— 必须可滚动。
    egui::ScrollArea::vertical()
        .id_salt("session-list")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_STEP, filtered.len(), |ui, row_range| {
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            let now = fmt::now_unix();
            for row_idx in row_range {
                let index = filtered[row_idx];
                let session = &state.sessions[index];
                let selected = state.selected == Some(index);
                let watched = state.is_session_watched(session);
                let response = draw_row(ui, index, session, selected, watched, now);
                if response.clicked() {
                    action = Some(SessionAction::Select {
                        index,
                        // ★ 必须传 username（wxid），不能传 title()（显示名）。
                        target: session.username.clone(),
                    });
                }
                // 右键菜单未弹出时闭包体不会执行；取值放进闭包里，点击动作载荷时才深拷贝。
                response.context_menu(|ui| {
                    if ui.button("打开并重读消息").clicked() {
                        action = Some(SessionAction::Select {
                            index,
                            target: session.username.clone(),
                        });
                        ui.close();
                    }
                    if ui.button(copy_wxid_label(session)).clicked() {
                        crate::copy::copy(ui.ctx(), session.username.as_str());
                        ui.close();
                    }
                    let add_label = if watched {
                        "在配置中管理监控 / 白名单"
                    } else {
                        "加入配置（监控 + 白名单）"
                    };
                    if ui.button(add_label).clicked() {
                        action = Some(add_to_config_action(session));
                        ui.close();
                    }
                });
            }
        });

    action
}

/// 右键菜单「复制 wxid」按钮文案（仅菜单弹出时构造）。
fn copy_wxid_label(session: &crate::dto::SessionItem) -> String {
    let username = session.username.as_str();
    format!("复制 wxid（{username}）")
}

/// 右键菜单「加入配置」动作载荷（仅点击时深拷贝字符串）。
fn add_to_config_action(session: &crate::dto::SessionItem) -> SessionAction {
    SessionAction::AddToConfig {
        wxid: session.username.clone(),
        display: session.title().to_string(),
    }
}

/// 悬停提示正文（仅真正显示悬停提示时才拼表名和库列表）。
fn hover_body_text(session: &crate::dto::SessionItem) -> String {
    let username = session.username.as_str();
    let table = session.table.as_str();
    let dbs = session.dbs.join(", ");
    format!("{username}\n表：{table}\n库：{dbs}")
}

/// 一行会话：左侧色块首字头像，右上名字 + 右对齐相对时间，右下监控/消息数。
///
/// 全部用 painter 直接画，不往行里塞子 `Label`：子控件会参与同一层的鼠标命中测试，
/// 把行本身的 `clicked()` 吃掉或造成热区只落在文字上的割裂手感。
fn draw_row(
    ui: &mut egui::Ui,
    index: usize,
    session: &crate::dto::SessionItem,
    selected: bool,
    watched: bool,
    now: i64,
) -> egui::Response {
    let full_width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(full_width, ROW_STEP), egui::Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let card = rect.shrink2(egui::vec2(2.0, 2.0));
    let row_id = ui
        .scope_id()
        .with(("session-row", index, &session.username));
    let sel_t = ui
        .ctx()
        .animate_bool_with_time(row_id.with("s"), selected, theme::ANIM_FAST);

    // 悬停背景即时切换（避免快速划过时上一行还在淡出导致两行同时变暗）；
    // 选中态仅在点击时变化，保留平滑过渡与左侧竖条展开动画。
    if sel_t > 0.01 || hovered {
        let base_bg = if hovered {
            theme::BG_HOVER
        } else {
            egui::Color32::TRANSPARENT
        };
        let fill = theme::lerp_color(base_bg, theme::ACCENT_SOFT, sel_t);
        ui.painter().rect_filled(card, 8.0, fill);
    }
    if sel_t > 0.01 {
        // 选中态左侧品牌绿竖条：从中心上下柔和展开
        let max_h = (card.height() - 24.0).max(4.0);
        let bar_h = max_h * sel_t;
        let bar = egui::Rect::from_center_size(
            egui::pos2(card.left() + 3.25, card.center().y),
            egui::vec2(3.5, bar_h),
        );
        ui.painter()
            .rect_filled(bar, 2.0, theme::ACCENT_SOLID.gamma_multiply(sel_t));
    }

    // 头像 38×38
    let avatar_size = 38.0;
    let avatar_rect = egui::Rect::from_min_size(
        egui::pos2(card.left() + 10.0, card.center().y - avatar_size * 0.5),
        egui::vec2(avatar_size, avatar_size),
    );
    theme::draw_avatar(
        ui,
        avatar_rect,
        session.title(),
        &session.username,
        session.is_group,
    );

    let tx = avatar_rect.right() + 10.0;
    let tr = card.right() - 10.0;
    let top = card.top() + 9.0;

    let name_color = if selected {
        theme::ACCENT_TEXT
    } else {
        theme::TEXT
    };
    let name_font = if selected {
        theme::bold_font(13.5)
    } else {
        egui::FontId::proportional(13.5)
    };

    let time_str = if session.last_time > 0 {
        fmt::format_relative(session.last_time, now)
    } else {
        "无消息".to_string()
    };
    let time_font = egui::FontId::proportional(11.0);
    // 复用同一份 Galley 测量宽度并绘制，避免每行把时间文字排版两次。
    let time_galley = ui
        .painter()
        .layout_no_wrap(time_str, time_font, theme::TEXT_MUTED);
    let time_w = time_galley.size().x;
    let name_max_w = (tr - time_w - 10.0 - tx).max(30.0);
    let shown_name =
        theme::truncate_text(ui.painter(), session.title(), name_font.clone(), name_max_w);
    ui.painter().text(
        egui::pos2(tx, top),
        egui::Align2::LEFT_TOP,
        shown_name,
        name_font,
        name_color,
    );
    ui.painter().galley(
        egui::pos2(tr - time_w, top + 1.5),
        time_galley,
        theme::TEXT_MUTED,
    );

    // 第二行：监控状态 + 消息规模
    let stats_str = if session.idle_seconds < 0 {
        "从未发言".to_string()
    } else if session.total > 0 {
        format!("共 {} 条", theme::format_count(session.total))
    } else {
        "暂无消息".to_string()
    };
    let sub_font = egui::FontId::proportional(11.0);
    let sub_top = top + 23.5;
    if watched {
        let dot_y = sub_top + 6.5;
        ui.painter()
            .circle_filled(egui::pos2(tx + 3.0, dot_y), 3.0, theme::OK);
        let sub_text = format!("监控中 · {stats_str}");
        let sub = theme::truncate_text(
            ui.painter(),
            &sub_text,
            sub_font.clone(),
            (tr - (tx + 12.0)).max(20.0),
        );
        ui.painter().text(
            egui::pos2(tx + 12.0, sub_top),
            egui::Align2::LEFT_TOP,
            sub,
            sub_font,
            theme::OK_TEXT,
        );
    } else {
        let sub = theme::truncate_text(
            ui.painter(),
            &stats_str,
            sub_font.clone(),
            (tr - tx).max(20.0),
        );
        ui.painter().text(
            egui::pos2(tx, sub_top),
            egui::Align2::LEFT_TOP,
            sub,
            sub_font,
            theme::TEXT_MUTED,
        );
    }

    // 不悬停就不执行闭包体，避免每帧每个可见行白克隆字符串和深拷贝 dbs。
    response.on_hover_ui(|ui| {
        ui.label(egui::RichText::new(session.title()).strong());
        ui.label(hover_body_text(session));
    })
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use crate::dto::SessionItem;
    use std::hint::black_box;
    use std::time::{Duration, Instant};

    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn gen_index(&mut self, n: usize) -> usize {
            (self.next_u64() % (n as u64)) as usize
        }
    }

    fn synth_session(rng: &mut XorShift64, i: usize) -> SessionItem {
        let username = match rng.gen_index(5) {
            0 => format!("wxid_{i}_测试\"'\\n\\\\（）"),
            1 => String::new(),
            2 => format!("gh_{i}🙂@chatroom"),
            _ => format!("user_{i}_{}", rng.next_u64() % 97),
        };
        let display = match rng.gen_index(4) {
            0 => String::new(),
            1 => format!("好友 {i} 「特殊」\"\\ {{}}"),
            2 => format!("群🙂{}\n第二行", rng.gen_index(50)),
            _ => format!("Display {i}"),
        };
        let db_count = match rng.gen_index(4) {
            0 => 0,
            1 => 1,
            _ => 2 + rng.gen_index(6),
        };
        let dbs = (0..db_count)
            .map(|d| format!("message_{d}_分片{i}.db"))
            .collect();
        SessionItem {
            username,
            display,
            is_group: rng.gen_index(3) == 0,
            table: format!("Msg_{i}_表'{}", rng.gen_index(10)),
            last_time: 1_731_200_000 + i as i64,
            idle_seconds: -1,
            total: rng.next_u64() % 50_000,
            dbs,
        }
    }

    #[test]
    fn session_lazy_closure_values_match_eager_reference() {
        let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
        for i in 0..2_000usize {
            let s = synth_session(&mut rng, i);
            // 旧路径在闭包外提前克隆的参考值。
            let old_wxid = s.username.clone();
            let old_display = s.title().to_string();
            let old_title = s.title().to_string();
            let old_username = s.username.clone();
            let old_table = s.table.clone();
            let old_dbs = s.dbs.clone();

            assert_eq!(copy_wxid_label(&s), format!("复制 wxid（{old_wxid}）"));
            let new_add = add_to_config_action(&s);
            let old_add = SessionAction::AddToConfig {
                wxid: old_wxid.clone(),
                display: old_display.clone(),
            };
            assert_eq!(new_add, old_add);

            let new_select = SessionAction::Select {
                index: i,
                target: s.username.clone(),
            };
            let old_select = SessionAction::Select {
                index: i,
                target: old_wxid.clone(),
            };
            assert_eq!(new_select, old_select);

            let dbs_joined = old_dbs.join(", ");
            let expected_body = format!("{old_username}\n表：{old_table}\n库：{dbs_joined}");
            assert_eq!(hover_body_text(&s), expected_body);
            assert_eq!(s.title(), old_title.as_str());
            assert_eq!(s.username.as_str(), old_username.as_str());
        }
    }

    #[test]
    fn session_list_headless_30_frames_no_interaction() {
        let ctx = egui::Context::default();
        let mut rng = XorShift64(0x1234_5678_9ABC_DEF0);
        let mut state = AppState::default();
        state
            .sessions
            .extend((0..2_000).map(|i| synth_session(&mut rng, i)));

        let fixed = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 760.0));
        let raw = egui::RawInput {
            screen_rect: Some(fixed),
            ..Default::default()
        };
        for frame in 0..30 {
            let mut action = None;
            let full = ctx.run_ui(raw.clone(), |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(fixed), |ui| {
                    action = show(ui, &mut state);
                });
            });
            assert_eq!(action, None, "无交互第 {frame} 帧不应产生动作");
            full.drop_without_applying_deltas();
        }
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_session_lazy_closures_unhovered_16_rows_5000_frames() {
        let mut rng = XorShift64(0xCAFE_BABE_2024_0001);
        let sessions: Vec<SessionItem> = (0..16)
            .map(|i| {
                let mut s = synth_session(&mut rng, i);
                s.username = format!("wxid_bench_{i}_abcdef");
                s.display = format!("基准测试会话显示名 {i} 号");
                s.table = format!("Msg_{i}");
                s.dbs = vec![
                    "message_0.db".to_owned(),
                    "message_1.db".to_owned(),
                    "message_2.db".to_owned(),
                ];
                s
            })
            .collect();
        let flags = [
            true, false, false, true, false, false, false, true, false, true, false, false, true,
            false, false, true,
        ];

        // 预热让分配器与分支预测进入稳态。
        for _ in 0..500 {
            for (k, s) in sessions.iter().enumerate() {
                black_box((s, flags[k], k));
            }
        }

        let mut old_total = Duration::ZERO;
        let mut new_total = Duration::ZERO;
        for round in 0..3 {
            let t_old = Instant::now();
            for _frame in 0..5_000 {
                for (k, s) in sessions.iter().enumerate() {
                    // 旧代码在闭包外无条件执行的全部深拷贝（菜单 + 悬停）。
                    let _ = flags[k];
                    let wxid = black_box(s.username.clone());
                    let display = black_box(s.title().to_string());
                    let title = black_box(s.title().to_string());
                    let username = black_box(s.username.clone());
                    let table = black_box(s.table.clone());
                    let dbs = black_box(s.dbs.clone());
                    black_box((wxid, display, title, username, table, dbs));
                }
            }
            let old_dt = t_old.elapsed();

            let t_new = Instant::now();
            for _frame in 0..5_000 {
                for (k, s) in sessions.iter().enumerate() {
                    // 新代码未悬停、未右键时闭包体不执行、零深拷贝；这里测借用字段的读取成本。
                    black_box((flags[k], k, s.username.as_str(), s.title(), s.dbs.len()));
                }
            }
            let new_dt = t_new.elapsed();

            eprintln!(
                "会话行闭包延迟取值 round {round} (16 行×5,000 帧): 旧预克隆 {} ms, 新闭包未执行 {} ms",
                old_dt.as_secs_f64() * 1e3,
                new_dt.as_secs_f64() * 1e3
            );
            old_total += old_dt;
            new_total += new_dt;
        }
        eprintln!(
            "会话行闭包延迟取值 3 轮合计 (80,000 行次/轮×3): 旧 {} ms, 新 {} ms",
            old_total.as_secs_f64() * 1e3,
            new_total.as_secs_f64() * 1e3
        );
    }
}
