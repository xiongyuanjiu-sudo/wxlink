//! Windows 命名管道传输层。
//!
//! # 为什么是命名管道，不是 HTTP
//!
//! 考虑过 `127.0.0.1:<port>` 上的本地 HTTP 服务。否决理由：
//!
//! 1. **端口冲突** —— 要处理占用、重试、发现。用户机器上什么都可能有。
//! 2. **安全** —— 本机**任何**程序都能连。理论上可以加 token，但
//!    "任何进程能连"这个事实本身就是攻击面。
//! 3. **防火墙弹窗** —— Windows 会对监听 socket 的程序弹窗。
//!
//! 命名管道三条全避开：
//!
//! - 没有端口概念
//! - 显式私有 DACL（只允许当前用户 SID 和 SYSTEM 完全控制、关闭继承），不靠默认安全描述符
//! - 不触发防火墙
//!
//! # 管道名
//!
//! ```text
//! \\.\pipe\wxlink-ctrl-<sid-hash>
//! ```
//!
//! 带用户 SID 哈希：同一台机器上多个用户各自跑 engine 时互不干扰，
//! 也不会因为 "管道已被占用" 而启动失败。
//!
//! # 为什么把 HANDLE 包成 File
//!
//! Windows 的管道句柄对 `ReadFile`/`WriteFile` 和文件句柄是同一套。
//! 用 `std::fs::File::from_raw_handle` 包一层，就能直接复用
//! `Read`/`Write` trait，帧编解码代码不用为管道写第二份。

use std::io::{Read, Write};
use std::time::Duration;

/// 管道名前缀。
const PIPE_PREFIX: &str = r"\\.\pipe\wxlink-ctrl-";

/// 一次连接允许的挂起实例数。
///
/// engine 可能同时被 GUI、CLI、调试工具连上。256 个实例肯定够，
/// 实际上同时连接数不会超过 5。
const MAX_INSTANCES: u32 = 32;

/// 缓冲区大小。
///
/// 64KB 是常见默认值。单向 buffer 各 64KB，
/// 配合帧编码的 8MB 上限，大载荷会被拆成多次读写 —— 这是正常的。
const BUF_SIZE: u32 = 64 * 1024;

/// 管道名字。
///
/// # 为什么带 SID 哈希
///
/// 同一台机器上，换个用户登录再跑 engine，如果管道名相同，
/// 后启动的那个会因为 "实例已被占用" 而连不上（或者更糟：
/// 连到了别人的 engine 上，操作别人的微信）。
///
/// 用当前用户 SID 的哈希做后缀，从根本上隔开。
pub fn pipe_name() -> String {
    format!("{PIPE_PREFIX}{}", user_tag())
}

/// 当前生效的管道名：若设置且非空则使用 `WXLINK_TEST_PIPE`，否则使用用户隔离默认管道。
pub fn active_pipe_name() -> String {
    match std::env::var("WXLINK_TEST_PIPE") {
        Ok(s) if !s.trim().is_empty() => s,
        _ => pipe_name(),
    }
}

/// 独立 bot 控制管道在基础管道名后追加的后缀。
const BOT_PIPE_SUFFIX: &str = "-bot";

/// 根据可选测试管道覆盖值推导独立 bot 控制管道全名（纯函数，便于并行单测不改环境变量）。
///
/// - `Some(s)` 且 `s.trim()` 非空：`format!("{}-bot", s.trim())`。
/// - `None` 或空白串：从 `pipe_name()` 派生（同样追加 `-bot` 后缀）。
///
/// 为什么不用 `active_pipe_name()` 原名：独立 bot 控制服务端与 engine 控制服务端
/// 必须监听不同端点，否则客户端会连错进程，或者两个进程抢同一根管道。
/// 统一在规范化后的基础名后追加 `-bot`，保证结果永远不会等于 `pipe_name()`，
/// 也不会等于非空的 `WXLINK_TEST_PIPE`（追加后的串以非空白字符 `t` 结尾，
/// 而覆盖名或其 trim 后的串不可能通过删掉 `-bot` 还等于自身）。
pub fn bot_pipe_name_for(test_pipe: Option<&str>) -> String {
    match test_pipe {
        Some(s) if !s.trim().is_empty() => format!("{}{BOT_PIPE_SUFFIX}", s.trim()),
        _ => format!("{}{BOT_PIPE_SUFFIX}", pipe_name()),
    }
}

/// 当前生效的独立 bot 控制管道全名。
///
/// 尊重 `WXLINK_TEST_PIPE` 隔离覆盖（非空时在其 trim 后追加 `-bot`），
/// 因此测试隔离环境下也不会碰到真实 engine 或真实独立 bot 的控制管道。
pub fn bot_pipe_name() -> String {
    bot_pipe_name_for(std::env::var("WXLINK_TEST_PIPE").ok().as_deref())
}

/// 当前用户的短标识。
///
/// # 实现
///
/// 取 `USERNAME` + `USERDOMAIN` 环境变量做哈希。
///
/// 为什么不用真正的 SID API：那要 `OpenProcessToken` +
/// `GetTokenInformation` + `ConvertSidToStringSidW`，三段
/// unsafe 代码。而这里需要的只是"同一台机器上不同用户不同名"，
/// 环境变量的组合已经足够，且不需要任何 unsafe。
///
/// 哈希用 FNV-1a：不需要密码学强度，只要稳定且短。
fn user_tag() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let key = format!("{domain}\\{user}");

    // FNV-1a 32 位
    let mut h: u32 = 0x811c_9dc5;
    for b in key.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("{h:08x}")
}

/// 连接错误。
#[derive(Debug)]
pub enum PipeError {
    /// 服务端还没起来（没人在监听这个管道名）。
    ///
    /// # 为什么带 name
    ///
    /// 原来是不带数据的纯枚举，Display 里硬编码 `pipe_name()` ——
    /// 也就是**全局默认名**。于是连一根测试管道失败时，
    /// 报出来的却是默认管道的名字（实际连的是 `\\.\pipe\1234-basic-0`，
    /// 但错误里显示的是默认的 `wxlink-ctrl-xxx`）。
    ///
    /// 排查时被这句误导了十几分钟，一直在查默认管道。
    /// 但实际连的是 `\\.\pipe\1234-basic-0`。排查时被这句
    /// 误导了十几分钟，一直在查默认管道。
    ///
    /// 错误信息里必须是被**实际尝试**的那个名字。
    NotRunning {
        /// 实际尝试连接的管道全名
        name: String,
    },
    /// 等待超时
    Timeout,
    /// 其他 Windows 错误
    Win(u32, String),
    /// IO 错误
    Io(std::io::Error),
    /// 帧层错误
    Frame(crate::frame::FrameError),
}

impl std::fmt::Display for PipeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning { name } => write!(
                f,
                "engine 没在运行（管道 {} 不存在）。\
                 先启动 wxlink-engine，或者用 wxlink-gui 它会自动拉起。",
                name
            ),
            Self::Timeout => write!(f, "连接 engine 超时"),
            Self::Win(code, msg) => write!(f, "管道错误 {code}: {msg}"),
            Self::Io(e) => write!(f, "IO 错误: {e}"),
            Self::Frame(e) => write!(f, "帧错误: {e}"),
        }
    }
}

impl std::error::Error for PipeError {}

impl From<std::io::Error> for PipeError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<crate::frame::FrameError> for PipeError {
    fn from(e: crate::frame::FrameError) -> Self {
        Self::Frame(e)
    }
}

/// 带目标标签的一次性控制 RPC 错误（供独立 bot 控制管道与统一路由使用）。
///
/// # 为什么不改现有 `CallError` 的结构
///
/// `CallError` 已被 CLI / MCP / engine 契约测试调用，Display 与变体形状保持原样最稳。
/// 这里用独立错误类型保存标签化后的中文信息，并用 `unreachable` / `remote`
/// 把「能不能安全换下一个端点重试」显式编码进类型，而不是让调用方去匹配字符串。
#[derive(Debug, Clone, PartialEq)]
pub struct BotCallError {
    /// 面向用户的完整中文错误信息（已包含目标端点标签）。
    pub message: String,
    /// 是否为「连接建立之前失败」（管道不存在、管道忙等待超时、连接阶段系统错误）。
    ///
    /// **只有 `true` 才允许 fallback 到另一个控制管道**：此时请求字节从未发出，
    /// 前一个端点绝不可能执行过它。连接建立后的写失败、EOF、读超时一律为 `false` ——
    /// 对端可能已收到写请求并正在发送微信消息，换管道重发会造成重复发送。
    pub unreachable: bool,
    /// 远端明确返回 `ok:false` 时的结构化业务错误；本地连接/协议/超时错误为 `None`。
    pub remote: Option<crate::ErrorInfo>,
}

impl BotCallError {
    /// 连接建立前失败（请求未发出，可安全尝试备用管道）。
    pub fn unreachable(label: &str, detail: impl std::fmt::Display) -> Self {
        Self {
            message: format!("连不上 {label}: {detail}"),
            unreachable: true,
            remote: None,
        }
    }

    /// 远端明确处理了请求并返回业务拒绝（绝不能 fallback 重试）。
    pub fn remote(label: &str, error: crate::ErrorInfo) -> Self {
        let message = format!("{label} 返回错误 [{}]: {}", error.code, error.message);
        Self {
            message,
            unreachable: false,
            remote: Some(error),
        }
    }

    /// 连接建立后的通信、超时或协议错误（请求可能已被处理，绝不能盲目 fallback）。
    pub fn other(label: &str, detail: impl std::fmt::Display) -> Self {
        Self {
            message: format!("{label}: {detail}"),
            unreachable: false,
            remote: None,
        }
    }

    /// 转成协议层结构化错误（供 MCP / CLI 直接复用 `ErrorInfo` 出口）。
    pub fn into_error_info(self) -> crate::ErrorInfo {
        if let Some(remote) = self.remote {
            return remote;
        }
        // 沿用现有协议约定的 unavailable 错误码，便于上层统一识别「后端没在跑」。
        let code = if self.unreachable {
            "engine_unavailable"
        } else {
            "internal"
        };
        crate::ErrorInfo::new(code, self.message)
    }
}

