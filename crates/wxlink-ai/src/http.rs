//! 模型接口使用的 HTTP/HTTPS 客户端。
//!
//! # 设计取舍
//!
//! 1. **不引入 reqwest/rustls**：保持轻量，二进制不膨胀。
//! 2. **支持 `https://`**：走 Windows 原生 **WinHTTP / Schannel**（系统根证书校验、
//!    支持系统代理、自动解压 HTTP chunked，零额外体积）。
//! 3. **兼容 `http://`**：保留轻量化 HTTP/1.1 TCP 实现供本机调试与内网兼容端点使用；
//!    对非回环地址的 `http://` 提供风险判定，由上层显式告警。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::model::CancelFlag;

/// HTTP 错误。
#[derive(Debug)]
pub struct HttpError {
    pub message: String,
    /// HTTP 状态码（网络层失败时是 None）
    pub status: Option<u16>,
    /// 响应体（用于展示服务端的具体报错）
    pub body: String,
    /// 响应头中的 `Retry-After`（整数秒），没有或无法解析时为 `None`。
    pub retry_after: Option<Duration>,
    /// 错误发生阶段，供 `ChatModel` 引擎区分超时、取消、连接失败与 HTTP 状态拒绝。
    pub kind: HttpErrorKind,
}

/// HTTP 错误的阶段分类。
///
/// 为什么不只看 `message` 字符串判断超时：错误文案随操作系统/语言包变化，
/// 字符串匹配脆弱；在产生错误的现场直接打上结构化类别，上层映射 `LlmError` 才可靠。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpErrorKind {
    /// 连接建立（或 TLS 握手前）失败
    Connect,
    /// 读写超时或超过总时间预算
    Timeout,
    /// 调用方通过 `CancelFlag` 主动取消
    Cancelled,
    /// 其它 I/O 读写失败
    Io,
    /// 服务端返回了非 2xx HTTP 状态码
    Status,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(code) => write!(f, "HTTP {code}: {}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for HttpError {}

fn err(msg: impl Into<String>) -> HttpError {
    err_kind(HttpErrorKind::Io, msg)
}

fn err_kind(kind: HttpErrorKind, msg: impl Into<String>) -> HttpError {
    HttpError {
        message: msg.into(),
        status: None,
        body: String::new(),
        retry_after: None,
        kind,
    }
}

/// 解析 `Retry-After` 整数秒；非纯数字（含 HTTP 日期或空串）返回 `None`。
fn parse_retry_after(value: &str) -> Option<Duration> {
    let t = value.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<u64>().ok().map(Duration::from_secs)
}

const SLICE_TIMEOUT: Duration = Duration::from_millis(200);
const MIN_SLICE_TIMEOUT: Duration = Duration::from_millis(20);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;
const MAX_JSON_BODY_BYTES: usize = 64 * 1024 * 1024;
/// SSE 单行（含未换行残留）最大字节数：时间预算限制时长，字节上限限制单行内存尖峰。
pub const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;
/// 模型流式正文累积最大字节数：超限按坏响应中止，绝不把截断回复发给微信。
pub const MAX_STREAM_TEXT_BYTES: usize = 1024 * 1024;

fn sse_line_limit_err(limit: usize) -> HttpError {
    err_kind(
        HttpErrorKind::Io,
        format!("SSE 单行超过 {limit} 字节安全上限，已中止读取"),
    )
}

fn check_sse_line_cap(
    pending: &[u8],
    newline_pos: Option<usize>,
    limit: usize,
) -> Result<(), HttpError> {
    if let Some(pos) = newline_pos {
        if pos + 1 > limit {
            return Err(sse_line_limit_err(limit));
        }
    } else if pending.len() > limit {
        return Err(sse_line_limit_err(limit));
    }
    Ok(())
}

/// 增量 SSE 行扫描器：用游标代替逐行 `drain(..=pos)`，避免 4MiB 长行反复从头扫描与密集短行逐行左移分配。
///
/// 不变量：
/// - `buf[..consumed]` 是已切出交付过的完整行（逻辑已消费，尚未物理移除）；
/// - `buf[consumed..scan_from]` 已扫描且确认不含 `\n`；
/// - `buf[scan_from..]` 是尚未扫描的新追加字节。
///
/// 为什么只需从 `scan_from` 往后扫：`\n` 是单字节 ASCII（`0x0A`），绝不会出现在 UTF-8 多字节
/// 字符内部，且上一轮已确认 `scan_from` 之前无 `\n`，所以新换行位置必然落在本轮新追加的字节里。
/// 本轮无换行可切时才做一次 `drain(..consumed)` 压缩，残行留在头部且 `scan_from` 等于残行长度。
struct SseLineScanner {
    buf: Vec<u8>,
    consumed: usize,
    scan_from: usize,
    limit: usize,
    #[cfg(test)]
    scanned_bytes: usize,
}

impl SseLineScanner {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            consumed: 0,
            scan_from: 0,
            limit,
            #[cfg(test)]
            scanned_bytes: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// 尚未消费的残行字节（不含已切出的完整行）。
    fn pending(&self) -> &[u8] {
        &self.buf[self.consumed..]
    }

    /// 未换行残行的字节上限检查（对应旧循环内层 `while` 结束后的检查）。
    fn check_pending_cap(&self) -> Result<(), HttpError> {
        check_sse_line_cap(self.pending(), None, self.limit)
    }

    /// 取下一条完整行（含末尾 `\n`，与旧 `drain(..=pos)` 切出的字节逐字节一致）。
    /// 没有完整行时压缩一次缓冲并返回 `None`，游标保持指向未消费残行末尾。
    fn next_line(&mut self) -> Result<Option<&[u8]>, HttpError> {
        let found = self.buf[self.scan_from..].iter().position(|&b| b == b'\n');
        #[cfg(test)]
        {
            // `position` 在第 rel 个字节命中时比较了 rel+1 个元素，未命中时扫完整个未扫区间。
            self.scanned_bytes += match found {
                Some(rel) => rel + 1,
                None => self.buf.len() - self.scan_from,
            };
        }
        if let Some(rel) = found {
            let pos = self.scan_from + rel;
            let start = self.consumed;
            // 旧实现的 pos 是相对未消费起点的下标，`pos + 1` 即含 `\n` 的行字节数，阈值边界不变。
            check_sse_line_cap(&self.buf[start..], Some(pos - start), self.limit)?;
            self.consumed = pos + 1;
            self.scan_from = self.consumed;
            return Ok(Some(&self.buf[start..=pos]));
        }

        // 本轮新区间已确认无 `\n`：只在这里做一次头部压缩，之后残行长度就是原 carry.len()。
        self.scan_from = self.buf.len();
        if self.consumed > 0 {
            self.buf.drain(..self.consumed);
            self.scan_from -= self.consumed;
            self.consumed = 0;
        }
        Ok(None)
    }
}

/// 一次受控请求共享的时间预算与取消标志。
///
/// 用 `start.elapsed() >= total` 而不是 `Instant + Duration` 计算截止时间，
/// 避免调用方传入超大 `Duration` 时 `Instant` 加法溢出 panic。
#[derive(Clone)]
struct Budget {
    start: Instant,
    total: Duration,
    cancel: CancelFlag,
}

impl Budget {
    fn new(total_timeout: Duration, cancel: &CancelFlag) -> Self {
        Self {
            start: Instant::now(),
            // 总预算最小 20ms（防止传 0 导致第一次循环就误判超时）。
            total: total_timeout.max(MIN_SLICE_TIMEOUT),
            cancel: cancel.clone(),
        }
    }

    fn remaining(&self) -> Duration {
        self.total.saturating_sub(self.start.elapsed())
    }

    fn check(&self) -> Result<(), HttpError> {
        // 取消优先于超时：用户主动取消时上层需要看到 Cancelled 而不是 Timeout。
        if self.cancel.is_cancelled() {
            return Err(err_kind(HttpErrorKind::Cancelled, "请求已取消"));
        }
        if self.start.elapsed() >= self.total {
            return Err(err_kind(HttpErrorKind::Timeout, "超过请求总时间预算"));
        }
        Ok(())
    }

    /// 单次阻塞读的超时切片：`min(剩余预算, 200ms)` 且至少 20ms。
    fn slice(&self) -> Duration {
        self.remaining().min(SLICE_TIMEOUT).max(MIN_SLICE_TIMEOUT)
    }

    fn wait_cancelled(&self, dur: Duration) -> bool {
        self.cancel.wait_timeout(dur)
    }
}

/// 解析出来的 URL。
#[derive(Debug)]
struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    path: String,
}

/// 判断是否使用了非本机回环的明文 `http://`（API key 与聊天记录会明文传输）。
pub fn is_insecure_remote_http(url: &str) -> bool {
    let Ok(u) = parse_url(url) else {
        return false;
    };
    if u.is_https {
        return false;
    }
    let h = u.host.trim_matches(['[', ']']);
    !(h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1")
}

/// 解析 `http://host:port/path` 或 `https://host:port/path`。
fn parse_url(url: &str) -> Result<ParsedUrl, HttpError> {
    if url.contains('\r') || url.contains('\n') {
        return Err(err("URL 包含非法换行符"));
    }

    let (is_https, default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, 443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, 80u16, r)
    } else {
        return Err(err(format!(
            "端点 URL 必须以 https:// 或 http:// 开头。当前: {url}"
        )));
    };

    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };

    let (host, port) = if authority.starts_with('[') {
        if let Some(end) = authority.find(']') {
            let h = &authority[..=end];
            let rem = &authority[end + 1..];
            if let Some(p) = rem.strip_prefix(':') {
                let port: u16 = p.parse().map_err(|_| err(format!("非法端口: {p}")))?;
                (h.to_string(), port)
            } else {
                (h.to_string(), default_port)
            }
        } else {
            return Err(err("IPv6 主机名缺少 ']'"));
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port: u16 = p.parse().map_err(|_| err(format!("非法端口: {p}")))?;
                (h.to_string(), port)
            }
            None => (authority.to_string(), default_port),
        }
    };

    if host.is_empty() {
        return Err(err("URL 里没有主机名"));
    }

    Ok(ParsedUrl {
        is_https,
        host,
        port,
        path: path.to_string(),
    })
}

fn validate_token(token: Option<&str>) -> Result<(), HttpError> {
    if let Some(t) = token {
        if t.contains('\r') || t.contains('\n') {
            return Err(err("Authorization token 包含非法换行符"));
        }
    }
    Ok(())
}

