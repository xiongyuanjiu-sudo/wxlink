//! 附件按消息引用统计，同一文件可能出现在多份快照中。
use super::{is_link, scan_source, MessageRef, Result, Sources};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Component, Path};

#[derive(Default, Serialize)]
pub struct ArchiveCheckReport {
    pub sources: Vec<SourceCheck>,
    pub warnings: Vec<String>,
}

#[derive(Default, Serialize)]
pub struct SourceCheck {
    pub file: String,
    pub messages: usize,
    pub kinds: BTreeMap<String, usize>,
    pub days: BTreeMap<String, usize>,
    pub media_statuses: BTreeMap<String, usize>,
    pub local: usize,
    pub present: usize,
    pub size_checked: usize,
    pub problems: usize,
    pub examples: Vec<String>,
}

pub fn check_archive(root: &Path) -> Result<ArchiveCheckReport> {
    check_archives(&[root])
}

pub fn check_archives(roots: &[impl AsRef<Path>]) -> Result<ArchiveCheckReport> {
    let sources = Sources::collect(roots)?;
    let mut report = ArchiveCheckReport {
        warnings: sources.warnings,
        ..Default::default()
    };
    for (path, file) in sources.files {
        let mut stats = SourceCheck::default();
        let dir = path.parent().unwrap();
        match scan_source(&file, &path, |_, row| stats.add(dir, row)) {
            Ok(info) => {
                stats.file = info.file;
                stats.messages = info.message_count;
                report.sources.push(stats);
            }
            Err(e) => report.warnings.push(format!("跳过 {file}: {e}")),
        }
    }
    Ok(report)
}

fn count(map: &mut BTreeMap<String, usize>, key: &str) {
    if let Some(n) = map.get_mut(key) {
        *n += 1;
    } else {
        map.insert(key.into(), 1);
    }
}

impl SourceCheck {
    fn add(&mut self, dir: &Path, row: MessageRef<'_>) {
        count(&mut self.kinds, row.kind);
        // 沿用快照显示的本地日期，避免换时区后统计与导出的时间线不一致。
        if let Some((day, _)) = row.time_text.split_once(' ') {
            count(&mut self.days, day);
        }
        if matches!(row.media_status, "" | "none") {
            return;
        }
        count(&mut self.media_statuses, row.media_status);
        if !matches!(
            row.media_status,
            "copied" | "ok_copied" | "decrypted" | "thumb_only" | "extracted_silk"
        ) {
            return;
        }
        self.local += 1;
        let issue = match local_size(dir, row.media_path) {
            Err(reason) => reason.to_owned(),
            Ok(actual) => {
                self.present += 1;
                // SQLite 快照没有大小列，旧快照也可能以 0 表示未知。
                if row.media_size == 0 {
                    return;
                }
                self.size_checked += 1;
                if actual == row.media_size {
                    return;
                }
                format!("大小不符：记录 {} 字节，实际 {actual} 字节", row.media_size)
            }
        };
        self.problems += 1;
        if self.examples.len() < 20 {
            self.examples.push(format!(
                "{}/{}：{issue}（{}）",
                row.shard, row.local_id, row.media_path
            ));
        }
    }
}

// 逐层检查，避免先跟随目录联接点访问归档外的路径。绝不使用 source_path。
fn local_size(dir: &Path, relative: &str) -> std::result::Result<u64, &'static str> {
    let mut path = dir.to_path_buf();
    let mut parts = Path::new(relative).components().peekable();
    while let Some(part) = parts.next() {
        if part == Component::CurDir {
            continue;
        }
        let Component::Normal(name) = part else {
            return Err("路径不在归档内");
        };
        if name.to_string_lossy().contains(':') {
            return Err("无效附件路径");
        }
        path.push(name);
        let meta = std::fs::symlink_metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "附件缺失",
            _ => "无法读取附件信息",
        })?;
        if is_link(&meta) {
            return Err("跳过链接或联接点");
        }
        if parts.peek().is_none() {
            return if meta.is_file() {
                Ok(meta.len())
            } else {
                Err("附件不是普通文件")
            };
        }
    }
    Err("缺少附件路径")
}
