//! 微信本体增强面板视图（嵌入 `WxLink 配置` 独立原生窗口的「微信本体增强」分类）。
//!
//! 2026-12-27 起不再单独开 `WxLink 防撤回通道` 原生窗口：防撤回通道1/通道2/留档记录与
//! 本体增强绘制统一放在配置窗口内。左右式布局由外层配置窗口提供（左栏分类与关键词筛选），
//! 本模块提供右栏二级子页签（增强绘制 / 防撤回通道1 / 防撤回通道2 / 留档记录）+ 可滚内容 +
//! 共享底部保存栏（两份表单共享同一 profile `text`/`rev`/`dirty`，保存即热重配）。

use std::time::Duration;

use eframe::egui;

use crate::dto::{RecallItem, SessionItem};
use crate::state::recall_settings::{
    enhance_status_rows, guard_status_rows, recall_source_label, session_display_label,
    RecallSection, RecallSettingsState, WeChatEnhanceSub,
};
use crate::theme;

const VALIDATE_DEBOUNCE: Duration = Duration::from_millis(400);
const FOOTER_H: f32 = 56.0;

#[derive(Debug, Clone, PartialEq)]
pub enum RecallAction {
    /// 重新从 engine 拉取 profile 原文（`profile_recall_get`）。
    ReloadConfig,
    /// 只校验不落盘（`profile_recall_set {save:false}`）。
    Validate { text: String },
    /// 保存并热重载（`profile_recall_set {save:true, base_rev}`）。
    Save { text: String },
    /// 拉取通道1 与通道2 留档记录以及 `recall_guard` / `ui_enhance` 实时状态（只读 `recalls`，不注入）。
    RefreshRecords,
    /// 关闭外层配置独立窗口。
    Close,
    /// 打开顶栏「引擎与读取控制」面板（不关闭配置窗口）。
    OpenEnginePanel,
    /// 用系统资源管理器打开留档媒体文件（路径由视图只读传给 app 处理）。
    OpenMediaFile(String),
}

/// 配置窗口「微信本体增强」分类的右栏完整内容（非独立 Viewport）。
pub fn wechat_enhance_pane_ui(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    sub: &mut WeChatEnhanceSub,
    sessions: &[SessionItem],
    current_wxid: Option<&str>,
    action: &mut Option<RecallAction>,
) {
    let recall_sec = match *sub {
        WeChatEnhanceSub::Channel1 => RecallSection::Channel1,
        WeChatEnhanceSub::Channel2 | WeChatEnhanceSub::Drawing => RecallSection::Channel2,
        WeChatEnhanceSub::Records => RecallSection::Records,
    };

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        ui.label(theme::section_title(match *sub {
            WeChatEnhanceSub::Drawing => "本体增强绘制",
            _ => recall_sec.label(),
        }));
        ui.label(
            theme::caption(match *sub {
                WeChatEnhanceSub::Drawing => sub.subtitle(),
                _ => recall_sec.subtitle(),
            })
            .size(12.0),
        );
        match *sub {
            WeChatEnhanceSub::Drawing => enhance_status_pills(ui, state),
            WeChatEnhanceSub::Channel1 => {}
            _ => status_pills(ui, state),
        }
        if state.dirty {
            theme::pill(
                ui,
                "有未保存改动",
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            );
        }
        if state.saving {
            theme::pill(
                ui,
                "保存中…",
                theme::TEXT_SECONDARY,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        } else if state.loading {
            theme::pill(
                ui,
                "读取 profile 中…",
                theme::TEXT_SECONDARY,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        }
    });

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let mut cur = *sub;
        if theme::segmented(
            ui,
            &mut cur,
            &[
                (WeChatEnhanceSub::Drawing, "增强绘制"),
                (WeChatEnhanceSub::Channel1, "防撤回 · 通道1"),
                (WeChatEnhanceSub::Channel2, "防撤回 · 通道2"),
                (WeChatEnhanceSub::Records, "留档记录"),
            ],
        ) {
            *sub = cur;
        }
        if theme::small_btn(ui, "引擎与读取控制", true)
            .on_hover_text("查看常驻注入状态与注入方式（保留配置窗口打开）")
            .clicked()
        {
            *action = Some(RecallAction::OpenEnginePanel);
        }
    });
    ui.separator();

    if *sub == WeChatEnhanceSub::Channel1 {
        state.section = RecallSection::Channel1;
    }

    let max_scroll_h = (ui.available_height() - FOOTER_H - 10.0).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt(format!("wechat-enhance-sub-scroll-{}", sub.label()))
        .auto_shrink([false, false])
        .max_height(max_scroll_h)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            conflict_banner(ui, state, action);
            hints(ui, state);
            match *sub {
                WeChatEnhanceSub::Drawing => drawing_ui(ui, state, action),
                WeChatEnhanceSub::Channel1 => {
                    let before_sec = state.section;
                    channel1_ui(ui, state, sessions, current_wxid, action);
                    if state.section == RecallSection::Records
                        && before_sec == RecallSection::Channel1
                    {
                        *sub = WeChatEnhanceSub::Records;
                    }
                }
                WeChatEnhanceSub::Channel2 => channel2_ui(ui, state, sessions, action),
                WeChatEnhanceSub::Records => {
                    records_ui(ui, state, sessions, current_wxid, action);
                }
            }
        });

    ui.add_space(6.0);
    ui.separator();
    footer_and_tail(ui, state, action);
}