mod winhttp_tls {
    use super::{
        dispatch_new_sse_line, err, err_kind, parse_retry_after, validate_token, Budget, HttpError,
        HttpErrorKind, ParsedUrl, SseLineScanner, MAX_ERROR_BODY_BYTES, MAX_SSE_LINE_BYTES,
    };
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{GlobalFree, BOOL, HGLOBAL};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpGetIEProxyConfigForCurrentUser,
        WinHttpGetProxyForUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
        ERROR_WINHTTP_CANNOT_CONNECT, ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED,
        ERROR_WINHTTP_CONNECTION_ERROR, ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
        ERROR_WINHTTP_NAME_NOT_RESOLVED, ERROR_WINHTTP_SECURE_CERT_CN_INVALID,
        ERROR_WINHTTP_SECURE_CERT_DATE_INVALID, ERROR_WINHTTP_SECURE_FAILURE,
        ERROR_WINHTTP_SECURE_INVALID_CA, ERROR_WINHTTP_TIMEOUT,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NAMED_PROXY,
        WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_ALLOW_AUTOCONFIG,
        WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
        WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
        WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
        WINHTTP_PROXY_INFO, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_RAW_HEADERS_CRLF,
        WINHTTP_QUERY_RETRY_AFTER, WINHTTP_QUERY_STATUS_CODE,
    };

    struct Handle(*mut c_void);

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    /// 默认路径（未指定单次本地代理）共享的 WinHTTP session 原始句柄。
    ///
    /// 为什么有意进程级驻留、永不在这里 `WinHttpCloseHandle`：
    /// WinHTTP 的 keep-alive 连接池挂在 **session** 句柄上，每次请求关掉 session 等于销毁连接池，
    /// 下一次模型调用/重试/心情 judge 都要重付代理初始化 + TCP + Schannel TLS 握手。常驻到进程退出
    /// 由 OS 回收，同时避免多线程在途请求仍在使用 session 时被别的线程关闭造成 UAF。
    /// 存 `usize` 而非裸指针是为了让静态变量满足 `Send + Sync`，不代表取得关闭所有权。
    static DEFAULT_SESSION: OnceLock<usize> = OnceLock::new();
    /// 只串行化「检查缓存 → 首次 WinHttpOpen → 写缓存」；平时命中 OnceLock 直接读，不拿锁。
    static DEFAULT_SESSION_INIT_LOCK: Mutex<()> = Mutex::new(());

    /// 选择本次请求使用的 session：返回 `Some((raw_handle, is_shared))`，创建失败返回 `None`。
    ///
    /// `is_shared = true` 表示借用全局缓存的共享 session，调用方**绝不能关闭**；
    /// `is_shared = false` 表示本次请求新建的私有 session，由调用方 RAII 关闭。
    /// 纯逻辑与 FFI 解耦（创建通过闭包注入），离线单测可直接验证缓存选择而不碰真实句柄。
    fn acquire_session_raw(
        proxy_addr: Option<&str>,
        default_cache: &OnceLock<usize>,
        init_lock: &Mutex<()>,
        create_default: impl FnOnce() -> Option<usize>,
        create_private: impl FnOnce() -> Option<usize>,
    ) -> Option<(usize, bool)> {
        // SplitRelay 单次代理的 relay 随请求结束就停掉，绑定该代理的 session 绝不能进全局缓存，
        // 否则后续普通请求会拿到一个指向已停回环转发器的代理 session。
        if proxy_addr.is_some() {
            return create_private().map(|raw| (raw, false));
        }
        if let Some(&raw) = default_cache.get() {
            return Some((raw, true));
        }
        let _guard = init_lock.lock().unwrap_or_else(|e| e.into_inner());
        // 双检：等锁期间可能已有别的线程完成了首次初始化。
        if let Some(&raw) = default_cache.get() {
            return Some((raw, true));
        }
        let raw = create_default()?;
        // init_lock 已串行化所有写入者，此处 OnceLock 必为空；失败路径已在上方提前返回不写缓存。
        let _ = default_cache.set(raw);
        Some((raw, true))
    }

    /// 已打开的 WinHTTP 请求及可选的回退本地转发器。
    ///
    /// 字段按声明顺序析构：必须先关 WinHTTP 句柄让本地 TCP 连接收到 EOF，
    /// 最后 `SplitRelay` 停 accept 线程并 `join` 时才不会空等超时。
    struct OpenedRequest {
        /// `None` 表示借用进程级共享 session（不随请求关闭，保住 WinHTTP keep-alive 连接池）；
        /// `Some` 表示本次请求独占的私有 session（如 SplitRelay 代理路径），Drop 时照常关闭。
        session: Option<Handle>,
        conn: Handle,
        req: Handle,
        status: u16,
        retry_after: Option<Duration>,
        _relay: Option<SplitRelay>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_err_with_code(prefix: &str) -> (HttpError, u32) {
        let e = std::io::Error::last_os_error();
        let raw = e.raw_os_error().unwrap_or(0) as u32;
        let kind = match raw {
            12002 | 1460 => HttpErrorKind::Timeout,
            _ => HttpErrorKind::Io,
        };
        let he = match winhttp_hint_for_code(raw) {
            Some(hint) => err_kind(kind, format!("{prefix}：{hint}（Win32 {raw}）")),
            None => err_kind(kind, format!("{prefix}: {e}")),
        };
        (he, raw)
    }

    /// WinHTTP 把 Win32 错误码包成 `0x8007xxxx` HRESULT，低 16 位才是原始 Win32 错误码。
    fn win32_code(e: &windows::core::Error) -> u32 {
        (e.code().0 as u32) & 0xFFFF
    }

    /// 给一眼能行动的排查方向，不让用户对着裸 `0x80072EFE` 猜；错误码用官方常量避免手填错码值。
    fn winhttp_hint_for_code(code: u32) -> Option<&'static str> {
        Some(match code {
            12002 | 1460 => "网络超时：连接或读写超出时限，请检查本机网络/代理或稍后重试",
            ERROR_WINHTTP_NAME_NOT_RESOLVED => {
                "域名解析失败：DNS 找不到该主机名，请检查接口地址拼写或域名是否已过期失效"
            }
            ERROR_WINHTTP_CANNOT_CONNECT => {
                "无法连接服务器：TCP 连接被拒绝或网络不可达，请检查接口地址端口、本机网络或代理"
            }
            ERROR_WINHTTP_CONNECTION_ERROR => {
                "连接被中止/重置：对端服务器或中间网关强制断开连接（可能与域名 SNI 链路过滤/ICP 备案核查或接口服务状态有关）"
            }
            ERROR_WINHTTP_SECURE_INVALID_CA => {
                "证书根机构不受信任：可能是自签证书（如 IP 直连自建网关）或系统缺少根证书，请改用受信域名证书或由用户确认信任"
            }
            ERROR_WINHTTP_SECURE_CERT_CN_INVALID => {
                "证书域名不匹配：服务器证书域名与接口地址主机名不一致，请核对 base_url 域名"
            }
            ERROR_WINHTTP_SECURE_CERT_DATE_INVALID => {
                "证书已过期或尚未生效：请检查本机系统时间是否正确，或联系服务商更新证书"
            }
            ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED => {
                "需要客户端证书：服务端请求双向 TLS 客户端证书认证，当前客户端未提供证书"
            }
            ERROR_WINHTTP_INVALID_SERVER_RESPONSE => {
                "服务器响应无效：HTTP 响应格式异常，请确认未把纯 HTTP 服务写成 https:// 或检查中间代理"
            }
            ERROR_WINHTTP_SECURE_FAILURE => {
                "TLS 安全连接失败：证书校验或握手失败，请核对系统时间与接口证书配置"
            }
            _ => return None,
        })
    }

    fn open_request(
        u: &ParsedUrl,
        token: Option<&str>,
        body: &str,
        timeout: Duration,
    ) -> Result<OpenedRequest, HttpError> {
        open_request_method(u, token, "POST", body, timeout)
    }

    /// 单包 ClientHello 被 SNI 网关 RST 时 WinHTTP 会报 `12030`（连接中止）或 `12029`（无法连接服务器），
    /// 只有这两种 HTTPS 连接层错误才用拆包握手回退一次；超时、DNS 失败、证书校验失败重试拆包无意义。
    fn should_retry_split_tls(is_https: bool, code: u32) -> bool {
        is_https && (code == ERROR_WINHTTP_CONNECTION_ERROR || code == ERROR_WINHTTP_CANNOT_CONNECT)
    }

    fn open_request_method(
        u: &ParsedUrl,
        token: Option<&str>,
        method: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<OpenedRequest, HttpError> {
        match open_request_method_via(u, token, method, body, timeout, None) {
            Ok(opened) => Ok(opened),
            Err((e, code)) if should_retry_split_tls(u.is_https, code) => {
                // 链路单包 SNI 过滤（如国内云机房未过 ICP 备案域名的网关）会 RST 掉单包内的完整 SNI ClientHello，
                // 而 Chrome/Go 等大 ClientHello 天然跨 TCP 段所以照常工作。这里只回环转发密文并把首个 TLS 飞行
                // 拆成两个 TCP 段，Schannel 仍端到端完成证书链与主机名校验（绝不关证书校验、绝不碰明文）。
                // 系统配置了代理时先按目标 URL 解析代理：HTTP 代理走 CONNECT 隧道继续拆包，PAC/解析失败宁可跳过也不直连绕过。
                let upstream_proxy = match resolve_split_proxy_for(u) {
                    SplitProxyRoute::Direct => None,
                    SplitProxyRoute::HttpProxy(addr) => Some(addr),
                    SplitProxyRoute::Avoid(why) => {
                        let kind = e.kind;
                        return Err(err_kind(
                            kind,
                            format!(
                                "{}（{why}；为避免绕过系统代理已跳过分段直连回退）",
                                e.message
                            ),
                        ));
                    }
                };
                let expected = parse_connect_authority(&format!("{}:{}", u.host, u.port))
                    .ok_or_else(|| {
                        err_kind(HttpErrorKind::Connect, "目标地址非法，无法启动分段回退")
                    })?;
                let (proxy_addr, relay) = match start_split_relay(&expected, upstream_proxy) {
                    Ok(pair) => pair,
                    Err(re) => {
                        return Err(err_kind(
                            e.kind,
                            format!("{}（本地分段握手回退启动失败：{re}）", e.message),
                        ));
                    }
                };
                match open_request_method_via(
                    u,
                    token,
                    method,
                    body,
                    timeout,
                    Some(proxy_addr.as_str()),
                ) {
                    Ok(mut opened) => {
                        opened._relay = Some(relay);
                        Ok(opened)
                    }
                    Err((re_err, _)) => {
                        let mut he = re_err;
                        he.message = format!(
                            "{re_msg}（直连亦报 Win32 {code} 失败，分段握手回退也未成功）",
                            re_msg = he.message,
                            code = code
                        );
                        Err(he)
                    }
                }
            }
            Err((e, _)) => Err(e),
        }
    }

    fn open_request_method_via(
        u: &ParsedUrl,
        token: Option<&str>,
        method: &str,
        body: &str,
        timeout: Duration,
        proxy_addr: Option<&str>,
    ) -> Result<OpenedRequest, (HttpError, u32)> {
        validate_token(token).map_err(|he| (he, 0))?;
        let host_trimmed = u.host.trim_matches(['[', ']']);
        let host_w = to_wide(host_trimmed);
        let path_w = to_wide(&u.path);
        let method_w = to_wide(method);
        let timeout_ms = timeout.as_millis().clamp(1_000, i32::MAX as u128) as i32;

        // 默认路径复用进程级 session 让 HTTPS keep-alive 生效；SplitRelay 代理路径每次新建私有 session。
        // 超时纪律：共享 session 只在首次创建时设一次固定超时，命中缓存后绝不在共享 session 上改超时；
        // 每次请求自己的 timeout 在下方设到本请求独占的 req 句柄上（set_slice_timeout 同理只动 req）。
        let open_default_session = || {
            let raw = unsafe {
                WinHttpOpen(
                    w!("wxlink/0.1"),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    0,
                )
            };
            if raw.is_null() {
                return None;
            }
            unsafe {
                let _ = WinHttpSetTimeouts(raw, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
            }
            Some(raw as usize)
        };
        let open_private_session = || {
            let proxy_w = proxy_addr.map(to_wide);
            let proxy_ptr = match &proxy_w {
                Some(pw) => PCWSTR::from_raw(pw.as_ptr()),
                None => PCWSTR::null(),
            };
            // proxy_w 活到闭包末尾，覆盖整个 WinHttpOpen 调用期。
            let raw = unsafe {
                WinHttpOpen(
                    w!("wxlink/0.1"),
                    WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                    proxy_ptr,
                    PCWSTR::null(),
                    0,
                )
            };
            if raw.is_null() {
                return None;
            }
            unsafe {
                let _ = WinHttpSetTimeouts(raw, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
            }
            Some(raw as usize)
        };
        let Some((session_raw, is_shared)) = acquire_session_raw(
            proxy_addr,
            &DEFAULT_SESSION,
            &DEFAULT_SESSION_INIT_LOCK,
            open_default_session,
            open_private_session,
        ) else {
            return Err(last_err_with_code("WinHttpOpen 失败"));
        };
        let session_ptr = session_raw as *mut c_void;
        // 共享 session 放 None（Drop 不关闭）；私有 session 放 Some(Handle)（Drop 照常关闭）。
        let session = if is_shared {
            None
        } else {
            Some(Handle(session_ptr))
        };

        unsafe {
            let conn = WinHttpConnect(session_ptr, PCWSTR::from_raw(host_w.as_ptr()), u.port, 0);
            if conn.is_null() {
                return Err(last_err_with_code(&format!(
                    "TLS 连接 {}:{} 失败",
                    u.host, u.port
                )));
            }
            let conn = Handle(conn);

            let flags = if u.is_https {
                WINHTTP_FLAG_SECURE
            } else {
                WINHTTP_OPEN_REQUEST_FLAGS(0)
            };
            let req = WinHttpOpenRequest(
                conn.0,
                PCWSTR::from_raw(method_w.as_ptr()),
                PCWSTR::from_raw(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null_mut(),
                flags,
            );
            if req.is_null() {
                return Err(last_err_with_code("WinHttpOpenRequest 失败"));
            }
            let req = Handle(req);
            // 每次请求只在独占 req 句柄上按请求 timeout 设置连接/发送/接收超时，不修改共享 session。
            let _ = WinHttpSetTimeouts(req.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

            let mut hdrs = if method == "GET" {
                String::from("Accept: application/json\r\n")
            } else {
                String::from("Content-Type: application/json\r\nAccept: text/event-stream, application/json\r\n")
            };
            if let Some(t) = token {
                if method == "GET" && t.is_empty() {
                    // GET 空 key 本地服务不带 Authorization 头
                } else {
                    hdrs.push_str(&format!("Authorization: Bearer {t}\r\n"));
                }
            }
            let hdrs_w = to_wide(&hdrs);
            let hdrs_slice = &hdrs_w[..hdrs_w.len() - 1];

            let body_bytes = body.as_bytes();
            let optional_ptr = if body_bytes.is_empty() {
                None
            } else {
                Some(body_bytes.as_ptr() as *const c_void)
            };

            WinHttpSendRequest(
                req.0,
                Some(hdrs_slice),
                optional_ptr,
                body_bytes.len() as u32,
                body_bytes.len() as u32,
                0,
            )
            .map_err(|e| {
                let code = win32_code(&e);
                (
                    winhttp_err_kind(HttpErrorKind::Connect, "HTTPS 发送请求失败", &e),
                    code,
                )
            })?;

            WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|e| {
                let code = win32_code(&e);
                (
                    winhttp_err_kind(HttpErrorKind::Connect, "HTTPS 接收响应失败", &e),
                    code,
                )
            })?;

            let mut status: u32 = 0;
            let mut status_len = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| {
                let code = win32_code(&e);
                (err(format!("读取 HTTP 状态码失败: {e}")), code)
            })?;

            let retry_after = query_retry_after(req.0);
            Ok(OpenedRequest {
                session,
                conn,
                req,
                status: status as u16,
                retry_after,
                _relay: None,
            })
        }
    }

    /// 只监听 `127.0.0.1` 随机端口的单次任务级 `CONNECT` 转发器，负责把 WinHTTP 的首个 TLS 飞行拆成两个 TCP 段。
    ///
    /// 安全边界：
    /// - 只绑回环地址，存活期跟随本次 `OpenedRequest`（WinHTTP 句柄先关闭，Drop 最后停掉并 join accept 线程）；
    /// - 隧道内跑的是 WinHTTP/Schannel 自己的 TLS 密文，转发器不终止 TLS、看不到 API key 和聊天内容；
    /// - 拒绝非 `CONNECT` 请求，超时上限由 WinHTTP 请求自身超时控制，每路泵循环 500ms 检查一次停止标志。
    struct SplitRelay {
        stop: Arc<AtomicBool>,
        accept_join: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for SplitRelay {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.accept_join.take() {
                let _ = h.join();
            }
        }
    }

    fn start_split_relay(
        expected: &(String, u16),
        upstream_proxy: Option<String>,
    ) -> std::io::Result<(String, SplitRelay)> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let expected = (expected.0.clone(), expected.1);
        let upstream = upstream_proxy.map(Arc::new);
        let accept_join = std::thread::Builder::new()
            .name("wxlink-split-accept".to_string())
            .spawn(move || {
                while !stop_accept.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let stop_conn = Arc::clone(&stop_accept);
                            let exp_conn = expected.clone();
                            let up_conn = upstream.clone();
                            let _ = std::thread::Builder::new()
                                .name("wxlink-split-conn".to_string())
                                .spawn(move || {
                                    let deadline = Instant::now() + Duration::from_secs(25);
                                    serve_split_tunnel(
                                        client, &stop_conn, &exp_conn, up_conn, deadline,
                                    );
                                });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok((
            format!("127.0.0.1:{port}"),
            SplitRelay {
                stop,
                accept_join: Some(accept_join),
            },
        ))
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum SplitProxyRoute {
        Direct,
        HttpProxy(String),
        Avoid(String),
    }

    fn strip_http_scheme(s: &str) -> &str {
        let l = s.to_ascii_lowercase();
        if l.starts_with("https://") {
            &s[8..]
        } else if l.starts_with("http://") {
            &s[7..]
        } else {
            s
        }
    }

    fn extract_explicit_proxy_addr(raw: &str) -> Option<String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let chosen: &str = if raw.contains('=') {
            let segs: Vec<&str> = raw
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let https = segs
                .iter()
                .find(|s| s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("https=")));
            let http = segs
                .iter()
                .find(|s| s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("http=")));
            let s = https.or(http)?;
            s.split_once('=').map(|(_, v)| v).unwrap_or("")
        } else {
            raw.split(';').next().unwrap_or("").trim()
        };
        let no_scheme = strip_http_scheme(chosen.trim())
            .trim()
            .trim_end_matches('/');
        if no_scheme.is_empty() {
            None
        } else {
            Some(no_scheme.to_string())
        }
    }

    fn decide_split_proxy_route(
        static_proxy: Option<&str>,
        has_pac_or_autodetect: bool,
        resolved: Option<(u32, String)>,
    ) -> SplitProxyRoute {
        if let Some((access_type, proxy_text)) = resolved {
            if access_type == WINHTTP_ACCESS_TYPE_NAMED_PROXY.0 {
                return match extract_explicit_proxy_addr(&proxy_text) {
                    Some(addr) => SplitProxyRoute::HttpProxy(addr),
                    None => SplitProxyRoute::Avoid(
                        "系统代理解析结果不是可用的 HTTP CONNECT 地址".into(),
                    ),
                };
            }
            if access_type == WINHTTP_ACCESS_TYPE_NO_PROXY.0 {
                return SplitProxyRoute::Direct;
            }
        }
        if let Some(raw) = static_proxy.map(str::trim).filter(|s| !s.is_empty()) {
            return match extract_explicit_proxy_addr(raw) {
                Some(addr) => SplitProxyRoute::HttpProxy(addr),
                None => SplitProxyRoute::Avoid(
                    "系统配置了代理但未提供可用的 HTTP CONNECT 代理地址".into(),
                ),
            };
        }
        if has_pac_or_autodetect {
            return SplitProxyRoute::Avoid(
                "系统启用了 PAC/WPAD 自动代理但未能解析当前目标的代理".into(),
            );
        }
        SplitProxyRoute::Direct
    }

    unsafe fn take_global_pwstr(p: PWSTR) -> Option<String> {
        if p.0.is_null() {
            return None;
        }
        let mut len = 0usize;
        while unsafe { *p.0.add(len) } != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p.0, len) });
        let _ = unsafe { GlobalFree(HGLOBAL(p.0 as *mut c_void)) };
        Some(s)
    }

    fn resolve_split_proxy_for(u: &ParsedUrl) -> SplitProxyRoute {
        unsafe {
            let mut ie = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
            if WinHttpGetIEProxyConfigForCurrentUser(&mut ie).is_err() {
                return SplitProxyRoute::Avoid("无法读取系统代理配置以安全判断回退路径".into());
            }
            let auto_detect = ie.fAutoDetect.as_bool();
            let static_proxy = take_global_pwstr(ie.lpszProxy);
            let auto_url = take_global_pwstr(ie.lpszAutoConfigUrl);
            let _bypass = take_global_pwstr(ie.lpszProxyBypass);
            let has_auto = auto_detect || auto_url.is_some();

            let mut flags = WINHTTP_AUTOPROXY_ALLOW_AUTOCONFIG;
            if auto_url.is_some() {
                flags |= WINHTTP_AUTOPROXY_CONFIG_URL;
            }
            if auto_detect {
                flags |= WINHTTP_AUTOPROXY_AUTO_DETECT;
            }
            let auto_url_w = to_wide(auto_url.as_deref().unwrap_or(""));
            let mut opts = WINHTTP_AUTOPROXY_OPTIONS {
                dwFlags: flags,
                dwAutoDetectFlags: WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A,
                lpszAutoConfigUrl: if auto_url.is_some() {
                    PCWSTR(auto_url_w.as_ptr())
                } else {
                    PCWSTR(std::ptr::null())
                },
                lpvReserved: std::ptr::null_mut(),
                dwReserved: 0,
                fAutoLogonIfChallenged: BOOL(0),
            };
            let session_raw = WinHttpOpen(
                w!("wxlink/0.1"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR(std::ptr::null()),
                PCWSTR(std::ptr::null()),
                0,
            );
            if session_raw.is_null() {
                return decide_split_proxy_route(static_proxy.as_deref(), has_auto, None);
            }
            let session = Handle(session_raw);
            let target_url = format!("https://{}:{}{}", u.host, u.port, u.path);
            let target_w = to_wide(&target_url);
            let mut info = WINHTTP_PROXY_INFO::default();
            let ok =
                WinHttpGetProxyForUrl(session.0, PCWSTR(target_w.as_ptr()), &mut opts, &mut info)
                    .is_ok();
            let proxy_text = take_global_pwstr(info.lpszProxy).unwrap_or_default();
            let _ = take_global_pwstr(info.lpszProxyBypass);
            let resolved = if ok {
                Some((info.dwAccessType.0, proxy_text))
            } else {
                None
            };
            decide_split_proxy_route(static_proxy.as_deref(), has_auto, resolved)
        }
    }

    fn connect_with_budget(
        addrs: &[SocketAddr],
        stop: &Arc<AtomicBool>,
        deadline: Instant,
    ) -> std::io::Result<TcpStream> {
        let mut last_err = std::io::Error::new(std::io::ErrorKind::TimedOut, "连接超时");
        for addr in addrs {
            if stop.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "已取消",
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_secs(4))
                .max(Duration::from_millis(50));
            match TcpStream::connect_timeout(addr, wait) {
                Ok(s) => return Ok(s),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn connect_split_upstream(
        host: &str,
        port: u16,
        upstream_proxy: Option<&str>,
        stop: &Arc<AtomicBool>,
        deadline: Instant,
    ) -> std::io::Result<TcpStream> {
        match upstream_proxy {
            None => {
                let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
                connect_with_budget(&addrs, stop, deadline)
            }
            Some(proxy_raw) => {
                let (ph, pp) = parse_connect_authority(proxy_raw)
                    .or_else(|| {
                        if proxy_raw.contains(':') {
                            None
                        } else {
                            Some((proxy_raw.to_string(), 80))
                        }
                    })
                    .ok_or_else(|| std::io::Error::other("代理地址格式无效"))?;
                let addrs: Vec<SocketAddr> = (ph.as_str(), pp).to_socket_addrs()?.collect();
                let mut s = connect_with_budget(&addrs, stop, deadline)?;
                let _ = s.set_nodelay(true);
                s.set_write_timeout(Some(Duration::from_secs(5)))?;
                let auth = if host.contains(':') && !host.starts_with('[') {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                };
                let req = format!(
                    "CONNECT {auth} HTTP/1.1\r\nHost: {auth}\r\nProxy-Connection: keep-alive\r\n\r\n"
                );
                s.write_all(req.as_bytes())?;
                let mut head = Vec::with_capacity(256);
                loop {
                    if head.len() > 16 * 1024 {
                        return Err(std::io::Error::other("代理 CONNECT 响应头过大"));
                    }
                    s.set_read_timeout(Some(Duration::from_millis(500)))?;
                    let mut buf = [0u8; 1024];
                    match s.read(&mut buf) {
                        Ok(0) => return Err(std::io::Error::other("代理 CONNECT 提前断开")),
                        Ok(n) => {
                            head.extend_from_slice(&buf[..n]);
                            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "代理 CONNECT 等待超时",
                                ));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                let status_line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let status = status_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|c| c.parse::<u16>().ok())
                    .unwrap_or(0);
                if status != 200 {
                    return Err(std::io::Error::other(format!(
                        "代理 CONNECT 拒绝建立隧道（状态 {status}）"
                    )));
                }
                Ok(s)
            }
        }
    }

    fn serve_split_tunnel(
        mut client: TcpStream,
        stop: &Arc<AtomicBool>,
        expected: &(String, u16),
        upstream_proxy: Option<Arc<String>>,
        deadline: Instant,
    ) {
        let _ = client.set_nodelay(true);
        let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = client.set_write_timeout(Some(Duration::from_secs(10)));

        let mut head = Vec::with_capacity(512);
        let mut leftover = Vec::new();
        loop {
            if head.len() > 16 * 1024 {
                return;
            }
            let mut tmp = [0u8; 1024];
            match client.read(&mut tmp) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    head.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                        leftover.extend_from_slice(&head[pos + 4..]);
                        head.truncate(pos);
                        break;
                    }
                }
            }
        }

        let head_text = String::from_utf8_lossy(&head);
        let mut parts = head_text.split_whitespace();
        let method = parts.next().unwrap_or("");
        let authority = parts.next().unwrap_or("");
        if method != "CONNECT" {
            write_relay_error(
                &mut client,
                b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
        let Some((host, port)) = parse_connect_authority(authority) else {
            write_relay_error(
                &mut client,
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        };
        // 绑定本次请求唯一目标，防本机其它进程借用临时回环端口当开放 CONNECT 代理。
        if !host.eq_ignore_ascii_case(&expected.0) || port != expected.1 {
            write_relay_error(
                &mut client,
                b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }

        let upstream_proxy_ref = upstream_proxy.as_deref().map(|s| s.as_str());
        let mut upstream =
            match connect_split_upstream(&host, port, upstream_proxy_ref, stop, deadline) {
                Ok(s) => s,
                Err(_) => {
                    write_relay_error(
                    &mut client,
                    b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
                    return;
                }
            };
        let _ = upstream.set_nodelay(true);
        let _ = upstream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = upstream.set_write_timeout(Some(Duration::from_secs(10)));
        let _ = client.set_read_timeout(Some(Duration::from_millis(500)));

        if client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .is_err()
        {
            return;
        }

        let mut first = leftover;
        if first.is_empty() {
            let mut buf = [0u8; 65536];
            loop {
                match client.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        first.extend_from_slice(&buf[..n]);
                        break;
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        }

        if first.len() >= 2 {
            // 切在 TLS 记录头附近（前 16 字节内），保证 SNI 扩展绝不出现在第一个 TCP 段。
            let cut = first.len().min(16);
            if upstream.write_all(&first[..cut]).is_err() || upstream.flush().is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
            if upstream.write_all(&first[cut..]).is_err() {
                return;
            }
        } else if !first.is_empty() && upstream.write_all(&first).is_err() {
            return;
        }

        let conn_done = Arc::new(AtomicBool::new(false));
        let Ok(mut up_reader) = upstream.try_clone() else {
            return;
        };
        let Ok(mut client_writer) = client.try_clone() else {
            return;
        };
        let done_rev = Arc::clone(&conn_done);
        let stop_rev = Arc::clone(stop);
        let rev_join = std::thread::Builder::new()
            .name("wxlink-split-rev".to_string())
            .spawn(move || {
                pump_ciphertext(&mut up_reader, &mut client_writer, &stop_rev, &done_rev);
            });
        pump_ciphertext(&mut client, &mut upstream, stop, &conn_done);
        conn_done.store(true, Ordering::Relaxed);
        let _ = upstream.shutdown(Shutdown::Both);
        let _ = client.shutdown(Shutdown::Both);
        if let Ok(h) = rev_join {
            let _ = h.join();
        }
    }

    fn pump_ciphertext(
        src: &mut TcpStream,
        dst: &mut TcpStream,
        stop: &Arc<AtomicBool>,
        conn_done: &Arc<AtomicBool>,
    ) {
        let mut buf = [0u8; 32 * 1024];
        loop {
            if stop.load(Ordering::Relaxed) || conn_done.load(Ordering::Relaxed) {
                break;
            }
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if dst.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        conn_done.store(true, Ordering::Relaxed);
        let _ = dst.shutdown(Shutdown::Write);
    }

    fn write_relay_error(client: &mut TcpStream, msg: &[u8]) {
        let _ = client.write_all(msg);
        let _ = client.flush();
    }

    fn parse_connect_authority(authority: &str) -> Option<(String, u16)> {
        let (host, port_str) = if authority.starts_with('[') {
            let end = authority.find(']')?;
            let rest = authority[end + 1..].strip_prefix(':')?;
            (&authority[..=end], rest)
        } else {
            authority.rsplit_once(':')?
        };
        let port: u16 = port_str.trim().parse().ok()?;
        let h = host.trim_matches(['[', ']']);
        if h.is_empty() || port == 0 {
            return None;
        }
        Some((h.to_string(), port))
    }

    fn is_timeout_code(e: &windows::core::Error) -> bool {
        let code = (e.code().0 as u32) & 0xFFFF;
        code == ERROR_WINHTTP_TIMEOUT || code == 1460
    }

    fn winhttp_err_kind(
        default_kind: HttpErrorKind,
        prefix: &str,
        e: &windows::core::Error,
    ) -> HttpError {
        let kind = if is_timeout_code(e) {
            HttpErrorKind::Timeout
        } else {
            default_kind
        };
        match winhttp_hint_for_code(win32_code(e)) {
            Some(hint) => err_kind(
                kind,
                format!("{prefix}：{hint}（HRESULT 0x{:08X}）", e.code().0 as u32),
            ),
            None => err_kind(kind, format!("{prefix}: {e}")),
        }
    }

    /// 读取 `Retry-After` 响应头：优先用专用常量，读不到再退回原始响应头解析。
    fn query_retry_after(req: *mut c_void) -> Option<Duration> {
        unsafe {
            let mut buf = [0u16; 128];
            let mut byte_len = (buf.len() * 2) as u32;
            let ok = WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_RETRY_AFTER,
                PCWSTR::null(),
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut byte_len,
                std::ptr::null_mut(),
            )
            .is_ok();
            if ok {
                let n = (byte_len as usize / 2).min(buf.len());
                let text = String::from_utf16_lossy(&buf[..n]);
                if let Some(d) = parse_retry_after(&text) {
                    return Some(d);
                }
            }

            let mut need_bytes: u32 = 0;
            let _ = WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                PCWSTR::null(),
                None,
                &mut need_bytes,
                std::ptr::null_mut(),
            );
            if need_bytes == 0 || need_bytes > 1024 * 1024 {
                return None;
            }
            let mut wide = vec![0u16; (need_bytes as usize) / 2 + 2];
            let mut cap_bytes = (wide.len() * 2) as u32;
            if WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                PCWSTR::null(),
                Some(wide.as_mut_ptr() as *mut c_void),
                &mut cap_bytes,
                std::ptr::null_mut(),
            )
            .is_err()
            {
                return None;
            }
            let n = (cap_bytes as usize / 2).min(wide.len());
            let headers = String::from_utf16_lossy(&wide[..n]);
            for line in headers.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("retry-after") {
                        if let Some(d) = parse_retry_after(v) {
                            return Some(d);
                        }
                    }
                }
            }
            None
        }
    }

    /// 在每次 `WinHttpReadData` 前把接收超时设为当前预算切片。
    ///
    /// 红线说明：这里只对当前线程正在使用的同步 req 句柄调 `WinHttpSetTimeouts`，
    /// 绝不从其它线程取消或 `WinHttpCloseHandle`；句柄仍全部由 `Handle` 在本线程 Drop 关闭。
    fn set_slice_timeout(req: *mut c_void, budget: &Budget) {
        let ms = budget.slice().as_millis().clamp(20, i32::MAX as u128) as i32;
        let _ = unsafe { WinHttpSetTimeouts(req, ms, ms, ms, ms) };
    }

    fn read_into_controlled(
        req: *mut c_void,
        budget: &Budget,
        out: &mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<(), HttpError> {
        let mut buf = [0u8; 8192];
        loop {
            if out.len() >= max_bytes {
                break;
            }
            budget.check()?;
            set_slice_timeout(req, budget);
            let mut read: u32 = 0;
            let r = unsafe {
                WinHttpReadData(
                    req,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                )
            };
            match r {
                Ok(()) => {
                    if read == 0 {
                        break;
                    }
                    let take = (read as usize).min(max_bytes - out.len());
                    out.extend_from_slice(&buf[..take]);
                    budget.check()?;
                }
                Err(e) => {
                    // 200ms 切片超时不等于总预算耗尽：先查取消与总 deadline，
                    // 只要还没超总预算就继续读，既不丢慢思考流也不无限拖。
                    budget.check()?;
                    if is_timeout_code(&e) {
                        if budget.wait_cancelled(Duration::from_millis(10)) {
                            return Err(err_kind(HttpErrorKind::Cancelled, "请求已取消"));
                        }
                        continue;
                    }
                    return Err(winhttp_err_kind(
                        HttpErrorKind::Io,
                        "HTTPS 读取响应失败",
                        &e,
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn post_collect(
        u: &ParsedUrl,
        token: Option<&str>,
        body: &str,
        total_timeout: Duration,
        cancel: &crate::model::CancelFlag,
    ) -> Result<super::CollectedResponse, HttpError> {
        collect_method(u, token, "POST", body, total_timeout, cancel)
    }

    pub(super) fn get_collect(
        u: &ParsedUrl,
        token: Option<&str>,
        total_timeout: Duration,
        cancel: &crate::model::CancelFlag,
    ) -> Result<super::CollectedResponse, HttpError> {
        collect_method(u, token, "GET", "", total_timeout, cancel)
    }

    fn collect_method(
        u: &ParsedUrl,
        token: Option<&str>,
        method: &str,
        body: &str,
        total_timeout: Duration,
        cancel: &crate::model::CancelFlag,
    ) -> Result<super::CollectedResponse, HttpError> {
        let budget = Budget::new(total_timeout, cancel);
        let OpenedRequest {
            session: _s,
            conn: _c,
            req,
            status,
            retry_after,
            _relay,
        } = open_request_method(u, token, method, body, budget.total)?;
        let mut raw = Vec::new();
        if !(200..300).contains(&status) {
            let _ = read_into_controlled(req.0, &budget, &mut raw, MAX_ERROR_BODY_BYTES);
        } else {
            read_into_controlled(req.0, &budget, &mut raw, super::MAX_JSON_BODY_BYTES)?;
        }
        Ok(super::CollectedResponse {
            status,
            body: String::from_utf8_lossy(&raw).into_owned(),
            retry_after,
        })
    }

    pub(super) fn post_sse<F>(
        u: &ParsedUrl,
        token: Option<&str>,
        body: &str,
        total_timeout: Duration,
        cancel: &crate::model::CancelFlag,
        mut on_line: F,
    ) -> Result<(), HttpError>
    where
        F: FnMut(&str) -> Result<bool, HttpError>,
    {
        let budget = Budget::new(total_timeout, cancel);
        let OpenedRequest {
            session: _s,
            conn: _c,
            req,
            status,
            retry_after,
            _relay,
        } = open_request(u, token, body, budget.total)?;
        if !(200..300).contains(&status) {
            let mut raw = Vec::new();
            let _ = read_into_controlled(req.0, &budget, &mut raw, MAX_ERROR_BODY_BYTES);
            return Err(HttpError {
                message: "请求被服务端拒绝".into(),
                status: Some(status),
                body: String::from_utf8_lossy(&raw).into_owned(),
                retry_after,
                kind: HttpErrorKind::Status,
            });
        }

        // WinHTTP 内部已经解码 HTTP chunked，这里拿到的是响应体原始字节流；
        // 仍必须按字节攒到 '\n' 才做 UTF-8 解码，避免汉字跨块被 lossy 撕裂。
        let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
        let mut buf = [0u8; 4096];
        loop {
            budget.check()?;
            set_slice_timeout(req.0, &budget);
            let mut read: u32 = 0;
            let r = unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                )
            };
            match r {
                Ok(()) => {
                    if read == 0 {
                        break;
                    }
                    scanner.push(&buf[..read as usize]);
                }
                Err(e) => {
                    budget.check()?;
                    if is_timeout_code(&e) {
                        if budget.wait_cancelled(Duration::from_millis(10)) {
                            return Err(err_kind(HttpErrorKind::Cancelled, "请求已取消"));
                        }
                        continue;
                    }
                    return Err(winhttp_err_kind(HttpErrorKind::Io, "HTTPS 读取流失败", &e));
                }
            }

            while let Some(line_bytes) = scanner.next_line()? {
                let line = String::from_utf8_lossy(line_bytes);
                if !dispatch_new_sse_line(&line, &mut on_line)? {
                    return Ok(());
                }
            }
            scanner.check_pending_cap()?;
            budget.check()?;
        }

        if !scanner.pending().is_empty() {
            let line = String::from_utf8_lossy(scanner.pending());
            let _ = dispatch_new_sse_line(&line, &mut on_line)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn split_tls_fallback_triggers_for_12030_and_12029_over_https_only() {
            assert!(should_retry_split_tls(true, ERROR_WINHTTP_CONNECTION_ERROR));
            assert!(should_retry_split_tls(true, ERROR_WINHTTP_CANNOT_CONNECT));
            assert!(should_retry_split_tls(true, 12030));
            assert!(should_retry_split_tls(true, 12029));
            assert!(!should_retry_split_tls(false, 12030));
            assert!(!should_retry_split_tls(false, 12029));
            assert!(!should_retry_split_tls(true, 12002));
            assert!(!should_retry_split_tls(
                true,
                ERROR_WINHTTP_NAME_NOT_RESOLVED
            ));
            assert!(!should_retry_split_tls(
                true,
                ERROR_WINHTTP_SECURE_INVALID_CA
            ));
        }
        use windows::core::HRESULT;

        fn winhttp_err(hr: u32) -> windows::core::Error {
            windows::core::Error::from_hresult(HRESULT(hr as i32))
        }

        #[test]
        fn connection_aborted_explains_reset_and_keeps_stage_kind() {
            let e = winhttp_err_kind(
                HttpErrorKind::Connect,
                "HTTPS 发送请求失败",
                &winhttp_err(0x8007_2EFE),
            );
            assert_eq!(e.kind, HttpErrorKind::Connect);
            assert!(e.message.contains("连接被中止/重置"), "{}", e.message);
            assert!(
                e.message.contains("ICP"),
                "要提示备案拦截可能: {}",
                e.message
            );
            assert!(
                e.message.contains("0x80072EFE"),
                "保留原始码便于搜索: {}",
                e.message
            );
            assert!(
                e.message.chars().count() < 180,
                "模型错误摘要限长 200，须完整放下: {}",
                e.message
            );

            let read_err = winhttp_err_kind(
                HttpErrorKind::Io,
                "HTTPS 读取响应失败",
                &winhttp_err(0x8007_2EFE),
            );
            assert_eq!(read_err.kind, HttpErrorKind::Io);
            assert!(
                read_err.message.contains("0x80072EFE"),
                "{}",
                read_err.message
            );
        }

        #[test]
        fn timeout_dns_and_unknown_codes_map_predictably() {
            let t = winhttp_err_kind(
                HttpErrorKind::Io,
                "HTTPS 读取响应失败",
                &winhttp_err(0x8007_2EE2),
            );
            assert_eq!(t.kind, HttpErrorKind::Timeout);
            assert!(t.message.contains("网络超时"), "{}", t.message);

            let dns = winhttp_err_kind(
                HttpErrorKind::Connect,
                "HTTPS 发送请求失败",
                &winhttp_err(0x8007_2EE7),
            );
            assert_eq!(dns.kind, HttpErrorKind::Connect);
            assert!(dns.message.contains("域名解析失败"), "{}", dns.message);

            let unknown = winhttp_err_kind(
                HttpErrorKind::Connect,
                "HTTPS 发送请求失败",
                &winhttp_err(0x8007_9999),
            );
            assert!(
                unknown.message.starts_with("HTTPS 发送请求失败: "),
                "{}",
                unknown.message
            );
        }

        #[test]
        fn self_signed_ca_and_cn_hints_are_specific() {
            let ca_hr = 0x8007_0000 | ERROR_WINHTTP_SECURE_INVALID_CA;
            let ca = winhttp_err_kind(
                HttpErrorKind::Connect,
                "HTTPS 发送请求失败",
                &winhttp_err(ca_hr),
            );
            assert!(ca.message.contains("证书根机构不受信任"), "{}", ca.message);
            assert!(
                ca.message.contains(&format!("0x{ca_hr:08X}")),
                "{}",
                ca.message
            );

            let cn = winhttp_err_kind(
                HttpErrorKind::Connect,
                "HTTPS 发送请求失败",
                &winhttp_err(0x8007_0000 | ERROR_WINHTTP_SECURE_CERT_CN_INVALID),
            );
            assert!(cn.message.contains("证书域名不匹配"), "{}", cn.message);
        }

        #[test]
        fn parse_connect_authority_handles_domain_ipv6_and_rejects_bad() {
            assert_eq!(
                parse_connect_authority("relay.example.invalid:443"),
                Some(("relay.example.invalid".to_string(), 443))
            );
            assert_eq!(
                parse_connect_authority("[::1]:8443"),
                Some(("::1".to_string(), 8443))
            );
            assert_eq!(parse_connect_authority("example.com:0"), None);
            assert_eq!(parse_connect_authority("example.com:abc"), None);
            assert_eq!(parse_connect_authority("example.com"), None);
        }

        #[test]
        fn split_relay_pipes_bytes_and_closes_listener_on_drop() {
            use std::time::Instant;

            let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let up_addr = upstream_listener.local_addr().unwrap();
            let payload = vec![0x5Au8; 100];
            let payload_srv = payload.clone();
            let srv = std::thread::spawn(move || {
                let (mut up, _) = upstream_listener.accept().unwrap();
                up.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut got = Vec::new();
                let mut buf = [0u8; 256];
                while got.len() < payload_srv.len() {
                    let n = up.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                assert_eq!(got, payload_srv, "转发后字节序列必须与原始负载逐字节一致");
                up.write_all(b"RELAY_OK").unwrap();
                up.flush().ok();
                let mut rest = [0u8; 32];
                let _ = up.read(&mut rest);
            });

            let expected = ("127.0.0.1".to_string(), up_addr.port());
            let (proxy_addr, relay) = start_split_relay(&expected, None).unwrap();
            let mut c = TcpStream::connect(&proxy_addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).ok();
            c.set_write_timeout(Some(Duration::from_secs(5))).ok();
            write!(
                c,
                "CONNECT {}:{} HTTP/1.1\r\nHost: {}:{}\r\n\r\n",
                up_addr.ip(),
                up_addr.port(),
                up_addr.ip(),
                up_addr.port()
            )
            .unwrap();
            c.flush().unwrap();

            let mut head = Vec::new();
            let mut one = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                let n = c.read(&mut one).unwrap_or(0);
                assert!(n > 0, "应收到 200 CONNECT 响应头");
                head.push(one[0]);
            }
            assert!(
                String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"),
                "{head:?}"
            );

            c.write_all(&payload).unwrap();
            c.flush().unwrap();
            let mut reply = [0u8; 8];
            c.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"RELAY_OK");
            drop(c);
            srv.join().unwrap();

            let t0 = Instant::now();
            let port = proxy_addr
                .rsplit_once(':')
                .unwrap()
                .1
                .parse::<u16>()
                .unwrap();
            drop(relay);
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "Drop 必须及时停掉并 join accept 线程"
            );
            let still_open = TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(300),
            );
            assert!(still_open.is_err(), "relay Drop 后回环监听端口必须已释放");
        }

        #[test]
        fn split_relay_rejects_non_connect_method() {
            let (proxy_addr, relay) =
                start_split_relay(&("example.com".to_string(), 80), None).unwrap();
            let mut c = TcpStream::connect(&proxy_addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).ok();
            c.write_all(b"GET http://example.com/ HTTP/1.1\r\n\r\n")
                .unwrap();
            c.flush().unwrap();
            let mut resp = [0u8; 128];
            let n = c.read(&mut resp).unwrap_or(0);
            assert!(
                String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 405"),
                "非 CONNECT 必须拒绝"
            );
            drop(c);
            drop(relay);
        }

        #[test]
        fn split_proxy_route_decision_never_bypasses_static_proxy_or_pac() {
            assert_eq!(
                decide_split_proxy_route(
                    Some("http=127.0.0.1:7897;https=127.0.0.1:7898"),
                    false,
                    None
                ),
                SplitProxyRoute::HttpProxy("127.0.0.1:7898".into())
            );
            assert!(matches!(
                decide_split_proxy_route(Some("socks=127.0.0.1:1080"), false, None),
                SplitProxyRoute::Avoid(_)
            ));
            assert!(matches!(
                decide_split_proxy_route(None, true, None),
                SplitProxyRoute::Avoid(_)
            ));
            assert_eq!(
                decide_split_proxy_route(
                    Some("127.0.0.1:7897"),
                    true,
                    Some((WINHTTP_ACCESS_TYPE_NO_PROXY.0, String::new()))
                ),
                SplitProxyRoute::Direct
            );
        }

        #[test]
        fn split_relay_rejects_mismatched_target_authority() {
            let (proxy_addr, relay) =
                start_split_relay(&("127.0.0.1".to_string(), 9), None).unwrap();
            let mut c = TcpStream::connect(&proxy_addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.write_all(b"CONNECT 127.0.0.1:10 HTTP/1.1\r\n\r\n")
                .unwrap();
            let mut buf = [0u8; 128];
            let n = c.read(&mut buf).unwrap_or(0);
            assert!(
                String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 403"),
                "{:?}",
                &buf[..n]
            );
            drop(c);
            drop(relay);
        }

        #[test]
        fn split_relay_tunnels_via_http_proxy_and_splits_first_flight() {
            let origin_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let origin_addr = origin_listener.local_addr().unwrap();
            let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let payload = vec![0x42u8; 128];

            let payload_origin = payload.clone();
            let origin_join = std::thread::spawn(move || {
                let (mut s, _) = origin_listener.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 256];
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                assert!(
                    n > 0 && n < payload_origin.len(),
                    "首个 TLS 飞行应被拆成两段，首段读到 {n} 字节"
                );
                while got.len() < payload_origin.len() {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                assert_eq!(got, payload_origin);
                s.write_all(b"REPLY_OK").unwrap();
                s.flush().ok();
            });

            let proxy_join = std::thread::spawn(move || {
                let (mut from_relay, _) = proxy_listener.accept().unwrap();
                from_relay
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut one = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    let n = from_relay.read(&mut one).unwrap_or(0);
                    assert!(n > 0, "代理应收到完整 CONNECT 头");
                    head.push(one[0]);
                }
                let text = String::from_utf8_lossy(&head);
                assert!(
                    text.starts_with("CONNECT example.invalid:443 "),
                    "CONNECT 目标头应保留原域名：{text}"
                );
                // 假代理不按域名直连，证明隧道连到配置的上游代理地址而非绕过代理直连目标。
                let mut to_origin = TcpStream::connect(origin_addr).unwrap();
                to_origin
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                from_relay
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .unwrap();
                let mut r1 = from_relay.try_clone().unwrap();
                let mut o1 = to_origin.try_clone().unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(move || {
                        let _ = std::io::copy(&mut r1, &mut to_origin);
                        let _ = to_origin.shutdown(Shutdown::Write);
                    });
                    let _ = std::io::copy(&mut o1, &mut from_relay);
                    let _ = from_relay.shutdown(Shutdown::Write);
                });
            });

            let expected = ("example.invalid".to_string(), 443);
            let (relay_addr, relay) =
                start_split_relay(&expected, Some(proxy_addr.to_string())).unwrap();
            let mut c = TcpStream::connect(&relay_addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            write!(
                c,
                "CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid:443\r\n\r\n"
            )
            .unwrap();
            c.flush().unwrap();
            let mut head = Vec::new();
            let mut one = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                let n = c.read(&mut one).unwrap_or(0);
                assert!(n > 0, "本地回环 relay 应返回 200");
                head.push(one[0]);
            }
            assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
            c.write_all(&payload).unwrap();
            c.flush().unwrap();
            let mut reply = [0u8; 8];
            c.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"REPLY_OK");
            drop(c);
            drop(relay);
            origin_join.join().unwrap();
            proxy_join.join().unwrap();
        }

        #[test]
        fn default_session_cache_only_caches_non_proxy_path() {
            use std::sync::{Mutex, OnceLock};

            let cache: OnceLock<usize> = OnceLock::new();
            let lock = Mutex::new(());
            let mut default_calls = 0usize;
            let mut private_calls = 0usize;

            // 未建立缓存前，带 proxy_addr 的路径也必须每次新建私有 session，不碰缓存。
            for expected_private in [2001usize, 2002] {
                let got = acquire_session_raw(
                    Some("127.0.0.1:45678"),
                    &cache,
                    &lock,
                    || {
                        default_calls += 1;
                        Some(1001)
                    },
                    || {
                        private_calls += 1;
                        Some(expected_private)
                    },
                );
                assert_eq!(got, Some((expected_private, false)));
            }
            assert_eq!(private_calls, 2);
            assert_eq!(default_calls, 0, "代理路径绝不能调用默认 session 创建闭包");
            assert!(cache.get().is_none(), "代理路径绝不能写入默认 session 缓存");

            // 默认路径第一次创建并缓存，第二次命中同一标识且不再调用创建闭包。
            let d1 = acquire_session_raw(
                None,
                &cache,
                &lock,
                || {
                    default_calls += 1;
                    Some(1001)
                },
                || {
                    private_calls += 1;
                    Some(3001)
                },
            );
            assert_eq!(d1, Some((1001, true)));
            assert_eq!(cache.get(), Some(&1001));

            let d2 = acquire_session_raw(
                None,
                &cache,
                &lock,
                || {
                    default_calls += 1;
                    Some(1999)
                },
                || {
                    private_calls += 1;
                    Some(3002)
                },
            );
            assert_eq!(d2, Some((1001, true)), "第二次默认路径必须返回同一缓存标识");
            assert_eq!(default_calls, 1, "命中缓存后不得重复创建 session");
            assert_eq!(private_calls, 2, "默认路径绝不能创建私有 session");

            // 缓存已存在时，代理路径仍然恒走非缓存分支。
            let p3 = acquire_session_raw(
                Some("127.0.0.1:45679"),
                &cache,
                &lock,
                || {
                    default_calls += 1;
                    Some(1999)
                },
                || {
                    private_calls += 1;
                    Some(2003)
                },
            );
            assert_eq!(p3, Some((2003, false)));
            assert_eq!(default_calls, 1);
            assert_eq!(private_calls, 3);
            assert_eq!(
                cache.get(),
                Some(&1001),
                "代理路径不得改写已缓存的默认 session"
            );
        }

        #[test]
        fn default_session_cache_creation_failure_not_cached_and_retried() {
            use std::sync::{Mutex, OnceLock};

            let cache: OnceLock<usize> = OnceLock::new();
            let lock = Mutex::new(());
            let failed_default = acquire_session_raw(None, &cache, &lock, || None, || Some(9999));
            assert_eq!(failed_default, None, "创建失败按原路径返回错误，不伪造句柄");
            assert!(cache.get().is_none(), "创建失败绝不能把空句柄写进缓存");

            // 下一次请求应重新走创建闭包并成功写入缓存。
            let ok_default = acquire_session_raw(None, &cache, &lock, || Some(3003), || Some(9999));
            assert_eq!(ok_default, Some((3003, true)));
            assert_eq!(cache.get(), Some(&3003));

            // 私有 session 创建失败同样返回 None，且不影响已有默认缓存。
            let failed_private =
                acquire_session_raw(Some("127.0.0.1:1"), &cache, &lock, || None, || None);
            assert_eq!(failed_private, None);
            assert_eq!(cache.get(), Some(&3003));
        }

        #[test]
        fn default_session_cache_concurrent_first_init_runs_creator_once() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex, OnceLock};

            let cache = Arc::new(OnceLock::<usize>::new());
            let lock = Arc::new(Mutex::new(()));
            let create_calls = Arc::new(AtomicUsize::new(0));
            let results: Vec<Option<(usize, bool)>> = std::thread::scope(|s| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        let cache = Arc::clone(&cache);
                        let lock = Arc::clone(&lock);
                        let create_calls = Arc::clone(&create_calls);
                        s.spawn(move || {
                            acquire_session_raw(
                                None,
                                &cache,
                                &lock,
                                || {
                                    create_calls.fetch_add(1, Ordering::SeqCst);
                                    Some(4242)
                                },
                                || Some(0),
                            )
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for r in results {
                assert_eq!(r, Some((4242, true)));
            }
            assert_eq!(
                create_calls.load(Ordering::SeqCst),
                1,
                "并发首建只应执行一次创建闭包"
            );
        }
    }
}

/// 一次性读完响应体（非流式场景）：统一走受控 `post_collect`（切片连接超时、预算、字节上限）。
pub fn post_json(
    url: &str,
    token: Option<&str>,
    body: &str,
    timeout: Duration,
) -> Result<String, HttpError> {
    let cancel = CancelFlag::new();
    let resp = post_collect(url, token, body, timeout, &cancel)?;
    if !(200..300).contains(&resp.status) {
        return Err(HttpError {
            message: "请求被服务端拒绝".into(),
            status: Some(resp.status),
            body: resp.body,
            retry_after: resp.retry_after,
            kind: HttpErrorKind::Status,
        });
    }
    Ok(resp.body)
}

/// 流式读取兼容入口：统一委托受控 `post_sse`（连接/读取切片超时、取消预算与 SSE 单行字节上限）。
pub fn post_stream<F>(
    url: &str,
    token: Option<&str>,
    body: &str,
    timeout: Duration,
    on_line: F,
) -> Result<(), HttpError>
where
    F: FnMut(&str) -> Result<bool, HttpError>,
{
    post_sse(url, token, body, timeout, &CancelFlag::new(), on_line)
}

/// 一次性收集的 HTTP 响应（包含非 2xx 状态码，供上层统一分类）。
#[derive(Debug, Clone)]
pub struct CollectedResponse {
    /// HTTP 状态码
    pub status: u16,
    /// 已按 chunked 解码并做 UTF-8 lossy 转换的响应体文本
    pub body: String,
    /// 响应头中的 `Retry-After`（整数秒）
    pub retry_after: Option<Duration>,
}

/// 处理一行新引擎 SSE 文本。
///
/// 返回 `Ok(false)` 表示流已结束（收到 `[DONE]` 或回调主动停止），调用方应立即收工返回，
/// 不再刷尾部残留 —— 很多代理发完 `[DONE]` 后不立刻关 TCP 连接，傻等 EOF 会把调用拖到超时。
fn dispatch_new_sse_line<F>(raw: &str, on_line: &mut F) -> Result<bool, HttpError>
where
    F: FnMut(&str) -> Result<bool, HttpError>,
{
    let t = raw.trim_end_matches(['\r', '\n']);
    let trimmed = t.trim();
    // 空行与以 ':' 开头的注释心跳行（如 `: ping`）都不含业务数据。
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(true);
    }
    let data = t.strip_prefix("data:").unwrap_or(trimmed).trim();
    if data.is_empty() {
        return Ok(true);
    }
    if data == "[DONE]" {
        return Ok(false);
    }
    on_line(data)
}

struct RawHead {
    status: u16,
    is_chunked: bool,
    content_length: Option<usize>,
    retry_after: Option<Duration>,
}

/// 基于「原始字节缓冲 + 200ms 切片超时」的 TCP 读取器。
///
/// # 为什么不用 `BufRead::lines()` / 标准 `read_exact`
///
/// `lines()` 内部若在读半行时遇到切片超时（`WouldBlock`/`TimedOut`），会把已攒的半行
/// 丢掉或直接把错误抛给上层；标准 `read_exact` 遇到超时同样返回 Err，重试时无法知道
/// 上次读进了多少字节。本读取器只在内部缓冲为空时才去读 socket，超时只在 `fill()`
/// 内部循环重设并检查 cancel/deadline，**任何超时重试都不会丢字节、也不会重复消费字节**。
struct ByteStreamReader {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
    budget: Budget,
}

impl ByteStreamReader {
    fn new(stream: TcpStream, budget: Budget) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(8192),
            pos: 0,
            budget,
        }
    }

    fn available(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// 向 socket 读取一批新字节追加进内部缓冲（不丢弃已有未读字节）。
    /// 返回 `false` 表示对端正常关闭（EOF）。
    fn read_more(&mut self) -> Result<bool, HttpError> {
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 8192 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 8192];
        loop {
            self.budget.check()?;
            let _ = self.stream.set_read_timeout(Some(self.budget.slice()));
            match self.stream.read(&mut tmp) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(true);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    return Err(err_kind(
                        HttpErrorKind::Io,
                        format!("读取 HTTP 流失败: {e}"),
                    ));
                }
            }
        }
    }

    /// 读一行原始字节（不含 `\n`，保留可能的 `\r` 交给调用方处理）；EOF 无残留返回 `None`。
    fn read_line(&mut self, max_len: usize) -> Result<Option<Vec<u8>>, HttpError> {
        loop {
            if let Some(rel) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let end = self.pos + rel;
                let line = self.buf[self.pos..end].to_vec();
                self.pos = end + 1;
                return Ok(Some(line));
            }
            if self.available() > max_len {
                return Err(err_kind(HttpErrorKind::Io, "HTTP 行长度超过上限"));
            }
            if !self.read_more()? {
                if self.available() > 0 {
                    let tail = self.buf[self.pos..].to_vec();
                    self.pos = self.buf.len();
                    return Ok(Some(tail));
                }
                return Ok(None);
            }
        }
    }

    /// 尽力读取最多 `out.len()` 字节，返回实际字节数；`0` 表示 EOF。
    fn read_some(&mut self, out: &mut [u8]) -> Result<usize, HttpError> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.available() == 0 && !self.read_more()? {
            return Ok(0);
        }
        let n = self.available().min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    /// 带取消与 deadline 检查的 `read_exact` 等价物：直接把累计读到的字节追加到 `dst`。
    ///
    /// 每片字节一到就追加并扣减剩余计数，因此中途经历任意多次 200ms 切片超时都不会
    /// 丢失进度，也不会像标准 `read_exact` 那样超时后重读覆盖前缀。
    fn read_exact_cancellable(
        &mut self,
        dst: &mut Vec<u8>,
        mut count: usize,
    ) -> Result<(), HttpError> {
        let mut tmp = [0u8; 8192];
        while count > 0 {
            let want = count.min(tmp.len());
            let n = self.read_some(&mut tmp[..want])?;
            if n == 0 {
                return Err(err_kind(HttpErrorKind::Io, "数据在预期长度前提前结束"));
            }
            dst.extend_from_slice(&tmp[..n]);
            count -= n;
        }
        Ok(())
    }
}

