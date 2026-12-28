//! 只处理显式指定的旧目录，同名文件必须由用户先选定来源。
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, MigrationError>;

#[derive(Debug)]
pub enum MigrationError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Other(String),
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "文件操作失败 {}：{source}", path.display()),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for MigrationError {}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> MigrationError + '_ {
    |source| MigrationError::Io {
        path: path.into(),
        source,
    }
}

fn regular(path: &Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(io_error(path))?;
    let valid = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !valid || crate::is_link(&meta) {
        let kind = if directory { "目录" } else { "文件" };
        return Err(MigrationError::Other(format!(
            "请提供普通{kind}：{}",
            path.display()
        )));
    }
    Ok(())
}

fn identical(original: &Path, copy: &Path) -> Result<bool> {
    let mut left = fs::File::open(original).map_err(io_error(original))?;
    let mut right = fs::File::open(copy).map_err(io_error(copy))?;
    let mut remaining = left.metadata().map_err(io_error(original))?.len();
    if remaining != right.metadata().map_err(io_error(copy))?.len() {
        return Ok(false);
    }
    let mut a = [0; 16384];
    let mut b = [0; 16384];
    while remaining != 0 {
        let n = remaining.min(a.len() as u64) as usize;
        left.read_exact(&mut a[..n]).map_err(io_error(original))?;
        right.read_exact(&mut b[..n]).map_err(io_error(copy))?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    Ok(true)
}

pub struct Migration {
    target: PathBuf,
    files: BTreeMap<PathBuf, PathBuf>,
}

impl Migration {
    pub fn plan(source: &Path, target: &Path) -> Result<Self> {
        Self::plan_many(&[source], target)
    }

    pub fn plan_many(sources: &[&Path], target: &Path) -> Result<Self> {
        if target.try_exists().map_err(io_error(target))? {
            return Err(MigrationError::Other(format!(
                "目标已存在，请指定新目录：{}",
                target.display()
            )));
        }
        Self::collect(sources, target)
    }

    /// 复核只比较来源中列出的文件，允许目标中有后续生成的缓存。
    pub fn verify(sources: &[&Path], target: &Path) -> Result<usize> {
        let plan = Self::collect(sources, target)?;
        plan.verify_at(target)?;
        Ok(plan.files.len())
    }

    fn verify_at(&self, target: &Path) -> Result<()> {
        regular(target, true)?;
        for dir in ["config", "data"] {
            regular(&target.join(dir), true)?;
        }
        for (original, relative) in self.entries() {
            let copy = target.join(relative);
            regular(original, false)?;
            regular(&copy, false)?;
            if !identical(original, &copy)? {
                return Err(MigrationError::Other(format!(
                    "迁移文件内容不一致：{}，请停止写入后核对新旧副本",
                    relative.display()
                )));
            }
        }
        Ok(())
    }

    fn collect(sources: &[&Path], target: &Path) -> Result<Self> {
        let mut plan = Self {
            target: target.into(),
            files: BTreeMap::new(),
        };
        for source in sources {
            plan.add_source(source)?;
        }
        if sources.is_empty() {
            return Err(MigrationError::Other("请指定旧目录".into()));
        }
        Ok(plan)
    }

    fn add_source(&mut self, source: &Path) -> Result<()> {
        let previous = self.files.len();
        regular(source, true)?;
        for entry in fs::read_dir(source).map_err(io_error(source))? {
            let entry = entry.map_err(io_error(source))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let folder = match name {
                "bot-config.toml" | "rate-limit.toml" => "config",
                "bot-drafts.json" | "bot-state.json" => "data",
                _ if name
                    .strip_prefix("bot-config.toml.bak-")
                    .is_some_and(|s| s.parse::<u64>().is_ok()) =>
                {
                    "config"
                }
                _ => continue,
            };
            regular(&entry.path(), false)?;
            let relative = Path::new(folder).join(name);
            if let Some(other) = self.files.insert(relative.clone(), entry.path()) {
                return Err(MigrationError::Other(format!(
                    "迁移冲突：{} 和 {} 都将写入 {}，请只保留一个来源",
                    other.display(),
                    entry.path().display(),
                    relative.display()
                )));
            }
        }
        if self.files.len() == previous {
            return Err(MigrationError::Other(format!(
                "未找到可迁移文件：{}",
                source.display()
            )));
        }
        Ok(())
    }

    pub fn entries(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.files
            .iter()
            .map(|(relative, source)| (source.as_path(), relative.as_path()))
    }

    pub fn copy(self) -> Result<()> {
        // 在目标同级暂存，保证最终改名不跨卷。只清理本次成功创建的目录。
        let mut name = self
            .target
            .file_name()
            .ok_or_else(|| MigrationError::Other("请指定新目录名".into()))?
            .to_owned();
        name.push(format!(".migrating-{}", std::process::id()));
        let stage = self.target.with_file_name(name);
        fs::create_dir(&stage).map_err(io_error(&stage))?;
        if let Err(err) = self.populate(&stage) {
            if let Err(cleanup) = fs::remove_dir_all(&stage) {
                return Err(MigrationError::Other(format!(
                    "{err}；清理 {} 失败：{cleanup}",
                    stage.display()
                )));
            }
            return Err(err);
        }
        Ok(())
    }

    fn populate(&self, stage: &Path) -> Result<()> {
        for dir in ["config", "data"] {
            let path = stage.join(dir);
            fs::create_dir(&path).map_err(io_error(&path))?;
        }
        for (original, relative) in self.entries() {
            fs::copy(original, stage.join(relative)).map_err(|e| {
                MigrationError::Other(format!("复制 {} 失败：{e}", original.display()))
            })?;
        }
        self.verify_at(stage)?;
        if self.target.try_exists().map_err(io_error(&self.target))? {
            return Err(MigrationError::Other(format!(
                "复制期间目标目录已出现，停止迁移：{}",
                self.target.display()
            )));
        }
        fs::rename(stage, &self.target).map_err(io_error(&self.target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_checks_last_partial_block_and_ignores_unrelated_files() {
        let dir = std::env::temp_dir().join(format!("wxlink-verify-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("new");
        let mut bytes = vec![1; 32769];
        fs::write(dir.join("bot-state.json"), &bytes).unwrap();
        Migration::plan(&dir, &target).unwrap().copy().unwrap();
        fs::write(target.join("data/extra"), b"keep").unwrap();
        assert_eq!(Migration::verify(&[&dir], &target).unwrap(), 1);
        let file = target.join("data/bot-state.json");
        bytes[32768] = 2;
        fs::write(&file, &bytes).unwrap();
        assert!(Migration::verify(&[&dir], &target).is_err());
        fs::write(&file, &bytes[..32768]).unwrap();
        assert!(Migration::verify(&[&dir], &target).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_created_after_preview_survives_rollback() {
        let dir = std::env::temp_dir().join(format!("wxlink-race-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("new");
        fs::write(dir.join("bot-state.json"), b"{}").unwrap();
        let plan = Migration::plan(&dir, &target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(plan.copy().is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_copy_and_conflict_preserve_originals() {
        let dir = std::env::temp_dir().join(format!("旧目录 {}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("新目录");
        let expected = [
            "config/bot-config.toml",
            "config/bot-config.toml.bak-100",
            "config/rate-limit.toml",
            "data/bot-drafts.json",
            "data/bot-state.json",
        ];
        for path in expected {
            fs::write(dir.join(Path::new(path).file_name().unwrap()), path).unwrap();
        }
        fs::write(dir.join("bot-config.toml.bak-invalid"), []).unwrap();
        fs::write(dir.join("chat.db"), []).unwrap();
        let plan = Migration::plan(&dir, &target).unwrap();
        assert_eq!(
            plan.entries().map(|(_, dest)| dest).collect::<Vec<_>>(),
            expected.map(PathBuf::from)
        );
        assert!(!target.exists());
        plan.copy().unwrap();
        assert!(Migration::plan(&dir, &target).is_err());
        for path in expected {
            let src = dir.join(Path::new(path).file_name().unwrap());
            assert_eq!(fs::read(src).unwrap(), path.as_bytes());
            assert_eq!(fs::read(target.join(path)).unwrap(), path.as_bytes());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn multiple_directories_must_have_distinct_destinations() {
        let dir = std::env::temp_dir().join(format!("sources-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let second = dir.join("second");
        fs::create_dir(&second).unwrap();
        let target = dir.join("target");
        fs::write(dir.join("bot-config.toml"), b"first").unwrap();
        fs::write(second.join("rate-limit.toml"), b"second").unwrap();
        let duplicate = second.join("bot-config.toml");
        fs::write(&duplicate, b"duplicate").unwrap();
        for sources in [
            [dir.as_path(), second.as_path()],
            [second.as_path(), dir.as_path()],
        ] {
            let Err(e) = Migration::plan_many(&sources, &target) else {
                panic!("不能覆盖同名文件")
            };
            assert!(e.to_string().contains("迁移冲突"));
            assert!(!target.exists());
        }
        fs::remove_file(duplicate).unwrap();
        Migration::plan_many(&[&dir, &second], &target)
            .unwrap()
            .copy()
            .unwrap();
        assert_eq!(
            fs::read(target.join("config/bot-config.toml")).unwrap(),
            b"first"
        );
        assert_eq!(
            fs::read(target.join("config/rate-limit.toml")).unwrap(),
            b"second"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_second_file_rolls_back_staged_copy() {
        let dir = std::env::temp_dir().join(format!("rollback-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("new");
        let first = dir.join("bot-config.toml");
        let second = dir.join("bot-state.json");
        fs::write(&first, b"original").unwrap();
        fs::write(&second, b"{}").unwrap();
        let plan = Migration::plan(&dir, &target).unwrap();
        fs::remove_file(second).unwrap();
        assert!(plan.copy().is_err());
        assert_eq!(fs::read(&first).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
