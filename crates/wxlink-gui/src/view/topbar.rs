//! 合并后的窗口顶栏：自定义标题栏 + 主导航页签 + 汇总状态胶囊 + 自动回复菜单 + 窗口控制键。
//!
//! # 为什么把系统标题栏、状态行和页签行合成一行
//!
//! 旧布局从上到下叠了四层：系统标题栏（约 32px，几乎全空）、三颗基础状态灯行、
//! 四颗自动化状态灯行、下划线页签行（还挂一句说明文字），合计约 160px 高。
//! 其中「engine 已连接 / 微信运行中 / 注入就绪 / 读取：解密读取」四颗胶囊点开的都是同一个面板，
//! 「限流关闭」「LLM 0/200」这类 0 状态信息平时也没有行动价值。
//!
//! 现在合并成一条 44px 高的窗口顶栏（窗口本身 `with_decorations(false)`）：
//! - 左侧：Logo 与 `WxLink`（可拖动 / 双击最大化）+ 主导航页签 + 空白拖拽区；
//! - 右侧：一颗汇总状态胶囊（点击展开「引擎与读取控制」面板，悬停看进程/内存/护栏明细）、
//!   一颗自动回复/监控胶囊（点击弹出启停与配额详情菜单）、「日志」胶囊（打开日志浮层，显示未读告警数）、
//!   「配置」按钮、最小化/最大化/关闭三键。
//! - 平时不占一行、只在真正异常时才出现的告警横幅照旧保留在主行下方。

use eframe::egui;

use crate::dto::{BotStatusExt, ContextUsageExt, LlmMetricsExt, StatusData};
use crate::fmt;
use crate::state::{AppPage, AppState, ConnState};
use crate::theme;

const BAR_ROW_H: f32 = 32.0;

/// 顶栏要触发的动作。视图不直接改业务状态、也不直接发窗口命令，只报告「用户点了什么」，
/// 由调用方决定怎么发请求或执行窗口操作 —— 这样视图能被单独测试。
#[derive(Debug, Clone, PartialEq)]
pub enum TopAction {
    Reconnect,
    /// 打开配置编辑窗口。
    OpenConfig,
    /// 打开配置并切到「基础与白名单」分区（草稿模式开关所在处）。
    OpenConfigBasic,
    /// 打开配置窗口的「微信本体增强」分类并定位到防撤回通道子页（含本体增强绘制与防撤回设置）。
    OpenRecallSettings,
    /// 打开配置窗口的「访问控制」分类（独立于 bot-config，纯离线模式也可用本地读写）。
    OpenAccessControl,
    ToggleBot(bool),
    ToggleLive(bool),
    /// 打开待审批草稿审批窗口（并触发一次 `bot_drafts` 拉取）。
    OpenDrafts,
    /// 启停或重启消息监视线程。
    ToggleWatch(bool),
    RestartWatch,
    /// 展开或收起「引擎与读取控制」面板。
    ToggleEnginePanel,
    /// 展开或收起「日志」浮层窗口（纯本地状态，离线模式同样可用）。
    ToggleLogPanel,
    /// 关闭「日志」浮层窗口并清零未读计数。
    CloseLogPanel,
    /// 重新探测微信进程与版本护栏并清理读取缓存（零注入）。
    EngineRefresh,
    /// 立即强制刷新会话列表（`refresh=true`）。
    RefreshSessionsNow,
    /// 在当前读取模式下立即执行一次会话/当前聊天读取（注入模式下会触发按需注入，需用户显式点按）。
    ReadOnceNow,
    /// 切换实时读取方式：`readonly_snapshot`（解密读取）/ `resident_payload`（注入读取实验）。
    ReadModeSet {
        mode: String,
        resident: Option<bool>,
    },
    /// 展开注入读取的内嵌二次确认区（不发送网络请求）。
    AskInjectMode,
    /// 收起注入读取确认区。
    CancelInjectMode,
    /// 切换注入确认区里「同时开启常驻开关」勾选。
    ToggleInjectResidentFlag,
    /// 在「引擎与读取控制」面板内直接修改并持久化 `resident` / `inject_mode`。
    SetInjectConfig {
        resident: bool,
        inject_mode: String,
    },
    /// 在「引擎与读取控制」面板内拉取最新配置文件（用于展示/修改注入设置）。
    ReloadEngineConfig,
    /// 展开「停止后台 engine」二次确认区（不发网络请求）。
    AskStopEngine,
    /// 收起「停止后台 engine」确认区。
    CancelStopEngine,
    /// 用户确认后发出 `shutdown` 停止后台 engine 进程。
    ConfirmStopEngine,
    /// 无边框窗口：开始系统级拖拽移动（对应 `ViewportCommand::StartDrag`）。
    WindowDragStart,
    /// 无边框窗口：最小化到任务栏（`ViewportCommand::Minimized(true)`）。
    WindowMinimize,
    /// 无边框窗口：最大化 / 还原切换（`ViewportCommand::Maximized(!maximized)`）。
    WindowToggleMaximize,
    /// 无边框窗口：点右上角关闭（`ViewportCommand::Close`，与系统关闭键一样由 app 决定是否收托盘）。
    WindowClose,
}

/// 顶栏一帧的输出：可能同时只发生一个动作或一次页签切换。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TopBarOutput {
    pub action: Option<TopAction>,
    pub page: Option<AppPage>,
}

/// 画顶栏主行与常驻告警横幅。
pub fn show(ui: &mut egui::Ui, state: &AppState) -> TopBarOutput {
    let mut out = TopBarOutput::default();
    let connected = state.conn.is_connected();
    let status = state.status_or_default();
    let panel_open = state.engine_panel.open;

    ui.horizontal(|ui| {
        ui.set_min_height(BAR_ROW_H);
        ui.spacing_mut().interact_size.y = 30.0;
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);

        // 先按实际文字宽度估算右侧组件宽度，再把左侧限制在剩下的空间里 ——
        // 窄窗口下左侧收起「WxLink」文字或截断拖拽区，绝不会滑到右侧按钮底下重叠。
        let right_w = estimate_right_width(ui, state, status, connected);
        let avail = ui.available_width();
        let left_w = (avail - right_w - 6.0).clamp(120.0_f32.min(avail), avail);

        ui.allocate_ui_with_layout(
            egui::vec2(left_w, BAR_ROW_H),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                draw_left(ui, state, left_w, &mut out);
            },
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
            draw_right(ui, state, status, connected, panel_open, &mut out);
        });
    });

    // ── 常驻语义横幅：只在异常出现时画，平时零高度 ──
    // dry-run 拦下回复、LLM 静默失效、bot 运行但监视停止、限流加载失败，
    // 都是「不看日志就根本发现不了」的状态，必须保留直接可见的提示与操作按钮。
    let mut banners = 0usize;
    let mut before_banner = |ui: &mut egui::Ui| {
        ui.add_space(if banners > 0 { 4.0 } else { 6.0 });
        banners += 1;
    };

    if status.bot.has_suppressed_replies() {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Warn, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "当前是 dry-run：{} 条回复没有真发出去",
                    status.bot.dry_runs
                ))
                .size(12.5)
                .color(theme::WARN_TEXT)
                .strong(),
            );
            if theme::small_btn(ui, "切换到 live", true).clicked() {
                out.action = Some(TopAction::ToggleLive(true));
            }
            ui.label(theme::caption("dry-run 只走流程不发送，用来试规则"));
        });
    }

    if connected && status.bot.running && !status.watch.running {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            ui.label(
                egui::RichText::new("警告：消息监视未运行，bot 无法收到新消息")
                    .size(12.5)
                    .color(theme::BAD_TEXT)
                    .strong(),
            );
            if theme::danger_button(ui, "立即重启监控", true).clicked() {
                out.action = Some(TopAction::RestartWatch);
            }
        });
    }

    if status.bot.running && status.bot.llm_broken() {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            ui.label(
                egui::RichText::new("警告：LLM 配置说已启用，但实际没在工作")
                    .size(12.5)
                    .color(theme::BAD_TEXT)
                    .strong(),
            );
            if let Some(reason) = status.bot.llm_disabled_reason.as_deref() {
                ui.label(
                    egui::RichText::new(reason)
                        .size(12.0)
                        .color(theme::BAD_TEXT),
                );
            }
            ui.label(
                egui::RichText::new("所有消息都会走兜底回复")
                    .size(12.0)
                    .color(theme::BAD_TEXT),
            );
        });
    }

    if let Some(err) = status.rate_limit.load_error.as_deref() {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            ui.label(
                egui::RichText::new(format!("警告：限流配置加载失败，当前完全不限流（{err}）"))
                    .size(12.5)
                    .color(theme::BAD_TEXT),
            );
        });
    }

    if !status.wechat.running && connected {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Warn, |ui| {
            ui.label(
                egui::RichText::new("微信未运行或未响应")
                    .size(12.5)
                    .color(theme::WARN_TEXT)
                    .strong(),
            );
            ui.label(theme::caption("启动微信后会自动恢复"));
        });
    } else if !status.wechat.responding && status.wechat.running {
        before_banner(ui);
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            ui.label(
                egui::RichText::new("微信进程卡住了，建议重启微信")
                    .size(12.5)
                    .color(theme::BAD_TEXT)
                    .strong(),
            );
        });
    }

    out
}

