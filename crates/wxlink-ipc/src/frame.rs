//! 帧编码：4 字节小端长度前缀 + UTF-8 JSON 载荷。
//!
//! # 为什么不用行分隔（换行符分隔）
//!
//! JSON 字符串里可以包含转义换行，但**多行 system_prompt 序列化后
//! 是一行**（`\n` 会被转义）。所以行分隔理论上是可行的。
//!
//! 那为什么还是选长度前缀：
//!
//! 1. 一次 `read` 可能返回几百条消息，载荷上百 KB。
//!    行分隔要先读到换行为止，缓冲区大小不好定。
//! 2. 长度前缀能**先分配准确大小**，不用反复扩容。
//! 3. 出问题时更容易定位：读到的长度和实际不符，一眼看出是截断。
//!
//! # 上限
//!
//! [`MAX_FRAME`] 是硬限制。超了直接断开连接，**不尝试读**。
//!
//! 这条很重要：如果对方声明"我要发 2GB"，你的第一反应不应该是
//! 分配 2GB 缓冲等它。那是教科书式的 DoS。

use std::io::{Read, Write};

/// 单帧长度上限。
///
/// # 8MB 是怎么定的
///
/// 实测最大的合法载荷：
///
/// - `backup` 的结果只是统计数字（路径、行数），极小
/// - `sessions` 200 个会话约 30KB
/// - `read` 200 条消息（含长文本）约 300KB
/// - `tables` 一个库几百张表约 20KB
///
/// 8MB 是最大合法载荷的 25 倍以上，够用且不会成为攻击面。
/// 注意这和 `wxlink-core::ipc::RESP_BYTES_WARN`（4MB，只告警）
/// 是**不同层**的限制，不要混淆。
pub const MAX_FRAME: usize = 8 * 1024 * 1024;

/// 长度前缀的字节数。
pub const LEN_BYTES: usize = 4;

/// 帧错误。
#[derive(Debug)]
pub enum FrameError {
    /// 读写底层失败
    Io(std::io::Error),
    /// 对端声明的长度超过 [`MAX_FRAME`]
    TooLarge { len: usize, max: usize },
    /// 载荷不是合法 UTF-8
    NotUtf8,
    /// 对端在帧中间关闭了连接
    Truncated,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO 错误: {e}"),
            Self::TooLarge { len, max } => {
                write!(f, "帧过大: {len} 字节，上限 {max}")
            }
            Self::NotUtf8 => write!(f, "载荷不是合法 UTF-8"),
            Self::Truncated => write!(f, "对端在帧中间断开"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<std::io::Error> for FrameError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// 把载荷打包成完整帧（长度前缀 + 内容）。
///
/// 返回字节向量，调用方一次 `write_all` 发出去。
pub fn encode(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_FRAME {
        return Err(FrameError::TooLarge {
            len: payload.len(),
            max: MAX_FRAME,
        });
    }
    let mut out = Vec::with_capacity(LEN_BYTES + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// 从流里读一帧。
///
/// # 返回 None 的含义
///
/// 只有"对端干净关闭"才返回 `Ok(None)` —— 即读取长度前缀时
/// 第一个字节就 EOF。**读了一半断掉是错误**（[FrameError::Truncated]），
/// 不是正常结束。
///
/// # 为什么区分这两种情况
///
/// engine 的 accept 循环靠这个判断"客户端正常退出了" vs
/// "客户端崩了"。前者静默关闭连接，后者要记日志。
pub fn read_frame<R: Read>(r: &mut R) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len_buf = [0u8; LEN_BYTES];

    // 先读满 4 字节长度前缀。
    //
    // 不能用 read_exact 直接判 EOF —— 它报的 UnexpectedEof 无法区分
    // "一个字节都没读到"（正常关闭）和"读到一半"（异常）。
    let mut got = 0;
    while got < LEN_BYTES {
        match r.read(&mut len_buf[got..]) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None); // 干净关闭
                }
                return Err(FrameError::Truncated);
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(FrameError::Io(e)),
        }
    }

    let len = u32::from_le_bytes(len_buf) as usize;

    // ★ 先检查长度再分配。绝不为对端声明的长度买单。
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge {
            len,
            max: MAX_FRAME,
        });
    }

    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            FrameError::Truncated
        } else {
            FrameError::Io(e)
        }
    })?;

    Ok(Some(payload))
}

/// 读一帧并解析成 UTF-8 字符串。
pub fn read_string<R: Read>(r: &mut R) -> Result<Option<String>, FrameError> {
    match read_frame(r)? {
        None => Ok(None),
        Some(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| FrameError::NotUtf8),
    }
}

