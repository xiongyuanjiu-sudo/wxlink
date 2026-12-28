//! 反射加载模式适配层：原生 TLS 块、线程进入/退出、反射模式卸载。
//!
//! # 为什么需要这个模块
//!
//! 反射加载（`inject.exe --reflective`）不经过 Windows 加载器，因此：
//! - 镜像不在 PEB 模块表里，`GetModuleFileNameW(hinst)` 拿不到路径；
//! - 加载器没有为模块分配静态 TLS 索引。Rust std 的 `panic_count`、
//!   `catch_unwind` 清理、`tracing` 的线程局部状态、CRT 启动代码都会用
//!   `_tls_index` → `gs:[0x58][idx]` 读取当前线程的 TLS 块；
//! - 不能调 `FreeLibraryAndExitThread`（模块不是 `LoadLibrary` 加载的）。
//!
//! # TLS 方案
//!
//! 实测（Windows 11 26300）：
//! - 线程的 `gs:[0x58]` 指向加载器按静态 TLS 模块数分配的向量。反射模块不在
//!   加载器视野里，写容量外的槽位会踩坏堆（`0xC0000374`）；
//! - `TlsAlloc` 返回的是动态 TLS 索引，和静态 TLS 索引不是同一张表，不能混用；
//! - 把 `gs:[0x58]` 换成私有向量后，线程退出前**必须换回原向量**，否则
//!   ntdll 会释放错的堆块直接崩（已实验复现）。
//!
//! 所以加载器在调入口前：
//! 1. 枚举目标进程现有静态 TLS 索引，取 `K = max_index + 64`（留出间隙，
//!    避免与之后新加载的 TLS 模块撞索引）；
//! 2. 把导出变量 [`AUX_RT_CONFIG`] 写成 `{MAGIC, K, copy_count, 0}`；
//! 3. 把镜像里的 `_tls_index` 改写成 `K`。
//!
//! payload 自己创建的线程（worker / 心跳 / 看门狗）在入口 [`enter_thread`]：
//! 分配私有向量（拷贝原向量前 `copy_count` 个槽位、`[K]` 指向本线程的 TLS
//! 模板副本），把 `gs:[0x58]` 换到私有向量；退出前 [`leave_thread`] 释放块并
//! 换回原向量。入口线程（注入器 `CreateRemoteThread` 起的线程）由
//! [`aux_rt_boot`] 负责：注册 `.pdata` → 准备控制结构 →
//! [`enter_thread`] → 调 CRT 入口（内部调 DllMain 并起 worker）→
//! [`release_image_and_exit`]。
//!
//! # 卸载（共享机器码页 + 每镜像数据页）
//!
//! 镜像同时被 boot 线程和 worker 线程两条线程使用，必须等两条线程都离开镜像
//! 代码后才能 `VirtualFree`。最初的写法把活跃线程计数放在镜像的静态变量里：
//! 线程先减计数、再执行 `leave_thread()`，减到 0 的那条线程立刻释放镜像，
//! 而另一条刚减完计数的线程可能还停在镜像内的指令上 —— 循环注入实测第二次
//! 注入 0xC0000005（第一次赢在时序上）。
//!
//! 所以活跃计数、`VirtualFree`、`ExitThread` 和最后的 CRT detach 回调全部放进
//! **镜像外**的机器码（`global_asm!` 定义、复制到一页 RX 共享页，全进程只建
//! 一次，靠页首魔数找回）：镜像内最后一条指令就是跳到共享机器码，进入时该
//! 线程已不需要镜像里的任何字节；机器码 `lock dec` 每镜像数据页里的计数，
//! 减到 0 的线程回调镜像里的 `final_cleanup`（补 CRT `DLL_PROCESS_DETACH`，
//! 否则静态 CRT 每实例状态泄漏 ~20KB/次）、注销 `.pdata`、释放镜像与数据页、
//! `ExitThread`。每镜像的数据页也被最后一个线程释放；只有共享机器码页常驻
//! （每进程一页 RX，4KB）。

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{s, w, PCSTR, PCWSTR};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    GetProcessHeap, HeapAlloc, HeapFree, VirtualAlloc, HEAP_FLAGS, HEAP_ZERO_MEMORY, MEM_COMMIT,
    MEM_RESERVE,
};
use windows::Win32::System::Threading::ExitThread;

use wxlink_probe::reflective_abi::{
    BOOT_ERR_CONTROL_ALLOC, BOOT_ERR_ENTRY_FALSE, BOOT_ERR_PDATA, BOOT_ERR_PE_HEADER,
    BOOT_ERR_TLS_INIT, BOOT_OK, REFLECTIVE_MAGIC,
};

use crate::SELF_HINST;