fn draw_left(ui: &mut egui::Ui, state: &AppState, left_w: f32, out: &mut TopBarOutput) {
    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
    let show_brand_text = left_w >= 430.0;
    let logo_sz = 22.0;
    let brand_text_w = if show_brand_text {
        text_w(ui, "WxLink", theme::bold_font(15.5)) + 7.0
    } else {
        0.0
    };
    let brand_w = logo_sz + brand_text_w;
    let (brand_rect, _) =
        ui.allocate_exact_size(egui::vec2(brand_w, BAR_ROW_H), egui::Sense::hover());
    draw_brand_in(ui, brand_rect, show_brand_text);
    let brand_drag = ui.interact(
        brand_rect,
        egui::Id::unique("topbar-brand-drag"),
        egui::Sense::click_and_drag(),
    );
    handle_drag_zone(brand_drag, out);

    if ui.available_width() > 60.0 {
        ui.add_space(6.0);
        if state.offline_mode {
            let pill_w = text_w(ui, "纯离线档案模式", egui::FontId::proportional(12.0)) + 34.0;
            if ui.available_width() > pill_w + 40.0 {
                theme::pill(
                    ui,
                    "纯离线档案模式",
                    theme::OK_TEXT,
                    theme::OK_BG,
                    theme::OK_BORDER,
                )
                .on_hover_text("已锁定：不启动或连接 engine（后台服务），不读取微信进程或内存");
            }
            ui.add_space(4.0);
        }
        if let Some(page) = crate::view::catalog::nav_tabs(ui, &state.catalog, state.offline_mode) {
            out.page = Some(page);
        }
    }

    // 页签右侧直到状态胶囊之间的整块空白都是标题栏拖拽区
    let rest = ui.available_width();
    if rest > 2.0 {
        let (r, _) = ui.allocate_exact_size(egui::vec2(rest, BAR_ROW_H), egui::Sense::hover());
        let spacer_drag = ui.interact(
            r,
            egui::Id::unique("topbar-spacer-drag"),
            egui::Sense::click_and_drag(),
        );
        handle_drag_zone(spacer_drag, out);
    }
}

fn handle_drag_zone(resp: egui::Response, out: &mut TopBarOutput) {
    let drag_started = resp.drag_started();
    let double_clicked = resp.double_clicked();
    resp.on_hover_text("按住拖动移动窗口 · 双击最大化 / 还原");
    if drag_started {
        out.action = Some(TopAction::WindowDragStart);
    } else if double_clicked {
        out.action = Some(TopAction::WindowToggleMaximize);
    }
}

/// 在固定矩形内画品牌 Logo + 文字（几何常量与托盘/任务栏图标共用 `brand_icon` 设计源）。
fn draw_brand_in(ui: &egui::Ui, rect: egui::Rect, show_text: bool) {
    use crate::brand_icon as bi;
    let logo = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - 11.0),
        egui::vec2(bi::BASE_SIZE, bi::BASE_SIZE),
    );
    let k = logo.width() / bi::BASE_SIZE;
    ui.painter()
        .rect_filled(logo, bi::CORNER_R * k, theme::ACCENT_SOLID);
    let bubble = egui::Rect::from_min_max(
        egui::pos2(
            logo.left() + bi::BUBBLE_X0 * k,
            logo.top() + bi::BUBBLE_Y0 * k,
        ),
        egui::pos2(
            logo.left() + bi::BUBBLE_X1 * k,
            logo.top() + bi::BUBBLE_Y1 * k,
        ),
    );
    ui.painter()
        .rect_filled(bubble, bi::BUBBLE_R * k, egui::Color32::WHITE);
    ui.painter().line_segment(
        [
            egui::pos2(
                bubble.left() + (bi::LINE1_X1 - bi::BUBBLE_X0) * k,
                logo.top() + bi::LINE1_Y * k,
            ),
            egui::pos2(logo.left() + bi::LINE1_X2 * k, logo.top() + bi::LINE1_Y * k),
        ],
        egui::Stroke::new(bi::LINE_STROKE * k, theme::ACCENT_SOLID),
    );
    ui.painter().line_segment(
        [
            egui::pos2(
                bubble.left() + (bi::LINE2_X1 - bi::BUBBLE_X0) * k,
                logo.top() + bi::LINE2_Y * k,
            ),
            egui::pos2(logo.left() + bi::LINE2_X2 * k, logo.top() + bi::LINE2_Y * k),
        ],
        egui::Stroke::new(bi::LINE_STROKE * k, theme::ACCENT_SOLID),
    );

    if show_text {
        ui.painter().text(
            egui::pos2(logo.right() + 7.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            "WxLink",
            theme::bold_font(15.5),
            theme::TEXT,
        );
    }
}

