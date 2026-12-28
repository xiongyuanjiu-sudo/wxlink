//! 测试进程只初始化路径，不启动 bot 或 engine。每种启动方式独享进程级状态。
use std::{env, fs, path::PathBuf, process::Command};
use wxlink_bot::{draft, mood, paths::startup_config};
use wxlink_core::runtime::migration::Migration;
use wxlink_core::runtime::RuntimePaths;
use wxlink_core::service::default_rate_limit_path;
use wxlink_core::watch::TableCache;

#[test]
fn startup_paths() {
    if env::current_exe().unwrap().file_name().unwrap() == "paths-test.exe" {
        check_paths(&env::var("WXLINK_PATH_TEST_CASE").unwrap());
        return;
    }
    let root = env::temp_dir().join(format!("wxlink-paths-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let exe = root.join("paths-test.exe");
    fs::copy(env::current_exe().unwrap(), &exe).unwrap();
    for case in [
        "legacy",
        "explicit",
        "standard",
        "portable",
        "custom",
        "default_runtime",
        "override",
        "auto_init",
    ] {
        // portable.flag 放在共享 bin 下，上一用例留下的标记必须清掉，避免污染后续无参解析。
        let _ = fs::remove_file(root.join("portable.flag"));
        let work = root.join(case);
        fs::create_dir(&work).unwrap();
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&work)
            .env("TEMP", &work)
            .env("TMP", &work)
            .env("WXLINK_PATH_TEST_CASE", case)
            .env("LOCALAPPDATA", &work)
            .env_remove("WXLINK_TEST_PIPE")
            .env_remove("WXLINK_RATE_LIMIT")
            .args(["--exact", "startup_paths"]);
        if case == "override" {
            cmd.env("WXLINK_RATE_LIMIT", work.join("override.toml"));
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{case}: {output:?}");
    }
    fs::remove_dir_all(root).unwrap();
}

fn check_paths(case: &str) {
    let work = env::current_dir().unwrap();
    let bin = work.parent().unwrap();
    let legacy = bin.join("bot-config.toml");
    fs::write(&legacy, b"# legacy").unwrap();
    if case == "auto_init" {
        // 显式 --data-dir 指向全新空目录时，启动路径解析自动初始化安全配置，不生成任何可发消息配置。
        let args = vec!["--data-dir".into(), "missing".into()];
        let selected = startup_config(&args).unwrap();
        let root = work.join("missing");
        assert_eq!(selected, root.join("config/bot-config.toml"));
        assert!(root.join("data").is_dir());
        assert!(wxlink_assistant::BotConfig::load(&selected).is_err());
        assert!(wxlink_assistant::BotConfig::load_host(&selected).is_ok());
        return;
    }
    let (args, config, data) = match case {
        "legacy" => (vec!["--legacy-paths"], legacy, bin.to_owned()),
        "explicit" => (
            vec!["--config", "custom/other.toml", "--data-dir", "missing"],
            PathBuf::from("custom/other.toml"),
            PathBuf::from("custom"),
        ),
        _ => {
            let (args, root) = match case {
                "standard" | "default_runtime" => {
                    let args = if case == "default_runtime" {
                        Vec::<&str>::new()
                    } else {
                        vec!["--use-runtime"]
                    };
                    (args, work.join("WxLink"))
                }
                "portable" => {
                    fs::write(bin.join("portable.flag"), []).unwrap();
                    (vec!["--use-runtime"], bin.join("runtime"))
                }
                _ => (vec!["--data-dir", "新 目录"], work.join("新 目录")),
            };
            let config = root.join("config/bot-config.toml");
            let data = root.join("data");
            let old = work.join("旧目录");
            fs::create_dir(&old).unwrap();
            fs::write(old.join("bot-config.toml"), b"# synthetic").unwrap();
            fs::write(old.join("rate-limit.toml"), b"# synthetic").unwrap();
            fs::write(old.join("wxlink-bot-runtime.json"), br#"{"live":true}"#).unwrap();
            let mut book = mood::MoodBook::default();
            book.set_mood("demo", 61);
            fs::write(
                old.join("bot-state.json"),
                serde_json::to_vec(&book).unwrap(),
            )
            .unwrap();
            Migration::plan(&old, &root).unwrap().copy().unwrap();
            (args, config, data)
        }
    };
    let args: Vec<_> = args.into_iter().map(String::from).collect();
    let selected = startup_config(&args).unwrap();
    assert_eq!(selected, config);
    assert_eq!(
        wxlink_bot::paths::mood_state_path(&selected),
        data.join("bot-state.json")
    );
    assert_eq!(draft::default_path(&selected), data.join("bot-drafts.json"));
    if matches!(case, "legacy" | "explicit") {
        assert_eq!(
            RuntimePaths::bot_runtime_file(),
            env::temp_dir().join("wxlink-bot-runtime.json")
        );
        assert_eq!(
            RuntimePaths::table_cache_file(),
            env::temp_dir().join("wxlink-tables.json")
        );
    } else {
        assert_eq!(
            RuntimePaths::bot_runtime_file(),
            data.join("wxlink-bot-runtime.json")
        );
        assert!(!RuntimePaths::bot_runtime_file().exists());
        let cache = data.parent().unwrap().join("cache");
        assert!(TableCache::load().is_none());
        assert!(cache.is_dir());
        assert!(!cache.join("wxlink-tables.json").exists());
        TableCache {
            weixin_version: "fixture".into(),
            tables: vec![],
        }
        .save();
        assert!(cache.join("wxlink-tables.json").is_file());
        assert_eq!(TableCache::load().unwrap().weixin_version, "fixture");
        let mut store = wxlink_assistant::mood_store::MoodStore::open(
            wxlink_bot::paths::mood_state_path(&selected),
        );
        assert_eq!(store.get("demo").mood, 61);
        store.set_mood("demo", 75).expect("写实例心情账本成功");
        for (dir, expected) in [(data, 75), (work.join("旧目录"), 61)] {
            let book: mood::MoodBook =
                serde_json::from_slice(&fs::read(dir.join("bot-state.json")).unwrap()).unwrap();
            assert_eq!(book.get("demo").unwrap().mood, expected);
        }
    }
    if case == "override" {
        assert_eq!(default_rate_limit_path(), work.join("override.toml"));
    } else if !matches!(case, "legacy" | "explicit") {
        assert_eq!(
            default_rate_limit_path(),
            config.with_file_name("rate-limit.toml")
        );
    }
}
