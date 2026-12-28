//! wxlink-payload —— 注入到 Weixin.exe 的 DLL。
//!
//! # 安全约束（每一条都是事故换来的）
//!
//! 1. **DllMain 只做最轻的事** —— 只 CreateThread，其余全在独立线程做。
//! 2. **不能 panic** —— 所有入口用 `catch_unwind` 兜住。
//! 3. **不 hook 任何函数** —— 之前所有崩溃都来自 hook。
//! 4. **单次模式自己卸载** —— FreeLibraryAndExitThread，不留残留。
//!
//! # 两种工作模式（2026-11-12 加）
//!
//! | 模式 | 触发 | 生命周期 | 何时用 |
//! |---|---|---|---|
//! | **单次**（默认） | 宿主注入 | 处理完一个请求就 `FreeLibraryAndExitThread` | 一切常规场景 |
//! | **常驻** | `%TEMP%\wxlink-resident.on` 存在 | 泵线程循环等活，持续驻留直到 shutdown、关闭常驻开关或宿主退出（不空闲自动卸载；通道2 或本体增强桥接另在心跳超时且 E8 仍挂着或桥接心跳已武装时按 `heartbeat_timeout_ms` 自卸） | 发送复用、批量导出等 |
//!
//! ## 常驻模式解决什么
//!
//! 单次模式下**每次操作 = 一次 LoadLibrary + 一次 FreeLibrary**。
//! bot 监控每 300ms~2s 一轮，一天几万次注入。这不只是慢 ——
//! 每次注入都要在微信进程里执行一遍我们的代码、扫一遍内存找 sqlite 句柄。
//!
//! 常驻模式下：注入 1 次，之后所有请求都走「写文件 → 泵线程捡到 → 执行」。
//! 而且 **sqlite 句柄只 discover 一次**，长期缓存复用。
//!
//! ## 为什么这不是「删掉 FreeLibraryAndExitThread」那么简单
//!
//! 2026-11-12 实测确认（`wxlink modules` 命令，20 次注入前后模块数都是 0）
//! **假设 A 成立：每次注入都真的卸载了**。所以：
//!
//! - 卸载能力是**存在的** —— 常驻的退出路径可以复用同一个调用
//! - 但常驻会引入 4 个新状态（泵线程 / 心跳 / 失效检测 / 卸载时机），
//!   每一个都是静默失败面。所以必须：
//!   1. 默认关闭（`resident = false`）
//!   2. 有显式卸载入口（`wxlink_shutdown.on` 标志文件）
//!   3. 宿主探测不到心跳要能**立即降级**回单次注入
//!   4. 请求要能 **claim**（原子占位），防止两条路径重复执行同一条消息
//!
//! 详细分析见 `docs/RESIDENT-INJECTION-FEASIBILITY.md`。

#![cfg(windows)]

mod ops;
mod qt_ui;
mod recall_hook;
mod reflective;
mod thread;
mod watchdog;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HINSTANCE, TRUE};
use windows::Win32::System::LibraryLoader::FreeLibraryAndExitThread;
use windows::Win32::System::Threading::{CreateThread, Sleep, THREAD_CREATION_FLAGS};

use wxlink_probe::payload_ipc as ipc;

static BUSY: AtomicBool = AtomicBool::new(false);

/// 泵线程是否应该退出。收到 shutdown 标志时置 true。
static STOP: AtomicBool = AtomicBool::new(false);

/// 当前实例是否正持有常驻泵循环运行（供防撤回安装校验，防止单次模式装完即卸）。
static RESIDENT_PUMP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// DLL 被加载的时刻，用于日志里的相对时间戳。
///
/// 每次注入都是「新的 DLL 实例」，所以静态变量天然就是本次注入的起点。
/// **注意**：常驻模式下这个静态变量也是新的 —— 如果宿主因为探测失败
/// 又注入了一次，会得到**第二个模块实例**，两个实例的静态变量互不可见。
/// 这就是为什么「防重复执行」必须靠**文件 claim**，不能靠静态标志。
static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// 当前 payload DLL 的模块句柄，用于相对自身位置定位 profiles 目录。
static SELF_HINST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 返回当前注入 DLL 所在目录，供未下发 `profiles_dir` 时向上探测 `profiles/`。
///
/// 反射加载时 `GetModuleFileNameW` 会失败（模块不在 PEB 模块表里），返回 `None`
/// 后由调用方/宿主下发的 `profiles_dir` 兜底。
pub(crate) fn self_module_dir() -> Option<std::path::PathBuf> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;

    let raw = SELF_HINST.load(Ordering::Relaxed);
    if raw == 0 {
        return None;
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(HMODULE(raw as *mut c_void), &mut buf) };
    if n == 0 {
        return None;
    }
    let p = String::from_utf16_lossy(&buf[..n as usize]);
    std::path::Path::new(&p).parent().map(|x| x.to_path_buf())
}

/// 距本次注入开始过了多少毫秒。
///
/// 用来**定位耗时**：宿主只看到总时长，看不出是 LoadLibrary 慢、
/// 还是 discover 慢、还是 SQL 慢。加了这个之后日志直接给出答案。
fn since_start_ms() -> u128 {
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
}

