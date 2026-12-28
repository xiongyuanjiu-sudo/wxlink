//! 顶栏状态灯点击后展开的「引擎与读取控制」浮层窗口。
//!
//! 集中管理：进程/护栏状态、注入设置（常驻开关与加载方式，从配置页迁入并持久化热重载）
//! 以及实时读取方式（默认零注入解密快照 / 实验注入读取二次确认）。
//!
//! 视图保持纯只读（只拿 `&AppState`，返回 `Option<TopAction>`），由 `App::handle_top`
//! 统一修改状态与发送管道请求。

use eframe::egui;

use crate::dto::StatusData;
use crate::state::{AppState, ConnState};
use crate::theme;

use super::topbar::TopAction;

/// 画「引擎与读取控制」面板。关闭时返回 None。
pub fn show(ctx: &egui::Context, state: &AppState) -> Option<TopAction> {
    if !state.engine_panel.open || state.offline_mode {
        return None;
    }
    let mut action = None;
    let mut open = state.engine_panel.open;

    let prev_confirm: bool = ctx.data_mut(|d| {
        d.get_temp(egui::Id::unique("wxlink-engine-panel-prev-confirm"))
            .unwrap_or(false)
    });
    let just_opened_confirm = state.engine_panel.confirm_inject && !prev_confirm;
    ctx.data_mut(|d| {
        d.insert_temp(
            egui::Id::unique("wxlink-engine-panel-prev-confirm"),
            state.engine_panel.confirm_inject,
        )
    });

    let viewport = ctx.input(|i| i.viewport_rect());
    let default_pos = egui::pos2(viewport.right() - 492.0, viewport.top() + 80.0);
    let win_h = (viewport.height() - 120.0).clamp(480.0, 680.0);

    egui::Window::new(theme::bold("引擎与读取控制", 14.0).color(theme::TEXT))
        .id(egui::Id::unique("wxlink-engine-read-panel"))
        .open(&mut open)
        .default_pos(default_pos)
        .fixed_size(egui::vec2(468.0, win_h))
        .collapsible(false)
        .resizable(false)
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
            let connected = state.conn.is_connected();
            let status = state.status_or_default();
            let busy = state.engine_panel.refresh_busy
                || state.engine_panel.mode_busy
                || state.engine_panel.read_test_busy();

            // 固定顶部区：当前读取方式胶囊 + 在线状态 + 最近一次操作提示
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                if status.read.is_inject_experimental() {
                    theme::pill(
                        ui,
                        "注入读取（实验）",
                        theme::WARN_TEXT,
                        theme::WARN_BG,
                        theme::WARN_BORDER,
                    );
                } else {
                    theme::pill(
                        ui,
                        "解密读取（零注入）",
                        theme::OK_TEXT,
                        theme::OK_BG,
                        theme::OK_BORDER,
                    );
                }
                ui.label(theme::caption(if connected {
                    "engine 在线"
                } else {
                    "engine 未连接"
                }));
            });
            if let Some(notice) = &state.engine_panel.last_notice {
                ui.add_space(6.0);
                theme::banner(
                    ui,
                    if notice.ok {
                        theme::BannerKind::Ok
                    } else {
                        theme::BannerKind::Error
                    },
                    |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&notice.text).size(12.0).color(
                                if notice.ok {
                                    theme::OK_TEXT
                                } else {
                                    theme::BAD_TEXT
                                },
                            ))
                            .wrap(),
                        );
                    },
                );
            }
            ui.add_space(8.0);

            egui::ScrollArea::vertical()
                .id_salt("engine-panel-scroll")
                .max_height(ui.available_height())
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                    process_card(
                        ui,
                        state,
                        connected,
                        state.engine_panel.refresh_busy,
                        &mut action,
                    );
                    inject_settings_card(ui, state, status, connected, &mut action);
                    read_mode_card(
                        ui,
                        state,
                        status,
                        connected,
                        busy,
                        just_opened_confirm,
                        &mut action,
                    );
                });
        });

    if !open {
        action = Some(TopAction::ToggleEnginePanel);
    }
    action
}