fn enhance_status_pills(ui: &mut egui::Ui, state: &RecallSettingsState) {
    let running = state
        .enhance_status
        .get("running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let phase = state
        .enhance_status
        .get("phase")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let enabled_cfg = state.enhance_form.active();
    if running && phase == "ok" {
        theme::pill(
            ui,
            "绘制运行中",
            theme::OK_TEXT,
            theme::OK_BG,
            theme::OK_BORDER,
        );
    } else if running {
        theme::pill(
            ui,
            "桥接泵运行中",
            theme::ACCENT_TEXT,
            theme::ACCENT_BG,
            theme::ACCENT_BORDER,
        );
    } else if enabled_cfg {
        theme::pill(
            ui,
            "已启用 · 未运行",
            theme::WARN_TEXT,
            theme::WARN_BG,
            theme::WARN_BORDER,
        );
    } else {
        theme::pill(
            ui,
            "增强绘制未开启",
            theme::TEXT_MUTED,
            theme::BG_SUBTLE,
            theme::BORDER,
        );
    }
}

fn drawing_ui(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    action: &mut Option<RecallAction>,
) {
    card(
        ui,
        "本体增强绘制实时状态",
        "来自 engine 桥接的 ui_enhance 实时状态（只读轮询，不触发注入或重装）；与防撤回通道2 共用同一个托管标准泵。",
        |ui| {
            theme::subtle_box(ui, |ui| {
                for (k, v) in enhance_status_rows(&state.enhance_status) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::bold(&k, 12.0).color(theme::TEXT_SECONDARY));
                        let is_err = k.contains("错误") || k == "错误";
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&v)
                                    .size(12.5)
                                    .color(if is_err { theme::BAD_TEXT } else { theme::TEXT }),
                            )
                            .wrap(),
                        );
                    });
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if theme::small_btn(ui, "立即刷新状态", !state.records_loading()).clicked() {
                    *action = Some(RecallAction::RefreshRecords);
                }
                if theme::small_btn(ui, "引擎与读取控制 ↗", true).clicked() {
                    *action = Some(RecallAction::OpenEnginePanel);
                }
            });
        },
    );

    let mut form_edited = false;
    card(
        ui,
        "绘制内容（写入 profile [ui_enhance]）",
        "仅改 [ui_enhance] 的 6 个运行策略键；Qt 函数表、RVA 与 verified 由 profile 适配流程维护，本界面绝不修改。保存即热重配。",
        |ui| {
            if state.version.is_empty() {
                ui.label(theme::caption("正在读取当前 Weixin.dll 匹配的 profile 文件…"));
            } else {
                ui.label(theme::caption(format!(
                    "当前 profile 版本：{}（{}）",
                    state.version, state.path
                )));
            }
            ui.add_space(4.0);

            if ui
                .checkbox(
                    &mut state.enhance_form.enabled,
                    "启用本体增强绘制（在微信消息气泡旁贴信息标签）",
                )
                .on_hover_text("写 profile [ui_enhance].enabled：开启后桥接自动拉起（或复用）标准 LoadLibrary 常驻泵并同步 Qt 原生 QLabel 标签；关闭保存后清空标签，若通道2 也未开则自卸模块")
                .changed()
            {
                form_edited = true;
            }

            ui.add_enabled_ui(state.enhance_form.enabled, |ui| {
                ui.add_space(2.0);
                if ui
                    .checkbox(
                        &mut state.enhance_form.show_seconds,
                        "绘制每条消息的发送具体秒数（HH:MM:SS，精确到秒）",
                    )
                    .changed()
                {
                    form_edited = true;
                }
                if ui
                    .checkbox(
                        &mut state.enhance_form.show_sender_wxid,
                        "绘制每个发送者的 wxid（自己发的消息显示本机 wxid）",
                    )
                    .changed()
                {
                    form_edited = true;
                }
                if ui
                    .checkbox(
                        &mut state.enhance_form.show_group_role,
                        "绘制群聊身份标签（群主 / 群管理；数据来自群资料，私聊不画此项）",
                    )
                    .on_hover_text("群主取 chat_room.owner，群管理员取群资料 ext_buffer 中的管理员列表；仅对匹配到的群消息发送者标注")
                    .changed()
                {
                    form_edited = true;
                }
                if ui
                    .checkbox(
                        &mut state.enhance_form.show_sender_name,
                        "额外绘制发送者昵称/备注（默认关，避免与微信自带昵称重复）",
                    )
                    .changed()
                {
                    form_edited = true;
                }

                ui.add_space(6.0);
                ui.label(theme::bold("标签位置", 12.5));
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .radio_value(
                            &mut state.enhance_form.placement,
                            "beside_bubble".to_string(),
                            "气泡外侧并排（推荐，不挡正文）",
                        )
                        .changed()
                    {
                        form_edited = true;
                    }
                    if ui
                        .radio_value(
                            &mut state.enhance_form.placement,
                            "below_bubble".to_string(),
                            "气泡正下方（空间不足自动回退外侧）",
                        )
                        .changed()
                    {
                        form_edited = true;
                    }
                });
            });

            ui.add_space(6.0);
            if state.enhance_form.enabled && !state.enhance_form.active() {
                ui.label(
                    egui::RichText::new("提示：总开关已开但四项绘制内容全部未勾选，桥接不会单独为绘制拉起泵。")
                        .size(12.0)
                        .color(theme::WARN_TEXT),
                );
            }

            let mut pl: Vec<String> = Vec::new();
            if state.enhance_form.show_seconds {
                pl.push("00:54:37".to_string());
            }
            if state.enhance_form.show_group_role {
                pl.push("群管理".to_string());
            }
            if state.enhance_form.show_sender_wxid {
                pl.push("wxid_demo_sender".to_string());
            }
            if state.enhance_form.show_sender_name {
                pl.push("示例群昵称".to_string());
            }
            if !pl.is_empty() {
                ui.label(theme::caption("标签样式预览（示意图，实际位置贴合气泡且避开防撤回角标）："));
                egui::Frame::new()
                    .fill(egui::Color32::from_rgba_unmultiplied(32, 38, 48, 210))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(pl.join("\n"))
                                .color(egui::Color32::from_rgb(244, 246, 250))
                                .size(11.0),
                        );
                    });
            }

            ui.add_space(6.0);
            ui.label(
                theme::caption(
                    "数据与防错配说明：标签文本与 wxid 全部来自宿主零注入只读快照（不在 payload 里读库），\
                     可见消息行按气泡正文与时间分隔条做单调子序列对齐；纯图片等无文本气泡只有在被前后文本/时间锚点\
                     无间隙连续夹住（中间无多余库消息）时才绘制，否则宁可留空也不把别人消息的时间/wxid 画错位置。\
                     当前屏幕只有图片且无可信时间锚点、或切换到了暂时无法确认的会话时会自动清空标签。\
                     开启绘制需要标准 LoadLibrary 常驻泵（Qt GUI 回调限制），桥接会自动在内存覆盖注入方式并在卸载后恢复，不改 bot-config.toml。",
                ),
            );
        },
    );

    if form_edited {
        state.apply_form_to_text();
    }
}

