//! 崩溃现场留存。
//!
//! # 为什么需要这个（真实事故）
//!
//! 2026-11-12 00:03:22，`wxlink-engine.exe` 自己崩了。事件日志里只有：
//!
//! ```text
//! 出错应用程序名称: wxlink-engine.exe
//! 异常代码: 0xc0000409        ← __fastfail，不是访问违例
//! 错误偏移: 0x0000000000084025
//! ```
//!
//! **没有调用栈、没有错误消息、没有「哪一行」** —— 一个字节的有用信息都没有。
//! 只能靠事后翻代码猜。
//!
//! # 为什么 0xc0000409 会吃掉一切
//!
//! workspace 的 release profile 是 `panic = "abort"`（为了 DLL 体积，
//! 见根 `Cargo.toml` 的注释）。这意味着**任何一次 panic 都不是退栈，
//! 而是 `__fastfail` 直接杀死进程** —— 退出码 0xC0000409。
//!
//! 默认情况下 Rust 的 panic 消息只会打到 stderr。而 GUI 是
//! `windows_subsystem = "windows"`（根本没有控制台），
//! engine 被 GUI 拉起时 stdout/stderr 也是 `Stdio::null()`。
//! **所以即使 panic 有消息，也没有任何地方能看到。**
//!
//! # 解法
//!
//! `panic = "abort"` 下 `std::panic::set_hook` **仍然会先执行**
//! （实测验证：hook 里能正常拿到 location / message / 调用栈）。
//! abort 发生在 hook 返回**之后**。
//!
//! 所以只要在 hook 里把现场写盘，崩溃就从「一个字都没有」
//! 变成「有文件、行号、消息、完整调用栈」。
//!
//! # 实际产物
//!
//! `%TEMP%\wxlink-crash-<程序名>-<pid>.txt`：
//!
//! ```text
//! === engine 崩溃现场 ===
//! 时间: 2026-11-12 00:03:22
//! 版本: 0.1.0
//! pid:  12345
//! 线程: tid=67890
//! 运行: 12.3 秒
//! 位置: crates/wxlink-engine/src/main.rs:407:9
//! 消息: called `Result::unwrap()` on an `Err` value: ...
//!
//! 调用栈:
//!    0: ...
//! === 结束 ===
//! ```
//!
//! # 为什么只保留最近几份
//!
//! 崩溃文件带完整调用栈，一份约 10~30 KB。如果进程陷入
//! 「崩溃 → 被拉起 → 再崩溃」的循环，几分钟就能堆几十份。
//! 所以在启动安装 hook 时先清理一次（只留 KEEP-1 份旧报告给新报告腾位置），
//! 崩溃 hook 内绝不再枚举目录。

use core::fmt::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, WriteFile, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
};
#[cfg(windows)]
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentThreadId;

/// 总保留几份崩溃报告。
///
/// 为什么是 5：一次事故通常只需要**第一次**那份（后面的多半是同一个原因）。
/// 但留几份能看出「是不是同一个崩法」—— 比如 5 份调用栈一模一样，
/// 就说明是稳定复现，而不是偶发。
const KEEP: usize = 5;

/// 崩溃报告的目录。
///
/// 和 payload 日志、DLL 缓存保持一致，都放 `%TEMP%`：
/// 那里可写、不需要管理员权限，而且 `cleanup_old` 已经在那儿工作。
pub fn crash_dir() -> PathBuf {
    std::env::temp_dir()
}

/// 某一份崩溃报告的路径。
pub fn crash_path(tag: &str, pid: u32) -> PathBuf {
    crash_dir().join(format!("wxlink-crash-{tag}-{pid}.txt"))
}