impl std::fmt::Display for BotCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BotCallError {}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, BOOL, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW,
        FILE_FLAGS_AND_ATTRIBUTES,
        FILE_GENERIC_READ,
        FILE_GENERIC_WRITE,
        FILE_SHARE_READ,
        FILE_SHARE_WRITE,
        OPEN_EXISTING,
        // ★ PIPE_ACCESS_DUPLEX 在 FileSystem 下，不在 System::Pipes 下。
        //   找错位置会得到 "no PIPE_ACCESS_DUPLEX in Win32::System::Pipes"。
        PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PeekNamedPipe, WaitNamedPipeW,
        PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    #[inline]
    fn wide(s: &str) -> Vec<u16> {
        crate::to_wide(s)
    }

    /// 从 @BT@windows::core::Error@BT@ 里取出**原始 Win32 错误码**。
    ///
    /// # 为什么不能直接用 @BT@e.code().0@BT@
    ///
    /// @BT@windows::core::Error::code()@BT@ 返回的是 **HRESULT**
    /// （形如 0x80070002），不是 @BT@GetLastError@BT@ 的原始码（2）。
    ///
    /// 判断具体错误时必须取低 16 位：HRESULT 的 0x8007xxxx 前缀是
    /// @BT@FACILITY_WIN32@BT@，低 16 位才是真正的 Win32 错误码。
    ///
    /// 这个坑我踩了一次：所有 @BT@code == 2@BT@ 的比较全部失效，
    /// 连接重试形同虚设。
    fn win32_code(e: &windows::core::Error) -> u32 {
        (e.code().0 as u32) & 0xFFFF
    }

    /// 取当前进程用户 SID 的字符串形式（如 `S-1-5-21-...`），用于拼私有 DACL 的 SDDL。
    fn current_user_sid_string() -> Result<String, PipeError> {
        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }

        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|e| {
                PipeError::Win(
                    win32_code(&e),
                    format!("OpenProcessToken 失败: {}", e.message()),
                )
            })?;
        }
        let _guard = HandleGuard(token);

        let mut needed = 0u32;
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        }
        if needed == 0 {
            return Err(PipeError::Io(std::io::Error::other(
                "GetTokenInformation 未返回 TOKEN_USER 长度",
            )));
        }
        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut c_void),
                needed,
                &mut needed,
            )
            .map_err(|e| {
                PipeError::Win(
                    win32_code(&e),
                    format!("GetTokenInformation 失败: {}", e.message()),
                )
            })?;
        }
        if buf.len() < std::mem::size_of::<TOKEN_USER>() {
            return Err(PipeError::Io(std::io::Error::other(
                "TOKEN_USER 缓冲区长度异常",
            )));
        }
        let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let mut sid_str = PWSTR::null();
        unsafe {
            ConvertSidToStringSidW(sid, &mut sid_str).map_err(|e| {
                PipeError::Win(
                    win32_code(&e),
                    format!("ConvertSidToStringSidW 失败: {}", e.message()),
                )
            })?;
        }
        let res = unsafe { sid_str.to_string() };
        unsafe {
            let _ = LocalFree(HLOCAL(sid_str.0 as *mut c_void));
        }
        res.map_err(|e| PipeError::Io(std::io::Error::other(format!("SID 字符串解码失败: {e}"))))
    }

    /// 进程内共享的私有安全描述符地址（`OnceLock` 只构造一次）。
    ///
    /// 默认安全描述符取决于进程 token 的默认 DACL 与父对象继承，可能给 Everyone/Anonymous
    /// 或内置 Users 读写权限；管道名又只带弱哈希后缀，同机其它进程猜到名字就能连上发指令。
    /// 这里显式写成「当前用户 SID + SYSTEM 完全控制、P 关闭继承、不带 OICI」，
    /// 创建命名管道时由内核在 `CreateNamedPipeW` 调用期间读走，因此 SD 地址必须常驻有效：
    /// 刻意不在进程生命周期内 `LocalFree`（避免后续实例仍引用已释放地址造成悬空指针），
    /// 存储地址用 `usize` 绕开原始指针 `!Sync` 不能放进静态 `OnceLock` 的限制。
    fn private_pipe_sd_ptr() -> Result<usize, PipeError> {
        static SD_PTR: OnceLock<usize> = OnceLock::new();
        if let Some(&p) = SD_PTR.get() {
            return Ok(p);
        }

        let user_sid = current_user_sid_string()?;
        let sddl = format!("D:P(A;;GA;;;{user_sid})(A;;GA;;;SY)");
        let sddl_w = wide(&sddl);
        let mut psd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )
            .map_err(|e| {
                PipeError::Win(
                    win32_code(&e),
                    format!("管道 SDDL 转换失败: {}", e.message()),
                )
            })?;
        }
        if psd.0.is_null() {
            return Err(PipeError::Io(std::io::Error::other("管道安全描述符为空")));
        }

        let addr = psd.0 as usize;
        if SD_PTR.set(addr).is_err() {
            // 并发另一线程已先写入缓存：释放本次多建的那份，统一复用已缓存的固定地址。
            unsafe {
                let _ = LocalFree(HLOCAL(psd.0));
            }
        }
        match SD_PTR.get() {
            Some(&cached) => Ok(cached),
            None => Err(PipeError::Io(std::io::Error::other(
                "管道安全描述符缓存未就绪",
            ))),
        }
    }

    /// 构造 `CreateNamedPipeW` 用的 `SECURITY_ATTRIBUTES`（栈上临时值，SD 本体常驻不释放）。
    /// 失败时直接返回 `Err` fail-closed，绝不退化成 `None` 裸建无保护管道。
    fn pipe_security_attributes() -> Result<SECURITY_ATTRIBUTES, PipeError> {
        let sd_addr = private_pipe_sd_ptr()?;
        Ok(SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_addr as *mut c_void,
            bInheritHandle: BOOL(0),
        })
    }

    /// 一个已建立的连接（服务端或客户端都用它）。
    ///
    /// 内部就是 `std::fs::File`，所以直接实现了 Read/Write。
    pub struct Connection {
        file: std::fs::File,
        /// 已从 OS 管道读出、尚未交付给调用方的半帧字节，未消费部分是 `rbuf[rpos..]`。
        /// `recv_timeout` 超时退出时残帧留在这里，下次 `recv_timeout`/`recv` 接着拼；
        /// 不能丢掉不管 —— 否则下次读会把半截载荷的开头当成新帧长度前缀，整流错位。
        rbuf: Vec<u8>,
        rpos: usize,
    }

    /// 给 `frame::read_string` 用的读适配器：先消费 `pending`（即 `rbuf` 剩余），再读底层文件。
    /// 包 `file` 字段而不包 `Connection`，避免与 `Connection::read` 重复消费 `rbuf`。
    struct BufferedConnReader<'a> {
        pending: &'a [u8],
        file: &'a mut std::fs::File,
    }

    impl Read for BufferedConnReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !buf.is_empty() && !self.pending.is_empty() {
                let n = buf.len().min(self.pending.len());
                buf[..n].copy_from_slice(&self.pending[..n]);
                self.pending = &self.pending[n..];
                return Ok(n);
            }
            self.file.read(buf)
        }
    }

    impl Connection {
        /// 收一个字符串帧。`Ok(None)` = 对端关闭。
        pub fn recv(&mut self) -> Result<Option<String>, PipeError> {
            self.compact_rbuf();
            let rpos = self.rpos;
            let buf_len = self.rbuf.len();
            let (res, rem) = {
                let mut r = BufferedConnReader {
                    pending: &self.rbuf[rpos..],
                    file: &mut self.file,
                };
                let res = crate::frame::read_string(&mut r);
                let rem = r.pending.len();
                (res, rem)
            };
            // 即使中途报错，包装器已经从 rbuf 消费掉的字节也不能退回重复读。
            self.rpos = buf_len - rem;
            self.compact_rbuf();
            res.map_err(PipeError::from)
        }

        /// 带超时收一个字符串帧。
        ///
        /// - `Ok(Some(text))`：`timeout` 内收满一帧，UTF-8 转换规则与 [`Self::recv`] 完全一致。
        /// - `Ok(None)`：`timeout` 内未收满一帧；已读出的半帧字节保留在私有缓冲里，
        ///   供下次 `recv_timeout` 或 [`Self::recv`] 继续拼同一帧，不破坏后续帧对齐。
        ///   若对端在帧边界干净关闭（`read` 返回 0），与 `recv` 一样返回 `Ok(None)`；
        ///   半帧中途对端返回 0 字节则返回 `FrameError::Truncated`。
        pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<String>, PipeError> {
            let deadline = std::time::Instant::now() + timeout;
            let mut tmp = [0u8; 16 * 1024];
            loop {
                // 先查私有缓冲：即使 timeout 为 0，缓冲里已拼齐的整帧也能立刻取走。
                if let Some(text) = self.take_buffered_string()? {
                    return Ok(Some(text));
                }

                let now = std::time::Instant::now();
                if now >= deadline {
                    return Ok(None);
                }

                let avail = self.peek_avail()?;
                if avail == 0 {
                    // 睡的时间夹紧在剩余预算内：到点及时醒，又不会忙轮询烧 CPU。
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(remaining.min(Duration::from_millis(3)));
                    continue;
                }

                // 单次 ReadFile 的字节数绝不超过 PeekNamedPipe 报告的 avail：
                // 同步句柄上 ReadFile 请求超过当前可读字节数会阻塞等对端补齐，超时预算就失效了。
                // 已知 4 字节头时把读取量封顶到「本帧还差多少」，也不把下一帧提前抢进 rbuf。
                let buffered = self.buffered_len();
                let want = if buffered >= crate::frame::LEN_BYTES {
                    let mut len_bytes = [0u8; crate::frame::LEN_BYTES];
                    len_bytes.copy_from_slice(
                        &self.rbuf[self.rpos..self.rpos + crate::frame::LEN_BYTES],
                    );
                    let len = u32::from_le_bytes(len_bytes) as usize;
                    if len > crate::frame::MAX_FRAME {
                        return Err(PipeError::Frame(crate::frame::FrameError::TooLarge {
                            len,
                            max: crate::frame::MAX_FRAME,
                        }));
                    }
                    (crate::frame::LEN_BYTES + len - buffered).min(avail as usize)
                } else {
                    (crate::frame::LEN_BYTES - buffered).min(avail as usize)
                };
                let n_want = want.min(tmp.len());
                if n_want == 0 {
                    continue;
                }
                match self.file.read(&mut tmp[..n_want]) {
                    Ok(0) => {
                        if self.buffered_len() == 0 {
                            return Ok(None);
                        }
                        return Err(PipeError::Frame(crate::frame::FrameError::Truncated));
                    }
                    Ok(n) => self.rbuf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(PipeError::Io(e)),
                }
            }
        }

        /// 发一个字符串帧。
        pub fn send(&mut self, s: &str) -> Result<(), PipeError> {
            crate::frame::write_string(&mut self.file, s)?;
            Ok(())
        }

        /// 管道里现在有没有字节可读（**只查询，不消费**）。
        ///
        /// # 为什么需要这个
        ///
        /// 见 [`Self::try_clone`] 的说明：一读一写不可靠，正确做法是
        /// 单句柄 + 一把锁。但锁里做阻塞 [`Self::recv`] 会长期占锁，写线程饿死。
        /// 所以读线程先 `has_data` 探测，没有就放锁睡一会儿，有才拿锁真读。
        ///
        /// # 局限：`avail > 0` 不等于「有完整一帧」
        ///
        /// `has_data` 只看 `PeekNamedPipe` 的 `total_bytes_avail > 0`：
        /// 只到了 1 字节长度前缀、或者 4 字节头到了但载荷只到一半，它也返回 `true`。
        /// 这时若在锁里直接调 `recv` 阻塞等剩余字节，写线程依然会被锁饿死；
        /// 若服务端把一帧拆成很慢的多个分片发送，读线程会反复被「半截帧」叫醒白跑。
        /// 需要「整帧到齐才动手」或「带超时收半帧」时，改用
        /// [`Self::frame_ready_to_recv`] 或 [`Self::recv_timeout`]。
        ///
        /// # 为什么不会和读竞争
        ///
        /// 调用方必须**在持有同一把锁**的前提下先 `has_data` 再 `recv`（或
        /// `frame_ready_to_recv` 再 `recv`），peek 和 read 之间没有别人插进来，
        /// 不存在「peek 说有、read 时没了」的竞态。
        pub fn has_data(&self) -> Result<bool, PipeError> {
            self.peek_avail().map(|avail| avail > 0)
        }

        /// 管道里是否已收满**完整一帧**（含 `rbuf` 中已读出的字节；**只查询，不消费**）。
        ///
        /// 用 `PeekNamedPipe` 非消费读看管道内字节：凑不齐 4 字节头返回 `Ok(false)`，
        /// 凑齐头后先解析小端帧长并检查 `len <= MAX_FRAME`（超限直接返回 `Err`，
        /// **绝不按对端声明的长度分配内存**），再判断总可用字节 `>= 4 + len`。
        ///
        /// 与 [`Self::has_data`] 的区别：`has_data` 只要 `avail > 0`（哪怕只有 1 个字节
        /// 或只有半个载荷）就返回 `true`，随后阻塞 `recv` 会拿锁干等剩余字节；
        /// 本方法只在整帧字节全部到达后返回 `true`，适合「peek 整帧就绪再读」的推送循环。
        pub fn frame_ready_to_recv(&self) -> Result<bool, PipeError> {
            let handle = HANDLE(self.file.as_raw_handle() as _);
            let mut head = [0u8; crate::frame::LEN_BYTES];
            let mut head_read: u32 = 0;
            let mut os_avail: u32 = 0;
            unsafe {
                PeekNamedPipe(
                    handle,
                    Some(head.as_mut_ptr() as *mut c_void),
                    head.len() as u32,
                    Some(&mut head_read),
                    Some(&mut os_avail),
                    None,
                )
            }
            .map_err(|e| PipeError::Win(win32_code(&e), e.message().to_string()))?;

            // rbuf 里可能已经有 recv_timeout 留下的帧前缀：长度前缀和总字节数都要把它算上，
            // 否则 peek 到的前 4 个 OS 字节会是载荷中段，被误当成帧长。
            let buffered = self.buffered_len();
            let total_avail = buffered + os_avail as usize;
            if total_avail < crate::frame::LEN_BYTES {
                return Ok(false);
            }

            let mut len_bytes = [0u8; crate::frame::LEN_BYTES];
            let from_buf = buffered.min(crate::frame::LEN_BYTES);
            len_bytes[..from_buf].copy_from_slice(&self.rbuf[self.rpos..self.rpos + from_buf]);
            if from_buf < crate::frame::LEN_BYTES {
                let need = crate::frame::LEN_BYTES - from_buf;
                if (head_read as usize) < need {
                    return Ok(false);
                }
                len_bytes[from_buf..].copy_from_slice(&head[..need]);
            }
            let len = u32::from_le_bytes(len_bytes) as usize;
            if len > crate::frame::MAX_FRAME {
                return Err(PipeError::Frame(crate::frame::FrameError::TooLarge {
                    len,
                    max: crate::frame::MAX_FRAME,
                }));
            }
            Ok(total_avail >= crate::frame::LEN_BYTES + len)
        }

        fn peek_avail(&self) -> Result<u32, PipeError> {
            let handle = HANDLE(self.file.as_raw_handle() as _);
            let mut avail: u32 = 0;
            let r = unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut avail), None) };
            match r {
                Ok(()) => Ok(avail),
                Err(e) => {
                    // 管道断了：让调用方走断线逻辑，而不是无限重试
                    Err(PipeError::Win(win32_code(&e), e.message().to_string()))
                }
            }
        }

        fn buffered_len(&self) -> usize {
            self.rbuf.len().saturating_sub(self.rpos)
        }

        fn compact_rbuf(&mut self) {
            if self.rpos == 0 {
                return;
            }
            if self.rpos >= self.rbuf.len() {
                self.rbuf.clear();
                self.rpos = 0;
            } else if self.rpos >= 64 * 1024 && self.rpos * 2 >= self.rbuf.len() {
                // 只在已消费前缀较大且占了一半以上时搬移，避免每次循环都做 O(n) 拷贝。
                self.rbuf.drain(..self.rpos);
                self.rpos = 0;
            }
        }

        /// 若 `rbuf` 剩余字节已够一帧就切出来并推进 `rpos`；不够则原样保留返回 `Ok(None)`。
        fn take_buffered_string(&mut self) -> Result<Option<String>, PipeError> {
            let buffered = self.buffered_len();
            if buffered < crate::frame::LEN_BYTES {
                return Ok(None);
            }
            let hdr_start = self.rpos;
            let mut len_bytes = [0u8; crate::frame::LEN_BYTES];
            len_bytes.copy_from_slice(&self.rbuf[hdr_start..hdr_start + crate::frame::LEN_BYTES]);
            let len = u32::from_le_bytes(len_bytes) as usize;
            if len > crate::frame::MAX_FRAME {
                return Err(PipeError::Frame(crate::frame::FrameError::TooLarge {
                    len,
                    max: crate::frame::MAX_FRAME,
                }));
            }
            let frame_total = crate::frame::LEN_BYTES + len;
            if buffered < frame_total {
                return Ok(None);
            }
            let payload_start = hdr_start + crate::frame::LEN_BYTES;
            let end = hdr_start + frame_total;
            let bytes = self.rbuf[payload_start..end].to_vec();
            self.rpos = end;
            self.compact_rbuf();
            String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| PipeError::Frame(crate::frame::FrameError::NotUtf8))
        }

        /// 复制一份底层句柄（DuplicateHandle）。
        ///
        /// # ⚠ 这个 API 有已知问题，不要用于「一读一写」
        ///
        /// 原本的设计意图是：GUI 起一个线程阻塞在 recv 上收推送事件，
        /// 另一个线程发请求。单个 Connection 的 recv/send 都要 `&mut self`，
        /// 做不到同时，所以用 try_clone 分出两个句柄。
        ///
        /// **实测这条路走不通。** 复现步骤：
        ///
        /// 1. `conn.try_clone()` 得到 handshake
        /// 2. 用 handshake 发 ping、收 pong（握手）
        /// 3. 把 handshake 交给读线程，conn 用于写
        /// 4. 发 `sessions` → 正常返回
        /// 5. 发 `read` → **永久挂住，engine 侧根本没收到这个请求**
        ///
        /// 已排除：
        ///
        /// - 不是 engine 的问题（同一个 engine，单句柄跑 5 个请求全成功）
        /// - 不是协议问题（请求 JSON 正确，worker 日志显示已发出）
        /// - 不是写失败（`write.send()` 返回 Ok）
        ///
        /// 根因是 Windows 命名管道的句柄复制语义：`DuplicateHandle` 复制出的
        /// **同一个内核管道对象**的第二个句柄，在「一个句柄阻塞读、另一个句柄写」
        /// 这个组合下行为不可靠。具体是哪个环节丢的帧没有进一步深挖 ——
        /// 因为它没有正确的用法，深挖也没有收益。
        ///
        /// # 正确的做法
        ///
        /// **一个连接、一个句柄、一把锁。**
        ///
        /// ```text
        /// Connection 由 Arc<Mutex<Connection>> 持有
        /// 读线程：lock -> 非阻塞探测/短超时读 -> unlock
        /// 写线程：lock -> send -> unlock
        /// ```
        ///
        /// 代价是读写不能真正并发（一次只有一个持有锁）。
        /// 对这个协议完全够用：请求/响应是低频的（人点一下才一次），
        /// 事件推送也是低频的（有人发消息才推）。
        ///
        /// # 那这个 API 还留着做什么
        ///
        /// 只用于**不需要并发**的场景 —— 比如「复制一份句柄占用另一个实例」，
        /// 或者只是想多一个 owner 而不打算同时用。
        ///
        /// 保留而不删除，是因为「复制出的句柄确实指向同一条管道」这个事实本身有用
        /// （用于多 owner 持有同一条连接）。但**不要**据此认为可以一读一写。
        pub fn try_clone(&self) -> Result<Connection, PipeError> {
            Ok(Connection {
                file: self.file.try_clone()?,
                // 克隆句柄与原句柄共享同一个内核管道读位置，rbuf 里未消费的字节只属于原连接；
                // 复制 rbuf 会让同一段字节被读两次。try_clone 仅用于不并发读写的多 owner 场景。
                rbuf: Vec::new(),
                rpos: 0,
            })
        }
    }

    impl Read for Connection {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            // 走 Read trait 的调用方也必须先拿 rbuf 里的残帧字节，否则直接读 file 会跳字节错位。
            if self.rpos < self.rbuf.len() {
                let n = (self.rbuf.len() - self.rpos).min(buf.len());
                buf[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
                self.rpos += n;
                self.compact_rbuf();
                return Ok(n);
            }
            self.file.read(buf)
        }
    }

    impl Write for Connection {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.file.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    /// 管道服务端。
    ///
    /// # 用法
    ///
    /// ```text
    /// let srv = PipeServer::bind()?;
    /// loop {
    ///     let conn = srv.accept()?;      // 阻塞，等一个客户端
    ///     thread::spawn(move || handle(conn));
    /// }
    /// ```
    ///
    /// # 为什么 accept 每次都要新建一个管道实例
    ///
    /// Windows 命名管道的模型是：**一个实例只能给一个客户端用**。
    /// 一个实例断开后要么 `DisconnectNamedPipe` 再 `ConnectNamedPipe`
    /// 复用，要么建新的。
    ///
    /// 我们选择每次都新建 —— 复用有状态残留风险（上一条连接的
    /// 未读数据），而建实例的开销在这个场景（人手点一下）完全无所谓。
    pub struct PipeServer {
        name: String,
        stop: Arc<AtomicBool>,
    }

    impl PipeServer {
        /// 绑定（只是记下名字，真正建实例在 accept 里）。
        ///
        /// # 为什么不在这里就建实例
        ///
        /// 如果在这里建一个实例并 ConnectNamedPipe，那么在第一个
        /// 客户端连上之前，其他想连的客户端会看到 "管道忙"。
        /// 在 accept 里建就没有这个窗口期。
        pub fn bind() -> Result<Self, PipeError> {
            Self::bind_named(&super::pipe_name())
        }

        /// 用指定名字绑定。
        ///
        /// # 为什么需要
        ///
        /// 1. **测试**：多个测试并行跑时如果共用管道名，会互相串连 ——
        ///    一个测试的客户端连到另一个测试的服务端上。我第一次跑就踩了：
        ///    4 个测试里 3 个失败，症状是"收到了别人的 echo 前缀"。
        /// 2. 将来支持多实例（比如连两个微信号）时也是同一个需求。
        pub fn bind_named(full_name: &str) -> Result<Self, PipeError> {
            Ok(Self {
                name: full_name.to_string(),
                stop: Arc::new(AtomicBool::new(false)),
            })
        }

        /// 拿一个停止信号句柄。
        ///
        /// # 为什么需要
        ///
        /// accept 阻塞在 `ConnectNamedPipe` 里，进程要退出时
        /// 没法打断它。线程会卡在那里，join 永远等不到。
        ///
        /// 这里提供一个标志：设置后，accept 会以 100ms 超时轮询，
        /// 发现标志就返回错误，让调用方的循环退出。
        ///
        /// 代价是 accept 从"完全阻塞"变成"100ms 轮询"——
        /// 对空闲时的 CPU 有极小浪费，但换来能干净退出。
        pub fn stop_handle(&self) -> Arc<AtomicBool> {
            self.stop.clone()
        }

        /// 等一个客户端连上。
        ///
        /// # 警告：这会无限阻塞
        ///
        /// ConnectNamedPipe 在没有客户端时不会返回。这个方法的
        /// 唯一正确用法是**在一个专门的 accept 线程里调用**，
        /// 把结果通过 channel 交给主逻辑。
        ///
        /// 我踩过一次：在 engine 的主循环里直接调它，循环体里的
        /// 「处理请求队列」「检查配置变化」就永远执行不到了 ——
        /// 客户端连上后主线程一直卡在等第二个连接，
        /// 第一个客户端的请求永远得不到响应。
        ///
        /// 症状是「连上了，发请求，没有任何响应，也不报错」。
        ///
        /// 所以 accept_loop 才是给调用方用的入口，
        /// 这个方法留给需要自己控制线程的场合。
        pub fn accept(&self) -> Result<Connection, PipeError> {
            let name_w = wide(&self.name);

            if self.stop.load(Ordering::SeqCst) {
                return Err(PipeError::Io(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "服务端正在停止",
                )));
            }

            // SD 构造失败必须 fail-closed：宁可本次 accept 报错，也不建默认权限的裸管道。
            // sa 在本栈帧存活到 CreateNamedPipeW 返回；其指向的 SD 地址进程内常驻不释放。
            let sa = pipe_security_attributes()?;
            let handle = unsafe {
                CreateNamedPipeW(
                    PCWSTR(name_w.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    MAX_INSTANCES.min(PIPE_UNLIMITED_INSTANCES),
                    BUF_SIZE,
                    BUF_SIZE,
                    0,
                    Some(&sa as *const SECURITY_ATTRIBUTES),
                )
            };

            if handle == INVALID_HANDLE_VALUE {
                let e = std::io::Error::last_os_error();
                return Err(PipeError::Win(
                    e.raw_os_error().unwrap_or(0) as u32,
                    e.to_string(),
                ));
            }

            // 等客户端连上；ERROR_PIPE_CONNECTED 表示客户端先一步连上，按成功处理。
            let connected = unsafe { ConnectNamedPipe(handle, None) };
            match connected {
                Ok(()) => {}
                Err(e) if win32_code(&e) == ERROR_PIPE_CONNECTED.0 => {}
                Err(e) => {
                    unsafe {
                        let _ = DisconnectNamedPipe(handle);
                        let _ = CloseHandle(handle);
                    }
                    return Err(PipeError::Win(win32_code(&e), e.message().to_string()));
                }
            }

            if self.stop.load(Ordering::SeqCst) {
                unsafe {
                    let _ = DisconnectNamedPipe(handle);
                    let _ = CloseHandle(handle);
                }
                return Err(PipeError::Io(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "服务端正在停止",
                )));
            }

            let raw: RawHandle = handle.0 as RawHandle;
            let file = unsafe { std::fs::File::from_raw_handle(raw) };
            Ok(Connection {
                file,
                rbuf: Vec::new(),
                rpos: 0,
            })
        }
        /// 在后台线程里持续 accept，把连接通过 channel 送出。
        ///
        /// # 为什么必须这样
        ///
        /// ConnectNamedPipe 是阻塞的，而且**没有可用的超时机制**
        /// （超时要把管道改成 overlapped 模式，代码复杂度翻几倍）。
        ///
        /// 所以正确做法是：accept 单独一个线程，主逻辑从 channel 收连接。
        /// 这样主循环可以继续做别的事（处理请求、检查配置、响应退出信号）。
        ///
        /// # 返回的 receiver 关闭时会怎样
        ///
        /// receiver 被 drop 后，accept 线程的 send 会失败，线程自行退出。
        /// 不需要额外的停止信号。
        pub fn accept_loop(&self) -> std::sync::mpsc::Receiver<Result<Connection, PipeError>> {
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = self.stop.clone();
            let name = self.name.clone();

            std::thread::Builder::new()
                .name("pipe-accept".into())
                .spawn(move || {
                    // 共享同一份 stop 句柄，确保服务端停止信号能直接终止 srv.accept()
                    let srv = PipeServer {
                        name,
                        stop: stop.clone(),
                    };

                    loop {
                        if stop.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        match srv.accept() {
                            Ok(c) => {
                                if tx.send(Ok(c)).is_err() {
                                    // 接收端没了，退出
                                    return;
                                }
                            }
                            Err(_) => {
                                // stop 被设置时 accept 会返回 Interrupted，
                                // 其他错误短暂等待后重试（别把整个服务弄死）
                                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(50));
                            }
                        }
                    }
                })
                .expect("spawn accept thread");

            rx
        }
    }

    /// 探测是否已有 engine 在监听。
    ///
    /// # 为什么需要
    ///
    /// 用户很容易双击两次 wxlink-engine.exe，或者 GUI 自动拉起一个、
    /// 用户又手动开了一个。两个 engine 同时跑是**危险的**：
    ///
    /// - 两个都跑监视线程 → 同一条消息被回复两次
    /// - 两个都注入 → 每次注入都重新 LoadLibrary，白耗 1 秒
    /// - 两个抢同一个管道名 → 客户端连到哪个不确定
    ///
    /// 所以启动前先探一下。
    ///
    /// # 为什么靠管道而不是互斥体
    ///
    /// 管道名已经天然唯一（带用户 SID 哈希）。再引入一个命名互斥体
    /// 等于维护两套唯一性机制，还要处理「互斥体没释放但管道没了」
    /// 这种不一致。探管道就够了。
    ///
    /// # 局限
    ///
    /// 这是**检查后使用**，两个进程同时启动仍可能都通过检查。
    /// 真正的原子性要靠 `CreateNamedPipeW` 的第一个实例成功与否，
    /// 但那要在 bind 时就建实例，会和 accept_loop 的架构打架。
    ///
    /// 实际影响很小：人手双击两个的间隔远大于启动耗时。
    /// 检查是否已有一个运行中的同类 engine 实例（优先认 `WXLINK_TEST_PIPE` 隔离管道）。
    pub fn probe_existing() -> bool {
        let name = super::active_pipe_name();
        probe_existing_named(&name)
    }

    /// 检查指定管道名是否已存在管道实例（只探测，不打开、不占用连接、不触发对端 accept）。
    ///
    /// # 为什么改用 `WaitNamedPipeW`
    ///
    /// 原实现用 `connect_named(name, 200).is_ok()` 探测：每次探测都会真实连上一根管道实例，
    /// 让服务端 `accept` 唤醒并为这次「假连接」白建 worker 线程（engine 一次启动流程里被反复探测
    /// 会白建好几条连接与线程），随后探测方立刻 drop 断开还制造无意义的断连日志。
    /// `WaitNamedPipeW` 只查询命名管道是否存在可连接实例，从不打开句柄、不占实例名额。
    ///
    /// # 返回值判定（为什么只有 code 2 返回 false）
    ///
    /// 只有 `ERROR_FILE_NOT_FOUND`（2）才说明管道内核对象根本不存在（服务端未创建实例）。
    /// `ERROR_SEM_TIMEOUT`（121）/`ERROR_PIPE_BUSY`（231）说明管道存在但实例正忙，
    /// `ERROR_ACCESS_DENIED`（5）说明管道存在但当前令牌无权连接 —— 其它非 2 错误同理，
    /// 一律返回 `true`。尤其 **busy 绝不能当成「没在运行」**，否则 engine 启动前自检
    /// 会在已有实例忙碌时误判并启动第二个 engine，造成双注入、同一条消息重复发送。
    pub fn probe_existing_named(name: &str) -> bool {
        let name_w = wide(name);
        // windows 0.58 的 WaitNamedPipeW 返回原始 BOOL 而非 Result，失败码要立即取 GetLastError，
        // 不能隔其它 API 调用；win32_code 处理 HRESULT 低 16 位（见上方 win32_code 注释）。
        // nTimeout 传 NMPWAIT_NOWAIT(1)：0 在 Win32 里是 NMPWAIT_USE_DEFAULT_WAIT（会用服务端默认约 50ms 超时）而非立即返回。
        let ok = unsafe { WaitNamedPipeW(PCWSTR(name_w.as_ptr()), 1) };
        if ok.as_bool() {
            return true;
        }
        let e = windows::core::Error::from_win32();
        win32_code(&e) != 2
    }

    // ─── 客户端 ───

    /// 连接 engine。
    ///
    /// # 超时
    ///
    /// `wait_ms` 只用于等**已存在但实例全忙**（`ERROR_PIPE_BUSY`）的管道空出实例；
    /// 若管道根本不存在（`ERROR_FILE_NOT_FOUND`）立即返回 [`PipeError::NotRunning`] 不等待。
    pub fn connect(wait_ms: u32) -> Result<Connection, PipeError> {
        connect_named(&super::pipe_name(), wait_ms)
    }

    /// 连指定名字的管道。
    ///
    /// 见 [`PipeServer::bind_named`]：主要给测试和多端点路由用。
    ///
    /// # code 2 立即失败、code 231 循环等待（为什么不对称）
    ///
    /// 服务端一旦执行过第一个 `CreateNamedPipeW` 创建了管道对象，此后客户端 `CreateFileW`
    /// 只会「连接成功」或报 `ERROR_PIPE_BUSY`（231，当前可连接实例都被占满），**绝不会再报
    /// `ERROR_FILE_NOT_FOUND`（2）**。code 2 只意味着管道对象还没建出来（服务端没启动，或
    /// 刚拉起进程还没跑到 `accept`）。对 code 2 在原 `wait_ms` 内睡 25ms 空转 2000ms，
    /// 只是让「engine 没跑」的快速失败与双管道 fallback 白白多等两秒；改为立即返回
    /// `NotRunning`（带实际尝试的 `name`），需要等进程拉起的调用方在自有重连循环里处理。
    /// 231 保持原有 25ms 间隔循环等待到 `wait_ms` 满的 `deadline`，超时返回 `PipeError::Timeout`。
    pub fn connect_named(name: &str, wait_ms: u32) -> Result<Connection, PipeError> {
        let name_w = wide(name);

        let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms as u64);

        loop {
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(name_w.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            };

            match handle {
                Ok(h) => {
                    let raw: RawHandle = h.0 as RawHandle;
                    let file = unsafe { std::fs::File::from_raw_handle(raw) };
                    return Ok(Connection {
                        file,
                        rbuf: Vec::new(),
                        rpos: 0,
                    });
                }
                Err(e) => {
                    // ★ 这里必须用 win32_code() 而不是 e.code().0：
                    // e.code() 是 HRESULT（如 0x80070002），直接和 2 比较永远不相等，
                    // 会把「管道不存在」误判成未知致命 Win 错误。取低 16 位才是 Win32 错误码。
                    let code = win32_code(&e);
                    if code == 2 {
                        // 2 = ERROR_FILE_NOT_FOUND：管道对象不存在，立即快速失败。
                        // 带上实际连的名字，别报全局默认名（见枚举注释）。
                        return Err(PipeError::NotRunning {
                            name: name.to_string(),
                        });
                    }
                    // 231 = ERROR_PIPE_BUSY：实例都用完了，稍等再试直到 deadline。
                    if code != 231 {
                        return Err(PipeError::Win(code, e.message().to_string()));
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(PipeError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    /// 测试专用连接辅助：仅对「服务端线程还没跑到第一个 `CreateNamedPipeW`」的启动窗口
    /// 在调用方重试 `NotRunning`。生产 `connect_named` 本身对 code 2 是立即返回的，
    /// 各测试若先 spawn accept 线程再立即连接，必须经本辅助避开这段启动竞态。
    #[cfg(test)]
    pub(super) fn connect_test_client(name: &str, wait_ms: u32) -> Result<Connection, PipeError> {
        let start = std::time::Instant::now();
        loop {
            match connect_named(name, wait_ms) {
                Ok(c) => return Ok(c),
                Err(e @ PipeError::NotRunning { .. }) => {
                    if start.elapsed() >= Duration::from_millis(wait_ms.max(1) as u64) {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 一次性管道 RPC 调用错误分类（供 MCP / CLI / ctl 等短连接客户端复用）。
    #[derive(Debug)]
    pub enum CallError {
        Connect(PipeError),
        Transport(PipeError),
        Protocol(String),
        Remote(crate::ErrorInfo),
        ReadTimeout(Duration),
    }

    impl CallError {
        pub fn into_error_info(self) -> crate::ErrorInfo {
            match self {
                Self::Connect(e) => {
                    let code = match &e {
                        PipeError::NotRunning { .. } | PipeError::Timeout => "engine_unavailable",
                        _ => "internal",
                    };
                    crate::ErrorInfo::new(code, format!("engine 没在运行: {e}"))
                }
                Self::Transport(e) => crate::ErrorInfo::new("internal", format!("通信失败: {e}")),
                Self::Protocol(msg) => crate::ErrorInfo::new("internal", msg),
                Self::Remote(e) => e,
                Self::ReadTimeout(d) => {
                    crate::ErrorInfo::new("internal", format!("等响应超时（{}s）", d.as_secs()))
                }
            }
        }
    }

    impl std::fmt::Display for CallError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Connect(e) => write!(f, "连不上 engine: {e}"),
                Self::Transport(e) => write!(f, "管道通信失败: {e}"),
                Self::Protocol(msg) => write!(f, "{msg}"),
                Self::Remote(e) => write!(f, "错误 [{}]: {}", e.code, e.message),
                Self::ReadTimeout(d) => write!(f, "等响应超时（{}s）", d.as_secs()),
            }
        }
    }

    impl std::error::Error for CallError {}

    /// 把解析失败的原文截断到前 256 个字符并附总字节数。
    ///
    /// 对端若发来超大畸形帧（单帧上限 8MB），把 `msg` 原样塞进错误字符串会在日志和 MCP 错误里
    /// 整段复制数 MB；`.chars().take(256)` 按字符切，不会切断多字节 UTF-8 字符边界。
    fn preview_raw_msg(msg: &str) -> String {
        let preview: String = msg.chars().take(256).collect();
        format!("{preview}（原文共 {} 字节）", msg.len())
    }

    /// 对指定管道发起一次 Request -> Response 同步调用（自动回调穿插的 Event、跳过 id 不匹配的响应）。
    ///
    /// `read_timeout` 从 `send` 前开始计时，约束「发送 + 收满一帧完整响应（含分片拼装与跳帧）」
    /// 的总预算，不再只是「等首字节到达」。
    pub fn call_once_named(
        name: &str,
        id: u64,
        op: crate::Op,
        params: serde_json::Map<String, serde_json::Value>,
        connect_wait_ms: u32,
        read_timeout: Option<Duration>,
        mut on_event: Option<&mut dyn FnMut(crate::Event)>,
    ) -> Result<serde_json::Value, CallError> {
        let mut conn = connect_named(name, connect_wait_ms).map_err(CallError::Connect)?;
        let req = crate::Request {
            id,
            v: crate::PROTO_VERSION,
            op: op.as_str().to_string(),
            params,
        };
        let text = serde_json::to_string(&req)
            .map_err(|e| CallError::Protocol(format!("请求序列化失败: {e}")))?;
        // start 放在 send 前，把 send 耗时也纳入总超时预算。
        let start = std::time::Instant::now();
        conn.send(&text).map_err(CallError::Transport)?;

        let deadline = read_timeout.map(|d| start + d);
        let mut skipped_responses = 0u32;
        loop {
            let msg = match deadline {
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(std::time::Instant::now());
                    match conn.recv_timeout(remaining) {
                        Ok(Some(t)) => t,
                        Ok(None) => {
                            return Err(CallError::ReadTimeout(read_timeout.unwrap_or_default()));
                        }
                        Err(e) => return Err(CallError::Transport(e)),
                    }
                }
                None => match conn.recv() {
                    Ok(Some(t)) => t,
                    Ok(None) => return Err(CallError::Protocol("engine 关闭了连接".to_string())),
                    Err(e) => return Err(CallError::Transport(e)),
                },
            };

            match crate::ServerMsg::parse(&msg) {
                Ok(crate::ServerMsg::Event(ev)) => {
                    if let Some(cb) = on_event.as_deref_mut() {
                        cb(ev);
                    }
                }
                Ok(crate::ServerMsg::Response(r)) => {
                    if r.id != id {
                        // engine 对合法 Request 都回显 req.id（dispatch/main 的 Response::ok/err），
                        // 不匹配的多半是串包或残留响应；跳帧设上限，防对端持续发错 id 帧死循环。
                        skipped_responses += 1;
                        if skipped_responses > 1000 {
                            return Err(CallError::Protocol(
                                "连续收到超过 1000 个 id 不匹配的响应帧，放弃本次调用".to_string(),
                            ));
                        }
                        continue;
                    }
                    if r.ok {
                        return Ok(r.data.unwrap_or(serde_json::Value::Null));
                    }
                    return Err(CallError::Remote(r.error.unwrap_or_else(|| {
                        crate::ErrorInfo::new("internal", "engine 返回失败但没给 error 字段")
                    })));
                }
                Err(e) => {
                    return Err(CallError::Protocol(format!(
                        "响应解析失败: {e}; 原文: {}",
                        preview_raw_msg(&msg)
                    )));
                }
            }
        }
    }

    /// 把 `PipeError` 转成不带误导性固定标签的连接原因描述。
    ///
    /// `PipeError::Display` 自身写死了「engine 没在运行」；连独立 bot 控制管道失败时
    /// 不能再说 engine，所以 `NotRunning` / `Timeout` 在这里按真实原因重写。
    fn describe_connect_error(e: &PipeError) -> String {
        match e {
            PipeError::NotRunning { name } => format!("管道 {name} 不存在或未在监听"),
            PipeError::Timeout => "连接超时（管道实例忙）".to_string(),
            other => other.to_string(),
        }
    }

    /// 对指定管道发起一次 Request -> Response 同步调用，并在错误文案中使用传入的 `label`。
    ///
    /// 与 [`call_once_named`] 的差异：
    /// - 错误类型为 [`BotCallError`]，文案带 `label` 而不是写死 `engine`；
    /// - 两者都严格校验响应 `r.id == 请求 id`，不匹配的响应帧跳过（设跳帧上限防死循环）；
    /// - 严格区分「连接建立前失败」（`unreachable = true`）与「连接后业务拒绝 / 超时 / 断开」
    ///   （`unreachable = false`）。
    ///
    /// `read_timeout` 与 `call_once_named` 一样从 `send` 前计时，约束「发送 + 收满一帧匹配响应」
    /// 的总预算：半帧分片在预算内迟迟不齐也会按时超时，不再被同步 `recv` 无限卡住。
    // 参数列表刻意与 `call_once_named` 一一对应（只多一个 `label`），方便调用点并排替换。
    #[allow(clippy::too_many_arguments)]
    pub fn call_once_labeled(
        name: &str,
        label: &str,
        id: u64,
        op: crate::Op,
        params: serde_json::Map<String, serde_json::Value>,
        connect_wait_ms: u32,
        read_timeout: Option<Duration>,
        mut on_event: Option<&mut dyn FnMut(crate::Event)>,
    ) -> Result<serde_json::Value, BotCallError> {
        // 只有这一步失败才能保证请求字节还没离开本进程，标记为 unreachable 允许路由层换管道。
        let mut conn = connect_named(name, connect_wait_ms)
            .map_err(|e| BotCallError::unreachable(label, describe_connect_error(&e)))?;
        let req = crate::Request {
            id,
            v: crate::PROTO_VERSION,
            op: op.as_str().to_string(),
            params,
        };
        let text = serde_json::to_string(&req)
            .map_err(|e| BotCallError::other(label, format!("请求序列化失败: {e}")))?;
        // start 放在 send 前，把 send 耗时也纳入总超时预算。
        let start = std::time::Instant::now();
        conn.send(&text)
            .map_err(|e| BotCallError::other(label, format!("发送请求失败: {e}")))?;

        let deadline = read_timeout.map(|d| start + d);
        let mut skipped_responses = 0u32;
        loop {
            let msg = match deadline {
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(std::time::Instant::now());
                    match conn.recv_timeout(remaining) {
                        Ok(Some(t)) => t,
                        Ok(None) => {
                            let ms = read_timeout.unwrap_or_default().as_millis();
                            return Err(BotCallError::other(
                                label,
                                format!("等响应超时（{ms}ms）"),
                            ));
                        }
                        Err(e) => {
                            return Err(BotCallError::other(label, format!("读取响应失败: {e}")));
                        }
                    }
                }
                None => match conn.recv() {
                    Ok(Some(t)) => t,
                    Ok(None) => {
                        return Err(BotCallError::other(label, "对方在未返回响应前关闭了连接"));
                    }
                    Err(e) => {
                        return Err(BotCallError::other(label, format!("读取响应失败: {e}")));
                    }
                },
            };

            match crate::ServerMsg::parse(&msg) {
                Ok(crate::ServerMsg::Event(ev)) => {
                    if let Some(cb) = on_event.as_deref_mut() {
                        cb(ev);
                    }
                }
                Ok(crate::ServerMsg::Response(r)) => {
                    if r.id != id {
                        // 不消费本次请求：继续等匹配本请求 id 的响应（若随后断开会在下一轮报错）。
                        skipped_responses += 1;
                        if skipped_responses > 1000 {
                            return Err(BotCallError::other(
                                label,
                                "连续收到超过 1000 个 id 不匹配的响应帧，放弃本次调用".to_string(),
                            ));
                        }
                        continue;
                    }
                    if r.ok {
                        return Ok(r.data.unwrap_or(serde_json::Value::Null));
                    }
                    let info = r.error.unwrap_or_else(|| {
                        crate::ErrorInfo::new(
                            "internal",
                            format!("{label} 返回失败但没给 error 字段"),
                        )
                    });
                    return Err(BotCallError::remote(label, info));
                }
                Err(e) => {
                    return Err(BotCallError::other(
                        label,
                        format!("响应解析失败: {e}; 原文: {}", preview_raw_msg(&msg)),
                    ));
                }
            }
        }
    }

    /// bot 控制调用的统一路由：先 engine 控制管道，仅当 engine 不可达时才试独立 bot 控制管道。
    ///
    /// # 防重复执行红线
    ///
    /// - engine 返回 `ok:false`（如 `not_allowed` / `rate_limited` / `bad_params`）说明 engine
    ///   活着且已处理过请求，直接把业务错误交还调用方，**绝不**去独立 bot 再发一遍。
    /// - engine 连上后超时、断开或协议错误同理不 fallback：写操作可能已经在执行。
    /// - 只有 `connect_named` 阶段失败（管道不存在 / 忙到超时等，请求尚未发出）才尝试
    ///   [`super::bot_pipe_name`]。两者都连不上时返回明确的中文未运行提示和两侧原因。
    pub fn call_bot_op(
        op: crate::Op,
        params: serde_json::Map<String, serde_json::Value>,
        read_timeout: Option<Duration>,
    ) -> Result<serde_json::Value, BotCallError> {
        call_bot_op_on(
            &super::active_pipe_name(),
            &super::bot_pipe_name(),
            op,
            params,
            read_timeout,
        )
    }

    /// 可显式指定两端管道名的路由实现（单测无需改进程环境变量，避免并行测试互相干扰）。
    pub(super) fn call_bot_op_on(
        engine_pipe: &str,
        bot_pipe: &str,
        op: crate::Op,
        params: serde_json::Map<String, serde_json::Value>,
        read_timeout: Option<Duration>,
    ) -> Result<serde_json::Value, BotCallError> {
        const ENGINE_CONNECT_WAIT_MS: u32 = 150;
        const BOT_CONNECT_WAIT_MS: u32 = 100;

        // 每次尝试都是独立短连接，共用一个非 0 请求 id 便于两端日志对照同一逻辑调用。
        let id = next_oneshot_id();
        let first_err = match call_once_labeled(
            engine_pipe,
            "engine",
            id,
            op,
            params.clone(),
            ENGINE_CONNECT_WAIT_MS,
            read_timeout,
            None,
        ) {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if !first_err.unreachable {
            return Err(first_err);
        }

        match call_once_labeled(
            bot_pipe,
            "独立 wxlink-bot",
            id,
            op,
            params,
            BOT_CONNECT_WAIT_MS,
            read_timeout,
            None,
        ) {
            Ok(v) => Ok(v),
            Err(second_err) => {
                if !second_err.unreachable {
                    return Err(second_err);
                }
                Err(BotCallError {
                    message: format!(
                        "自动回复未运行（engine 与独立 wxlink-bot 控制管道均不可达）：{}；{}",
                        first_err.message, second_err.message
                    ),
                    unreachable: true,
                    remote: None,
                })
            }
        }
    }

    /// 生成一次性短连接的非 0 请求 id（`0` 是事件保留 id）。
    fn next_oneshot_id() -> u64 {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if id == crate::EVENT_ID {
            1
        } else {
            id
        }
    }

    #[cfg(test)]
    mod security_tests {
        use std::os::windows::io::AsRawHandle;
        use std::time::Duration;

        use windows::core::PWSTR;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

        use super::{connect_test_client, current_user_sid_string, PipeServer};

        #[test]
        fn bind_named_pipe_has_private_dacl_only_user_and_system() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let name = format!(r"\\.\pipe\wxlink-test-dacl-{}-{stamp}", std::process::id());
            let srv = PipeServer::bind_named(&name).expect("bind_named 失败");
            let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();

            let h = std::thread::spawn(move || -> Result<(), String> {
                let mut sc = srv.accept().map_err(|e| format!("accept: {e}"))?;
                // 读测试管道自身句柄的真实内核 DACL（不是把构造输入的 SDDL 字符串再读一遍）。
                let raw_h = HANDLE(sc.file.as_raw_handle());
                let mut psd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
                let rc = unsafe {
                    GetSecurityInfo(
                        raw_h,
                        SE_KERNEL_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        None,
                        None,
                        None,
                        None,
                        Some(&mut psd),
                    )
                };
                if rc != ERROR_SUCCESS {
                    let _ = tx.send(Err(format!("GetSecurityInfo 失败: {}", rc.0)));
                } else {
                    let mut text = PWSTR::null();
                    let conv = unsafe {
                        ConvertSecurityDescriptorToStringSecurityDescriptorW(
                            psd,
                            SDDL_REVISION_1,
                            DACL_SECURITY_INFORMATION,
                            &mut text,
                            None,
                        )
                    };
                    let sddl_res = match conv {
                        Ok(()) => unsafe { text.to_string() }
                            .map_err(|e| format!("SDDL UTF-16 解码失败: {e}")),
                        Err(e) => Err(format!("SDDL 转换失败: {e}")),
                    };
                    if !text.0.is_null() {
                        unsafe {
                            let _ = LocalFree(HLOCAL(text.0 as *mut std::ffi::c_void));
                        }
                    }
                    if !psd.0.is_null() {
                        unsafe {
                            let _ = LocalFree(HLOCAL(psd.0));
                        }
                    }
                    let _ = tx.send(sddl_res);
                }

                // 顺带确认收紧 DACL 后当前用户自己仍能正常收发数据。
                let got = sc
                    .recv()
                    .map_err(|e| format!("服务端 recv: {e}"))?
                    .ok_or_else(|| "客户端未发数据就关闭".to_string())?;
                sc.send(&format!("echo:{got}"))
                    .map_err(|e| format!("服务端 send: {e}"))?;
                Ok(())
            });

            let mut cc = connect_test_client(&name, 5000).expect("当前用户应能连上私有测试管道");
            let sddl = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("未收到 DACL 读取结果")
                .expect("GetSecurityInfo / SDDL 转换失败");
            let user_sid = current_user_sid_string().expect("取当前用户 SID");

            assert!(sddl.starts_with("D:P"), "DACL 必须关闭继承（D:P）: {sddl}");
            assert!(sddl.contains(&user_sid), "DACL 缺少当前用户 SID: {sddl}");
            assert!(sddl.contains("SY"), "DACL 缺少 SYSTEM(SY): {sddl}");
            // 内核把输入 SDDL 的 GA（GENERIC_ALL）规范映射为文件/管道对象特定权限后，回读 SDDL 显示为 FA。
            assert!(
                sddl.contains("GA") || sddl.contains("FA"),
                "DACL 应授予完全控制 GA/FA: {sddl}"
            );
            for broad in [
                ";;;WD)",
                ";;;AN)",
                ";;;BU)",
                ";;;AU)",
                "S-1-1-0",
                "S-1-5-7",
                "S-1-5-32-545",
            ] {
                assert!(!sddl.contains(broad), "DACL 不应含宽主体 {broad}: {sddl}");
            }

            cc.send("dacl-check").expect("客户端发送");
            assert_eq!(
                cc.recv().expect("客户端接收").as_deref(),
                Some("echo:dacl-check")
            );
            drop(cc);
            h.join().expect("服务端线程 panic").expect("服务端处理失败");
        }
    }
}

#[cfg(windows)]
pub use imp::{
    call_bot_op, call_once_labeled, call_once_named, connect, connect_named, probe_existing,
    probe_existing_named, CallError, Connection, PipeServer,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_stable_and_prefixed() {
        let a = pipe_name();
        let b = pipe_name();
        assert_eq!(a, b, "同一进程内必须稳定");
        assert!(a.starts_with(PIPE_PREFIX), "前缀不对: {a}");
        assert!(a.len() > PIPE_PREFIX.len(), "要有用户后缀: {a}");
    }

    #[test]
    fn user_tag_is_eight_hex_chars() {
        let t = user_tag();
        assert_eq!(t.len(), 8, "FNV-1a 32 位应当是 8 个十六进制字符: {t}");
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()), "非十六进制: {t}");
    }

    #[test]
    fn cloned_connection_shares_the_same_pipe() {
        // try_clone 的两个副本必须读写同一条管道，不能各读各的。
        //
        // 这里用一个真实管道验证：原连接读、克隆连接写，
        // 对端应当收到克隆连接写的那个帧。
        let tag = format!(
            "clone-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0)
        );
        let name = format!("{PIPE_PREFIX}test-{tag}");
        let srv_name = name.clone();

        let handle = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut conn = srv.accept().expect("accept");
            // 客户端会发两帧：一帧来自原连接，一帧来自克隆连接
            let a = conn.recv().expect("recv a").expect("eof");
            let b = conn.recv().expect("recv b").expect("eof");
            (a, b)
        });

        let mut c1 = super::imp::connect_test_client(&name, 3000).expect("connect");
        let mut c2 = c1.try_clone().expect("try_clone");

        // 一写一读的分工：c1 写，c2 写也一样（都是同一条管道）
        c1.send("来自原连接").expect("send 1");
        c2.send("来自克隆连接").expect("send 2");

        let (a, b) = handle.join().expect("服务端线程 panic");
        assert_eq!(a, "来自原连接");
        assert_eq!(b, "来自克隆连接");
    }

    #[test]
    fn user_tag_differs_for_different_inputs() {
        // 这是"不同用户不互相干扰"的基础，直接验证哈希函数本身
        fn fnv(s: &str) -> u32 {
            let mut h: u32 = 0x811c_9dc5;
            for b in s.as_bytes() {
                h ^= *b as u32;
                h = h.wrapping_mul(0x0100_0193);
            }
            h
        }
        assert_ne!(fnv("DOMAIN\\alice"), fnv("DOMAIN\\bob"));
    }
    #[test]
    fn connect_named_missing_pipe_fast_fails_and_caller_retry_connects() {
        // 新契约：code 2（管道不存在）connect_named 立即报 NotRunning，不再睡满 wait_ms；
        // 若调用方要自己等「刚 spawn、还没 CreateNamedPipeW 的服务端线程」，在调用方重试即可。
        let tag = format!(
            "code2-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0)
        );
        let name = format!(r"\\.\pipe\wxlink-test-{tag}-{}", std::process::id());

        let start = std::time::Instant::now();
        let err = connect_named(&name, 2000)
            .map(|_| ())
            .expect_err("不存在的管道必须报错");
        assert!(
            matches!(err, PipeError::NotRunning { .. }),
            "不存在的管道必须报 NotRunning，实际: {err:?}"
        );
        assert!(err.to_string().contains(&name), "错误要带实际管道名: {err}");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "code 2 不应等到 wait_ms，实际耗时 {:?}",
            start.elapsed()
        );

        let srv_name = name.clone();
        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            let got = c.recv().expect("recv").expect("eof");
            c.send(&format!("echo:{got}")).expect("send");
        });

        let mut c = super::imp::connect_test_client(&name, 3000).expect("调用方重试后应连上");
        c.send("hello").expect("send");
        assert_eq!(c.recv().unwrap().as_deref(), Some("echo:hello"));
        h.join().unwrap();
    }

    #[test]
    fn has_data_then_recv_supports_many_sequential_requests() {
        // 这是给 GUI 的「单句柄 + 一把锁 + has_data 轮询」方案的验证。
        //
        // 背景：try_clone 的一读一写会在第二个请求挂住（见 try_clone 的文档）。
        // 替代方案是单句柄串行 + has_data 探测。这条测试证明它连发多轮不丢帧。
        let tag = format!(
            "hasdata-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0)
        );
        let name = format!("{PIPE_PREFIX}test-{tag}");
        let srv_name = name.clone();

        // 服务端：对每个收到的请求回响，共 5 轮
        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            for _ in 0..5 {
                let got = c.recv().expect("recv").expect("eof");
                c.send(&format!("echo:{got}")).expect("send");
            }
        });

        let mut c = super::imp::connect_test_client(&name, 3000).expect("connect");
        for i in 0..5 {
            c.send(&format!("msg{i}")).expect("send");

            // 用 has_data 等它到达（模拟 GUI 读线程）
            let start = std::time::Instant::now();
            loop {
                if c.has_data().expect("has_data 失败") {
                    break;
                }
                if start.elapsed() > Duration::from_secs(5) {
                    panic!("第 {i} 轮 has_data 一直为 false");
                }
                std::thread::sleep(Duration::from_millis(5));
            }

            let got = c.recv().expect("recv").expect("eof");
            assert_eq!(got, format!("echo:msg{i}"), "第 {i} 轮响应不对");
        }
        h.join().unwrap();
    }

    fn unique_test_pipe(tag: &str) -> String {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(r"\\.\pipe\wxlink-test-{tag}-{}-{stamp}", std::process::id())
    }

    fn write_raw(c: &mut Connection, bytes: &[u8]) {
        std::io::Write::write_all(c, bytes).expect("写原始字节失败");
    }

    #[test]
    fn recv_timeout_keeps_half_frame_and_preserves_alignment() {
        let name = unique_test_pipe("half-timeout");
        let srv_name = name.clone();
        let (part1_tx, part1_rx) = std::sync::mpsc::channel::<()>();
        let (part2_tx, part2_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            let f1 = crate::frame::encode("第一帧：带中文的长一点的载荷".as_bytes()).unwrap();
            let f2 = crate::frame::encode("第二帧".as_bytes()).unwrap();

            // 只写长度前缀的前 2 字节，随后睡 300ms 模拟对端迟迟不发完
            write_raw(&mut c, &f1[..2]);
            part1_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            write_raw(&mut c, &f1[2..]);
            write_raw(&mut c, &f2);
            part2_tx.send(()).unwrap();

            // 等客户端收完再关闭句柄，避免「服务端先关、PeekNamedPipe 先报断管」干扰断言
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let mut c = super::imp::connect_test_client(&name, 3000).expect("connect");
        part1_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("服务端未发出前 2 字节");

        // 半帧（连 4 字节头都没凑齐）：frame_ready_to_recv=false，但 has_data 只看 avail>0 为 true
        assert!(!c.frame_ready_to_recv().expect("peek 失败"));
        assert!(c.has_data().expect("has_data 失败"));

        let start = std::time::Instant::now();
        let got = c
            .recv_timeout(Duration::from_millis(80))
            .expect("半帧超时不能报错");
        let elapsed = start.elapsed();
        assert_eq!(got, None, "半帧未收满必须返回 Ok(None)");
        assert!(
            elapsed < Duration::from_millis(250),
            "80ms 超时不应在 250ms 后才返回（说明 ReadFile 阻塞了），实际 {elapsed:?}"
        );

        // 等服务端补齐剩余字节与第二帧；此时私有缓冲里的 2 字节必须被接着拼上
        part2_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("服务端未补齐剩余字节");
        assert!(
            c.frame_ready_to_recv().expect("peek 失败"),
            "rbuf 已有 2 字节、OS 已补齐剩余后应判定整帧就绪"
        );
        assert_eq!(
            c.recv_timeout(Duration::from_millis(500))
                .unwrap()
                .as_deref(),
            Some("第一帧：带中文的长一点的载荷")
        );
        assert_eq!(
            c.recv_timeout(Duration::from_millis(500))
                .unwrap()
                .as_deref(),
            Some("第二帧"),
            "第一帧残帧拼接后绝不能破坏紧随其后的第二帧对齐"
        );
        assert!(!c.frame_ready_to_recv().expect("peek 失败"));

        done_tx.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn recv_timeout_then_blocking_recv_mixing_completes_same_frame() {
        let name = unique_test_pipe("mix-recv");
        let srv_name = name.clone();
        let (from_srv_tx, from_srv_rx) = std::sync::mpsc::channel::<u8>();
        let (to_srv_tx, to_srv_rx) = std::sync::mpsc::channel::<()>();

        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            let f1 = crate::frame::encode("混用-第一帧中文内容".as_bytes()).unwrap();
            let f2 = crate::frame::encode("混用-第二帧".as_bytes()).unwrap();
            let f3 = crate::frame::encode("混用-第三帧".as_bytes()).unwrap();

            // 第一段发 5 字节：4 字节头齐了但载荷只到 1 字节
            write_raw(&mut c, &f1[..5]);
            from_srv_tx.send(1).unwrap();
            to_srv_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            write_raw(&mut c, &f1[5..]);
            from_srv_tx.send(2).unwrap();
            to_srv_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            write_raw(&mut c, &f2);
            write_raw(&mut c, &f3);
            to_srv_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });

        let mut c = super::imp::connect_test_client(&name, 3000).expect("connect");

        assert_eq!(from_srv_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert!(!c.frame_ready_to_recv().expect("5 字节载荷未齐应为 false"));
        assert_eq!(
            c.recv_timeout(Duration::from_millis(50))
                .expect("超时读失败"),
            None
        );
        to_srv_tx.send(()).unwrap();

        assert_eq!(from_srv_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        assert!(c.frame_ready_to_recv().expect("补齐后应整帧就绪"));
        // 用阻塞 recv 接着拼 recv_timeout 留下的半帧，验证两条读路径共享同一 rbuf
        assert_eq!(
            c.recv().expect("阻塞 recv 失败").as_deref(),
            Some("混用-第一帧中文内容")
        );
        // 服务端仍在等下一个放行信号、没发后续帧；recv 后缓冲已清空，0 超时立即返回 None
        assert_eq!(c.recv_timeout(Duration::ZERO).expect("0 超时读失败"), None);
        to_srv_tx.send(()).unwrap();

        assert_eq!(
            c.recv_timeout(Duration::from_millis(500))
                .unwrap()
                .as_deref(),
            Some("混用-第二帧")
        );
        assert_eq!(
            c.recv_timeout(Duration::from_millis(500))
                .unwrap()
                .as_deref(),
            Some("混用-第三帧")
        );
        to_srv_tx.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn frame_ready_to_recv_and_recv_timeout_reject_oversize_without_alloc() {
        let name = unique_test_pipe("oversize");
        let srv_name = name.clone();
        let (wrote_tx, wrote_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            let bad_len = (crate::frame::MAX_FRAME + 1) as u32;
            write_raw(&mut c, &bad_len.to_le_bytes());
            wrote_tx.send(()).unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let mut c = super::imp::connect_test_client(&name, 3000).expect("connect");
        wrote_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("服务端未写超长头");

        let err1 = c.frame_ready_to_recv().expect_err("超长帧头必须报错");
        assert!(
            matches!(
                err1,
                PipeError::Frame(crate::frame::FrameError::TooLarge { len, max })
                    if len == crate::frame::MAX_FRAME + 1 && max == crate::frame::MAX_FRAME
            ),
            "应报 TooLarge，实际: {err1:?}"
        );
        // frame_ready_to_recv 只 peek 不消费，后续 recv_timeout 读到头后同样拒绝且不分配 8MB
        let err2 = c
            .recv_timeout(Duration::from_millis(100))
            .expect_err("recv_timeout 同样必须拒绝超长帧");
        assert!(
            matches!(
                err2,
                PipeError::Frame(crate::frame::FrameError::TooLarge { .. })
            ),
            "recv_timeout 应报 TooLarge，实际: {err2:?}"
        );

        done_tx.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn probe_existing_named_detects_pipe_without_consuming_accept() {
        let missing = unique_test_pipe("probe-missing");
        let t0 = std::time::Instant::now();
        assert!(
            !probe_existing_named(&missing),
            "不存在的管道必须返回 false"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "探测不存在管道应快速返回，实际 {:?}",
            t0.elapsed()
        );

        let name = unique_test_pipe("probe-live");
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel::<()>();
        let srv_name = name.clone();
        let h = std::thread::spawn(move || {
            let srv = PipeServer::bind_named(&srv_name).expect("bind");
            let mut c = srv.accept().expect("accept");
            accepted_tx.send(()).unwrap();
            let got = c.recv().expect("recv").expect("eof");
            c.send(&format!("pong:{got}")).expect("send");
        });

        // 用 probe_existing_named 轮询等实例出现（本身也不消耗实例）
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !probe_existing_named(&name) {
            assert!(
                std::time::Instant::now() < deadline,
                "5 秒内 probe_existing_named 仍为 false"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            matches!(
                accepted_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "probe_existing_named 绝不能连接或消耗服务端 accept"
        );
        assert!(probe_existing_named(&name), "重复探测仍应返回 true");
        assert!(matches!(
            accepted_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        let mut c = super::imp::connect_test_client(&name, 3000).expect("真实客户端连接");
        accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("真实客户端连接后 accept 应返回");
        c.send("ping").unwrap();
        assert_eq!(c.recv().unwrap().as_deref(), Some("pong:ping"));
        drop(c);
        h.join().unwrap();
    }
}

#[cfg(test)]
mod bot_ctrl_tests {
    use super::*;
    use crate::Op;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn unique_pipe_name(tag: &str) -> String {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0);
        format!(
            r"\\.\pipe\wxlink-test-botctrl-{tag}-{}-{n}-{stamp}",
            std::process::id()
        )
    }

    /// 测试服务端的生命周期守卫：
    /// 正常路径调 `join()` 回收并断言线程没 panic；断言失败 panic 展开时，`Drop` 设置停止位
    /// 并仅回收已结束的线程（绝不 join 还阻塞在 accept 的线程，否则会把测试进程挂死）。
    /// 已 accept 的连接句柄由 `Connection` 内部 `File` 的 `Drop` 自动关闭，OS 资源随句柄释放。
    struct ServerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ServerGuard {
        fn spawn(name: &str, f: impl FnOnce(PipeServer) + Send + 'static) -> Self {
            let srv = PipeServer::bind_named(name).expect("bind_named 不应失败");
            let stop = srv.stop_handle();
            let handle = std::thread::spawn(move || f(srv));
            // bind_named 只记名字，真正 CreateNamedPipeW 在 accept 线程里执行；connect_named
            // 对 code 2 立即报错后，先在这里等监听实例出现再让测试发请求，消除启动竞态。
            // probe_existing_named 用 WaitNamedPipeW 只探测不连接，不会消耗 accept 实例。
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !probe_existing_named(name) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "测试管道 {name} 5 秒内未建起监听实例"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            Self {
                stop,
                handle: Some(handle),
            }
        }

        fn join(mut self) {
            if let Some(h) = self.handle.take() {
                h.join().expect("测试管道服务端线程不应 panic");
            }
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                if h.is_finished() {
                    let _ = h.join();
                }
            }
        }
    }

    fn recv_req(c: &mut Connection) -> crate::Request {
        let text = c
            .recv()
            .expect("服务端读取请求帧")
            .expect("客户端不应未发数据就关闭");
        serde_json::from_str(&text).expect("客户端发来的应是合法 Request JSON")
    }

    fn send_msg(c: &mut Connection, msg: &crate::ServerMsg) {
        let text = crate::encode_server_msg(msg).expect("编码服务端消息");
        c.send(&text).expect("服务端发送消息");
    }

    fn params_map(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        for (k, v) in pairs {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    #[test]
    fn bot_pipe_names_never_collide_with_engine_names() {
        let default_bot = bot_pipe_name_for(None);
        assert_eq!(default_bot, format!("{}-bot", pipe_name()));
        assert_ne!(default_bot, pipe_name());

        assert_eq!(
            bot_pipe_name_for(Some(r"\\.\pipe\wxlink-test-custom")),
            r"\\.\pipe\wxlink-test-custom-bot"
        );
        assert_eq!(
            bot_pipe_name_for(Some(r"  \\.\pipe\wxlink-test-trim  ")),
            r"\\.\pipe\wxlink-test-trim-bot"
        );
        assert_eq!(bot_pipe_name_for(Some("")), default_bot);
        assert_eq!(bot_pipe_name_for(Some("   ")), default_bot);

        // 覆盖 None / 空串 / 纯空白 / 带首尾空白 / 本身已带 -bot 等各种边界输入，
        // 纯函数推导出的 bot 名都必须既不等于模拟的 active_pipe_name，也不等于默认 pipe_name。
        let cases = [
            None,
            Some(""),
            Some("   "),
            Some(r"\\.\pipe\test-a"),
            Some(r"\\.\pipe\test-a-bot"),
            Some(r"\\.\pipe\test-a   "),
            Some(r"   \\.\pipe\test-b"),
        ];
        for tp in cases {
            let simulated_active = match tp {
                Some(s) if !s.trim().is_empty() => s.to_string(),
                _ => pipe_name(),
            };
            let bot = bot_pipe_name_for(tp);
            assert_ne!(bot, simulated_active, "tp={tp:?} 时撞了 active 管道名");
            assert_ne!(bot, pipe_name(), "tp={tp:?} 时撞了默认 engine 管道名");
        }

        // 当前进程真实读取环境变量的两个公开入口也满足互不相同（不修改环境变量）。
        assert_ne!(bot_pipe_name(), pipe_name());
        assert_ne!(bot_pipe_name(), active_pipe_name());
    }

    #[test]
    fn call_once_labeled_roundtrip_skips_events_and_matches_id() {
        let name = unique_pipe_name("roundtrip");
        let guard = ServerGuard::spawn(&name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            assert_eq!(req.id, 700);
            assert_eq!(req.op, "bot_status");
            assert_eq!(req.params.get("probe").and_then(Value::as_str), Some("yes"));

            // 依次穿插：事件推送 -> 错误 id 的响应 -> 正确 id 的响应。
            send_msg(
                &mut c,
                &crate::ServerMsg::Event(crate::Event::new(
                    crate::event::LOG,
                    json!({ "text": "中间日志" }),
                )),
            );
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::ok(999_999, json!({"wrong": true}))),
            );
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::ok(
                    req.id,
                    json!({ "running": true, "echo": req.params.get("probe") }),
                )),
            );
        });

        let seen_events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen_events);
        let mut on_event = move |ev: crate::Event| {
            sink.lock().unwrap().push((ev.event, ev.data));
        };
        let out = call_once_labeled(
            &name,
            "独立 wxlink-bot",
            700,
            Op::BotStatus,
            params_map(&[("probe", json!("yes"))]),
            3000,
            Some(Duration::from_secs(5)),
            Some(&mut on_event),
        )
        .expect("带标签调用应成功返回匹配 id 的响应");

        assert_eq!(out["running"], true);
        assert_eq!(out["echo"], "yes");
        let events = seen_events.lock().unwrap();
        assert_eq!(events.len(), 1, "应回调 1 次穿插事件: {events:?}");
        assert_eq!(events[0].0, crate::event::LOG);
        assert_eq!(events[0].1["text"], "中间日志");
        drop(events);
        guard.join();
    }

    #[test]
    fn call_once_labeled_connect_failure_uses_label_and_unreachable() {
        let missing = unique_pipe_name("no-such-pipe");
        let err = call_once_labeled(
            &missing,
            "独立 wxlink-bot",
            1,
            Op::BotStatus,
            serde_json::Map::new(),
            60,
            Some(Duration::from_secs(1)),
            None,
        )
        .expect_err("不存在的管道必须报错");

        assert!(err.unreachable, "连接前失败必须标为 unreachable");
        assert!(err.remote.is_none());
        assert!(err.message.contains("独立 wxlink-bot"), "{}", err.message);
        assert!(
            err.message.contains(&missing),
            "错误应含实际管道名: {}",
            err.message
        );
        assert!(
            !err.message.contains("engine"),
            "非 engine 标签的连接失败文案不应写死 engine: {}",
            err.message
        );
    }

    #[test]
    fn call_once_labeled_remote_error_keeps_structured_info_and_label() {
        let name = unique_pipe_name("remote-err");
        let guard = ServerGuard::spawn(&name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::err(
                    req.id,
                    crate::ErrorInfo {
                        code: "rate_limited".into(),
                        message: "发送太频繁".into(),
                        retry_after_ms: Some(1500),
                    },
                )),
            );
        });

        let err = call_once_labeled(
            &name,
            "测试业务后端",
            55,
            Op::BotApprove,
            params_map(&[("draft_id", json!(3))]),
            3000,
            Some(Duration::from_secs(5)),
            None,
        )
        .expect_err("ok:false 必须返回错误");

        assert!(!err.unreachable, "远端业务错误绝不能标为 unreachable");
        let remote = err.remote.as_ref().expect("应保留结构化 ErrorInfo");
        assert_eq!(remote.code, "rate_limited");
        assert_eq!(remote.retry_after_ms, Some(1500));
        assert!(err.message.contains("测试业务后端"), "{}", err.message);
        assert!(err.message.contains("rate_limited"), "{}", err.message);
        assert!(err.message.contains("发送太频繁"), "{}", err.message);
        let info = err.clone().into_error_info();
        assert_eq!(info.code, "rate_limited");
        assert_eq!(info.retry_after_ms, Some(1500));
        guard.join();
    }

    #[test]
    fn call_once_labeled_disconnect_and_timeout_are_not_unreachable() {
        // 子用例 1：连上后服务端直接断开（请求已可能被读到）-> 不可 fallback。
        let eof_name = unique_pipe_name("early-eof");
        let eof_guard = ServerGuard::spawn(&eof_name, |srv| {
            let mut c = srv.accept().expect("accept");
            let _req = recv_req(&mut c);
            // 直接 drop 连接句柄，不回任何响应。
        });
        let eof_err = call_once_labeled(
            &eof_name,
            "标签-断开后端",
            61,
            Op::BotStatus,
            serde_json::Map::new(),
            3000,
            Some(Duration::from_secs(2)),
            None,
        )
        .expect_err("未响应即断开必须报错");
        assert!(!eof_err.unreachable, "连上后的断开不允许 fallback 重发");
        assert!(
            eof_err.message.contains("标签-断开后端"),
            "{}",
            eof_err.message
        );
        eof_guard.join();

        // 子用例 2：读超时 -> 请求可能仍在执行，不可 fallback。
        let slow_name = unique_pipe_name("slow-timeout");
        let slow_guard = ServerGuard::spawn(&slow_name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            std::thread::sleep(Duration::from_millis(180));
            // 客户端超时返回后可能已关闭连接，发送失败属预期，不让服务端线程 panic。
            let _ = c.send(
                &serde_json::to_string(&crate::Response::ok(req.id, json!({"late": true})))
                    .unwrap(),
            );
        });
        let to_err = call_once_labeled(
            &slow_name,
            "标签-慢后端",
            62,
            Op::BotApprove,
            serde_json::Map::new(),
            3000,
            Some(Duration::from_millis(60)),
            None,
        )
        .expect_err("超时应报错");
        assert!(!to_err.unreachable, "读超时绝不能标为 unreachable");
        assert!(to_err.remote.is_none());
        assert!(to_err.message.contains("标签-慢后端"), "{}", to_err.message);
        assert!(to_err.message.contains("超时"), "{}", to_err.message);
        slow_guard.join();
    }

    // 路由测试全部走 `call_bot_op_on` 显式传唯一测试管道名，绝不直接调读 `active_pipe_name()`
    // 的 `call_bot_op`：开发机上可能真有 engine 在跑，测试绝不能往真实控制管道发请求。

    #[test]
    fn bot_route_engine_healthy_returns_directly() {
        let engine_name = unique_pipe_name("route-engine-ok");
        let bot_missing = unique_pipe_name("route-bot-unused");
        let guard = ServerGuard::spawn(&engine_name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            assert_eq!(req.op, "bot_status");
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::ok(
                    req.id,
                    json!({"running": true, "from": "engine"}),
                )),
            );
        });

        let out = super::imp::call_bot_op_on(
            &engine_name,
            &bot_missing,
            Op::BotStatus,
            serde_json::Map::new(),
            Some(Duration::from_secs(5)),
        )
        .expect("engine 健康时直接返回");
        assert_eq!(out["from"], "engine");
        guard.join();
    }

    #[test]
    fn bot_route_remote_business_error_never_falls_back() {
        let engine_name = unique_pipe_name("route-engine-bizerr");
        // bot 管道故意不监听：如果实现错误地 fallback，connect 会失败并返回 unreachable 汇总错误，
        // 下面断言 `unreachable == false` 且保留业务错误码就会立刻失败。
        let bot_missing = unique_pipe_name("route-bot-should-not-call");
        let guard = ServerGuard::spawn(&engine_name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::err(
                    req.id,
                    crate::ErrorInfo::new("not_allowed", "目标不在白名单"),
                )),
            );
        });

        let err = super::imp::call_bot_op_on(
            &engine_name,
            &bot_missing,
            Op::BotApprove,
            params_map(&[("draft_id", json!(42))]),
            Some(Duration::from_secs(5)),
        )
        .expect_err("业务拒绝必须原样返回错误");

        assert!(!err.unreachable, "业务错误绝不能触发备用管道 fallback");
        assert_eq!(
            err.remote.as_ref().map(|r| r.code.as_str()),
            Some("not_allowed")
        );
        assert!(err.message.contains("engine"), "{}", err.message);
        assert!(err.message.contains("目标不在白名单"), "{}", err.message);
        assert!(!err.message.contains("均不可达"), "{}", err.message);
        guard.join();
    }

    #[test]
    fn bot_route_engine_unreachable_falls_back_to_standalone_bot() {
        let engine_missing = unique_pipe_name("route-engine-down");
        let bot_name = unique_pipe_name("route-bot-up");
        let guard = ServerGuard::spawn(&bot_name, |srv| {
            let mut c = srv.accept().expect("独立 bot 应收到 fallback 连接");
            let req = recv_req(&mut c);
            assert_eq!(req.op, "bot_drafts");
            send_msg(
                &mut c,
                &crate::ServerMsg::Response(crate::Response::ok(
                    req.id,
                    json!({"ok": true, "count": 0, "drafts": [], "from": "standalone"}),
                )),
            );
        });

        let out = super::imp::call_bot_op_on(
            &engine_missing,
            &bot_name,
            Op::BotDrafts,
            serde_json::Map::new(),
            Some(Duration::from_secs(5)),
        )
        .expect("engine 不可达时应由独立 bot 接管并返回成功");
        assert_eq!(out["from"], "standalone");
        guard.join();
    }

    #[test]
    fn bot_route_slow_write_timeout_never_falls_back() {
        let engine_name = unique_pipe_name("route-engine-slow");
        let bot_missing = unique_pipe_name("route-bot-after-timeout");
        let guard = ServerGuard::spawn(&engine_name, |srv| {
            let mut c = srv.accept().expect("accept");
            let req = recv_req(&mut c);
            // 模拟慢速审批发送：客户端 60ms 超时返回时，服务端仍在处理。
            std::thread::sleep(Duration::from_millis(160));
            let _ = c.send(
                &serde_json::to_string(&crate::Response::ok(req.id, json!({"ok": true}))).unwrap(),
            );
        });

        let err = super::imp::call_bot_op_on(
            &engine_name,
            &bot_missing,
            Op::BotApprove,
            params_map(&[("draft_id", json!(9))]),
            Some(Duration::from_millis(60)),
        )
        .expect_err("engine 超时应报错");

        assert!(!err.unreachable, "已连接后的写超时绝不能换管道重发");
        assert!(err.message.contains("engine"), "{}", err.message);
        assert!(err.message.contains("超时"), "{}", err.message);
        assert!(!err.message.contains("均不可达"), "{}", err.message);
        guard.join();
    }

    #[test]
    fn bot_route_both_unreachable_reports_both_labels() {
        let engine_missing = unique_pipe_name("route-both-engine-down");
        let bot_missing = unique_pipe_name("route-both-bot-down");

        let err = super::imp::call_bot_op_on(
            &engine_missing,
            &bot_missing,
            Op::BotStatus,
            serde_json::Map::new(),
            Some(Duration::from_secs(2)),
        )
        .expect_err("两个端点都不存在时必须失败");

        assert!(err.unreachable);
        assert!(err.remote.is_none());
        assert!(
            err.message
                .contains("自动回复未运行（engine 与独立 wxlink-bot 控制管道均不可达）"),
            "{}",
            err.message
        );
        assert!(err.message.contains(&engine_missing), "{}", err.message);
        assert!(err.message.contains(&bot_missing), "{}", err.message);
        assert!(err.message.contains("独立 wxlink-bot"), "{}", err.message);
        assert_eq!(err.clone().into_error_info().code, "engine_unavailable");
        assert_eq!(err.to_string(), err.message);
    }

    #[test]
    fn bot_call_error_constructors_are_consistent() {
        let u = BotCallError::unreachable("engine", "测试连接失败");
        assert!(u.unreachable);
        assert_eq!(u.message, "连不上 engine: 测试连接失败");
        assert_eq!(u.to_string(), u.message);

        let o = BotCallError::other("独立 wxlink-bot", "协议帧损坏");
        assert!(!o.unreachable && o.remote.is_none());
        assert_eq!(o.to_string(), "独立 wxlink-bot: 协议帧损坏");
        assert_eq!(o.clone().into_error_info().code, "internal");

        let r = BotCallError::remote(
            "独立 wxlink-bot",
            crate::ErrorInfo::new("bad_params", "缺 text"),
        );
        assert!(!r.unreachable && r.remote.is_some());
        assert!(r.message.contains("独立 wxlink-bot"));
        assert_eq!(r.into_error_info().message, "缺 text");
    }
}