fn draw_right(
    ui: &mut egui::Ui,
    state: &AppState,
    status: &StatusData,
    connected: bool,
    panel_open: bool,
    out: &mut TopBarOutput,
) {
    if let Some(a) = window_controls(ui, state.offline_mode) {
        out.action = Some(a);
    }

    if state.offline_mode {
        // 离线模式不显示 engine/自动回复/bot-config 配置按钮；保留本地「访问控制」与日志入口。
        let font = egui::FontId::monospace(11.5);
        let full_w = text_w(ui, &state.runtime_data_root, font.clone());
        let w = (full_w + 12.0)
            .clamp(80.0, 280.0)
            .min(ui.available_width().max(80.0));
        ui.allocate_ui_with_layout(
            egui::vec2(w, 28.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&state.runtime_data_root)
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate(),
                )
                .on_hover_text(format!(
                    "纯离线档案模式：已锁定，不启动或连接 engine（后台服务），不读取微信进程或内存。\n数据目录：{}",
                    state.runtime_data_root
                ));
            },
        );
        // 离线模式也保留日志入口（本地日志与离线排错同样有价值）；放在数据目录左边。
        log_pill_block(ui, state, out);
        let access_w = offline_access_btn_width(ui);
        ui.allocate_ui_with_layout(
            egui::vec2(access_w, BAR_ROW_H),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("访问控制").size(12.5))
                            .min_size(egui::vec2(access_w, 28.0))
                            .corner_radius(7.0),
                    )
                    .on_hover_text(
                        "本机直接读写 access-policy.toml（不连接 engine）：按 CLI / AI·MCP / GUI 分别设置权限",
                    )
                    .clicked()
                {
                    out.action = Some(TopAction::OpenAccessControl);
                }
            },
        );
        return;
    }

    // 注意：外层 ui 是 right_to_left，若直接把胶囊组件丢进去，Frame 子 ui 会继承
    // right_to_left 偏好，导致 ui.horizontal 内部变成「▾ 文字 ●」左右颠倒。
    // 因此每个右侧组件都用固定宽度 + 显式 left_to_right 的子 ui 绘制，内外方向彻底解耦。
    let cfg_w = config_btn_width(ui, state.config.dirty);
    ui.allocate_ui_with_layout(
        egui::vec2(cfg_w, BAR_ROW_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let cfg_label = if state.config.dirty {
                theme::bold("配置 *", 13.0).color(theme::WARN_TEXT)
            } else {
                egui::RichText::new("配置").size(13.0)
            };
            if ui
                .add(
                    egui::Button::new(cfg_label)
                        .min_size(egui::vec2(cfg_w - 2.0, 28.0))
                        .corner_radius(7.0),
                )
                .on_hover_text(if state.config.dirty {
                    "配置有未保存的改动（点击继续编辑并保存）"
                } else {
                    "图形化编辑 bot-config.toml（表单 / 原文双视图）"
                })
                .clicked()
            {
                out.action = Some(TopAction::OpenConfig);
            }
        },
    );

    // 有积压草稿时单独画一颗可点的琥珀胶囊，一键直达审批窗口（不藏在菜单里多点一次）。
    // 放在自动回复锚点胶囊之外，避免与 Popup::menu 的整胶囊点击区域争抢命中。
    if status.bot.drafts_pending > 0 {
        let dw = drafts_badge_width(ui, status.bot.drafts_pending);
        ui.allocate_ui_with_layout(
            egui::vec2(dw, BAR_ROW_H),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let btn = egui::Button::new(
                    egui::RichText::new(format!("待批 {}", status.bot.drafts_pending))
                        .size(12.0)
                        .color(theme::WARN_TEXT),
                )
                .fill(theme::WARN_BG)
                .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                .corner_radius(8.0)
                .min_size(egui::vec2(dw - 2.0, 26.0));
                if ui
                    .add(btn)
                    .on_hover_text("查看并审批待发送草稿（改字后批准或拒绝）")
                    .clicked()
                {
                    out.action = Some(TopAction::OpenDrafts);
                }
            },
        );
    }

    log_pill_block(ui, state, out);

    let auto_w = automation_pill_width(ui, status);
    ui.allocate_ui_with_layout(
        egui::vec2(auto_w, BAR_ROW_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| automation_menu(ui, status, connected, out),
    );

    let st_w = status_pill_width(ui, state, status, connected);
    ui.allocate_ui_with_layout(
        egui::vec2(st_w, BAR_ROW_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| engine_status_pill(ui, state, status, connected, panel_open, out),
    );
}

/// 自绘最小化 / 最大化 / 关闭三键：扁平无边框按钮，关闭键悬停红底白叉（对齐 Windows 习惯）。
fn window_controls(ui: &mut egui::Ui, offline: bool) -> Option<TopAction> {
    let mut clicked = None;
    ui.allocate_ui_with_layout(
        egui::vec2(106.0, BAR_ROW_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
            ui.spacing_mut().interact_size.y = 30.0;
            let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));

            let min_resp = window_icon_btn(ui, "win-min");
            if min_resp.clicked() {
                clicked = Some(TopAction::WindowMinimize);
            }
            if min_resp.hovered() {
                ui.painter()
                    .rect_filled(min_resp.rect, 5.0, theme::BG_SUBTLE);
            }
            let mc = min_resp.rect.center();
            ui.painter().line_segment(
                [egui::pos2(mc.x - 5.0, mc.y), egui::pos2(mc.x + 5.0, mc.y)],
                egui::Stroke::new(1.3, theme::TEXT_SECONDARY),
            );
            min_resp.on_hover_text("最小化");

            let max_resp = window_icon_btn(ui, "win-max");
            if max_resp.clicked() {
                clicked = Some(TopAction::WindowToggleMaximize);
            }
            if max_resp.hovered() {
                ui.painter()
                    .rect_filled(max_resp.rect, 5.0, theme::BG_SUBTLE);
            }
            let xc = max_resp.rect.center();
            let stroke = egui::Stroke::new(1.2, theme::TEXT_SECONDARY);
            if maximized {
                // 后面的框（右上）：画顶边和右边两条线
                ui.painter().line_segment(
                    [
                        egui::pos2(xc.x - 2.0, xc.y - 6.0),
                        egui::pos2(xc.x + 6.0, xc.y - 6.0),
                    ],
                    stroke,
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(xc.x + 6.0, xc.y - 6.0),
                        egui::pos2(xc.x + 6.0, xc.y + 2.0),
                    ],
                    stroke,
                );
                // 前面的框（左下）：先填白遮住后框交叠部分，再描四边
                let front = egui::Rect::from_min_max(
                    egui::pos2(xc.x - 6.0, xc.y - 2.0),
                    egui::pos2(xc.x + 2.0, xc.y + 6.0),
                );
                ui.painter().rect_filled(front, 0.0, theme::BG_SURFACE);
                ui.painter()
                    .rect_stroke(front, 1.0, stroke, egui::StrokeKind::Inside);
            } else {
                let mrect = egui::Rect::from_center_size(xc, egui::vec2(10.0, 10.0));
                ui.painter()
                    .rect_stroke(mrect, 1.0, stroke, egui::StrokeKind::Inside);
            }
            max_resp.on_hover_text(if maximized {
                "还原窗口"
            } else {
                "最大化窗口"
            });

            let close_resp = window_icon_btn(ui, "win-close");
            if close_resp.clicked() {
                clicked = Some(TopAction::WindowClose);
            }
            let close_fg = if close_resp.hovered() {
                ui.painter().rect_filled(
                    close_resp.rect,
                    5.0,
                    egui::Color32::from_rgb(232, 17, 35),
                );
                egui::Color32::WHITE
            } else {
                theme::TEXT_SECONDARY
            };
            let cc = close_resp.rect.center();
            let close_stroke = egui::Stroke::new(1.3, close_fg);
            ui.painter().line_segment(
                [
                    egui::pos2(cc.x - 4.5, cc.y - 4.5),
                    egui::pos2(cc.x + 4.5, cc.y + 4.5),
                ],
                close_stroke,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(cc.x - 4.5, cc.y + 4.5),
                    egui::pos2(cc.x + 4.5, cc.y - 4.5),
                ],
                close_stroke,
            );
            close_resp.on_hover_text(if offline {
                "关闭窗口"
            } else {
                "关闭窗口（收进系统托盘，后台继续运行）"
            });
        },
    );
    clicked
}

fn window_icon_btn(ui: &mut egui::Ui, key: &str) -> egui::Response {
    ui.push_id(key, |ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(34.0, 30.0), egui::Sense::hover());
        ui.interact(rect, ui.scope_id(), egui::Sense::click())
    })
    .inner
}

/// 合并后的唯一引擎/读取状态胶囊：把原来 4 颗都打开同一个面板的胶囊合成一颗。
///
/// - 平时显示「● 已连接 · 解密读取」；注入实验激活时变琥珀色「读取：注入实验」；
///   engine 断连/连接中、微信未运行/无响应时直接显示对应异常。
/// - 点击展开「引擎与读取控制」面板（重读进程、清缓存、切换读取方式、重连 engine 都在面板里）。
/// - 悬停显示原来分散在 4 颗胶囊和 tooltip 里的完整进程 / 内存 / payload 文件信息，一条不丢。
fn engine_status_pill(
    ui: &mut egui::Ui,
    state: &AppState,
    status: &StatusData,
    connected: bool,
    panel_open: bool,
    out: &mut TopBarOutput,
) {
    let label = status_pill_label(state, status, connected);
    let (dot, warn_style, fg) = if !connected {
        match &state.conn {
            ConnState::Connecting => (theme::WARN, false, theme::TEXT),
            _ => (theme::BAD, false, theme::BAD_TEXT),
        }
    } else if status.read.is_inject_experimental() {
        (theme::WARN, true, theme::WARN_TEXT)
    } else if !status.wechat.running {
        (theme::WARN, false, theme::WARN_TEXT)
    } else if !status.wechat.responding {
        (theme::BAD, false, theme::BAD_TEXT)
    } else {
        (theme::OK, false, theme::TEXT)
    };

    let resp = clickable_lamp_pill(ui, dot, panel_open, warn_style, |ui| {
        ui.label(theme::bold(&label, 12.0).color(fg));
    });

    let w = &status.wechat;
    // 注入方式：engine 新版返回 mode/mode_source；老 engine 两个字段都是空串，不显示来源。
    let inject_mode_detail = if status.injector.mode.is_empty() {
        String::new()
    } else {
        let src = status.injector.source_label();
        if src.is_empty() {
            format!(" · 注入方式 {}", status.injector.mode_label())
        } else {
            format!(" · 注入方式 {}（{}）", status.injector.mode_label(), src)
        }
    };
    let payload_txt = format!(
        "payload {} · injector {}{}",
        if status.payload.ready {
            "文件就绪"
        } else {
            "文件缺失"
        },
        if status.injector.ready {
            "文件就绪"
        } else {
            "文件缺失"
        },
        inject_mode_detail
    );
    let conn_detail = match &state.conn {
        ConnState::Connected { version, .. } => format!("engine v{version} 已连接"),
        ConnState::Connecting => "engine 正在连接…".to_string(),
        ConnState::Failed { reason } => format!("engine 未连接：{reason}"),
    };
    let wechat_detail = if w.running {
        format!(
            "微信：运行中（PID {} · {} 个进程 · {}）",
            w.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "未知".into()),
            w.process_count,
            if w.responding {
                "正常响应"
            } else {
                "无响应"
            }
        )
    } else {
        "微信：未检测到运行进程".to_string()
    };
    let read_detail = if status.read.is_inject_experimental() {
        "读取方式：注入读取（实验，会按需注入 payload DLL）".to_string()
    } else {
        "读取方式：解密读取（本地数据库快照，零注入）".to_string()
    };

    let clicked = resp
        .on_hover_ui(|ui| {
            ui.label(theme::bold("引擎与读取状态", 13.0).color(theme::TEXT));
            ui.add_space(3.0);
            ui.label(
                egui::RichText::new(&conn_detail)
                    .size(12.0)
                    .color(theme::TEXT),
            );
            ui.label(
                egui::RichText::new(wechat_detail)
                    .size(12.0)
                    .color(theme::TEXT),
            );
            if w.running {
                ui.label(
                    egui::RichText::new(format!(
                        "内存 {} · {} 线程 · 版本目录 {}",
                        fmt::format_memory(w.memory_mb),
                        w.threads,
                        if w.version_dir.is_empty() {
                            "未知"
                        } else {
                            w.version_dir.as_str()
                        }
                    ))
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
                );
            }
            ui.label(
                egui::RichText::new(payload_txt)
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
            ui.label(egui::RichText::new(read_detail).size(12.0).color(
                if status.read.is_inject_experimental() {
                    theme::WARN_TEXT
                } else {
                    theme::ACCENT_TEXT
                },
            ));
            ui.add_space(4.0);
            ui.label(theme::caption("点击展开「引擎与读取控制」面板"));
        })
        .clicked();
    if clicked {
        out.action = Some(TopAction::ToggleEnginePanel);
    }
}

