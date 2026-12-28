//! 系统剪贴板读写（复制/粘贴双向接通）+ 「已复制」即时反馈浮层。
//!
//! # 为什么不用 `ui.ctx().copy_text` 或 eframe 默认快捷键单独完成
//!
//! `Cargo.toml` 里 `eframe` 配了 `default-features = false` 且没开 `"clipboard"`，
//! `egui-winit` 内部的 `arboard` 后端因此根本没编译。此时：
//! - `ctx.copy_text` 只会把文本写进 egui 进程内存里的 fallback `String`；
//! - `Ctrl+V` 在 `egui-winit` 里也只读这个内部 `String`，为空时直接把 `Ctrl+V` 吞掉，
//!   所以「GUI 外复制的文字按 Ctrl+V 粘不进配置页」。
//!
//! # 零新依赖的双向桥接（不引入 arboard，纯离线 `--frozen` 构建可用）
//!
//! 1. `NativeOptions.clipboard_shortcuts = false`：让 `egui-winit` 不再把 Ctrl+V/C/X 吞进假剪贴板，
//!    而是照常发普通 `Event::Key`。
//! 2. [`handle_clipboard_input_events`]（在 `App::raw_input_hook` 调用）：
//!    把粘贴快捷键读真实 Win32 剪贴板换成 `Event::Paste`，复制/剪切快捷键换成 `Event::Copy`/`Event::Cut`。
//!    `TextEdit` 收到的事件类型与原生完全一致，无需改任何输入控件。
//! 3. [`sync_output_copy_to_system`]（在 `App::ui` 末尾调用）：
//!    把 `TextEdit` 处理 `Copy`/`Cut` 产生的 `OutputCommand::CopyText` 写入 Win32 系统剪贴板并消费掉。
//!
//! 显式「复制」按钮继续走 [`copy`]（立即写系统剪贴板并弹反馈浮层）。

use std::time::{Duration, Instant};

use eframe::egui;

use crate::theme;

const TOAST_TTL: Duration = Duration::from_millis(2400);
const TOAST_KEY: &str = "wxlink-last-copy";

#[derive(Clone)]
struct CopyRecord {
    preview: String,
    full_len: usize,
    ok: bool,
    at: Instant,
}

/// 复制文本到系统剪贴板（并同步 egui 内部剪贴板），随后显示「已复制」提示。
pub fn copy(ctx: &egui::Context, text: &str) {
    ctx.copy_text(text.to_string());
    let ok = write_system_clipboard(text);
    record_toast(ctx, text, ok);
}

fn record_toast(ctx: &egui::Context, text: &str, ok: bool) {
    let preview: String = text.chars().take(56).collect();
    let full_len = text.chars().count();
    let record = CopyRecord {
        preview,
        full_len,
        ok,
        at: Instant::now(),
    };
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(TOAST_KEY), record));
    ctx.request_repaint_after(Duration::from_millis(120));
}

/// 在窗口右下角绘制复制反馈浮层（`interactable(false)`，绝不拦截鼠标点击）。
pub fn show_overlay(ctx: &egui::Context) {
    let record = ctx.data_mut(|d| d.get_temp::<CopyRecord>(egui::Id::unique(TOAST_KEY)));
    let Some(rec) = record else {
        return;
    };
    let elapsed = rec.at.elapsed();
    if elapsed >= TOAST_TTL {
        return;
    }
    // 快消失时把重绘排程收窄，保证到点立即清掉浮层，不残留在屏幕上。
    ctx.request_repaint_after(Duration::from_millis(120).min(TOAST_TTL - elapsed));

    egui::Area::new(egui::Id::unique("wxlink-copy-toast-area"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-20.0, -18.0))
        .interactable(false)
        .show(ctx, |ui| {
            let stroke_color = if rec.ok { theme::ACCENT } else { theme::BAD };
            egui::Frame::new()
                .fill(theme::BG_SURFACE)
                .stroke(egui::Stroke::new(1.5, stroke_color))
                .corner_radius(egui::CornerRadius::same(10))
                .shadow(egui::Shadow {
                    offset: [0, 4],
                    blur: 14,
                    spread: 0,
                    color: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 38),
                })
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    let title = if rec.ok {
                        "已复制到剪贴板"
                    } else {
                        "复制到系统剪贴板失败"
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                        theme::status_dot(ui, stroke_color, 8.0);
                        ui.label(theme::bold(title, 12.5).color(if rec.ok {
                            theme::OK_TEXT
                        } else {
                            theme::BAD_TEXT
                        }));
                    });
                    if rec.ok {
                        let more = rec.full_len.saturating_sub(56);
                        let text = if more > 0 {
                            format!("{} …（共 {} 字）", rec.preview, rec.full_len)
                        } else {
                            rec.preview.clone()
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .monospace()
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.label(theme::caption("请检查系统剪贴板是否被其他程序独占"));
                    }
                });
        });
}