fn footer_and_tail(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    action: &mut Option<RecallAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let can_save = state.can_save();
        if theme::primary_button(ui, "保存", can_save)
            .on_hover_text(if can_save {
                "写回 profile（[recall] / [ui_enhance]）并由 engine 立即热重配，无需重启引擎；Ctrl+S"
            } else if state.form.filter_error().is_some() {
                "请先修正通道2 参数提示"
            } else {
                "校验通过且有改动时可保存"
            })
            .clicked()
        {
            *action = Some(RecallAction::Save {
                text: state.text.clone(),
            });
        }
        if ui
            .add_enabled(state.dirty && !state.saving, egui::Button::new("放弃改动"))
            .on_hover_text("从 engine 重新读取最新已保存 profile，丢弃未保存草稿")
            .clicked()
        {
            *action = Some(RecallAction::ReloadConfig);
        }
        if ui
            .add_enabled(!state.loading && !state.saving, egui::Button::new("重新加载"))
            .clicked()
        {
            *action = Some(RecallAction::ReloadConfig);
        }
        if ui
            .add_enabled(!state.saving && !state.validating, egui::Button::new("校验"))
            .on_hover_text("立即调用 engine 校验（save:false 不落盘）")
            .clicked()
        {
            *action = Some(RecallAction::Validate {
                text: state.text.clone(),
            });
        }
        if theme::small_btn(ui, "刷新状态", !state.records_loading())
            .on_hover_text("刷新留档记录与桥接/绘制实时状态")
            .clicked()
        {
            *action = Some(RecallAction::RefreshRecords);
        }
        if ui.button("关闭窗口").clicked() {
            *action = Some(RecallAction::Close);
        }
    });

    if action.is_none()
        && state.can_save()
        && ui.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.command)
    {
        *action = Some(RecallAction::Save {
            text: state.text.clone(),
        });
    }

    if state.dirty && action.is_none() && !state.validating {
        match state.last_edit_at {
            Some(at) if at.elapsed() >= VALIDATE_DEBOUNCE => {
                if state.needs_validate() {
                    *action = Some(RecallAction::Validate {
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

fn status_pills(ui: &mut egui::Ui, state: &RecallSettingsState) {
    let running = state
        .guard_status
        .get("running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let installed = state
        .guard_status
        .get("installed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auto_unloaded = state
        .guard_status
        .get("auto_unloaded")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if installed && running {
        theme::pill(
            ui,
            "通道2 已安装",
            theme::OK_TEXT,
            theme::OK_BG,
            theme::OK_BORDER,
        );
    } else if auto_unloaded {
        theme::pill(
            ui,
            "已自卸",
            theme::ACCENT_TEXT,
            theme::ACCENT_BG,
            theme::ACCENT_BORDER,
        );
    } else if running {
        theme::pill(
            ui,
            "运行中·未安装",
            theme::WARN_TEXT,
            theme::WARN_BG,
            theme::WARN_BORDER,
        );
    } else {
        theme::pill(
            ui,
            "通道2 未运行",
            theme::TEXT_MUTED,
            theme::BG_SUBTLE,
            theme::BORDER,
        );
    }
}

fn card(ui: &mut egui::Ui, title: &str, subtitle: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(theme::section_title(title));
            if !subtitle.is_empty() {
                ui.add(egui::Label::new(theme::caption(subtitle)).wrap());
            }
            ui.add_space(6.0);
            add(ui);
        });
    ui.add_space(8.0);
}

fn channel1_ui(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    sessions: &[SessionItem],
    current_wxid: Option<&str>,
    action: &mut Option<RecallAction>,
) {
    let tip_count = state
        .archive_items
        .iter()
        .filter(|r| r.source == "tip")
        .count();
    let diff_count = state
        .archive_items
        .iter()
        .filter(|r| r.source == "diff")
        .count();
    let media_count = state
        .archive_items
        .iter()
        .filter(|r| r.has_media_file)
        .count();

    card(
        ui,
        "通道1 · 只读留档（无开关，自动工作）",
        "零注入只读快照读取原消息；收到撤回提示后精确反查留档原文，并以滑窗差集兜底；图片等媒体同步保全到留档目录。",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::pill(
                    ui,
                    &format!("精确提示 {} 条", tip_count),
                    theme::ACCENT_TEXT,
                    theme::ACCENT_BG,
                    theme::ACCENT_BORDER,
                );
                theme::pill(
                    ui,
                    &format!("滑窗差集 {} 条", diff_count),
                    theme::TEXT_SECONDARY,
                    theme::BG_SUBTLE,
                    theme::BORDER,
                );
                theme::pill(
                    ui,
                    &format!("保全图片 {} 张", media_count),
                    theme::OK_TEXT,
                    theme::OK_BG,
                    theme::OK_BORDER,
                );
            });
            ui.add_space(4.0);
            ui.label(theme::caption(
                "通道1 由只读链路持续留档，本身没有 TOML 开关，因此这里不提供假开关。留档结果见下方记录。",
            ));
            ui.horizontal(|ui| {
                ui.checkbox(&mut state.records_only_current, "仅看当前会话");
                if ui.label(theme::caption("完整汇总与来源筛选在「留档记录与状态」分类")).hovered() {
                    ui.ctx().request_repaint();
                }
                if theme::small_btn(ui, "去留档汇总 →", true).clicked() {
                    state.section = RecallSection::Records;
                    state.sidebar_filter.clear();
                }
            });
        },
    );

    let items = state.channel1_records(current_wxid);
    records_list_ui(ui, &items, sessions, action);
}

fn channel2_ui(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    sessions: &[SessionItem],
    action: &mut Option<RecallAction>,
) {
    card(
        ui,
        "通道2 实时安装与自卸状态",
        "来自 engine `recalls` / `profile_recall_get` 的 `recall_guard` 实时状态（只读查询，不触发注入或重装）。",
        |ui| {
            theme::subtle_box(ui, |ui| {
                for (k, v) in guard_status_rows(&state.guard_status) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::bold(&k, 12.0).color(theme::TEXT_SECONDARY));
                        let is_err = k.contains("错误") || k == "错误";
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&v)
                                    .size(12.5)
                                    .color(if is_err { theme::BAD_TEXT } else { theme::TEXT }),
                            )
                            .wrap(),
                        );
                    });
                }
            });
            ui.add_space(4.0);
            if theme::small_btn(ui, "立即刷新状态", !state.records_loading()).clicked() {
                *action = Some(RecallAction::RefreshRecords);
            }
        },
    );

    let mut form_edited = false;

    card(
        ui,
        "通道2 拦截参数（写入 profile [recall]）",
        "仅改 [recall] 的 7 个运行策略键；RVA、结构体偏移与 verified 由适配流程维护，本界面绝不修改。保存即热重配。",
        |ui| {
            if state.version.is_empty() {
                ui.label(theme::caption("正在读取当前 Weixin.dll 匹配的 profile 文件…"));
            } else {
                ui.label(theme::caption(format!(
                    "当前 profile 版本：{}（{}）",
                    state.version, state.path
                )));
            }
            ui.add_space(4.0);

            if ui
                .checkbox(&mut state.form.enabled, "启用通道2 主动拦截")
                .on_hover_text("写 profile [recall].enabled：开启后自动拉起标准 LoadLibrary 托管常驻泵并对所有/指定会话安装单点 E8 拦截")
                .changed()
            {
                form_edited = true;
            }

            if ui
                .checkbox(&mut state.form.all_sessions, "全量拦截所有会话（all_sessions）")
                .on_hover_text("默认勾选：所有会话的下行撤回都会被拦截保留原行；取消勾选则只拦下方指定的一个会话")
                .changed()
            {
                form_edited = true;
            }

            ui.add_enabled_ui(!state.form.all_sessions, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("过滤会话")
                            .size(13.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut state.form.filter_session)
                                .hint_text("单会话模式专用，如 wxid_... 或昵称")
                                .desired_width(250.0),
                        )
                        .changed()
                    {
                        form_edited = true;
                    }
                    let kw = state.form.filter_session.trim().to_lowercase();
                    ui.menu_button("从会话选择填入 ▾", |ui| {
                        ui.set_min_width(280.0);
                        let mut shown = 0usize;
                        for s in sessions {
                            if shown >= 30 {
                                break;
                            }
                            let title = s.title().to_string();
                            if !kw.is_empty()
                                && !title.to_lowercase().contains(&kw)
                                && !s.username.to_lowercase().contains(&kw)
                            {
                                continue;
                            }
                            if ui
                                .button(format!("{}（{}）", title, s.username))
                                .on_hover_text("把精确 username 填入过滤会话")
                                .clicked()
                            {
                                state.form.filter_session = s.username.clone();
                                form_edited = true;
                                ui.close();
                            }
                            shown += 1;
                        }
                        if shown == 0 {
                            ui.label(theme::caption("没有匹配的已加载会话"));
                        }
                    });
                });
            });
            if state.form.all_sessions {
                ui.label(theme::caption(
                    "当前为全量模式：所有会话的撤回都会被拦截；上方过滤会话输入框已停用，不参与过滤。",
                ));
            } else {
                ui.label(theme::caption(
                    "当前为单会话过滤模式：只拦截上述会话，其它会话原样放行。",
                ));
            }
            ui.add_space(6.0);

            if ui
                .checkbox(&mut state.form.dry_run, "dry-run 模式（只记录探针事件，不真拦撤回）")
                .on_hover_text("勾选时撤回照常原生执行但会记录探针事件；取消勾选才是真拦截")
                .changed()
            {
                form_edited = true;
            }

            if ui
                .checkbox(&mut state.form.badge_enabled, "显示防撤回角标（在保留的气泡旁贴标记）")
                .changed()
            {
                form_edited = true;
            }
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("角标文字")
                        .size(13.0)
                        .color(theme::TEXT_SECONDARY),
                );
                if ui
                    .add_enabled(
                        state.form.badge_enabled,
                        egui::TextEdit::singleline(&mut state.form.badge_text).desired_width(180.0),
                    )
                    .changed()
                {
                    form_edited = true;
                }
            });

            if let Some(err) = state.form.filter_error() {
                ui.add_space(4.0);
                ui.add(egui::Label::new(theme::bold(&err, 12.5).color(theme::BAD_TEXT)).wrap());
            }
        },
    );

    card(
        ui,
        "桥接心跳自卸（与注入保活同理）",
        "和注入一样靠心跳维持：桥接每次轮询 drain（约 0.3s）给 payload 续一次心跳，心跳断了才自卸。",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("心跳超时(ms)")
                        .size(13.0)
                        .color(theme::TEXT_SECONDARY),
                );
                if ui
                    .add(
                        egui::DragValue::new(&mut state.form.heartbeat_timeout_ms)
                            .range(0..=60_000)
                            .speed(100.0),
                    )
                    .on_hover_text("收不到宿主桥接心跳超过该毫秒数时自动自卸；0 表示禁用心跳超时自卸（最小 2000ms）")
                    .changed()
                {
                    form_edited = true;
                }
                for (label, ms) in [
                    ("3s", 3_000_u64),
                    ("5s(默认)", 5_000),
                    ("10s", 10_000),
                    ("30s", 30_000),
                    ("关闭超时自卸(0)", 0),
                ] {
                    if theme::small_btn(ui, label, true).clicked() {
                        state.form.heartbeat_timeout_ms = ms;
                        form_edited = true;
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(
                theme::caption(
                    "只要宿主桥接活着心跳就一直在续：哪怕一直没人撤回也会持续全量拦截，绝不脱防、绝不因空闲自卸。\
                     自卸触发只有两类：①自动兜底——桥接崩溃/卡死/失联超过 heartbeat_timeout_ms 且 E8 仍挂着（或 engine 进程退出 owner 看门狗立即触发）时，由 payload 泵自己清角标、还原 E8 并 FreeLibrary 自卸 DLL；\
                     ②手动关闭 enabled 保存 / 热重配换代停旧 / 引擎正常停机时，由桥接立即主动执行同一套卸载，不等超时。\
                     自卸后 worker 确认钩子消失进入停放、不自动循环重注；显式保存、改参数或重开 enabled 再武装。\
                     安全底线：E8 未确认还原则绝不强卸模块。",
                ),
            );
        },
    );

    if form_edited {
        state.apply_form_to_text();
    }

    egui::CollapsingHeader::new("查看当前 profile TOML 原文（只读）")
        .id_salt("recall-toml-preview")
        .show(ui, |ui| {
            ui.label(theme::caption(&state.path));
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&state.text)
                                .monospace()
                                .size(11.5)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .wrap(),
                    );
                });
        });
}

