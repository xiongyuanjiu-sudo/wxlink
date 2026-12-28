//! 配色、字体层级与通用 UI 组件。
//!
//! # 为什么状态灯用色块而不是 emoji
//!
//! emoji 要走彩色字形，egui 的字体管线没有彩色字体支持，
//! 换来的是一串方块。用圆形色块 + 中文标签，任何字体都不会翻车。
//!
//! # 为什么灯色和文字色必须分开
//!
//! 鲜亮的琥珀黄（如 `#FFB300`）做指示灯圆点很好看，但直接拿来做白底文字
//! 对比度不到 2:1，肉眼几乎看不清。这里把“灯色”和“浅底文字色”拆开：
//! 灯色鲜亮、文字用深一档的同色相颜色，并给提示条配同色系浅底和浅边框。

use eframe::egui;

// ── 状态指示灯（圆点 / 图形标记）──
/// 正常 / 在线 / 生效（指示灯色）。
pub const OK: egui::Color32 = egui::Color32::from_rgb(34, 197, 94);
/// 警告（指示灯色）：功能可用但状态不对劲。
pub const WARN: egui::Color32 = egui::Color32::from_rgb(245, 158, 11);
/// 错误 / 未连接（指示灯色）。
pub const BAD: egui::Color32 = egui::Color32::from_rgb(239, 68, 68);
/// 未知 / 未启用（指示灯色）。
pub const IDLE: egui::Color32 = egui::Color32::from_rgb(156, 163, 175);

// ── 语义文字色（白底 / 浅底上可读，对比度 >= 4.5）──
pub const OK_TEXT: egui::Color32 = egui::Color32::from_rgb(21, 128, 61);
pub const WARN_TEXT: egui::Color32 = egui::Color32::from_rgb(180, 83, 9);
pub const BAD_TEXT: egui::Color32 = egui::Color32::from_rgb(185, 28, 28);

// ── 语义浅底与浅边框（胶囊、提示横幅）──
pub const OK_BG: egui::Color32 = egui::Color32::from_rgb(236, 253, 243);
pub const OK_BORDER: egui::Color32 = egui::Color32::from_rgb(187, 247, 208);
pub const WARN_BG: egui::Color32 = egui::Color32::from_rgb(255, 251, 235);
pub const WARN_BORDER: egui::Color32 = egui::Color32::from_rgb(253, 230, 138);
pub const BAD_BG: egui::Color32 = egui::Color32::from_rgb(254, 242, 242);
pub const BAD_BORDER: egui::Color32 = egui::Color32::from_rgb(254, 202, 202);

// ── 品牌强调色（WxLink 翠绿，呼应微信绿但更沉稳）──
/// 图形强调（选中竖条、Logo 色块、装饰圆点）。
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(16, 185, 129);
/// 主按钮填充（白字对比度 >= 4.5）。
pub const ACCENT_SOLID: egui::Color32 = egui::Color32::from_rgb(
    crate::brand_icon::BG_RGB[0],
    crate::brand_icon::BG_RGB[1],
    crate::brand_icon::BG_RGB[2],
);
pub const ACCENT_SOLID_HOVER: egui::Color32 = egui::Color32::from_rgb(9, 116, 64);
pub const ACCENT_SOLID_ACTIVE: egui::Color32 = egui::Color32::from_rgb(8, 98, 54);
/// 浅底上的品牌深绿文字（选中页签、选中文字、链接）。
pub const ACCENT_TEXT: egui::Color32 = egui::Color32::from_rgb(11, 122, 69);
pub const ACCENT_BG: egui::Color32 = egui::Color32::from_rgb(232, 247, 239);
pub const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(218, 242, 229);
pub const ACCENT_BORDER: egui::Color32 = egui::Color32::from_rgb(178, 226, 201);