fn process_card(
    ui: &mut egui::Ui,
    state: &AppState,
    connected: bool,
    refresh_busy: bool,
    action: &mut Option<TopAction>,
) {
    let status = state.status_or_default();
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        ui.label(theme::section_title("进程与服务").color(theme::TEXT));
        ui.add_space(2.0);

        let conn_text = match &state.conn {
            ConnState::Connected { version, .. } => format!(
                "已连接 v{version}（{} 客户端）",
                status
                    .clients
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into())
            ),
            ConnState::Connecting => "连接中…".to_string(),
            ConnState::Failed { reason } => format!("未连接（{reason}）"),
        };
        info_row(ui, "engine", &conn_text, theme::TEXT);

        let w = &status.wechat;
        if w.running {
            let pid_text = w
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "未知".into());
            let ver = if w.version_dir.is_empty() {
                "未知"
            } else {
                w.version_dir.as_str()
            };
            let state_text = if w.responding { "正常" } else { "无响应" };
            info_row(
                ui,
                "微信进程",
                &format!(
                    "PID {pid_text} ({} 进程) · {state_text} · {:.1} MB · {ver}",
                    w.process_count, w.memory_mb
                ),
                if w.responding {
                    theme::TEXT
                } else {
                    theme::BAD_TEXT
                },
            );
        } else {
            info_row(ui, "微信进程", "未检测到 Weixin 进程", theme::BAD_TEXT);
            if let Some(err) = status.wechat_error.as_deref().filter(|s| !s.is_empty()) {
                ui.label(theme::caption(err.to_string()).color(theme::WARN_TEXT));
            }
        }

        let guard = &status.dll_guard;
        // 微信未运行时护栏不实时校验，绝不能拿旧 profile 显示「发送就绪」或因 profile=None 显示绿色「正常」。
        let guard_text = if !w.running {
            format!(
                "未实时校验（微信未运行）{}",
                guard
                    .paused
                    .then_some(guard.code.as_deref())
                    .flatten()
                    .map(|c| format!(" · 上次暂停码 {c}"))
                    .unwrap_or_default()
            )
        } else if guard.paused {
            format!("已暂停（{}）", guard.code.as_deref().unwrap_or("护栏触发"))
        } else if let Some(p) = &guard.profile {
            let ver = if p.version.is_empty() {
                w.version_dir.as_str()
            } else {
                p.version.as_str()
            };
            format!(
                "profile {ver} {} · {}",
                if p.verified { "已验证" } else { "未验证" },
                if p.send_ready {
                    "发送就绪"
                } else {
                    "发送未就绪"
                }
            )
        } else {
            "尚未完成护栏评估".to_string()
        };
        let artifacts = format!(
            "payload {} · inject {}",
            if status.payload.ready { "✓" } else { "✗" },
            if status.injector.ready { "✓" } else { "✗" }
        );
        let guard_color = if !w.running {
            theme::WARN_TEXT
        } else if guard.paused {
            theme::BAD_TEXT
        } else if guard.profile.is_some() && status.payload.ready && status.injector.ready {
            theme::OK_TEXT
        } else {
            theme::WARN_TEXT
        };
        info_row(
            ui,
            "护栏 / 产物",
            &format!("{guard_text}  |  {artifacts}"),
            guard_color,
        );

        if guard.paused && w.running {
            let detail = format!(
                "{}{}",
                guard
                    .reason
                    .as_deref()
                    .unwrap_or("微信 DLL 与已知 profile 不匹配"),
                guard
                    .guidance
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|g| format!("\n建议：{g}"))
                    .unwrap_or_default()
            );
            theme::banner(ui, theme::BannerKind::Warn, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(detail)
                            .size(12.0)
                            .color(theme::WARN_TEXT),
                    )
                    .wrap(),
                );
            });
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            if theme::small_primary_btn(
                ui,
                if refresh_busy {
                    "重读中…"
                } else {
                    "重读进程"
                },
                connected && !refresh_busy && !state.engine_panel.mode_busy,
            )
            .on_hover_text(
                "重新枚举微信进程、刷新版本护栏、清空旧解密快照与会话缓存；自身不注入微信",
            )
            .clicked()
            {
                *action = Some(TopAction::EngineRefresh);
            }
            if theme::small_btn(
                ui,
                "刷新会话",
                connected && !refresh_busy && !state.engine_panel.read_test_busy(),
            )
            .on_hover_text("手动重扫会话列表（绕过缓存）；当前为注入读取时本次查询会走注入后端")
            .clicked()
            {
                *action = Some(TopAction::RefreshSessionsNow);
            }
            if theme::small_btn(ui, "重连 engine", true)
                .on_hover_text("重新连接后台 engine 管道；若已停止会自动重新拉起")
                .clicked()
            {
                *action = Some(TopAction::Reconnect);
            }
            if theme::small_btn(
                ui,
                if state.engine_panel.stop_busy {
                    "停止中…"
                } else {
                    "停止后台"
                },
                connected
                    && !state.engine_panel.stop_busy
                    && !refresh_busy
                    && !state.engine_panel.mode_busy,
            )
            .on_hover_text("通过 shutdown 协议安全退出后台 engine（不强杀、不注入）")
            .clicked()
            {
                *action = Some(TopAction::AskStopEngine);
            }
        });

        if state.engine_panel.confirm_stop {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(theme::WARN_BG)
                .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        theme::bold("确认停止后台 engine？", 12.5).color(theme::WARN_TEXT),
                    );
                    ui.label(
                        theme::caption(
                            "会先卸载常驻 DLL 再正常退出；停止后自动回复与监控暂停，需点「重连 engine」恢复。",
                        )
                        .color(theme::TEXT),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                        if theme::danger_button(
                            ui,
                            if state.engine_panel.stop_busy {
                                "停止中…"
                            } else {
                                "确认停止"
                            },
                            connected && !state.engine_panel.stop_busy,
                        )
                        .clicked()
                        {
                            *action = Some(TopAction::ConfirmStopEngine);
                        }
                        if theme::small_btn(ui, "取消", !state.engine_panel.stop_busy).clicked() {
                            *action = Some(TopAction::CancelStopEngine);
                        }
                    });
                });
        }
    });
}

