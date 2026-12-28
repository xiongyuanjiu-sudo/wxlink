//! 配置窗口第 7 分类「访问控制」右栏视图。
//!
//! 独立于 `bot-config` 的表单/原文/保存栏，直接操作 `AccessControlState` 的 `draft_text`：
//! 所有勾选改动都走 `toml_edit` 原地改键，保住策略文件里的解释性注释。

use eframe::egui;
use wxlink_paths::access::{AccessCapability, AccessPrincipal};

use crate::state::access_control::{AccessAction, AccessControlState, BROKEN_TOML_HINT};
use crate::theme;

fn card(ui: &mut egui::Ui, title: &str, subtitle: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(11, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(theme::section_title(title));
            if !subtitle.is_empty() {
                ui.add(egui::Label::new(theme::caption(subtitle)).wrap());
            }
            ui.add_space(2.0);
            add(ui);
        });
}

fn notice_box(ui: &mut egui::Ui, kind: theme::BannerKind, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(kind.bg())
        .stroke(egui::Stroke::new(1.0, kind.border()))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.visuals_mut().override_text_color = Some(kind.fg());
            add(ui);
        });
}

fn short_principal_label(s: &str) -> &str {
    match AccessPrincipal::parse(s) {
        Some(AccessPrincipal::Cli) => "CLI",
        Some(AccessPrincipal::Mcp) => "MCP/AI",
        Some(AccessPrincipal::Gui) => "GUI",
        Some(AccessPrincipal::Other) => "其它",
        None => s,
    }
}

fn status_pill(ui: &mut egui::Ui, state: &AccessControlState) {
    if state.broken_error.is_some() {
        theme::pill(
            ui,
            "文件损坏（安全模式）",
            theme::BAD_TEXT,
            theme::BAD_BG,
            theme::BAD_BORDER,
        );
    } else if state.saved_policy.enabled {
        theme::pill(ui, "已启用", theme::OK_TEXT, theme::OK_BG, theme::OK_BORDER);
    } else {
        theme::pill(
            ui,
            "未启用（默认不额外拦截）",
            theme::TEXT_SECONDARY,
            theme::BG_SUBTLE,
            theme::BORDER,
        );
    }
}