/// 自动回复 / 监控合并胶囊 + 弹出菜单。
///
/// 原先占一整行的「监控未开 / bot 已停止 / 限流关闭 / LLM 配额」四颗只读胶囊和
/// 「启动自动回复 / 开监控 / 切换 live」三颗按钮合并到这里：
/// - 全停时只占一颗约 110px 宽的「自动回复：关」胶囊；有运行中的监控或待批草稿会直接体现在胶囊上。
/// - bot 运行时胶囊直接显示 `bot 运行中`、`draft（待审批）` 等模式标签与 `待批 N` 计数（不点开也能看见）。
/// - 点击弹出菜单：启停自动回复、切换 live/dry-run、启停监控、查看限流/配额/统计详情、打开配置。
fn automation_menu(
    ui: &mut egui::Ui,
    status: &StatusData,
    connected: bool,
    out: &mut TopBarOutput,
) {
    let b = &status.bot;
    let w = &status.watch;
    let r = &status.rate_limit;

    let dot = if b.running {
        if b.draft_mode || !b.live {
            theme::WARN
        } else {
            theme::OK
        }
    } else if w.running {
        theme::OK
    } else {
        theme::IDLE
    };
    let warn_style = b.running && (b.draft_mode || !b.live);

    let resp = menu_anchor_pill(ui, dot, warn_style, |ui| {
        if b.running {
            ui.label(theme::bold("bot 运行中", 12.0).color(theme::TEXT));
            // mode_label 必须单独成一个 label：测试按精确字符串「draft（待审批）」断言
            let (label_color, hover) = if b.draft_mode {
                (
                    theme::WARN_TEXT,
                    "草稿模式：生成的回复进入待审批队列，批准后才发送",
                )
            } else if b.live {
                (theme::WARN_TEXT, "live：会自动发出真实消息")
            } else {
                (theme::TEXT_SECONDARY, "dry-run：只记录决策，不真的发出去")
            };
            ui.label(
                egui::RichText::new(b.mode_label())
                    .size(12.0)
                    .color(label_color),
            )
            .on_hover_text(hover);
        } else if w.running {
            ui.label(theme::bold(format!("监控 {}", w.targets.len()), 12.0).color(theme::TEXT));
        } else {
            ui.label(
                egui::RichText::new("自动回复：关")
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
        }
    });

    let resp = resp.on_hover_text("点击查看/控制自动回复、消息监控、限流与配额详情");
    let frame = egui::Frame::popup(ui.style())
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 8));
    egui::Popup::menu(&resp)
        .align(egui::RectAlign::BOTTOM_END)
        .gap(4.0)
        .width(276.0)
        .frame(frame)
        .show(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
            ui.label(theme::caption("自动回复与消息监控").color(theme::TEXT_MUTED));

            if ui
                .add_enabled(
                    connected,
                    egui::Button::new(if b.running {
                        "停止自动回复"
                    } else {
                        "启动自动回复"
                    }),
                )
                .on_hover_text(if b.running {
                    "停止后台自动回复（不影响读取聊天）"
                } else {
                    "按当前已保存配置启动自动回复"
                })
                .clicked()
            {
                out.action = Some(TopAction::ToggleBot(!b.running));
                ui.close();
            }

            if b.running {
                let (text, hint) = if b.live {
                    (
                        "切换为 dry-run（只记录不发）",
                        "当前真发消息，点一下改为只记录不发送",
                    )
                } else {
                    (
                        "切换为 live（真发消息）",
                        "当前只记录不发送，点一下改为真发消息",
                    )
                };
                if ui.button(text).on_hover_text(hint).clicked() {
                    out.action = Some(TopAction::ToggleLive(!b.live));
                    ui.close();
                }
            }

            if b.draft_mode {
                ui.label(
                    egui::RichText::new("草稿模式开着：上面切 live/dry-run 不会绕开待审批")
                        .size(11.0)
                        .color(theme::TEXT_MUTED),
                );
                if ui
                    .button("去关闭草稿模式（打开配置）")
                    .on_hover_text(
                        "打开配置的「基础与白名单」分区，取消勾选「草稿模式」并保存即热重载生效",
                    )
                    .clicked()
                {
                    out.action = Some(TopAction::OpenConfigBasic);
                    ui.close();
                }
            }

            if ui
                .add_enabled(
                    connected,
                    egui::Button::new(if w.running {
                        "停止后台消息监控"
                    } else {
                        "启动后台消息监控"
                    }),
                )
                .on_hover_text(
                    "启动监控只监听新消息供 bot/记录使用；targets 为空时会引导先去配置添加",
                )
                .clicked()
            {
                out.action = Some(TopAction::ToggleWatch(!w.running));
                ui.close();
            }

            ui.separator();
            ui.label(
                egui::RichText::new(if w.running {
                    format!(
                        "监控：运行中（{} 个目标，已捕获 {} 条）",
                        w.targets.len(),
                        w.seen
                    )
                } else {
                    "监控：未开启".to_string()
                })
                .size(11.5)
                .color(theme::TEXT_SECONDARY),
            );

            if b.running {
                let mut counts = format!("自动回复统计：发 {}", b.sent);
                if b.dry_runs > 0 {
                    counts.push_str(&format!(" / 拦 {}", b.dry_runs));
                }
                counts.push_str(&format!(" / 跳 {}", b.skipped));
                if b.drafts_pending > 0 {
                    counts.push_str(&format!(" / 待批 {}", b.drafts_pending));
                }
                ui.label(
                    egui::RichText::new(counts)
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                );
                if let Some(c) = b.context.as_ref().filter(|c| c.compressed) {
                    ui.label(
                        egui::RichText::new(format!("上下文占用 {}%", c.percent))
                            .size(11.5)
                            .color(if c.near_limit() {
                                theme::WARN_TEXT
                            } else {
                                theme::TEXT_MUTED
                            }),
                    )
                    .on_hover_text(c.summary());
                }
            }

            if let Some(err) = r.load_error.as_deref() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("限流配置加载失败：{err}"))
                            .size(11.5)
                            .color(theme::BAD_TEXT),
                    )
                    .wrap(),
                );
            } else if r.enabled {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("限流生效：\n{}", rate_limit_detail(r)))
                            .size(11.0)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .wrap(),
                );
            } else {
                ui.label(
                    egui::RichText::new("限流：未开启")
                        .size(11.5)
                        .color(theme::TEXT_MUTED),
                );
            }

            if let Some(q) = &status.llm_quota {
                if q.enabled {
                    let near = q.is_near_limit();
                    let title = if near {
                        format!("{}（快满）", q.summary())
                    } else {
                        q.summary()
                    };
                    ui.label(egui::RichText::new(title).size(11.5).color(if near {
                        theme::WARN_TEXT
                    } else {
                        theme::TEXT_SECONDARY
                    }));
                    ui.label(
                        egui::RichText::new(format!(
                            "本小时 {}/{} 次 · 今日花费 {:.4} 元",
                            q.calls_this_hour, q.hour_limit, q.cost_today
                        ))
                        .size(11.0)
                        .color(theme::TEXT_MUTED),
                    );
                }
            }

            // 模型 token 用量、缓存命中与主备切换指标（来自 `bot_status.llm_metrics`）。
            if let Some(m) = &b.llm_metrics {
                let mut line = format!(
                    "模型 tokens {} · 调用 {} 次",
                    m.total_tokens_short(),
                    m.chat_calls + m.judge_calls
                );
                if let Some(hit) = m.cache_hit_percent() {
                    line.push_str(&format!(" · 缓存命中 {hit}%"));
                }
                ui.label(
                    egui::RichText::new(line)
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
                let mut sub = format!("最近耗时 {} ms · 失败 {} 次", m.last_latency_ms, m.failures);
                if m.failover_count > 0 {
                    sub.push_str(&format!(" · 主备切换 {} 次", m.failover_count));
                }
                ui.label(egui::RichText::new(sub).size(10.5).color(theme::TEXT_MUTED));
                if let Some(note) = m.last_failover.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("上次切换：{note}"))
                                .size(10.5)
                                .color(theme::WARN_TEXT),
                        )
                        .wrap(),
                    );
                }
            }

            ui.separator();
            // 即使当前 drafts_pending == 0 也能从这里打开窗口确认空队列或查看草稿模式状态。
            if ui
                .add_enabled(
                    connected,
                    egui::Button::new(format!("待审批草稿（{}）…", b.drafts_pending)),
                )
                .on_hover_text("打开待审批草稿窗口：可改字后批准发送，或拒绝丢弃（不发微信）")
                .clicked()
            {
                out.action = Some(TopAction::OpenDrafts);
                ui.close();
            }

            ui.separator();
            if ui.button("打开配置编辑…").clicked() {
                out.action = Some(TopAction::OpenConfig);
                ui.close();
            }
            if ui
                .button("访问控制权限设置…")
                .on_hover_text("按 CLI / AI·MCP / GUI / 其它客户端设置读取、导出、发送与改策略权限")
                .clicked()
            {
                out.action = Some(TopAction::OpenAccessControl);
                ui.close();
            }
            if ui
                .button("本体增强与防撤回设置…")
                .on_hover_text("单独打开通道1 只读留档 / 通道2 主动拦截 / 留档记录设置窗口")
                .clicked()
            {
                out.action = Some(TopAction::OpenRecallSettings);
                ui.close();
            }
        });
}

