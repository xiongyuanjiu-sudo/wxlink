//! 离线备份与解析页面：控制解析范围、查看统一档案库、导入外部聊天记录。

use eframe::egui;
use wxlink_catalog::{AttachmentMode, SyncMode};

use crate::state::{AppPage, CatalogState};
use crate::theme;

#[derive(Debug, Clone, PartialEq)]
pub enum CatalogAction {
    Refresh,
    Discover,
    SaveRule,
    RunIngest,
    LoadRule(usize),
    DeleteRule(i64),
    SelectConversation(Option<i64>),
    ApplyFilter,
    Import,
    PreviewAttachment(i64),
    OpenAttachment(i64),
    ClosePreview,
    ExportSite,
    PreviewOrphans,
    ApplyOrphans,
    DismissOrphans,
    BackupMedia,
    PreviewPrune,
    ApplyPrune,
    DismissPrune,
}

/// 主导航页签（嵌入合并后的窗口顶栏，不再单独占一行）。
///
/// 原先页签栏右侧常驻的「实时数据来自 engine · 点击上方状态灯…」等说明文字已移到页签自身的
/// 悬停提示里 —— 页签名字本身已经自解释，旁边再挂一整句灰色说明既挤又吵。
pub fn nav_tabs(ui: &mut egui::Ui, state: &CatalogState, offline: bool) -> Option<AppPage> {
    let mut clicked = None;
    let pages: &[AppPage] = if offline {
        &[AppPage::Records, AppPage::Backup, AppPage::Browse]
    } else {
        &[
            AppPage::Live,
            AppPage::Backup,
            AppPage::Records,
            AppPage::Browse,
        ]
    };
    for page in pages {
        let selected = state.page == *page;
        // 离线页签全名「聊天档案 / 导入」较宽，窄窗时自动收成「聊天档案」
        let label = if offline && *page == AppPage::Records && ui.available_width() > 150.0 {
            "聊天档案 / 导入"
        } else {
            page.label()
        };
        let hint = match page {
            AppPage::Live => "实时会话：数据来自 engine（默认零注入读取）",
            AppPage::Backup => "数据与备份：本地数据库备份与恢复",
            AppPage::Records => "聊天档案：本地离线档案库（只读写本地档案文件，不碰微信进程）",
            AppPage::Browse => {
                "数据浏览：通讯录/好友、朋友圈、收藏夹与群成员（实时零注入快照或本地备份仓库）"
            }
        };
        if nav_tab(ui, label, selected).on_hover_text(hint).clicked() {
            clicked = Some(*page);
        }
    }
    clicked
}

/// 顶栏内嵌胶囊页签：选中项浅绿底深绿粗体字，未选中透明底（hover 浅灰）。
fn nav_tab(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let font = if selected {
        theme::bold_font(13.0)
    } else {
        egui::FontId::proportional(13.0)
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font,
        if selected {
            theme::ACCENT_TEXT
        } else {
            theme::TEXT_SECONDARY
        },
    );
    let w = galley.size().x + 24.0;
    let h = 28.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if !selected {
            ui.painter().rect_filled(rect, 7.0, theme::BG_SUBTLE);
        }
    }
    if selected {
        ui.painter().rect_filled(rect, 7.0, theme::ACCENT_BG);
    }
    let fg = if selected {
        theme::ACCENT_TEXT
    } else if resp.hovered() {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };
    ui.painter().text(
        egui::pos2(rect.center().x, rect.center().y),
        egui::Align2::CENTER_CENTER,
        label,
        if selected {
            theme::bold_font(13.0)
        } else {
            egui::FontId::proportional(13.0)
        },
        fg,
    );
    resp
}