fn records_ui(
    ui: &mut egui::Ui,
    state: &mut RecallSettingsState,
    sessions: &[SessionItem],
    current_wxid: Option<&str>,
    action: &mut Option<RecallAction>,
) {
    card(
        ui,
        "留档记录与来源筛选",
        "通道1 来自只读留档（精确提示 / 滑窗差集），通道2 来自主动拦截或试拦探针；按撤回时间倒序合并。",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut state.records_only_current, "仅看当前会话");
                let cur_label = state
                    .records_source_filter
                    .as_deref()
                    .map(|s| recall_source_label(s).to_string())
                    .unwrap_or_else(|| "全部来源".to_string());
                ui.menu_button(format!("来源：{cur_label} ▾"), |ui| {
                    let opts: [(Option<&'static str>, &'static str); 5] = [
                        (None, "全部来源"),
                        (Some("tip"), "精确提示（通道1）"),
                        (Some("diff"), "滑窗差集（通道1）"),
                        (Some("external"), "主动拦截（通道2）"),
                        (Some("dry_run"), "试拦探针（通道2 dry-run）"),
                    ];
                    for (val, label) in opts {
                        if ui.button(label).clicked() {
                            state.records_source_filter = val.map(str::to_string);
                            ui.close();
                        }
                    }
                });
                ui.label(theme::caption("点「刷新记录与状态」拉取最新留档"));
            });
        },
    );
    let items = state.all_records(current_wxid);
    records_list_ui(ui, &items, sessions, action);
}

