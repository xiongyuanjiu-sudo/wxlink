//! 独立 bot 和 engine 共用的启动配置路径解析（纯路径解析，不读写心情全局状态或账本文件）。
//! 心情账本路径由调用方按需用 `mood_state_path(&config)` 计算并交给实例化 `MoodStore`。
use std::path::{Path, PathBuf};
pub(crate) use wxlink_paths::state_file;

pub fn startup_config(args: &[String]) -> Result<PathBuf, String> {
    wxlink_paths::select_config(args)
}

pub(crate) fn mood_path(config: &Path) -> PathBuf {
    state_file(
        config,
        "state",
        std::env::var("WXLINK_TEST_PIPE").ok().as_deref(),
    )
}

/// 计算 `MoodStore`（`bot-state.json`）的落盘路径（纯函数，不修改任何全局路径状态）。
/// engine 与独立 bot 用它给实例化 `MoodStore::open` 传路径，保证与旧状态文件位置一致。
pub fn mood_state_path(config: &Path) -> PathBuf {
    mood_path(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pipes_isolate_both_files_by_pipe_and_kind() {
        let cfg = Path::new("old/bot-config.toml");
        let state = state_file(cfg, "state", Some("one"));
        assert!(state.starts_with(std::env::temp_dir()));
        assert_ne!(state, state_file(cfg, "state", Some("two")));
        assert_ne!(state, state_file(cfg, "drafts", Some("one")));
    }

    #[test]
    fn mood_state_path_matches_draft_sibling_and_bot_state_filename() {
        // 直接测纯函数 state_file 并显式传 test_pipe，不依赖进程全局 WXLINK_TEST_PIPE 是否设置
        // （build.bat test 现在会设置非空测试管道，断言不能因外部环境变量不同而随机失败）。
        let cfg = Path::new("some/dir/bot-config.toml");
        let normal = state_file(cfg, "state", None);
        assert_eq!(
            normal.file_name().and_then(|s| s.to_str()),
            Some("bot-state.json")
        );
        assert_eq!(
            normal.parent(),
            state_file(cfg, "drafts", None).parent(),
            "心情账本与草稿队列应位于同一数据目录规则下"
        );

        let test_pipe = r"\\.\pipe\wxlink-test-mood-state-unit";
        let isolated = state_file(cfg, "state", Some(test_pipe));
        assert!(isolated.starts_with(std::env::temp_dir()));
        assert_ne!(isolated, normal);
        assert_ne!(
            isolated,
            state_file(cfg, "state", Some(r"\\.\pipe\wxlink-test-mood-state-other"))
        );
        let name = isolated.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert!(
            name.starts_with("wxlink-state-test-") && name.ends_with(".json"),
            "测试管道下心情账本应按管道哈希隔离命名: {name}"
        );
    }

    #[test]
    fn missing_path_never_selects_another_config() {
        for flag in ["--config", "--data-dir"] {
            assert!(startup_config(&[flag.into()]).is_err());
            assert!(startup_config(&[flag.into(), "--use-runtime".into()]).is_err());
        }
    }
}
