//! 看门狗 —— payload 内部超时退出。
//!
//! # 血泪教训
//!
//! 第一版看门狗**本身就是崩溃原因**：
//!
//! ```text
//! 出错模块名称：wxlink_payload.dll_unloaded
//! 异常代码：0xc0000005
//! ```
//!
//! 主线程 `FreeLibraryAndExitThread` 卸载 DLL 后，
//! 看门狗线程还在跑，45 秒后醒来发现代码页已经没了 → 访问违例。
//!
//! **DLL 里起的每个线程，卸载前都必须确认它已经退出。**
//!
//! # 设计约束
//!
//! 1. 看门狗必须能被**同步停止**（join）
//! 2. 超时动作不能调 `ExitProcess`（那会杀掉整个微信，比卡死更糟）
//! 3. 超时时只写一个响应文件，让宿主知道发生了什么
//! 4. 工作线程卡住时无法强制终止 —— 只能让看门狗写响应后放弃
//!
//! # 为什么是一个常驻看门狗 + arm/disarm，而不是每个请求 spawn 一个线程
//!
//! 每请求 spawn 一个线程意味着在微信进程里频繁创建/销毁线程；
//! 常驻模式下改成泵线程启动时建一个、每次请求 `arm(req_id)` 重新计时，
//! 执行完 `disarm()` 让看门狗线程继续睡。线程数恒定，不跟着请求数波动。
//!
//! # 「谁写响应」的裁决
//!
//! `disarm()` 返回本次请求是否已被看门狗抢先判超时。裁决在状态锁内完成：
//! 看门狗只有把 `fired` 置 true 才会去写超时响应，`disarm()` 读到 `fired == false`
//! 才允许调用方写正常响应 —— 两者互斥，不会出现两份响应互相覆盖。

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

struct State {
    stopped: bool,
    armed: bool,
    /// 本次请求是否已被看门狗判超时（arm 时清零）。
    fired: bool,
    /// 当前被监视的请求 id。
    req_id: u64,
    /// 本请求的截止时刻（armed 时有效）。
    deadline: Instant,
}

/// 看门狗句柄。**必须**在 DLL 卸载前调用 [`Watchdog::stop`]。
pub struct Watchdog {
    state: std::sync::Arc<(Mutex<State>, Condvar)>,
    handle: Option<crate::thread::JoinHandle>,
    timeout: Duration,
}

impl Watchdog {
    /// 启动一条常驻看门狗线程（初始处于 disarmed 状态）。
    ///
    /// `on_timeout` 在超时时由看门狗线程调用，**必须很快返回**
    /// 且**不能**调 ExitProcess（会杀掉宿主进程）。跨请求会反复调用。
    pub fn spawn(timeout: Duration, mut on_timeout: impl FnMut(u64) + Send + 'static) -> Self {
        let state = std::sync::Arc::new((
            Mutex::new(State {
                stopped: false,
                armed: false,
                fired: false,
                req_id: 0,
                deadline: Instant::now(),
            }),
            Condvar::new(),
        ));
        let state2 = state.clone();

        // 不能用 std::thread：反射加载下模块没有静态 TLS 块，std 线程句柄会访问空 TLS。
        // 线程起不来时 handle 为 None，stop() 只需清状态（和原来 spawn 失败时的降级一致）。
        let handle = crate::thread::spawn(move || {
            let (lock, cvar) = &*state2;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if guard.stopped {
                    return;
                }
                if !guard.armed {
                    guard = cvar.wait(guard).unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                let now = Instant::now();
                if now >= guard.deadline {
                    let req_id = guard.req_id;
                    guard.armed = false;
                    guard.fired = true;
                    // 必须放锁再回调：回调里要写文件，不能阻塞 disarm/stop
                    drop(guard);
                    on_timeout(req_id);
                    guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                let remaining = guard.deadline - now;
                let (g, _) = cvar
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                guard = g;
            }
        });

        Self {
            state,
            handle,
            timeout,
        }
    }

    /// 开始监视一个请求：从现在起 `timeout` 后若仍未 disarm 就触发回调。
    pub fn arm(&self, req_id: u64) {
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.armed = true;
        st.fired = false;
        st.req_id = req_id;
        st.deadline = Instant::now() + self.timeout;
        cvar.notify_all();
    }

    /// 停止监视：返回本次请求是否已被看门狗判超时（true = 调用方不应再写响应）。
    ///
    /// 注意这里**不 join** 看门狗线程 —— 常驻模式下它会继续为下一个请求服务。
    pub fn disarm(&self) -> bool {
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.armed = false;
        cvar.notify_all();
        st.fired
    }

    /// 停止并**等待**看门狗线程退出。
    ///
    /// 这是卸载 DLL 前的强制步骤 —— 不 join 就会 dll_unloaded 崩溃。
    pub fn stop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            st.stopped = true;
            st.armed = false;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            h.join();
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    #[test]
    fn armed_watchdog_fires_after_timeout() {
        let fired = Arc::new(AtomicU64::new(0));
        let f2 = fired.clone();
        let mut wd = Watchdog::spawn(Duration::from_millis(40), move |id| {
            f2.store(id, Ordering::SeqCst);
        });
        wd.arm(777);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fired.load(Ordering::SeqCst), 777);
        assert!(wd.disarm(), "已经触发过的请求 disarm 必须返回 true");
        wd.stop();
    }

    #[test]
    fn disarmed_watchdog_does_not_fire_and_rearm_works() {
        let fired = Arc::new(AtomicU64::new(0));
        let f2 = fired.clone();
        let mut wd = Watchdog::spawn(Duration::from_millis(40), move |id| {
            f2.store(id, Ordering::SeqCst);
        });

        wd.arm(1);
        assert!(!wd.disarm(), "未超时就 disarm 应返回 false");
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(fired.load(Ordering::SeqCst), 0, "disarm 后不应当触发");

        wd.arm(2);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fired.load(Ordering::SeqCst), 2, "重新 arm 后应按新 id 触发");
        assert!(wd.disarm());
        wd.stop();
    }

    #[test]
    fn stop_joins_even_when_armed() {
        let mut wd = Watchdog::spawn(Duration::from_secs(3600), |_| {});
        wd.arm(9);
        let t = Instant::now();
        wd.stop();
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "stop 必须立刻返回而不是等超时"
        );
    }
}