fn offline_access_btn_width(ui: &egui::Ui) -> f32 {
    text_w(ui, "访问控制", egui::FontId::proportional(12.5)) + 22.0
}

/// 估算右侧组件总宽（与实际分配宽度逐项一致，保证窄窗左右两块不重叠）。
fn estimate_right_width(
    ui: &egui::Ui,
    state: &AppState,
    status: &StatusData,
    connected: bool,
) -> f32 {
    // 窗口三键容器 106 + 与相邻一项间距 6
    let mut total = 106.0 + 6.0;

    if state.offline_mode {
        let fw = text_w(ui, &state.runtime_data_root, egui::FontId::monospace(11.5));
        // 与 draw_right 离线分支逐项对齐：数据目录、日志胶囊、「访问控制」按钮及各自间距。
        let data_w = (fw + 12.0).clamp(80.0, 280.0);
        return total
            + data_w
            + 6.0
            + log_pill_width(ui, state)
            + offline_access_btn_width(ui)
            + 6.0;
    }

    total += config_btn_width(ui, state.config.dirty) + 6.0;
    if status.bot.drafts_pending > 0 {
        total += drafts_badge_width(ui, status.bot.drafts_pending) + 6.0;
    }
    total += log_pill_width(ui, state) + 6.0;
    total += automation_pill_width(ui, status) + 6.0;
    total += status_pill_width(ui, state, status, connected);

    total
}

