//! payload 专用线程原语（不经过 Rust std 的线程元数据）。
//!
//! # 为什么不用 `std::thread`
//!
//! 反射加载时模块没有加载器分配的静态 TLS 索引：std 的线程句柄、`thread::current()`
//! 内部还会读写 std 自己的线程局部状态，而反射模式下的 TLS 槽位要由 payload
//! 自己维护（见 `reflective.rs`）。裸 `CreateThread` 的线程在当前线程进入/退出时
//! 只做一件事：`reflective::enter_thread()` / `leave_thread()` 负责本线程 TLS 块的
//! 安装与释放，闭包内部不碰 std 线程元数据。
//!
//! 正常（LoadLibrary）加载时 `enter_thread`/`leave_thread` 是空操作，
//! 行为与 `std::thread::spawn` 等价（只是没有线程名）。

use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateThread, WaitForSingleObject, THREAD_CREATION_FLAGS};

/// 自管线程句柄。`join` 后句柄关闭；不 join 直接 Drop 时也关闭（线程继续跑）。
pub struct JoinHandle {
    handle: HANDLE,
}

// SAFETY: HANDLE 是内核句柄数值，可以在线程间移动；clone 不会发生（不实现 Clone）。
unsafe impl Send for JoinHandle {}

struct TlsGuard {
    entered: bool,
}

impl Drop for TlsGuard {
    fn drop(&mut self) {
        if self.entered {
            crate::reflective::leave_thread();
        }
    }
}

unsafe extern "system" fn trampoline(param: *mut c_void) -> u32 {
    let entered = crate::reflective::enter_thread();
    if !entered {
        // 私有 TLS 向量安装失败：不能触碰 std/Box/panic，直接退出线程避免踩坏加载器 TLS。
        return 1;
    }
    let _tls = TlsGuard { entered: true };
    // 闭包装箱由 trampoline 唯一接管；Drop 守卫确保即使 dev/debug 下 unwind 也先还原 TLS。
    let f = Box::from_raw(param as *mut Box<dyn FnOnce() + Send>);
    f();
    0
}

/// 启动一条 OS 线程执行 `f`。失败返回 `None`（调用方按既有降级路径处理）。
pub fn spawn(f: impl FnOnce() + Send + 'static) -> Option<JoinHandle> {
    let boxed: Box<dyn FnOnce() + Send> = Box::new(f);
    let raw = Box::into_raw(Box::new(boxed)) as *mut c_void;
    let mut tid = 0u32;
    match unsafe {
        CreateThread(
            None,
            0,
            Some(trampoline),
            Some(raw),
            THREAD_CREATION_FLAGS(0),
            Some(&mut tid),
        )
    } {
        Ok(handle) => Some(JoinHandle { handle }),
        Err(_) => {
            // SAFETY: 线程没起来，raw 仍归我们所有，必须收回避免泄漏。
            unsafe {
                drop(Box::from_raw(raw as *mut Box<dyn FnOnce() + Send>));
            }
            None
        }
    }
}

impl JoinHandle {
    /// 非阻塞查询线程是否已结束（不关闭句柄）。
    /// 心跳线程若在启动后因私有 TLS 安装失败等原因早退，句柄会立即变成有信号状态。
    pub fn is_finished(&self) -> bool {
        if self.handle.0.is_null() {
            return true;
        }
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    /// 等待线程结束。
    pub fn join(mut self) {
        if !self.handle.0.is_null() {
            let h = self.handle;
            self.handle = HANDLE::default();
            unsafe {
                let _ = WaitForSingleObject(h, u32::MAX);
                let _ = CloseHandle(h);
            }
        }
    }
}

impl Drop for JoinHandle {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn is_finished_turns_true_after_immediate_exit() {
        let h = spawn(|| {}).expect("测试线程创建失败");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(h.is_finished(), "立即返回的线程应在 2s 内被探测为已结束");
        h.join();
    }

    #[test]
    fn is_finished_tracks_blocked_thread_until_signal() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let h = spawn(move || {
            let _ = rx.recv();
        })
        .expect("测试线程创建失败");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!h.is_finished(), "仍在等待信号的线程不应被误报为已结束");
        let _ = tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(h.is_finished(), "收到结束信号的线程应在 2s 内退出");
        h.join();
    }
}
