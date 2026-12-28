//! 窗口 / 任务栏图标 Win32 侧应用。
//!
//! 为什么不能只靠 egui `ViewportBuilder::with_icon`：
//! winit 0.30 在 Windows 上把 `window_icon` 只设到 `WM_SETICON ICON_SMALL`，而 `ICON_BIG`
//! 来自独立的 `platform_specific.taskbar_icon`（默认 `None` 且在窗口初始化时被 `unset`）。
//! Windows 任务栏与 Alt-Tab 优先读 `ICON_BIG` / `WM_GETICON`，所以必须在窗口建好后
//! 显式补发 `WM_SETICON` 的 `ICON_BIG` + `ICON_SMALL`。

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    LoadImageW, SendMessageW, HICON, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXICON,
    SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_SETICON,
};

use crate::brand_icon;

// WM_SETICON 不接管也不释放句柄所有权；这些 HICON 与进程同寿，统一放进静态表防重复泄漏/误销毁。
static OWNED_ICONS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();
static APPLIED: AtomicBool = AtomicBool::new(false);
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

fn resource_icon(size: i32) -> Option<HICON> {
    unsafe {
        let hmod = GetModuleHandleW(None).ok()?;
        let h = LoadImageW(
            hmod,
            PCWSTR(brand_icon::ICON_RESOURCE_ID as usize as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
        .ok()?;
        Some(HICON(h.0))
    }
}

fn fallback_icon(size: i32) -> Option<HICON> {
    let dib = brand_icon::build_icon_dib(size.max(1) as usize);
    unsafe {
        CreateIconFromResourceEx(&dib, true, 0x0003_0000, size, size, Default::default()).ok()
    }
}

/// 加载一个**新持有**的应用图标句柄：优先 exe 内嵌多尺寸 `.ico`（原生抗锯齿缩放），缺失时内存渲染兜底。
pub fn load_app_icon_hicon(size: i32) -> Option<HICON> {
    let s = size.max(16);
    resource_icon(s).or_else(|| fallback_icon(s))
}

fn find_main_hwnd() -> Option<HWND> {
    let target_pid = std::process::id();

    unsafe extern "system" fn enum_cb(
        hwnd: HWND,
        lparam: LPARAM,
    ) -> windows::Win32::Foundation::BOOL {
        unsafe {
            let state = &mut *(lparam.0 as *mut (u32, isize));
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == state.0 && IsWindowVisible(hwnd).as_bool() {
                state.1 = hwnd.0 as isize;
                return windows::Win32::Foundation::BOOL(0);
            }
            windows::Win32::Foundation::BOOL(1)
        }
    }

    let found = unsafe {
        let mut state = (target_pid, 0isize);
        let _ = EnumWindows(
            Some(enum_cb),
            LPARAM(&mut state as *mut (u32, isize) as isize),
        );
        state.1
    };
    if found != 0 {
        Some(HWND(found as *mut core::ffi::c_void))
    } else {
        None
    }
}

/// 立即给主窗口设置 `ICON_BIG`（任务栏/Alt-Tab）与 `ICON_SMALL`（小图标）。
pub fn apply_main_window_icons_now() -> bool {
    let Some(hwnd) = find_main_hwnd() else {
        return false;
    };
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let (big_cx, big_cy) = (
            GetSystemMetricsForDpi(SM_CXICON, dpi).max(32),
            GetSystemMetricsForDpi(SM_CYICON, dpi).max(32),
        );
        let (sm_cx, sm_cy) = (
            GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16),
            GetSystemMetricsForDpi(SM_CYSMICON, dpi).max(16),
        );
        let big = load_app_icon_hicon(big_cx.max(big_cy));
        let small = load_app_icon_hicon(sm_cx.max(sm_cy));
        let (Some(big), Some(small)) = (big, small) else {
            if let Some(b) = big {
                let _ = DestroyIcon(b);
            }
            if let Some(s) = small {
                let _ = DestroyIcon(s);
            }
            return false;
        };

        SendMessageW(
            hwnd,
            WM_SETICON,
            WPARAM(ICON_BIG as usize),
            LPARAM(big.0 as isize),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            WPARAM(ICON_SMALL as usize),
            LPARAM(small.0 as isize),
        );
        OWNED_ICONS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([big.0 as isize, small.0 as isize]);
        true
    }
}

/// 在 UI 帧里调用：成功一次后不再重复；窗口尚未可枚举时最多重试前 60 帧。
pub fn tick_apply_window_icons() {
    if APPLIED.load(Ordering::Relaxed) {
        return;
    }
    let n = ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    if n > 60 {
        APPLIED.store(true, Ordering::Relaxed);
        return;
    }
    if apply_main_window_icons_now() {
        APPLIED.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_app_icon_hicon_creates_valid_handles_for_tray_and_taskbar_sizes() {
        for s in [16, 24, 32, 48] {
            let h = load_app_icon_hicon(s).expect("品牌图标句柄必须能创建");
            assert!(!h.0.is_null());
            unsafe {
                assert!(DestroyIcon(h).is_ok(), "创建的图标句柄必须可正常销毁");
            }
        }
    }
}