pub fn backup_page(ui: &mut egui::Ui, state: &mut CatalogState) -> Option<CatalogAction> {
    let mut action = None;
    const LW: f32 = 112.0;

    egui::ScrollArea::vertical()
        .id_salt("catalog-backup-page")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 卡片之间固定 12px 间距（清零纵向 item_spacing，避免和 add_space 叠加忽大忽小）
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);

            // ── 顶部概览指标条（档案库统计做成四格指标，不再埋在页底一行小字里）──
            if let Some(stats) = &state.stats {
                theme::card(ui, |ui| {
                    ui.label(theme::caption("档案库统计"));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(12.0, 0.0);
                        let w = (ui.available_width() / 4.0).max(90.0);
                        stat_cell(ui, w, &theme::format_count(stats.sources as u64), "数据来源（个）");
                        stat_cell(
                            ui,
                            w,
                            &theme::format_count(stats.conversations as u64),
                            "会话总数（个）",
                        );
                        stat_cell(
                            ui,
                            w,
                            &theme::format_count(stats.messages as u64),
                            "消息总数（条）",
                        );
                        stat_cell(
                            ui,
                            w,
                            &theme::format_count(stats.attachments as u64),
                            &format!(
                                "归档附件 · {}",
                                human_bytes(stats.attachment_bytes.max(0) as u64)
                            ),
                        );
                    });
                });
                ui.add_space(12.0);
            }

            // ── 卡片 1：数据源与档案库 ──
            theme::card(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                ui.horizontal(|ui| {
                    ui.label(theme::page_title("数据源与档案库"));
                    if state.busy {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new("后台处理中…")
                                    .size(12.5)
                                    .color(theme::WARN_TEXT),
                            );
                        });
                    }
                });
                ui.add(
                    egui::Label::new(theme::caption(
                        "原始备份负责保底；这里控制“解析哪些会话 / 哪些时间 / 哪些类型”进入档案库。",
                    ))
                    .wrap(),
                );

                theme::field_row(ui, "档案库文件", LW, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.db_path)
                            .desired_width(f32::INFINITY)
                            .hint_text("…\\WxLink\\catalog\\catalog.sqlite"),
                    );
                });
                theme::field_row(ui, "备份仓库", LW, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.vault_path)
                            .desired_width(f32::INFINITY)
                            .hint_text("wxlink dbbackup --out 指定的目录"),
                    );
                });
                theme::field_row(ui, "原账号目录", LW, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.account_dir)
                            .desired_width(f32::INFINITY)
                            .hint_text(
                                "用于媒体备份与附件复制：填到含 msg 的账号目录，如 …\\xwechat_files\\wxid_xxx",
                            ),
                    );
                });

                theme::field_row(ui, "", LW, |ui| {
                    if theme::primary_button(ui, "打开/刷新档案库", !state.busy).clicked() {
                        action = Some(CatalogAction::Refresh);
                    }
                    if ui
                        .add_enabled(!state.busy, egui::Button::new("扫描聊天列表"))
                        .on_hover_text("从备份仓库的明文快照读取会话列表，不解密、不修改原始备份")
                        .clicked()
                    {
                        action = Some(CatalogAction::Discover);
                    }
                });

                if !state.status.is_empty() {
                    ui.label(theme::caption(&state.status));
                }
                if let Some(err) = &state.error {
                    theme::banner(ui, theme::BannerKind::Error, |ui| {
                        ui.label(egui::RichText::new(format!("错误：{err}")).size(12.5));
                    });
                }
                if !state.last_report.is_empty() {
                    theme::banner(ui, theme::BannerKind::Ok, |ui| {
                        ui.label(egui::RichText::new(&state.last_report).size(12.5));
                    });
                }
            });
            ui.add_space(12.0);

            // ── 卡片 2：解析范围 ──
            theme::card(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                ui.label(theme::section_title("解析范围"));

                theme::field_row(ui, "规则名", LW, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.rule_name).desired_width(240.0),
                    );
                    ui.checkbox(&mut state.auto_run, "允许 wxlink catalog auto 自动执行");
                });

                if state.chats.is_empty() {
                    theme::field_row(ui, "会话", LW, |ui| {
                        ui.label(theme::caption("还没有聊天列表。先点“扫描聊天列表”。"));
                    });
                } else {
                    let selected_label = format!("会话（已选 {}）", state.selected_chats.len());
                    theme::field_row(ui, &selected_label, LW, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.chat_filter)
                                .hint_text("筛选名称 / wxid")
                                .desired_width(200.0),
                        );
                        if ui.button("全选当前").clicked() {
                            let f = state.chat_filter.trim().to_lowercase();
                            for chat in &state.chats {
                                if chat_matches_lower(chat, &f) {
                                    state.selected_chats.insert(chat.chat_wxid.clone());
                                }
                            }
                        }
                        if ui.button("全不选").clicked() {
                            state.selected_chats.clear();
                        }
                    });

                    let filter = state.chat_filter.to_lowercase();
                    let filter_trimmed = filter.trim();
                    let matched: Vec<usize> = state
                        .chats
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| chat_matches_lower(c, filter_trimmed))
                        .map(|(i, _)| i)
                        .collect();

                    // 内容列子 ui：浅底列表框 auto_shrink([false, true]) 垂直自适应高度，
                    // 修复「只有 3 个会话也硬占 170px 高度留出一大片空白」的问题。
                    let chats = &state.chats;
                    let selected_chats = &mut state.selected_chats;
                    ui.horizontal(|ui| {
                        ui.add_space(LW + 8.0);
                        let inner_w = (ui.available_width()).max(120.0);
                        theme::fixed_cell(
                            ui,
                            egui::vec2(inner_w, 10.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                theme::subtle_box(ui, |ui| {
                                    // show_rows 在入口就读取外层 spacing.y 算行步长，必须与闭包内一致先设为 4.0。
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    let row_height = ui.spacing().interact_size.y;
                                    egui::ScrollArea::vertical()
                                        .id_salt("catalog-chat-picker")
                                        .max_height(180.0)
                                        .auto_shrink([false, true])
                                        .show_rows(
                                            ui,
                                            row_height,
                                            matched.len(),
                                            |ui, row_range| {
                                                ui.spacing_mut().item_spacing.y = 4.0;
                                                for &idx in &matched[row_range] {
                                                    let chat = &chats[idx];
                                                    draw_chat_picker_row(
                                                        ui,
                                                        chat,
                                                        selected_chats,
                                                    );
                                                }
                                            },
                                        );
                                });
                            },
                        );
                    });
                }

                theme::field_row(ui, "时间", LW, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.days)
                            .hint_text("留空=全部，填 30=最近30天")
                            .desired_width(176.0),
                    );
                    for days in ["7", "30", "90", "365"] {
                        let label = format!("近{days}天");
                        if theme::chip(ui, &label, state.days.trim() == days, true).clicked() {
                            state.days = days.into();
                        }
                    }
                    if theme::chip(ui, "全部时间", state.days.trim().is_empty(), true).clicked() {
                        state.days.clear();
                    }
                });

                theme::field_row(ui, "消息类型", LW, |ui| {
                    ui.label(theme::caption("不勾 = 全部；勾选则只解析这些类型"));
                });
                let kinds = state.kind_choices();
                ui.horizontal(|ui| {
                    ui.add_space(LW + 8.0);
                    let grid_w = (ui.available_width()).max(120.0);
                    theme::fixed_cell(
                        ui,
                        egui::vec2(grid_w, 10.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            let cols = (ui.available_width() / 118.0).floor().clamp(3.0, 7.0) as usize;
                            let col_w = (ui.available_width() / cols as f32).floor();
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 6.0);
                            for chunk in kinds.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    for kind in chunk {
                                        theme::fixed_cell(
                                            ui,
                                            egui::vec2(col_w, 26.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let mut checked = state.kinds.contains(kind);
                                                if ui.checkbox(&mut checked, kind).changed() {
                                                    if checked {
                                                        state.kinds.insert(kind.clone());
                                                    } else {
                                                        state.kinds.remove(kind);
                                                    }
                                                }
                                            },
                                        );
                                    }
                                });
                            }
                        },
                    );
                });

                theme::field_row(ui, "附件", LW, |ui| {
                    ui.radio_value(
                        &mut state.attachments,
                        AttachmentMode::None,
                        "不处理（只解析消息）",
                    );
                    ui.radio_value(
                        &mut state.attachments,
                        AttachmentMode::Locate,
                        "只定位原文件",
                    );
                    ui.radio_value(
                        &mut state.attachments,
                        AttachmentMode::Copy,
                        "复制进档案库",
                    );
                });
                theme::field_hint(
                    ui,
                    LW,
                    "复制进档案库会把定位到的原始附件按 SHA-256 存到 catalog 同级的 attachments/；未下载的附件只记录状态。",
                );

                theme::field_row(ui, "入库方式", LW, |ui| {
                    ui.radio_value(&mut state.rule_mode, SyncMode::Merge, "合并（默认：只加/更新，不删旧记录）");
                    ui.radio_value(&mut state.rule_mode, SyncMode::Replace, "重建所选会话（替换选中会话现有记录）");
                });
                theme::field_hint(
                    ui,
                    LW,
                    "合并模式下多条规则互不覆盖；重建只影响所选会话且本次匹配为 0 时仍保留原记录。自动执行规则（auto）永远增量合并。",
                );

                theme::field_row(ui, "", LW, |ui| {
                    if ui
                        .add_enabled(!state.busy, egui::Button::new("保存解析规则"))
                        .clicked()
                    {
                        action = Some(CatalogAction::SaveRule);
                    }
                    if theme::primary_button(ui, "按当前范围解析入库", !state.busy).clicked() {
                        action = Some(CatalogAction::RunIngest);
                    }
                });

                if !state.rules.is_empty() {
                    ui.separator();
                    ui.label(theme::bold("已保存规则", 13.5).color(theme::TEXT));
                    let rules = state.rules.clone();
                    for (idx, rule) in rules.iter().enumerate() {
                        theme::subtle_box(ui, |ui| {
                            ui.horizontal(|ui| {
                                let text_w = (ui.available_width() - 116.0).max(120.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(text_w, 26.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let chat_note = match &rule.chats {
                                            None => "全部会话".to_string(),
                                            Some(v) => format!("{} 个会话", v.len()),
                                        };
                                        let kind_note = if rule.kinds.is_empty() {
                                            "全部类型".to_string()
                                        } else {
                                            rule.kinds.join(",")
                                        };
                                        let summary = format!(
                                            "{} · 最近{}天 · {} · 附件 {} · 自动 {}",
                                            chat_note,
                                            rule.days
                                                .map(|d| d.to_string())
                                                .unwrap_or_else(|| "全部".into()),
                                            kind_note,
                                            rule.attachments.as_str(),
                                            if rule.auto_run { "开" } else { "关" }
                                        );
                                        ui.label(theme::bold(&rule.name, 12.5).color(theme::TEXT));
                                        ui.add(
                                            egui::Label::new(theme::caption(summary)).truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if let Some(id) = rule.id {
                                            if theme::small_btn(ui, "删除", true).clicked() {
                                                action = Some(CatalogAction::DeleteRule(id));
                                            }
                                        }
                                        if theme::small_btn(ui, "载入", true).clicked() {
                                            action = Some(CatalogAction::LoadRule(idx));
                                        }
                                    },
                                );
                            });
                        });
                    }
                }
            });
            ui.add_space(12.0);

            // ── 卡片 3：附件文件保全与旧备份清理 ──
            theme::card(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(theme::section_title("附件文件保全与旧备份清理（纯文件操作）"));
                ui.add(
                    egui::Label::new(theme::caption(
                        "需先在上面填写“原账号目录”。这里把 msg/attach、msg/file、msg/video 的附件原文件按内容寻址备份到「备份仓库/media/」，微信以后清理缓存也不丢已备份内容。",
                    ))
                    .wrap(),
                );

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().interact_size.y = 28.0;
                    ui.spacing_mut().item_spacing = egui::vec2(10.0, 8.0);
                    ui.label(
                        egui::RichText::new("单文件上限 MiB（0=不限）")
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add(egui::TextEdit::singleline(&mut state.media_max_mib).desired_width(68.0));
                    if ui
                        .add_enabled(!state.busy, egui::Button::new("备份附件文件到媒体仓库"))
                        .on_hover_text("按 SHA-256 内容寻址复制附件原文件；未变文件按指纹直接跳过，与数据库备份共用同一把运行锁")
                        .clicked()
                    {
                        action = Some(CatalogAction::BackupMedia);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().interact_size.y = 28.0;
                    ui.spacing_mut().item_spacing = egui::vec2(10.0, 8.0);
                    ui.label(
                        egui::RichText::new("保留库版本")
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add(egui::TextEdit::singleline(&mut state.prune_keep_db).desired_width(48.0));
                    ui.label(
                        egui::RichText::new("媒体版本")
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.prune_keep_media).desired_width(48.0),
                    );
                    ui.label(
                        egui::RichText::new("最小年龄(小时)")
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.prune_min_age_hours).desired_width(56.0),
                    );
                    if ui
                        .add_enabled(!state.busy, egui::Button::new("预览可清理的旧备份"))
                        .on_hover_text("只读计算并列出会被裁掉的历史条目和待删未引用对象；不修改任何文件")
                        .clicked()
                    {
                        action = Some(CatalogAction::PreviewPrune);
                    }
                });

                if let Some(p) = &state.prune_preview {
                    egui::Frame::new()
                        .fill(theme::WARN_BG)
                        .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.label(
                                theme::bold(
                                    format!(
                                        "清理预览：将移除历史条目 {} 条，待删未引用对象文件 {} 个（预计释放 {}）",
                                        p.report.history_entries_to_remove,
                                        p.report.object_files_to_delete,
                                        human_bytes(p.report.candidate_bytes)
                                    ),
                                    12.5,
                                )
                                .color(theme::WARN_TEXT),
                            );
                            for item in p.report.items.iter().take(8) {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "· {}（{}）",
                                        item.object_path,
                                        human_bytes(item.size)
                                    ))
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            }
                            if p.report.items.len() > 8 {
                                ui.label(theme::caption(format!(
                                    "… 另有 {} 个文件（完整清单可用 CLI dbbackup prune --json 查看）",
                                    p.report.items.len() - 8
                                )));
                            }
                            ui.horizontal(|ui| {
                                if theme::danger_button(
                                    ui,
                                    "确认按上述参数清理旧备份",
                                    !state.busy && state.prune_preview_matches(),
                                )
                                .on_hover_text("执行时重新拿共享锁并重算清单，绝不删除仍被引用的对象")
                                .clicked()
                                {
                                    action = Some(CatalogAction::ApplyPrune);
                                }
                                if ui.button("关闭预览").clicked() {
                                    action = Some(CatalogAction::DismissPrune);
                                }
                            });
                            if !state.prune_preview_matches() {
                                ui.label(
                                    egui::RichText::new(
                                        "备份仓库路径或保留参数已修改，请重新点“预览可清理的旧备份”后再确认。",
                                    )
                                    .size(12.0)
                                    .color(theme::WARN_TEXT),
                                );
                            }
                        });
                }
            });
        });
    action
}