#[cfg(windows)]
pub fn write_system_clipboard(text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    // CF_UNICODETEXT = 13（Win32 固定常量）
    const CF_UNICODETEXT_FMT: u32 = 13;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    // 剪贴板可能被其他程序短暂占用（如剪贴板历史监听），失败时短退避重试几次。
    let mut opened = false;
    for attempt in 0..5 {
        if unsafe { OpenClipboard(windows::Win32::Foundation::HWND::default()) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    if !opened {
        return false;
    }
    let _guard = ClipboardGuard;

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            return false;
        };
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            let _ = GlobalFree(hglobal);
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, ptr as *mut u8, byte_len);
        let _ = GlobalUnlock(hglobal);

        // SetClipboardData 成功后内存所有权移交给系统剪贴板，绝不能再 GlobalFree。
        let handle = HANDLE(hglobal.0);
        match SetClipboardData(CF_UNICODETEXT_FMT, handle) {
            Ok(_) => true,
            Err(_) => {
                let _ = GlobalFree(HGLOBAL(hglobal.0));
                false
            }
        }
    }
}

#[cfg(not(windows))]
pub fn write_system_clipboard(_text: &str) -> bool {
    false
}

fn is_cut_key(key: egui::Key, m: egui::Modifiers) -> bool {
    key == egui::Key::Cut
        || (m.command_only() && key == egui::Key::X)
        || (m.shift && key == egui::Key::Delete)
}

fn is_copy_key(key: egui::Key, m: egui::Modifiers) -> bool {
    key == egui::Key::Copy
        || (m.command_only() && key == egui::Key::C)
        || (m.ctrl && key == egui::Key::Insert)
}

fn is_paste_key(key: egui::Key, m: egui::Modifiers) -> bool {
    key == egui::Key::Paste
        || (m.command_only() && key == egui::Key::V)
        || (m.shift && key == egui::Key::Insert)
}

/// 把 `Event::Key` 形式的剪贴板快捷键翻译成 `TextEdit` 原生认识的 `Cut`/`Copy`/`Paste` 事件。
///
/// `read_clipboard` 抽成闭包参数便于纯内存单测（单测不碰机器共享的真实剪贴板）。
/// 快捷键对应的 `Key` 事件会被消费掉，避免再触发普通按键处理。
pub fn handle_clipboard_input_events<F>(events: &mut Vec<egui::Event>, mut read_clipboard: F)
where
    F: FnMut() -> Option<String>,
{
    let mut out = Vec::with_capacity(events.len());
    for ev in std::mem::take(events) {
        let kind = match &ev {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if is_cut_key(*key, *modifiers) {
                    Some(0u8)
                } else if is_copy_key(*key, *modifiers) {
                    Some(1u8)
                } else if is_paste_key(*key, *modifiers) {
                    Some(2u8)
                } else {
                    None
                }
            }
            _ => None,
        };
        match kind {
            Some(0) => out.push(egui::Event::Cut),
            Some(1) => out.push(egui::Event::Copy),
            Some(2) => {
                if let Some(text) = read_clipboard() {
                    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
                    if !norm.is_empty() {
                        out.push(egui::Event::Paste(norm));
                    }
                }
            }
            _ => out.push(ev),
        }
    }
    *events = out;
}

/// 从 `PlatformOutput.commands` 中取出 `CopyText` 文本并移除（其它命令原样保留）。
fn take_copy_texts(commands: &mut Vec<egui::OutputCommand>) -> Vec<String> {
    let mut texts = Vec::new();
    if commands.is_empty() {
        return texts;
    }
    let mut rest = Vec::with_capacity(commands.len());
    for cmd in std::mem::take(commands) {
        match cmd {
            egui::OutputCommand::CopyText(t) => texts.push(t),
            other => rest.push(other),
        }
    }
    *commands = rest;
    texts
}

/// 把本帧 UI 产生的 `OutputCommand::CopyText` 写入 Windows 系统剪贴板（供 Ctrl+C / Ctrl+X 使用）。
///
/// 在这里只调 `write_system_clipboard`，绝不再调 `ctx.copy_text`，否则又会往 `commands`
/// 里塞入新的 `CopyText` 造成循环。
pub fn sync_output_copy_to_system(ctx: &egui::Context) {
    let texts = ctx.output_mut(|o| take_copy_texts(&mut o.commands));
    for t in texts {
        let _ = write_system_clipboard(&t);
    }
}

