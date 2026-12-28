//! wxlink 桌面端入口。
//!
//! 职责只有三件事：开窗口、装中文字体、把 GUI 逻辑交给 app 模块。
//! 真正的界面和线程逻辑都在 app.rs 里 —— 这样测试不需要起窗口。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod brand_icon;
mod copy;
#[cfg(feature = "screenshot")]
mod demo;
mod dto;
mod fmt;
mod net;
mod state;
mod theme;
mod tray;
mod view;
mod win_icon;

use eframe::egui;

/// 单实例互斥体句柄。
///
/// # 为什么需要这个静态变量
///
/// 互斥体必须**一直有人持有**才能起到"已经有实例在跑"的作用。
/// 局部变量在函数返回时会被自动关闭（HANDLE 的 Drop 或进程退出），
/// 那就等于没加锁。
///
/// 存进静态变量 = 持有到进程结束。
static mut INSTANCE_MUTEX: windows::Win32::Foundation::HANDLE =
    windows::Win32::Foundation::HANDLE(std::ptr::null_mut());

/// 确保同一时间只有一个 GUI 实例在跑。
///
/// # 为什么必须做（这不只是"浪费一个进程"）
///
/// 实测：手动起两个 \`wxlink-gui.exe\` 时**两个都能正常显示窗口**，
/// 看起来毫无问题。但它们会：
///
/// 1. **抢同一个托盘窗口类名** \`wxlink_tray_class\` ——
///    \`RegisterClassW\` 第二次失败但被忽略，
///    第二个实例的 \`CreateWindowExW\` 仍能成功（类已存在），
///    于是两个进程的窗口过程挂在**同一个类**上。
/// 2. 两个托盘图标叠在任务栏同一个位置，点哪个都只有一个响应
/// 3. 各自建一条到 engine 的管道连接，engine 的 \`clients\` 计数变成 2
///
/// 实测崩溃：其中一个 GUI 在 11:07 报 \`0xc0000005\`
/// （访问违例，RIP 落在 ntdll，RBP 全 0）。
///
/// 所以：第二个实例直接退出，并把已有窗口叫到前面来。
///
/// # 为什么用命名互斥体而不是文件锁
///
/// 互斥体是内核对象，**进程崩溃时由系统自动释放**。
/// 文件锁在崩溃后会留下锁文件，用户下次启动会看到"已经在运行"
/// 而其实根本没有 —— 那种情况只能手动删文件才能恢复。
fn instance_mutex_name(offline: bool, args: &[String]) -> String {
    if !offline {
        return "wxlink_gui_single_instance".into();
    }
    // 纯离线按数据根目录区分：同一个数据目录只开一个窗口；不同数据目录允许并排打开。
    let root = wxlink_paths::plan_for_args(args)
        .map(|p| p.data_root)
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let key = std::fs::canonicalize(&root)
        .unwrap_or(root)
        .to_string_lossy()
        .to_ascii_lowercase();
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    format!("wxlink_gui_offline_instance_{:016x}", h.finish())
}

fn ensure_single_instance(offline: bool, args: &[String]) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name = wxlink_ipc::to_wide(&instance_mutex_name(offline, args));
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };

    match handle {
        Ok(h) => {
            // CreateMutexW 在已存在时返回句柄并设置 ERROR_ALREADY_EXISTS。
            // 拿不到锁的那一方要立刻退出。
            let err = unsafe { GetLastError() };
            if err == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
                return false;
            }
            // 句柄故意不关：进程活着期间它必须一直持有。
            // 进程退出时系统自动释放。
            //
            // 不能写 std::mem::forget —— HANDLE 是 Copy 类型，
            // forget 只是复制一份丢掉，原值照样在作用域结束时被"忘记"，
            // 效果为 0（编译器会警告）。存进静态变量才是真正持有。
            unsafe { INSTANCE_MUTEX = h };
            true
        }
        Err(_) => {
            // 建不出来（权限受限等）时不阻止启动 —— 宁可有两个实例，
            // 也不要让用户完全打不开界面。
            true
        }
    }
}