fn stat_cell(ui: &mut egui::Ui, w: f32, value: &str, label: &str) {
    theme::fixed_cell(
        ui,
        egui::vec2(w, 56.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(theme::bold(value, 21.0).color(theme::ACCENT_TEXT));
            ui.label(theme::caption(label));
        },
    );
}

/// 调用方已完成 `trim().to_lowercase()`（或 `to_lowercase()` 后取 `trim()`），内部只做一次小写比较。
fn chat_matches_lower(chat: &wxlink_catalog::ChatInfo, filter_trimmed_lower: &str) -> bool {
    filter_trimmed_lower.is_empty()
        || chat
            .display_name
            .to_lowercase()
            .contains(filter_trimmed_lower)
        || chat.chat_wxid.to_lowercase().contains(filter_trimmed_lower)
}

/// 会话选择器的一行：固定由 `ui.horizontal` 承载，行高恒等于 `interact_size.y`。
fn draw_chat_picker_row(
    ui: &mut egui::Ui,
    chat: &wxlink_catalog::ChatInfo,
    selected_chats: &mut std::collections::BTreeSet<String>,
) -> f32 {
    let mut checked = selected_chats.contains(&chat.chat_wxid);
    let row = ui.horizontal(|ui| {
        // 虚拟滚动要求行高恒定：Truncate 让超长名称单行截断而不折行、不横向撑大 content_size。
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        let name = egui::RichText::new(&chat.display_name)
            .size(13.0)
            .color(theme::TEXT);
        if ui.checkbox(&mut checked, name).changed() {
            if checked {
                selected_chats.insert(chat.chat_wxid.clone());
            } else {
                selected_chats.remove(&chat.chat_wxid);
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // right_to_left 里先 add 的在最右：给滚动条侧留出空隙
            ui.add_space(6.0);
            ui.label(theme::caption(format!(
                "{} · {} 条",
                chat.chat_type,
                theme::format_count(chat.message_count)
            )));
        });
    });
    row.response.rect.height()
}