/// 从 Windows 系统剪贴板读取 Unicode 文本（无文本格式或读取失败返回 `None`）。
#[cfg(windows)]
pub fn read_system_clipboard() -> Option<String> {
    use windows::Win32::Foundation::{HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    const CF_UNICODETEXT_FMT: u32 = 13;
    let mut opened = false;
    for attempt in 0..5 {
        if unsafe { OpenClipboard(HWND::default()) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    if !opened {
        return None;
    }
    let _guard = ClipboardGuard;

    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT_FMT).ok()?;
        let hglobal = HGLOBAL(h.0);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        // 按 GlobalSize 限制扫描上界，防止异常剪贴板数据缺 NUL 终止符时越界读内存。
        // 上限 32 MiB 字符，正常配置/文本粘贴远低于此值。
        let max_units = (GlobalSize(hglobal) / 2).min(32 * 1024 * 1024);
        let mut len = 0usize;
        while len < max_units && *ptr.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        let _ = GlobalUnlock(hglobal);
        Some(text)
    }
}

#[cfg(not(windows))]
pub fn read_system_clipboard() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_records_toast_state_in_egui_context() {
        let ctx = egui::Context::default();
        // 纯内存测试不碰真实系统剪贴板，避免与并行运行的剪贴板写入测试互相覆盖。
        record_toast(&ctx, "90000000012@chatroom", true);
        let rec = ctx.data_mut(|d| d.get_temp::<CopyRecord>(egui::Id::unique(TOAST_KEY)));
        let rec = rec.expect("copy 后必须写入 toast 记录");
        assert_eq!(rec.preview, "90000000012@chatroom");
        assert_eq!(rec.full_len, "90000000012@chatroom".chars().count());
    }

    // 机器级共享资源：所有碰真实系统剪贴板的测试共用同一把锁串行执行。
    static OS_CLIPBOARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(windows)]
    #[test]
    fn win32_clipboard_write_actually_lands_in_os_clipboard() {
        let _serial = OS_CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let marker = "wxlink-剪贴板自证-90000000012@chatroom";
        assert!(write_system_clipboard(marker), "Win32 写入剪贴板必须成功");

        let got = read_system_clipboard().expect("read_system_clipboard 必须读到刚写入的文本");
        assert_eq!(
            got, marker,
            "从 Windows 系统剪贴板读回的内容必须与写入完全一致"
        );
    }

    #[cfg(windows)]
    #[test]
    fn win32_clipboard_roundtrip_via_read_helper() {
        let _serial = OS_CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let marker = "外部模拟文本 api.deepseek.com/v1 sk-测试换行\r\nline2";
        assert!(write_system_clipboard(marker));
        assert_eq!(
            read_system_clipboard().as_deref(),
            Some("外部模拟文本 api.deepseek.com/v1 sk-测试换行\r\nline2"),
            "Win32 读剪贴板保留原始 CRLF（归一化只在翻译成 Paste 事件时做）"
        );
    }

    fn key_ev(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    fn ctrl_mods() -> egui::Modifiers {
        egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        }
    }

    #[test]
    fn ctrl_v_paste_uses_os_clipboard_text_not_internal_fallback() {
        let mut events = vec![
            egui::Event::ModifiersChanged(ctrl_mods()),
            key_ev(egui::Key::V, true, ctrl_mods()),
            key_ev(egui::Key::V, false, ctrl_mods()),
        ];
        handle_clipboard_input_events(&mut events, || Some("外部剪贴板\r\n第二行".to_string()));
        assert_eq!(
            events,
            vec![
                egui::Event::ModifiersChanged(ctrl_mods()),
                egui::Event::Paste("外部剪贴板\n第二行".to_string()),
                key_ev(egui::Key::V, false, ctrl_mods()),
            ],
            "Ctrl+V 按下时替换成真实剪贴板 Paste 事件，抬起事件原样保留"
        );
    }

    #[test]
    fn paste_with_empty_or_non_text_clipboard_swallows_key_without_pasting() {
        for clip in [None, Some(String::new())] {
            let mut events = vec![key_ev(egui::Key::V, true, ctrl_mods())];
            let mut calls = 0;
            handle_clipboard_input_events(&mut events, || {
                calls += 1;
                clip.clone()
            });
            assert_eq!(calls, 1, "粘贴键必须触发一次系统剪贴板读取");
            assert!(
                events.is_empty(),
                "系统剪贴板为空时不得产出 Paste 或残留 Ctrl+V 按键事件: {events:?}"
            );
        }
    }

    #[test]
    fn copy_cut_and_legacy_insert_delete_shortcuts_map_to_egui_events() {
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let mut events = vec![
            key_ev(egui::Key::C, true, ctrl_mods()),
            key_ev(egui::Key::X, true, ctrl_mods()),
            key_ev(egui::Key::Insert, true, ctrl_mods()),
            key_ev(egui::Key::Delete, true, shift),
            key_ev(egui::Key::Insert, true, shift),
            key_ev(egui::Key::Paste, true, egui::Modifiers::default()),
        ];
        handle_clipboard_input_events(&mut events, || Some("clip".to_string()));
        assert_eq!(
            events,
            vec![
                egui::Event::Copy,
                egui::Event::Cut,
                egui::Event::Copy,
                egui::Event::Cut,
                egui::Event::Paste("clip".to_string()),
                egui::Event::Paste("clip".to_string()),
            ]
        );
    }

    #[test]
    fn non_clipboard_shortcuts_pass_through_untouched_without_reading_clipboard() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            command: true,
            shift: true,
            ..Default::default()
        };
        let plain_v = key_ev(egui::Key::V, true, egui::Modifiers::default());
        let ctrl_shift_v = key_ev(egui::Key::V, true, ctrl_shift);
        let ctrl_l = key_ev(egui::Key::L, true, ctrl_mods());
        let mut events = vec![plain_v.clone(), ctrl_shift_v.clone(), ctrl_l.clone()];
        handle_clipboard_input_events(&mut events, || panic!("非剪贴板快捷键不得读取剪贴板"));
        assert_eq!(events, vec![plain_v, ctrl_shift_v, ctrl_l]);
    }

    #[test]
    fn take_copy_texts_drains_only_copy_commands() {
        let mut cmds = vec![
            egui::OutputCommand::CopyText("abc".to_string()),
            egui::OutputCommand::TextSelectionSettled("primary".to_string()),
            egui::OutputCommand::CopyText("def".to_string()),
        ];
        let texts = take_copy_texts(&mut cmds);
        assert_eq!(texts, vec!["abc".to_string(), "def".to_string()]);
        assert_eq!(cmds.len(), 1, "非 CopyText 命令必须保留");
        assert!(matches!(
            cmds[0],
            egui::OutputCommand::TextSelectionSettled(_)
        ));
        assert!(take_copy_texts(&mut cmds).is_empty(), "消费后不应重复取出");
    }

    #[test]
    fn ctrl_v_and_ctrl_c_roundtrip_through_real_text_edit() {
        let ctx = egui::Context::default();
        let field_id = egui::Id::unique("copy-paste-e2e-field");
        let mut text = String::new();
        let base_raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };

        // 先渲染出输入框并拿到焦点，再补一帧让焦点状态生效。
        let mut full = ctx.run_ui(base_raw(), |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(field_id));
        });
        full.textures_delta.clear();
        ctx.memory_mut(|m| m.request_focus(field_id));
        let mut full = ctx.run_ui(base_raw(), |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(field_id));
        });
        full.textures_delta.clear();
        assert!(
            ctx.memory(|m| m.focused() == Some(field_id)),
            "输入框必须先获得键盘焦点"
        );

        // Ctrl+V：来自外部 Win32 剪贴板的文本经事件桥接进入真实 TextEdit
        let m = ctrl_mods();
        let mut paste_raw = base_raw();
        paste_raw.events = vec![
            egui::Event::ModifiersChanged(m),
            key_ev(egui::Key::V, true, m),
            key_ev(egui::Key::V, false, m),
        ];
        handle_clipboard_input_events(&mut paste_raw.events, || {
            Some("外部粘贴文本-abc-789".to_string())
        });
        let mut full = ctx.run_ui(paste_raw, |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(field_id));
        });
        full.textures_delta.clear();
        assert_eq!(
            text, "外部粘贴文本-abc-789",
            "TextEdit 必须真正插入系统剪贴板文本"
        );

        // Ctrl+A 全选后按 Ctrl+C：TextEdit 产出的 CopyText 必须包含完整文本
        let m_a = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut select_raw = base_raw();
        select_raw.events = vec![
            egui::Event::ModifiersChanged(m_a),
            key_ev(egui::Key::A, true, m_a),
            key_ev(egui::Key::A, false, m_a),
        ];
        let mut full = ctx.run_ui(select_raw, |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(field_id));
        });
        full.textures_delta.clear();

        let mut copy_raw = base_raw();
        copy_raw.events = vec![
            egui::Event::ModifiersChanged(m),
            key_ev(egui::Key::C, true, m),
            key_ev(egui::Key::C, false, m),
        ];
        handle_clipboard_input_events(&mut copy_raw.events, || panic!("复制快捷键不应读取剪贴板"));
        let mut full = ctx.run_ui(copy_raw, |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(field_id));
        });
        let copied = take_copy_texts(&mut full.platform_output.commands);
        assert_eq!(copied, vec!["外部粘贴文本-abc-789".to_string()]);
        full.textures_delta.clear();
    }
}