/// 顶栏「日志」胶囊：显示未读 error/warn 合计角标，点击翻转日志浮层。
fn log_pill_block(ui: &mut egui::Ui, state: &AppState, out: &mut TopBarOutput) {
    let w = log_pill_width(ui, state);
    ui.allocate_ui_with_layout(
        egui::vec2(w, BAR_ROW_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| log_pill(ui, state, out),
    );
}

fn log_pill(ui: &mut egui::Ui, state: &AppState, out: &mut TopBarOutput) {
    let label = log_pill_label(state);
    let has_err = state.log_unread_errors > 0;
    let has_warn = state.log_unread_warns > 0;
    let dot = if has_err {
        theme::BAD
    } else if has_warn {
        theme::WARN
    } else if state.log_panel_open {
        theme::ACCENT
    } else {
        theme::IDLE
    };
    let fg = if has_err {
        theme::BAD_TEXT
    } else if has_warn {
        theme::WARN_TEXT
    } else {
        theme::TEXT
    };
    // 仅未读警告时用琥珀底色强调；有错误时保持浅底 + 红字红点，避免红黄叠在一起反而看不清。
    let warn_style = !has_err && has_warn;
    // 固定 Id：不用 ui.next_auto_id()，因为左侧「待批 N」胶囊按草稿数动态显隐会让后续 auto id 移位，
    // 导致跨帧点击/悬停状态错位闪烁。
    let resp = clickable_lamp_pill_with_id(
        ui,
        egui::Id::unique("topbar-log-pill"),
        dot,
        state.log_panel_open,
        warn_style,
        |ui| {
            ui.label(theme::bold(&label, 12.0).color(fg));
        },
    )
    .on_hover_text("打开/关闭日志面板（Ctrl+L）");
    if resp.clicked() {
        out.action = Some(TopAction::ToggleLogPanel);
    }
}

fn log_pill_label(state: &AppState) -> String {
    let unread = state
        .log_unread_errors
        .saturating_add(state.log_unread_warns);
    if unread == 0 {
        "日志".to_string()
    } else if unread > 99 {
        "日志 99+".to_string()
    } else {
        format!("日志 {unread}")
    }
}

fn log_pill_width(ui: &egui::Ui, state: &AppState) -> f32 {
    // clickable_lamp_pill 固定开销实测拆解：status_dot 外框 12.75 + 两段 5px 间距 10 + 三角 9
    // + 左右内边距 18 + 左右 1px 描边 2 = 51.75。这里给 52.0 留余量，保证分配槽位不小于胶囊外宽。
    text_w(ui, &log_pill_label(state), theme::bold_font(12.0)) + 52.0
}

fn config_btn_width(ui: &egui::Ui, dirty: bool) -> f32 {
    let text = if dirty { "配置 *" } else { "配置" };
    (text_w(ui, text, egui::FontId::proportional(13.0)) + 24.0).max(54.0)
}

fn drafts_badge_width(ui: &egui::Ui, pending: usize) -> f32 {
    text_w(
        ui,
        &format!("待批 {pending}"),
        egui::FontId::proportional(12.0),
    ) + 30.0
}

fn automation_pill_width(ui: &egui::Ui, status: &StatusData) -> f32 {
    let b = &status.bot;
    let w = &status.watch;
    let mut label_ws: Vec<f32> = Vec::with_capacity(3);
    if b.running {
        label_ws.push(text_w(ui, "bot 运行中", theme::bold_font(12.0)));
        label_ws.push(text_w(ui, b.mode_label(), egui::FontId::proportional(12.0)));
    } else if w.running {
        label_ws.push(text_w(
            ui,
            &format!("监控 {}", w.targets.len()),
            theme::bold_font(12.0),
        ));
    } else {
        label_ws.push(text_w(ui, "自动回复：关", egui::FontId::proportional(12.0)));
    }
    let n = label_ws.len() as f32;
    // margin 左右 18 + dot 7.5 + dot 间距 5 + 三角 9 + 尾部间距 5 ≈ 45，再留 3px 余量防截断
    label_ws.iter().sum::<f32>() + (n - 1.0).max(0.0) * 5.0 + 45.5
}

fn status_pill_width(ui: &egui::Ui, state: &AppState, status: &StatusData, connected: bool) -> f32 {
    let label = status_pill_label(state, status, connected);
    text_w(ui, &label, theme::bold_font(12.0)) + 45.5
}

fn status_pill_label(state: &AppState, status: &StatusData, connected: bool) -> String {
    if !connected {
        match &state.conn {
            ConnState::Connecting => "engine 连接中…".to_string(),
            _ => "engine 未连接".to_string(),
        }
    } else if status.read.is_inject_experimental() {
        "读取：注入实验".to_string()
    } else if !status.wechat.running {
        "微信未运行".to_string()
    } else if !status.wechat.responding {
        "微信无响应".to_string()
    } else {
        format!("已连接 · {}", status.read.short_label())
    }
}

fn text_w(ui: &egui::Ui, s: &str, font: egui::FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(s.to_owned(), font, egui::Color32::WHITE)
        .size()
        .x
}

/// 可点击展开「引擎与读取控制」面板的状态胶囊：右侧带小三角，hover 描边手型、面板打开时高亮绿框。
fn clickable_lamp_pill(
    ui: &mut egui::Ui,
    dot_color: egui::Color32,
    active_open: bool,
    warn_style: bool,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let cid = ui.next_auto_id();
    clickable_lamp_pill_with_id(ui, cid, dot_color, active_open, warn_style, add)
}

/// 同 `clickable_lamp_pill`，但由调用方传入稳定 `Id`（供跨帧开合面板、兄弟节点动态增减的胶囊使用）。
fn clickable_lamp_pill_with_id(
    ui: &mut egui::Ui,
    cid: egui::Id,
    dot_color: egui::Color32,
    active_open: bool,
    warn_style: bool,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let (bg, border, highlight) = if active_open {
        (theme::ACCENT_BG, theme::ACCENT, theme::ACCENT)
    } else if warn_style {
        (theme::WARN_BG, theme::WARN_BORDER, theme::WARN)
    } else {
        (theme::BG_SUBTLE, theme::BORDER, theme::ACCENT_BORDER)
    };
    let inner = egui::Frame::new()
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
            ui.spacing_mut().interact_size.y = 21.0;
            // 显式 left_to_right，不随外层 right_to_left 容器翻转内部「圆点→文字→三角」顺序。
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let _ = theme::status_dot(ui, dot_color, 7.5);
                add(ui);
                draw_dropdown_caret(
                    ui,
                    if warn_style {
                        theme::WARN_TEXT
                    } else {
                        theme::TEXT_MUTED
                    },
                    active_open,
                );
            });
        });
    let rect = inner.response.rect;
    let resp = ui.interact(rect, cid, egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_stroke(
            rect.expand(0.5),
            8.0,
            egui::Stroke::new(1.2, highlight),
            egui::StrokeKind::Outside,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 自动回复菜单锚点胶囊：固定 `Id` 保证弹窗跨帧锚定稳定（点击后翻转菜单开合由 `Popup::menu` 管理）。
fn menu_anchor_pill(
    ui: &mut egui::Ui,
    dot_color: egui::Color32,
    warn_style: bool,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let (bg, border) = if warn_style {
        (theme::WARN_BG, theme::WARN_BORDER)
    } else {
        (theme::BG_SUBTLE, theme::BORDER)
    };
    let inner = egui::Frame::new()
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
            ui.spacing_mut().interact_size.y = 21.0;
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let _ = theme::status_dot(ui, dot_color, 7.5);
                add(ui);
                draw_dropdown_caret(
                    ui,
                    if warn_style {
                        theme::WARN_TEXT
                    } else {
                        theme::TEXT_MUTED
                    },
                    false,
                );
            });
        });
    let rect = inner.response.rect;
    let resp = ui.interact(
        rect,
        egui::Id::unique("topbar-automation-menu"),
        egui::Sense::click(),
    );
    if resp.hovered() {
        ui.painter().rect_stroke(
            rect.expand(0.5),
            8.0,
            egui::Stroke::new(1.2, theme::ACCENT_BORDER),
            egui::StrokeKind::Outside,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 画一枚小三角（纯几何图形，不依赖字体是否包含 ▾ 字形）。
fn draw_dropdown_caret(ui: &mut egui::Ui, color: egui::Color32, up: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 12.0), egui::Sense::hover());
    let cx = rect.center().x;
    let cy = rect.center().y;
    let pts = if up {
        vec![
            egui::pos2(cx - 3.2, cy + 1.8),
            egui::pos2(cx + 3.2, cy + 1.8),
            egui::pos2(cx, cy - 2.4),
        ]
    } else {
        vec![
            egui::pos2(cx - 3.2, cy - 1.8),
            egui::pos2(cx + 3.2, cy - 1.8),
            egui::pos2(cx, cy + 2.4),
        ]
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

fn rate_limit_detail(r: &crate::dto::RateLimitStatus) -> String {
    // 只配静音时段或全局上限时这两项也是 null，不能显示成「0 秒内最多 0 条」误导用户。
    let interval = r
        .min_interval_secs
        .map(|v| format!("{v} 秒"))
        .unwrap_or_else(|| "未配置".into());
    let per_target = r
        .per_target_max
        .map(|v| format!("{v} 条"))
        .unwrap_or_else(|| "未配置".into());
    format!(
        "同一目标间隔：{interval}\n同一目标窗口上限：{per_target}（窗口 {} 秒）\n全局窗口 {} 秒\n本窗口已发 {} 条",
        r.per_secs, r.per_secs, r.global_recent
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::BotStatus;
    use crate::state::{AppState, ConnState};

    /// 把顶栏真的画一遍，收集画面上出现的所有文字。
    ///
    /// # 为什么不只断言谓词
    ///
    /// `has_suppressed_replies()` 为 true 只证明**条件成立**，
    /// 不证明提示真的画出来了。本轮修的 chat.rs bug 就是
    /// 「条件对、渲染分支错」—— 只看谓词永远发现不了。
    fn rendered_texts(state: &AppState) -> Vec<String> {
        rendered_texts_at_width(state, 1280.0)
    }

    fn rendered_texts_at_width(state: &AppState, width: f32) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut out: Vec<String> = Vec::new();
        for _ in 0..2 {
            out.clear();
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(egui::Margin::ZERO))
                        .show(ctx, |ui| {
                            show(ui, state);
                        });
                },
            );
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    out.push(t.galley.text().to_string());
                }
            }
            // 字体纹理的增量必须消费掉再丢弃，否则 epaint 的 Drop 会 panic。
            // 这里不真的上传纹理（没有 GPU），只需要「处理过了」这个事实。
            let mut tex = full.textures_delta;
            tex.clear();
        }
        out
    }

    fn state_with(bot: BotStatus) -> AppState {
        AppState {
            conn: ConnState::Connected {
                version: "0.1.0".into(),
                proto: 1,
            },
            status: Some(crate::dto::StatusData {
                bot,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// 模拟点击某个位置，验证合并后的窗口控制按钮与页签真的把动作报出来。
    fn click_at(state: &AppState, pos: egui::Pos2) -> Vec<TopBarOutput> {
        let ctx = egui::Context::default();
        let mut outs = Vec::new();
        // 先跑两帧让布局与控件矩形稳定，再按下、松开左键。
        let frames: Vec<Vec<egui::Event>> = vec![
            vec![],
            vec![],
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
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 400.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(egui::Margin::ZERO))
                        .show(ctx, |ui| {
                            outs.push(show(ui, state));
                        });
                },
            );
            let mut tex = full.textures_delta;
            tex.clear();
        }
        outs
    }

    /// dry-run 拦下回复时，界面上必须真的出现提示文字和切换按钮。
    #[test]
    fn dry_run_banner_is_actually_drawn() {
        let st = state_with(BotStatus {
            running: true,
            live: false,
            received: 2,
            sent: 0,
            dry_runs: 2,
            skipped: 0,
            failed: 0,
            llm_enabled: Some(true),
            context: None,
            llm_disabled_reason: None,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        let joined = texts.join(" | ");

        assert!(
            texts.iter().any(|t| t.contains("没有真发出去")),
            "dry-run 拦下回复时必须画出提示横幅。实际画出的文字：{joined}"
        );
        assert!(
            texts.iter().any(|t| t == "切换到 live"),
            "提示里必须有能直接点的按钮。实际画出的文字：{joined}"
        );
    }

    /// LLM 配置说启用但实际没工作 —— 界面上必须有红字警告。
    ///
    /// # 回归背景
    ///
    /// 用户配了 `enabled = true`，但 api_key 引用的环境变量从没设过。
    /// LLM 被静默关掉，每条消息走兜底。界面却显示「LLM 已启用」，
    /// 用户只会以为模型质量差。
    ///
    /// 这条测试验证的是**警告真的被画到屏幕上**，不只是条件成立。
    #[test]
    fn llm_broken_banner_is_actually_drawn() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            received: 5,
            sent: 5,
            dry_runs: 0,
            skipped: 0,
            failed: 0,
            llm_enabled: Some(false),
            context: None,
            llm_disabled_reason: Some(
                "环境变量 WXLINK_LLM_KEY 未设置（llm.api_key 引用了它）".into(),
            ),
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        let joined = texts.join(" | ");

        assert!(
            texts.iter().any(|t| t.contains("实际没在工作")),
            "LLM 坏了必须画出警告。实际画出的文字：{joined}"
        );
        assert!(
            texts.iter().any(|t| t.contains("WXLINK_LLM_KEY")),
            "要指出是哪个环境变量，否则用户没法修。实际画出的文字：{joined}"
        );
        assert!(
            texts.iter().any(|t| t.contains("兜底")),
            "要说明后果：所有消息都会走兜底。实际画出的文字：{joined}"
        );
    }

    /// LLM 正常时不显示警告。
    #[test]
    fn no_llm_banner_when_llm_works() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            received: 1,
            sent: 1,
            dry_runs: 0,
            skipped: 0,
            failed: 0,
            llm_enabled: Some(true),
            context: None,
            llm_disabled_reason: None,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        assert!(!texts.iter().any(|t| t.contains("实际没在工作")));
    }

    /// live 模式或没拦下任何东西时，不该常驻这条横幅。
    #[test]
    fn no_banner_when_nothing_was_suppressed() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            received: 5,
            sent: 5,
            dry_runs: 0,
            skipped: 0,
            failed: 0,
            llm_enabled: Some(true),
            context: None,
            llm_disabled_reason: None,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        assert!(
            !texts.iter().any(|t| t.contains("没有真发出去")),
            "live 模式不该提示 dry-run"
        );
    }

    #[test]
    fn watch_stopped_while_bot_running_draws_restart_banner() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        let joined = texts.join(" | ");
        assert!(
            texts.iter().any(|t| t.contains("消息监视未运行")),
            "bot 运行中但 watch 停止必须给出警告: {joined}"
        );
        assert!(
            texts.iter().any(|t| t == "立即重启监控"),
            "必须提供重启监控按钮: {joined}"
        );
    }

    #[test]
    fn draft_mode_lamp_shows_queue_count_and_label() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            draft_mode: true,
            drafted: 3,
            drafts_pending: 3,
            received: 15,
            sent: 12,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        let joined = texts.join(" | ");
        assert!(
            texts.iter().any(|t| t == "draft（待审批）"),
            "草稿模式必须画出明确模式标签而不是 live：{joined}"
        );
        assert!(
            texts.iter().any(|t| t.contains("待批 3")),
            "有排队草稿时必须把待批条数画出来：{joined}"
        );

        // 停止后队列仍在（持久化）：待批数不能跟着消失
        let stopped = state_with(BotStatus {
            running: false,
            drafted: 0,
            drafts_pending: 2,
            ..Default::default()
        });
        let texts = rendered_texts(&stopped);
        let joined = texts.join(" | ");
        assert!(
            texts.iter().any(|t| t.contains("待批 2")),
            "bot 停止时也要显示持久化队列的待批数：{joined}"
        );
    }

    #[test]
    fn dirty_config_shows_asterisk_in_topbar() {
        let mut st = state_with(BotStatus::default());
        st.config.dirty = true;
        let texts = rendered_texts(&st);
        assert!(
            texts.iter().any(|t| t == "配置 *"),
            "配置未保存时顶栏按钮应提示 *: {}",
            texts.join(" | ")
        );
    }

    #[test]
    fn rate_limit_detail_handles_unconfigured_fields() {
        let partial = crate::dto::RateLimitStatus {
            enabled: true,
            min_interval_secs: None,
            per_target_max: None,
            global_max: Some(50),
            per_secs: 60,
            global_recent: 2,
            ..Default::default()
        };
        let detail = super::rate_limit_detail(&partial);
        assert!(detail.contains("同一目标间隔：未配置"), "{detail}");
        assert!(detail.contains("同一目标窗口上限：未配置"), "{detail}");
        assert!(!detail.contains("0 秒内最多 0 条"), "{detail}");

        let full = crate::dto::RateLimitStatus {
            min_interval_secs: Some(3),
            per_target_max: Some(10),
            ..partial
        };
        let detail = super::rate_limit_detail(&full);
        assert!(detail.contains("同一目标间隔：3 秒"), "{detail}");
        assert!(detail.contains("同一目标窗口上限：10 条"), "{detail}");
    }

    #[test]
    fn merged_topbar_folds_four_lamps_and_zero_state_lamps_into_one_row() {
        let mut st = state_with(BotStatus::default());
        st.status = Some(crate::dto::StatusData {
            wechat: crate::dto::WechatStatus {
                running: true,
                responding: true,
                memory_mb: 881.0,
                process_count: 5,
                ..Default::default()
            },
            payload: crate::dto::ReadyStatus {
                path: "a.dll".into(),
                ready: true,
            },
            injector: crate::dto::InjectorStatus {
                path: "b.exe".into(),
                ready: true,
                ..Default::default()
            },
            ..Default::default()
        });
        for width in [1280.0, 960.0, 900.0] {
            let texts = rendered_texts_at_width(&st, width);
            let joined = texts.join(" | ");
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("已连接") && t.contains("解密读取")),
                "合并状态胶囊必须画出：{joined}"
            );
            for tab in ["实时会话", "数据与备份", "聊天档案"] {
                assert!(
                    texts.iter().any(|t| t == tab),
                    "页签 {tab} 必须在顶栏画出：{joined}"
                );
            }
            assert!(
                texts.iter().any(|t| t == "自动回复：关"),
                "自动回复收起态胶囊必须画出：{joined}"
            );
            for redundant in [
                "微信运行中",
                "注入就绪",
                "监控未开",
                "限流关闭",
                "重连",
                "启动自动回复",
                "实时数据来自 engine · 点击上方状态灯展开进程与读取控制",
            ] {
                assert!(
                    !texts.iter().any(|t| t.contains(redundant)),
                    "宽 {width} 下顶栏不应再常驻冗余 UI「{redundant}」：{joined}"
                );
            }
        }
    }

    #[test]
    fn inject_mode_still_warns_prominently_in_merged_pill() {
        let mut st = state_with(BotStatus::default());
        let mut status = crate::dto::StatusData::default();
        status.read.mode = "payload_resident_experimental".into();
        status.wechat.running = true;
        status.wechat.responding = true;
        st.status = Some(status);
        let texts = rendered_texts(&st);
        assert!(
            texts.iter().any(|t| t.contains("注入实验")),
            "注入实验模式必须在合并胶囊上醒目警告，不能悄悄藏在菜单里：{}",
            texts.join(" | ")
        );
    }

    #[test]
    fn window_close_button_reports_action() {
        let st = state_with(BotStatus::default());
        // 最右 34px 区域是「关闭」键（右内边距 0 时贴最右画；CenterPanel 宽度 1280）。
        let outs = click_at(&st, egui::pos2(1280.0 - 17.0, 16.0));
        assert!(
            outs.iter()
                .any(|o| o.action == Some(TopAction::WindowClose)),
            "点最右上关闭键必须返回 WindowClose（由 app 决定收托盘）：{outs:?}"
        );
    }

    #[test]
    fn pending_drafts_badge_is_clickable_and_absent_when_zero() {
        let st = state_with(BotStatus {
            running: true,
            live: true,
            draft_mode: true,
            drafts_pending: 3,
            ..Default::default()
        });
        let texts = rendered_texts(&st);
        assert!(texts.iter().any(|t| t.contains("待批 3")));
        let mut got_open = false;
        for x in (940..1120).step_by(3) {
            let outs = click_at(&st, egui::pos2(x as f32, 16.0));
            if outs.iter().any(|o| o.action == Some(TopAction::OpenDrafts)) {
                got_open = true;
                break;
            }
        }
        assert!(
            got_open,
            "顶栏「待批 3」胶囊点击后必须返回 TopAction::OpenDrafts"
        );

        // 无待批时不画独立待批胶囊（菜单项仍可打开空队列窗口）。
        let zero = state_with(BotStatus {
            running: true,
            draft_mode: true,
            drafts_pending: 0,
            ..Default::default()
        });
        let zero_texts = rendered_texts(&zero);
        assert!(!zero_texts.iter().any(|t| t.contains("待批 ")));
    }

    #[test]
    fn embedded_nav_tabs_report_page_switch() {
        let st = state_with(BotStatus::default());
        // 扫描顶栏左侧区域的点击落点，确认「数据与备份」和「聊天档案」在顶栏里可直接点中并返回对应页。
        let mut got_backup = false;
        let mut got_records = false;
        for x in (120..560).step_by(6) {
            let outs = click_at(&st, egui::pos2(x as f32, 16.0));
            for o in &outs {
                if o.page == Some(AppPage::Backup) {
                    got_backup = true;
                }
                if o.page == Some(AppPage::Records) {
                    got_records = true;
                }
            }
        }
        assert!(
            got_backup,
            "顶栏里应能点中「数据与备份」页签并返回 AppPage::Backup"
        );
        assert!(
            got_records,
            "顶栏里应能点中「聊天档案」页签并返回 AppPage::Records"
        );
    }

    #[test]
    fn offline_topbar_shows_offline_badge_and_tabs_without_online_controls() {
        let mut st = state_with(BotStatus::default());
        st.offline_mode = true;
        st.runtime_data_root = "C:/wxlink-archive".into();
        let texts = rendered_texts_at_width(&st, 1280.0);
        let joined = texts.join(" | ");
        assert!(
            texts.iter().any(|t| t == "纯离线档案模式"),
            "离线模式必须直接可见离线标识：{joined}"
        );
        assert!(
            texts.iter().any(|t| t == "聊天档案 / 导入"),
            "离线模式应显示离线页签：{joined}"
        );
        assert!(
            !texts.iter().any(|t| t == "配置" || t.contains("已连接")),
            "离线模式不应画在线配置/引擎状态控件：{joined}"
        );
    }

    #[test]
    fn log_pill_shows_label_unread_count_and_offline_entry() {
        let st = state_with(BotStatus::default());
        let texts = rendered_texts(&st);
        assert!(
            texts.iter().any(|t| t == "日志"),
            "无未读时胶囊应显示「日志」：{}",
            texts.join(" | ")
        );

        let mut unread_err = state_with(BotStatus::default());
        unread_err.log_unread_errors = 2;
        unread_err.log_unread_warns = 0;
        let texts = rendered_texts(&unread_err);
        assert!(
            texts.iter().any(|t| t == "日志 2"),
            "有 2 条未读错误时应显示「日志 2」：{}",
            texts.join(" | ")
        );

        let mut mixed = unread_err;
        mixed.log_unread_warns = 3;
        let texts = rendered_texts(&mixed);
        assert!(
            texts.iter().any(|t| t == "日志 5"),
            "未读角标应为 error+warn 总数：{}",
            texts.join(" | ")
        );

        let mut capped = state_with(BotStatus::default());
        capped.log_unread_warns = 150;
        let texts = rendered_texts(&capped);
        assert!(
            texts.iter().any(|t| t == "日志 99+"),
            "超过 99 条未读应显示 99+：{}",
            texts.join(" | ")
        );

        // 面板打开时未读已清零，胶囊回到「日志」。
        let mut opened = capped;
        opened.log_panel_open = true;
        opened.log_unread_errors = 0;
        opened.log_unread_warns = 0;
        let texts = rendered_texts(&opened);
        assert!(texts.iter().any(|t| t == "日志"));

        // 离线模式同样画日志胶囊，且不影响原有「不画在线控件」约束。
        let mut offline = state_with(BotStatus::default());
        offline.offline_mode = true;
        offline.runtime_data_root = "C:/wxlink-archive".into();
        offline.log_unread_errors = 1;
        let texts = rendered_texts_at_width(&offline, 1280.0);
        assert!(
            texts.iter().any(|t| t == "日志 1"),
            "离线模式右侧也应画出日志胶囊：{}",
            texts.join(" | ")
        );
        assert!(!texts.iter().any(|t| t == "配置"));
    }

    #[test]
    fn log_pill_click_reports_toggle_action() {
        let st = state_with(BotStatus::default());
        // 日志胶囊位于「自动回复」右侧、「待批/配置」左侧；扫描该区间确认点击返回 ToggleLogPanel。
        let mut got_toggle = false;
        for x in (960..1160).step_by(2) {
            let outs = click_at(&st, egui::pos2(x as f32, 16.0));
            if outs
                .iter()
                .any(|o| o.action == Some(TopAction::ToggleLogPanel))
            {
                got_toggle = true;
                break;
            }
        }
        assert!(
            got_toggle,
            "点击顶栏「日志」胶囊必须返回 TopAction::ToggleLogPanel"
        );
    }

    #[test]
    fn log_pill_width_matches_drawn_and_estimate_sums_components() {
        let cases = [
            (false, 0, 0, 0, false),
            (false, 2, 0, 0, false),
            (false, 0, 3, 4, true),
            (false, 120, 80, 2, true),
            (true, 1, 2, 0, false),
        ];
        for (offline, err_n, warn_n, drafts, dirty) in cases {
            let mut st = state_with(BotStatus {
                drafts_pending: drafts,
                ..Default::default()
            });
            st.offline_mode = offline;
            st.runtime_data_root = "C:/wxlink-archive".into();
            st.log_unread_errors = err_n;
            st.log_unread_warns = warn_n;
            st.config.dirty = dirty;

            let ctx = egui::Context::default();
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(egui::Margin::ZERO))
                        .show(ctx, |ui| {
                            let status = st.status_or_default();
                            let connected = st.conn.is_connected();
                            let est = estimate_right_width(ui, &st, status, connected);

                            // 右侧各宽度分量之和必须与 estimate_right_width 严格一致。
                            let mut sum = 106.0 + 6.0;
                            if st.offline_mode {
                                let fw = text_w(
                                    ui,
                                    &st.runtime_data_root,
                                    egui::FontId::monospace(11.5),
                                );
                                let data_w = (fw + 12.0).clamp(80.0, 280.0);
                                sum += data_w
                                    + 6.0
                                    + log_pill_width(ui, &st)
                                    + offline_access_btn_width(ui)
                                    + 6.0;
                            } else {
                                sum += config_btn_width(ui, st.config.dirty) + 6.0;
                                if status.bot.drafts_pending > 0 {
                                    sum += drafts_badge_width(ui, status.bot.drafts_pending) + 6.0;
                                }
                                sum += log_pill_width(ui, &st) + 6.0;
                                sum += automation_pill_width(ui, status) + 6.0;
                                sum += status_pill_width(ui, &st, status, connected);
                            }
                            assert!(
                                (est - sum).abs() < 0.01,
                                "estimate_right_width ({est}) 与右侧分量之和 ({sum}) 不一致（offline={offline}）"
                            );

                            // 日志胶囊自身分配宽度与实际绘制外宽误差 ≤ 2px，且分配宽度不小于绘制外宽。
                            let lw = log_pill_width(ui, &st);
                            let r = ui.allocate_ui_with_layout(
                                egui::vec2(lw, BAR_ROW_H),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    log_pill(ui, &st, &mut TopBarOutput::default());
                                },
                            );
                            let drawn_w = r.response.rect.width();
                            assert!(
                                (lw - drawn_w).abs() <= 2.0 && drawn_w <= lw + 0.05,
                                "日志胶囊分配宽 {lw} 与实际绘制宽 {drawn_w} 偏差过大"
                            );
                        });
                },
            );
            let mut tex = full.textures_delta;
            tex.clear();
        }
    }
}