/// 注入器在调入口前改写的配置：`[magic, tls_index K, copy_count, reserved]`。
///
/// 必须 `#[no_mangle]` 导出：注入器按名字在导出表里找它并把值写进内存。
/// 初始值全 0（因使用 `AtomicU64` 实际落在 `.data`，注入器在写远程内存前于本地镜像里改掉）。
#[no_mangle]
pub static AUX_RT_CONFIG: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// 当前模块是否由反射加载器加载。
#[inline]
pub fn is_reflective() -> bool {
    AUX_RT_CONFIG[0].load(Ordering::Relaxed) == REFLECTIVE_MAGIC
}

#[inline]
fn tls_config() -> Option<(usize, usize)> {
    if !is_reflective() {
        return None;
    }
    let k = AUX_RT_CONFIG[1].load(Ordering::Relaxed) as usize;
    let copy_count = AUX_RT_CONFIG[2].load(Ordering::Relaxed) as usize;
    if k == 0 {
        return None;
    }
    Some((k, copy_count))
}

#[inline]
unsafe fn read_tls_vector() -> *mut *mut u8 {
    let v: *mut *mut u8;
    core::arch::asm!(
        "mov {}, gs:[0x58]",
        out(reg) v,
        options(nostack, readonly, preserves_flags)
    );
    v
}

#[inline]
unsafe fn write_tls_vector(v: *mut *mut u8) {
    core::arch::asm!(
        "mov qword ptr gs:[0x58], {}",
        in(reg) v,
        options(nostack, preserves_flags)
    );
}

/// 本镜像 PE 头里和反射适配相关的字段（地址都是已经过重定位的实际地址）。
struct PeInfo {
    entry_rva: u32,
    tls_start: usize,
    tls_len: usize,
    pdata_rva: u32,
    pdata_count: u32,
}

/// 直接读本镜像的 PE 头。只在反射模式下调用，镜像内存由自己控制。
unsafe fn parse_pe(base: usize) -> Option<PeInfo> {
    if base == 0 {
        return None;
    }
    let mz = base as *const u8;
    if unsafe { std::ptr::read_unaligned(mz as *const u16) } != 0x5A4D {
        return None;
    }
    let e_lfanew = unsafe { std::ptr::read_unaligned(mz.add(0x3c) as *const u32) } as usize;
    let nt = unsafe { mz.add(e_lfanew) };
    if unsafe { std::ptr::read_unaligned(nt as *const u32) } != 0x0000_4550 {
        return None;
    }
    let opt = unsafe { nt.add(24) };
    if unsafe { std::ptr::read_unaligned(opt as *const u16) } != 0x20B {
        return None;
    }
    let entry_rva = unsafe { std::ptr::read_unaligned(opt.add(16) as *const u32) };
    let size_of_image = unsafe { std::ptr::read_unaligned(opt.add(56) as *const u32) } as usize;
    let num_dirs = unsafe { std::ptr::read_unaligned(opt.add(108) as *const u32) };
    if size_of_image == 0 || entry_rva as usize >= size_of_image {
        return None;
    }
    let dirs = unsafe { opt.add(112) };
    let (pdata_rva, pdata_size) = if num_dirs > 3 {
        (
            unsafe { std::ptr::read_unaligned(dirs.add(3 * 8) as *const u32) },
            unsafe { std::ptr::read_unaligned(dirs.add(3 * 8 + 4) as *const u32) },
        )
    } else {
        (0, 0)
    };
    let tls_rva = if num_dirs > 9 {
        unsafe { std::ptr::read_unaligned(dirs.add(9 * 8) as *const u32) }
    } else {
        0
    };

    let mut tls_start = 0usize;
    let mut tls_len = 0usize;
    if tls_rva != 0 && (tls_rva as usize).saturating_add(40) <= size_of_image {
        let tls = unsafe { mz.add(tls_rva as usize) };
        let start = unsafe { std::ptr::read_unaligned(tls as *const usize) };
        let end = unsafe { std::ptr::read_unaligned(tls.add(8) as *const usize) };
        if end >= start && end - start <= 0x10000 {
            tls_start = start;
            tls_len = end - start;
        }
    }
    Some(PeInfo {
        entry_rva,
        tls_start,
        tls_len,
        pdata_rva,
        pdata_count: pdata_size / 12,
    })
}

/// 为本线程装上私有 TLS 向量并把 `[K]` 指向本线程的 TLS 块。
///
/// 非反射模式直接返回 `true`（普通加载下加载器已经安排好一切）；
/// 反射模式下返回是否成功装上私有向量——调用方在返回 `false` 时**绝不能**
/// 继续执行任何可能触碰静态 TLS / `std` / `panic` 的代码，也不能调用
/// [`leave_thread`]（否则会把加载器原始向量当成私有向量越界读取）。
pub fn enter_thread() -> bool {
    if !is_reflective() {
        return true;
    }
    enter_thread_for(SELF_HINST.load(Ordering::Relaxed))
}