fn write_cancellable(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    budget: &Budget,
) -> Result<(), HttpError> {
    while !bytes.is_empty() {
        budget.check()?;
        let _ = stream.set_write_timeout(Some(budget.slice()));
        match stream.write(bytes) {
            Ok(0) => return Err(err_kind(HttpErrorKind::Io, "发送请求时连接被关闭")),
            Ok(n) => bytes = &bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(err_kind(HttpErrorKind::Io, format!("发送请求失败: {e}"))),
        }
    }
    let _ = stream.flush();
    Ok(())
}

fn connect_tcp(u: &ParsedUrl, budget: &Budget) -> Result<TcpStream, HttpError> {
    budget.check()?;
    let host = u.host.trim_matches(['[', ']']);
    let addrs: Vec<SocketAddr> = (host, u.port)
        .to_socket_addrs()
        .map_err(|e| err_kind(HttpErrorKind::Connect, format!("解析主机 {host} 失败: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(err_kind(
            HttpErrorKind::Connect,
            format!("主机 {host} 没有可用 IP 地址"),
        ));
    }
    let mut last: Option<HttpError> = None;
    for addr in addrs {
        budget.check()?;
        // 单次 connect 最多等 3s（且不超过剩余总预算），避免系统 TCP SYN 重试把取消拖到几十秒。
        let wait = budget
            .remaining()
            .min(Duration::from_secs(3))
            .max(MIN_SLICE_TIMEOUT);
        match TcpStream::connect_timeout(&addr, wait) {
            Ok(s) => return Ok(s),
            Err(e) => {
                let kind = if e.kind() == std::io::ErrorKind::TimedOut {
                    HttpErrorKind::Timeout
                } else {
                    HttpErrorKind::Connect
                };
                last = Some(err_kind(kind, format!("连接 {addr} 失败: {e}")));
            }
        }
    }
    Err(last.unwrap_or_else(|| err_kind(HttpErrorKind::Connect, "TCP 连接失败")))
}