fn records_list_ui(
    ui: &mut egui::Ui,
    items: &[RecallItem],
    sessions: &[SessionItem],
    action: &mut Option<RecallAction>,
) {
    if items.is_empty() {
        theme::subtle_box(ui, |ui| {
            ui.label(theme::caption("当前筛选条件下暂无留档记录（通道1 随只读读取/监控积累；通道2 随探针/拦截事件积累）。"));
        });
        return;
    }
    ui.label(theme::caption(format!(
        "显示 {} 条（最多 200 条）",
        items.len()
    )));
    ui.add_space(4.0);
    for r in items {
        egui::Frame::new()
            .fill(theme::BG_SURFACE)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let (fg, bg, bd) = match r.source.as_str() {
                        "external" => (theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER),
                        "dry_run" => (theme::WARN_TEXT, theme::WARN_BG, theme::WARN_BORDER),
                        "tip" => (theme::ACCENT_TEXT, theme::ACCENT_BG, theme::ACCENT_BORDER),
                        _ => (theme::TEXT_SECONDARY, theme::BG_SUBTLE, theme::BORDER),
                    };
                    theme::pill(ui, recall_source_label(&r.source), fg, bg, bd);
                    ui.label(
                        theme::bold(session_display_label(sessions, &r.session), 12.5)
                            .color(theme::TEXT),
                    )
                    .on_hover_text(&r.session);
                    ui.label(theme::caption(format!(
                        "{} · 原消息 {}:{}",
                        crate::fmt::format_clock(r.recalled_at, true),
                        if r.orig_db.is_empty() {
                            "-"
                        } else {
                            &r.orig_db
                        },
                        r.orig_local_id
                    )));
                });
                if !r.sender.is_empty() {
                    ui.label(theme::caption(format!("原发送者：{}", r.sender)));
                }
                let body_text = if r.orig_text.trim().is_empty() {
                    r.tip_text.as_str()
                } else {
                    r.orig_text.as_str()
                };
                if !body_text.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(body_text).size(13.0).color(theme::TEXT),
                        )
                        .wrap(),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if !r.tip_text.is_empty() && r.tip_text != body_text {
                        ui.label(theme::caption(format!("系统提示：{}", r.tip_text)));
                    }
                    if theme::small_btn(ui, "复制原文", !body_text.is_empty()).clicked() {
                        crate::copy::copy(ui.ctx(), body_text);
                    }
                    if r.has_media_file
                        && theme::small_btn(ui, "打开留档图", true)
                            .on_hover_text(&r.orig_media_path)
                            .clicked()
                    {
                        *action = Some(RecallAction::OpenMediaFile(r.orig_media_path.clone()));
                    }
                });
            });
        ui.add_space(6.0);
    }
}