/// 从配置页迁入的「注入设置」卡片：直接编辑并持久化 `resident` 与 `inject_mode`。
fn inject_settings_card(
    ui: &mut egui::Ui,
    state: &AppState,
    status: &StatusData,
    connected: bool,
    action: &mut Option<TopAction>,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
        ui.horizontal(|ui| {
            ui.label(theme::section_title("注入设置").color(theme::TEXT));
            ui.label(theme::caption("持久化至配置文件 · 保存即热重载"));
        });

        let config_loaded = !state.config.path.is_empty();
        let env_override = status.injector.mode_source == "env";
        let can_edit = connected
            && config_loaded
            && !state.config.saving
            && !state.config.dirty
            && !state.engine_panel.mode_busy;

        if !config_loaded {
            ui.horizontal(|ui| {
                ui.label(theme::caption(if state.config.loading {
                    "正在读取配置…"
                } else {
                    "尚未加载配置，暂不可修改"
                }));
                if theme::small_btn(ui, "加载配置", connected && !state.config.loading).clicked()
                {
                    *action = Some(TopAction::ReloadEngineConfig);
                }
            });
        } else {
            // 复选框以实时运行开关 `status.resident.enabled` 为准：读模式切换只改运行开关不写 bot-config，
            // 若绑 config.form.resident 会出现「框没勾、下面写已开启」的矛盾状态。
            let resident_now = resident_checked_for_view(status, state.config.form.resident);
            let mut resident = resident_now;
            let current_mode = if state
                .config
                .form
                .inject_mode
                .trim()
                .eq_ignore_ascii_case("reflective")
            {
                "reflective"
            } else {
                "standard"
            };

            let res_resp = ui
                .add_enabled(can_edit, egui::Checkbox::new(&mut resident, "启用常驻注入"))
                .on_hover_text(
                    "显示并修改当前实时常驻开关。开启后发送等写入复用同一份 DLL；注入读取模式也要求它保持开启。点击会写入 bot-config 并触发热重载。",
                );
            if res_resp.changed() {
                *action = Some(TopAction::SetInjectConfig {
                    resident,
                    inject_mode: current_mode.to_string(),
                });
            }

            if state.config.form.resident != resident_now {
                ui.label(
                    theme::caption(format!(
                        "配置文件 resident={}，当前运行开关={}（点此勾选可写回配置统一）",
                        on_off_zh(state.config.form.resident),
                        on_off_zh(resident_now),
                    ))
                    .color(theme::WARN_TEXT),
                );
            }

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("注入方式")
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                );
                let mut idx: usize = if current_mode == "reflective" { 1 } else { 0 };
                let changed = ui
                    .add_enabled_ui(can_edit && !env_override, |ui| {
                        theme::segmented(ui, &mut idx, &[(0, "标准加载"), (1, "反射加载")])
                    })
                    .inner;
                if changed {
                    let next_mode = if idx == 1 { "reflective" } else { "standard" };
                    *action = Some(TopAction::SetInjectConfig {
                        resident,
                        inject_mode: next_mode.to_string(),
                    });
                }
            });

            if state.config.dirty {
                ui.label(
                    theme::caption("配置窗口有未保存编辑，请先在「配置」中保存后再改此处。")
                        .color(theme::WARN_TEXT),
                );
            } else if env_override {
                ui.label(
                    theme::caption("已由环境变量 WXLINK_INJECT_MODE 覆盖，配置文件暂不生效。")
                        .color(theme::WARN_TEXT),
                );
            }
        }

        // 状态摘要行：显示实际生效方式、来源与常驻实例状态
        let mut meta_parts: Vec<String> = Vec::new();
        if !status.injector.mode.is_empty() {
            let src = status.injector.source_label();
            if src.is_empty() {
                meta_parts.push(format!("当前：{}", status.injector.mode_label()));
            } else {
                meta_parts.push(format!("当前：{}（{}）", status.injector.mode_label(), src));
            }
        }
        if let Some(r) = &status.resident {
            if status.read.is_snapshot() && !r.enabled {
                meta_parts.push("读消息走零注入快照；常驻未开启".to_string());
            } else if let Some(label) = r.instance_mode_label() {
                meta_parts.push(format!("常驻实例：{label}（{}）", r.state));
            } else {
                meta_parts.push(r.state.clone());
            }
        }
        if !meta_parts.is_empty() {
            ui.label(theme::caption(meta_parts.join(" · ")));
        }
    });
}

