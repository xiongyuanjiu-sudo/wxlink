//! GUI 和服务端共享路径选择，不引入业务库，也不激活进程状态。
use std::path::{Path, PathBuf};

pub mod access;
pub mod migration;
mod runtime;
pub use runtime::{
    default_config, default_rate_limit_path, legacy_quota_file, legacy_rate_state_file,
    project_root, quota_file, rate_state_file, select_config, shared_state_dir, state_file,
    RuntimePaths,
};

/// 环境变量指定的统一数据根；显式 `--data-dir` 参数优先于它。
pub const DATA_DIR_ENV: &str = "WXLINK_DATA_DIR";

/// 首次初始化时写入的安全配置：宿主能正常读取，bot 因 targets/allow 为空不会被启动。
pub const DEFAULT_BOT_CONFIG_TOML: &str = "\
# WxLink 初始配置：默认只提供运行路径与基础界面能力，自动回复未开启。
# targets / allow 留空时 bot 拒绝启动；resident 默认关闭，不驻留注入模块。
# 需要自动回复时请填写真实目标与白名单并通过配置校验后再开启。
targets = []
allow = []
draft_mode = true
resident = false
";

pub fn is_link(meta: &std::fs::Metadata) -> bool {
    // Windows 的目录联接点也会把访问引到所选目录之外。
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Selection {
    #[default]
    Legacy,
    Config(PathBuf),
    Runtime {
        mode: &'static str,
        root: PathBuf,
    },
}

impl Selection {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        // 先校验取值完整性再决定优先级，避免 --config 提前返回掩盖后面的残缺 --data-dir。
        let config = option_value(args, "--config")?;
        let dir = option_value(args, "--data-dir")?;
        if let Some(file) = config {
            return Ok(Self::Config(PathBuf::from(file)));
        }
        if let Some(dir) = dir {
            let (mode, root) = resolve(Some(Path::new(&dir)))?;
            return Ok(Self::Runtime { mode, root });
        }
        if args.iter().any(|a| a == "--legacy-paths") {
            return Ok(Self::Legacy);
        }
        // 默认与 --use-runtime 一样走标准或便携运行目录；旧目录查找只在显式 --legacy-paths 下启用。
        let (mode, root) = resolve(None)?;
        Ok(Self::Runtime { mode, root })
    }
}

fn option_value(args: &[String], flag: &str) -> Result<Option<String>, String> {
    let Some(i) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    args.get(i + 1)
        .filter(|s| !s.is_empty() && !s.starts_with("--"))
        .map(|s| Some(s.clone()))
        .ok_or_else(|| format!("{flag} 缺少路径"))
}

/// 只读的路径方案。`plan_for_args` 不建目录、不写配置、不修改全局 OnceLock。
#[derive(Debug, Clone)]
pub struct PathPlan {
    pub selection: Selection,
    /// Catalog、备份仓库、撤回库等个人数据共享的根。
    pub data_root: PathBuf,
    pub config: PathBuf,
    /// Runtime 模式对应的根；Config / Legacy 模式为 None（状态沿用配置相邻目录）。
    pub runtime_root: Option<PathBuf>,
}

impl PathPlan {
    pub fn state_path(&self, kind: &str, test_pipe: Option<&str>) -> PathBuf {
        if let Some(pipe) = test_pipe {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut h = DefaultHasher::new();
            pipe.hash(&mut h);
            return std::env::temp_dir()
                .join(format!("wxlink-{kind}-test-{:016x}.json", h.finish()));
        }
        let name = format!("bot-{kind}.json");
        match &self.runtime_root {
            Some(root) => root.join("data").join(name),
            None => self.config.with_file_name(name),
        }
    }

    pub fn bot_runtime_path(&self) -> PathBuf {
        match &self.runtime_root {
            Some(root) => root.join("data/wxlink-bot-runtime.json"),
            None => std::env::temp_dir().join("wxlink-bot-runtime.json"),
        }
    }

    pub fn table_cache_path(&self) -> PathBuf {
        match &self.runtime_root {
            Some(root) => root.join("cache/wxlink-tables.json"),
            None => std::env::temp_dir().join("wxlink-tables.json"),
        }
    }

    pub fn rate_limit_path(&self) -> PathBuf {
        if let Ok(path) = std::env::var("WXLINK_RATE_LIMIT") {
            return PathBuf::from(path);
        }
        match &self.runtime_root {
            Some(root) => root.join("config/rate-limit.toml"),
            None => project_root().join("rate-limit.toml"),
        }
    }