pub fn access_control_pane_ui(
    ui: &mut egui::Ui,
    state: &mut AccessControlState,
    action: &mut Option<AccessAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 24.0;
        ui.label(theme::section_title("访问控制"));
        status_pill(ui, state);
        if state.dirty {
            theme::pill(
                ui,
                "有未保存更改",
                theme::WARN_TEXT,
                theme::WARN_BG,
                theme::WARN_BORDER,
            );
        }
        if state.loading {
            theme::pill(
                ui,
                "读取中…",
                theme::TEXT_SECONDARY,
                theme::BG_SUBTLE,
                theme::BORDER,
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if theme::small_btn(ui, "重新加载", !state.loading && !state.saving)
                .on_hover_text("重新读取策略文件并刷新最近审计（会放弃当前未保存草稿）")
                .clicked()
            {
                *action = Some(AccessAction::Load);
            }
        });
    });
    ui.add(
        egui::Label::new(theme::caption(
            crate::view::config::FormSection::AccessControl.subtitle(),
        ))
        .wrap(),
    );

    egui::Frame::new()
        .fill(theme::BG_SUBTLE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 18.0;
                ui.label(theme::bold("策略文件", 11.5).color(theme::TEXT_SECONDARY));
                let shown_path = if state.path.is_empty() {
                    "（尚未读取，默认与 bot-config.toml 同目录）".to_string()
                } else {
                    state.path.clone()
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&shown_path)
                            .monospace()
                            .size(11.0)
                            .color(theme::TEXT),
                    )
                    .truncate(),
                )
                .on_hover_text(if state.exists {
                    state.path.clone()
                } else {
                    format!("{}\n（文件尚未创建，首次保存时自动创建）", state.path)
                });
            });
        });

    let footer_h = if state.draft_error.is_some() {
        64.0
    } else {
        36.0
    };
    let max_scroll_h = (ui.available_height() - footer_h - 8.0).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt("access-control-pane-scroll")
        .auto_shrink([false, false])
        .max_height(max_scroll_h)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;

            if let Some(err) = state.broken_error.clone() {
                notice_box(ui, theme::BannerKind::Warn, |ui| {
                    ui.label(
                        theme::bold("策略文件解析失败，engine 当前按安全模式处理", 12.5)
                            .color(theme::WARN_TEXT),
                    );
                    ui.add(
                        egui::Label::new(egui::RichText::new(&err).size(12.0).color(theme::TEXT))
                            .wrap(),
                    );
                    ui.label(theme::caption(
                        "可点下方按钮载入默认模板到草稿后保存，或直接在下方「策略原文」框修复后保存。文件损坏时允许桌面端写入合法新文本完成修复。",
                    ));
                    if theme::small_btn(
                        ui,
                        "载入默认模板覆盖草稿（仍需点保存才落盘）",
                        !state.saving,
                    )
                    .clicked()
                    {
                        state.restore_default_template();
                    }
                });
            }

            if let Some((ok, msg)) = state.status_msg.clone() {
                notice_box(
                    ui,
                    if ok {
                        theme::BannerKind::Ok
                    } else {
                        theme::BannerKind::Error
                    },
                    |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(msg).size(12.0)).wrap());
                    },
                );
            }

            if state.loaded && state.draft_error.is_some() {
                notice_box(ui, theme::BannerKind::Error, |ui| {
                    let hint = if state.draft_text.parse::<toml_edit::DocumentMut>().is_err() {
                        BROKEN_TOML_HINT.to_string()
                    } else {
                        "草稿字段校验未通过，请先在下方原文框修正，或点击恢复默认模板".to_string()
                    };
                    ui.add(egui::Label::new(egui::RichText::new(hint).size(12.0)).wrap());
                    if theme::small_btn(ui, "恢复默认模板", !state.saving).clicked() {
                        state.restore_default_template();
                    }
                });
            }

            basic_switch_card(ui, state);
            subject_caps_card(ui, state);
            self_check_card(ui, state);
            recent_audit_card(ui, state);
            raw_toml_card(ui, state);
        });

    ui.separator();
    footer_ui(ui, state, action);
}

fn basic_switch_card(ui: &mut egui::Ui, state: &mut AccessControlState) {
    let can_edit = state.can_edit_draft();
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(11, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                ui.label(theme::section_title("基本开关"));
                let mut enabled = state.draft_policy.enabled;
                if ui
                    .add_enabled(
                        can_edit,
                        egui::Checkbox::new(&mut enabled, theme::bold("启用访问控制", 12.5)),
                    )
                    .on_hover_text("默认关闭不额外拦截；开启后下方权限表立即生效")
                    .changed()
                {
                    state.set_root_bool("enabled", enabled);
                }
                let mut audit = state.draft_policy.audit_enabled;
                if ui
                    .add_enabled(
                        can_edit,
                        egui::Checkbox::new(&mut audit, theme::bold("记录访问审计", 12.5)),
                    )
                    .on_hover_text("只记元数据与放行结果，不记消息正文和搜索词")
                    .changed()
                {
                    state.set_root_bool("audit_enabled", audit);
                }
            });
            ui.add(
                egui::Label::new(theme::caption(
                    "默认关闭不额外拦截，开启后立即生效；bot 自动回复沿用自身 targets/allow/draft_mode/限流。审计不记正文与搜索词。",
                ))
                .wrap(),
            );
        });
}

