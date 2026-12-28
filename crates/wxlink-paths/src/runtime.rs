//! 各入口切换前先复制存量文件，旧版本仍可使用原目录。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn default_config() -> PathBuf {
    let exe = std::env::current_exe().ok();
    let dir = exe.as_deref().and_then(Path::parent);
    // 开发构建通常位于 target/{debug,release}，保留向上查找三层的旧约定。
    if let Some(dir) = dir {
        for parent in dir.ancestors().take(4) {
            let path = parent.join("bot-config.toml");
            if path.is_file() {
                return path;
            }
        }
    }
    let cwd = PathBuf::from("bot-config.toml");
    if cwd.is_file() {
        return cwd;
    }
    dir.map(|d| d.join("bot-config.toml")).unwrap_or(cwd)
}

pub fn select_config(args: &[String]) -> Result<PathBuf, String> {
    use crate::Selection;
    Ok(match Selection::parse(args)? {
        Selection::Legacy => default_config(),
        Selection::Config(file) => file,
        Selection::Runtime { mode, root } => RuntimePaths { mode, root }.activate()?.bot_config(),
    })
}

pub fn state_file(config: &Path, kind: &str, test_pipe: Option<&str>) -> PathBuf {
    use std::hash::{DefaultHasher, Hash, Hasher};
    if let Some(pipe) = test_pipe {
        let mut h = DefaultHasher::new();
        pipe.hash(&mut h);
        return std::env::temp_dir().join(format!("wxlink-{kind}-test-{:016x}.json", h.finish()));
    }
    let name = format!("bot-{kind}.json");
    if let Some(paths) = RuntimePaths::active().filter(|p| config == p.bot_config()) {
        return paths.data_dir().join(name);
    }
    config.with_file_name(name)
}

pub fn project_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(root) = exe
            .ancestors()
            .skip(1)
            .find(|p| p.join("profiles").is_dir())
        {
            return root.to_owned();
        }
    }
    PathBuf::from(".")
}

pub fn default_rate_limit_path() -> PathBuf {
    if let Ok(path) = std::env::var("WXLINK_RATE_LIMIT") {
        return path.into();
    }
    if let Some(active) = RuntimePaths::active() {
        return active.rate_limit();
    }
    // 未激活全局状态时仍按本次启动参数做纯路径解析，保证 ratelimit/doctor/Service 找到同一文件，
    // 不在不同数据根之间偷偷回退到仓库根的旧 rate-limit.toml。
    let args: Vec<String> = std::env::args().skip(1).collect();
    crate::plan_for_args(&args)
        .map(|plan| plan.rate_limit_path())
        .unwrap_or_else(|_| project_root().join("rate-limit.toml"))
}

/// 用户级共享状态目录：持久化配额与发送限流账本，跨标准/便携/自定义运行根共享（切 --data-dir 不能重置预算）。
/// `WXLINK_SHARED_STATE_DIR` 仅供测试隔离注入；正常运行目录参数不影响它。
pub fn shared_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WXLINK_SHARED_STATE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        return PathBuf::from(local).join("WxLink").join("shared-state");
    }
    std::env::temp_dir().join("wxlink-shared-state")
}

pub fn quota_file() -> PathBuf {
    shared_state_dir().join("wxlink-llm-quota.json")
}

pub fn rate_state_file() -> PathBuf {
    shared_state_dir().join("wxlink-ratelimit.json")
}

/// 旧版共享账本位置：升级期作为锁协调与镜像副本保留，便于新旧进程安全并存且不丢计数。
pub fn legacy_quota_file() -> PathBuf {
    std::env::temp_dir().join("wxlink-llm-quota.json")
}

pub fn legacy_rate_state_file() -> PathBuf {
    std::env::temp_dir().join("wxlink-ratelimit.json")
}

// 同一进程的配置热加载和后台状态写入必须始终使用启动时选定的目录。
static ACTIVE: OnceLock<RuntimePaths> = OnceLock::new();

#[derive(Debug)]
pub struct RuntimePaths {
    pub mode: &'static str,
    pub root: PathBuf,
}

impl RuntimePaths {
    pub fn activate(self) -> Result<&'static Self, String> {
        // 启动类入口（engine/GUI/bot 解析启动配置）允许首次运行自动初始化安全配置；
        // doctor 和 paths 预览走纯 PathPlan，不调用这里，仍保持零写入。
        crate::init_runtime_root(&self.root)?;
        ACTIVE
            .set(self)
            .map_err(|_| "运行目录已选定，切换前请重启")?;
        Ok(ACTIVE.get().unwrap())
    }

    pub fn active() -> Option<&'static Self> {
        ACTIVE.get()
    }

    pub fn bot_config(&self) -> PathBuf {
        Self::config_at(&self.root)
    }

    pub fn config_at(root: &Path) -> PathBuf {
        root.join("config/bot-config.toml")
    }

    pub fn rate_limit(&self) -> PathBuf {
        Self::rate_limit_at(&self.root)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn catalog_db(&self) -> PathBuf {
        self.root.join("catalog/catalog.sqlite")
    }

    pub fn vault_dir(&self) -> PathBuf {
        self.root.join("backups/wechat-db")
    }

    pub fn recall_db(&self) -> PathBuf {
        self.root.join("catalog/recalls.sqlite")
    }

    pub fn rate_limit_at(root: &Path) -> PathBuf {
        root.join("config/rate-limit.toml")
    }

    pub fn data_dir(&self) -> PathBuf {
        Self::data_at(&self.root)
    }

    pub fn data_at(root: &Path) -> PathBuf {
        root.join("data")
    }

    // 新目录不继承旧临时目录中的自动发送开关。
    pub fn bot_runtime_file() -> PathBuf {
        Self::active()
            .map_or_else(std::env::temp_dir, Self::data_dir)
            .join("wxlink-bot-runtime.json")
    }

    pub fn table_cache_file() -> PathBuf {
        Self::active()
            .map_or_else(std::env::temp_dir, |p| p.root.join("cache"))
            .join("wxlink-tables.json")
    }

    pub fn resolve(explicit: Option<&Path>) -> Result<Self, String> {
        let (mode, root) = crate::resolve(explicit)?;
        Ok(Self { mode, root })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_directory_resolves_relative_to_caller() {
        let paths = RuntimePaths::resolve(Some(Path::new("我的数据"))).unwrap();
        assert_eq!(
            paths.root,
            std::env::current_dir().unwrap().join("我的数据")
        );
        assert_eq!(paths.mode, "custom");
        assert!(RuntimePaths::resolve(Some(Path::new(""))).is_err());
    }
}