/// 指定镜像基址的 [`enter_thread`]。
///
/// boot 线程必须在 DllMain 之前就装上 TLS（否则 CRT 入口里的 std 代码会拿
/// `_tls_index=K` 去读加载器原始向量里越界的槽位），而那时 `SELF_HINST`
/// 还没被 DllMain 写入 —— 所以 boot 线程用显式基址的版本。
pub(crate) fn enter_thread_for(base: usize) -> bool {
    if !is_reflective() {
        return true;
    }
    if base == 0 {
        return false;
    }
    unsafe { tls_enter(base) }
}

/// 还原本线程原来的 TLS 向量并释放私有向量与 TLS 块（仅在 [`enter_thread`] 返回 `true` 后调用）。
pub fn leave_thread() {
    if !is_reflective() {
        return;
    }
    leave_thread_for(SELF_HINST.load(Ordering::Relaxed));
}

/// 指定镜像基址的 [`leave_thread`]（仅在 [`enter_thread_for`] 返回 `true` 后调用）。
pub(crate) fn leave_thread_for(base: usize) {
    if !is_reflective() || base == 0 {
        return;
    }
    unsafe { tls_leave(base) };
}

/// 切换当前线程到私有 TLS 向量。必须在任何依赖 payload TLS 的代码之前调用。
/// 成功返回 `true`；任一步失败立即清理并返回 `false`，避免带病进入 `std`/CRT 踩坏堆。
unsafe fn tls_enter(base: usize) -> bool {
    // 这里到 write_tls_vector 之间不能出现依赖 TLS 的路径（panic/格式化等），
    // 因此全部用裸指针和返回值判断。
    let Some((k, copy_count)) = tls_config() else {
        return false;
    };
    let Some(pe) = (unsafe { parse_pe(base) }) else {
        return false;
    };
    let cur = unsafe { read_tls_vector() };
    if cur.is_null() {
        return false;
    }
    let Ok(heap) = (unsafe { GetProcessHeap() }) else {
        return false;
    };
    // 块末尾（8 字节对齐后）存原向量指针，leave 时据此换回；
    // std 只访问模板长度内的偏移，不受影响。
    let trailer = (pe.tls_len + 7) & !7;
    let alloc_len = trailer + 8;
    let block = unsafe { HeapAlloc(heap, HEAP_ZERO_MEMORY, alloc_len) } as *mut u8;
    if block.is_null() {
        return false;
    }
    if pe.tls_len > 0 && pe.tls_start != 0 {
        unsafe { std::ptr::copy_nonoverlapping(pe.tls_start as *const u8, block, pe.tls_len) };
    }
    unsafe { (block.add(trailer) as *mut *mut *mut u8).write(cur) };
    let vec = unsafe { HeapAlloc(heap, HEAP_ZERO_MEMORY, (k + 1) * 8) } as *mut *mut u8;
    if vec.is_null() {
        let _ = unsafe { HeapFree(heap, HEAP_FLAGS(0), Some(block as *const _)) };
        return false;
    }
    // 只拷贝加载器确实初始化过的槽位（0..copy_count），避免读越界。
    let copy = copy_count.min(k);
    if copy > 0 {
        unsafe { std::ptr::copy_nonoverlapping(cur, vec, copy) };
    }
    unsafe { *vec.add(k) = block };
    unsafe { write_tls_vector(vec) };
    true
}

/// 换回原 TLS 向量并释放本线程的私有向量与 TLS 块。必须在本线程退出前调用。
unsafe fn tls_leave(base: usize) {
    let Some((k, _)) = tls_config() else {
        return;
    };
    let Some(pe) = (unsafe { parse_pe(base) }) else {
        return;
    };
    let vec = unsafe { read_tls_vector() };
    if vec.is_null() {
        return;
    }
    let block = unsafe { *vec.add(k) };
    if block.is_null() {
        return;
    }
    let trailer = (pe.tls_len + 7) & !7;
    let orig = unsafe { (block.add(trailer) as *const *mut *mut u8).read() };
    if orig.is_null() {
        return;
    }
    let Ok(heap) = (unsafe { GetProcessHeap() }) else {
        return;
    };
    // 必须先换回原向量再 HeapFree：若 RtlFreeHeap 内部、ETW 或异常路径读 gs:[0x58]，
    // 先释放会导致短暂 UAF。换回之后不再碰任何 payload TLS。
    unsafe { write_tls_vector(orig) };
    let _ = unsafe { HeapFree(heap, HEAP_FLAGS(0), Some(block as *const _)) };
    let _ = unsafe { HeapFree(heap, HEAP_FLAGS(0), Some(vec as *const _)) };
}

