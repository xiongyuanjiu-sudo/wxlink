//! 小文件原子替换：先写同目录临时文件，再一次性替换目标。
//!
//! 备份清单和密钥缓存都可能在任意时刻被中断；直接截断写会留下半个 JSON，
//! 下次启动只能当损坏处理。这里统一走同目录临时文件 + MoveFileExW 替换。

use std::path::Path;

/// 用 `tmp` 原子替换 `dst`。`tmp` 必须和 `dst` 在同一目录（同一卷）。
pub(crate) fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        fn wide(path: &Path) -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }

        let src = wide(tmp);
        let dst = wide(dst);
        unsafe {
            MoveFileExW(
                PCWSTR(src.as_ptr()),
                PCWSTR(dst.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
            .map_err(std::io::Error::other)
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, dst)
    }
}
