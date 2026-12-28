//! 不依赖物理鼠标键盘的窗口消息输入。
//!
//! 只向微信顶层 HWND 投递消息，从不调用 `SendInput` / `mouse_event` /
//! `SetCursorPos`。投递成功只说明消息进了队列，动作是否生效必须由调用方读取
//! 界面状态确认——`InvokePattern` 也会“成功返回但不做事”。

use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, PostMessageW, WM_CHAR, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
};

use crate::error::{Result, UiaError};
use crate::model::ScreenRect;

const MK_LBUTTON: usize = 0x0001;

/// 取窗口当前标题（只用于诊断，不参与定位）。
pub(crate) fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

pub fn foreground() -> (i64, String) {
    let hwnd = unsafe { GetForegroundWindow() };
    (hwnd.0 as isize as i64, window_title(hwnd))
}

pub fn is_foreground(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

fn pack_xy(x: i32, y: i32) -> LPARAM {
    // 与 MAKELPARAM 一致取低 16 位补码：副屏在主屏左侧/上方时坐标为负，钳成 0 会把滚轮投到主屏。
    let low = (x as u16) as u32;
    let high = (y as u16) as u32;
    LPARAM(((high << 16) | low) as isize)
}

fn post(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, what: &str) -> Result<()> {
    unsafe { PostMessageW(hwnd, message, wparam, lparam) }
        .map_err(|error| UiaError::windows(format!("PostMessage {what}"), error))
}

/// 屏幕物理坐标 → 目标 HWND 的客户区坐标。必须在 DPI 感知上下文调用。
pub(crate) fn screen_to_client(hwnd: HWND, x: i32, y: i32) -> Result<(i32, i32)> {
    let mut point = POINT { x, y };
    let ok: BOOL = unsafe { ScreenToClient(hwnd, &mut point) };
    if !ok.as_bool() {
        return Err(UiaError::InvalidWindow(format!(
            "屏幕坐标 ({x},{y}) 无法换算到窗口客户区"
        )));
    }
    Ok((point.x, point.y))
}

/// 向顶层窗口投递一次左键点击。坐标是 UIA 报告的屏幕物理像素。
///
/// 只发给顶层 `mmui::MainWindow`：实测它的渲染子窗口 `MMUIRenderSubWindowHW`
/// 收到同样消息不会改变界面；顶层收到 `WM_LBUTTONDOWN` 时微信会自己激活到
/// 前台，这是 Windows/Qt 的行为，本函数不会移动系统指针。
pub fn post_click_screen(hwnd: HWND, target: ScreenRect) -> Result<()> {
    if target.is_empty() {
        return Err(UiaError::StateMismatch(format!(
            "点击目标矩形为空：({}, {}) ({}) {}x{}",
            target.left,
            target.top,
            target.left,
            target.width(),
            target.height()
        )));
    }
    let (sx, sy) = target.center();
    let (x, y) = screen_to_client(hwnd, sx, sy)?;
    let lp = pack_xy(x, y);
    post(hwnd, WM_MOUSEMOVE, WPARAM(0), lp, "WM_MOUSEMOVE")?;
    // 给 Qt 事件循环一点时间处理移动，再按下。时间很短，但真实点击按钮依赖它。
    thread::sleep(Duration::from_millis(30));
    post(
        hwnd,
        WM_LBUTTONDOWN,
        WPARAM(MK_LBUTTON),
        lp,
        "WM_LBUTTONDOWN",
    )?;
    thread::sleep(Duration::from_millis(60));
    post(hwnd, WM_LBUTTONUP, WPARAM(0), lp, "WM_LBUTTONUP")?;
    Ok(())
}

/// 投递一个 UTF-16 码元到顶层窗口，由 Qt 分发给当前焦点控件。
///
/// 聊天框正式写入用 UIA `ValuePattern`（Unicode、换行更稳）；这个函数用于触发
/// 搜索框的实时查询：`SetValue` 只改文字不会建立搜索会话，补一个真实
/// `WM_CHAR` 后结果面板才会出现。图形字符的代理对没有实测，搜索入口会拒绝。
pub fn post_text_unit(hwnd: HWND, unit: u16) -> Result<()> {
    post(hwnd, WM_CHAR, WPARAM(unit as usize), LPARAM(1), "WM_CHAR")
}

/// 向顶层窗口投递 Esc。仅用于关闭 UIA 搜索留下的结果浮层；Qt 收到按键消息
/// 同样会把微信激活到前台，但不会移动指针。
pub fn post_escape(hwnd: HWND) -> Result<()> {
    const VK_ESCAPE: usize = 0x1B;
    post(
        hwnd,
        WM_KEYDOWN,
        WPARAM(VK_ESCAPE),
        LPARAM(1),
        "WM_KEYDOWN(Esc)",
    )?;
    thread::sleep(Duration::from_millis(25));
    post(
        hwnd,
        WM_KEYUP,
        WPARAM(VK_ESCAPE),
        LPARAM(0xC000_0001_u32 as i32 as isize),
        "WM_KEYUP(Esc)",
    )?;
    Ok(())
}

/// 向顶层窗口投递纵向滚轮。`WM_MOUSEWHEEL` 的坐标是**屏幕**坐标且 delta 在
/// wParam 高 16 位；`delta=+120` 向上看更早消息，`-120` 向下回最新。
pub fn post_wheel_screen(hwnd: HWND, screen_x: i32, screen_y: i32, delta: i16) -> Result<()> {
    let wparam = ((delta as u16) as usize) << 16;
    let lparam = pack_xy(screen_x, screen_y);
    post(hwnd, WM_MOUSEWHEEL, WPARAM(wparam), lparam, "WM_MOUSEWHEEL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_xy_round_trips_signed_16_bit_coordinates() {
        for (x, y) in [(-1920, 500), (100, -900), (0, 0), (32767, -32768), (-1, -1)] {
            let lp = pack_xy(x, y);
            let v = lp.0 as u32;
            let decoded_x = (v & 0xffff) as i16 as i32;
            let decoded_y = ((v >> 16) & 0xffff) as i16 as i32;
            assert_eq!((decoded_x, decoded_y), (x, y));
        }
    }
}
