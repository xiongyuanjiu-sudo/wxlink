//! 进程内探针共享原语：IPC 报文、profile、SEH 与微信内部函数/SQLite 调用包装。
//!
//! 刻意不依赖 `rusqlite`、宿主 SQL 服务、AI、媒体或导出栈，供 `wxlink-payload`
//! 与 `wxlink-core` 共同引用同一份实现，避免重复协议与偏移解释。

#[cfg(windows)]
pub mod data;
pub mod error {
    pub use wxlink_common::error::*;
}
pub mod payload_ipc;
pub mod profile;
pub use wxlink_common::reflective_abi;
pub mod seh;
pub mod send;

pub use profile::{Profile, ProfileSet};
pub use wxlink_common::error::{Result, WxError};

pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for i in (0..bytes.len()).step_by(2) {
        let hi = hex_digit(bytes[i])?;
        let lo = hex_digit(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_hex_matches_host_contract() {
        assert_eq!(decode_hex("00aBff"), Some(vec![0x00, 0xab, 0xff]));
        assert_eq!(decode_hex("").as_deref(), Some(&[][..]));
        assert!(decode_hex("abc").is_none());
        assert!(decode_hex("zz").is_none());
    }
}
