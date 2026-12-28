//! 系统托盘：图标、右键菜单、最小化到托盘。
//!
//! # 为什么是独立线程 + 独立消息循环
//!
//! 托盘图标需要一个**窗口句柄**来收消息（Shell_NotifyIconW 的回调发到 hWnd）。
//! 拿窗口句柄就要有窗口过程，有窗口过程就要有消息循环。
//!
//! 三个可选做法，只有第三个是对的：
//!
//! | 做法 | 结果 |
//! |---|---|
//! | 在 egui 的 UI 线程里跑 GetMessageW | **死锁**。winit 已经有自己的循环，两个抢一个线程 |
//! | 用 winit 的窗口句柄 | 要拿 raw_window_handle，还要在主循环里分发托盘消息，侵入性大 |
//! | **独立线程 + 隐藏窗口 + 自己的循环** | 完全隔离，跟 egui 一点关系都没有 |
//!
//! 所以：`Tray::spawn` 起一个线程，线程里建隐藏窗口、加图标、
//! 跑 GetMessageW 循环。UI 线程只通过两个 mpsc 通道跟它说话。
//!
//! # 托盘图标从哪来（不随 exe 散落外部 .ico 文件）
//!
//! 用户只会拷 exe，托盘图标不能依赖旁边的 `.ico` 文件。现在编译期把顶栏同源的品牌 Logo
//! 打成多尺寸 `.ico` 嵌进 exe 资源（ID=1），托盘运行时按 DPI 尺寸用 `LoadImageW` 直接加载；
//! 万一资源缺失，再用 `brand_icon` 在内存渲成图标资源位创建 HICON 兜底。
//!
//! # 踩过的坑：右键菜单点了不消失
//!
//! TrackPopupMenu 之前必须 SetForegroundWindow(hwnd)，
//! 之后必须 PostMessage(hwnd, WM_NULL)。少了这两步，菜单会**留在屏幕上不消失**，
//! 直到用户点别的地方 —— 这是 Win32 托盘菜单的经典坑（MSDN KB135788）。
//!
//! # 踩过的坑：托盘图标不删会留「幽灵」
//!
//! 进程退出时如果不 Shell_NotifyIconW(NIM_DELETE)，图标会留在任务栏里，
//! 鼠标划过才消失。所以 `Tray` 的 Drop 里必须删，而且 `Tray::shutdown`
//! 要能被显式调用 —— 窗口关闭时 eframe 调 on_exit 的时机可能来不及等 Drop。

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, CREATESTRUCTW,
    GWLP_USERDATA, HICON, MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

/// 托盘回调消息。
///
/// WM_APP + 1 是自定义消息的安全起点：WM_APP 以下被系统占用。
const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;

/// 「醒醒，去处理通道」消息。
const TRAY_WAKE_MSG: u32 = WM_APP + 2;

/// 菜单项 ID。
///
/// # 为什么要写成常量
///
/// 数字重复会让「点 A 触发 B」，而且完全没有报错。集中定义 + 单测断言不重复。
const MENU_SHOW: usize = 1001;
const MENU_TOGGLE_BOT: usize = 1002;
const MENU_QUIT: usize = 1003;
const MENU_TOGGLE_LIVE: usize = 1004;

/// 托盘事件。
#[derive(Debug, Clone, PartialEq)]
pub enum TrayEvent {
    /// 单击/双击图标，或菜单里的「显示主窗口」。
    Show,
    /// 菜单里切换自动回复。running 是**切换后**想要的状态。
    ToggleBot { running: bool },
    /// 菜单里切换 live / dry-run。live 是**切换后**想要的状态。
    ToggleLive { live: bool },
    /// 菜单里的「退出」。收到之后调用方应当真正退出进程。
    Quit,
}