#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _r: *mut c_void) -> BOOL {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        // 记下起点和自身模块句柄，并标记已进入 DllMain（供反射 boot 判断 worker 启动路径）。
        let _ = START.set(std::time::Instant::now());
        SELF_HINST.store(hinst.0 as usize, Ordering::Relaxed);
        reflective::mark_dllmain_entered();
        // ★ 不要用一次性标志拦截后续注入。
        //
        // 踩过的坑：DLL 一旦被 LoadLibrary 加载过就一直留在进程里
        // （我们没能力可靠卸载它），如果 DllMain 里用 STARTED 标志只跑一次，
        // 后续所有注入都会静默失败 —— 表现是"日志空、宿主超时"。
        //
        // 【2026-11-12 更正】上面这段结论现在**已经被实测证伪**：
        // `wxlink modules` 显示 20 次注入前后模块数都是 0，
        // 说明 FreeLibraryAndExitThread 确实成功了，DLL 每次都真的卸载了。
        //
        // 但"不用一次性标志"这个做法仍然是对的 —— 因为常驻模式下
        // 宿主探测失败会重新注入，那时确实需要新实例接手。
        //
        // 现在的做法：每次都起线程，用 BUSY 防止并发执行。
        // 线程做完后：单次模式调 FreeLibraryAndExitThread；
        //            常驻模式进泵循环，直到 shutdown。
        // 反射模式：活跃线程计数在控制页初始化时按「boot + 本条 worker」= 2
        // 计好（boot 线程在调入口前已建好控制页），DllMain 不需要再加；只有
        // CreateThread 失败时才把 worker 这份减回去。
        unsafe {
            let mut tid = 0u32;
            match CreateThread(
                None,
                0,
                Some(worker),
                Some(hinst.0),
                THREAD_CREATION_FLAGS(0),
                Some(&mut tid),
            ) {
                // ★ CreateThread 返回的线程句柄**归调用方所有**，必须关。
                //
                // 不关的后果：每注入一次就永久泄漏一个线程内核对象。
                // 实测 300 次注入 -> 微信进程句柄 +300（2860 -> 3160），
                // 冷却 30 秒只回落 2 个，是**确定性的线性泄漏**。
                //
                // 为什么看不出来：泄漏在内核对象池（句柄表），
                // 不进用户态的私有字节/工作集 —— 所以"微信内存"那一列纹丝不动，
                // 只有句柄计数在涨。
                //
                // 关句柄不影响线程运行：句柄只是引用，
                // 线程自己跑完后由内核回收（worker 里会 FreeLibraryAndExitThread）。
                Ok(h) => {
                    let _ = CloseHandle(h);
                }
                Err(_) => {
                    // 线程没起来就没人干活，宿主自然会走超时分支报错。
                    //
                    // ★ 这里**故意不记日志**：DllMain 执行时加载器锁还没释放，
                    //   在锁内做文件 IO 可能再次触发模块加载而死锁 —— 那是
                    //   微信直接卡死，比少一行日志严重得多。
                    //
                    // 反射模式下把没起来的 worker 那份计数减回去，否则镜像永远
                    // 不会释放（泄漏一份镜像）。
                    if reflective::is_reflective() {
                        reflective::cancel_pending_worker();
                    }
                }
            }
        }
    }
    TRUE
}

unsafe extern "system" fn worker(param: *mut c_void) -> u32 {
    // 反射模式下 worker 是裸 CreateThread 起的线程，没有加载器分配的 TLS 槽位；
    // 入口先装上本模块的 TLS 块，才能执行后面的 std 代码/panic 兜底。
    // 失败时绝不能碰任何 std 代码或调 leave_thread()（否则越界踩坏加载器 TLS 向量）。
    if !reflective::enter_thread() {
        if reflective::is_reflective() {
            reflective::release_image_and_exit();
        }
        let h = param as isize;
        if h != 0 {
            FreeLibraryAndExitThread(HINSTANCE(h as *mut c_void), 1);
        }
        return 1;
    }
    // 防止并发注入时多个线程同时干活（会互相覆盖响应文件）
    if BUSY.swap(true, Ordering::SeqCst) {
        log("另一个线程正在执行，本线程退出");
        // 也要 FreeLibrary（因为我们持有过一次加载引用）
        let h = param as isize;
        if reflective::is_reflective() {
            reflective::leave_thread();
            reflective::release_image_and_exit();
        }
        reflective::leave_thread();
        if h != 0 {
            FreeLibraryAndExitThread(HINSTANCE(h as *mut c_void), 0);
        }
        return 0;
    }

    // ★ 兜住 panic，而且**必须把 panic 说什么记下来**。
    //
    // # 踩过的盲区
    //
    // 原来是 `let _ = catch_unwind(|| run());` —— 把 panic 整个吞掉，
    // 连 payload 都不读。于是 payload 内部一旦 panic：
    //
    //   - 宿主看到的是「等响应超时」
    //   - payload 日志里只有「=== payload start ===」然后就没了
    //   - **panic 说了什么、在哪一行，一个字都没留**
    //
    // 这和 engine 的 abort 是同一类问题：崩了，但现场是空的。
    // 区别只是这里进程还活着（微信没崩），所以更有机会记下来。
    //
    // # 为什么这里能拿到完整信息而 engine 不能
    //
    // release 带 `strip = true`，调用栈里的符号被剥掉了，只剩
    // `std::fs::impl$37::next` 这种。但 location（文件:行号）和
    // panic 消息**不依赖符号表** —— 它们是编译期嵌进去的。
    // 这两样恰好就是排查最需要的。
    let result = std::panic::catch_unwind(|| {
        run();
    });

    let panicked = result.is_err();
    if let Err(payload) = result {
        // payload 可能是 &str 也可能是 String，两种都要认
        let msg = if let Some(m) = payload.downcast_ref::<&str>() {
            (*m).to_string()
        } else if let Some(m) = payload.downcast_ref::<String>() {
            m.clone()
        } else {
            "<非字符串 panic payload>".to_string()
        };

        log(&format!("!!! payload 内部 panic: {msg}"));

        // 写一份独立报告到 %TEMP%，和宿主侧的崩溃报告同一套命名，
        // 便于「一次事故只看一个地方」。
        //
        // 注意：**不能**用 crash::install_panic_hook。
        // 这个 DLL 在微信进程里，装全局 hook 会影响微信自己 ——
        // 安全红线：payload DLL 只能读写内存和已有 DB 连接，
        // 不做任何越界的事。这里只写一个自己的文件，是安全的。
        let path =
            std::env::temp_dir().join(format!("wxlink-crash-payload-{}.txt", std::process::id()));
        let body = format!(
            "=== payload 内部 panic ===\n\
pid:  {}\n\
线程: {}\n\
消息: {}\n\
\n注：payload 在微信进程内，不能装全局 panic hook（会干扰微信）。\n\
所以这里没有调用栈，只有 panic 消息。\n\
调用栈请参考 %TEMP%\\wxlink-payload.log 里崩溃前最后几步。\n",
            std::process::id(),
            "<worker>",
            msg
        );
        let _ = std::fs::write(&path, body);
        log(&format!("崩溃报告已写: {}", path.display()));
    }

    // 在任何 FreeLibraryAndExitThread / 反射卸载之前的最后闸门（放在 catch_unwind 之外，
    // 保证即使 debug/test 构建发生异常 unwind 也绝不绕过卸载红线）。
    // 若 Call-site E8 仍指向我们的代码且无法还原，宁可让 DLL 以纯放行模式永久驻留，也绝不卸载代码页。
    let mut unload_retry_count: u64 = 0;
    loop {
        if recall_hook::prepare_dll_unload() {
            break;
        }
        if unload_retry_count.is_multiple_of(60) {
            log(&format!(
                "防撤回 E8 原字节未能还原（第 {} 次重试）：为防悬空 E8 跳转，DLL 保持纯放行驻留并持续重试还原，拒绝卸载",
                unload_retry_count + 1
            ));
        }
        unload_retry_count = unload_retry_count.saturating_add(1);
        std::thread::sleep(std::time::Duration::from_millis(1000));
    }

    qt_ui::release_pump_buffers();

    BUSY.store(false, Ordering::SeqCst);
    log("self-unloading");

    // 正常路径已在 serve_one() 里同步 join 看门狗；仅在异常提前 unwind 时留短暂退让余量
    if panicked {
        Sleep(250);
    }

    let h = param as isize;
    if reflective::is_reflective() {
        // 反射加载下 worker 是镜像里的最后一个活跃线程：先删存活标记（删文件
        // 要走 std，必须在 TLS 还装着时做），再还原 TLS，最后跳镜像外机器码
        // 递减计数并卸载镜像。
        let base = SELF_HINST.load(Ordering::Relaxed);
        reflective::remove_state(base);
        reflective::leave_thread();
        reflective::release_image_and_exit();
    }
    reflective::leave_thread();
    if h != 0 {
        FreeLibraryAndExitThread(HINSTANCE(h as *mut c_void), 0);
    }
    0
}