fn read_mode_card(
    ui: &mut egui::Ui,
    state: &AppState,
    status: &StatusData,
    connected: bool,
    busy: bool,
    just_opened_confirm: bool,
    action: &mut Option<TopAction>,
) {
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        ui.horizontal(|ui| {
            ui.label(theme::section_title("读取方式").color(theme::TEXT));
            ui.label(theme::caption(
                "运行时生效 · 重启默认解密（WXLINK_READ_BACKEND 除外）",
            ));
        });
        ui.add_space(4.0);

        let snap_selected = status.read.is_snapshot();
        if mode_option(
            ui,
            snap_selected,
            false,
            "解密读取（本地快照）",
            "推荐 · 零注入",
            "复制库与 WAL 离线解密只读查询，不向微信注入。",
            snap_selected,
        )
        .clicked()
            && connected
            && !busy
        {
            *action = Some(TopAction::ReadModeSet {
                mode: "readonly_snapshot".to_string(),
                resident: None,
            });
        }

        ui.add_space(4.0);

        let inject_selected = status.read.is_inject_experimental();
        if mode_option(
            ui,
            inject_selected,
            true,
            "注入读取（常驻 payload）",
            "实验 · 会注入",
            "在微信进程内执行只读 SQL，仅用于对照排查。",
            inject_selected,
        )
        .clicked()
            && connected
            && !busy
            && !inject_selected
        {
            *action = Some(TopAction::AskInjectMode);
        }

        if state.engine_panel.confirm_inject && !inject_selected {
            ui.add_space(4.0);
            let confirm_frame = egui::Frame::new()
                .fill(theme::WARN_BG)
                .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        theme::bold("确认启用注入读取？下次读取将注入 DLL。", 12.5)
                            .color(theme::WARN_TEXT),
                    );
                    let with_resident = state.engine_panel.enable_resident_with_inject;
                    if theme::small_btn(
                        ui,
                        if with_resident {
                            "常驻开关：同时开启"
                        } else {
                            "常驻开关：保持现状"
                        },
                        true,
                    )
                    .clicked()
                    {
                        *action = Some(TopAction::ToggleInjectResidentFlag);
                    }
                    let resident_flag_now = status
                        .read
                        .resident_enabled
                        .or(status.resident.as_ref().map(|r| r.enabled))
                        .unwrap_or(false);
                    let mut can_confirm = connected && !state.engine_panel.mode_busy;
                    if !status.wechat.running {
                        can_confirm = false;
                        ui.label(
                            theme::caption("当前未检测到微信进程：请先启动并登录微信后再开启注入读取。")
                                .color(theme::WARN_TEXT),
                        );
                    } else if !with_resident && !resident_flag_now {
                        can_confirm = false;
                        ui.label(
                            theme::caption("当前常驻未开启，选「保持现状」切过去无法读取；请改为「常驻开关：同时开启」。")
                                .color(theme::WARN_TEXT),
                        );
                    }
                    if status.watch.running || status.bot.running {
                        ui.label(
                            theme::caption("提示：当前监控或自动回复正在运行，切换后其后台查询也会走注入后端。")
                                .color(theme::WARN_TEXT),
                        );
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                        if theme::danger_button(
                            ui,
                            if state.engine_panel.mode_busy {
                                "切换中…"
                            } else {
                                "确认启用"
                            },
                            can_confirm,
                        )
                        .clicked()
                        {
                            *action = Some(TopAction::ReadModeSet {
                                mode: "resident_payload".to_string(),
                                resident: inject_resident_param(with_resident),
                            });
                        }
                        if theme::small_btn(ui, "取消", true).clicked() {
                            *action = Some(TopAction::CancelInjectMode);
                        }
                    });
                });
            if just_opened_confirm {
                ui.scroll_to_rect(confirm_frame.response.rect, Some(egui::Align::Min));
            }
        }

        if inject_selected {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(theme::WARN_BG)
                .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::bold("注入读取实验已激活", 12.5).color(theme::WARN_TEXT));
                    if let Some(stats) = status.read.stats.as_ref() {
                        let n = |k: &str| {
                            stats
                                .get(k)
                                .and_then(|v| v.as_u64())
                                .map(theme::format_count)
                                .unwrap_or_else(|| "-".into())
                        };
                        ui.label(
                            egui::RichText::new(format!(
                                "请求 {} · 成功 {} · 失败 {} · 注入 {} · 复用 {} · {} ms",
                                n("requests"),
                                n("succeeded"),
                                n("failed"),
                                n("injections"),
                                n("warm_reuses"),
                                n("last_ms"),
                            ))
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT),
                        );
                    }
                    ui.add_space(4.0);
                    let test_btn_label = if state.engine_panel.read_test_busy() {
                        "测试读取中…"
                    } else {
                        "执行一次读取测试（会注入）"
                    };
                    if theme::danger_button(
                        ui,
                        test_btn_label,
                        connected && !busy && status.wechat.running,
                    )
                    .on_hover_text(if !status.wechat.running {
                        "当前未检测到微信进程，请先启动并登录微信后再测试"
                    } else {
                        "主动发起一次会话/消息读取测试，结果直接显示在面板顶部"
                    })
                    .clicked()
                    {
                        *action = Some(TopAction::ReadOnceNow);
                    }
                });
        }
    });
}