// ── 背景与边框层级 ──
pub const BG_APP: egui::Color32 = egui::Color32::from_rgb(244, 246, 248);
pub const BG_SURFACE: egui::Color32 = egui::Color32::WHITE;
pub const BG_SUBTLE: egui::Color32 = egui::Color32::from_rgb(247, 249, 250);
pub const BG_HOVER: egui::Color32 = egui::Color32::from_rgb(239, 243, 241);
pub const BORDER: egui::Color32 = egui::Color32::from_rgb(227, 231, 236);
pub const BORDER_INPUT: egui::Color32 = egui::Color32::from_rgb(205, 213, 221);

// ── 文字层级 ──
pub const TEXT: egui::Color32 = egui::Color32::from_rgb(31, 41, 55);
pub const TEXT_SECONDARY: egui::Color32 = egui::Color32::from_rgb(75, 85, 99);
pub const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(107, 114, 128);

/// 粗体字体的 family 名称（由 `install_fonts` 注册：Segoe UI Bold + 微软雅黑 Bold）。
///
/// egui 原生的 `RichText::strong()` 只把文字颜色换成 `strong_text_color`，字形并不会变粗，
/// 导致标题、页签、字段名和正文全靠颜色深浅区分。这里提供真正的 Bold family。
pub const BOLD_FAMILY: &str = "wxlink-bold";

/// 自己发的消息气泡底色（微信绿）。
pub const BUBBLE_SELF: egui::Color32 = egui::Color32::from_rgb(155, 234, 116);
/// 对方消息气泡底色。
pub const BUBBLE_OTHER: egui::Color32 = egui::Color32::WHITE;
/// 消息区背景（比中性灰多一点点暖绿调，衬白气泡更干净）。
pub const CHAT_BG: egui::Color32 = egui::Color32::from_rgb(236, 241, 238);

// ── 动效时长（秒；screenshot 特性下归零保证截屏帧稳定清晰）──
pub const ANIM_FAST: f32 = if cfg!(feature = "screenshot") {
    0.0
} else {
    0.12
};
pub const ANIM_NORMAL: f32 = if cfg!(feature = "screenshot") {
    0.0
} else {
    0.15
};

/// 线性插值两个颜色（用于悬停/选中平滑过渡）。
pub fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    egui::Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

/// 画一个状态灯（实心圆点 + 同色柔光外圈）。
///
/// 用 allocate_exact_size 自己占位并画圆，而不是塞一个「●」字符：
/// 字符的点在不同字体下大小不一，几盏灯排在一行会对不齐。
/// 外圈柔光让圆点在浅色卡片上更像现代指示灯，而不是一颗硬圆点。
pub fn status_dot(ui: &mut egui::Ui, color: egui::Color32, diameter: f32) -> egui::Response {
    let pad = diameter * 0.35;
    let box_size = diameter + pad * 2.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(box_size, box_size), egui::Sense::hover());
    let center = rect.center();
    ui.painter().circle_filled(
        center,
        diameter * 0.5 + pad * 0.45,
        color.gamma_multiply(0.18),
    );
    ui.painter().circle_filled(center, diameter * 0.5, color);
    response
}

/// 粗体 FontId。
pub fn bold_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(BOLD_FAMILY.into()))
}

/// 指定字号的粗体文本（颜色默认继承所在控件，方便链式 `.color(...)`）。
pub fn bold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).font(bold_font(size))
}

/// 页面主标题（18pt 粗体）。
pub fn page_title(text: impl Into<String>) -> egui::RichText {
    bold(text, 18.0).color(TEXT)
}

/// 区块 / 卡片标题（14.5pt 粗体）。
pub fn section_title(text: impl Into<String>) -> egui::RichText {
    bold(text, 14.5).color(TEXT)
}

/// 辅助说明文字（11.5pt 中灰，白底对比度达标）。
pub fn caption(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).size(11.5).color(TEXT_MUTED)
}

/// 语义提示横幅种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
    Ok,
    Warn,
    Error,
}

impl BannerKind {
    pub fn fg(self) -> egui::Color32 {
        match self {
            Self::Ok => OK_TEXT,
            Self::Warn => WARN_TEXT,
            Self::Error => BAD_TEXT,
        }
    }

    pub fn bg(self) -> egui::Color32 {
        match self {
            Self::Ok => OK_BG,
            Self::Warn => WARN_BG,
            Self::Error => BAD_BG,
        }
    }