/// 入口：决定走单次模式还是一次请求就走。
///
/// # 常驻模式的判定
///
/// 只看**文件标志**（`%TEMP%\wxlink-resident.on`）。payload 读不到
/// 宿主的命令行和环境变量，文件是唯一能传递意图的通道。
fn run() {
    log("=== payload start ===");

    // 反射模式：单次模式在这里写实例标记；常驻模式等拿到 ResidentGuard 后再写，
    // 避免抢锁失败的自退实例先挂出假 resident 标记遮蔽标准模块。
    let is_resident_intent = ipc::paths::resident_flag().is_file();
    if reflective::is_reflective() {
        if !is_resident_intent {
            reflective::write_state(SELF_HINST.load(Ordering::Relaxed), false);
        }
        log("反射加载模式");
    }

    let mut wd = spawn_watchdog();

    if is_resident_intent {
        log("常驻模式：进入泵循环");
        run_resident(&wd);
    } else {
        run_once(&wd);
    }

    wd.stop();
}

/// 找一条待处理请求，claim 并执行；处理了返回 `Some(id)`。
///
/// 单次模式和常驻泵循环共用这一条「找 → 幂等检查 → claim → 执行」路径。
fn serve_pending(wd: &watchdog::Watchdog) -> Option<u64> {
    let (req, req_id) = find_pending_request()?;

    // 幂等：同一 id 已执行过就跳过（常驻重复注入 / 共享请求目录时防双执行）
    if ipc::paths::resp_done(req_id).is_file() {
        log(&format!("id={req_id} 已执行过，跳过"));
        return None;
    }
    // claim：create_new 原子占位，防止泵线程和另一条执行路径撞上同一请求
    if !claim_request(req_id) {
        log(&format!("id={req_id} 已被其他执行者 claim，跳过"));
        return None;
    }

    serve_one(req, req_id, wd);
    Some(req_id)
}

/// 单次模式：处理一个请求就返回（外面会卸载 DLL）。
///
/// 这条路**和改造前完全一致** —— 常驻出任何问题，回退到这里行为不变。
fn run_once(wd: &watchdog::Watchdog) {
    match serve_pending(wd) {
        Some(id) => log(&format!("req id={id}")),
        None => log("没有待处理请求"),
    }
}

/// 常驻泵循环：持续驻留直到显式关闭（shutdown 标志、常驻开关被关、STOP 信号）或宿主退出。
///
/// 2026-12-24 起**取消空闲自动卸载**（原先空闲 30 秒自行退出卸载）：手动聊天间隔常超过
/// 30 秒，而读消息走零注入快照不给泵续命，空闲卸载会把「开一次常驻」退化成「每隔一会儿
/// 就 FreeLibrary、下次发送又重新 LoadLibrary」，反而增加反复注入次数。
/// 现在卸载只在明确不再要常驻时发生，仍复用同一条干净退出路径：先停并 join 心跳线程 →
/// 删心跳文件 → 返回外层 worker 调 `FreeLibraryAndExitThread`。
///
/// # 为什么每轮只处理**一个**请求就回去睡
///
/// 处理完一个就重扫目录，能及时发现 shutdown 标志。
/// 一次处理多个的话，用户在批处理期间点"停止"要等很久。
///
/// # 为什么要写心跳
///
/// 宿主靠心跳判断「DLL 还活着」。见文件头第 2 条。
///
/// # ★ 单实例保证（命名互斥体）—— 这是踩出来的
///
/// 2026-11-12 实测踩到一个严重后果：宿主删掉心跳文件（模拟 DLL 失联）后，
/// 判定"DLL 死了"于是**又注入了一份**。但旧的泵线程根本没死 ——
/// 它下一轮就重新写了心跳。结果：
///
/// ```text
/// 模块总数 145（正常 143 + 我们 2 份）
/// 日志里 3 条「常驻泵线程启动」
/// ```
///
/// 多个泵线程同时在扫同一个 req 目录，会抢同一个请求。虽然 `claim_request`
/// 挡住了重复执行，但：
/// 1. 每个多出来的实例都占一份 600KB 模块内存
/// 2. 每个都在高频轮询请求目录 → 微信变卡
/// 3. 卸载时只能清掉最后一个（`STOP` 是每实例独立的静态变量）
///
/// # 为什么不用静态变量
///
/// 静态变量**每份模块实例各有一份**。第二份实例的 `STOP` 是全新的 false，
/// 它看不到第一份的设置。这就是为什么这里必须用**进程级**的命名互斥体 ——
/// 内核对象在整个进程内唯一，跨模块实例共享。
///
/// # 拿不到互斥体的那个实例怎么办
///
/// **立刻退出并卸载自己**。它不该存在：
/// - 已有泵线程在干活，多一个只会抢资源
/// - 但如果它悄悄退出不卸载，就变成模块泄漏
///
/// 所以这里返回 `false`，由调用方走正常的卸载路径。
/// 解析托管宿主文件 JSON 里的 `pid`（非正整数或非法 JSON 返回 `None`）。
fn parse_owner_pid(text: &str) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let pid = v.get("pid")?.as_u64()?;
    u32::try_from(pid).ok().filter(|p| *p > 0)
}