/// 托盘句柄。拿在 UI 侧，负责发命令、收事件。
pub struct Tray {
    events: Receiver<TrayEvent>,
    cmds: Sender<Cmd>,
    /// 托盘线程用的窗口句柄。0 表示还没建好。
    hwnd: Arc<AtomicIsize>,
    stop: Arc<AtomicBool>,
    bot_running: Arc<AtomicBool>,
    bot_live: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
enum Cmd {
    SetBotState { running: bool, live: bool },
    Shutdown,
}

impl Tray {
    /// 起托盘。
    ///
    /// # 失败要能优雅退化
    ///
    /// 返回 Err 时调用方应当继续正常工作，只是没有托盘。
    /// 托盘失败通常是环境问题（没有桌面会话、资源耗尽），
    /// 不该因此让整个界面起不来。
    pub fn spawn(tooltip: &str) -> Result<Self, String> {
        let (ev_tx, ev_rx) = mpsc::channel::<TrayEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let hwnd = Arc::new(AtomicIsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let bot_running = Arc::new(AtomicBool::new(false));
        let bot_live = Arc::new(AtomicBool::new(false));

        // 线程起来之后要能知道「到底成功没有」。
        // 否则 spawn 永远返回 Ok，用户看到的是「调用成功了但托盘上没有图标」。
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let t_hwnd = hwnd.clone();
        let t_stop = stop.clone();
        let t_bot_running = bot_running.clone();
        let t_bot_live = bot_live.clone();
        let tip = tooltip.to_string();

        std::thread::Builder::new()
            .name("wxlink-tray".into())
            .spawn(move || {
                tray_thread(
                    &tip,
                    ev_tx,
                    cmd_rx,
                    t_hwnd,
                    t_stop,
                    t_bot_running,
                    t_bot_live,
                    ready_tx,
                );
            })
            .map_err(|e| format!("启动托盘线程失败: {e}"))?;

        // 等托盘线程报告结果。5 秒足够 CreateWindowEx + Shell_NotifyIconW
        // 走完 —— 这两个都是本地调用，正常在毫秒级。
        match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                events: ev_rx,
                cmds: cmd_tx,
                hwnd,
                stop,
                bot_running,
                bot_live,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("托盘线程 5 秒内没有响应".to_string()),
        }
    }

    /// 非阻塞取事件。UI 每帧轮询。
    pub fn try_recv(&self) -> Option<TrayEvent> {
        self.events.try_recv().ok()
    }

    /// 同步 bot 状态到托盘菜单。
    pub fn set_bot_state(&self, running: bool, live: bool) {
        self.bot_running.store(running, Ordering::SeqCst);
        self.bot_live.store(live, Ordering::SeqCst);
        let _ = self.cmds.send(Cmd::SetBotState { running, live });
        self.wake();
    }

    /// 主动移除图标并让消息循环退出。
    ///
    /// # 为什么要显式调用而不是只靠 Drop
    ///
    /// 窗口关闭时 eframe 会调 on_exit，那时进程可能马上就要退出了。
    /// 等 Drop 执行时如果主线程已经结束，托盘线程会被强制终止，
    /// NIM_DELETE 根本来不及跑 —— 任务栏留下幽灵图标。
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmds.send(Cmd::Shutdown);
        self.wake();
    }