fn main() -> eframe::Result<()> {
    // ★ 第一件事：装崩溃 hook。
    //
    // GUI 是 windows_subsystem="windows"，**根本没有控制台** ——
    // panic 消息默认打到 stderr，而这里 stderr 不存在。
    // 加上 release 是 panic="abort"，崩了就是 0xC0000409，
    // 事件日志里只有一个退出码，什么都没有。
    //
    // 现在会写 %TEMP%\wxlink-crash-gui-<pid>.txt。
    wxlink_ipc::crash::install_panic_hook("gui");

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h"))
    {
        println!(
            "wxlink-gui — WxLink 桌面端\n\n用法: wxlink-gui [--offline] [--data-dir <数据目录> | --use-runtime | --config <配置文件>]\n\n--offline     纯离线档案模式：不启动或连接 engine，不读取微信进程，默认进入聊天档案/导入页\n--data-dir    指定数据根目录（档案库与备份默认路径跟随它）\n（--no-default-features 编译的纯离线版始终处于纯离线模式）"
        );
        return Ok(());
    }
    let offline = app::offline_mode_requested(&raw_args);

    // 截图演示进程彼此完全独立（不建网络线程、不起托盘），允许与正在运行的正式界面
    // 同时打开，免得为了截一张假数据图先把用户的窗口关掉。
    #[cfg(feature = "screenshot")]
    let demo_shot = std::env::var_os("WXLINK_GUI_DEMO").is_some();
    #[cfg(not(feature = "screenshot"))]
    let demo_shot = false;
    if !demo_shot {
        // 单实例保护。第二个实例直接退出 —— 详见 ensure_single_instance 的说明。
        if !ensure_single_instance(offline, &raw_args) {
            eprintln!("wxlink-gui 已经在运行了，不再启动第二个实例。");
            return Ok(());
        }
    }

    #[cfg(feature = "screenshot")]
    let inner_size = {
        let mut size = [1280.0, 800.0];
        // 截图夹具可按场景指定视口尺寸（例如配置弹窗默认高 860，默认 800 高窗口会切到底部按钮）。
        if let Ok(raw) = std::env::var("WXLINK_GUI_SHOT_SIZE") {
            if let Some((w, h)) = raw.split_once('x').or_else(|| raw.split_once('X')) {
                if let (Ok(w), Ok(h)) = (w.trim().parse::<f32>(), h.trim().parse::<f32>()) {
                    if w >= 640.0 && h >= 480.0 {
                        size = [w, h];
                    }
                }
            }
        }
        size
    };
    #[cfg(not(feature = "screenshot"))]
    let inner_size = [1280.0, 800.0];

    // 无边框窗口：把系统标题栏（原约 32px 空白条）与品牌/状态栏/页签栏合并成一条顶栏。
    // winit 在 Windows 上只拦截 WM_NCCALCSIZE 去掉非客户区绘制，仍保留 WS_CAPTION / WS_SIZEBOX
    // 样式并自动开启 undecorated_shadow，因此最大化不遮任务栏、Aero Snap 贴边分屏、DWM 阴影与
    // 原生拖拽（ViewportCommand::StartDrag / BeginResize）都照常工作。
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(inner_size)
        .with_min_inner_size([900.0, 560.0])
        .with_decorations(false)
        .with_title(if offline {
            "wxlink — 纯离线档案"
        } else {
            "wxlink — 微信连接器"
        })
        // winit 只把 with_icon 设到 ICON_SMALL；任务栏要的 ICON_BIG 由 win_icon 在窗口就绪后补设。
        .with_icon(egui::IconData {
            rgba: brand_icon::render_rgba(256),
            width: 256,
            height: 256,
        });
    #[cfg(feature = "screenshot")]
    let viewport = if std::env::var_os("WXLINK_SHOT_TO").is_some() {
        // 自动截图时不抢用户键盘焦点、不占任务栏，截完自己关。
        viewport
            .with_active(false)
            .with_taskbar(false)
            .with_position(egui::pos2(12.0, 12.0))
    } else {
        viewport
    };

    let options = eframe::NativeOptions {
        // 1280x800 是「四区域都摆得下」的下限：左栏 250 + 消息区 600
        // 才能让一条 30 字的消息不折成两行。
        viewport,
        // 未开 eframe/clipboard feature 时默认 true 会让 egui-winit 把 Ctrl+V/C/X 吞进内部假剪贴板；
        // 关掉后由 App::raw_input_hook 接真实 Win32 系统剪贴板再翻译成 Paste/Copy/Cut 事件。
        clipboard_shortcuts: false,
        ..Default::default()
    };

    eframe::run_native(
        "wxlink",
        options,
        Box::new(|cc| Ok(Box::new(app::start(&cc.egui_ctx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::instance_mutex_name;

    #[test]
    fn offline_mutex_scopes_per_data_dir_and_host_keeps_one() {
        assert_eq!(
            instance_mutex_name(false, &["--data-dir".into(), "D:/a".into()]),
            "wxlink_gui_single_instance"
        );
        let a1 = instance_mutex_name(true, &["--data-dir".into(), "D:/a".into()]);
        let a2 = instance_mutex_name(true, &["--data-dir".into(), "D:/a".into()]);
        let b = instance_mutex_name(true, &["--data-dir".into(), "D:/b".into()]);
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }
}