    pub fn border(self) -> egui::Color32 {
        match self {
            Self::Ok => OK_BORDER,
            Self::Warn => WARN_BORDER,
            Self::Error => BAD_BORDER,
        }
    }
}

/// 画一张白底圆角卡片（1px 浅灰边框，撑满当前可用宽度）。
pub fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    egui::Frame::new()
        .fill(BG_SURFACE)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add(ui);
        })
        .response
}

/// 画一个浅灰底内嵌容器（用于卡片里的列表框、代码块、预览框等）。
pub fn subtle_box(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    egui::Frame::new()
        .fill(BG_SUBTLE)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add(ui);
        })
        .response
}

/// 画一条语义提示横幅容器（撑满宽度，内容自己排按钮和文字）。
pub fn banner(
    ui: &mut egui::Ui,
    kind: BannerKind,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::InnerResponse<()> {
    egui::Frame::new()
        .fill(kind.bg())
        .stroke(egui::Stroke::new(1.0, kind.border()))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(11, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.visuals_mut().override_text_color = Some(kind.fg());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                add(ui);
            });
        })
}

/// 状态胶囊徽标（圆角药丸：浅底 + 深字，可选描边）。
pub fn pill(
    ui: &mut egui::Ui,
    text: &str,
    fg: egui::Color32,
    bg: egui::Color32,
    border: egui::Color32,
) -> egui::Response {
    egui::Frame::new()
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(11.5).color(fg));
        })
        .response
}

/// 主按钮（品牌绿填充白字，原生支持 hover / active / disabled 过渡）。
///
/// 为什么不直接给 `Button::fill(ACCENT_SOLID)`：那样会写死填充色，鼠标悬停时底色不再变化，
/// 按钮像死了一块。这里在局部 `ui.scope` 里改 `widgets` 的状态色，让 egui 原生状态机接管。
pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    accent_widgets_scope(ui, enabled, |ui| {
        ui.add_enabled(enabled, egui::Button::new(bold(text, 13.0)))
    })
}

/// 固定尺寸的主按钮（输入框右侧「发送」等需要与其他按钮严格等宽对齐的位置用）。
pub fn primary_button_sized(
    ui: &mut egui::Ui,
    text: &str,
    enabled: bool,
    size: egui::Vec2,
) -> egui::Response {
    accent_widgets_scope(ui, enabled, |ui| {
        ui.add_enabled(enabled, egui::Button::new(bold(text, 13.0)).min_size(size))
    })
}

fn accent_widgets_scope<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    f: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope(|ui| {
        if !enabled {
            // 禁用主按钮不用「绿底白字整体乘 disabled_alpha」（会变成浅薄荷底白字看不清），
            // 改成不透明的浅灰绿底 + 中灰字，禁用状态和文字都清楚。
            ui.visuals_mut().disabled_alpha = 1.0;
        }
        let v = &mut ui.style_mut().visuals.widgets;
        if enabled {
            v.inactive.weak_bg_fill = ACCENT_SOLID;
            v.inactive.bg_stroke = egui::Stroke::new(1.0, ACCENT_SOLID);
            v.inactive.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
            v.hovered.weak_bg_fill = ACCENT_SOLID_HOVER;
            v.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT_SOLID_HOVER);
            v.hovered.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
            v.active.weak_bg_fill = ACCENT_SOLID_ACTIVE;
            v.active.bg_stroke = egui::Stroke::new(1.0, ACCENT_SOLID_ACTIVE);
            v.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
        } else {
            v.inactive.weak_bg_fill = egui::Color32::from_rgb(233, 239, 236);
            v.inactive.bg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 229, 224));
            v.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_MUTED);
        }
        f(ui)
    })
    .inner
}