    /// 往托盘线程投一个空消息，把它从 GetMessageW 里叫醒。
    ///
    /// # 为什么需要
    ///
    /// GetMessageW 是阻塞的：没有消息就永远不返回。
    /// 我们的命令走的是 mpsc 通道，通道有数据并不会唤醒 GetMessageW。
    /// 所以发完命令要额外投一个窗口消息把它戳醒，
    /// 醒过来之后在消息处理里顺便把通道排空。
    fn wake(&self) {
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), TRAY_WAKE_MSG, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 窗口过程里能拿到的东西。
struct WndCtx {
    ev_tx: Sender<TrayEvent>,
    cmd_rx: Receiver<Cmd>,
    bot_running: Arc<AtomicBool>,
    bot_live: Arc<AtomicBool>,
}

/// 托盘线程主体。
#[allow(clippy::too_many_arguments)]
fn tray_thread(
    tooltip: &str,
    ev_tx: Sender<TrayEvent>,
    cmd_rx: Receiver<Cmd>,
    hwnd_slot: Arc<AtomicIsize>,
    stop: Arc<AtomicBool>,
    bot_running: Arc<AtomicBool>,
    bot_live: Arc<AtomicBool>,
    ready: Sender<Result<(), String>>,
) {
    // 把线程状态打包传进窗口过程。
    //
    // # 为什么用 Box::into_raw 挂到窗口上而不是全局静态
    //
    // 窗口过程是 extern "system" 函数，签名固定，拿不到闭包捕获。
    // 常规做法是全局静态，但那样第二次 spawn 会互相覆盖。
    let ctx = Box::new(WndCtx {
        ev_tx,
        cmd_rx,
        bot_running,
        bot_live,
    });
    let ctx_ptr = Box::into_raw(ctx);

    let hinstance = HINSTANCE::default();
    let class_name = to_wide("wxlink_tray_class");
    let title = to_wide("wxlink-tray");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        // 重复注册同一个类会失败（第二次 spawn 时），但那不是错误 ——
        // 类已经存在就可以直接用。
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            Some(ctx_ptr as *const core::ffi::c_void),
        )
    };
    let hwnd = match hwnd {
        Ok(h) => h,
        Err(e) => {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            let _ = ready.send(Err(format!("创建托盘隐藏窗口失败: {e}")));
            return;
        }
    };
    hwnd_slot.store(hwnd.0 as isize, Ordering::SeqCst);

    // 按系统托盘小图标尺寸与当前 DPI 加载品牌图标。失败也不致命 —— 没有图标就没有托盘，界面照常用。
    let icon_px = unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CXSMICON, if dpi == 0 { 96 } else { dpi }).max(16)
    };
    let icon = match make_icon(icon_px) {
        Ok(h) => h,
        Err(e) => {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            let _ = ready.send(Err(format!("创建托盘图标失败: {e}")));
            return;
        }
    };

    if let Err(e) = add_or_update_icon(hwnd, icon, tooltip) {
        unsafe {
            let _ = DestroyIcon(icon);
            drop(Box::from_raw(ctx_ptr));
        }
        let _ = ready.send(Err(e));
        return;
    }

    let _ = ready.send(Ok(()));

    // ── 消息循环 ──
    let mut msg = MSG::default();
    loop {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        // 返回值：>0 有消息，0 = WM_QUIT，-1 = 错误
        if got.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // ── 收尾 ──
    //
    // # 顺序有讲究：先摘图标，再销毁窗口，最后才释放 ctx
    //
    // `DestroyWindow` 会**同步**派发 WM_DESTROY / WM_NCDESTROY 给窗口过程。
    // 如果先 `drop(Box::from_raw(ctx_ptr))` 再 DestroyWindow，
    // 那两次派发里 `wnd_proc` 会去读已经释放的内存 —— **use-after-free**。
    //
    // 现在的顺序是对的，但为了让后来人不敢乱动，把这句话写在这里。
    unsafe {
        let nid = make_nid(hwnd, icon, tooltip);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyIcon(icon);
        // WM_NCDESTROY 已经把 GWLP_USERDATA 清 0，
        // 所以这里再释放是安全的：不会有谁再通过窗口取到它。
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        drop(Box::from_raw(ctx_ptr));
    }

    let _ = stop.load(Ordering::SeqCst);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // ★ 第一步：把 CreateWindowExW 传进来的 ctx 指针挂到窗口上。
    //
    // # 这里原来有个让整个托盘失效的 bug
    //
    // `CreateWindowExW` 的最后一个参数 `lpCreateParams` 把 `ctx_ptr` 传进来了，
    // 但窗口过程**从来没处理过它** —— 没有 `WM_NCCREATE` 分支，
    // 也从来没调用 `SetWindowLongPtrW`。
    //
    // 后果：`get_ctx(hwnd)` 读 `GWLP_USERDATA` 永远得到 **0**，
    // 于是每个消息都直接走 `DefWindowProcW` ——
    //
    // - 左键点图标：没反应
    // - 右键点图标：**不弹菜单**
    // - 「显示主窗口」「退出」全部点不动
    //
    // 托盘图标在任务栏上好好显示着，看着完全正常，就是**点不动**。
    // 这类"能看见但用不了"最难查 —— 没有报错、没有日志、图标也画对了。
    //
    // `WM_NCCREATE` 是 Windows 惯例：窗口创建过程中第一个收到的消息之一，
    // `lparam` 是 `CREATESTRUCTW*`，其中的 `lpCreateParams` 就是
    // `CreateWindowExW` 传的那个指针。在这里挂上去，后续所有消息就都能取到。
    if msg == WM_NCCREATE {
        // CREATESTRUCTW 由系统构造，lparam 指向它。
        // 借用只在这一瞬间，立刻取出指针就结束。
        let ptr = unsafe { (*(lparam.0 as *const CREATESTRUCTW)).lpCreateParams as isize };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr) };
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // ★ 销毁时清掉指针：窗口没了之后不该还能读到它。
    if msg == WM_NCDESTROY {
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let ptr = unsafe { get_ctx(hwnd) };
    if ptr == 0 {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let ctx = unsafe { &*(ptr as *const WndCtx) };

    match msg {
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                MENU_SHOW => {
                    let _ = ctx.ev_tx.send(TrayEvent::Show);
                }
                MENU_TOGGLE_BOT => {
                    // 菜单显示的是「当前状态」，点一下就是要切到反面
                    let want = !ctx.bot_running.load(Ordering::SeqCst);
                    let _ = ctx.ev_tx.send(TrayEvent::ToggleBot { running: want });
                }
                MENU_TOGGLE_LIVE => {
                    let want = !ctx.bot_live.load(Ordering::SeqCst);
                    let _ = ctx.ev_tx.send(TrayEvent::ToggleLive { live: want });
                }
                MENU_QUIT => {
                    let _ = ctx.ev_tx.send(TrayEvent::Quit);
                    unsafe { PostQuitMessage(0) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        m if m == TRAY_WAKE_MSG => {
            while let Ok(cmd) = ctx.cmd_rx.try_recv() {
                match cmd {
                    Cmd::SetBotState { running, live } => {
                        ctx.bot_running.store(running, Ordering::SeqCst);
                        ctx.bot_live.store(live, Ordering::SeqCst);
                    }
                    Cmd::Shutdown => unsafe { PostQuitMessage(0) },
                }
            }
            LRESULT(0)
        }
        m if m == TRAY_CALLBACK_MSG => {
            // Win32 Shell_NotifyIconW（uVersion=0）把鼠标事件放在 lparam 低 16 位
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    let _ = ctx.ev_tx.send(TrayEvent::Show);
                }
                WM_RBUTTONUP => {
                    unsafe { show_menu(hwnd, ctx) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 弹右键菜单。
///
/// # 为什么必须 SetForegroundWindow + PostMessage(WM_NULL)
///
/// 这是 Win32 托盘的经典坑：没有 SetForegroundWindow 时，
/// 菜单弹出后**点别处不会消失**，要再点一次托盘图标才行。
/// PostMessage(WM_NULL) 是配套的收尾。
unsafe fn show_menu(hwnd: HWND, ctx: &WndCtx) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let running = ctx.bot_running.load(Ordering::SeqCst);
    let live = ctx.bot_live.load(Ordering::SeqCst);

    let show_text = to_wide("显示主窗口");
    let quit_text = to_wide("退出");

    // bot 项的文案要同时表达「现在是开还是关」和「live 还是 dry-run」。
    // 不做第二个菜单项：托盘菜单越短越好用。
    let label = if running {
        if live {
            "停止自动回复（live 真发）"
        } else {
            "停止自动回复（dry-run）"
        }
    } else {
        "启动自动回复"
    };
    let toggle_text = to_wide(label);

    unsafe {
        let _ = SetForegroundWindow(hwnd);

        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, PCWSTR(show_text.as_ptr()));

        let mut flags = MF_STRING;
        if running {
            flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(menu, flags, MENU_TOGGLE_BOT, PCWSTR(toggle_text.as_ptr()));

        let live_label = if live {
            "live 真发模式（点击切为 dry-run）"
        } else {
            "dry-run 模式（点击切为 live 真发）"
        };
        let live_text = to_wide(live_label);
        let mut live_flags = MF_STRING;
        if live {
            live_flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(
            menu,
            live_flags,
            MENU_TOGGLE_LIVE,
            PCWSTR(live_text.as_ptr()),
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(quit_text.as_ptr()));

        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            let _ = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                None,
            );
        }
        let _ = DestroyMenu(menu);

        // 配套收尾：不投这个空消息，菜单在某些情况下会残留
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    }
}

// ───────────── 图标生成 ─────────────

/// 创建指定像素边长的托盘品牌图标句柄（调用方负责 `DestroyIcon`）。
///
/// 图标像素与设计源见 `brand_icon`；内存兜底走 `CreateIconFromResourceEx` 时只传图标资源位
/// （BITMAPINFOHEADER 起），不传 ICONDIR（见 `docs/lessons/tray-icon-binary-format.md`）。
fn make_icon(size: i32) -> Result<HICON, String> {
    crate::win_icon::load_app_icon_hicon(size).ok_or_else(|| {
        "创建品牌托盘图标失败：exe 图标资源与内存渲染兜底均未返回有效句柄".to_string()
    })
}

// ───────────── 小工具 ─────────────

/// 复用 `wxlink_ipc::to_wide` 转以 0 结尾的 UTF-16（供 Win32 API 使用）。
#[inline]
fn to_wide(s: &str) -> Vec<u16> {
    wxlink_ipc::to_wide(s)
}

/// 组一个 NOTIFYICONDATAW。
fn make_nid(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: TRAY_CALLBACK_MSG,
        hIcon: icon,
        ..Default::default()
    };
    // szTip 是 [u16; 128]：最多 127 个有效字符 + 1 个结尾 0。
    //
    // 一开始写的 take(126) —— 少算了一个。结果第 127 个字符被丢掉，
    // 长提示的最后一位永远显示不出来。单测
    // tooltip_is_truncated_to_fit 抓到了这个 off-by-one。
    let tip: Vec<u16> = tooltip.encode_utf16().take(127).collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

fn add_or_update_icon(hwnd: HWND, icon: HICON, tooltip: &str) -> Result<(), String> {
    let nid = make_nid(hwnd, icon, tooltip);
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
    if !added {
        return Err("Shell_NotifyIconW(NIM_ADD) 失败（可能没有桌面会话）".to_string());
    }
    // 加完之后再 MODIFY 一次：某些 Windows 版本上第一条 TIP 不会立刻生效
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
    Ok(())
}

/// 取窗口上挂的上下文指针。
///
/// GWLP_USERDATA = -21。windows crate 把它包成了 newtype，
/// 不能直接传 -21（类型不匹配），要显式构造。
unsafe fn get_ctx(hwnd: HWND) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_USERDATA};
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as isize }
}

// ───────────── 最小化 / 恢复 ─────────────

/// 把窗口收进托盘（隐藏，不销毁）。
///
/// # 为什么不是「最小化」
///
/// 最小化只是缩到任务栏，窗口还在任务栏上占一个位置。
/// 用户要的「关掉窗口但程序继续跑」是**隐藏**。
pub fn minimize_to_tray(ctx: &eframe::egui::Context) {
    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(false));
}

/// 从托盘恢复窗口。
///
/// # 为什么要同时发三条命令
///
/// Visible(true) 让它回到任务栏；Minimized(false) 防止它恢复成「最小化」状态；
/// Focus 尝试抢焦点（Windows 对后台进程抢焦点有限制，可能静默失败 ——
/// 那也没关系，用户点一下任务栏就好了，比「窗口根本不出现」好得多）。
pub fn restore_window(ctx: &eframe::egui::Context) {
    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_icon_creates_destroyable_hicon() {
        // 只在内存建/销 HICON，不向系统托盘注册图标，无桌面副作用。
        let h = make_icon(32).expect("品牌托盘图标应能创建");
        assert!(!h.0.is_null());
        assert!(unsafe { DestroyIcon(h) }.is_ok());
    }

    #[test]
    fn menu_ids_are_unique() {
        // ID 重复会让「点 A 触发 B」，而且完全没有报错
        let ids = [MENU_SHOW, MENU_TOGGLE_BOT, MENU_TOGGLE_LIVE, MENU_QUIT];
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                assert_ne!(ids[i], ids[j], "菜单 ID 不能重复");
            }
        }
    }

    #[test]
    fn callback_messages_are_in_safe_range() {
        // WM_APP 以下被系统占用，用重了会收到莫名其妙的系统消息
        const {
            assert!(TRAY_CALLBACK_MSG >= WM_APP, "回调消息必须在 WM_APP 之后");
            assert!(TRAY_WAKE_MSG >= WM_APP, "唤醒消息必须在 WM_APP 之后");
        }
        assert_ne!(TRAY_CALLBACK_MSG, TRAY_WAKE_MSG, "两条自定义消息不能撞车");
    }

    #[test]
    fn tooltip_is_truncated_to_fit() {
        let long = "x".repeat(300);
        let nid = make_nid(
            HWND(std::ptr::null_mut()),
            HICON(std::ptr::null_mut()),
            &long,
        );
        // szTip 是 [u16; 128]，最后一位留给结尾 0
        assert_eq!(nid.szTip[126], b'x' as u16, "第 127 个字符应当还在");
        assert_eq!(nid.szTip[127], 0, "最后一位必须是 0，否则字符串不终止");
    }

    #[test]
    fn wide_conversion_appends_nul() {
        let w = to_wide("微信连接器");
        assert_eq!(w.len(), 6, "5 个汉字 + 1 个结尾 0");
        assert_eq!(w[5], 0, "必须带结尾 0，否则 Win32 读越界");
        assert_eq!(w[0], '微' as u16);
    }

    #[test]
    #[ignore = "需要桌面会话，手动跑：cargo test -p wxlink-gui -- --ignored tray_live"]
    fn tray_live_smoke() {
        // 真起一次托盘，确认 Shell_NotifyIconW 成功。
        //
        // 这个测试在 CI / 无桌面环境里会失败，所以标成 ignored；
        // 但它验证的是「窗口+图标真的建出来了」，纯单测覆盖不到。
        let t = Tray::spawn("wxlink 冒烟").expect("托盘应当能起来");
        std::thread::sleep(std::time::Duration::from_millis(500));
        t.set_bot_state(true, false);
        std::thread::sleep(std::time::Duration::from_millis(200));
        // 没有事件是正常的：没点图标
        assert!(t.try_recv().is_none());
        t.shutdown();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    /// 托盘窗口必须真的挂上了 ctx 指针。
    ///
    /// # 这就是那个让托盘"能看见但点不动"的 bug
    ///
    /// `CreateWindowExW` 把 ctx 指针通过 `lpCreateParams` 传进来，
    /// 但窗口过程如果不在 `WM_NCCREATE` 里调 `SetWindowLongPtrW`，
    /// `GWLP_USERDATA` 就永远是 0 —— 后续每条消息都被当成"没有上下文"
    /// 直接走 `DefWindowProcW`。
    ///
    /// 表现为：**图标显示正常，左键右键全都没反应。**
    ///
    /// 纯逻辑测试抓不到（GetWindowLongPtr 需要真窗口），
    /// 所以这条只能真起一个托盘窗口来验证。
    #[test]
    #[ignore = "需要桌面会话，手动跑：cargo test -p wxlink-gui -- --ignored tray_ctx_ptr"]
    fn tray_ctx_ptr_is_installed() {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;

        let t = Tray::spawn("wxlink ctx 测试").expect("托盘应当能起来");
        std::thread::sleep(std::time::Duration::from_millis(500));

        let h = t.hwnd.load(Ordering::SeqCst);
        assert_ne!(h, 0, "托盘窗口句柄必须已就绪");

        let userdata = unsafe { GetWindowLongPtrW(HWND(h as *mut _), GWLP_USERDATA) };
        assert_ne!(
            userdata, 0,
            "GWLP_USERDATA 是 0 = 窗口过程从没挂过上下文，托盘点击会全部失效"
        );

        t.shutdown();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    #[test]
    fn empty_tooltip_is_safe() {
        let nid = make_nid(HWND(std::ptr::null_mut()), HICON(std::ptr::null_mut()), "");
        assert_eq!(nid.szTip[0], 0, "空提示要全 0，不能留脏数据");
    }
}