/// 写一个字符串帧。
///
/// # 为什么写完**不调用 flush**
///
/// 生产调用方（`pipe.rs` 的 `Connection::send`）传的是 `std::fs::File`，
/// 它本身没有用户态写缓冲，`write_all` 已经直接调了 `WriteFile` 进内核管道缓冲，
/// 不存在「卡在用户态 BufWriter 里没发出去」的问题。
/// 而 Windows 上对命名管道句柄调 `File::flush` 会触发 `FlushFileBuffers`：
/// 它**阻塞到对端应用把数据读走才返回**。engine 写线程是在持有 `conn` Mutex
/// 时调用 `send` 的，一旦对端正忙没读，写线程就握着锁卡死在 `FlushFileBuffers` 上，
/// 读线程/心跳拿不到锁，形成跨进程背压死锁。
pub fn write_string<W: Write>(w: &mut W, s: &str) -> Result<(), FrameError> {
    let frame = encode(s.as_bytes())?;
    w.write_all(&frame)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_simple() {
        let mut buf = Vec::new();
        write_string(&mut buf, "hello").unwrap();

        let mut cur = Cursor::new(buf);
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some("hello"));
        // 读完之后再读应当是干净关闭
        assert_eq!(read_string(&mut cur).unwrap(), None);
    }

    #[test]
    fn roundtrip_empty() {
        let mut buf = Vec::new();
        write_string(&mut buf, "").unwrap();
        let mut cur = Cursor::new(buf);
        // 空载荷是合法的（0 长度帧），不是 EOF
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn roundtrip_utf8_chinese() {
        let text = "{\"text\":\"今天有点累\"}";
        let mut buf = Vec::new();
        write_string(&mut buf, text).unwrap();
        let mut cur = Cursor::new(buf);
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some(text));
    }

    #[test]
    fn roundtrip_contains_newlines() {
        // 多行 system_prompt 是真实场景，帧编码不能依赖换行
        let text = "line1\nline2\r\nline3";
        let mut buf = Vec::new();
        write_string(&mut buf, text).unwrap();
        let mut cur = Cursor::new(buf);
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some(text));
    }

    #[test]
    fn length_prefix_is_little_endian() {
        let frame = encode(b"ab").unwrap();
        assert_eq!(&frame[..4], &[2, 0, 0, 0], "长度前缀必须是 2 的小端编码");
        assert_eq!(&frame[4..], b"ab");
    }

    #[test]
    fn rejects_oversize_on_write() {
        let big = vec![0u8; MAX_FRAME + 1];
        match encode(&big) {
            Err(FrameError::TooLarge { len, max }) => {
                assert_eq!(len, MAX_FRAME + 1);
                assert_eq!(max, MAX_FRAME);
            }
            other => panic!("应当拒绝，实际 {other:?}"),
        }
    }

    #[test]
    fn rejects_oversize_before_allocating() {
        // ★ 关键安全测试：对端声明 2GB，必须立刻拒绝，不能去分配
        let mut buf = Vec::new();
        buf.extend_from_slice(&(2_000_000_000u32).to_le_bytes());
        let mut cur = Cursor::new(buf);
        match read_frame(&mut cur) {
            Err(FrameError::TooLarge { len, .. }) => assert_eq!(len, 2_000_000_000),
            other => panic!("必须拒绝超长帧，实际 {other:?}"),
        }
    }

    #[test]
    fn eof_at_boundary_is_clean_none() {
        let mut cur = Cursor::new(Vec::<u8>::new());
        assert!(read_frame(&mut cur).unwrap().is_none());
    }

    #[test]
    fn truncated_header_is_error() {
        // 只发了 2 字节长度前缀就断了
        let mut cur = Cursor::new(vec![1u8, 0]);
        match read_frame(&mut cur) {
            Err(FrameError::Truncated) => {}
            other => panic!("半截头必须是 Truncated，实际 {other:?}"),
        }
    }

    #[test]
    fn truncated_payload_is_error() {
        // 声明 10 字节，只给 3 字节
        let mut buf = Vec::new();
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(b"abc");
        let mut cur = Cursor::new(buf);
        match read_frame(&mut cur) {
            Err(FrameError::Truncated) => {}
            other => panic!("半截载荷必须是 Truncated，实际 {other:?}"),
        }
    }

    #[test]
    fn invalid_utf8_is_error() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&[0xff, 0xfe]);
        let mut cur = Cursor::new(buf);
        match read_string(&mut cur) {
            Err(FrameError::NotUtf8) => {}
            other => panic!("非法 UTF-8 必须报错，实际 {other:?}"),
        }
    }

    #[test]
    fn multiple_frames_in_sequence() {
        let mut buf = Vec::new();
        write_string(&mut buf, "a").unwrap();
        write_string(&mut buf, "bb").unwrap();
        write_string(&mut buf, "ccc").unwrap();

        let mut cur = Cursor::new(buf);
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some("a"));
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some("bb"));
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some("ccc"));
        assert_eq!(read_string(&mut cur).unwrap(), None);
    }

    #[test]
    fn max_frame_boundary_accepted() {
        // 恰好等于上限应当被接受（边界是 <= 不是 <）
        let exact = vec![b'x'; MAX_FRAME];
        let frame = encode(&exact).expect("等于上限应当接受");
        assert_eq!(frame.len(), LEN_BYTES + MAX_FRAME);
    }

    #[test]
    fn write_string_does_not_flush_writer() {
        struct TrackingWriter {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for TrackingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let mut w = TrackingWriter {
            bytes: Vec::new(),
            flushes: 0,
        };
        write_string(&mut w, "abc").unwrap();
        assert_eq!(
            w.flushes, 0,
            "命名管道上 flush 会触发 FlushFileBuffers 跨进程阻塞，write_string 绝不能调 flush"
        );
        let mut cur = Cursor::new(w.bytes);
        assert_eq!(read_string(&mut cur).unwrap().as_deref(), Some("abc"));
    }
}