fn subject_caps_card(ui: &mut egui::Ui, state: &mut AccessControlState) {
    card(ui, "主体与权限", "", |ui| {
        let mut selected = state.selected_principal;
        let options = [
            (AccessPrincipal::Cli, "本机命令行 CLI"),
            (AccessPrincipal::Mcp, "AI / MCP"),
            (AccessPrincipal::Gui, "桌面界面 GUI"),
            (AccessPrincipal::Other, "其它客户端"),
        ];
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().interact_size.y = 26.0;
            if theme::segmented(ui, &mut selected, &options) {
                state.selected_principal = selected;
            }
            let has_override = AccessCapability::ALL
                .iter()
                .any(|c| state.draft_policy.subject(selected).get(*c).is_some());
            if theme::small_btn(
                ui,
                "恢复默认（清除本主体覆盖）",
                has_override && state.can_edit_draft(),
            )
            .on_hover_text("清除当前主体子表里的 8 个显式布尔键，回到默认规则（保留注释）")
            .clicked()
            {
                state.clear_subject_overrides(selected);
            }
        });
        ui.add_space(2.0);

        let principal = state.selected_principal;
        let can_edit = state.can_edit_draft();
        ui.spacing_mut().item_spacing.y = 2.0;
        for cap in AccessCapability::ALL {
            let explicit = state.draft_policy.subject(principal).get(cap);
            let mut checked =
                explicit.unwrap_or_else(|| state.draft_policy.effective(principal).get(cap));
            let mut new_val = None;
            let eff_now = state.draft_policy.effective(principal).get(cap);
            egui::Frame::new()
                    .fill(theme::BG_SUBTLE)
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(6, 0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.spacing_mut().interact_size.y = 20.0;
                            if ui
                                .add_enabled(
                                    can_edit,
                                    egui::Checkbox::new(
                                        &mut checked,
                                        egui::RichText::new(cap.label_zh())
                                            .size(12.0)
                                            .color(theme::TEXT),
                                    ),
                                )
                                .on_hover_text(cap.description_zh())
                                .changed()
                            {
                                new_val = Some(checked);
                            }
                            ui.label(
                                theme::caption(if explicit.is_some() { "显式" } else { "默认" })
                                    .size(10.5),
                            );
                            if cap == AccessCapability::ChangePolicy {
                                ui.label(
                                    egui::RichText::new("防AI提权")
                                        .size(10.5)
                                        .color(theme::WARN_TEXT),
                                )
                                .on_hover_text(
                                    "MCP / 其它客户端的「改策略」默认关闭，防 AI 自我提权放宽白名单或篡改策略。",
                                );
                            }
                            let status_w = 40.0;
                            let desc_w = (ui.available_width() - status_w - 6.0).max(50.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(desc_w, 20.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            theme::caption(cap.description_zh()).size(10.5),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(cap.description_zh());
                                },
                            );
                            ui.label(
                                egui::RichText::new(if eff_now { "生效中" } else { "已关闭" })
                                    .size(11.0)
                                    .color(if eff_now { theme::OK_TEXT } else { theme::BAD_TEXT }),
                            );
                        });
                    });
            if let Some(v) = new_val {
                state.set_capability(principal, cap, v);
            }
        }
        ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "默认=未显式写出走默认规则，点勾选即显式写值；MCP/其它默认禁改策略，防 AI 自我提权篡改或放宽白名单。",
                    )
                    .size(11.0)
                    .color(theme::WARN_TEXT),
                )
                .wrap(),
            );
    });
}

fn self_check_card(ui: &mut egui::Ui, state: &mut AccessControlState) {
    egui::Frame::new()
        .fill(theme::BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(11, 4))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().interact_size.y = 26.0;
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(theme::section_title("权限自检小工具"));
                let mut cp = state.check_principal;
                egui::ComboBox::from_id_salt("access-check-principal")
                    .selected_text(cp.label_zh())
                    .width(132.0)
                    .show_ui(ui, |ui| {
                        for p in AccessPrincipal::ALL {
                            ui.selectable_value(&mut cp, p, p.label_zh());
                        }
                    });
                if cp != state.check_principal {
                    state.check_principal = cp;
                    state.check_result = None;
                }

                let mut cap = state.check_cap;
                egui::ComboBox::from_id_salt("access-check-cap")
                    .selected_text(cap.label_zh())
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for c in AccessCapability::ALL {
                            ui.selectable_value(&mut cap, c, c.label_zh());
                        }
                    });
                if cap != state.check_cap {
                    state.check_cap = cap;
                    state.check_result = None;
                }

                if theme::small_primary_btn(
                    ui,
                    "测试",
                    state.draft_error.is_none() && !state.saving,
                )
                .on_hover_text("计算当前主体在草稿策略下做这件事是否放行")
                .clicked()
                {
                    state.run_self_check();
                }
                ui.label(theme::caption("按当前草稿本地计算，保存前即可预览效果"));
            });

            if let Some(d) = &state.check_result {
                ui.add_space(4.0);
                if d.allowed {
                    notice_box(ui, theme::BannerKind::Ok, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("放行：{}", d.message)).size(11.5),
                            )
                            .wrap(),
                        );
                    });
                } else {
                    notice_box(ui, theme::BannerKind::Error, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("拒绝（{}）：{}", d.code, d.message))
                                    .size(11.5),
                            )
                            .wrap(),
                        );
                    });
                }
            }
        });
}