/// 进程内命名互斥体小守卫（用于串行化存活标记读写与共享 stub 页创建）。
struct NamedLock(windows::Win32::Foundation::HANDLE);

impl NamedLock {
    fn acquire(name: String) -> Option<Self> {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let h = unsafe { CreateMutexW(None, false, &HSTRING::from(name)) }.ok()?;
        let wr = unsafe { WaitForSingleObject(h, 5_000) };
        if wr != WAIT_OBJECT_0 && wr != WAIT_ABANDONED {
            // 超时或失败未持有互斥体，立即关句柄并返回 None，避免调用方在未加锁时误当已持有。
            unsafe {
                let _ = CloseHandle(h);
            }
            return None;
        }
        Some(Self(h))
    }
}

impl Drop for NamedLock {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::ReleaseMutex;
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn state_lock_name(pid: u32) -> String {
    format!("Local\\wxlink-reflect-state-{pid}")
}

fn stub_lock_name(pid: u32) -> String {
    format!("Local\\wxlink-reflect-stub-init-{pid}")
}

/// 写入反射模式存活标记（宿主侧靠它识别反射实例在场 / 已卸载）。
///
/// 带一个实例 token：同一进程里可能先后/并发存在多个反射实例（同一 pid
/// 对应同一个标记路径），没有 token 时无法区分「新实例写的」和「自己写的」。
/// `is_resident` 必须由调用方在成功抢到 `ResidentGuard` 之后再传 `true`，
/// 避免抢锁失败的自退实例先挂出假的 resident 标记遮蔽标准模块。
pub fn write_state(base: usize, is_resident: bool) {
    let pid = std::process::id();
    let path = crate::ipc::paths::reflective_state(pid);
    let token = STATE_TOKEN.get_or_init(|| {
        // 进程内唯一：基址 + 时钟混一下即可，不需要密码学随机。
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        t ^ (base as u64).rotate_left(17)
    });
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let token_hex = format!("{token:016x}");
    let mode = if is_resident { "resident" } else { "single" };

    // 串行化「读旧标记检查 + 临时文件写入 + 原子 rename」，防止并发实例互相踩坏或宿主读到半截 JSON。
    let _lock = NamedLock::acquire(state_lock_name(pid));
    // 常驻实例的标记不能被后启动的实例（单次注入的）覆盖：
    // 同一 pid 下已存在「别的 token + resident」的标记就保留它。
    if !is_resident {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                let other_token = v.get("token").and_then(|t| t.as_str()).unwrap_or("");
                let other_mode = v.get("mode").and_then(|m| m.as_str()).unwrap_or("");
                if other_mode == "resident" && other_token != token_hex {
                    return;
                }
            }
        }
    }
    let body = serde_json::json!({
        "pid": pid,
        "base": format!("{base:#x}"),
        "token": token_hex,
        "mode": mode,
        "created_at": created_at,
    });
    if let Ok(s) = serde_json::to_string(&body) {
        let tmp = path.with_extension(format!("json.{token_hex}.tmp"));
        if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 本模块实例的存活标记 token（`write_state` 写入、`remove_state` 比对）。
static STATE_TOKEN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// 删除本次反射实例的存活标记；只删属于自己（token 一致）的那份。
///
/// 同一进程里可能并发存在多个反射实例（共享同一个 `%TEMP%` 路径）：常驻泵
/// 抢不到 `ResidentGuard` 的第二个实例也会走到这里。没有 token 比对的话，
/// 新实例会删掉旧实例刚写的标记（或反之），宿主会误判「反射实例已卸载」。
pub fn remove_state(_base: usize) {
    let Some(mine) = STATE_TOKEN.get() else {
        return;
    };
    let pid = std::process::id();
    let path = crate::ipc::paths::reflective_state(pid);
    let _lock = NamedLock::acquire(state_lock_name(pid));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if v.get("token").and_then(|t| t.as_str()) == Some(format!("{mine:016x}").as_str()) {
        let _ = std::fs::remove_file(&path);
    }
}

fn proc_addr(module: PCWSTR, name: PCSTR) -> usize {
    unsafe {
        let Ok(h) = GetModuleHandleW(module) else {
            return 0;
        };
        match GetProcAddress(h, name) {
            Some(f) => f as usize,
            None => 0,
        }
    }
}

/// 读取 `.pdata` 并注册异常表；没有 `.pdata` 视为成功（无事可做）。
unsafe fn register_pdata(base: usize, pe: &PeInfo) -> bool {
    if pe.pdata_rva == 0 || pe.pdata_count == 0 {
        return true;
    }
    let f = proc_addr(w!("kernel32.dll"), s!("RtlAddFunctionTable"));
    if f == 0 {
        return false;
    }
    let add: unsafe extern "system" fn(*const u8, u32, u64) -> u8 =
        unsafe { std::mem::transmute(f) };
    unsafe {
        add(
            (base + pe.pdata_rva as usize) as *const u8,
            pe.pdata_count,
            base as u64,
        ) != 0
    }
}

/// 注销 `.pdata` 异常表（启动失败回滚用；没有 `.pdata` 时直接返回）。
unsafe fn unregister_pdata(base: usize, pe: &PeInfo) {
    if pe.pdata_rva == 0 || pe.pdata_count == 0 {
        return;
    }
    let f = proc_addr(w!("kernel32.dll"), s!("RtlDeleteFunctionTable"));
    if f == 0 {
        return;
    }
    let del: unsafe extern "system" fn(*const u8) -> u8 = unsafe { std::mem::transmute(f) };
    let _ = unsafe { del((base + pe.pdata_rva as usize) as *const u8) };
}

/// `DllMain(DLL_PROCESS_ATTACH)` 是否已被调用（用于区分 CRT 初始化失败与 worker 已启动）。
static DLLMAIN_ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 由 `DllMain(DLL_PROCESS_ATTACH)` 调用，标记本实例已进入 `DllMain`。
pub(crate) fn mark_dllmain_entered() {
    DLLMAIN_ENTERED.store(true, Ordering::Release);
}

/// 反射入口：由注入器以本函数为远程线程起点调用，参数是镜像基址。
///
/// 顺序：注册 `.pdata` → 准备控制结构（每镜像一个 RW 数据页计数初值 2 +
/// 进程级共享 RX 机器码页）→ 切 TLS → 调 CRT 入口（内部会调 DllMain 并起
/// worker）→ 还原 TLS → 跳共享机器码页结束本线程。
///
/// 失败码（保证无 worker 在跑，注入器可安全 `VirtualFreeEx`）：
/// 1 入口返回 false 且未进入 DllMain，2 注册异常表失败，3 PE 头无效，
/// 4 控制结构准备失败，5 入口线程 TLS 初始化失败。
/// 若入口返回 false 但已进入 DllMain（worker 可能已启动），仍通过 stub 退出并返回 1。
#[no_mangle]
pub unsafe extern "system" fn aux_rt_boot(base: usize) -> u32 {
    let Some(pe) = (unsafe { parse_pe(base) }) else {
        return BOOT_ERR_PE_HEADER;
    };
    if !unsafe { register_pdata(base, &pe) } {
        return BOOT_ERR_PDATA;
    }
    let Some((data_addr, _)) = (unsafe { prepare_control(base, &pe) }) else {
        unsafe { unregister_pdata(base, &pe) };
        return BOOT_ERR_CONTROL_ALLOC;
    };
    // 必须用显式 base：此时 DllMain 还没跑，SELF_HINST 还是 0。
    if !enter_thread_for(base) {
        CONTROL_DATA.store(0, Ordering::Release);
        let _ = unsafe {
            windows::Win32::System::Memory::VirtualFree(
                data_addr as *mut c_void,
                0,
                windows::Win32::System::Memory::MEM_RELEASE,
            )
        };
        unsafe { unregister_pdata(base, &pe) };
        return BOOT_ERR_TLS_INIT;
    }
    let entry: unsafe extern "system" fn(usize, u32, *mut c_void) -> i32 =
        unsafe { std::mem::transmute(base + pe.entry_rva as usize) };
    let ok = unsafe { entry(base, 1, std::ptr::null_mut()) } != 0;
    let exit_code = if ok { BOOT_OK } else { BOOT_ERR_ENTRY_FALSE };
    if !DLLMAIN_ENTERED.load(Ordering::Acquire) {
        // CRT 初始化在进入 DllMain 前就失败了：worker 一定没起来。
        // 直接在此注销 .pdata 并释放数据页，把退出码返回给注入器由它释放镜像。
        leave_thread_for(base);
        CONTROL_DATA.store(0, Ordering::Release);
        let _ = unsafe {
            windows::Win32::System::Memory::VirtualFree(
                data_addr as *mut c_void,
                0,
                windows::Win32::System::Memory::MEM_RELEASE,
            )
        };
        unsafe { unregister_pdata(base, &pe) };
        return exit_code;
    }
    // 写入 boot 线程退出码到数据页，供共享 stub 传给 ExitThread。
    unsafe { ((data_addr + DATA_EXIT_CODE) as *mut u64).write(exit_code as u64) };
    // worker 已在 DllMain 里同步创建（计数从 2 开始）。这里**不**注销 `.pdata`：
    // worker 还在镜像里跑，最后离开的线程会在共享机器码里统一注销并释放。
    leave_thread_for(base);
    release_image_and_exit();
}

/// 共享机器码页页首的识别魔数（仅 payload 自己跨实例复用，注入器不参与）。
const STUB_MAGIC: u64 = 0x5758_4C43_5455_4201; // "WXLC" + 布局魔数
/// 机器码布局版本（v2：从 DATA_EXIT_CODE 读取 boot 退出码传给 ExitThread）。
const STUB_VERSION: u32 = 2;
/// 机器码在共享页内的偏移（页首 32 字节：magic + version + 保留）。
const STUB_CODE_OFF: usize = 0x20;
/// 控制页（数据页 / 共享代码页）大小：一页。
const CONTROL_PAGE_SIZE: usize = 0x1000;

/// 镜像私有数据页布局（RW，本镜像实例独占，最后离开的线程负责释放）。
///   +0x00  活跃线程计数（初值 2：boot + DllMain 起的 worker）
///   +0x08  `.pdata` 地址（0 = 无异常表）
///   +0x10  镜像基址
///   +0x18  RtlDeleteFunctionTable
///   +0x20  VirtualFree
///   +0x28  ExitThread
///   +0x30  final_cleanup 函数地址（镜像内，最后离开的线程回调它做 CRT detach）
///   +0x38  boot 退出码（低 32 位，stub 传给 ExitThread）
const DATA_COUNTER: usize = 0x00;
const DATA_PDATA: usize = 0x08;
const DATA_BASE: usize = 0x10;
const DATA_F_DEL: usize = 0x18;
const DATA_F_VFREE: usize = 0x20;
const DATA_F_EXIT: usize = 0x28;
const DATA_F_FINAL: usize = 0x30;
const DATA_EXIT_CODE: usize = 0x38;

/// 本镜像私有数据页地址（0 = 尚未准备）。
static CONTROL_DATA: AtomicU64 = AtomicU64::new(0);
/// 进程级共享机器码页地址（0 = 尚未找到/创建）。
static CONTROL_STUB: AtomicU64 = AtomicU64::new(0);

use windows::Win32::System::Memory::{
    VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE,
};

// 共享卸载机器码。只被复制到共享 RX 页执行，本身不在本镜像里执行。
//
// 约定：rcx = 本镜像数据页地址；数据页布局见 `DATA_*` 常量。进入时
// rsp % 16 == 0（调用方 and rsp,-16 后 jmp 过来），先 sub rsp,0x20 留影子
// 空间。非易失寄存器 rbx/rsi/r12..r15 被改写在调用 ExitThread 前不需要恢复
// （线程不再返回执行镜像里的代码）。
//
// 流程：每个线程先在自己离开镜像前还原 TLS（Rust 侧 leave_thread），再跳进来
// 把计数减一；非零 → 直接 ExitThread。减到 0 的是最后离开的线程：它此时可以
// 安全回调镜像里的 `final_cleanup`（补一次 CRT `DLL_PROCESS_DETACH`，否则
// 静态 CRT 每实例的堆状态会随每次注入线性泄漏 ~20KB），再注销 `.pdata`、
// 释放镜像与数据页、退出。`call` 进 final_cleanup 的返回地址在共享页里，
// 返回后不再碰镜像的任何字节。
//
// 为什么是「共享页 + 每镜像数据页」：最初把计数和机器码放在同一页 RWX、
// 每个镜像实例新分配一页，线程在页上 ExitThread 导致页无法回收——每次注入
// 泄漏一页 RWX；高频注入是线性泄漏，私有 RWX 页本身也是内存扫描的典型特征。
// 现在机器码页不含任何镜像常量，全进程只建一页，写入后立即 VirtualProtect
// 为 RX 且永不修改；VirtualQuery 按页首魔数找回复用。每镜像的计数与参数放在
// 自己的一页 RW 数据里，由最后离开的线程在机器码里顺手 VirtualFree。
core::arch::global_asm!(
    r#"
    .globl wxlink_reflect_stub
wxlink_reflect_stub:
    mov rbx, rcx
    sub rsp, 0x20
    lock dec qword ptr [rcx]
    jnz 2f
    mov rax, qword ptr [rcx + 0x30]
    test rax, rax
    jz 0f
    mov rcx, rbx
    call rax
0:
    mov r12, qword ptr [rbx + 0x28]
    mov r13, qword ptr [rbx + 0x08]
    mov r14, qword ptr [rbx + 0x10]
    mov r15, qword ptr [rbx + 0x18]
    mov rsi, qword ptr [rbx + 0x20]
    mov edi, dword ptr [rbx + 0x38]
    test r13, r13
    jz 1f
    mov rcx, r13
    call r15
1:
    mov rcx, r14
    xor edx, edx
    mov r8d, 0x8000
    call rsi
    mov rcx, rbx
    xor edx, edx
    mov r8d, 0x8000
    call rsi
    mov ecx, edi
    call r12
    int3
2:
    mov r12, qword ptr [rbx + 0x28]
    mov ecx, dword ptr [rbx + 0x38]
    call r12
    int3
    .globl wxlink_reflect_stub_end
wxlink_reflect_stub_end:
    "#,
);

extern "C" {
    fn wxlink_reflect_stub();
    fn wxlink_reflect_stub_end();
}

/// 准备控制结构：分配本镜像的数据页，并找到或创建进程级共享机器码页。
///
/// 返回 `Some((数据页地址, 机器码页地址))`；失败返回 `None`（boot 返回 4）。
unsafe fn prepare_control(base: usize, pe: &PeInfo) -> Option<(usize, usize)> {
    let f_vfree = proc_addr(w!("kernel32.dll"), s!("VirtualFree"));
    let f_exit = proc_addr(w!("kernel32.dll"), s!("ExitThread"));
    if f_vfree == 0 || f_exit == 0 {
        return None;
    }
    let f_del = if pe.pdata_rva != 0 && pe.pdata_count > 0 {
        proc_addr(w!("kernel32.dll"), s!("RtlDeleteFunctionTable"))
    } else {
        0
    };

    // 1) 共享机器码页：加进程内互斥锁串行化查找+创建，避免并发注入分配重复 RX 页。
    let stub = {
        let _lock = NamedLock::acquire(stub_lock_name(std::process::id()))?;
        let found = unsafe { find_stub_page() }.unwrap_or(0);
        if found != 0 {
            found
        } else {
            unsafe { create_stub_page() }?
        }
    };

    // 2) 本镜像的数据页（RW）。
    let data = VirtualAlloc(
        None,
        CONTROL_PAGE_SIZE,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    if data.is_null() {
        return None;
    }
    unsafe {
        let q = |off: usize, v: u64| (data.add(off) as *mut u64).write(v);
        q(DATA_COUNTER, 2); // boot + DllMain 起的 worker
        q(
            DATA_PDATA,
            if f_del != 0 {
                (base + pe.pdata_rva as usize) as u64
            } else {
                0
            },
        );
        q(DATA_BASE, base as u64);
        q(DATA_F_DEL, f_del as u64);
        q(DATA_F_VFREE, f_vfree as u64);
        q(DATA_F_EXIT, f_exit as u64);
        q(
            DATA_F_FINAL,
            wxlink_reflective_final_cleanup as *const () as usize as u64,
        );
    }
    CONTROL_DATA.store(data as u64, Ordering::Release);
    CONTROL_STUB.store(stub as u64, Ordering::Release);
    Some((data as usize, stub))
}

/// 最后一个离开镜像的线程在共享机器码里回调本函数（镜像仍完整、尚未释放）。
///
/// 为什么必须有它：反射加载不经过加载器，卸载时天然不会有人替我们调
/// `DllMain(DLL_PROCESS_DETACH)` / CRT 终止流程 —— 实测每注入一次进程私有
/// 内存涨约 20KB（静态 CRT 与 std 每个镜像实例的堆分配在镜像释放后成了
/// 无主内存），常驻高频注入是线性泄漏。这里补一次和真实 `FreeLibrary` 等价
/// 的 CRT 入口调用（fdwReason = DLL_PROCESS_DETACH），让 CRT 走完终止/回收。
///
/// 调用时本线程的 payload TLS 已经还原（各线程离开前都 `leave_thread`），
/// 而 CRT 终止代码可能访问 std TLS，所以临时再装上、结束后还原。
///
/// 返回 0 给机器码（机器码不检查返回值，只做顺序衔接）。
///
/// 故意不是 `pub` + `#[no_mangle]`：只在本模块内取地址，不新增导出符号。
unsafe extern "system" fn wxlink_reflective_final_cleanup(data: *const u64) -> u32 {
    if data.is_null() {
        return 0;
    }
    let base = unsafe { *data.add(DATA_BASE / 8) } as usize;
    let Some(pe) = (unsafe { parse_pe(base) }) else {
        return 0;
    };
    if !enter_thread_for(base) {
        return 0;
    }
    let entry: unsafe extern "system" fn(usize, u32, *mut c_void) -> i32 =
        unsafe { std::mem::transmute(base + pe.entry_rva as usize) };
    let _ = unsafe { entry(base, 0, std::ptr::null_mut()) };
    leave_thread_for(base);
    0
}

/// 在当前进程里按页首魔数找已有的共享机器码页。
///
/// 只扫 `MEM_PRIVATE` 的已提交 RX 页并读页首 16 字节头；进程地址空间区域
/// 数量在几千量级，每次注入扫一遍是毫秒级开销。
unsafe fn find_stub_page() -> Option<usize> {
    let self_proc = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
    let mut addr: usize = 0x1_0000;
    loop {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let n = unsafe {
            VirtualQuery(
                Some(addr as *const c_void),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 {
            return None;
        }
        let base = mbi.BaseAddress as usize;
        let size = mbi.RegionSize;
        if size == 0 {
            return None;
        }
        if mbi.Type == windows::Win32::System::Memory::MEM_PRIVATE
            && mbi.State == MEM_COMMIT
            && mbi.Protect == PAGE_EXECUTE_READ
            && size >= CONTROL_PAGE_SIZE
        {
            // 单次 ReadProcessMemory 读取页首 12 字节（magic + version），
            // 既避免 TOCTOU 抛 0xC0000005 拖崩微信，也比两次 safe_read 减少一半系统调用。
            let mut hdr = [0u8; 12];
            let mut got = 0usize;
            let ok = unsafe {
                windows::Win32::System::Diagnostics::Debug::ReadProcessMemory(
                    self_proc,
                    base as *const c_void,
                    hdr.as_mut_ptr().cast(),
                    hdr.len(),
                    Some(&mut got),
                )
                .is_ok()
            };
            if ok && got == hdr.len() {
                let magic = u64::from_le_bytes([
                    hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
                ]);
                let version = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                if magic == STUB_MAGIC && version == STUB_VERSION {
                    return Some(base);
                }
            }
        }
        let next = base.wrapping_add(size);
        if next <= addr {
            return None;
        }
        addr = next;
    }
}

/// 创建进程级共享 RX 机器码页（整个进程只建一次，之后靠魔数找回）。
unsafe fn create_stub_page() -> Option<usize> {
    let start = wxlink_reflect_stub as *const () as usize;
    let end = wxlink_reflect_stub_end as *const () as usize;
    let len = end.checked_sub(start)?;
    if len == 0 || STUB_CODE_OFF + len > CONTROL_PAGE_SIZE {
        return None;
    }
    let mem = VirtualAlloc(
        None,
        CONTROL_PAGE_SIZE,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    ) as *mut u8;
    if mem.is_null() {
        return None;
    }
    unsafe {
        (mem as *mut u64).write(STUB_MAGIC);
        (mem.add(8) as *mut u32).write(STUB_VERSION);
        (mem.add(12) as *mut u32).write(0);
        std::ptr::copy_nonoverlapping(start as *const u8, mem.add(STUB_CODE_OFF), len);
    }
    let mut old = PAGE_READWRITE;
    let ok = unsafe {
        VirtualProtect(
            mem as *const c_void,
            CONTROL_PAGE_SIZE,
            PAGE_EXECUTE_READ,
            &mut old,
        )
    };
    if ok.is_err() {
        let _ = unsafe {
            windows::Win32::System::Memory::VirtualFree(
                mem as *mut c_void,
                0,
                windows::Win32::System::Memory::MEM_RELEASE,
            )
        };
        return None;
    }
    Some(mem as usize)
}

/// 撤销一次未真正创建的 worker 登记（DllMain 里 `CreateThread` 失败时用）。
///
/// 计数初值按「boot + worker」两条算；worker 没起来就只减这一份，让 boot
/// 线程成为最后离开者并正常释放镜像。竞态上只可能发生在 boot 线程调入口
/// 期间（worker 还没开始跑），不会与 worker 的递减交错。
pub fn cancel_pending_worker() {
    let data = CONTROL_DATA.load(Ordering::Acquire);
    if data == 0 {
        return;
    }
    let counter = data as *const AtomicU64;
    unsafe { (*counter).fetch_sub(1, Ordering::AcqRel) };
}

/// 镜像内的线程在离开镜像前调用：跳进共享机器码，递减本镜像数据页的活跃
/// 计数；最后一个离开的线程负责注销 `.pdata`、`VirtualFree` 镜像与数据页、
/// 结束线程。
///
/// 调用前必须已经 `leave_thread()`：跳过去之后本函数不再返回。本函数自身
/// 只读普通静态（`CONTROL_DATA`/`CONTROL_STUB` 不需要 TLS）。**不返回**。
pub fn release_image_and_exit() -> ! {
    let data = CONTROL_DATA.load(Ordering::Acquire);
    let stub = CONTROL_STUB.load(Ordering::Acquire);
    if data == 0 || stub == 0 {
        // 控制结构没建起来（boot 已返回失败码，不会调入口）——保险起见只结束线程。
        unsafe { ExitThread(0) }
    }
    let entry = stub as usize + STUB_CODE_OFF;
    // 直接 jmp 进机器码（不是 call：不需要返回地址）。先对齐栈：机器码入口
    // 约定 rsp % 16 == 0，自己 sub rsp,0x20 留影子空间。
    unsafe {
        core::arch::asm!(
            "and rsp, -16",
            "jmp {stub}",
            stub = in(reg) entry,
            in("rcx") data as usize,
            options(noreturn)
        );
    }
}