fn conflict_banner(
    ui: &mut egui::Ui,
    state: &RecallSettingsState,
    action: &mut Option<RecallAction>,
) {
    if let Some(msg) = &state.conflict {
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            ui.add(egui::Label::new(theme::bold(msg.as_str(), 12.5).color(theme::BAD_TEXT)).wrap());
            if ui
                .button("重新加载最新配置（放弃本窗口未保存编辑）")
                .clicked()
            {
                *action = Some(RecallAction::ReloadConfig);
            }
        });
        ui.add_space(6.0);
    }
}

fn hints(ui: &mut egui::Ui, state: &RecallSettingsState) {
    let mut errs: Vec<String> = Vec::new();
    if let Some(e) = &state.server_error {
        errs.push(e.clone());
    }
    if let Some(e) = &state.parse_error {
        errs.push(format!("TOML 解析失败：{e}"));
    }
    if let Some(e) = &state.apply_error {
        errs.push(format!("表单投影失败：{e}"));
    }
    for p in &state.problems {
        errs.push(p.clone());
    }
    if !errs.is_empty() {
        theme::banner(ui, theme::BannerKind::Error, |ui| {
            for line in &errs {
                ui.add(
                    egui::Label::new(egui::RichText::new(line).size(12.5).color(theme::BAD_TEXT))
                        .wrap(),
                );
            }
        });
        ui.add_space(6.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::recall_settings::{RecallGuardForm, UiEnhanceForm};

    #[test]
    fn all_four_wechat_enhance_subpages_render_purely_without_mutation_or_actions() {
        let src = "[recall]\nverified = true\ncall_site_rva = 0x17AAF3A\ntarget_fn_rva = 0x17AAF90\nexpected_call_hex = \"e8 51 00 00 00\"\nnewmsgid_offset = 0x248\nsession_offset = 0x270\nret_value = 1\nxml_ptr_offset = 0x150\nenabled = false\nall_sessions = true\nfilter_session = \"\"\ndry_run = false\nbadge_enabled = true\nbadge_text = \"已防撤回\"\nheartbeat_timeout_ms = 5000\n\n[ui_enhance]\nenabled = true\nshow_seconds = true\nshow_sender_wxid = true\nshow_group_role = true\nshow_sender_name = false\nplacement = \"beside_bubble\"\n";
        for sub in WeChatEnhanceSub::ALL {
            let mut state = RecallSettingsState {
                text: src.to_string(),
                form: RecallGuardForm::from_toml(src).unwrap(),
                enhance_form: UiEnhanceForm::from_toml(src).unwrap(),
                valid: true,
                guard_status: serde_json::json!({
                    "running": true, "enabled": true, "installed": true,
                    "filter_session": "wxid_demo_peer_a", "dry_run": false, "badges_enabled": true
                }),
                enhance_status: serde_json::json!({
                    "running": true, "enabled": true, "phase": "ok",
                    "session": "12345678@chatroom", "is_group": true,
                    "visible_rows": 10, "matched_rows": 9, "drawn_tags": 8,
                    "owner": "wxid_boss_demo", "admin_count": 3
                }),
                ..RecallSettingsState::default()
            };
            let mut cur_sub = sub;
            let before_form = state.form.clone();
            let before_uf = state.enhance_form.clone();
            let before_text = state.text.clone();
            let ctx = egui::Context::default();
            let mut seen = Vec::new();
            let mut action = None;
            for _ in 0..3 {
                seen.clear();
                let out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1000.0, 2000.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        egui::Frame::new().show(ui, |ui| {
                            wechat_enhance_pane_ui(
                                ui,
                                &mut state,
                                &mut cur_sub,
                                &[],
                                Some("wxid_demo_peer_a"),
                                &mut action,
                            );
                        });
                    },
                );
                for cs in &out.shapes {
                    if let egui::epaint::Shape::Text(t) = &cs.shape {
                        seen.push(t.galley.text().to_string());
                    }
                }
                let mut tex = out.textures_delta;
                tex.clear();
            }
            let joined = seen.join("\n");
            for label in ["增强绘制", "防撤回 · 通道1", "防撤回 · 通道2", "留档记录"]
            {
                assert!(
                    joined.contains(label),
                    "顶部二级子页签缺少 {label}:\n{joined}"
                );
            }
            match sub {
                WeChatEnhanceSub::Drawing => {
                    assert!(joined.contains("绘制每条消息的发送具体秒数"), "{joined}");
                    assert!(joined.contains("绘制每个发送者的 wxid"), "{joined}");
                    assert!(joined.contains("群主 / 群管理"), "{joined}");
                    assert!(joined.contains("wxid_demo_sender"), "{joined}");
                }
                WeChatEnhanceSub::Channel1 => {
                    assert!(
                        joined.contains("通道1 · 只读留档（无开关，自动工作）"),
                        "{joined}"
                    );
                }
                WeChatEnhanceSub::Channel2 => {
                    assert!(joined.contains("启用通道2 主动拦截"), "{joined}");
                    assert!(joined.contains("桥接心跳自卸"), "{joined}");
                }
                WeChatEnhanceSub::Records => {
                    assert!(joined.contains("留档记录与来源筛选"), "{joined}");
                }
            }
            assert!(action.is_none(), "纯渲染不得发出动作: {action:?}");
            assert_eq!(state.form, before_form);
            assert_eq!(state.enhance_form, before_uf);
            assert_eq!(state.text, before_text, "纯渲染不得偷改共享 profile TOML");
            assert!(!state.dirty);
        }
    }
}