/// 装一个 panic hook：崩溃时把现场写到 `%TEMP%`。
///
/// # 参数
///
/// - `tag`：程序短名（`engine` / `gui` / `bot` / `cli` / `mcp`），
///   会出现在文件名和文件头里，便于区分是哪个进程崩的。
///
/// # 为什么每个进程自己装
///
/// panic hook 是**进程级全局状态**，没有跨进程共享的办法。
/// 所以每个二进制启动时调一次。
///
/// # 为什么 hook 里只能直接写文件
///
/// panic hook 跑在**已经确定要死**的上下文里。此时：
///
/// - release 是 `panic = "abort"`，`catch_unwind` 完全无效：hook 里二次 panic 直接 fast-fail
/// - 不能 `println!` / `eprintln!` —— GUI 没有控制台，且 Rust 全局 stderr 锁可能正被 panic 现场持有
/// - 不能用 tracing —— 订阅器可能正在被拆掉
/// - 不能堆分配 / `to_string` / 枚举 `%TEMP%` —— OOM 或堆损坏时分配会二次 panic 或死锁
///
/// 因此启动时（正常上下文）就完成 `prune_old` 与宽路径预编码（**不预创建空报告文件**）；
/// hook 里只用栈上固定缓冲 + Win32 `WriteFile` 两段写：先把最小现场落盘，再 best-effort 写调用栈。
pub fn install_panic_hook(tag: &'static str) {
    // 记下启动时间：崩溃报告里写「活了多久」。
    // 「启动 3 秒就崩」和「跑了 6 小时才崩」是完全不同的排查方向。
    let started = std::time::Instant::now();
    let version = env!("CARGO_PKG_VERSION");
    prune_old(tag);

    let ctx = HookContext {
        tag,
        version,
        started,
        #[cfg(windows)]
        path_wide: path_to_wide_null(&crash_path(tag, std::process::id())),
    };
    // 重复安装时保留首份路径上下文；即使已存在也不 panic、不覆盖正在使用的上下文。
    let _ = HOOK_CTX.set(ctx);

    std::panic::set_hook(Box::new(write_report_hook));
}

struct HookContext {
    tag: &'static str,
    version: &'static str,
    started: std::time::Instant,
    #[cfg(windows)]
    path_wide: Vec<u16>,
}

static HOOK_CTX: OnceLock<HookContext> = OnceLock::new();

/// 保证多线程同时 panic（或 hook 内再 panic）只有第一个进入者写报告，防止并发 CREATE_ALWAYS 互相截断。
static ENTERED: AtomicBool = AtomicBool::new(false);

/// 固定容量栈缓冲：超过容量按 UTF-8 字符边界截断，永不分配、永不 panic、永不返回 Err。
struct StackReport {
    buf: [u8; 16 * 1024],
    len: usize,
}