/// 宿主进程句柄的 RAII 守卫：持有期间句柄不会泄漏，Drop 时关闭。
///
/// 用**内核进程句柄**做存活判断（`WaitForSingleObject(h, 0)`），而不是每次按 PID 去
/// `OpenProcess`：句柄在打开那一刻就绑定那个具体的进程内核对象，宿主死后句柄立即变成
/// 有信号状态，即便 Windows 之后把同一个 PID 数字分给别的进程也绝不会误判。
struct OwnerProcessGuard(Option<windows::Win32::Foundation::HANDLE>);

impl OwnerProcessGuard {
    fn has_exited(&self) -> bool {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        match self.0 {
            Some(h) => {
                let r = unsafe { WaitForSingleObject(h, 0) };
                r == WAIT_OBJECT_0
            }
            None => false,
        }
    }
}

impl Drop for OwnerProcessGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            // SAFETY: h 由本守卫唯一持有，take() 保证只关闭一次。
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
    }
}

/// 打开托管宿主句柄；返回 `(守卫, 宿主在启动前是否已死)`。
///
/// - 没有 owner 文件（CLI `resident on` 等非托管常驻）：`has_exited` 恒 false，不监视任何宿主。
/// - 有 owner 文件但进程已退出/打不开：返回 `owner_dead = true`，调用方直接不启动泵循环。
fn open_owner_guard() -> (OwnerProcessGuard, bool) {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    let Ok(text) = std::fs::read_to_string(ipc::paths::resident_owner()) else {
        return (OwnerProcessGuard(None), false);
    };
    let Some(pid) = parse_owner_pid(&text) else {
        log("宿主身份文件内容损坏，按非托管常驻处理（不做宿主退出自卸）");
        return (OwnerProcessGuard(None), false);
    };
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(h) => {
            let g = OwnerProcessGuard(Some(h));
            let dead = g.has_exited();
            (g, dead)
        }
        Err(_) => {
            log(&format!(
                "打不开宿主 engine 进程（pid={pid}），说明宿主已退出"
            ));
            (OwnerProcessGuard(None), true)
        }
    }
}

