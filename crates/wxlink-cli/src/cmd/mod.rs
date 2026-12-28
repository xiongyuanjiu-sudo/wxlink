pub mod adapt;
pub(crate) mod atomic_file;
pub mod chat;
pub mod checksums;
pub mod dbbackup;
pub mod decrypt;
pub mod defender;
pub mod diag;
pub mod doctor;
pub mod drafts;
#[cfg(feature = "host")]
pub mod engine_ctl;
pub mod export;
pub mod export_chat;
pub mod install;
#[cfg(feature = "host")]
pub mod install_lifecycle;
pub(crate) mod keyring;
#[cfg(feature = "host")]
pub mod recall_guard;
pub mod system;

use std::path::PathBuf;

/// `wxlink key` 写入、`wxlink decrypt --key auto` 读取的密钥缓存位置。
pub(crate) fn key_cache_path() -> PathBuf {
    std::env::temp_dir().join("wxlink-sqlcipher-key.json")
}
