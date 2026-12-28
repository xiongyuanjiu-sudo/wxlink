//! SEH 保护层（Rust 侧封装）。
//!
//! 调用微信内部函数时，参数错一个字节就可能访问违例。
//! Rust 没有 `__try/__except`，所以 [`protect`] 走 [`seh.c`](../../seh/seh.c) 的 C 包装。
//!
//! [`safe_read`] / [`safe_write`] 是纯 Rust 实现（`ReadProcessMemory` /
//! `WriteProcessMemory` 对自身进程），不需要 `__try`：非法地址只是返回失败，
//! 不会抛异常，所以 `seh.c` 只剩 `wxlink_seh_run` 一个函数。
//!
//! # 为什么必须要有
//!
//! 历史上四次崩溃（v2 / v5 / v6 / 2026-11-09 那次）全都是"参数不完全对"，
//! 表现都是访问违例。没有 SEH 的话，一次试验失败 = 微信进程死。

use std::ffi::c_void;

extern "C" {
    fn wxlink_seh_run(cb: extern "C" fn(*mut c_void), ctx: *mut c_void) -> u32;
}

/// 在 SEH 保护下执行一段代码并直接返回闭包结果。
///
/// 返回 `Ok(r)` 表示正常完成，`Err(code)` 表示捕获到异常（`code` 是 ExceptionCode）。
/// 直接把结果写入栈上槽位，避免 payload 侧为跨边界传值额外堆分配 `Arc<Mutex<_>>` 并 `.unwrap()`。
pub fn protect<R, F: FnOnce() -> R>(f: F) -> Result<R, u32> {
    // 把 FnOnce 和返回值槽位一起放栈上，由 trampoline 消费闭包并写回结果。
    let mut slot: (Option<F>, Option<R>) = (Some(f), None);
    let raw: *mut (Option<F>, Option<R>) = &mut slot as *mut _;

    extern "C" fn trampoline<R, F: FnOnce() -> R>(ctx: *mut c_void) {
        let slot = unsafe { &mut *(ctx as *mut (Option<F>, Option<R>)) };
        if let Some(f) = slot.0.take() {
            slot.1 = Some(f());
        }
    }

    let code = unsafe { wxlink_seh_run(trampoline::<R, F>, raw as *mut c_void) };

    if code == 0 {
        slot.1.take().ok_or(u32::MAX)
    } else {
        Err(code)
    }
}

/// 安全读一个 qword。
///
/// 用 `ReadProcessMemory` 读自身进程：坏地址返回错误而不是抛异常，
/// 不需要 `__try`（以前是 `seh.c` 里的 `wxlink_safe_read`）。
/// 要求 8 字节**全部**读出——跨页边界只读出一半时按失败处理，宁可保守。
pub fn safe_read(addr: usize) -> Option<u64> {
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows::Win32::System::Threading::GetCurrentProcess;

    if addr == 0 {
        return None;
    }
    let mut v: u64 = 0;
    let mut got: usize = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            addr as *const c_void,
            &mut v as *mut u64 as *mut c_void,
            std::mem::size_of::<u64>(),
            Some(&mut got),
        )
        .is_ok()
    };
    (ok && got == std::mem::size_of::<u64>()).then_some(v)
}

/// 安全写一个 qword。
///
/// 用 `WriteProcessMemory` 写自身进程：坏地址或只读页返回失败而不是抛异常。
/// 要求 8 字节全部写入成功。
pub fn safe_write(addr: usize, v: u64) -> bool {
    use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows::Win32::System::Threading::GetCurrentProcess;

    if addr == 0 {
        return false;
    }
    let mut wrote: usize = 0;
    let ok = unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            addr as *const c_void,
            &v as *const u64 as *const c_void,
            std::mem::size_of::<u64>(),
            Some(&mut wrote),
        )
        .is_ok()
    };
    ok && wrote == std::mem::size_of::<u64>()
}

/// 把异常码翻译成人话。
pub fn explain(code: u32) -> &'static str {
    match code {
        0xC0000005 => "访问违例（0xC0000005）—— 参数指针无效或对象结构不对",
        0xC000001D => "非法指令（0xC000001D）",
        0xC0000094 => "整数除零（0xC0000094）",
        0xC00000FD => "栈溢出（0xC00000FD）",
        0xC0000409 => "栈缓冲区溢出（0xC0000409）",
        _ => "未分类异常",
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn safe_read_write_roundtrip_on_own_memory() {
        let mut slot: u64 = 0x1122_3344_5566_7788;
        let addr = &mut slot as *mut u64 as usize;
        assert_eq!(safe_read(addr), Some(0x1122_3344_5566_7788));
        assert!(safe_write(addr, 0xDEAD_BEEF_CAFE_BABE));
        assert_eq!(slot, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(safe_read(addr), Some(0xDEAD_BEEF_CAFE_BABE));
    }

    #[test]
    fn safe_read_write_reject_null() {
        assert_eq!(safe_read(0), None);
        assert!(!safe_write(0, 42));
    }

    #[test]
    fn safe_read_write_fail_on_unmapped_address_without_faulting() {
        // 一个必定未映射的用户态地址：API 应返回错误而不是抛异常
        let bogus = 0x10usize;
        assert_eq!(safe_read(bogus), None);
        assert!(!safe_write(bogus, 42));
    }

    #[test]
    fn safe_write_fails_on_readonly_memory() {
        // 字节数组只保证 1 字节对齐；直接用 u64 保证 volatile 读取的对齐要求。
        const EXPECTED: u64 = 0x0807_0605_0403_0201;
        static RO: u64 = EXPECTED;
        assert!(!safe_write(&raw const RO as usize, 0));
        assert_eq!(unsafe { std::ptr::read_volatile(&RO) }, EXPECTED);
    }
}