fn run_resident(wd: &watchdog::Watchdog) {
    let wechat_pid = std::process::id();

    // ---------- 单实例门禁 ----------
    let _guard = match ResidentGuard::acquire() {
        Some(g) => g,
        None => {
            log("已有常驻泵线程在跑，本实例直接退出（避免多份模块抢请求）");
            // 关键：必须**等一会儿再让心跳落盘**。
            //
            // 如果这里立刻退出，宿主的心跳仍然由第一个实例维护，
            // 不会有任何问题。但如果直接返回，调用方会 FreeLibrary，
            // 而第一个实例的模块是**不同路径**的副本，互不影响。
            return;
        }
    };

    // 托管宿主存活检查（在写心跳和进入泵循环之前）：
    // 若 owner 文件存在但 owner engine 已退出/被强杀，绝不启动泵或写心跳，直接返回让外层卸载自己。
    let (owner_guard, owner_dead) = open_owner_guard();
    if owner_dead {
        log("托管宿主 engine 已退出，本实例不进入常驻泵，直接卸载");
        return;
    }

    RESIDENT_PUMP_ACTIVE.store(true, Ordering::SeqCst);
    log(&format!("常驻泵线程启动 (微信 pid={wechat_pid})"));

    // 确认持有 ResidentGuard 且宿主存活后再写反射 resident 存活标记。
    if reflective::is_reflective() {
        reflective::write_state(SELF_HINST.load(Ordering::Relaxed), true);
    }

    // 唤醒事件：宿主写完请求文件后 SetEvent，本线程 WaitForSingleObject 立刻醒来。
    // 它只是加速信号 —— 建不出来（或宿主没设）时靠带超时的等待兜底，文件仍是唯一事实来源。
    let wake = WakeEvent::create_or_open(wechat_pid);
    log(if wake.is_some() {
        "唤醒事件已就绪"
    } else {
        "唤醒事件不可用，退化为定时轮询"
    });

    // 先写一次心跳 —— 宿主注入后立刻会来读，不能让它等一个周期。
    write_heartbeat(wechat_pid, 0);
    // served 由泵线程递增，独立心跳线程只读它。心跳必须在慢请求执行期间也持续
    // 更新，否则合法的 3~5 秒查询会让宿主误判“泵死了”并多余地重新 LoadLibrary。
    let served = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut heartbeat = HeartbeatGuard::spawn(wechat_pid, served.clone());
    let mut last_hb = std::time::Instant::now();
    let mut overlays_cleared_on_exit = false;
    let mut unload_gate_done = false;

    loop {
        // ---------- 退出条件 1：显式卸载标志 ----------
        if ipc::paths::shutdown_flag().is_file() {
            log("收到 shutdown 标志，泵线程退出");
            break;
        }
        // ---------- 退出条件 2：常驻开关被关掉了 ----------
        //
        // 用户改了配置（resident = false）或者删了标志文件 ——
        // 这说明他们不想常驻了，主动退回单次模式。
        if !ipc::paths::resident_flag().is_file() {
            log("常驻开关已关闭，泵线程退出");
            break;
        }
        // ---------- 退出条件 3：进程级停止信号 ----------
        if STOP.load(Ordering::SeqCst) {
            log("收到停止信号，泵线程退出");
            break;
        }
        // ---------- 退出条件 5：桥接心跳超时（E8 仍挂着或本体增强桥接心跳已武装，且超时配置 >0）----------
        // 与注入保活同理：桥接活着就持续 drain 续心跳（无人撤回也不脱防）；桥接崩溃/卡死失联超时
        // 则由泵线程自己走卸载出口自卸，不依赖外部再发卸载命令。
        if crate::recall_hook::heartbeat_timeout_expired() {
            log("通道2 桥接心跳超时未续，泵线程自动卸载（清角标、还原 E8 并自卸 DLL）");
            let base = weixin_base().unwrap_or(0);
            crate::ops::cleanup_recall_guard_for_pump_unload(base);
            overlays_cleared_on_exit = true;
            unload_gate_done = true;
            break;
        }
        // ---------- 退出条件 4：托管宿主 engine 已退出（含正常退出/强杀/崩溃） ----------
        //
        // 只对 engine 托管常驻生效（owner_guard 内有句柄）；非托管 CLI 常驻句柄为 None 恒 false。
        // 句柄在内核态随宿主进程终止立即信号化，这里最多 250ms 醒来看一次即可发现。
        if owner_guard.has_exited() {
            log("托管宿主 engine 已退出/被终止，常驻泵自动卸载");
            break;
        }

        // ---------- 干活 ----------
        let mut did_work = false;
        if let Some(req_id) = serve_pending(wd) {
            logv(&format!("[常驻] 处理 req id={req_id}"));
            served.fetch_add(1, Ordering::Relaxed);
            did_work = true;
        }

        // 正常由独立线程每 250ms 刷新；它启动失败、或启动后因私有 TLS 安装失败等原因早退时，
        // heartbeat 仍是 Some，若不查线程存活就会永远不再写心跳，5s 后宿主误判泵死触发反复重注。
        let hb_dead = heartbeat.as_ref().is_none_or(|hb| !hb.is_running());
        if hb_dead && (did_work || last_hb.elapsed() >= std::time::Duration::from_secs(1)) {
            write_heartbeat(wechat_pid, served.load(Ordering::Relaxed));
            last_hb = std::time::Instant::now();
        }

        if did_work {
            // 有活就直接下一轮（不留延迟，快速响应连续请求）
            continue;
        }

        // ---------- 空闲等待 ----------
        //
        // 请求/响应文件都在专用子目录 `%TEMP%\wxlink-ipc`（平时 0~2 个文件），
        // 每轮重扫一次的成本可以忽略；这里只等唤醒事件，最多等 250ms 醒来一次
        // 检查退出标志和刷新心跳。事件不可用时退化为 15ms 轮询。
        match &wake {
            Some(w) => {
                let _ = w.wait(250);
            }
            None => std::thread::sleep(std::time::Duration::from_millis(15)),
        }
    }

    // 必须先停并 join 心跳线程，再删心跳/卸载代码页。否则它可能在删除后补写
    // 一份假心跳，或在 FreeLibrary 后访问已卸载代码。
    if let Some(hb) = heartbeat.as_mut() {
        hb.stop();
    }

    // 泵无论因何种原因退出（主动停机、owner 退出、心跳超时、关常驻开关），都把留在微信界面上的
    // 本工具 Qt 标签清干净，避免模块卸载后留下永不刷新的冻结标签。E8 还原仍由下方外层闸门把关。
    // 若心跳超时分支已完成清理则不重复触发第二次 GUI 遍历。
    if !overlays_cleared_on_exit {
        let exit_base = weixin_base().unwrap_or(0);
        crate::ops::clear_qt_overlays_for_pump_exit(exit_base);
    }
    let _ = unload_gate_done;
    log(&format!(
        "=== 常驻泵线程结束（共处理 {} 个请求）===",
        served.load(Ordering::Relaxed)
    ));

    // 清理状态文件 —— 不清理的话宿主会一直以为 DLL 还活着。
    //
    // ★ 必须在**卸载之前**删。卸载之后这个线程的代码页就没了。
    let _ = std::fs::remove_file(ipc::paths::resident_state(wechat_pid));
    RESIDENT_PUMP_ACTIVE.store(false, Ordering::SeqCst);
    log("心跳文件已删除");
}

/// 独立心跳线程的 RAII 守卫：慢请求阻塞泵线程时仍每 250ms 刷新 mtime。
///
/// 它只证明常驻实例仍在运行，不把心跳当业务完成证明。卸载前必须 `stop()`/Drop
/// join；否则线程可能在 DLL 卸载后跑代码。线程启动失败时返回 None，泵线程回退
/// 到旧的在每轮空闲/完成时写心跳，不影响功能。
struct HeartbeatGuard {
    stop: Arc<AtomicBool>,
    handle: Option<crate::thread::JoinHandle>,
}

