//! 为已有调用方保留 core 的归档入口和错误类型。
use crate::error::Result;
use std::path::Path;
pub use wxlink_archive::{
    archive_timeline, archives_timeline, check_archive, check_archives, list_archives,
    search_archives, ArchiveFormat, ArchiveHit, ArchiveListReport, ArchiveSearchQuery,
    ArchiveSearchReport, ArchiveSourceInfo,
};

pub fn list_archive_sessions(root: &Path) -> Result<ArchiveListReport> {
    wxlink_archive::list_archive_sessions(root).map_err(Into::into)
}

pub fn search_archive(root: &Path, query: &ArchiveSearchQuery) -> Result<ArchiveSearchReport> {
    wxlink_archive::search_archive(root, query).map_err(Into::into)
}