fn open_tcp_controlled(
    u: &ParsedUrl,
    token: Option<&str>,
    body: &str,
    budget: &Budget,
) -> Result<(RawHead, ByteStreamReader), HttpError> {
    open_tcp_controlled_method(u, token, "POST", body, budget)
}

fn open_tcp_controlled_method(
    u: &ParsedUrl,
    token: Option<&str>,
    method: &str,
    body: &str,
    budget: &Budget,
) -> Result<(RawHead, ByteStreamReader), HttpError> {
    validate_token(token)?;
    if !matches!(method, "GET" | "POST") {
        return Err(err("不支持的 HTTP 方法"));
    }
    let mut stream = connect_tcp(u, budget)?;
    let _ = stream.set_nodelay(true);

    let mut head = String::with_capacity(256);
    head.push_str(&format!("{method} {} HTTP/1.1\r\n", u.path));
    if (u.is_https && u.port == 443) || (!u.is_https && u.port == 80) {
        head.push_str(&format!("Host: {}\r\n", u.host));
    } else {
        head.push_str(&format!("Host: {}:{}\r\n", u.host, u.port));
    }
    if method != "GET" {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        head.push_str("Accept: text/event-stream, application/json\r\n");
    } else {
        head.push_str("Accept: application/json\r\n");
    }
    head.push_str("Connection: close\r\n");
    if method == "GET" {
        if let Some(t) = token.filter(|t| !t.is_empty()) {
            head.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
    } else if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    head.push_str("\r\n");

    write_cancellable(&mut stream, head.as_bytes(), budget)?;
    if method != "GET" {
        write_cancellable(&mut stream, body.as_bytes(), budget)?;
    }

    let mut reader = ByteStreamReader::new(stream, budget.clone());
    let raw_head = read_raw_head(&mut reader)?;
    Ok((raw_head, reader))
}

fn read_raw_head(reader: &mut ByteStreamReader) -> Result<RawHead, HttpError> {
    // 容忍个别服务在状态行前发空行
    let status_line = loop {
        let line = reader
            .read_line(MAX_HEADER_BYTES)?
            .ok_or_else(|| err_kind(HttpErrorKind::Io, "读取响应状态行前连接关闭"))?;
        if !line.iter().all(|b| b.is_ascii_whitespace()) {
            break line;
        }
    };
    let status_text = String::from_utf8_lossy(&status_line);
    let status: u16 = status_text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            err_kind(
                HttpErrorKind::Io,
                format!("无法解析状态行: {}", status_text.trim()),
            )
        })?;

    let mut is_chunked = false;
    let mut content_length = None;
    let mut retry_after = None;
    let mut total_bytes = status_line.len();
    loop {
        let line = reader
            .read_line(MAX_HEADER_BYTES)?
            .ok_or_else(|| err_kind(HttpErrorKind::Io, "HTTP 响应头未完整结束连接就断开"))?;
        total_bytes += line.len();
        if total_bytes > MAX_HEADER_BYTES {
            return Err(err_kind(HttpErrorKind::Io, "HTTP 响应头过大"));
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        if let Some((name, value)) = text.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            match key.as_str() {
                "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                    is_chunked = true;
                }
                "content-length" if content_length.is_none() => {
                    content_length = value.trim().parse::<usize>().ok();
                }
                "retry-after" if retry_after.is_none() => {
                    retry_after = parse_retry_after(value);
                }
                _ => {}
            }
        }
    }

    Ok(RawHead {
        status,
        is_chunked,
        content_length,
        retry_after,
    })
}