impl HeartbeatGuard {
    fn spawn(wechat_pid: u32, served: Arc<std::sync::atomic::AtomicU64>) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        // 不能用 std::thread：反射加载下模块没有静态 TLS 块，std 线程句柄会访问空 TLS。
        let handle = crate::thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                write_heartbeat(wechat_pid, served.load(Ordering::Relaxed));
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        })?;
        Some(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// 心跳线程句柄存在且线程尚未退出时才算在运行（覆盖启动后 TLS 失败立即退出的假存活）。
    fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.join();
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 常驻泵的唤醒事件（Windows 自动重置命名事件，名字由 `ipc::paths::wake_event_name` 派生）。
///
/// 自动重置语义：`SetEvent` 后第一个 `WaitForSingleObject` 立刻返回并把事件清回未触发；
/// 连续多次 `SetEvent` 只会折叠成一次唤醒 —— 没关系，泵线程醒来后会把请求目录
/// 重新扫一遍直到没有待处理请求，丢失的只是多余的唤醒次数。
struct WakeEvent(HANDLE);

impl WakeEvent {
    fn create_or_open(pid: u32) -> Option<Self> {
        use windows::core::HSTRING;
        use windows::Win32::System::Threading::CreateEventW;
        let name = HSTRING::from(ipc::paths::wake_event_name(pid));
        // 宿主若先 OpenEventW 失败会跳过唤醒，所以这里由 payload 负责创建。
        let h = unsafe { CreateEventW(None, false, false, &name) }.ok()?;
        Some(Self(h))
    }

    /// 最多等 `ms` 毫秒；被 `SetEvent` 唤醒返回 true，超时返回 false。
    fn wait(&self, ms: u32) -> bool {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for WakeEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 常驻泵线程的单实例守卫（Windows 命名互斥体）。
///
/// # 为什么必须是**内核对象**，不能是静态变量
///
/// 每份 DLL 模块实例有自己独立的静态变量。宿主重复注入时，
/// 第二份实例的 `static` 是全新的 —— 它看不到第一份的状态，
/// 于是两条泵线程并行跑。实测过：模块数从 1 变 2，日志里出现
/// 3 条「常驻泵线程启动」。
///
/// 命名互斥体是**内核对象**，名字在进程内唯一。第二个实例
/// `CreateMutexW` 会拿到 `ERROR_ALREADY_EXISTS`，据此拒绝启动。
///
/// # 名字为什么带进程 pid
///
/// 互斥体名字是**系统全局**的（`Local\` 前缀限制在当前会话）。
/// 如果两个微信实例同时开着，不带 pid 会导致第二个微信的 payload
/// 抢不到互斥体 —— 那是错的，两个微信各自都该有自己的泵线程。
///
/// # 为什么用 `Local\` 前缀
///
/// `Local\` 限定在当前登录会话的命名空间，不需要额外权限。
/// 不带前缀会落到 `Global\`，那需要 `SeCreateGlobalPrivilege`，
/// 普通用户没有 —— 会直接失败。
///
/// # Drop 里不 `ReleaseMutex`
///
/// 我们用的是「存在即占用」语义（create + 检查 ALREADY_EXISTS），
/// 不是「加锁/解锁」语义。持有句柄就等于占用，所以只要
/// `CloseHandle`（Drop 里自动做）。
struct ResidentGuard {
    handle: isize,
}

impl ResidentGuard {
    /// 尝试成为唯一的常驻实例。已经有别的实例时返回 `None`。
    fn acquire() -> Option<Self> {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;

        let name = HSTRING::from(ipc::paths::resident_mutex_name(std::process::id()));

        // bInitialOwner = false：我们不用拥有者语义，只用「名字是否已存在」
        let h = unsafe { CreateMutexW(None, false, &name) }.ok()?;

        let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already {
            // 别人已经有了 —— 我们拿到的是一个指向**同一个**互斥体的新句柄，
            // 必须关掉，否则泄漏一个内核句柄。
            unsafe {
                let _ = CloseHandle(h);
            }
            return None;
        }

        Some(Self {
            handle: h.0 as isize,
        })
    }
}

impl Drop for ResidentGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(
                    windows::Win32::Foundation::HANDLE(self.handle as *mut c_void),
                );
            }
        }
    }
}

/// 原子写响应并打 `.done` 标记（`.tmp` -> rename 确保宿主不会读到半截 JSON）。
fn write_response(req_id: u64, resp: &ipc::Response) -> bool {
    let _ = ipc::paths::ensure_ipc_dir();
    let out = ipc::paths::resp(req_id);
    let tmp = out.with_extension("json.tmp");
    let Ok(s) = serde_json::to_string(resp) else {
        return false;
    };
    if std::fs::write(&tmp, s).is_err() {
        return false;
    }
    if std::fs::rename(&tmp, &out).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    let _ = std::fs::write(ipc::paths::resp_done(req_id), b"ok");
    true
}

/// 看门狗超时秒数：超时只写响应，绝不 ExitProcess（杀微信比卡住更糟）。
const WATCHDOG_SECS: u64 = 45;

/// 创建一个常驻看门狗线程并记日志。
fn spawn_watchdog() -> watchdog::Watchdog {
    let secs = WATCHDOG_SECS;
    let wd = watchdog::Watchdog::spawn(std::time::Duration::from_secs(secs), move |req_id| {
        log(&format!("!!! 看门狗触发：>{secs} 秒"));
        let resp = ipc::Response::err(
            req_id,
            "timeout",
            format!("payload 执行超过 {secs} 秒仍未完成（可能卡在微信内部）"),
        );
        let _ = write_response(req_id, &resp);
    });
    log(&format!("看门狗已启动（{secs} 秒）"));
    wd
}

/// 处理一个请求（单次和常驻共用）。
///
/// 调用方必须**已经 claim 过**这个 id。
fn serve_one(req: ipc::Request, req_id: u64, wd: &watchdog::Watchdog) {
    wd.arm(req_id);

    // 高频常驻轮询操作（0.3s drain / 1s Qt 行查询与标签同步）正常完成路径改走 logv，
    // 避免 24 小时往 %TEMP%\wxlink-payload.log 写超百万行并制造 12+ 次/秒磁盘 open/append/close。
    let high_freq_poll = matches!(
        req.op,
        ipc::Op::RecallGuardDrain
            | ipc::Op::QtQueryChatRows
            | ipc::Op::QtSyncEnhance { .. }
            | ipc::Op::QtSyncBadges { .. }
    );

    // ---------- 执行 ----------
    let t_exec = std::time::Instant::now();
    let resp = execute_safe(base_or_zero(), &req, req_id);
    logv(&format!("execute 耗时 {:?}", t_exec.elapsed()));

    // ---------- 裁决：看门狗是否已抢先写了超时响应 ----------
    // disarm 在状态锁内读 fired，和看门狗置 fired 互斥，不会写两份响应。
    if !wd.disarm() {
        if write_response(req_id, &resp) {
            if high_freq_poll && resp.ok {
                logv(&format!("响应已写 {}", ipc::paths::resp(req_id).display()));
            } else {
                log(&format!("响应已写 {}", ipc::paths::resp(req_id).display()));
            }
        } else {
            log("写响应失败");
        }
    } else {
        log(&format!(
            "req id={req_id} 已被看门狗提前写超时响应，跳过覆盖"
        ));
    }
    if high_freq_poll && resp.ok {
        logv("=== payload done ===");
    } else {
        log("=== payload done ===");
    }
}