/// 危险操作按钮（白底红字浅红边框，hover 变浅红底），用于停止、删除、清理确认等。
pub fn danger_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        let v = &mut ui.style_mut().visuals.widgets;
        v.inactive.weak_bg_fill = BG_SURFACE;
        v.inactive.bg_stroke = egui::Stroke::new(1.0, BAD_BORDER);
        v.inactive.fg_stroke = egui::Stroke::new(1.0, BAD_TEXT);
        v.hovered.weak_bg_fill = BAD_BG;
        v.hovered.bg_stroke = egui::Stroke::new(1.0, BAD);
        v.hovered.fg_stroke = egui::Stroke::new(1.0, BAD_TEXT);
        v.active.weak_bg_fill = egui::Color32::from_rgb(254, 226, 226);
        v.active.bg_stroke = egui::Stroke::new(1.0, BAD);
        v.active.fg_stroke = egui::Stroke::new(1.0, BAD_TEXT);
        ui.add_enabled(enabled, egui::Button::new(bold(text, 12.5)))
    })
    .inner
}

/// 统一规格的工具栏小按钮。
///
/// 为什么不直接用 `Button::small()`：egui 0.37 的 `.small()` 只把上下内边距砍成 0，
/// 字号却仍是 `TextStyle::Button`（13pt），导致一排按钮高度只有约 20px、字顶着上下边缘，
/// 和普通按钮并排时上面矮下面高。这里不用 `.small()`，改用小一号字（12pt）+ 固定最小高度 26px，
/// 保证整排按钮严格等高、字框比例舒服。
pub fn small_btn(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(text).size(12.0))
            .min_size(egui::vec2(0.0, 26.0))
            .corner_radius(6.0),
    )
}

/// 与 `small_btn` 严格等高（26px）同字号的实心主按钮，供工具栏主操作使用。
pub fn small_primary_btn(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    accent_widgets_scope(ui, enabled, |ui| {
        ui.add_enabled(
            enabled,
            egui::Button::new(bold(text, 12.0))
                .min_size(egui::vec2(0.0, 26.0))
                .corner_radius(6.0),
        )
    })
}