impl StackReport {
    fn new() -> Self {
        Self {
            buf: [0u8; 16 * 1024],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn as_str(&self) -> &str {
        // 只写入完整 UTF-8 字符切片，解码必然成功；兜底空串也不 panic。
        std::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl core::fmt::Write for StackReport {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let rem = self.buf.len().saturating_sub(self.len);
        if rem == 0 || s.is_empty() {
            return Ok(());
        }
        let mut end = s.len().min(rem);
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        self.buf[self.len..self.len + end].copy_from_slice(&s.as_bytes()[..end]);
        self.len += end;
        Ok(())
    }
}

/// 第一段报告输入（全部为栈上值与借用引用，纯数据不依赖 IO，便于单测）。
#[derive(Clone, Copy)]
struct ReportMeta<'a> {
    tag: &'a str,
    version: &'a str,
    elapsed_ms: u64,
    now_local_unix: i64,
    pid: u32,
    tid: u32,
    location: Option<(&'a str, u32, u32)>,
    message: &'a str,
}

/// 第一段格式化的纯函数：包含 live.rs 与人工排查需要的全部关键标签（位置、消息、pid、运行时长等）。
fn fmt_first_report(out: &mut impl Write, meta: &ReportMeta<'_>) {
    let ReportMeta {
        tag,
        version,
        elapsed_ms,
        now_local_unix,
        pid,
        tid,
        location,
        message,
    } = *meta;
    let day = now_local_unix.div_euclid(86_400);
    let rem = now_local_unix.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(day);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (sec_whole, sec_tenth) = (elapsed_ms / 1000, (elapsed_ms % 1000) / 100);

    let _ = writeln!(out, "=== {tag} 崩溃现场 ===");
    let _ = writeln!(out, "时间: {y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}");
    let _ = writeln!(out, "版本: {version}");
    let _ = writeln!(out, "pid:  {pid}");
    // 线程标识用 Win32 tid，不读 std::thread::current() TLS（避免 TLS 析构或线程名 String 开销）。
    let _ = writeln!(out, "线程: tid={tid}");
    let _ = writeln!(out, "运行: {sec_whole}.{sec_tenth} 秒");
    match location {
        Some((file, line, col)) => {
            let _ = writeln!(out, "位置: {file}:{line}:{col}");
        }
        None => {
            let _ = writeln!(out, "位置: <未知>");
        }
    }
    let _ = writeln!(out, "消息: {message}");
}

#[cfg(windows)]
fn path_to_wide_null(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
struct HandleGuard(HANDLE);

#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn open_report_file(path_wide: &[u16]) -> windows::core::Result<HANDLE> {
    // CREATE_ALWAYS 只在确认进入 panic 后才创建/截断报告文件；FILE_SHARE_READ 允许外部同时读取。
    unsafe {
        CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
}

#[cfg(windows)]
fn write_all_handle(h: HANDLE, mut bytes: &[u8]) {
    // WriteFile 是内核句柄直写、无用户态缓冲：即使随后 panic=abort 立即杀进程，已写数据也已在文件里。
    // 写失败立即放弃剩余部分，绝不循环重试把将死进程卡死。
    while !bytes.is_empty() {
        let mut written = 0u32;
        let ok = unsafe { WriteFile(h, Some(bytes), Some(&mut written as *mut u32), None).is_ok() };
        if !ok || written == 0 {
            break;
        }
        let n = (written as usize).min(bytes.len());
        bytes = &bytes[n..];
    }
}

#[cfg(windows)]
fn write_stderr(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // 有控制台时（CLI / panic_demo）顺手打一份；不碰 Rust stderr 锁，无控制台时失败静默忽略。
    if let Ok(h) = unsafe { GetStdHandle(STD_ERROR_HANDLE) } {
        write_all_handle(h, bytes);
    }
}

#[cfg(windows)]
fn write_report_hook(info: &std::panic::PanicHookInfo<'_>) {
    if ENTERED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let Some(ctx) = HOOK_CTX.get() else {
        return;
    };

    let local_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        .saturating_add(local_offset_secs());
    let meta = ReportMeta {
        tag: ctx.tag,
        version: ctx.version,
        elapsed_ms: ctx.started.elapsed().as_millis() as u64,
        now_local_unix: local_unix,
        pid: std::process::id(),
        tid: unsafe { GetCurrentThreadId() },
        location: info
            .location()
            .map(|loc| (loc.file(), loc.line(), loc.column())),
        message: payload_text(info),
    };

    // 文件句柄跨两段保持打开：第一段 WriteFile 后游标就在末尾，第二段直接追加写。
    let guard = open_report_file(&ctx.path_wide).ok().map(HandleGuard);

    let mut first = StackReport::new();
    fmt_first_report(&mut first, &meta);
    if let Some(g) = &guard {
        write_all_handle(g.0, first.as_bytes());
    }
    write_stderr(first.as_bytes());
    // ★ 第一段最小现场已落盘。此后即使 Backtrace 符号化取 loader 锁卡死或二次 panic，
    // 磁盘上也有位置/消息/pid/tid/运行时长。

    let bt = std::backtrace::Backtrace::force_capture();
    let mut raw_bt = StackReport::new();
    let _ = write!(raw_bt, "{bt}");

    let mut second = StackReport::new();
    let _ = writeln!(second);
    let _ = writeln!(second, "调用栈:");
    fmt_filtered_bt(&mut second, raw_bt.as_str());
    let _ = writeln!(second, "=== 结束 ===");

    if let Some(g) = &guard {
        write_all_handle(g.0, second.as_bytes());
    }
    write_stderr(second.as_bytes());
    drop(guard);
}

#[cfg(not(windows))]
fn write_report_hook(info: &std::panic::PanicHookInfo<'_>) {
    // 非 Windows 仅保留最小可编译兜底；宿主二进制均只运行于 Windows。
    if ENTERED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let Some(ctx) = HOOK_CTX.get() else {
        return;
    };
    let local_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        .saturating_add(local_offset_secs());
    let meta = ReportMeta {
        tag: ctx.tag,
        version: ctx.version,
        elapsed_ms: ctx.started.elapsed().as_millis() as u64,
        now_local_unix: local_unix,
        pid: std::process::id(),
        tid: 0,
        location: info
            .location()
            .map(|loc| (loc.file(), loc.line(), loc.column())),
        message: payload_text(info),
    };
    let mut buf = StackReport::new();
    fmt_first_report(&mut buf, &meta);
    let _ = std::fs::write(crash_path(ctx.tag, meta.pid), buf.as_bytes());
}

fn bt_line_kept(line: &str) -> bool {
    let t = line.trim();
    // rustc 工具链内部路径每次升级都变，没有诊断价值；项目内 at .\src\... 一律保留。
    if t.starts_with("at /rustc/") {
        return false;
    }
    // 纯地址帧：`0: 0x00007ff6...`（strip 后常见），没有符号信息。
    if let Some((_, rest)) = t.split_once(": ") {
        if rest.starts_with("0x") && !rest.contains(' ') {
            return false;
        }
    }
    true
}

/// 流式过滤调用栈：直接逐行写进 out，不建临时 Vec<String>/String，两遍扫描实现「全空则回退原文」。
fn fmt_filtered_bt(out: &mut impl Write, raw: &str) {
    let any_kept = raw.lines().any(|l| bt_line_kept(l) && !l.trim().is_empty());
    if !any_kept {
        let _ = write!(out, "{raw}");
        return;
    }
    for line in raw.lines().filter(|l| bt_line_kept(l)) {
        let _ = writeln!(out, "{line}");
    }
}

#[cfg(test)]
fn trim_backtrace(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    fmt_filtered_bt(&mut s, raw);
    s
}

/// 从 panic payload 里取出人能看的消息。
///
/// payload 可能是 `&str` 也可能是 `String` —— 两种都要认，
/// 否则会掉进 `<非字符串>`，而那句话往往正是根因。
/// 直接借用原字符串切片写出，不 clone 成新 String。
fn payload_text<'a>(info: &'a std::panic::PanicHookInfo<'_>) -> &'a str {
    if let Some(m) = info.payload().downcast_ref::<&str>() {
        m
    } else if let Some(m) = info.payload().downcast_ref::<String>() {
        m.as_str()
    } else {
        "<非字符串 payload>"
    }
}

/// 删掉旧的崩溃报告，只留最新 KEEP 份。
///
/// 删不掉（被占用）就跳过，不值得为这个重试 ——
/// 磁盘上多一份旧报告不会影响任何东西。
fn prune_old(tag: &str) {
    let dir = crash_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };

    let prefix = format!("wxlink-crash-{tag}-");
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with(&prefix) || !name.ends_with(".txt") {
                return None;
            }
            let md = e.metadata().ok()?;
            Some((md.modified().ok()?, e.path()))
        })
        .collect();

    // 算上马上要写的这一份，总数不能超过 KEEP。
    // 所以旧文件最多留 KEEP-1 份。
    // （清理已挪到启动安装 hook 时执行，这里只是预留同一份额度。）
    if files.len() < KEEP {
        return;
    }
    files.sort_by_key(|a| a.0); // 旧的在前
    let drop_count = files.len().saturating_sub(KEEP - 1);
    for (_, p) in files.into_iter().take(drop_count) {
        let _ = std::fs::remove_file(p);
    }
}

pub use crate::time::{civil_from_days, local_offset_secs};

#[cfg(test)]
mod tests {
    use super::*;