fn mode_option(
    ui: &mut egui::Ui,
    selected: bool,
    warn: bool,
    title: &str,
    badge: &str,
    desc: &str,
    currently_active: bool,
) -> egui::Response {
    let opt_id = ui.next_auto_id();
    let (fill, stroke) = if selected && warn {
        (theme::WARN_BG, theme::WARN)
    } else if selected {
        (theme::ACCENT_BG, theme::ACCENT)
    } else {
        (theme::BG_SURFACE, theme::BORDER)
    };
    let inner = egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(9.0)
        .inner_margin(egui::Margin::symmetric(11, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                let c = r.center();
                ui.painter().circle_stroke(
                    c,
                    5.5,
                    egui::Stroke::new(
                        1.5,
                        if selected {
                            if warn {
                                theme::WARN_TEXT
                            } else {
                                theme::ACCENT_TEXT
                            }
                        } else {
                            theme::TEXT_MUTED
                        },
                    ),
                );
                if selected {
                    ui.painter().circle_filled(
                        c,
                        3.0,
                        if warn {
                            theme::WARN_TEXT
                        } else {
                            theme::ACCENT_TEXT
                        },
                    );
                }
                ui.label(theme::bold(title, 13.0).color(theme::TEXT));
                if warn {
                    theme::pill(
                        ui,
                        badge,
                        theme::WARN_TEXT,
                        theme::WARN_BG,
                        theme::WARN_BORDER,
                    );
                } else {
                    theme::pill(ui, badge, theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER);
                }
                if currently_active && !selected {
                    ui.label(theme::caption("当前"));
                }
            });
            ui.label(
                egui::RichText::new(desc)
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
        });
    let resp = ui.interact(inner.response.rect, opt_id, egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn resident_checked_for_view(status: &StatusData, cfg_resident: bool) -> bool {
    status
        .resident
        .as_ref()
        .map(|r| r.enabled)
        .unwrap_or(cfg_resident)
}

fn inject_resident_param(with_resident: bool) -> Option<bool> {
    if with_resident {
        Some(true)
    } else {
        // 「保持现状」必须传 None：传 Some(false) 会把已开的常驻开关关掉，后端随后拒绝一切注入读取查询。
        None
    }
}

fn on_off_zh(v: bool) -> &'static str {
    if v {
        "开"
    } else {
        "关"
    }
}