pub fn records_page(
    ui: &mut egui::Ui,
    state: &mut CatalogState,
    offline: bool,
) -> Option<CatalogAction> {
    let mut action = None;
    const LW: f32 = 100.0;

    // ── 顶部工具卡：标题统计、档案库路径、V2 密钥与站点发布收纳在一张卡里 ──
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 30.0;
            let heading = if offline {
                "聊天档案（纯离线）"
            } else {
                "聊天档案"
            };
            ui.label(theme::page_title(heading));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if theme::small_btn(ui, "打开/刷新", !state.busy).clicked() {
                    action = Some(CatalogAction::Refresh);
                }
                if state.busy {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("后台处理中…")
                            .size(12.0)
                            .color(theme::WARN_TEXT),
                    );
                }
                if let Some(stats) = &state.stats {
                    let chips = [
                        format!("{} 个会话", theme::format_count(stats.conversations as u64)),
                        format!("{} 条消息", theme::format_count(stats.messages as u64)),
                        format!("{} 个附件", theme::format_count(stats.attachments as u64)),
                    ];
                    for text in &chips {
                        theme::pill(
                            ui,
                            text,
                            theme::TEXT_SECONDARY,
                            theme::BG_SUBTLE,
                            theme::BORDER,
                        );
                    }
                }
            });
        });

        if let Some(err) = &state.error {
            ui.label(
                egui::RichText::new(format!("错误：{err}"))
                    .size(12.0)
                    .color(theme::BAD_TEXT),
            );
        } else if !state.status.is_empty() {
            ui.add(egui::Label::new(theme::caption(&state.status)).wrap());
        }
        if !state.last_report.is_empty() {
            ui.label(
                egui::RichText::new(&state.last_report)
                    .size(11.5)
                    .color(theme::OK_TEXT),
            );
        }

        theme::field_row(ui, "档案库文件", LW, |ui| {
            ui.spacing_mut().interact_size.y = 28.0;
            let edit_w = (ui.available_width() - 96.0).max(120.0);
            ui.add(
                egui::TextEdit::singleline(&mut state.db_path)
                    .hint_text("<数据目录>/catalog/catalog.sqlite")
                    .desired_width(edit_w),
            );
            if ui
                .add_enabled(!state.busy, egui::Button::new("打开/新建"))
                .on_hover_text("打开已有档案库；路径不存在时新建一个空档案库（只写所选路径）")
                .clicked()
            {
                action = Some(CatalogAction::Refresh);
            }
        });

        ui.label(
            egui::RichText::new("离线附件与发布")
                .size(12.0)
                .color(theme::TEXT_SECONDARY),
        );
        theme::field_row(ui, "V2 图片密钥", LW, |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.media_key.0)
                    .password(true)
                    .hint_text("可留空；16 字符或 32 位 hex")
                    .desired_width(210.0),
            );
            ui.label(theme::caption("只用于本次预览/导出，不保存、不写日志"));
        });
        theme::field_row(ui, "只读静态站点", LW, |ui| {
            ui.spacing_mut().interact_size.y = 28.0;
            let edit_w = (ui.available_width() - 196.0).max(120.0);
            ui.add(
                egui::TextEdit::singleline(&mut state.site_out)
                    .hint_text("输出到一个全新的目录")
                    .desired_width(edit_w),
            );
            if ui
                .add_enabled(
                    !state.busy && !state.db_path.trim().is_empty(),
                    egui::Button::new("生成站点"),
                )
                .on_hover_text("把当前档案库导出为浏览器可直接打开的只读站点；不覆盖已有目录")
                .clicked()
            {
                action = Some(CatalogAction::ExportSite);
            }
            if ui
                .button("预览无主附件")
                .on_hover_text("列出没有任何消息引用的附件记录和文件，不修改任何内容")
                .clicked()
            {
                action = Some(CatalogAction::PreviewOrphans);
            }
        });
        theme::field_hint(ui, LW, "生成后用浏览器打开目录里的 index.html；页面不联网");

        if let Some(gc) = &state.gc_preview {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(theme::WARN_BG)
                .stroke(egui::Stroke::new(1.0, theme::WARN_BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        theme::bold(
                            format!(
                                "无主附件预览（尚未修改）：{} 个，共 {} 字节",
                                gc.candidates,
                                human_bytes(gc.total_bytes)
                            ),
                            12.5,
                        )
                        .color(theme::WARN_TEXT),
                    );
                    for item in gc.items.iter().take(5) {
                        ui.label(theme::caption(format!(
                            "· {}（{} 字节）",
                            item.original_name, item.size
                        )));
                    }
                    ui.horizontal(|ui| {
                        if theme::danger_button(
                            ui,
                            "确认清理无主附件",
                            !state.busy && gc.candidates > 0,
                        )
                        .on_hover_text(
                            "执行时再次核对消息引用，只删仍为零引用且位于本库 attachments/ 下的文件",
                        )
                        .clicked()
                        {
                            action = Some(CatalogAction::ApplyOrphans);
                        }
                        if theme::small_btn(ui, "关闭", true).clicked() {
                            action = Some(CatalogAction::DismissOrphans);
                        }
                    });
                });
        }
    });
    ui.add_space(10.0);

    // ── 主体：左会话列表面板 + 右筛选导入卡与消息流 ──
    let available = ui.available_size();
    let left_w = 256.0_f32.min((available.x * 0.34).max(196.0));
    let right_width = (available.x - left_w - 12.0).max(300.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(12.0, 0.0);

        ui.allocate_ui_with_layout(
            egui::vec2(left_w, available.y),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::Frame::new()
                    .fill(theme::BG_SURFACE)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(10, 10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height((available.y - 22.0).max(120.0));
                        ui.label(theme::section_title("会话列表"));
                        ui.add_space(4.0);
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
                        // “全部会话”行高 34px 与普通会话行 54px 不同，放在滚动区上方固定，
                        // 下面用统一 54+4 步长虚拟化会话行，长列表不再每帧排版上千行。
                        let all_label = format!("全部会话（{}）", state.conversations.len());
                        let all_resp = conv_row(
                            ui,
                            &all_label,
                            None,
                            state.selected_conversation.is_none(),
                        );
                        if all_resp.clicked() {
                            action = Some(CatalogAction::SelectConversation(None));
                        }
                        egui::ScrollArea::vertical()
                            .id_salt("catalog-conversations")
                            .auto_shrink([false, false])
                            .show_rows(ui, 54.0, state.conversations.len(), |ui, range| {
                                ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
                                for idx in range {
                                    let conv = &state.conversations[idx];
                                    let selected = state.selected_conversation == Some(conv.id);
                                    let count_note = format!("{} 条", theme::format_count(conv.message_count as u64));
                                    let sub = format!(
                                        "{} · {}",
                                        conv.source_label,
                                        if conv.last_time_text.is_empty() {
                                            "—"
                                        } else {
                                            &conv.last_time_text
                                        }
                                    );
                                    // 悬停文案要分配字符串，只在真正悬停时构造，避免每帧给全部可见行分配。
                                    let mut resp = conv_row(
                                        ui,
                                        &conv.display_name,
                                        Some((&count_note, &sub)),
                                        selected,
                                    );
                                    if resp.hovered() {
                                        resp = resp.on_hover_text(format!(
                                            "{} · {}\n{}",
                                            conv.chat_wxid, conv.source_kind, conv.last_time_text
                                        ));
                                    }
                                    if resp.clicked() {
                                        action = Some(CatalogAction::SelectConversation(Some(conv.id)));
                                    }
                                }
                            });
                    });
            },
        );

        ui.allocate_ui_with_layout(
            egui::vec2(right_width, available.y),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(right_width);
                // 顶部筛选 + 常驻导入卡
                theme::card(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    theme::field_row(ui, "搜索", 56.0, |ui| {
                        ui.spacing_mut().interact_size.y = 28.0;
                        let edit_w = (ui.available_width() - 196.0).max(120.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut state.search)
                                .hint_text("正文 / 引用 / 发送人 / 会话名")
                                .desired_width(edit_w),
                        );
                        ui.label(egui::RichText::new("最近").size(12.5).color(theme::TEXT_SECONDARY));
                        ui.add(
                            egui::TextEdit::singleline(&mut state.view_days)
                                .hint_text("全部")
                                .desired_width(52.0),
                        );
                        ui.label(egui::RichText::new("天").size(12.5).color(theme::TEXT_SECONDARY));
                        if ui.button("查询").clicked() {
                            action = Some(CatalogAction::ApplyFilter);
                        }
                    });

                    ui.horizontal(|ui| {
                        theme::fixed_cell(
                            ui,
                            egui::vec2(56.0, 26.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    egui::RichText::new("类型")
                                        .size(12.5)
                                        .color(theme::TEXT_SECONDARY),
                                );
                            },
                        );
                        ui.vertical(|ui| {
                            let kinds = state.kind_choices();
                            let cols = (ui.available_width() / 104.0).floor().clamp(3.0, 7.0) as usize;
                            let col_w = (ui.available_width() / cols as f32).floor();
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
                            for chunk in kinds.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    for kind in chunk {
                                        theme::fixed_cell(
                                            ui,
                                            egui::vec2(col_w, 24.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let mut checked = state.view_kinds.contains(kind);
                                                if ui
                                                    .checkbox(
                                                        &mut checked,
                                                        egui::RichText::new(kind).size(12.0),
                                                    )
                                                    .changed()
                                                {
                                                    if checked {
                                                        state.view_kinds.insert(kind.clone());
                                                    } else {
                                                        state.view_kinds.remove(kind);
                                                    }
                                                }
                                            },
                                        );
                                    }
                                });
                            }
                        });
                    });
                    theme::field_hint(ui, 56.0, &state.view_note);

                    ui.separator();

                    // 导入入口常驻一行（M21 设计要求保留首屏可见，不收进折叠）
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().interact_size.y = 28.0;
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                        ui.label(theme::bold("导入记录", 13.0).color(theme::TEXT));
                        let path_w = (ui.available_width() - 210.0).clamp(160.0, 300.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut state.import_path)
                                .hint_text("JSON / CSV / .db / .html 文件路径")
                                .desired_width(path_w),
                        );
                        egui::ComboBox::from_id_salt("catalog-import-format")
                            .selected_text(&state.import_format)
                            .width(70.0)
                            .show_ui(ui, |ui| {
                                for fmt in ["auto", "json", "csv", "wxlink"] {
                                    ui.selectable_value(&mut state.import_format, fmt.to_string(), fmt);
                                }
                            });
                        if theme::primary_button(ui, "导入", !state.busy).clicked() {
                            action = Some(CatalogAction::Import);
                        }
                        let mode_note = if state.import_mode == SyncMode::Merge {
                            "默认合并，不删旧"
                        } else {
                            "当前：重建此来源"
                        };
                        ui.label(theme::caption(mode_note));
                    });
                    egui::CollapsingHeader::new("导入选项（指定会话名 / 合并或重建）")
                        .id_salt("catalog-import-options")
                        .default_open(false)
                        .show(ui, |ui| {
                            theme::field_row(ui, "会话名", 64.0, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.import_conversation)
                                        .hint_text("外部文件没有会话名时使用")
                                        .desired_width(240.0),
                                );
                            });
                            theme::field_row(ui, "导入方式", 64.0, |ui| {
                                ui.radio_value(
                                    &mut state.import_mode,
                                    SyncMode::Merge,
                                    "合并（默认：保留已有旧记录）",
                                );
                                ui.radio_value(
                                    &mut state.import_mode,
                                    SyncMode::Replace,
                                    "重建此来源（替换同源旧记录）",
                                );
                            });
                        });
                });
                ui.add_space(10.0);

                // 消息卡片流：每张卡片强制撑满整列宽度，左右边缘严格对齐
                egui::ScrollArea::vertical()
                    .id_salt("catalog-messages")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 8.0);
                        if let Some(preview) = &state.preview {
                            theme::card(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 8.0;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        theme::bold(format!("图片预览：{}", preview.title), 13.0)
                                            .color(theme::TEXT),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::small_btn(ui, "关闭预览", true).clicked() {
                                                action = Some(CatalogAction::ClosePreview);
                                            }
                                        },
                                    );
                                });
                                if !preview.info.is_empty() {
                                    ui.label(theme::caption(&preview.info));
                                }
                                if let Some(err) = &preview.error {
                                    ui.label(egui::RichText::new(err).color(theme::BAD_TEXT));
                                }
                                if let Some(texture) = &preview.texture {
                                    let original = texture.size_vec2();
                                    if original.x > 0.0 && original.y > 0.0 {
                                        let max_w = (ui.available_width() - 16.0).clamp(160.0, 560.0);
                                        let scale =
                                            (max_w / original.x).min(320.0 / original.y).min(1.0);
                                        egui::Frame::new()
                                            .fill(theme::BG_SUBTLE)
                                            .stroke(egui::Stroke::new(1.0, theme::BORDER))
                                            .corner_radius(6.0)
                                            .inner_margin(egui::Margin::same(4))
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Image::new(
                                                        egui::load::SizedTexture::from_handle(
                                                            texture,
                                                        ),
                                                    )
                                                    .fit_to_exact_size(original * scale),
                                                );
                                            });
                                    }
                                }
                            });
                        }
                        if state.messages.is_empty() {
                            theme::subtle_box(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    ui.add_space(10.0);
                                    ui.label(
                                        theme::caption(
                                            "没有匹配的消息。先在“数据与备份”里解析，或导入外部聊天记录。",
                                        ),
                                    );
                                    ui.add_space(10.0);
                                });
                            });
                        }
                        for msg in &state.messages {
                            theme::card(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                                    theme::pill(
                                        ui,
                                        &msg.source_label,
                                        theme::ACCENT_TEXT,
                                        theme::ACCENT_BG,
                                        theme::ACCENT_BORDER,
                                    );
                                    ui.label(
                                        egui::RichText::new(&msg.time_text)
                                            .monospace()
                                            .size(11.5)
                                            .color(theme::TEXT_MUTED),
                                    );
                                    ui.label(
                                        theme::bold(
                                            if msg.sender_display.is_empty() {
                                                "未知发送者"
                                            } else {
                                                &msg.sender_display
                                            },
                                            13.0,
                                        )
                                        .color(theme::TEXT),
                                    );
                                    ui.label(theme::caption(format!("· {}", msg.kind)));
                                    if !msg.media_status.is_empty() {
                                        ui.label(theme::caption(format!(
                                            "· 附件状态: {}",
                                            msg.media_status
                                        )));
                                    }
                                });
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&msg.text)
                                            .size(13.5)
                                            .color(theme::TEXT),
                                    )
                                    .wrap(),
                                );
                                if !msg.quote_text.is_empty() {
                                    egui::Frame::new()
                                        .fill(theme::BG_SUBTLE)
                                        .corner_radius(5.0)
                                        .inner_margin(egui::Margin::symmetric(9, 5))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            let r = ui.min_rect();
                                            ui.painter().rect_filled(
                                                egui::Rect::from_min_size(
                                                    egui::pos2(r.left(), r.top() + 2.0),
                                                    egui::vec2(3.0, (r.height() - 4.0).max(4.0)),
                                                ),
                                                1.5,
                                                theme::ACCENT,
                                            );
                                            ui.add(
                                                egui::Label::new(theme::caption(format!(
                                                    "引用：{}",
                                                    msg.quote_text
                                                )))
                                                .wrap(),
                                            );
                                        });
                                }
                                if let Some(att) = &msg.attachment {
                                    theme::subtle_box(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 6.0;
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "附件已归档：{}（{}，{}）",
                                                att.original_name,
                                                att.mime,
                                                human_bytes(att.size)
                                            ))
                                            .size(12.0)
                                            .color(theme::OK_TEXT),
                                        );
                                        let is_dat = att.ext.eq_ignore_ascii_case("dat")
                                            || att
                                                .original_name
                                                .get(att.original_name.len().saturating_sub(4)..)
                                                .is_some_and(|s| s.eq_ignore_ascii_case(".dat"));
                                        let is_image =
                                            att.mime
                                                .get(..6)
                                                .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
                                                || is_dat;
                                        ui.horizontal_wrapped(|ui| {
                                            if is_image
                                                && theme::small_btn(ui, "离线预览图片", true)
                                                    .clicked()
                                            {
                                                action =
                                                    Some(CatalogAction::PreviewAttachment(msg.id));
                                            }
                                            if !is_dat && theme::small_btn(ui, "打开原文件", true).clicked()
                                            {
                                                action = Some(CatalogAction::OpenAttachment(msg.id));
                                            }
                                            if is_dat {
                                                ui.label(theme::caption(
                                                    "密文原件不直接外发；V2 缺密钥时在页首临时填写",
                                                ));
                                            }
                                        });
                                    });
                                }
                            });
                        }
                    });
            },
        );
    });
    action
}