    /// 日期换算必须对。
    ///
    /// # 为什么要测
    ///
    /// 崩在现场时，人对「什么时候崩的」判断全靠这一行。
    /// 算错了会让排查方向完全跑偏 —— 而且这种错平时完全看不出来。
    #[test]
    fn civil_dates_are_correct_for_known_epochs() {
        // 1970-01-01 是第 0 天
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2000-01-01
        assert_eq!(civil_from_days(10957), (2000, 1, 1));
        // 2024-02-29（闰日）
        assert_eq!(civil_from_days(19782), (2024, 2, 29));
        // 2024-03-01（闰日之后一天）
        assert_eq!(civil_from_days(19783), (2024, 3, 1));
        // 2026-11-12（这次事故那天）
        assert_eq!(civil_from_days(20769), (2026, 11, 12));
    }

    /// 文件名必须带 tag 和 pid。
    ///
    /// 两个 engine 同时崩（比如同一个原因）用同一个文件名会只剩一份，
    /// 恰好丢掉「是不是稳定复现」的证据。
    #[test]
    fn crash_path_includes_tag_and_pid() {
        let p = crash_path("engine", 4242);
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.contains("engine"), "要能看出是哪个进程: {name}");
        assert!(name.contains("4242"), "要带 pid: {name}");
        assert!(name.ends_with(".txt"), "要能直接打开看: {name}");
        // 必须落在 %TEMP%，和 payload 日志、DLL 缓存同一处
        assert_eq!(p.parent().unwrap(), std::env::temp_dir());
    }