    pub fn catalog_db(&self) -> PathBuf {
        self.data_root.join("catalog/catalog.sqlite")
    }

    pub fn vault_dir(&self) -> PathBuf {
        self.data_root.join("backups/wechat-db")
    }

    pub fn recall_db(&self) -> PathBuf {
        self.data_root.join("catalog/recalls.sqlite")
    }
}

pub fn plan_for_args(args: &[String]) -> Result<PathPlan, String> {
    let selection = Selection::parse(args)?;
    let (config, runtime_root) = match &selection {
        Selection::Legacy => (default_config(), None),
        Selection::Config(file) => (file.clone(), None),
        Selection::Runtime { mode, root } => (
            RuntimePaths {
                mode,
                root: root.clone(),
            }
            .bot_config(),
            Some(root.clone()),
        ),
    };
    let data_root = match option_value(args, "--data-dir")? {
        Some(dir) => {
            std::path::absolute(PathBuf::from(dir)).map_err(|e| format!("无法解析数据目录：{e}"))?
        }
        None => match &runtime_root {
            Some(root) => root.clone(),
            None => resolve(None)?.1,
        },
    };
    Ok(PathPlan {
        selection,
        data_root,
        config,
        runtime_root,
    })
}

pub fn check_runtime(root: &Path) -> Result<(), String> {
    if !root.join("config/bot-config.toml").is_file() || !root.join("data").is_dir() {
        return Err(format!(
            "{} 缺少 config/bot-config.toml 或 data 目录；可先运行 `wxlink init --data-dir {}` 初始化，或直接启动 GUI 自动初始化安全配置",
            root.display(),
            root.display()
        ));
    }
    Ok(())
}

fn ensure_plain_dir(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() || is_link(&meta) {
                return Err(format!(
                    "目录路径必须是普通目录（不能是文件或链接）：{}",
                    path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)
                .map_err(|e| format!("创建目录 {} 失败：{e}", path.display()))?;
        }
        Err(e) => return Err(format!("检查目录 {} 失败：{e}", path.display())),
    }
    Ok(())
}

/// 幂等初始化运行目录。已有配置一个字节都不改；返回是否新建了默认配置。
///
/// 只用 `create_new(true)` 创建配置文件，两个进程同时首次启动时也不会互相覆盖。
pub fn init_runtime_root(root: &Path) -> Result<bool, String> {
    // 运行根目录存放配置（可能含 API Key）、草稿/心情账本与明文库缓存快照：目录统一收紧为当前用户私有 ACL，
    // 子文件/子目录靠目录上的 OICI 继承标志自动继承私有 DACL（重解析点在 ensure_private_dir_all 内被拒绝）。
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let cache_dir = root.join("cache");
    for dir in [root, &config_dir, &data_dir, &cache_dir] {
        ensure_plain_dir(dir)?;
        wxlink_common::win_acl::ensure_private_dir_all(dir)
            .map_err(|e| format!("设置目录私有权限失败（{}）：{e}", dir.display()))?;
    }
    let config = config_dir.join("bot-config.toml");
    let created = match std::fs::symlink_metadata(&config) {
        Ok(meta) => {
            if !meta.is_file() || is_link(&meta) {
                return Err(format!(
                    "配置文件必须是普通文件（不能是目录或链接）：{}",
                    config.display()
                ));
            }
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&config)
            {
                Ok(mut file) => {
                    file.write_all(DEFAULT_BOT_CONFIG_TOML.as_bytes())
                        .and_then(|_| file.sync_all())
                        .map_err(|e| format!("写入初始配置 {} 失败：{e}", config.display()))?;
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::metadata(&config)
                        .map_err(|e| format!("核对并发创建的配置失败：{e}"))?;
                    if !meta.is_file() {
                        return Err(format!("配置路径不是普通文件：{}", config.display()));
                    }
                    false
                }
                Err(e) => return Err(format!("创建初始配置 {} 失败：{e}", config.display())),
            }
        }
        Err(e) => return Err(format!("检查初始配置 {} 失败：{e}", config.display())),
    };
    wxlink_common::win_acl::restrict_private_dacl(&config)
        .map_err(|e| format!("设置配置文件私有权限失败（{}）：{e}", config.display()))?;
    Ok(created)
}