fn info_row(ui: &mut egui::Ui, label: &str, value: &str, value_color: egui::Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
        theme::fixed_cell(
            ui,
            egui::vec2(72.0, 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(
                    egui::RichText::new(label)
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                );
            },
        );
        ui.add(egui::Label::new(egui::RichText::new(value).size(12.0).color(value_color)).wrap());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{InjectorStatus, ReadStatus, ResidentStatus, StatusData, WechatStatus};
    use serde_json::json;

    pub(super) fn panel_state() -> AppState {
        let mut st = AppState {
            conn: ConnState::Connected {
                version: "0.1.0".into(),
                proto: 1,
            },
            engine_panel: crate::state::EnginePanelState {
                open: true,
                ..Default::default()
            },
            status: Some(StatusData {
                wechat: WechatStatus {
                    running: true,
                    pid: Some(26884),
                    responding: true,
                    threads: 123,
                    memory_mb: 871.3,
                    process_count: 5,
                    version_dir: "4.2.1.57".into(),
                },
                read: ReadStatus {
                    mode: "readonly_snapshot".into(),
                    injects: false,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        st.config.path = "C:/WxLink/config/bot-config.toml".into();
        st.config.text = "targets = []\n".into();
        st
    }

    pub(super) fn rendered_panel_texts(state: &AppState) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut out = Vec::new();
        for _ in 0..3 {
            out.clear();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            };
            let full = ctx.run_ui(raw, |ui| {
                show(ui.ctx(), state);
            });
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    out.push(t.galley.text().to_string());
                }
            }
            let mut tex = full.textures_delta;
            tex.clear();
        }
        out
    }

    #[test]
    fn panel_draws_compact_sections_and_merged_inject_settings() {
        let st = panel_state();
        let texts = rendered_panel_texts(&st).join("\n");
        for needle in [
            "引擎与读取控制",
            "进程与服务",
            "注入设置",
            "启用常驻注入",
            "标准加载",
            "反射加载",
            "重读进程",
            "刷新会话",
            "PID 26884 (5 进程) · 正常 · 871.3 MB · 4.2.1.57",
            "解密读取（本地快照）",
            "注入读取（常驻 payload）",
        ] {
            assert!(
                texts.contains(needle),
                "面板缺少「{needle}」。实际文本：{texts}"
            );
        }
        assert!(!texts.contains("确认启用"));
    }

    #[test]
    fn confirm_inject_area_only_drawn_after_asking() {
        let mut st = panel_state();
        st.engine_panel.confirm_inject = true;
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(texts.contains("确认启用注入读取？"), "实际：{texts}");
        assert!(texts.contains("确认启用"));
    }

    #[test]
    fn inject_active_panel_shows_warning_and_stats_and_test_button() {
        let mut st = panel_state();
        if let Some(s) = st.status.as_mut() {
            s.read.mode = "payload_resident_experimental".into();
            s.read.injects = true;
            s.read.stats = Some(json!({
                "requests": 12, "succeeded": 10, "failed": 2,
                "injections": 3, "warm_reuses": 9, "last_ms": 48
            }));
        }
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(texts.contains("注入读取实验已激活"), "实际：{texts}");
        assert!(texts.contains("执行一次读取测试（会注入）"));
        assert!(texts.contains("请求 12 · 成功 10 · 失败 2 · 注入 3 · 复用 9 · 48 ms"));
    }

    #[test]
    fn inject_settings_show_env_override_and_instance_mode() {
        let mut st = panel_state();
        if let Some(s) = st.status.as_mut() {
            s.injector = InjectorStatus {
                path: "C:/inject.exe".into(),
                ready: true,
                mode: "reflective".into(),
                mode_source: "env".into(),
            };
            s.resident = Some(ResidentStatus {
                enabled: true,
                alive: true,
                instance_mode: Some("reflective".into()),
                state: "常驻中".into(),
            });
        }
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(
            texts.contains("环境变量 WXLINK_INJECT_MODE 覆盖"),
            "{texts}"
        );
        assert!(texts.contains("常驻实例：反射加载"), "{texts}");
        assert!(
            texts.contains("反射加载（环境变量 WXLINK_INJECT_MODE）"),
            "{texts}"
        );
    }

    #[test]
    fn stop_engine_button_and_confirm_area_only_drawn_after_asking() {
        let mut st = panel_state();
        let base = rendered_panel_texts(&st).join("\n");
        assert!(base.contains("停止后台"), "面板应有停止按钮: {base}");
        assert!(!base.contains("确认停止后台 engine？"));

        st.engine_panel.confirm_stop = true;
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(texts.contains("确认停止后台 engine？"), "实际：{texts}");
        assert!(texts.contains("确认停止"));
    }
}