/// 分段选择器（如「全部 / 仅监控 / 群聊」「常规 / 警告错误 / 含调试」「表单 / 原文」）。
///
/// 外层是浅灰底圆角轨道，选中项是白底卡片带轻边框与粗体字，未选中透明底灰字。
/// 返回 `true` 表示用户点击切换了选项。
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let mut changed = false;
    egui::Frame::new()
        .fill(egui::Color32::from_rgb(235, 239, 241))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(3, 3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
            ui.spacing_mut().button_padding = egui::vec2(11.0, 2.0);
            ui.spacing_mut().interact_size.y = 24.0;
            ui.horizontal(|ui| {
                for (val, label) in options {
                    let selected = *current == *val;
                    let text = if selected {
                        bold(*label, 12.0).color(TEXT)
                    } else {
                        egui::RichText::new(*label).size(12.0).color(TEXT_SECONDARY)
                    };
                    let mut btn = egui::Button::new(text)
                        .min_size(egui::vec2(0.0, 24.0))
                        .corner_radius(6.0);
                    if selected {
                        btn = btn.fill(egui::Color32::WHITE).stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_rgb(214, 222, 218),
                        ));
                    } else {
                        btn = btn
                            .fill(egui::Color32::TRANSPARENT)
                            .stroke(egui::Stroke::NONE);
                    }
                    let resp = ui.add(btn);
                    if resp.clicked() && !selected {
                        *current = *val;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// 选择胶囊（chip）：用于格式选择、会话多选芯片等比按钮更轻的场景。
pub fn chip(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> egui::Response {
    let (bg, border, fg) = if selected {
        (ACCENT_BG, ACCENT_BORDER, ACCENT_TEXT)
    } else {
        (BG_SURFACE, BORDER_INPUT, TEXT_SECONDARY)
    };
    ui.scope(|ui| {
        let v = &mut ui.style_mut().visuals.widgets;
        v.inactive.weak_bg_fill = bg;
        v.inactive.bg_stroke = egui::Stroke::new(1.0, border);
        v.inactive.fg_stroke = egui::Stroke::new(1.0, fg);
        v.hovered.weak_bg_fill = if selected { ACCENT_SOFT } else { BG_HOVER };
        v.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        v.hovered.fg_stroke = egui::Stroke::new(1.0, if selected { ACCENT_TEXT } else { TEXT });
        v.active.weak_bg_fill = ACCENT_SOFT;
        v.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        v.active.fg_stroke = egui::Stroke::new(1.0, ACCENT_TEXT);
        ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
        ui.add_enabled(
            enabled,
            egui::Button::new(egui::RichText::new(label).size(12.0))
                .min_size(egui::vec2(0.0, 26.0)),
        )
    })
    .inner
}

/// 宽度严格固定、高度随内容自适应的子单元。
///
/// # 为什么不能直接用 `allocate_ui_with_layout` 或 `allocate_exact_size`
///
/// - `allocate_ui_with_layout` 向父 ui 申请的空间取决于内容 `min_rect`：里面只有一行
///   短文字（如「接口地址」约 56px）时会收缩成文字宽，而不是设定的列宽（112px）。
/// - `allocate_exact_size` 反过来把高度也钉死：一旦格子里放了两行以上的内容（列表、网格），
///   父光标只推进了设定的那点高度，下一行会直接叠画上来。
///
/// 这里给子 ui 完整的纵向绘制空间，结束后按 `max(size.y, 子内容实际高度)` 调
/// `advance_cursor_after_rect` 推进父光标：宽度一分不差，高度随行数自动撑开。
pub fn fixed_cell<R>(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    layout: egui::Layout,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let avail = ui.available_rect_before_wrap();
    let left = avail.min.x;
    let top = avail.min.y;
    let right = (left + size.x).min(avail.max.x).max(left);
    // 水平行内单元格：max_rect 高度给 size.y，保证 left_to_right(Align::Center) 单行垂直居中
    // 精准（若给成 10 万像素高，居中参考行会被撑成 10 万高，字会被画到屏幕外几万像素处）；
    // 垂直块容器：内部常放 ScrollArea/列表，需要放开纵向测量空间，且 top_down(Align::Min)
    // 始终从 top 往下排不受 max_rect 高度影响。两种情况最后都按 child.min_rect() 实际底缘推进。
    let is_horizontal = matches!(
        layout.main_dir,
        egui::Direction::LeftToRight | egui::Direction::RightToLeft
    );
    let bottom = if is_horizontal {
        top + size.y
    } else {
        top + size.y.max(10_000.0)
    };
    let max_rect = egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(max_rect).layout(layout));
    child.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
    let out = add(&mut child);
    // 空闭包时 child.min_rect() 是 Rect::NOTHING（bottom = -inf），.max(0.0) 安全归零。
    let content_h = (child.min_rect().bottom() - top).max(0.0);
    let used_h = content_h.max(size.y).max(1.0);
    let used = egui::Rect::from_min_size(egui::pos2(left, top), egui::vec2(size.x, used_h));
    ui.advance_cursor_after_rect(used);
    out
}

/// 带固定宽度标签的表单行：标签列左缘对齐，内容列紧跟着左缘对齐。
///
/// 比 `egui::Grid` 稳：Grid 会按第一行/最宽单元格算列宽，遇到
/// `desired_width(f32::INFINITY)` 或宽窄不一的输入框时列宽容易失控。
pub fn field_row(ui: &mut egui::Ui, label: &str, label_w: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        let h = ui.spacing().interact_size.y.max(28.0);
        fixed_cell(
            ui,
            egui::vec2(label_w, h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let font = egui::FontId::proportional(13.0);
                let shown = truncate_text(ui.painter(), label, font.clone(), label_w);
                let pos = egui::pos2(ui.cursor().left(), ui.cursor().center().y);
                ui.painter()
                    .text(pos, egui::Align2::LEFT_CENTER, shown, font, TEXT_SECONDARY);
            },
        );
        let rest_w = (ui.available_width()).max(80.0);
        fixed_cell(
            ui,
            egui::vec2(rest_w, h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                add(ui);
            },
        );
    });
}

/// 表单说明文字：缩进对齐到 `field_row` 的内容列左缘（与 field_row 用同一个 label_w）。
pub fn field_hint(ui: &mut egui::Ui, label_w: f32, text: &str) {
    ui.horizontal(|ui| {
        let h = 18.0_f32.max(ui.spacing().interact_size.y * 0.6);
        fixed_cell(
            ui,
            egui::vec2(label_w, h),
            egui::Layout::left_to_right(egui::Align::Center),
            |_ui| {},
        );
        ui.add(egui::Label::new(caption(text)).wrap());
    });
}

/// 在 Panel 底部 / 右缘画一条 1px 细分割线（不用 `Frame::stroke`，避免四边都出线）。
pub fn bottom_hairline(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.bottom()),
            egui::pos2(rect.right(), rect.bottom()),
        ],
        egui::Stroke::new(1.0, BORDER),
    );
}