pub fn resolve(explicit: Option<&Path>) -> Result<(&'static str, PathBuf), String> {
    if let Some(path) = explicit {
        if path.as_os_str().is_empty() {
            return Err("--data-dir 需要非空目录".into());
        }
        let root = std::path::absolute(path)
            .map_err(|e| format!("无法解析目录 {}：{e}", path.display()))?;
        return Ok(("custom", root));
    }
    if let Some(env_dir) = std::env::var_os(DATA_DIR_ENV).filter(|v| !v.is_empty()) {
        let root = std::path::absolute(PathBuf::from(env_dir))
            .map_err(|e| format!("无法解析 {DATA_DIR_ENV}：{e}"))?;
        return Ok(("custom", root));
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法确定程序位置：{e}"))?;
    default_for(&exe, std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
}

fn default_for(exe: &Path, local: Option<PathBuf>) -> Result<(&'static str, PathBuf), String> {
    let flag = exe.with_file_name("portable.flag");
    match flag.metadata() {
        Ok(meta) if meta.is_file() => return Ok(("portable", exe.with_file_name("runtime"))),
        Ok(_) => return Err(format!("{} 必须是文件", flag.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(format!("无法检查 {}：{e}", flag.display())),
    }
    let local = local
        .filter(|p| p.is_absolute())
        .ok_or("LOCALAPPDATA 未指定绝对路径，请使用 --data-dir")?;
    Ok(("standard", local.join("WxLink")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn init_runtime_root_applies_private_acl_idempotently_without_touching_config_bytes() {
        let root = std::env::temp_dir().join(format!(
            "wxlink-paths-acl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        assert!(init_runtime_root(&root).unwrap());
        let cfg = root.join("config").join("bot-config.toml");
        let before = std::fs::read(&cfg).unwrap();
        assert!(!init_runtime_root(&root).unwrap(), "第二次幂等返回未新建");
        assert_eq!(std::fs::read(&cfg).unwrap(), before, "已有配置字节不变");
        assert!(
            init_runtime_root(&root).is_ok(),
            "重复收紧私有 ACL 幂等成功"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn portable_marker_is_beside_executable_and_preview_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("WxLink 目录 {}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("wxlink.exe");
        let local = dir.join("Local");
        let standard = default_for(&exe, Some(local.clone())).unwrap();
        assert_eq!(standard.1, local.join("WxLink"));
        assert!(default_for(&exe, None).is_err());
        let flag = dir.join("portable.flag");
        fs::write(&flag, []).unwrap();
        let portable = default_for(&exe, Some(local)).unwrap();
        assert_eq!(portable.1, dir.join("runtime"));
        assert!(!portable.1.exists());
        assert!(!standard.1.exists());
        fs::remove_file(flag).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn selection_defaults_to_runtime_and_keeps_explicit_legacy_and_config_rules() {
        let root = std::env::temp_dir().join(format!("wxlink-select-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let local = root.join("Local");
        fs::create_dir_all(&local).unwrap();
        let args = vec![
            "--data-dir".to_string(),
            root.join("D盘数据").display().to_string(),
        ];
        assert!(matches!(
            Selection::parse(&args).unwrap(),
            Selection::Runtime { .. }
        ));
        let plan = plan_for_args(&args).unwrap();
        assert_eq!(plan.data_root, root.join("D盘数据"));
        assert_eq!(
            plan.catalog_db(),
            plan.data_root.join("catalog/catalog.sqlite")
        );
        assert_eq!(plan.vault_dir(), plan.data_root.join("backups/wechat-db"));

        let legacy = plan_for_args(&["--legacy-paths".into()]).unwrap();
        assert_eq!(legacy.selection, Selection::Legacy);
        let config = plan_for_args(&[
            "--config".into(),
            "custom.toml".into(),
            "--data-dir".into(),
            root.join("data").display().to_string(),
        ])
        .unwrap();
        assert_eq!(config.config, PathBuf::from("custom.toml"));
        assert_eq!(
            config.state_path("state", None),
            PathBuf::from("bot-state.json")
        );
        assert_eq!(config.data_root, root.join("data"));
        assert!(plan_for_args(&["--config".into(), "a.toml".into(), "--data-dir".into()]).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn init_runtime_root_is_idempotent_and_never_overwrites_existing_config() {
        let root = std::env::temp_dir().join(format!("wxlink-init-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        assert!(init_runtime_root(&root).unwrap());
        let config = root.join("config/bot-config.toml");
        assert!(config.is_file());
        assert!(root.join("data").is_dir());
        assert!(root.join("cache").is_dir());
        assert!(check_runtime(&root).is_ok());

        fs::write(&config, b"# user-edited-config\n").unwrap();
        assert!(!init_runtime_root(&root).unwrap());
        assert_eq!(fs::read(&config).unwrap(), b"# user-edited-config\n");
        fs::remove_dir_all(root).unwrap();
    }
}