fn recent_audit_card(ui: &mut egui::Ui, state: &AccessControlState) {
    card(
        ui,
        "最近访问审计",
        "最近 20 条只读元数据（时间 / 主体 / 能力 / 入口 / 结果 / 目标标识），不含消息正文。",
        |ui| {
            if state.recent.is_empty() {
                ui.label(theme::caption("暂无审计记录"));
                return;
            }
            ui.spacing_mut().item_spacing.y = 2.0;
            egui::ScrollArea::vertical()
                .id_salt("access-audit-recent-list")
                .max_height(82.0)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for e in state.recent.iter().rev().take(20) {
                        let ts_short = e.ts.rsplit_once(' ').map(|(_, t)| t).unwrap_or(&e.ts);
                        let cap_label = AccessCapability::parse(&e.capability)
                            .map(AccessCapability::label_zh)
                            .unwrap_or(e.capability.as_str());
                        egui::Frame::new()
                            .fill(theme::BG_SUBTLE)
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    ui.spacing_mut().interact_size.y = 16.0;
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(ts_short)
                                                .monospace()
                                                .size(11.0)
                                                .color(theme::TEXT_MUTED),
                                        )
                                        .selectable(false),
                                    )
                                    .on_hover_text(&e.ts);
                                    ui.label(
                                        egui::RichText::new(short_principal_label(&e.principal))
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        egui::RichText::new(cap_label)
                                            .size(11.0)
                                            .color(theme::TEXT),
                                    );
                                    ui.label(
                                        egui::RichText::new(&e.entry)
                                            .monospace()
                                            .size(10.5)
                                            .color(theme::TEXT_MUTED),
                                    );
                                    if e.allowed {
                                        ui.label(
                                            egui::RichText::new("放行")
                                                .size(11.0)
                                                .color(theme::OK_TEXT),
                                        );
                                    } else {
                                        ui.label(
                                            egui::RichText::new(format!("拒绝({})", e.code))
                                                .size(11.0)
                                                .color(theme::BAD_TEXT),
                                        );
                                    }
                                    if !e.target.is_empty() {
                                        ui.label(
                                            egui::RichText::new(e.target.as_str())
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    }
                                });
                            });
                    }
                });
        },
    );
}

fn raw_toml_card(ui: &mut egui::Ui, state: &mut AccessControlState) {
    card(ui, "策略原文（高级）", "", |ui| {
        let open_by_default = state.draft_error.is_some() || state.broken_error.is_some();
        egui::CollapsingHeader::new(theme::bold(
            "展开 TOML 原文编辑 / 手动修复（保留注释）",
            12.0,
        ))
        .id_salt("access-policy-raw-toml-collapse")
        .default_open(open_by_default)
        .show(ui, |ui| {
            ui.label(theme::caption(
                "直接编辑 TOML 可修复语法/字段错误或添加注释，与上方勾选框共享同一份草稿。",
            ));
            let mut buf = state.draft_text.clone();
            let resp = ui.add(
                egui::TextEdit::multiline(&mut buf)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(9)
                    .desired_width(f32::INFINITY),
            );
            if resp.changed() {
                state.set_draft_text(buf);
            }
            if theme::small_btn(ui, "恢复默认模板到草稿", !state.saving)
                .on_hover_text("把带 enabled=false 的默认模板填入草稿（不会立即写盘）")
                .clicked()
            {
                state.restore_default_template();
            }
        });
    });
}