/// 档案库会话列表的一行（单行或「标题 + 右上条数 + 副标题」三要素紧凑排版）。
fn conv_row(
    ui: &mut egui::Ui,
    title: &str,
    extra: Option<(&str, &str)>,
    selected: bool,
) -> egui::Response {
    let h = if extra.is_some() { 54.0 } else { 34.0 };
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let card = rect.shrink2(egui::vec2(1.0, 1.0));
    if selected {
        ui.painter().rect_filled(card, 7.0, theme::ACCENT_SOFT);
    } else if resp.hovered() {
        ui.painter().rect_filled(card, 7.0, theme::BG_HOVER);
    }

    let tx = card.left() + 9.0;
    let tr = card.right() - 9.0;
    let fg = if selected {
        theme::ACCENT_TEXT
    } else {
        theme::TEXT
    };
    let title_font = if selected {
        theme::bold_font(13.0)
    } else {
        egui::FontId::proportional(13.0)
    };

    if let Some((right_text, sub)) = extra {
        let sub_font = egui::FontId::proportional(11.0);
        let right_w = ui
            .painter()
            .layout_no_wrap(right_text.to_owned(), sub_font.clone(), theme::TEXT_MUTED)
            .size()
            .x;
        let name = theme::truncate_text(
            ui.painter(),
            title,
            title_font.clone(),
            (tr - right_w - 8.0 - tx).max(30.0),
        );
        ui.painter().text(
            egui::pos2(tx, card.top() + 7.0),
            egui::Align2::LEFT_TOP,
            name,
            title_font,
            fg,
        );
        ui.painter().text(
            egui::pos2(tr, card.top() + 9.0),
            egui::Align2::RIGHT_TOP,
            right_text,
            sub_font.clone(),
            theme::TEXT_MUTED,
        );
        let sub_shown = theme::truncate_text(ui.painter(), sub, sub_font.clone(), tr - tx);
        ui.painter().text(
            egui::pos2(tx, card.top() + 29.0),
            egui::Align2::LEFT_TOP,
            sub_shown,
            sub_font,
            theme::TEXT_MUTED,
        );
    } else {
        let name = theme::truncate_text(ui.painter(), title, title_font.clone(), tr - tx);
        ui.painter().text(
            egui::pos2(tx, card.center().y - 9.0),
            egui::Align2::LEFT_TOP,
            name,
            title_font,
            fg,
        );
    }
    resp
}

fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if n < 1024 {
        format!("{n} B")
    } else if (n as f64) < MIB {
        format!("{:.1} KiB", n as f64 / KIB)
    } else if (n as f64) < GIB {
        format!("{:.1} MiB", n as f64 / MIB)
    } else {
        format!("{:.2} GiB", n as f64 / GIB)
    }
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::hint::black_box;
    use std::time::{Duration, Instant};
    use wxlink_catalog::ChatInfo;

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

    fn ref_chat_matches(chat: &ChatInfo, filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        filter.is_empty()
            || chat.display_name.to_lowercase().contains(&filter)
            || chat.chat_wxid.to_lowercase().contains(&filter)
    }

    fn synth_chat(rng: &mut XorShift64, i: usize) -> ChatInfo {
        let pieces = [
            "中文", "好友", "abc", "ABC", "wxid_", "room", "İ", "I", "Σ", "σ", "ß", "ẞ", "ß", "群",
            "🙂", " ", "name",
        ];
        let mut display_name = String::new();
        let parts = 1 + rng.gen_index(6);
        for _ in 0..parts {
            display_name.push_str(pieces[rng.gen_index(pieces.len())]);
        }
        if i.is_multiple_of(17) {
            display_name.push_str("StraßeİΣ");
        }
        let wxid_mid = pieces[rng.gen_index(pieces.len())];
        ChatInfo {
            chat_wxid: format!("wxid_{i}_{wxid_mid}{}", rng.gen_index(23)),
            display_name,
            chat_type: if i.is_multiple_of(3) {
                "群聊".into()
            } else {
                "私聊".into()
            },
            message_count: rng.next_u64() % 100_000,
            first_time: 1_700_000_000,
            last_time: 1_731_200_000,
            table_name: format!("Msg_{i}"),
        }
    }

    #[test]
    fn chat_matches_lower_50k_pairs_and_index_sequence_equal() {
        let mut rng = XorShift64(0xA11C_E001_5EED_1234);
        let chats: Vec<ChatInfo> = (0..250).map(|i| synth_chat(&mut rng, i)).collect();

        let edge_filters = [
            "", " ", "\t\n", "İ", "i", "I", "ß", "ẞ", "SS", "ss", "Σ", "σ", "ς", "Straße", "中文",
        ];
        let mut filters: Vec<String> = Vec::with_capacity(200);
        for i in 0..200 {
            let f = match i % 4 {
                0 => format!(
                    " {}{}{} ",
                    pieces_filter(&mut rng),
                    if i % 8 == 0 { "İ" } else { "" },
                    pieces_filter(&mut rng)
                ),
                1 => {
                    let c = &chats[rng.gen_index(chats.len())];
                    let chars: Vec<char> = c.display_name.chars().collect();
                    let start = if chars.is_empty() {
                        0
                    } else {
                        rng.gen_index(chars.len())
                    };
                    let len = 1 + rng.gen_index(4);
                    format!(
                        "  {} ",
                        chars.iter().skip(start).take(len).collect::<String>()
                    )
                }
                2 => edge_filters[i % edge_filters.len()].to_owned(),
                _ => pieces_filter(&mut rng),
            };
            filters.push(f);
        }

        let mut total_pairs = 0usize;
        for chat_filter in &filters {
            // 新列表路径：先 to_lowercase 再取 trim。
            let filter = chat_filter.to_lowercase();
            let filter_trimmed = filter.trim();
            let matched: Vec<usize> = chats
                .iter()
                .enumerate()
                .filter(|(_, c)| chat_matches_lower(c, filter_trimmed))
                .map(|(i, _)| i)
                .collect();

            // 旧列表路径：先 to_lowercase 交给旧 chat_matches（内部再 trim + to_lowercase）后深拷贝。
            let old_vec: Vec<ChatInfo> = chats
                .iter()
                .filter(|c| ref_chat_matches(c, &filter))
                .cloned()
                .collect();

            let new_wxids: Vec<&str> = matched
                .iter()
                .map(|&i| chats[i].chat_wxid.as_str())
                .collect();
            let old_wxids: Vec<&str> = old_vec.iter().map(|c| c.chat_wxid.as_str()).collect();
            assert_eq!(
                new_wxids, old_wxids,
                "matched 下标映射的 wxid 顺序必须与旧深拷贝一致"
            );
            assert!(
                matched.windows(2).all(|w| w[0] < w[1]),
                "matched 下标严格升序"
            );

            // 「全选当前」按钮路径对拍。
            let f_sel = chat_filter.trim().to_lowercase();
            let old_sel: BTreeSet<String> = chats
                .iter()
                .filter(|c| ref_chat_matches(c, chat_filter))
                .map(|c| c.chat_wxid.clone())
                .collect();
            let new_sel: BTreeSet<String> = chats
                .iter()
                .filter(|c| chat_matches_lower(c, &f_sel))
                .map(|c| c.chat_wxid.clone())
                .collect();
            assert_eq!(new_sel, old_sel, "全选当前选中集合必须与旧逻辑一致");

            for chat in &chats {
                let expected = ref_chat_matches(chat, chat_filter);
                assert_eq!(
                    chat_matches_lower(chat, filter_trimmed),
                    expected,
                    "chat_matches_lower 与参考不等: display={:?} wxid={} filter={:?}",
                    chat.display_name,
                    chat.chat_wxid,
                    chat_filter
                );
                assert_eq!(
                    chat_matches_lower(chat, &f_sel),
                    ref_chat_matches(chat, &f_sel)
                );
                total_pairs += 1;
            }
        }
        assert_eq!(total_pairs, 50_000);
    }

    fn pieces_filter(rng: &mut XorShift64) -> String {
        let pool = ["中", "文", "a", "A", "İ", "Σ", "ß", "wxid", "群", " ", "i"];
        let n = rng.gen_index(4);
        let mut s = String::new();
        for _ in 0..n {
            s.push_str(pool[rng.gen_index(pool.len())]);
        }
        s
    }

    fn run_picker_frame(
        ctx: &egui::Context,
        virtualized: bool,
        chats: &[ChatInfo],
        matched: &[usize],
        selected: &mut BTreeSet<String>,
        scroll_offset: Option<f32>,
        interact_y: f32,
    ) -> (egui::Vec2, Vec<f32>) {
        let fixed = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(520.0, 260.0));
        let raw = egui::RawInput {
            screen_rect: Some(fixed),
            ..Default::default()
        };
        let mut size = egui::Vec2::ZERO;
        let mut heights = Vec::new();
        let full = ctx.run_ui(raw, |ui| {
            ui.scope_builder(egui::UiBuilder::new().max_rect(fixed), |ui| {
                if interact_y > 0.0 {
                    ui.spacing_mut().interact_size.y = interact_y;
                }
                if virtualized {
                    ui.spacing_mut().item_spacing.y = 4.0;
                }
                let mut sa = egui::ScrollArea::vertical()
                    .id_salt(if virtualized {
                        "perf-test-picker-new"
                    } else {
                        "perf-test-picker-old"
                    })
                    .max_height(180.0)
                    .auto_shrink([false, true]);
                if let Some(off) = scroll_offset {
                    sa = sa.vertical_scroll_offset(off);
                }
                let out = if virtualized {
                    let row_height = ui.spacing().interact_size.y;
                    sa.show_rows(ui, row_height, matched.len(), |ui, row_range| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for &idx in &matched[row_range] {
                            heights.push(draw_chat_picker_row(ui, &chats[idx], selected));
                        }
                    })
                } else {
                    sa.show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for &idx in matched {
                            heights.push(draw_chat_picker_row(ui, &chats[idx], selected));
                        }
                    })
                };
                size = out.content_size;
            });
        });
        full.drop_without_applying_deltas();
        (size, heights)
    }

    #[test]
    fn chat_picker_show_rows_fixed_height_content_size_and_stability() {
        let mut rng = XorShift64(0xBEEF_1234_5678_9ABC);
        let chats: Vec<ChatInfo> = (0..500)
            .map(|i| {
                let unit = ["会话", "abc", "中文", "İ", "Σ", "ß", "🙂", "x"][i % 8];
                let reps = 1 + (i * 7) % 90;
                let display_name = format!("{i:03}-{unit}").repeat(reps / 2 + 1);
                let mut c = synth_chat(&mut rng, i);
                c.display_name = display_name;
                c
            })
            .collect();
        let full_indices: Vec<usize> = (0..chats.len()).collect();
        let subset_indices: Vec<usize> = (0..chats.len()).filter(|i| i % 3 != 1).collect();

        for interact_y in [0.0_f32, 28.0] {
            for (tag, indices) in [("全量", &full_indices), ("非连续子集", &subset_indices)]
            {
                let ctx_old = egui::Context::default();
                let ctx_new = egui::Context::default();
                let mut sel_old = BTreeSet::new();
                let mut sel_new = BTreeSet::new();

                let (old_size, old_heights) = run_picker_frame(
                    &ctx_old,
                    false,
                    &chats,
                    indices,
                    &mut sel_old,
                    None,
                    interact_y,
                );
                assert_eq!(old_heights.len(), indices.len());
                let ref_h = old_heights[0];
                for h in &old_heights {
                    assert_eq!(
                        h.to_bits(),
                        ref_h.to_bits(),
                        "{tag} 参考列表 500 行高必须严格相等"
                    );
                }

                let mut prev_y: Option<f32> = None;
                for frame in 0..30 {
                    let (new_size, new_heights) = run_picker_frame(
                        &ctx_new,
                        true,
                        &chats,
                        indices,
                        &mut sel_new,
                        None,
                        interact_y,
                    );
                    assert!(
                        !new_heights.is_empty() && new_heights.len() < indices.len(),
                        "{tag} show_rows 必须只渲染可见行而非全量 {} 行（实际渲染 {} 行）",
                        indices.len(),
                        new_heights.len()
                    );
                    for h in &new_heights {
                        assert_eq!(
                            h.to_bits(),
                            ref_h.to_bits(),
                            "{tag} 第 {frame} 帧虚拟行高与参考行高不一致"
                        );
                    }
                    // 虚拟化只布局可见行，content_size.x 取决于当前可见行的最宽项；总高度 y 必须与旧布局一致。
                    assert!(
                        (new_size.y - old_size.y).abs() <= 1e-4,
                        "{tag} content_size.y 不一致: 旧 {old_size:?} 新 {new_size:?}"
                    );
                    if let Some(prev) = prev_y {
                        assert!(
                            new_size.y <= prev + 1e-4,
                            "{tag} content_size.y 逐帧增长: 上一帧 {prev} 当前 {}",
                            new_size.y
                        );
                    }
                    prev_y = Some(new_size.y);
                }

                for off in [240.0_f32, 1_200.0, 50_000.0] {
                    let mut so = BTreeSet::new();
                    let mut sn = BTreeSet::new();
                    let (os, _) = run_picker_frame(
                        &ctx_old,
                        false,
                        &chats,
                        indices,
                        &mut so,
                        Some(off),
                        interact_y,
                    );
                    let (ns, nh) = run_picker_frame(
                        &ctx_new,
                        true,
                        &chats,
                        indices,
                        &mut sn,
                        Some(off),
                        interact_y,
                    );
                    assert!(!nh.is_empty());
                    for h in &nh {
                        assert_eq!(h.to_bits(), ref_h.to_bits());
                    }
                    assert!(
                        (ns.y - os.y).abs() <= 1e-4,
                        "{tag} 滚动 offset={off} 时 content_size.y 不等: 旧 {os:?} 新 {ns:?}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_chat_picker_2000_chats_clone_vs_index_and_frames() {
        let mut rng = XorShift64(0x7777_8888_9999_0000);
        let chats: Vec<ChatInfo> = (0..2_000)
            .map(|i| {
                let mut c = synth_chat(&mut rng, i);
                c.display_name = format!("测试联系人 {i:04} 号朋友");
                c.chat_wxid = format!("wxid_bench_{i:05}");
                c.message_count = 100 + i as u64 * 3;
                c
            })
            .collect();
        let chat_filter = String::new();

        let run_old = |chats: &[ChatInfo], chat_filter: &str| -> u64 {
            let filter = black_box(chat_filter).to_lowercase();
            let cloned: Vec<ChatInfo> = chats
                .iter()
                .filter(|c| ref_chat_matches(c, &filter))
                .cloned()
                .collect();
            let mut acc = 0u64;
            for chat in &cloned {
                acc = acc
                    .wrapping_add(chat.message_count)
                    .wrapping_add(black_box(chat.chat_wxid.len() as u64));
            }
            black_box(acc)
        };
        let run_new = |chats: &[ChatInfo], chat_filter: &str| -> u64 {
            let filter = black_box(chat_filter).to_lowercase();
            let filter_trimmed = filter.trim();
            let matched: Vec<usize> = chats
                .iter()
                .enumerate()
                .filter(|(_, c)| chat_matches_lower(c, filter_trimmed))
                .map(|(i, _)| i)
                .collect();
            let mut acc = 0u64;
            for &idx in &matched {
                let chat = &chats[idx];
                acc = acc
                    .wrapping_add(chat.message_count)
                    .wrapping_add(black_box(chat.chat_wxid.len() as u64));
            }
            black_box(acc)
        };

        assert_eq!(
            run_old(&chats, &chat_filter),
            run_new(&chats, &chat_filter),
            "空筛选下新旧下标路径必须命中完全相同的会话集合"
        );

        for _ in 0..30 {
            black_box(run_old(&chats, &chat_filter));
            black_box(run_new(&chats, &chat_filter));
        }

        let mut old_total = Duration::ZERO;
        let mut new_total = Duration::ZERO;
        for round in 0..3 {
            let t_old = Instant::now();
            for _ in 0..300 {
                black_box(run_old(black_box(&chats), black_box(&chat_filter)));
            }
            let old_dt = t_old.elapsed();

            let t_new = Instant::now();
            for _ in 0..300 {
                black_box(run_new(black_box(&chats), black_box(&chat_filter)));
            }
            let new_dt = t_new.elapsed();

            eprintln!(
                "Backup 会话筛选 round {round} (N=2,000 × 300 次): 旧小写+克隆+全量循环 {} ms, 新下标化 {} ms",
                old_dt.as_secs_f64() * 1e3,
                new_dt.as_secs_f64() * 1e3
            );
            old_total += old_dt;
            new_total += new_dt;
        }
        eprintln!(
            "Backup 会话筛选 3 轮合计: 旧 {} ms, 新 {} ms",
            old_total.as_secs_f64() * 1e3,
            new_total.as_secs_f64() * 1e3
        );

        // 无头 run_ui 帧耗时对比（2000 行全量 .show vs 新 .show_rows 虚拟化）。
        let matched_all: Vec<usize> = (0..chats.len()).collect();
        let ctx_old = egui::Context::default();
        let ctx_new = egui::Context::default();
        let mut sel_old = BTreeSet::new();
        let mut sel_new = BTreeSet::new();
        for _ in 0..5 {
            black_box(run_picker_frame(
                &ctx_old,
                false,
                &chats,
                &matched_all,
                &mut sel_old,
                None,
                0.0,
            ));
            black_box(run_picker_frame(
                &ctx_new,
                true,
                &chats,
                &matched_all,
                &mut sel_new,
                None,
                0.0,
            ));
        }
        let frames = 30u32;
        let t_old_ui = Instant::now();
        for _ in 0..frames {
            black_box(run_picker_frame(
                &ctx_old,
                false,
                &chats,
                &matched_all,
                &mut sel_old,
                None,
                0.0,
            ));
        }
        let old_ui_dt = t_old_ui.elapsed();
        let t_new_ui = Instant::now();
        for _ in 0..frames {
            black_box(run_picker_frame(
                &ctx_new,
                true,
                &chats,
                &matched_all,
                &mut sel_new,
                None,
                0.0,
            ));
        }
        let new_ui_dt = t_new_ui.elapsed();
        eprintln!(
            "Backup 选择器无头 run_ui ({frames} 帧, N=2,000): 旧 .show 共 {} ms (均 {:.3} ms/帧), 新 .show_rows 共 {} ms (均 {:.3} ms/帧)",
            old_ui_dt.as_secs_f64() * 1e3,
            old_ui_dt.as_secs_f64() * 1e3 / frames as f64,
            new_ui_dt.as_secs_f64() * 1e3,
            new_ui_dt.as_secs_f64() * 1e3 / frames as f64
        );
    }
}