    /// 保留份数要是个小数字。
    ///
    /// 崩溃循环时（崩→被拉起→再崩）一分钟能产生几十份。
    /// 数字大了会撑爆 %TEMP%，而且**最新那份才是要看的**。
    #[test]
    fn only_a_few_reports_are_kept() {
        assert!(
            (2..=10).contains(&KEEP),
            "至少留两份用于对比，最多十份以限制占用"
        );
    }

    /// 从任意位置都能算出「1970 年之后某天」，不能有负数或 panic。
    ///
    /// 崩溃发生在系统时间异常（BIOS 电池没电、时钟回拨）时也不能再崩 ——
    /// 那会把唯一的现场也丢掉。
    #[test]
    fn civil_from_days_handles_negative_days() {
        // 1969-12-31（Unix 时间戳为负的那一天）
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        // 极端值不 panic 就行
        let _ = civil_from_days(-100000);
    }

    /// 工具链路径必须被削掉。
    ///
    /// # 为什么
    ///
    /// 实测一份报告 5400 字节，其中 4000+ 是 rustc 工具链的绝对路径。
    /// 那些路径每次升级 Rust 就变，对排查毫无用处，
    /// 却把真正有用的项目内位置淹没了。
    #[test]
    fn trim_backtrace_drops_rustc_toolchain_paths() {
        let raw = concat!(
            "   0: std::backtrace::Backtrace::create\n",
            "             at /rustc/58cf8f9c35b355199727627d07ae34a4e2846d67/library/std/src/backtrace.rs:331\n",
            "   1: wxlink_engine::main\n",
            "             at .\\crates\\wxlink-engine\\src\\main.rs:407:9\n",
        );
        let got = trim_backtrace(raw);
        assert!(!got.contains("/rustc/"), "工具链路径必须削掉: {got}");
        assert!(
            got.contains("main.rs:407"),
            "我们自己的代码位置必须留着 —— 那才是要看的: {got}"
        );
    }

    /// 削完不能变成空报告。
    ///
    /// 如果整段全是工具链路径（极端情况），宁可给原文，
    /// 也不要给一个空白的「调用栈:」—— 那等于什么都没留。
    #[test]
    fn trim_backtrace_never_returns_empty() {
        let raw = concat!(
            "   0: foo\n",
            "             at /rustc/abc/library/std/src/x.rs:1\n",
        );
        let got = trim_backtrace(raw);
        assert!(!got.trim().is_empty(), "削完不能是空的: {got:?}");
    }