/// 原子 claim 一个请求。成功返回 true。
///
/// # 为什么必须用 `create_new`
///
/// 常驻模式下有两条路径可能同时看到同一个 req 文件：
/// 泵线程，和"宿主以为 DLL 死了又重新注入"的 worker。
///
/// 用「先读文件判断有没有 claim，没有就写」有 TOCTOU 窗口 ——
/// 两个线程可能同时判断为"没有"，然后都执行。
///
/// `create_new(true)` 是**一次原子的 open**：
/// 成功 = 我抢到了；`AlreadyExists` = 别人抢到了。
///
/// # 为什么不删 claim 文件
///
/// claim 文件的生命周期和 resp_done 一致（都是"这个 id 处理过了"的标记），
/// 由宿主的 `cleanup_old` 按 TTL 统一清理。
/// payload 里如果也删，会把"已处理"的证据消掉，反而可能重复执行。
fn claim_request(id: u64) -> bool {
    use std::io::Write;
    let _ = ipc::paths::ensure_ipc_dir();
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(ipc::paths::claim(id))
    {
        Ok(mut f) => {
            let _ = writeln!(f, "{}", std::process::id());
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        // 其他错误（权限、磁盘满）也当成"没抢到"，让宿主走超时分支报错 -
        // 比"两个线程都执行"安全。
        Err(e) => {
            log(&format!("claim 失败: {e}"));
            false
        }
    }
}

/// 写心跳文件。
///
/// # 为什么不走「临时文件 + rename」
///
/// 宿主判断存活只看 **mtime**（`resident_alive`），不解析内容；`wxlink resident status`
/// 读内容只是为了给人看，读到半截最多显示一行残缺文本，下一次调用就恢复。
/// 直接覆盖写少一次 create/rename，也避免在 `%TEMP%` 留下 `.tmp` 残片。
///
/// # 为什么存活判据是 mtime 而不是文件里的 `ts`
///
/// 文件里的时间戳是 **DLL 侧时钟**（微信进程），宿主的 `Instant` 不同源，
/// 没法直接比较。文件 mtime 两边都能通过 `stat` 读到，是共同的时间基准。
fn write_heartbeat(wechat_pid: u32, served: u64) {
    let path = ipc::paths::resident_state(wechat_pid);

    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let body = serde_json::json!({
        "pid": wechat_pid,
        "started": started,
        "requests": served,
        // 保留字段仅为兼容旧读取方：0 表示不按空闲时长自动卸载（常量已为 0）。
        "idle_timeout_secs": ipc::paths::RESIDENT_IDLE_TIMEOUT_SECS,
    });

    if let Ok(s) = serde_json::to_string(&body) {
        // 写失败（目标被占用等）就保持旧文件，下轮再试 —— 心跳晚一拍不影响正确性。
        let _ = std::fs::write(&path, s);
    }
}

/// 找一个待处理的请求。
///
/// 只扫描专用目录 `%TEMP%\wxlink-ipc`（`wxlink-req-*.json`），挑**最新的、
/// 还没有对应 .done 响应**的那个。目录平时只有 0~2 个文件，每轮扫描成本可忽略。
/// 这样即使多个宿主进程并发，每个请求也能被正确处理。
fn find_pending_request() -> Option<(ipc::Request, u64)> {
    let dir = ipc::paths::ipc_dir();
    let rd = std::fs::read_dir(&dir).ok()?;

    // 先按文件名和 mtime 排序挑选候选，只读取最新一条有效请求，避免大量分配
    let mut candidates: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = Vec::new();

    for e in rd.flatten() {
        let os_name = e.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if !name.starts_with("wxlink-req-") || !name.ends_with(".json") {
            continue;
        }
        let id_str = &name["wxlink-req-".len()..name.len() - ".json".len()];
        let Ok(id) = id_str.parse::<u64>() else {
            continue;
        };

        if ipc::paths::resp_done(id).is_file() || ipc::paths::claim(id).is_file() {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let Ok(mtime) = md.modified() else { continue };

        if let Ok(age) = mtime.elapsed() {
            if age.as_secs() > 300 {
                continue;
            }
        }
        if md.len() as usize > ipc::MAX_REQ_BYTES {
            log(&format!(
                "{name} 过大（{} 字节 > {}），跳过",
                md.len(),
                ipc::MAX_REQ_BYTES
            ));
            continue;
        }
        candidates.push((mtime, id, e.path()));
    }

    candidates.sort_by_key(|item| std::cmp::Reverse(item.0));
    for (_, _, path) in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if let Some(pair) = parse_pending_request(file_name, &text) {
            return Some(pair);
        }
        log(&format!(
            "跳过文件名 id 与正文 req.id 不一致或格式非法的请求文件 {file_name}"
        ));
    }
    None
}

/// 解析候选请求并校验「文件名 id == 正文 req.id」。
/// 两者不一致时若按文件名写响应文件、按正文 id 填响应 JSON，宿主按文件名 id 收响应会拿到别的 id。
fn parse_pending_request(file_name: &str, text: &str) -> Option<(ipc::Request, u64)> {
    if !file_name.starts_with("wxlink-req-") || !file_name.ends_with(".json") {
        return None;
    }
    let start = "wxlink-req-".len();
    let end = file_name.len().saturating_sub(".json".len());
    let id_str = file_name.get(start..end)?;
    let id = id_str.parse::<u64>().ok()?;
    let req = serde_json::from_str::<ipc::Request>(text).ok()?;
    if req.id != id {
        return None;
    }
    Some((req, id))
}

fn base_or_zero() -> usize {
    weixin_base().unwrap_or(0)
}

/// 执行请求，全程 SEH 保护（栈上传回结果，零 Arc/Mutex 堆分配、零 unwrap）。
fn execute_safe(base: usize, req: &ipc::Request, req_id: u64) -> ipc::Response {
    if base == 0 {
        return ipc::Response::err(req_id, "no_weixin", "找不到 Weixin.dll");
    }

    // 所有对微信内部函数的调用都必须在 SEH 保护下执行。
    // 2026-11-10 的两次崩溃就是因为只保护了 send、没保护 sql。
    match wxlink_probe::seh::protect(|| ops::execute(base, req)) {
        Err(code) => {
            // SEH 展开不会运行 Rust 的析构。可能在健康检查、discover 或查询中途
            // 抛出；旧句柄表已经不可信，先丢弃。只读宿主重试本请求时会重新扫描，
            // 不会继续拿同一批可疑句柄反复调用微信内部函数。
            // 写操作不在这里自动重试；它们仍只返回错误，避免重复发送。
            if matches!(
                req.op,
                ipc::Op::Discover
                    | ipc::Op::Sql { .. }
                    | ipc::Op::SqlBatch { .. }
                    | ipc::Op::DumpTable { .. }
                    | ipc::Op::Export { .. }
            ) {
                ops::invalidate_discovery_cache();
            }
            let msg = format!(
                "执行时捕获异常: {} ({:#X})",
                wxlink_probe::seh::explain(code),
                code
            );
            log(&msg);
            ipc::Response::err(req_id, "seh_caught", msg)
        }
        Ok(Ok(data)) => ipc::Response::ok(req_id, data),
        Ok(Err(e)) => {
            log(&format!("执行失败: {e}"));
            ipc::Response::err(req_id, "exec_failed", e.to_string())
        }
    }
}
fn weixin_base() -> Option<usize> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    unsafe {
        let h = GetModuleHandleW(windows::core::w!("Weixin.dll")).ok()?;
        Some(h.0 as usize)
    }
}