fn footer_ui(ui: &mut egui::Ui, state: &mut AccessControlState, action: &mut Option<AccessAction>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().interact_size.y = 28.0;
        let can_save = state.can_save();
        let label = if state.saving {
            "保存中…"
        } else {
            "保存访问控制"
        };
        if theme::primary_button(ui, label, can_save)
            .on_hover_text(if state.draft_error.is_some() {
                "草稿 TOML 有错误，请先修正后再保存"
            } else {
                "把当前草稿写入 access-policy.toml（CAS 防覆盖外部修改，立即热生效）"
            })
            .clicked()
        {
            *action = Some(AccessAction::Save {
                text: state.draft_text.clone(),
                base_rev: if state.rev.trim().is_empty() {
                    None
                } else {
                    Some(state.rev.clone())
                },
                save: true,
            });
        }
        if theme::small_btn(ui, "放弃更改", state.dirty && !state.saving)
            .on_hover_text("放弃未保存草稿，恢复为最近一次读到的磁盘原文")
            .clicked()
        {
            state.discard_changes();
        }
        if theme::small_btn(ui, "仅校验", can_save)
            .on_hover_text("只校验 TOML 语法与字段（save=false），不写盘")
            .clicked()
        {
            *action = Some(AccessAction::Save {
                text: state.draft_text.clone(),
                base_rev: None,
                save: false,
            });
        }
        ui.label(theme::caption(
            "也可由本机 CLI 执行 wxlink access status / wxlink access enable 查看和调整",
        ));
    });

    if let Some(err) = &state.draft_error {
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("草稿错误，暂不能保存：{}", err.replace('\n', "；")))
                    .size(11.0)
                    .color(theme::BAD_TEXT),
            )
            .wrap(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_texts(state: &mut AccessControlState, width: f32) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut action = None;
        let mut texts = Vec::new();
        for _ in 0..2 {
            texts.clear();
            let full = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 780.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        access_control_pane_ui(ui, state, &mut action);
                    });
                },
            );
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    texts.push(t.galley.text().to_string());
                }
            }
            let mut tex = full.textures_delta;
            tex.clear();
        }
        assert!(action.is_none(), "未点击时纯渲染不应产生动作");
        texts
    }

    #[test]
    fn demo_access_pane_renders_key_sections_and_status() {
        let mut state = AccessControlState::default();
        state.fill_demo_fixture();
        let before = state.draft_text.clone();
        for width in [760.0_f32, 520.0_f32] {
            let texts = render_texts(&mut state, width);
            for needle in [
                "访问控制",
                "已启用",
                "启用访问控制",
                "记录访问审计",
                "AI / MCP",
                "读聊天消息",
                "权限自检小工具",
                "最近访问审计",
                "拒绝(access_denied)",
                "保存访问控制",
                "wxid_demo_a",
            ] {
                assert!(
                    texts.iter().any(|t| t.contains(needle)),
                    "宽度 {width} 访问控制页应包含「{needle}」\n实际：{}",
                    texts.join(" | ")
                );
            }
        }
        assert_eq!(state.draft_text, before, "纯渲染不能改草稿");
        assert!(state.status_msg.is_none());
    }

    #[test]
    fn broken_access_pane_shows_repair_banner() {
        let broken = "enabled = [\n";
        let loaded = wxlink_paths::access::LoadedPolicy {
            path: std::path::PathBuf::from("C:/demo/access-policy.toml"),
            exists: true,
            policy: wxlink_paths::access::AccessPolicy::default(),
            broken_error: Some("expected boolean".into()),
            raw_text: broken.into(),
            rev: "rev-broken".into(),
        };
        let mut state = AccessControlState {
            path: "C:/demo/access-policy.toml".into(),
            ..AccessControlState::default()
        };
        state.apply_loaded(&loaded);
        let texts = render_texts(&mut state, 700.0);
        let joined = texts.join("\n");
        assert!(joined.contains("文件损坏（安全模式）"), "{joined}");
        assert!(joined.contains("载入默认模板覆盖草稿"), "{joined}");
        assert!(
            joined.contains("策略文件 TOML 损坏，请先在下方原文框修复"),
            "{joined}"
        );
        assert!(texts.iter().any(|t| t.contains("保存访问控制")));
    }
}