    /// 纯地址帧要删，带名字的帧要留。
    #[test]
    fn trim_backtrace_drops_bare_address_frames() {
        let raw = concat!(
            "   0: 0x00007ff6deadbeef\n",
            "   1: wxlink_ipc::crash::install_panic_hook\n",
        );
        let got = trim_backtrace(raw);
        assert!(!got.contains("deadbeef"), "纯地址帧没有诊断价值: {got}");
        assert!(got.contains("install_panic_hook"), "带名字的帧要留: {got}");
    }

    /// 超长中英文 emoji 混合写入绝不能 panic、不能超容量、截断后必须仍是合法 UTF-8。
    #[test]
    fn stack_report_truncates_on_utf8_boundary() {
        let mut r = StackReport::new();
        assert!(r.write_str("开头:").is_ok());
        let big = "中文🙂🚀混合abc字符".repeat(4_000);
        assert!(r.write_str(&big).is_ok());
        assert!(r.len <= 16 * 1024);
        assert_eq!(r.as_bytes().len(), r.len);
        let text = std::str::from_utf8(r.as_bytes()).expect("截断后必须是合法 UTF-8");
        assert!(text.starts_with("开头:"));
        let rest = &text["开头:".len()..];
        assert!(big.starts_with(rest), "截断点不能落在多字节字符中间");
        assert!(!rest.is_empty());

        // 只剩 1 字节空间时写 4 字节 emoji 必须整字符丢弃，随后 1 字节 ASCII 仍可写满。
        let mut r2 = StackReport::new();
        assert!(r2.write_str(&"a".repeat(16 * 1024 - 1)).is_ok());
        assert!(r2.write_str("🙂").is_ok());
        assert_eq!(r2.len, 16 * 1024 - 1);
        assert!(r2.write_str("b").is_ok());
        assert_eq!(r2.len, 16 * 1024);
        assert!(r2.write_str("已满🙂").is_ok());
        assert_eq!(r2.len, 16 * 1024);
        assert_eq!(
            std::str::from_utf8(r2.as_bytes())
                .expect("合法 UTF-8")
                .len(),
            16 * 1024
        );
    }

    /// 第一段纯函数格式化必须带齐位置/消息/pid/运行等关键标签与 file:line。
    #[test]
    fn first_report_has_labels_and_location() {
        let meta = ReportMeta {
            tag: "unit-test",
            version: "0.1.0",
            elapsed_ms: 1_250,
            // 19782 天 * 86400 秒 = 2024-02-29 00:00:00（与 civil_from_days 已知纪元用例一致）
            now_local_unix: 1_709_164_800,
            pid: 12345,
            tid: 678,
            location: Some(("crates/wxlink-common/src/demo.rs", 42, 7)),
            message: "模拟崩溃🙂",
        };
        let mut out = StackReport::new();
        fmt_first_report(&mut out, &meta);
        let s = out.as_str();
        assert!(s.contains("=== unit-test 崩溃现场 ==="), "{s}");
        assert!(s.contains("时间: 2024-02-29 00:00:00"), "{s}");
        assert!(s.contains("pid:"), "{s}");
        assert!(s.contains("运行:"), "{s}");
        assert!(s.contains("tid=678"), "{s}");
        assert!(s.contains("位置:") && s.contains(".rs:"), "{s}");
        assert!(
            s.contains("位置: crates/wxlink-common/src/demo.rs:42:7"),
            "{s}"
        );
        assert!(s.contains("消息: 模拟崩溃🙂"), "{s}");

        let mut no_loc = StackReport::new();
        fmt_first_report(
            &mut no_loc,
            &ReportMeta {
                location: None,
                ..meta
            },
        );
        assert!(no_loc.as_str().contains("位置: <未知>"));
    }

    /// 单次进入 AtomicBool 语义：顺序进入与多线程并发竞争都只有 1 个成功者。
    #[test]
    fn enter_guard_compare_exchange_only_one_winner() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Barrier;

        let flag = AtomicBool::new(false);
        assert!(flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok());
        assert!(flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err());

        let shared = AtomicBool::new(false);
        let wins = AtomicUsize::new(0);
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    if shared
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                    {
                        wins.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(wins.load(Ordering::SeqCst), 1);
    }
}