/// 在 Panel 右缘画一条 1px 细分割线。
pub fn right_hairline(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().line_segment(
        [
            egui::pos2(rect.right(), rect.top()),
            egui::pos2(rect.right(), rect.bottom()),
        ],
        egui::Stroke::new(1.0, BORDER),
    );
}

/// 千分位整数格式化：`163988` → `"163,988"`。
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 按像素宽度二分截断文本（超出时在末尾补 `…`）。`measure` 负责量一段文本的宽度。
///
/// 纯逻辑与字体管线分开，方便单测直接用模拟字宽验证边界。
pub fn truncate_to_width(text: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if text.is_empty() || max_w <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

/// 用 `Painter` 的真实字体度量做单行截断（用于自绘列表行，不创建子 Label 抢点击）。
pub fn truncate_text(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    max_w: f32,
) -> String {
    truncate_to_width(text, max_w, |s| {
        painter
            .layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    })
}

/// 头像首字：取第一个非空白字符，英文字母转大写；空串返回 `"?"`。
pub fn avatar_initial(title: &str) -> String {
    title
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().next().unwrap_or(c).to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// 头像配色（浅底深字，8 组固定色板按 key 稳定散列，不随帧闪动）。
/// 群聊固定偏青绿色系，单聊分散在多组柔和色，便于靠颜色认人。
pub fn avatar_palette(key: &str, is_group: bool) -> (egui::Color32, egui::Color32) {
    const PALETTE: &[(u8, u8, u8, u8, u8, u8)] = &[
        (224, 242, 254, 3, 105, 161),  // 天蓝
        (220, 252, 231, 21, 128, 61),  // 翠绿
        (243, 232, 255, 126, 34, 206), // 紫
        (255, 237, 213, 194, 65, 12),  // 橙
        (252, 231, 243, 190, 24, 93),  // 粉
        (204, 251, 241, 15, 118, 110), // 青
        (254, 249, 195, 161, 98, 7),   // 鹅黄
        (224, 231, 255, 67, 56, 202),  // 靛蓝
    ];
    if is_group {
        return (
            egui::Color32::from_rgb(219, 234, 254),
            egui::Color32::from_rgb(29, 78, 216),
        );
    }
    let hash = key.bytes().fold(0u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    let (r1, g1, b1, r2, g2, b2) = PALETTE[(hash as usize) % PALETTE.len()];
    (
        egui::Color32::from_rgb(r1, g1, b1),
        egui::Color32::from_rgb(r2, g2, b2),
    )
}

/// 在指定矩形内画圆角字母/汉字头像（可选右下角「群」小角标）。
pub fn draw_avatar(ui: &egui::Ui, rect: egui::Rect, title: &str, key: &str, is_group: bool) {
    let (bg, fg) = avatar_palette(key, is_group);
    let radius = (rect.width().min(rect.height()) * 0.28)
        .round()
        .clamp(6.0, 10.0) as u8;
    ui.painter().rect_filled(rect, radius, bg);
    let font_size = rect.height() * 0.42;
    let galley = ui
        .painter()
        .layout_no_wrap(avatar_initial(title), bold_font(font_size), fg);
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5 - 0.5,
    );
    ui.painter().galley(pos, galley, fg);

    if is_group && rect.width() >= 30.0 {
        // 右下角小圆角「群」标，区分群与单聊不靠生硬的「[群]」前缀文字
        let badge_w = (rect.width() * 0.46).max(15.0);
        let badge_h = badge_w * 0.78;
        let badge = egui::Rect::from_min_max(
            egui::pos2(rect.right() - badge_w + 2.0, rect.bottom() - badge_h + 2.0),
            egui::pos2(rect.right() + 2.0, rect.bottom() + 2.0),
        );
        ui.painter()
            .rect_filled(badge.expand(1.5), 4.0, egui::Color32::WHITE);
        ui.painter()
            .rect_filled(badge, 3.5, egui::Color32::from_rgb(37, 99, 235));
        let g = ui.painter().layout_no_wrap(
            "群".to_string(),
            egui::FontId::proportional(badge_h * 0.78),
            egui::Color32::WHITE,
        );
        ui.painter().galley(
            egui::pos2(
                badge.center().x - g.size().x * 0.5,
                badge.center().y - g.size().y * 0.5 - 0.5,
            ),
            g,
            egui::Color32::WHITE,
        );
    }
}

/// 画一段 WCAG 相对亮度计算用的线性通道值。
#[cfg(test)]
fn rel_luminance(c: egui::Color32) -> f32 {
    fn lin(v: u8) -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// 对比度比值 `(L_light + 0.05) / (L_dark + 0.05)`。
#[cfg(test)]
fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f32 {
    let la = rel_luminance(a);
    let lb = rel_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 应用整体视觉风格。
///
/// # 为什么强制浅色
///
/// 界面里的聊天气泡、浅底卡片、浅底语义胶囊都是按浅色底设计的，
/// 系统深色下会互相冲突；微信本身也是浅色界面。故显式锁定 Light。
pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);

    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_SURFACE;
    visuals.extreme_bg_color = BG_SURFACE;
    visuals.text_edit_bg_color = Some(BG_SURFACE);
    visuals.code_bg_color = egui::Color32::from_rgb(241, 244, 246);
    visuals.faint_bg_color = egui::Color32::from_rgb(242, 245, 247);
    visuals.hyperlink_color = ACCENT_TEXT;
    visuals.warn_fg_color = WARN_TEXT;
    visuals.error_fg_color = BAD_TEXT;
    visuals.override_text_color = None;
    // 覆盖默认 alpha 0.6 的弱文字（在浅灰底上会淡成 #999 看不清），用固定可读灰
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals.disabled_alpha = 0.42;
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);

    // 文本选中 / 聚焦框 / selectable_label 选中底：浅绿底 + 品牌深绿边框与文字
    visuals.selection.bg_fill = ACCENT_SOFT;
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT_TEXT);

    // 非交互文字与分隔线（Separator 的线色来自 noninteractive.bg_stroke）
    visuals.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);

    // 空闲交互控件：白底 + 可见浅灰边框（修复输入框、按钮无边框像纯文本的问题）
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BORDER_INPUT);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.inactive.expansion = 0.0;

    // 悬停：极浅绿底 + 品牌绿边框，文字保持深色（不闪烁）
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(242, 250, 246);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(245, 251, 248);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.expansion = 0.0;

    // 按下：浅绿底加深。注意 active.fg_stroke.color 同时是 `.strong()` 的文字色，
    // 必须保持深墨色，不能设成绿色，否则全界面的 `.strong()` 都会变绿。
    visuals.widgets.active.weak_bg_fill = ACCENT_SOFT;
    visuals.widgets.active.bg_fill = ACCENT_SOFT;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT_SOLID);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.weak_bg_fill = ACCENT_BG;
    visuals.widgets.open.bg_fill = BG_SURFACE;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.open.corner_radius = egui::CornerRadius::same(6);

    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.window_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: egui::Color32::from_black_alpha(28),
    };
    visuals.menu_corner_radius = egui::CornerRadius::same(8);
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: egui::Color32::from_black_alpha(24),
    };
    visuals.button_frame = true;
    visuals.collapsing_header_frame = false;
    visuals.striped = false;
    visuals.slider_trailing_fill = true;

    // set_visuals_of 两套主题写同一个浅色，系统换主题时不会跳变
    ctx.set_visuals_of(egui::Theme::Light, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Dark, visuals);

    ctx.all_styles_mut(|style| {
        // 字号层级：默认 Small=9pt 对中文太小，提到 11.5；正文 13.5 更舒展
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::new(11.5, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::new(13.5, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::new(13.0, egui::FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::new(12.5, egui::FontFamily::Monospace),
        );
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::new(17.5, egui::FontFamily::Name(BOLD_FAMILY.into())),
        );

        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size = egui::vec2(36.0, 28.0);
        style.spacing.window_margin = egui::Margin::symmetric(14, 10);
        style.spacing.menu_margin = egui::Margin::symmetric(6, 6);
        style.spacing.extra_text_line_spacing = 3.0;
        style.spacing.icon_width = 15.0;
        style.spacing.icon_width_inner = 9.0;
        style.spacing.icon_spacing = 6.0;
        style.spacing.indent = 18.0;
        style.spacing.indent_ends_with_horizontal_line = false;
        // 统一交互过渡时长（悬停、折叠、菜单与滚动条淡入淡出丝滑且不拖沓）
        style.animation_time = ANIM_NORMAL;
        // 现代浮动细滚动条：静止自动隐去、悬停柔和展开，避免布局抖动
        style.spacing.scroll = egui::style::ScrollStyle::floating();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lerp_color_interpolates_and_clamps() {
        let a = egui::Color32::from_rgb(0, 100, 200);
        let b = egui::Color32::from_rgb(100, 200, 250);
        assert_eq!(lerp_color(a, b, -0.5), a);
        assert_eq!(lerp_color(a, b, 1.5), b);
        assert_eq!(lerp_color(a, b, 0.5), egui::Color32::from_rgb(50, 150, 225));
    }

    #[test]
    fn count_formatting_inserts_thousand_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(42), "42");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1234567), "1,234,567");
        assert_eq!(format_count(163_988), "163,988");
    }

    #[test]
    fn truncate_to_width_respects_budget_and_appends_ellipsis() {
        // 模拟每个字符 10 宽
        let measure = |s: &str| s.chars().count() as f32 * 10.0;
        assert_eq!(truncate_to_width("hello", 50.0, measure), "hello");
        assert_eq!(truncate_to_width("hello world", 60.0, measure), "hello…");
        assert_eq!(truncate_to_width("hello", 5.0, measure), "…");
        assert_eq!(truncate_to_width("hello", 0.0, measure), "");
    }

    #[test]
    fn avatar_initial_handles_cjk_ascii_and_empty() {
        assert_eq!(avatar_initial("小满"), "小");
        assert_eq!(avatar_initial("DemoUser"), "D");
        assert_eq!(avatar_initial("  filehelper"), "F");
        assert_eq!(avatar_initial(""), "?");
    }

    #[test]
    fn avatar_palette_is_deterministic_and_groups_have_own_hue() {
        let a1 = avatar_palette("wxid_a", false);
        let a2 = avatar_palette("wxid_a", false);
        assert_eq!(a1, a2);
        let g = avatar_palette("wxid_a", true);
        assert_ne!(g, avatar_palette("wxid_a", false));
    }

    #[test]
    fn text_colors_meet_wcag_aa_on_their_backgrounds() {
        for (fg, bg, name) in [
            (TEXT, BG_SURFACE, "正文 on 白"),
            (TEXT, BG_APP, "正文 on 页面灰"),
            (TEXT_SECONDARY, BG_SURFACE, "次级文字 on 白"),
            (TEXT_MUTED, BG_SURFACE, "弱化文字 on 白"),
            (OK_TEXT, OK_BG, "成功胶囊"),
            (WARN_TEXT, WARN_BG, "警告胶囊"),
            (BAD_TEXT, BAD_BG, "错误胶囊"),
            (ACCENT_TEXT, ACCENT_BG, "品牌胶囊"),
            (egui::Color32::WHITE, ACCENT_SOLID, "主按钮白字"),
        ] {
            let ratio = contrast_ratio(fg, bg);
            assert!(ratio >= 4.5, "{name} 对比度 {ratio:.2} 低于 WCAG AA 4.5");
        }
    }
}