/// 从字节流读一个 chunk 的长度（十六进制，可带 `;` 扩展参数）；`None` 表示对端提前关闭。
fn read_chunk_size(reader: &mut ByteStreamReader) -> Result<Option<usize>, HttpError> {
    loop {
        let Some(line) = reader.read_line(MAX_HEADER_BYTES)? else {
            return Ok(None);
        };
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let hex = trimmed.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16).map_err(|_| {
            err_kind(
                HttpErrorKind::Io,
                format!("非法的 HTTP chunk 长度: {trimmed}"),
            )
        })?;
        return Ok(Some(size));
    }
}

fn drain_tcp_body(
    reader: &mut ByteStreamReader,
    head: &RawHead,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<(), HttpError> {
    if head.is_chunked {
        while let Some(size) = read_chunk_size(reader)? {
            // 读到 0 号终止块即返回并关闭连接：不额外等 trailer 空行，
            // 避免非严格实现只发 `0\r\n` 后保持连接时白等到总预算超时。
            if size == 0 {
                break;
            }
            let room = max_bytes.saturating_sub(out.len());
            if room == 0 {
                // 已够用于错误分类，不再继续读，调用方随后关闭连接。
                break;
            }
            if size <= room {
                reader.read_exact_cancellable(out, size)?;
            } else {
                // 超出内存上限的部分仍需精确推进 TCP 读取位置，但只写进临时切片不追加到 out。
                let mut remaining = size - room;
                reader.read_exact_cancellable(out, room)?;
                let mut scratch = [0u8; 4096];
                while remaining > 0 {
                    let want = remaining.min(scratch.len());
                    let n = reader.read_some(&mut scratch[..want])?;
                    if n == 0 {
                        return Err(err_kind(HttpErrorKind::Io, "chunk 数据提前结束"));
                    }
                    remaining -= n;
                }
            }
            let _ = reader.read_line(16)?;
        }
        return Ok(());
    }

    let target = head.content_length.map(|n| n.min(max_bytes));
    let mut tmp = [0u8; 8192];
    loop {
        let want = match target {
            Some(t) => {
                if out.len() >= t {
                    break;
                }
                (t - out.len()).min(tmp.len())
            }
            None => {
                if out.len() >= max_bytes {
                    break;
                }
                tmp.len().min(max_bytes - out.len())
            }
        };
        let n = reader.read_some(&mut tmp[..want])?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

fn tcp_sse_lines<F>(
    reader: &mut ByteStreamReader,
    content_length: Option<usize>,
    on_line: &mut F,
) -> Result<(), HttpError>
where
    F: FnMut(&str) -> Result<bool, HttpError>,
{
    let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
    let mut tmp = [0u8; 8192];
    let mut left = content_length;
    loop {
        let want = match left {
            Some(l) => {
                if l == 0 {
                    break;
                }
                l.min(tmp.len())
            }
            None => tmp.len(),
        };
        let n = match reader.read_some(&mut tmp[..want]) {
            Ok(n) => n,
            Err(e) => {
                // 缓冲里若已有超上限未换行内容，优先报告字节上限，避免对端 RST 掩盖超大行事实。
                scanner.check_pending_cap()?;
                return Err(e);
            }
        };
        if n == 0 {
            break;
        }
        if let Some(l) = left.as_mut() {
            *l = l.saturating_sub(n);
        }
        scanner.push(&tmp[..n]);
        while let Some(line_bytes) = scanner.next_line()? {
            let line = String::from_utf8_lossy(line_bytes);
            if !dispatch_new_sse_line(&line, on_line)? {
                return Ok(());
            }
        }
        scanner.check_pending_cap()?;
        reader.budget.check()?;
    }
    scanner.check_pending_cap()?;
    if !scanner.pending().is_empty() {
        let tail = String::from_utf8_lossy(scanner.pending());
        let _ = dispatch_new_sse_line(&tail, on_line)?;
    }
    Ok(())
}

fn tcp_chunked_sse<F>(reader: &mut ByteStreamReader, on_line: &mut F) -> Result<(), HttpError>
where
    F: FnMut(&str) -> Result<bool, HttpError>,
{
    // SSE 行缓冲独立于 HTTP chunk 边界：一行 SSE 可以跨多个 chunk，一个 chunk 也可含多行。
    let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
    let mut tmp = [0u8; 8192];
    loop {
        let size = match read_chunk_size(reader)? {
            Some(s) => s,
            None => {
                return Err(err_kind(
                    HttpErrorKind::Io,
                    "HTTP 流在 chunk 结束前意外断开",
                ))
            }
        };
        if size == 0 {
            break;
        }
        let mut remaining = size;
        while remaining > 0 {
            let want = remaining.min(tmp.len());
            let n = match reader.read_some(&mut tmp[..want]) {
                Ok(n) => n,
                Err(e) => {
                    scanner.check_pending_cap()?;
                    return Err(e);
                }
            };
            if n == 0 {
                scanner.check_pending_cap()?;
                return Err(err_kind(HttpErrorKind::Io, "chunk 数据提前结束"));
            }
            scanner.push(&tmp[..n]);
            remaining -= n;
            while let Some(line_bytes) = scanner.next_line()? {
                let line = String::from_utf8_lossy(line_bytes);
                if !dispatch_new_sse_line(&line, on_line)? {
                    return Ok(());
                }
            }
            scanner.check_pending_cap()?;
            reader.budget.check()?;
        }
        // 消费 chunk 数据末尾的 CRLF（read_line 遇裸 LF 或 CRLF 都只吃掉这一行，不会丢后续数据）
        let _ = reader.read_line(16)?;
    }
    scanner.check_pending_cap()?;
    if !scanner.pending().is_empty() {
        let tail = String::from_utf8_lossy(scanner.pending());
        let _ = dispatch_new_sse_line(&tail, on_line)?;
    }
    Ok(())
}

/// 带总预算与取消标志的一次性 JSON/文本请求。
///
/// 只要收到了服务端 HTTP 响应（**包括 4xx/5xx**）就返回 `Ok(CollectedResponse)`，
/// 由调用方拿 `status` + `body` + `retry_after` 做错误分类；只有 URL 非法、网络失败、
/// 超过总预算或主动取消时才返回 `Err(HttpError)`。
pub fn post_collect(
    url: &str,
    token: Option<&str>,
    body: &str,
    total_timeout: Duration,
    cancel: &CancelFlag,
) -> Result<CollectedResponse, HttpError> {
    let u = parse_url(url)?;
    if u.is_https {
        return winhttp_tls::post_collect(&u, token, body, total_timeout, cancel);
    }
    let budget = Budget::new(total_timeout, cancel);
    let (head, mut reader) = open_tcp_controlled(&u, token, body, &budget)?;
    let mut out = Vec::new();
    if !(200..300).contains(&head.status) {
        // 非 2xx 已经拿到状态码与 Retry-After，错误体读取慢/中断时也要保住状态码。
        let _ = drain_tcp_body(&mut reader, &head, &mut out, MAX_ERROR_BODY_BYTES);
    } else {
        drain_tcp_body(&mut reader, &head, &mut out, MAX_JSON_BODY_BYTES)?;
    }
    Ok(CollectedResponse {
        status: head.status,
        body: String::from_utf8_lossy(&out).into_owned(),
        retry_after: head.retry_after,
    })
}

/// 带总预算与取消标志的 GET JSON 请求（用于拉取模型目录 `/models` 与账户余额 `/user/balance`）。
///
/// 返回非 2xx 时不报错而是把状态码放进 `CollectedResponse.status` 由调用方分类（与 `post_collect` 一致），
/// 便于调用方给出「401 密钥无效」「404 平台不支持此接口」等具体中文说明。
pub fn get_collect(
    url: &str,
    token: Option<&str>,
    total_timeout: Duration,
    cancel: &CancelFlag,
) -> Result<CollectedResponse, HttpError> {
    let u = parse_url(url)?;
    if u.is_https {
        return winhttp_tls::get_collect(&u, token, total_timeout, cancel);
    }
    let budget = Budget::new(total_timeout, cancel);
    let (head, mut reader) = open_tcp_controlled_method(&u, token, "GET", "", &budget)?;
    let mut out = Vec::new();
    if !(200..300).contains(&head.status) {
        let _ = drain_tcp_body(&mut reader, &head, &mut out, MAX_ERROR_BODY_BYTES);
    } else {
        drain_tcp_body(&mut reader, &head, &mut out, MAX_JSON_BODY_BYTES)?;
    }
    Ok(CollectedResponse {
        status: head.status,
        body: String::from_utf8_lossy(&out).into_owned(),
        retry_after: head.retry_after,
    })
}

/// 带总预算与取消标志的 SSE 流式请求。
///
/// 回调参数是去掉 `data:` 前缀并 trim 后的 JSON 文本；空行、注释心跳（`: ...`）被忽略，
/// 收到 `data: [DONE]` 或回调返回 `Ok(false)` 时立即正常结束返回 `Ok(())`。
/// 回调返回 `Err(HttpError)` 会中断读取并把该错误原样向上传递。
pub fn post_sse<F>(
    url: &str,
    token: Option<&str>,
    body: &str,
    total_timeout: Duration,
    cancel: &CancelFlag,
    mut on_line: F,
) -> Result<(), HttpError>
where
    F: FnMut(&str) -> Result<bool, HttpError>,
{
    let u = parse_url(url)?;
    if u.is_https {
        return winhttp_tls::post_sse(&u, token, body, total_timeout, cancel, on_line);
    }
    let budget = Budget::new(total_timeout, cancel);
    let (head, mut reader) = open_tcp_controlled(&u, token, body, &budget)?;
    if !(200..300).contains(&head.status) {
        let mut out = Vec::new();
        let _ = drain_tcp_body(&mut reader, &head, &mut out, MAX_ERROR_BODY_BYTES);
        return Err(HttpError {
            message: "请求被服务端拒绝".into(),
            status: Some(head.status),
            body: String::from_utf8_lossy(&out).into_owned(),
            retry_after: head.retry_after,
            kind: HttpErrorKind::Status,
        });
    }

    if head.is_chunked {
        tcp_chunked_sse(&mut reader, &mut on_line)
    } else {
        tcp_sse_lines(&mut reader, head.content_length, &mut on_line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_url_with_port() {
        let u = parse_url("http://127.0.0.1:8080/v1/chat").unwrap();
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/v1/chat");
    }

    #[test]
    fn parses_url_default_port() {
        let u = parse_url("http://example.com/v1").unwrap();
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/v1");
    }

    #[test]
    fn parses_url_no_path() {
        let u = parse_url("http://example.com:3000").unwrap();
        assert_eq!(u.path, "/");
    }

    #[test]
    fn parses_https_url_and_flags_remote_http() {
        let u = parse_url("https://api.example.com/v1").unwrap();
        assert!(u.is_https);
        assert_eq!(u.host, "api.example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/v1");

        let e = parse_url("ftp://api.example.com/v1").unwrap_err();
        assert!(e.message.contains("https://"), "{e}");

        assert!(!is_insecure_remote_http("https://api.example.com/v1"));
        assert!(!is_insecure_remote_http("http://127.0.0.1:3000/v1"));
        assert!(!is_insecure_remote_http("http://localhost:3000/v1"));
        assert!(is_insecure_remote_http(
            "http://llm.example.invalid:3000/v1"
        ));
    }

    #[test]
    fn rejects_crlf_header_injection() {
        assert!(parse_url("http://127.0.0.1:3000/v1\r\nEvil: 1").is_err());
        assert!(validate_token(Some("abc\r\nX-Test: 1")).is_err());
    }

    #[test]
    fn retry_after_only_accepts_integer_seconds() {
        assert_eq!(parse_retry_after(" 7 \r\n"), Some(Duration::from_secs(7)));
        assert_eq!(parse_retry_after("0"), Some(Duration::from_secs(0)));
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    #[test]
    fn post_sse_exact_subsecond_budget_not_extended_by_slice_loop() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).ok();
            let mut buf = [0u8; 1024];
            let mut acc = Vec::new();
            while !acc.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    return;
                }
                acc.extend_from_slice(&buf[..n]);
            }
            s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .ok();
            // 发一条不带换行的半行后持续滴半行字符（总时长 1s），验证超时能打断且不会因丢半行而拼出假数据。
            s.write_all(b"data: {\"partial\":\"").ok();
            for _ in 0..20 {
                if s.write_all(b"abcde").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let cancel = CancelFlag::new();
        let mut lines = Vec::new();
        let t0 = Instant::now();
        let err = post_sse(
            &format!("http://{addr}/v1/chat/completions"),
            None,
            "{}",
            Duration::from_millis(300),
            &cancel,
            |l| {
                lines.push(l.to_string());
                Ok(true)
            },
        )
        .unwrap_err();
        let elapsed = t0.elapsed();
        assert_eq!(err.kind, HttpErrorKind::Timeout, "应超时: {err:?}");
        assert!(
            elapsed >= Duration::from_millis(250),
            "预算未用满就退出: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1200),
            "超预算未按时打断: {elapsed:?}"
        );
        assert!(
            lines.is_empty(),
            "半行未换行时不应提前回调给上层: {lines:?}"
        );
        srv.join().unwrap();
    }

    #[test]
    fn sse_unterminated_line_over_byte_cap_is_rejected() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let total_to_send = MAX_SSE_LINE_BYTES + 64 * 1024;
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut req = Vec::new();
            let mut b = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut b).unwrap_or(0);
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&b[..n]);
            }
            s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            let chunk = vec![b'a'; 64 * 1024];
            let mut sent = 0usize;
            while sent < total_to_send {
                let take = (total_to_send - sent).min(chunk.len());
                if s.write_all(&chunk[..take]).is_err() {
                    return;
                }
                sent += take;
            }
            s.flush().ok();
            // 半关闭写方向发 FIN，再持续读到客户端关闭：避免 closesocket 时接收缓冲还有未读请求字节
            // 触发 RST（10054），导致内核丢弃已排队但客户端尚未读走的响应数据。
            let _ = s.shutdown(std::net::Shutdown::Write);
            let mut sink = [0u8; 4096];
            while let Ok(n) = s.read(&mut sink) {
                if n == 0 {
                    break;
                }
            }
        });

        let cancel = CancelFlag::new();
        let err = post_sse(
            &format!("http://{addr}/v1/chat/completions"),
            None,
            "{}",
            Duration::from_secs(5),
            &cancel,
            |_line| Ok(true),
        )
        .unwrap_err();
        assert!(
            err.message.contains("SSE 单行超过"),
            "应触发字节上限：{err}"
        );
        assert_eq!(err.kind, HttpErrorKind::Io);
        let _ = srv.join();
    }

    /// 旧实现（逐行从头找 `\n` + `drain(..=pos)`）参考逻辑，用于和新游标逻辑逐字节对拍。
    fn legacy_sse_lines(
        input: &[u8],
        chunk_sizes: &[usize],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mut pending = Vec::<u8>::new();
        let mut out = Vec::new();
        let mut offset = 0usize;
        let mut idx = 0usize;
        while offset < input.len() {
            let step = chunk_sizes[idx % chunk_sizes.len()].max(1);
            let end = offset.saturating_add(step).min(input.len());
            pending.extend_from_slice(&input[offset..end]);
            offset = end;
            idx += 1;
            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                check_sse_line_cap(&pending, Some(pos), limit).map_err(|e| e.message)?;
                let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                out.push(line_bytes);
            }
            check_sse_line_cap(&pending, None, limit).map_err(|e| e.message)?;
        }
        check_sse_line_cap(&pending, None, limit).map_err(|e| e.message)?;
        if !pending.is_empty() {
            out.push(pending);
        }
        Ok(out)
    }

    /// 新游标扫描器驱动逻辑，与三处生产 SSE 循环的 push / next_line / check_pending_cap / EOF 尾行一致。
    fn scanner_sse_lines(
        input: &[u8],
        chunk_sizes: &[usize],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mut scanner = SseLineScanner::new(limit);
        let mut out = Vec::new();
        let mut offset = 0usize;
        let mut idx = 0usize;
        while offset < input.len() {
            let step = chunk_sizes[idx % chunk_sizes.len()].max(1);
            let end = offset.saturating_add(step).min(input.len());
            scanner.push(&input[offset..end]);
            offset = end;
            idx += 1;
            while let Some(line) = scanner.next_line().map_err(|e| e.message)? {
                out.push(line.to_vec());
            }
            scanner.check_pending_cap().map_err(|e| e.message)?;
        }
        scanner.check_pending_cap().map_err(|e| e.message)?;
        if !scanner.pending().is_empty() {
            out.push(scanner.pending().to_vec());
        }
        Ok(out)
    }

    #[test]
    fn sse_line_scanner_matches_legacy_drain_across_chunks() {
        // 中文（3 字节）与 emoji（4 字节）刻意混排并含 CRLF / 裸 LF / 空行 / 注释心跳 / 无换行尾行，
        // 另加一段长行与连续空行，覆盖跨块 UTF-8 拼接与游标压缩边界。
        let mut input = String::new();
        for i in 0..40 {
            input.push_str(&format!(
                "data: {{\"i\":{i},\"text\":\"第{i}条🌏🚀汉字\"}}\r\n"
            ));
            if i % 5 == 0 {
                input.push_str(": keep-alive 心跳注释\n\r\n");
            }
            if i % 7 == 0 {
                input.push_str("\n\n");
            }
        }
        input.push_str(&format!("data: 长行{}🦀尾\n", "横".repeat(6000)));
        input.push_str("data: {\"tail\":\"末尾无换行🌟\"}");
        let bytes = input.as_bytes();

        let fixed_sizes: [&[usize]; 7] = [
            &[1],
            &[3],
            &[17],
            &[4096],
            &[8192],
            &[1, 2, 4, 3, 7, 15, 64, 1024],
            &[8192, 1, 3, 4096, 2, 17],
        ];
        for sizes in fixed_sizes {
            let expected = legacy_sse_lines(bytes, sizes, MAX_SSE_LINE_BYTES);
            let got = scanner_sse_lines(bytes, sizes, MAX_SSE_LINE_BYTES);
            assert_eq!(
                got, expected,
                "块大小 {sizes:?} 下完整行/尾行/错误必须与旧 drain 完全一致"
            );
        }

        // 确定性伪随机块大小序列（种子固定，结果可复现）。
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for round in 0..12u32 {
            let mut sizes = Vec::with_capacity(64);
            for _ in 0..64 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                sizes.push(((state >> 32) % 8192) as usize + 1);
            }
            let expected = legacy_sse_lines(bytes, &sizes, MAX_SSE_LINE_BYTES);
            let got = scanner_sse_lines(bytes, &sizes, MAX_SSE_LINE_BYTES);
            assert_eq!(
                got, expected,
                "第 {round} 组伪随机块大小下必须与旧实现对拍一致"
            );
        }

        // 空输入、首字节即换行、纯 CRLF 与超小 limit 的边界/错误等价对拍。
        for special in [
            &b""[..],
            &b"\n\r\n\n"[..],
            &b"1234567890\nabc\n12345678901234567890\ntail"[..],
            &b"1234567890\n12345678901234567890"[..],
        ] {
            for limit in [16usize, 32, MAX_SSE_LINE_BYTES] {
                for sizes in [[1usize].as_slice(), [7usize].as_slice(), [4096].as_slice()] {
                    assert_eq!(
                        scanner_sse_lines(special, sizes, limit),
                        legacy_sse_lines(special, sizes, limit),
                        "特殊输入 limit={limit} sizes={sizes:?} 必须等价"
                    );
                }
            }
        }
    }

    #[test]
    fn sse_line_scanner_cross_packet_utf8_and_done_stop() {
        // 逐字节喂入，多字节字符每次都被切散；验证攒到 \n 再 lossy 解码不乱码、[DONE] 立即收工不读后续。
        let raw = concat!(
            "data: {\"t\":\"中文甲🌏\"}\r\n\r\n",
            ": ping\n",
            "data: {\"t\":\"乙🚀\"}\n",
            "data: [DONE]\n",
            "data: {\"t\":\"DONE 后绝不出现\"}\n"
        );
        let bytes = raw.as_bytes();
        let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
        let mut got = Vec::<String>::new();
        let mut stopped = false;
        for b in bytes {
            scanner.push(std::slice::from_ref(b));
            while let Some(line_bytes) = scanner.next_line().unwrap() {
                let line = String::from_utf8_lossy(line_bytes);
                if !dispatch_new_sse_line(&line, &mut |s: &str| {
                    got.push(s.to_string());
                    Ok(true)
                })
                .unwrap()
                {
                    stopped = true;
                    break;
                }
            }
            if stopped {
                break;
            }
            scanner.check_pending_cap().unwrap();
        }
        assert!(stopped, "收到 [DONE] 应立即停止读取");
        assert_eq!(
            got,
            vec![
                "{\"t\":\"中文甲🌏\"}".to_string(),
                "{\"t\":\"乙🚀\"}".to_string(),
            ]
        );
    }

    #[test]
    fn sse_line_scanner_long_line_scans_each_byte_once() {
        // 1 MiB 无换行数据分 256 次 4KB 喂入：旧实现每次从 0 重扫会累计扫 ~128 MiB，
        // 游标化后每字节只扫一次，累计检查字节应 < 1.2 倍总输入字节。
        let body_len = 1024 * 1024;
        let body = vec![b'a'; body_len];
        let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
        for chunk in body.chunks(4096) {
            assert_eq!(chunk.len(), 4096);
            scanner.push(chunk);
            assert!(
                scanner.next_line().unwrap().is_none(),
                "无换行时不应切出完整行"
            );
            scanner.check_pending_cap().unwrap();
        }
        let trailer = b"\ndata: short\n";
        scanner.push(trailer);
        let mut lines = Vec::new();
        while let Some(line) = scanner.next_line().unwrap() {
            lines.push(line.to_vec());
        }
        scanner.check_pending_cap().unwrap();
        assert!(scanner.pending().is_empty());

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), body_len + 1, "长行含末尾换行应完整切出");
        assert_eq!(
            &lines[0][..body_len],
            &body[..],
            "长行内容不得有丢字节或错位"
        );
        assert_eq!(lines[0][body_len], b'\n');
        assert_eq!(lines[1], b"data: short\n");

        let total_input = body_len + trailer.len();
        assert!(
            scanner.scanned_bytes * 5 < total_input * 6,
            "扫描字节 {} 应远小于输入字节 {total_input} 的 1.2 倍（证明 O(N)）",
            scanner.scanned_bytes
        );
    }

    #[test]
    fn sse_line_scanner_max_line_cap_boundary_exact_and_plus_one() {
        // 1) 恰好 MAX_SSE_LINE_BYTES（含末尾 \n）跨块到达：必须正常通过且行字节完全一致。
        let mut exact_line = vec![b'x'; MAX_SSE_LINE_BYTES - 1];
        exact_line.push(b'\n');
        let got = scanner_sse_lines(&exact_line, &[4096], MAX_SSE_LINE_BYTES).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], exact_line);

        // 2) 超 1 字节再补换行：按原错误信息与原 Io 分类拒绝（整块与分块路径都验证）。
        let mut over_line = vec![b'x'; MAX_SSE_LINE_BYTES];
        over_line.push(b'\n');
        let mut scanner = SseLineScanner::new(MAX_SSE_LINE_BYTES);
        scanner.push(&over_line);
        let err = scanner.next_line().unwrap_err();
        assert_eq!(err.kind, HttpErrorKind::Io);
        assert!(err.message.contains("SSE 单行超过"), "{}", err.message);
        assert!(err.message.contains(&MAX_SSE_LINE_BYTES.to_string()));
        let err_chunked = scanner_sse_lines(&over_line, &[65536], MAX_SSE_LINE_BYTES).unwrap_err();
        assert!(err_chunked.contains("SSE 单行超过"), "{err_chunked}");

        // 3) 未换行残行：恰好 MAX_SSE_LINE_BYTES 在 EOF 尾行可交付，超 1 字节立即报上限。
        let exact_unterm = vec![b'y'; MAX_SSE_LINE_BYTES];
        let got_unterm = scanner_sse_lines(&exact_unterm, &[4096], MAX_SSE_LINE_BYTES).unwrap();
        assert_eq!(got_unterm, vec![exact_unterm]);
        let over_unterm = vec![b'y'; MAX_SSE_LINE_BYTES + 1];
        let err_unterm = scanner_sse_lines(&over_unterm, &[4096], MAX_SSE_LINE_BYTES).unwrap_err();
        assert!(err_unterm.contains("SSE 单行超过"), "{err_unterm}");
    }
}
