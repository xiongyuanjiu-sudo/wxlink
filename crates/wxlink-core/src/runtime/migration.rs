//! 保留旧调用方的路径与 WxError 类型，迁移过程可以独立于 core 测试。
use crate::error::{Result, WxError};
use std::path::Path;
use wxlink_paths::migration::{Migration as Plan, MigrationError};

pub fn migration_err_to_wx(error: MigrationError) -> WxError {
    match error {
        MigrationError::Io { path, source } => WxError::Io { path, source },
        MigrationError::Other(message) => WxError::Other(message),
    }
}

pub struct Migration(Plan);

impl Migration {
    pub fn plan(source: &Path, target: &Path) -> Result<Self> {
        Self::plan_many(&[source], target)
    }
    pub fn plan_many(sources: &[&Path], target: &Path) -> Result<Self> {
        Plan::plan_many(sources, target)
            .map(Self)
            .map_err(migration_err_to_wx)
    }
    pub fn entries(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.0.entries()
    }
    pub fn copy(self) -> Result<()> {
        self.0.copy().map_err(migration_err_to_wx)
    }
    pub fn verify(sources: &[&Path], target: &Path) -> Result<usize> {
        Plan::verify(sources, target).map_err(migration_err_to_wx)
    }
}
