//! 统一的调试开关 —— 一份构建，按需开启。
//!
//! # 为什么不用 debug/release 区分
//!
//! 早期靠编译模式区分：debug 版慢、release 版快。问题：
//!
//! 1. 要维护两份产物，容易用错版本（我实际踩过：改了代码测的是旧 DLL）
//! 2. release 版出问题时没有任何诊断手段
//! 3. 真正的需求是"平时快、出问题时能看细节"，跟编译模式无关
//!
//! # 现在怎么做
//!
//! 运行时开关，默认**全部关闭**：
//!
//! | 开关 | 作用 |
//! |---|---|
//! | `WXLINK_DEBUG=1` | 打开所有调试输出 |
//! | `wxlink -v` | 同 `WXLINK_DEBUG=1` |
//! | `RUST_LOG=debug` | 只开 tracing 日志 |
//!
//! 开启后输出到 stderr（不污染 stdout 的数据），
//! payload 侧的日志本来就写文件，额外控制是否记录详细步骤。

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// 调试级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// 静默（默认）：只输出错误和必要结果
    Quiet = 0,
    /// 常规：关键步骤
    Info = 1,
    /// 详细：每次注入、每次 SQL、耗时
    Debug = 2,
    /// 极详细：包括内存布局
    Trace = 3,
}

static LEVEL: AtomicU8 = AtomicU8::new(0);
static INITED: AtomicBool = AtomicBool::new(false);

/// 从环境变量初始化级别（幂等）。
pub fn init_from_env() -> Level {
    if INITED.swap(true, Ordering::SeqCst) {
        return level();
    }

    let lv = match std::env::var("WXLINK_DEBUG").ok().as_deref() {
        Some("") | Some("1") => Level::Info,
        Some("2") | Some("true") => Level::Debug,
        Some("3") | Some("trace") => Level::Trace,
        Some("0") | Some("false") => Level::Quiet,
        None => match std::env::var("RUST_LOG").ok().as_deref() {
            Some("debug") | Some("trace") => Level::Debug,
            Some("info") => Level::Info,
            _ => Level::Quiet,
        },
        _ => Level::Info,
    };
    LEVEL.store(lv as u8, Ordering::SeqCst);
    lv
}

/// 显式设置级别。
pub fn set_level(lv: Level) {
    LEVEL.store(lv as u8, Ordering::SeqCst);
    INITED.store(true, Ordering::SeqCst);
}

pub fn level() -> Level {
    match LEVEL.load(Ordering::Relaxed) {
        0 => Level::Quiet,
        1 => Level::Info,
        2 => Level::Debug,
        _ => Level::Trace,
    }
}

/// 是否开启到指定级别。
#[inline]
pub fn on(lv: Level) -> bool {
    (LEVEL.load(Ordering::Relaxed)) >= (lv as u8)
}

/// 常用快捷判断。
#[inline]
pub fn info() -> bool {
    on(Level::Info)
}

#[inline]
pub fn debug() -> bool {
    on(Level::Debug)
}

#[inline]
pub fn trace() -> bool {
    on(Level::Trace)
}

/// 条件输出到 stderr。
///
/// 用法：`dbgout!(info(), "耗时 {:?}", t.elapsed())`
#[macro_export]
macro_rules! dbgout {
    ($cond:expr, $($arg:tt)*) => {
        if $cond {
            eprintln!("[wxlink] {}", format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_quiet() {
        set_level(Level::Quiet);
        assert!(!info());
        assert!(!debug());
    }

    #[test]
    fn levels_are_ordered() {
        set_level(Level::Info);
        assert!(info());
        assert!(!debug());

        set_level(Level::Debug);
        assert!(info());
        assert!(debug());
        assert!(!trace());

        set_level(Level::Trace);
        assert!(trace());
    }
}
