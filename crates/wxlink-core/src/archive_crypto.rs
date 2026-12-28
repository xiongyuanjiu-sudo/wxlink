//! 旧入口继续返回 WxError，离线实现和文件格式测试归 wxlink-archive 所有。
use crate::error::Result;
pub use backup::{PackReport, UnpackReport, ARCHIVE_EXTENSION, DEFAULT_PBKDF2_ITERATIONS};
use std::path::Path;
use wxlink_archive::backup;

pub fn pack_encrypted_dir(input_dir: &Path, out_file: &Path, password: &str) -> Result<PackReport> {
    Ok(backup::pack_encrypted_dir(input_dir, out_file, password)?)
}

pub fn unpack_encrypted_archive(
    archive_file: &Path,
    out_dir: &Path,
    password: &str,
) -> Result<UnpackReport> {
    Ok(backup::unpack_encrypted_archive(
        archive_file,
        out_dir,
        password,
    )?)
}
