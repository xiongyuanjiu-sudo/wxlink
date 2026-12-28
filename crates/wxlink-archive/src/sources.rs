//! 先按输入顺序合并文件清单，再统一过滤和截断，避免每个目录各取 N 条。
use super::{absolute_path, collect_candidates, rel_display, ArchiveError, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) struct Sources {
    pub root: String,
    pub files: Vec<(PathBuf, String)>,
    pub warnings: Vec<String>,
}

impl Sources {
    pub fn collect(roots: &[impl AsRef<Path>]) -> Result<Self> {
        if roots.is_empty() {
            return Err(ArchiveError::Other("请指定至少一个归档文件或目录".into()));
        }
        let multi = roots.len() > 1;
        let mut names = Vec::new();
        let mut files = Vec::new();
        let mut warnings = Vec::new();
        let mut seen = HashSet::new();
        for input in roots {
            let root = absolute_path(input.as_ref())?;
            names.push(root.display().to_string());
            let paths = match collect_candidates(&root) {
                Ok(paths) => paths,
                Err(e) if multi => {
                    warnings.push(format!("跳过归档位置 {}：{e}", root.display()));
                    continue;
                }
                Err(e) => return Err(e),
            };
            for path in paths {
                let file = if multi {
                    // 重叠目录和单独指定的同一文件只扫描一次；独立副本仍由 --dedup 处理。
                    let key = match path.canonicalize() {
                        Ok(key) => key,
                        Err(e) => {
                            warnings.push(format!("跳过 {}：{e}", path.display()));
                            continue;
                        }
                    };
                    if !seen.insert(key) {
                        continue;
                    }
                    path.display().to_string().replace('\\', "/")
                } else {
                    rel_display(&root, &path)
                };
                files.push((path, file));
            }
        }
        if files.is_empty() && !warnings.is_empty() {
            return Err(ArchiveError::Other(warnings.join("；")));
        }
        Ok(Self {
            root: names.join("；"),
            files,
            warnings,
        })
    }
}
