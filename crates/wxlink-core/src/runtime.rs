pub mod migration;

use crate::{Result, WxError};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use wxlink_paths::RuntimePaths as Paths;

/// 旧接口允许直接构造两个公开字段，并要求 resolve、activate 返回 WxError。
#[derive(Debug)]
pub struct RuntimePaths {
    pub mode: &'static str,
    pub root: PathBuf,
}

impl RuntimePaths {
    pub fn resolve(explicit: Option<&Path>) -> Result<Self> {
        let Paths { mode, root } = Paths::resolve(explicit).map_err(WxError::Other)?;
        Ok(Self { mode, root })
    }

    pub fn activate(self) -> Result<&'static Self> {
        Paths {
            mode: self.mode,
            root: self.root,
        }
        .activate()
        .map(Self::view)
        .map_err(WxError::Other)
    }

    pub fn active() -> Option<&'static Self> {
        Paths::active().map(Self::view)
    }

    fn view(paths: &'static Paths) -> &'static Self {
        // 全进程只有 paths 能选定目录。缓存只为保留旧接口的静态引用。
        static VIEW: OnceLock<RuntimePaths> = OnceLock::new();
        VIEW.get_or_init(|| Self {
            mode: paths.mode,
            root: paths.root.clone(),
        })
    }

    pub fn bot_config(&self) -> PathBuf {
        Paths::config_at(&self.root)
    }
    pub fn rate_limit(&self) -> PathBuf {
        Paths::rate_limit_at(&self.root)
    }
    pub fn data_dir(&self) -> PathBuf {
        Paths::data_at(&self.root)
    }
    pub fn bot_runtime_file() -> PathBuf {
        Paths::bot_runtime_file()
    }
    pub fn table_cache_file() -> PathBuf {
        Paths::table_cache_file()
    }
}