/// 记一条 payload 日志。
///
/// # 分级
///
/// DLL 里的日志跟宿主共享同一套开关（通过环境变量读不到，
/// 因为 DLL 在微信进程里，只能用文件标志位）。
///
/// 简化做法：payload 只记**关键事件**（开始/结束/错误），
/// 详细步骤只在 WXLINK_DEBUG 打开时记 —— 靠 `%TEMP%\wxlink-debug.on` 标志文件。
/// payload 日志单文件上限（8 MiB）：超限时轮转到单个 `.old` 覆盖旧备份，防长跑撑爆 `%TEMP%`。
const PAYLOAD_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;

fn append_payload_log_line(prefix: &str, msg: &str) {
    use std::io::Write;
    let path = ipc::paths::payload_log();
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= PAYLOAD_LOG_MAX_BYTES {
            let mut old = path.as_os_str().to_os_string();
            old.push(".old");
            let old_path = std::path::PathBuf::from(old);
            let _ = std::fs::remove_file(&old_path);
            let _ = std::fs::rename(&path, &old_path);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "[+{}ms] [{prefix}] {msg}", since_start_ms());
    }
}

pub(crate) fn log(msg: &str) {
    append_payload_log_line("payload", msg);
}

/// 详细日志（只在调试模式开启时写）。
///
/// 调试标志：%TEMP%\wxlink-debug.on 存在 = 开。
/// 由宿主在启动时按 -v / WXLINK_DEBUG 创建。
pub(crate) fn logv(msg: &str) {
    if !ipc::paths::debug_on() {
        return;
    }
    append_payload_log_line("payload:v", msg);
}

#[cfg(test)]
mod owner_tests {
    use super::parse_owner_pid;

    #[test]
    fn owner_pid_parsing_strictly_accepts_positive_u32() {
        assert_eq!(parse_owner_pid(r#"{"pid":16376}"#), Some(16376));
        assert_eq!(parse_owner_pid(r#"{"pid":0}"#), None);
        assert_eq!(parse_owner_pid(r#"{"pid":-5}"#), None);
        assert_eq!(parse_owner_pid(r#"{"pid":"16376"}"#), None);
        assert_eq!(parse_owner_pid(r#"{"other":1}"#), None);
        assert_eq!(parse_owner_pid("{broken json"), None);
        assert_eq!(parse_owner_pid(""), None);
        assert_eq!(
            parse_owner_pid(r#"{"pid":4294967296}"#),
            None,
            "超出 u32 范围的 PID 必须拒绝"
        );
    }
}

#[cfg(test)]
mod ipc_tests {
    use super::parse_pending_request;
    use wxlink_probe::payload_ipc as ipc;

    fn sample_request_json(id: u64) -> String {
        let req = ipc::Request {
            id,
            op: ipc::Op::Discover,
            profiles_dir: None,
            profile_version: None,
        };
        serde_json::to_string(&req).unwrap_or_default()
    }

    #[test]
    fn pending_request_requires_filename_id_to_match_body_id() {
        let text = sample_request_json(42);
        let matched = parse_pending_request("wxlink-req-42.json", &text);
        assert!(matched.is_some(), "文件名与正文 id 一致时必须解析成功");
        if let Some((req, id)) = matched {
            assert_eq!(id, 42);
            assert_eq!(req.id, 42);
        }

        assert!(
            parse_pending_request("wxlink-req-43.json", &text).is_none(),
            "文件名 id 与正文 req.id 不一致时必须跳过"
        );
        assert!(
            parse_pending_request("wxlink-req-42.json", "{broken json").is_none(),
            "畸形 JSON 必须返回 None"
        );
        assert!(parse_pending_request("other-42.json", &text).is_none());
        assert!(parse_pending_request("wxlink-req-.json", &text).is_none());
    }
}