#[cfg(test)]
mod panel_truthfulness_tests {
    use super::tests::{panel_state, rendered_panel_texts};
    use super::*;
    use crate::dto::ResidentStatus;

    #[test]
    fn resident_param_and_runtime_checkbox_helpers_are_truthful() {
        assert_eq!(inject_resident_param(true), Some(true));
        assert_eq!(inject_resident_param(false), None);
        let st = StatusData {
            resident: Some(ResidentStatus {
                enabled: true,
                alive: false,
                instance_mode: None,
                state: "已开启，当前未加载".into(),
            }),
            ..Default::default()
        };
        assert!(resident_checked_for_view(&st, false));
        let st_none = StatusData {
            resident: None,
            ..Default::default()
        };
        assert!(!resident_checked_for_view(&st_none, false));
        assert!(resident_checked_for_view(&st_none, true));
    }

    #[test]
    fn resident_mismatch_shows_explicit_hint_instead_of_fake_unchecked_state() {
        let mut st = panel_state();
        st.config.form.resident = false;
        if let Some(s) = st.status.as_mut() {
            s.resident = Some(ResidentStatus {
                enabled: true,
                alive: false,
                instance_mode: None,
                state: "已开启，当前未加载（下次操作按需注入）".into(),
            });
        }
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(
            texts.contains("配置文件 resident=关，当前运行开关=开"),
            "{texts}"
        );
        assert!(texts.contains("已开启，当前未加载"), "{texts}");
    }

    #[test]
    fn guard_text_never_claims_send_ready_when_wechat_not_running() {
        let mut st = panel_state();
        if let Some(s) = st.status.as_mut() {
            s.wechat.running = false;
            s.wechat.process_count = 0;
            s.dll_guard.profile = Some(crate::dto::GuardProfile {
                version: "4.2.1.57".into(),
                verified: true,
                send_ready: true,
            });
        }
        st.engine_panel.confirm_inject = true;
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(texts.contains("未实时校验（微信未运行）"), "{texts}");
        assert!(
            !texts.contains("发送就绪"),
            "微信没开不能显示发送就绪: {texts}"
        );
        assert!(
            texts.contains("请先启动并登录微信后再开启注入读取"),
            "{texts}"
        );
    }

    #[test]
    fn snapshot_mode_summary_does_not_say_single_inject_per_read() {
        let mut st = panel_state();
        if let Some(s) = st.status.as_mut() {
            s.resident = Some(ResidentStatus {
                enabled: false,
                alive: false,
                instance_mode: None,
                state: "单次注入：每次操作注入一次".into(),
            });
        }
        let texts = rendered_panel_texts(&st).join("\n");
        assert!(texts.contains("读消息走零注入快照；常驻未开启"), "{texts}");
        assert!(!texts.contains("单次注入：每次操作注入一次"), "{texts}");
    }
}
