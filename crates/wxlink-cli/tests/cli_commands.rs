//! 子进程级 CLI 契约：catalog / archive / dbbackup / doctor / paths / init / migrate / help。
//! 同时覆盖默认 host 构建和 `--no-default-features` 纯离线构建；每个用例用独立临时目录，互不共享状态。

use serde_json::Value;
use std::collections::HashMap;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use wxlink_common::time::{format_unix_ts, parse_time_spec};
use wxlink_formats::ExportBundleMeta;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("wxlink-cli-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wxlink"));
    cmd.current_dir(root)
        .env("LOCALAPPDATA", root.join("LocalAppData"))
        .env("WXLINK_SHARED_STATE_DIR", root.join("shared-state"))
        .env(
            "WXLINK_ACCESS_POLICY",
            root.join("isolated-access-policy.toml"),
        )
        .env(
            "WXLINK_ACCESS_AUDIT",
            root.join("isolated-access-audit.jsonl"),
        )
        .env("TEMP", root)
        .env("TMP", root)
        .env_remove("WXLINK_TEST_PIPE")
        .env_remove("WXLINK_RATE_LIMIT")
        .env_remove("WXLINK_DATA_DIR")
        .env_remove("WXLINK_CATALOG_DB")
        .env_remove("WXLINK_CATALOG_VAULT")
        .env_remove("WXLINK_VAULT")
        .env_remove("WXLINK_RECALL_ARCHIVE");
    cmd
}

fn run_cli(root: &Path, args: &[&str]) -> Output {
    cli_cmd(root).args(args).output().unwrap()
}

fn json_stdout(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

fn doctor_map(report: &Value) -> HashMap<String, String> {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["id"].as_str().unwrap().to_owned(),
                c["detail"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
#[cfg(not(feature = "host"))]
fn offline_binary_rejects_host_commands() {
    let tmp = TempDir::new("offline-host");
    // 覆盖全部不进入离线 match 白名单的宿主一级命令，防止误接线到 live/host 处理函数。
    for command in [
        "status",
        "engine",
        "discover",
        "send",
        "scan",
        "adapt",
        "modules",
        "resident",
        "recall-guard",
        "types",
        "ratelimit",
        "sessions",
        "key",
        "decrypt",
        "uia",
        "backup",
        "pull",
        "tables",
        "export",
        "selftest",
        "read",
        "watch",
        "sql",
        "export-chat",
        "install",
        "defender",
        "checksums",
        "drafts",
        "doctor",
    ] {
        let output = run_cli(tmp.path(), &[command]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{command} 应在离线版以 exit 2 拒绝"
        );
        assert!(String::from_utf8(output.stderr).unwrap().contains("离线版"));
    }
    // dbbackup 一级命令在离线版有纯文件实现，但 run/schedule 属于宿主调度，必须非零拒绝。
    for sub in ["run", "schedule"] {
        let output = run_cli(tmp.path(), &["dbbackup", sub]);
        assert!(
            output.status.code().is_some_and(|c| c != 0),
            "dbbackup {sub} 离线版必须非零退出"
        );
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("纯离线模式"));
    }
}

#[test]
fn timeline_selects_whole_local_day_without_keyword() {
    let tmp = TempDir::new("timeline");
    let dir = tmp.path();
    let start = parse_time_spec("2024-02-29").unwrap();
    let messages: Vec<_> = [-1, 0, 86399, 86400].into_iter().map(|offset| {
        let ts = start + offset;
        serde_json::json!({"shard":"demo","local_id":offset.to_string(),"sort_seq":ts,"create_time":ts,
            "time_text":format_unix_ts(ts),"local_type":49,"kind":"file","is_self":false,"sender_id":"1",
            "sender_wxid":"demo","sender_display":"甲","text":"周报",
            "media":{"status":"not_downloaded","rel_path":"","mime":"","size":0}})
    }).collect();
    let bundle = serde_json::json!({"schema_version":2,"meta":ExportBundleMeta::default(),"messages":messages});
    fs::write(dir.join("demo.json"), serde_json::to_vec(&bundle).unwrap()).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_wxlink"))
            .current_dir(dir)
            .env(
                "WXLINK_ACCESS_POLICY",
                dir.join("timeline-access-policy.toml"),
            )
            .env(
                "WXLINK_ACCESS_AUDIT",
                dir.join("timeline-access-audit.jsonl"),
            )
            .arg("archive")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&[
        "timeline",
        ".",
        "--day",
        "2024-02-29",
        "--media-status",
        "not_downloaded",
        "--json",
    ]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_matches"], 2);
    assert_eq!(report["hits"][0]["local_id"], "0");
    assert_eq!(report["hits"][1]["local_id"], "86399");
    let search = run(&["search", ".", "周报", "--day", "2024-02-29", "--json"]);
    assert_eq!(json_stdout(&search)["hits"][0]["local_id"], "86399");
    assert!(!run(&["timeline", ".", "--day", "2025-02-29"])
        .status
        .success());
    assert!(
        !run(&["timeline", ".", "--day", "2024-02-29", "--before", "1"])
            .status
            .success()
    );
    assert!(!run(&["search", "."]).status.success());
    let backup = dir.join("移动 备份");
    fs::create_dir(&backup).unwrap();
    let mut later = bundle.clone();
    later["messages"][3]["create_time"] = (start + 86401).into();
    fs::write(
        backup.join("demo.json"),
        serde_json::to_vec(&later).unwrap(),
    )
    .unwrap();
    for action in ["list", "check", "search", "timeline"] {
        let mut args = vec![
            action,
            "离线目录",
            "--source",
            "demo.json",
            "--source",
            "移动 备份",
            "--source",
            ".",
            "--json",
        ];
        if action == "search" {
            args.push("周报");
        }
        if matches!(action, "search" | "timeline") {
            args.extend(["--limit", "2"]);
        }
        let result = run(&args);
        assert!(result.status.success(), "{result:?}");
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
        assert!(report["warnings"][0].as_str().unwrap().contains("离线目录"));
        if matches!(action, "list" | "check") {
            assert_eq!(report["sources"].as_array().unwrap().len(), 2);
            assert_ne!(report["sources"][0]["file"], report["sources"][1]["file"]);
        } else {
            assert_eq!(report["scanned_sources"], 2);
            assert_eq!(report["total_matches"], 8);
            assert_eq!(report["hits"].as_array().unwrap().len(), 2);
            let latest = usize::from(action == "timeline");
            assert_eq!(report["hits"][latest]["create_time"], start + 86401);
            assert!(report["hits"][latest]["source_file"]
                .as_str()
                .unwrap()
                .ends_with("移动 备份/demo.json"));
        }
    }
    assert!(!run(&["list", "missing", "--source", "absent"])
        .status
        .success());
    assert!(!run(&["timeline", ".", "--source", "--json"])
        .status
        .success());
}

#[test]
fn media_backup_restore_prune_preview_and_doctor_work_end_to_end() {
    let tmp = TempDir::new("media");
    let root = tmp.path();
    let run = |args: &[&str]| run_cli(root, args);
    let acct = root.join("合成账号目录");
    fs::create_dir_all(acct.join("msg/attach/ab")).unwrap();
    fs::create_dir_all(acct.join("msg/file")).unwrap();
    fs::create_dir_all(acct.join("msg/video")).unwrap();
    fs::write(acct.join("msg/attach/ab/a.dat"), b"encrypted-dat-original").unwrap();
    fs::write(acct.join("msg/file/report.pdf"), b"pdf-v1").unwrap();
    fs::write(acct.join("msg/video/v.mp4"), b"video-v1").unwrap();
    let repo = root.join("repo");
    let repo_str = repo.to_str().unwrap();
    let acct_str = acct.to_str().unwrap();

    let r1 = run(&[
        "dbbackup",
        "media",
        "--out",
        repo_str,
        "--account-dir",
        acct_str,
        "--json",
    ]);
    assert!(r1.status.success(), "{r1:?}");
    let rep = json_stdout(&r1);
    assert_eq!(rep["stored"], 3);
    assert!(
        !repo.join("manifest.json").exists(),
        "media 命令不应伪造数据库备份清单"
    );
    assert_eq!(fs::read_dir(repo.join("media")).unwrap().count(), 3);

    // doctor --vault 在只有媒体备份、没有数据库清单的仓库上也能检查并报告 ok，且不泄露文件名/源路径。
    let doc1 = run(&["doctor", "--paths-only", "--vault", repo_str, "--json"]);
    assert!(doc1.status.success(), "{doc1:?}");
    let doc1_text = String::from_utf8(doc1.stdout.clone()).unwrap();
    assert!(!doc1_text.contains("report.pdf"), "报告不应泄露媒体文件名");
    assert!(
        !doc1_text.contains("合成账号目录"),
        "报告不应泄露源目录路径"
    );
    let doc1_json: Value = serde_json::from_str(&doc1_text).unwrap();
    assert!(doc1_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "vault.media" && c["level"] == "ok"));

    // 源文件被清理不会从备份仓库里删掉；内容变化的文件生成新版本。
    fs::remove_file(acct.join("msg/attach/ab/a.dat")).unwrap();
    fs::write(acct.join("msg/file/report.pdf"), b"pdf-v2-updated").unwrap();
    let r2 = run(&[
        "dbbackup",
        "media",
        "--out",
        repo_str,
        "--account-dir",
        acct_str,
        "--json",
    ]);
    assert!(r2.status.success(), "{r2:?}");
    let mm: Value =
        serde_json::from_str(&fs::read_to_string(repo.join("media-manifest.json")).unwrap())
            .unwrap();
    let history = mm["files"]["file/report.pdf"]["history"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(history.len(), 2);

    // 默认按文件名还原最新版；指定第一版 SHA 前缀还原第一版；拒绝覆盖已有文件。
    let latest_out = root.join("latest.pdf");
    let latest_str = latest_out.to_str().unwrap();
    let r3 = run(&[
        "dbbackup",
        "restore-media",
        "--out",
        repo_str,
        "report.pdf",
        latest_str,
    ]);
    assert!(r3.status.success(), "{r3:?}");
    assert_eq!(fs::read(&latest_out).unwrap(), b"pdf-v2-updated");
    assert!(!run(&[
        "dbbackup",
        "restore-media",
        "--out",
        repo_str,
        "report.pdf",
        latest_str,
    ])
    .status
    .success());

    let first_sha = history[0]["sha256"].as_str().unwrap();
    let v1_out = root.join("v1.pdf");
    let r4 = run(&[
        "dbbackup",
        "restore-media",
        "--out",
        repo_str,
        &first_sha[..20],
        v1_out.to_str().unwrap(),
    ]);
    assert!(r4.status.success(), "{r4:?}");
    assert_eq!(fs::read(&v1_out).unwrap(), b"pdf-v1");

    // status 输出合并媒体统计；doctor 在源文件删掉后仍确认仓库对象完整。
    let st = run(&["dbbackup", "status", "--out", repo_str, "--json"]);
    assert!(st.status.success());
    assert_eq!(json_stdout(&st)["media"]["files_tracked"], 3);
    let doc2 = run(&["doctor", "--paths-only", "--vault", repo_str, "--json"]);
    assert!(
        doc2.status.success(),
        "源文件被微信清理不能导致已归档媒体丢失: {doc2:?}"
    );

    // prune 默认只读预览：即使 min-age-hours=0 也不删任何文件或改清单。
    let orphan_name = "9".repeat(64);
    let orphan_file = repo.join("media").join(&orphan_name);
    fs::write(&orphan_file, b"unreferenced-object").unwrap();
    let before_mm = fs::read(repo.join("media-manifest.json")).unwrap();
    let prune_args = [
        "dbbackup",
        "prune",
        "--out",
        repo_str,
        "--keep-media-versions",
        "1",
        "--min-age-hours",
        "0",
    ];
    let mut preview_args = prune_args.to_vec();
    preview_args.push("--json");
    let preview = run(&preview_args);
    assert!(preview.status.success(), "{preview:?}");
    let pv = json_stdout(&preview);
    assert_eq!(pv["applied"], false);
    assert_eq!(pv["history_entries_to_remove"], 1);
    assert!(pv["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["sha256"] == orphan_name));
    assert_eq!(
        fs::read(repo.join("media-manifest.json")).unwrap(),
        before_mm
    );
    assert!(orphan_file.exists(), "预览绝不删除孤儿对象文件");

    // 显式 --apply 才删清单不再引用的对象，而被引用的 v1/v2 等保留对象不受影响。
    preview_args.insert(prune_args.len(), "--apply");
    let applied = run(&preview_args);
    assert!(applied.status.success(), "{applied:?}");
    assert!(!orphan_file.exists(), "apply 后未引用孤儿对象已删除");
    assert!(latest_out.is_file());

    // keep 版本为 0 拒绝执行。
    assert!(!run(&[
        "dbbackup",
        "prune",
        "--out",
        repo_str,
        "--keep-db-versions",
        "0"
    ])
    .status
    .success());

    if !cfg!(feature = "host") {
        let run_cmd = run(&["dbbackup", "run", "--out", repo_str]);
        assert!(!run_cmd.status.success());
        assert!(String::from_utf8_lossy(&run_cmd.stderr).contains("完整版"));
    }
}

#[test]
fn paths_only_doctor_checks_vault_and_catalog_without_exporting_content() {
    let tmp = TempDir::new("doctor-data");
    let root = tmp.path();
    fs::create_dir_all(root.join("vault/objects")).unwrap();
    fs::write(root.join("config.toml"), b"# synthetic-marker").unwrap();

    let object = "a".repeat(64);
    fs::write(
        root.join("vault/objects").join(format!("{object}.db")),
        b"abc",
    )
    .unwrap();
    let manifest = serde_json::json!({
        "schema_version": 1,
        "created_at": "2026-12-24",
        "updated_at": "2026-12-24",
        "databases": {
            "message/message_0.db": {
                "name": "message/message_0.db",
                "last_status": "stored",
                "latest": {
                    "sha256": object,
                    "size": 3,
                    "pages": 1,
                    "wal_frames": 0,
                    "check": "ok",
                    "stored_at": "2026-12-24"
                },
                "history": [{
                    "sha256": object,
                    "size": 3,
                    "pages": 1,
                    "wal_frames": 0,
                    "check": "ok",
                    "stored_at": "2026-12-24"
                }]
            }
        }
    });
    fs::write(
        root.join("vault/manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let message_marker = "synthetic-message-body-marker";
    let raw = serde_json::json!([{
        "conversation": "小满",
        "time": 1700000000,
        "sender": "小满",
        "text": message_marker
    }]);
    fs::write(root.join("input.json"), serde_json::to_vec(&raw).unwrap()).unwrap();
    let mut catalog = wxlink_catalog::Catalog::open(&root.join("catalog.sqlite")).unwrap();
    wxlink_catalog::external::import_file(
        &mut catalog,
        &root.join("input.json"),
        wxlink_catalog::ImportFormat::Json,
        &wxlink_catalog::external::ExternalOptions {
            conversation: Some("外部导入".into()),
            label: Some("doctor-fixture".into()),
        },
    )
    .unwrap();
    drop(catalog);
    fs::remove_file(root.join("input.json")).unwrap();

    let run = || {
        let output = run_cli(
            root,
            &[
                "doctor",
                "--paths-only",
                "--json",
                "--config",
                "config.toml",
                "--vault",
                "vault",
                "--catalog",
                "catalog.sqlite",
            ],
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let report: Value = serde_json::from_str(&stdout).unwrap();
        (output.status.success(), report, stdout)
    };

    let (success, report, stdout) = run();
    assert!(success, "{stdout}");
    assert_eq!(report["ok"], true, "{stdout}");
    let ids: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    for expected in [
        "vault.manifest",
        "vault.objects",
        "catalog.schema",
        "catalog.integrity",
        "catalog.attachments",
        "keyring.cache",
    ] {
        assert!(ids.contains(&expected), "缺少 {expected}: {stdout}");
    }
    assert!(!stdout.contains(message_marker), "报告不应包含消息正文");
    assert!(!stdout.contains("小满"), "报告不应包含会话内容");
    assert!(!stdout.contains("demo-sha"), "报告不应包含附件元数据明细");

    // 删掉被引用的对象后，诊断必须失败并明确指出对象问题，而不是只给笼统错误。
    fs::remove_file(root.join("vault/objects").join(format!("{object}.db"))).unwrap();
    let (success, report, stdout) = run();
    assert!(!success, "{stdout}");
    assert_eq!(report["ok"], false);
    let objects = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "vault.objects")
        .unwrap();
    assert_eq!(objects["level"], "fail");
    assert!(
        objects["detail"].as_str().unwrap().contains("缺失 1"),
        "{stdout}"
    );
}

#[test]
fn offline_diagnosis_reports_selected_paths_without_opening_config_or_creating_files() {
    let tmp = TempDir::new("doctor-paths");
    let root = tmp.path();
    let runtime = root.join("新 目录");
    let run = |args: &[&str], success: bool| {
        let output = run_cli(
            root,
            &["doctor", "--paths-only", "--json"]
                .into_iter()
                .chain(args.iter().copied())
                .collect::<Vec<_>>(),
        );
        assert_eq!(output.status.success(), success, "{output:?}");
        let report = json_stdout(&output);
        assert_eq!(report["ok"], success);
        assert!(!report.to_string().contains("synthetic-marker"));
        let checks = report["checks"].as_array().unwrap();
        assert!(checks
            .iter()
            .all(|c| c["id"].as_str().unwrap().starts_with("paths.")));
        doctor_map(&report)
    };
    let args = ["--data-dir", "新 目录"];
    assert!(run(&args, false).contains_key("paths.selection"));
    assert!(!runtime.exists());
    fs::create_dir_all(runtime.join("config")).unwrap();
    fs::create_dir(runtime.join("data")).unwrap();
    fs::write(runtime.join("config/bot-config.toml"), b"[synthetic-marker").unwrap();
    fs::write(runtime.join("config/rate-limit.toml"), b"[synthetic-marker").unwrap();
    let paths = run(&args, true);
    for (key, relative) in [
        ("paths.config", "config/bot-config.toml"),
        ("paths.rate_config", "config/rate-limit.toml"),
        ("paths.mood", "data/bot-state.json"),
        ("paths.drafts", "data/bot-drafts.json"),
        ("paths.runtime", "data/wxlink-bot-runtime.json"),
        ("paths.tables", "cache/wxlink-tables.json"),
    ] {
        assert_eq!(Path::new(&paths[key]), runtime.join(relative));
    }
    assert_eq!(
        Path::new(&paths["paths.quota"]),
        root.join("shared-state").join("wxlink-llm-quota.json")
    );
    assert_eq!(
        Path::new(&paths["paths.rate_state"]),
        root.join("shared-state").join("wxlink-ratelimit.json")
    );
    assert!(!runtime.join("cache").exists());
    assert_eq!(fs::read_dir(runtime.join("data")).unwrap().count(), 0);
    let drafts = runtime.join("data/bot-drafts.json");
    fs::create_dir(&drafts).unwrap();
    assert_eq!(Path::new(&run(&args, false)["paths.drafts"]), drafts);
    fs::remove_dir(drafts).unwrap();
    let cache = runtime.join("cache");
    fs::write(&cache, b"synthetic-marker").unwrap();
    assert_eq!(run(&args, false)["paths.tables"], paths["paths.tables"]);
    assert_eq!(fs::read(&cache).unwrap(), b"synthetic-marker");
    fs::remove_file(cache).unwrap();
    #[cfg(feature = "host")]
    {
        fs::write(runtime.join("config/rate-limit.toml"), b"# fixture").unwrap();
        let limits = cli_cmd(root).arg("ratelimit").args(args).output().unwrap();
        assert!(limits.status.success());
        assert!(String::from_utf8(limits.stdout)
            .unwrap()
            .contains(&paths["paths.rate_config"]));
    }
    assert!(run(&["--config", "missing.toml"], false).contains_key("paths.config"));
    fs::write(root.join("other.toml"), b"# synthetic-marker").unwrap();
    let explicit = run(&["--config", "other.toml", "--data-dir", "missing"], true);
    assert_eq!(explicit["paths.config"], "other.toml");
    assert_eq!(explicit["paths.mood"], "bot-state.json");
}

#[test]
fn migrate_requires_apply_and_refuses_conflicting_sources() {
    let tmp = TempDir::new("migrate");
    let root = tmp.path();
    let config = root.join("旧配置");
    let state = root.join("旧 状态");
    let target = root.join("新目录");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&state).unwrap();
    fs::write(config.join("bot-config.toml"), b"# synthetic").unwrap();
    fs::write(state.join("bot-drafts.json"), b"[]").unwrap();
    let run = |extra: &[&str]| {
        let mut full = vec!["migrate", "旧配置", "旧 状态", "--data-dir", "新目录"];
        full.extend_from_slice(extra);
        run_cli(root, &full)
    };
    let preview = run(&[]);
    assert!(preview.status.success());
    let text = String::from_utf8(preview.stdout).unwrap();
    assert!(text.contains("bot-config.toml") && text.contains("bot-drafts.json"));
    assert!(!text.contains("synthetic"));
    assert!(!target.exists());
    assert!(!run(&["--verify"]).status.success());
    assert!(!run(&["--apply", "--verify"]).status.success());
    assert!(!target.exists());

    let conflict = state.join("bot-config.toml");
    fs::write(&conflict, b"# conflict").unwrap();
    assert!(!run(&["--apply"]).status.success());
    assert!(!target.exists());
    fs::remove_file(conflict).unwrap();
    assert!(run(&["--apply"]).status.success());
    assert_eq!(
        fs::read(target.join("config/bot-config.toml")).unwrap(),
        b"# synthetic"
    );
    assert_eq!(
        fs::read(target.join("data/bot-drafts.json")).unwrap(),
        b"[]"
    );
    assert!(!run(&["--apply"]).status.success());
    let verified = run(&["--verify"]);
    assert!(verified.status.success());
    assert!(String::from_utf8(verified.stdout).unwrap().contains("2 份"));
    let drafts = target.join("data/bot-drafts.json");
    fs::write(&drafts, b"{}").unwrap();
    let mismatch = run(&["--verify"]);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8(mismatch.stderr)
        .unwrap()
        .contains("bot-drafts.json"));
    assert_eq!(fs::read(&drafts).unwrap(), b"{}");
    assert_eq!(fs::read(state.join("bot-drafts.json")).unwrap(), b"[]");
    fs::remove_file(&drafts).unwrap();
    assert!(!run(&["--verify"]).status.success());
    assert!(!drafts.exists());
}

#[test]
fn help_flags_exit_zero_for_all_documented_commands() {
    let tmp = TempDir::new("help");
    let root = tmp.path();
    for args in [
        &["archive", "--help"][..],
        &["archive", "search", "--help"][..],
        &["vault", "--help"][..],
        &["vault", "moments", "--help"][..],
        &["vault", "contacts", "--help"][..],
        &["dbbackup", "--help"][..],
        &["dbbackup", "prune", "--help"][..],
        &["catalog", "--help"][..],
        &["catalog", "site", "--help"][..],
        &["catalog", "import", "--help"][..],
        &["catalog", "ingest", "--help"][..],
        &["catalog", "list", "--help"][..],
        &["init", "--help"][..],
        &["paths", "--help"][..],
        &["migrate", "--help"][..],
        &["doctor", "--help"][..],
        &["access", "--help"][..],
        &["access", "check", "--help"][..],
    ] {
        let out = run_cli(root, args);
        assert!(
            out.status.success(),
            "{args:?} 应当成功打印帮助，实际退出 {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.stdout.is_empty(), "{args:?} 帮助内容不能为空");
    }
    assert!(!root.join("catalog").exists(), "打印帮助不能建目录");

    if !cfg!(feature = "host") {
        let host_only = run_cli(root, &["status"]);
        assert_eq!(host_only.status.code(), Some(2));
        let err = String::from_utf8_lossy(&host_only.stderr);
        assert!(err.contains("离线版"), "错误信息要说明这是离线版: {err}");
    }
}

#[test]
fn catalog_workflow_runs_end_to_end_with_data_dir_defaults() {
    let tmp = TempDir::new("offline-catalog");
    let root = tmp.path();
    let input = root.join("chat.json");
    let rows = serde_json::json!([
        {"conversation": "周报讨论组", "time": 1700000000, "sender": "小明", "text": "alpha 周报要点"},
        {"conversation": "周报讨论组", "time": 1700000100, "sender": "我", "text": "第二条 beta 记录"}
    ]);
    fs::write(&input, serde_json::to_vec(&rows).unwrap()).unwrap();

    // 1. 通过 WXLINK_DATA_DIR 指定默认数据目录：不传 --db 也应落到它的 catalog/ 下。
    let env_root = root.join("EnvData");
    let run_env = |args: &[&str]| {
        cli_cmd(root)
            .env("WXLINK_DATA_DIR", &env_root)
            .args(args)
            .output()
            .unwrap()
    };
    let imp = run_env(&["catalog", "import", input.to_str().unwrap(), "--json"]);
    assert!(imp.status.success(), "import failed: {imp:?}");
    let rep = json_stdout(&imp);
    assert_eq!(rep["conversations"], 1);
    assert_eq!(rep["messages"], 2);
    let default_db = env_root.join("catalog/catalog.sqlite");
    assert!(default_db.is_file());

    let listed = run_env(&["catalog", "list", "--search", "alpha", "--json"]);
    assert!(listed.status.success());
    let messages = json_stdout(&listed);
    assert_eq!(messages.as_array().unwrap().len(), 1);
    assert!(messages[0]["text"].as_str().unwrap().contains("alpha"));

    // 2. --data-dir 显式参数优先于环境变量，写到另一套独立数据根。
    let cli_root = root.join("CliData");
    let cli_root_str = cli_root.to_str().unwrap();
    let imp2 = run_cli(
        root,
        &[
            "catalog",
            "--data-dir",
            cli_root_str,
            "import",
            input.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(imp2.status.success(), "{imp2:?}");
    assert!(cli_root.join("catalog/catalog.sqlite").is_file());
    assert!(
        !env_root.join("backups/wechat-db").exists(),
        "查询类操作不得顺手建备份目录"
    );

    // 3. 只读检索静态站点 + doctor 离线检查，全程无 engine / 微信参与。
    let site_dir = cli_root.join("site-export");
    let site_args = [
        "catalog",
        "--data-dir",
        cli_root_str,
        "site",
        "--out",
        site_dir.to_str().unwrap(),
    ];
    let mut json_site_args = site_args.to_vec();
    json_site_args.extend(["--title", "离线合成档案", "--json"]);
    let site = run_cli(root, &json_site_args);
    assert!(site.status.success(), "{site:?}");
    assert!(site_dir.join("index.html").is_file());
    assert!(site_dir.join("chat-1.html").is_file());
    assert!(site_dir.join("site.json").is_file());
    let chat_html = fs::read_to_string(site_dir.join("chat-1.html")).unwrap();
    assert!(chat_html.contains("alpha 周报要点"));

    let repeat_site = run_cli(root, &site_args);
    assert!(!repeat_site.status.success(), "已存在站点目录必须拒绝覆盖");

    let doctor = run_cli(
        root,
        &[
            "doctor",
            "--paths-only",
            "--catalog",
            default_db.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(doctor.status.success(), "{doctor:?}");
    assert_eq!(json_stdout(&doctor)["ok"], true);
}

#[test]
fn init_then_paths_and_doctor_agree_and_previews_never_write() {
    let tmp = TempDir::new("path-parity");
    let root = tmp.path();
    let custom = root.join("D盘自定义数据");

    // 1. 默认路径预览与 doctor 在未初始化时一致：doctor 报 paths.selection，且两者都不建目录。
    let before_preview = run_cli(root, &["paths", "--json"]);
    assert!(before_preview.status.success());
    let before_preview_json = json_stdout(&before_preview);
    let default_root = Path::new(before_preview_json["root"].as_str().unwrap()).to_path_buf();
    assert!(!default_root.exists(), "paths 预览绝不能创建默认数据目录");

    let before_doctor = run_cli(root, &["doctor", "--paths-only", "--json"]);
    assert!(!before_doctor.status.success());
    assert!(
        !default_root.exists(),
        "doctor --paths-only 绝不能初始化目录"
    );
    let before_report = json_stdout(&before_doctor);
    assert!(doctor_map(&before_report).contains_key("paths.selection"));

    // 2. 显式 init 幂等：第一次创建安全配置，第二次保留用户修改。
    let init1 = run_cli(root, &["init", "--data-dir", "D盘自定义数据", "--json"]);
    assert!(init1.status.success(), "{init1:?}");
    let init1_json = json_stdout(&init1);
    assert_eq!(init1_json["config_created"], true);
    let cfg_path = custom.join("config/bot-config.toml");
    assert_eq!(
        fs::read_to_string(&cfg_path).unwrap(),
        wxlink_paths::DEFAULT_BOT_CONFIG_TOML
    );

    fs::write(&cfg_path, "# 用户自己改过的配置\n").unwrap();
    let init2 = run_cli(root, &["init", "--data-dir", "D盘自定义数据"]);
    assert!(init2.status.success());
    assert_eq!(
        fs::read_to_string(&cfg_path).unwrap(),
        "# 用户自己改过的配置\n"
    );

    // 3. 初始化后 paths --json 与 doctor 报告的每一项真实路径完全一致。
    let preview = run_cli(root, &["paths", "--data-dir", "D盘自定义数据", "--json"]);
    assert!(preview.status.success());
    let p = json_stdout(&preview);

    let doctor = run_cli(
        root,
        &[
            "doctor",
            "--paths-only",
            "--data-dir",
            "D盘自定义数据",
            "--json",
        ],
    );
    assert!(doctor.status.success(), "{doctor:?}");
    let d = doctor_map(&json_stdout(&doctor));
    for (json_key, doctor_key) in [
        ("config", "paths.config"),
        ("rate_config", "paths.rate_config"),
        ("drafts", "paths.drafts"),
        ("mood", "paths.mood"),
        ("runtime", "paths.runtime"),
        ("tables", "paths.tables"),
        ("catalog_db", "paths.catalog"),
    ] {
        assert_eq!(
            p[json_key].as_str().unwrap(),
            d[doctor_key],
            "路径不一致: {json_key}"
        );
    }
    assert_eq!(
        Path::new(p["catalog_db"].as_str().unwrap()),
        custom.join("catalog/catalog.sqlite")
    );
    assert_eq!(
        Path::new(p["vault_dir"].as_str().unwrap()),
        custom.join("backups/wechat-db")
    );
    assert!(!custom.join("catalog").exists());
    assert!(!custom.join("cache/wxlink-tables.json").exists());

    // 4. 默认不传参数时，init 的默认根与 paths/doctor 默认根相同。
    let default_init = run_cli(root, &["init", "--json"]);
    assert!(default_init.status.success());
    let default_init_json = json_stdout(&default_init);
    assert_eq!(
        Path::new(default_init_json["root"].as_str().unwrap()),
        default_root
    );
    let default_doctor = run_cli(root, &["doctor", "--paths-only", "--json"]);
    assert!(default_doctor.status.success(), "{default_doctor:?}");
    assert_eq!(
        doctor_map(&json_stdout(&default_doctor))["paths.config"],
        default_root
            .join("config/bot-config.toml")
            .display()
            .to_string()
    );
}

#[test]
#[cfg(feature = "host")]
fn full_doctor_never_initializes_data_root_and_default_config_is_warn() {
    let tmp = TempDir::new("doctor-full-readonly");
    let custom = tmp.path().join("never-created-by-doctor");
    let out = run_cli(
        tmp.path(),
        &["doctor", "--data-dir", custom.to_str().unwrap(), "--json"],
    );
    assert!(!custom.exists(), "完整 doctor 不得创建数据目录或默认配置");
    let v = json_stdout(&out);
    let checks = v["checks"].as_array().unwrap();
    let c = checks
        .iter()
        .find(|c| c["id"] == "config.bot")
        .expect("有 config.bot");
    assert_eq!(c["level"].as_str().unwrap(), "warn", "{c}");

    let init = run_cli(
        tmp.path(),
        &["init", "--data-dir", custom.to_str().unwrap(), "--json"],
    );
    assert!(init.status.success());
    let snapshot_files = |root: &Path| -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        for entry in fs::read_dir(root).unwrap() {
            let p = entry.unwrap().path();
            if p.is_file() {
                out.insert(
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    fs::read(p).unwrap(),
                );
            } else if p.is_dir() {
                for sub in fs::read_dir(&p).unwrap() {
                    let sp = sub.unwrap().path();
                    if sp.is_file() {
                        out.insert(
                            format!(
                                "{}/{}",
                                p.file_name().unwrap().to_string_lossy(),
                                sp.file_name().unwrap().to_string_lossy()
                            ),
                            fs::read(sp).unwrap(),
                        );
                    }
                }
            }
        }
        out
    };
    let before = snapshot_files(&custom);
    let out2 = run_cli(
        tmp.path(),
        &["doctor", "--data-dir", custom.to_str().unwrap(), "--json"],
    );
    let v2 = json_stdout(&out2);
    let c2 = v2["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "config.bot")
        .unwrap()
        .clone();
    assert_eq!(c2["level"].as_str().unwrap(), "warn", "{c2}");
    assert!(
        c2["detail"].as_str().unwrap().contains("默认安全配置"),
        "{c2}"
    );
    assert_eq!(
        snapshot_files(&custom),
        before,
        "完整 doctor 不得改写配置或新增状态文件"
    );
}

fn make_contacts_vault(root: &Path) -> PathBuf {
    let vault = root.join("vault-snapshot");
    fs::create_dir_all(vault.join("contact")).unwrap();
    let db = rusqlite::Connection::open(vault.join("contact").join("contact.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE contact(id INTEGER PRIMARY KEY, username TEXT, local_type INTEGER, alias TEXT, flag INTEGER, delete_flag INTEGER, verify_flag INTEGER, nick_name TEXT, remark TEXT);\
         INSERT INTO contact VALUES\
           (1,'wxid_cli_friend',1,'cli_alias',1,0,0,'张三','小张'),\
           (2,'wxid_cli_cache',3,'',1,0,0,'群缓存成员',''),\
           (3,'cli_group@chatroom',2,'',1,0,0,'CLI测试群',''),\
           (4,'wxid_cli_deleted',1,'',1,1,0,'已删除','');",
    )
    .unwrap();
    vault
}

#[test]
fn vault_contacts_help_and_strict_argument_errors() {
    let tmp = TempDir::new("vault-contacts-help");
    let root = tmp.path();

    let help = run_cli(root, &["vault", "contacts", "--help"]);
    assert!(help.status.success(), "contacts --help 应成功: {help:?}");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("contacts") && help_text.contains("--kind"),
        "{help_text}"
    );

    let top_help = run_cli(root, &["vault", "--help"]);
    assert!(top_help.status.success());
    assert!(String::from_utf8_lossy(&top_help.stdout).contains("contacts"));

    let vault = make_contacts_vault(root);
    let vault_str = vault.to_str().unwrap();
    for extra in [
        &["--kind", "bogus"][..],
        &["--kind", ""][..],
        &["--limit", "0"][..],
        &["--limit", "501"][..],
        &["--limit", "abc"][..],
        &["--limit", "-1"][..],
        &["--offset", "-1"][..],
        &["--unknown"][..],
        &["--kind"][..],
    ] {
        let mut args = vec!["vault", "contacts", "--vault", vault_str];
        args.extend_from_slice(extra);
        let out = run_cli(root, &args);
        assert!(!out.status.success(), "参数 {extra:?} 应当非零退出");
        assert!(
            !out.stderr.is_empty(),
            "参数 {extra:?} 失败应给中文错误信息"
        );
    }
}

#[test]
fn vault_contacts_json_and_human_filter_real_friends() {
    let tmp = TempDir::new("vault-contacts-query");
    let root = tmp.path();
    let vault = make_contacts_vault(root);
    let vault_str = vault.to_str().unwrap();

    let friend = run_cli(
        root,
        &[
            "vault", "contacts", "--vault", vault_str, "--kind", "friend", "--json",
        ],
    );
    assert!(
        friend.status.success(),
        "vault contacts friend 失败: {}",
        String::from_utf8_lossy(&friend.stderr)
    );
    let v = json_stdout(&friend);
    assert_eq!(v["ok"], true);
    assert_eq!(v["read_only"], true);
    assert_eq!(v["kind"], "friend");
    assert_eq!(v["total"], 1);
    assert_eq!(v["returned"], 1);
    assert_eq!(v["limit"], 50);
    assert_eq!(v["offset"], 0);
    assert_eq!(v["has_more"], false);
    let contacts = v["contacts"].as_array().unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0]["username"], "wxid_cli_friend");
    assert_eq!(contacts[0]["local_type"], 1);
    assert!(contacts[0]["category"].is_string());
    assert!(
        !String::from_utf8_lossy(&friend.stdout).contains("wxid_cli_cache"),
        "friend 不能含 local_type=3 缓存"
    );

    let default_kind = run_cli(root, &["vault", "contacts", "--vault", vault_str, "--json"]);
    assert!(default_kind.status.success());
    assert_eq!(json_stdout(&default_kind)["kind"], "friend");
    assert_eq!(json_stdout(&default_kind)["total"], 1);

    let by_query = run_cli(
        root,
        &[
            "vault",
            "contacts",
            "--vault",
            vault_str,
            "--kind",
            "friend",
            "--query",
            "cli_alias",
            "--json",
        ],
    );
    assert!(by_query.status.success());
    assert_eq!(json_stdout(&by_query)["total"], 1);

    let all = run_cli(
        root,
        &[
            "vault", "contacts", "--vault", vault_str, "--kind", "all", "--json",
        ],
    );
    assert!(
        all.status.success(),
        "--kind all 失败: {}",
        String::from_utf8_lossy(&all.stderr)
    );
    let all_v = json_stdout(&all);
    assert!(all_v["total"].as_u64().unwrap() >= 3);
    let raw = String::from_utf8_lossy(&all.stdout);
    for want in ["wxid_cli_friend", "wxid_cli_cache", "cli_group@chatroom"] {
        assert!(raw.contains(want), "--kind all 应包含 {want}");
    }

    let group = run_cli(
        root,
        &[
            "vault", "contacts", "--vault", vault_str, "--kind", "group", "--json",
        ],
    );
    assert!(group.status.success());
    assert_eq!(
        json_stdout(&group)["contacts"][0]["username"],
        "cli_group@chatroom"
    );

    let human = run_cli(
        root,
        &[
            "vault", "contacts", "--vault", vault_str, "--kind", "friend",
        ],
    );
    assert!(human.status.success());
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("命中 1 个联系人") && text.contains("wxid_cli_friend"),
        "{text}"
    );
}

fn access_test_cmd(root: &Path) -> Command {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut h);
    let bs = char::from(92);
    let pipe = format!(
        "{bs}{bs}.{bs}pipe{bs}wxlink-cli-access-test-{:x}",
        h.finish()
    );
    let mut cmd = cli_cmd(root);
    cmd.env("WXLINK_ACCESS_POLICY", root.join("access-policy.toml"))
        .env("WXLINK_ACCESS_AUDIT", root.join("access-audit.jsonl"))
        .env("WXLINK_RATE_LIMIT", root.join("rate-limit.toml"))
        .env("WXLINK_TEST_PIPE", pipe);
    cmd
}

fn run_access_cli(root: &Path, args: &[&str]) -> Output {
    access_test_cmd(root).args(args).output().unwrap()
}

fn isolated_policy_path(root: &Path) -> PathBuf {
    root.join("access-policy.toml")
}

fn isolated_audit_path(root: &Path) -> PathBuf {
    root.join("access-audit.jsonl")
}

#[test]
fn access_status_check_and_audit_output_modes() {
    let tmp = TempDir::new("access-status");
    let root = tmp.path();
    let policy_path = isolated_policy_path(root);

    let st_json = run_access_cli(root, &["access", "status", "--json"]);
    assert!(st_json.status.success(), "{st_json:?}");
    let v = json_stdout(&st_json);
    assert!(!v["enabled"].as_bool().unwrap());
    assert!(v["audit_enabled"].as_bool().unwrap());
    assert!(!v["exists"].as_bool().unwrap());
    assert!(v["broken_error"].is_null());
    assert_eq!(
        Path::new(v["path"].as_str().unwrap()),
        policy_path.as_path()
    );
    assert_eq!(v["effective"]["cli"]["read_chat"].as_bool(), Some(true));
    assert_eq!(
        v["effective"]["mcp"]["change_policy"].as_bool(),
        Some(false)
    );
    assert!(v["bot_config_allow_line"].is_string());
    assert!(v["recent"].as_array().unwrap().is_empty());
    assert!(policy_path.parent().unwrap().exists());
    assert!(!policy_path.exists(), "status 只读不能创建策略文件");
    assert!(v["bot_config_allow_line"]
        .as_str()
        .unwrap()
        .contains("无法读取 bot-config"));

    // 显式 --config 指向临时 bot-config 时，status 显示 allow 行摘要且不泄露其它字段。
    let bot_cfg = root.join("my-bot-config.toml");
    fs::write(
        &bot_cfg,
        "targets = []\nallow = [\"wxid_summary_one\"]\n# api_key = \"SHOULD_NOT_LEAK\"\n",
    )
    .unwrap();
    let bot_cfg_str = bot_cfg.to_str().unwrap();
    let st_cfg = run_access_cli(
        root,
        &["access", "status", "--json", "--config", bot_cfg_str],
    );
    assert!(st_cfg.status.success(), "{st_cfg:?}");
    let vc = json_stdout(&st_cfg);
    assert_eq!(
        vc["bot_config_allow_line"].as_str().unwrap(),
        "allow = [\"wxid_summary_one\"]"
    );
    assert_eq!(
        Path::new(vc["path"].as_str().unwrap()),
        policy_path.as_path(),
        "WXLINK_ACCESS_POLICY 环境变量优先级最高"
    );

    let st_text = run_access_cli(root, &["access", "status"]);
    assert!(st_text.status.success());
    let text = String::from_utf8_lossy(&st_text.stdout);
    assert!(text.contains("✓") && text.contains("✗"), "{text}");
    assert!(text.contains("默认规则"), "{text}");
    assert!(text.contains(&policy_path.display().to_string()), "{text}");
    assert!(text.contains("审计日志路径"), "{text}");

    // check 默认放行/拒绝退出码
    let ok_check = run_access_cli(root, &["access", "check", "read_chat"]);
    assert!(ok_check.status.success(), "{ok_check:?}");
    let disabled_check = run_access_cli(
        root,
        &[
            "access",
            "check",
            "change_policy",
            "--principal",
            "mcp",
            "--json",
        ],
    );
    assert!(
        disabled_check.status.success(),
        "enabled=false 时 evaluate_loaded 应放行: {disabled_check:?}"
    );
    assert!(json_stdout(&disabled_check)["allowed"].as_bool().unwrap());

    // enable 开启总开关后，mcp 默认 change_policy=false 生效，check 拒绝且退出非零
    assert!(run_access_cli(root, &["access", "enable"]).status.success());
    let ok_json = run_access_cli(
        root,
        &[
            "access",
            "check",
            "change_policy",
            "--principal",
            "mcp",
            "--json",
        ],
    );
    assert!(
        !ok_json.status.success(),
        "enabled=true 后 mcp 默认 change_policy=false 应拒绝"
    );
    let cj = json_stdout(&ok_json);
    assert!(!cj["allowed"].as_bool().unwrap());
    assert_eq!(cj["code"].as_str(), Some("access_denied"));

    let bad_cap = run_access_cli(root, &["access", "check", "not_a_cap"]);
    assert!(!bad_cap.status.success());
    let err = String::from_utf8_lossy(&bad_cap.stderr);
    for name in [
        "read_chat",
        "read_contacts",
        "export_data",
        "send_message",
        "manage_config",
        "change_policy",
        "inject_ops",
        "process_control",
    ] {
        assert!(
            err.contains(name),
            "未知能力错误需列出全部合法名，缺 {name}: {err}"
        );
    }

    let bad_p = run_access_cli(
        root,
        &["access", "check", "read_chat", "--principal", "nobody"],
    );
    assert!(!bad_p.status.success());
    assert!(String::from_utf8_lossy(&bad_p.stderr).contains("cli"));

    // 手工写入带语法错误的策略 -> status 明确报告 broken_error
    fs::write(&policy_path, "enabled = \"broken\"\n").unwrap();
    let broken_st = run_access_cli(root, &["access", "status"]);
    assert!(broken_st.status.success());
    let btext = String::from_utf8_lossy(&broken_st.stdout);
    assert!(btext.contains("策略文件损坏"), "{btext}");
    assert!(!run_access_cli(root, &["access", "enable"]).status.success());
    assert_eq!(
        fs::read_to_string(&policy_path).unwrap(),
        "enabled = \"broken\"\n"
    );
}

#[test]
fn access_enable_set_disable_enforces_change_policy_and_global_gate() {
    let tmp = TempDir::new("access-gate");
    let root = tmp.path();
    let policy_path = isolated_policy_path(root);
    let audit_path = isolated_audit_path(root);

    // 未启用策略时：access 自管 enable 直接执行
    let en = run_access_cli(root, &["access", "enable", "--yes"]);
    assert!(en.status.success(), "{en:?}");
    let en_text = String::from_utf8_lossy(&en.stdout);
    assert!(en_text.contains("enabled=true"), "{en_text}");
    assert!(en_text.contains(&policy_path.display().to_string()));
    assert!(en_text.contains("已执行") || en_text.contains("动作已完成"));

    // mcp send_message 关掉 -> mcp 的 check 拒、cli 的 check 放行
    assert!(
        run_access_cli(root, &["access", "set", "mcp", "send_message", "off"])
            .status
            .success()
    );
    let chk_mcp = run_access_cli(
        root,
        &["access", "check", "send_message", "--principal", "mcp"],
    );
    assert!(!chk_mcp.status.success());
    let mcp_err = String::from_utf8_lossy(&chk_mcp.stderr);
    assert!(mcp_err.contains("发消息"), "{mcp_err}");
    assert!(
        mcp_err.contains(&policy_path.display().to_string()),
        "{mcp_err}"
    );
    assert!(run_access_cli(
        root,
        &["access", "check", "send_message", "--principal", "cli"]
    )
    .status
    .success());

    // 全局门禁：把 cli.send_message 关掉后，CLI send（非 dry-run）在分发前就被拦截
    assert!(
        run_access_cli(root, &["access", "set", "cli", "send_message", "off"])
            .status
            .success()
    );
    let secret = "CLI_SECRET_BODY_SHOULD_NEVER_BE_AUDITED";
    let blocked_send = run_access_cli(root, &["send", "wxid_target_for_gate", secret]);
    assert!(!blocked_send.status.success());
    let send_err = String::from_utf8_lossy(&blocked_send.stderr);
    assert!(send_err.contains("访问控制"), "{send_err}");
    assert!(
        send_err.contains("access_denied") || send_err.contains("发消息"),
        "{send_err}"
    );

    // sql 归 InjectOps：默认允许，但关掉 cli.inject_ops 后在离线/host 两种构建下都先被门禁拦截
    assert!(
        run_access_cli(root, &["access", "set", "cli", "inject_ops", "off"])
            .status
            .success()
    );
    let blocked_sql = run_access_cli(root, &["sql", "message_0.db", "SELECT * FROM secret_table"]);
    assert!(!blocked_sql.status.success());
    assert!(String::from_utf8_lossy(&blocked_sql.stderr).contains("访问控制已拦截"));
    assert!(!String::from_utf8_lossy(&blocked_sql.stderr).contains("离线版支持"));

    // audit JSON / 文本验证：不泄露正文与 SQL，entry/target/code 正确
    let audit_json = run_access_cli(root, &["access", "audit", "--limit", "50", "--json"]);
    assert!(audit_json.status.success(), "{audit_json:?}");
    let raw_audit_json = String::from_utf8_lossy(&audit_json.stdout);
    assert!(!raw_audit_json.contains(secret));
    assert!(!raw_audit_json.contains("secret_table"));
    let av = json_stdout(&audit_json);
    let entries = av["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "两条拒绝各记一条审计: {raw_audit_json}");
    assert_eq!(entries[0]["entry"].as_str(), Some("cli:send"));
    assert_eq!(entries[0]["target"].as_str(), Some("wxid_target_for_gate"));
    assert_eq!(entries[0]["allowed"].as_bool(), Some(false));
    assert_eq!(entries[1]["entry"].as_str(), Some("cli:sql"));
    assert_eq!(entries[1]["target"].as_str(), Some(""));
    let audit_text = run_access_cli(root, &["access", "audit"]);
    assert!(audit_text.status.success());
    assert!(!String::from_utf8_lossy(&audit_text.stdout).contains(secret));
    assert!(fs::read_to_string(&audit_path)
        .unwrap()
        .contains("cli:send"));

    // read_chat 仍默认允许：全局门禁不拦（离线构建进入离线拒绝分支 exit 2 含「离线版」，不含「访问控制已拦截」）
    let read_pass = run_access_cli(root, &["read", "wxid_gate_read"]);
    assert!(!String::from_utf8_lossy(&read_pass.stderr).contains("访问控制已拦截"));
    if !cfg!(feature = "host") {
        assert_eq!(read_pass.status.code(), Some(2));
    }

    // send --dry-run 豁免 SendMessage 门禁：即使 cli.send_message=false 也不报「访问控制已拦截」
    let dry_pass = run_access_cli(
        root,
        &[
            "send",
            "wxid_target_for_gate",
            "预检正文",
            "--dry-run",
            "--config",
            root.join("missing-bot.toml").to_str().unwrap(),
        ],
    );
    assert!(!String::from_utf8_lossy(&dry_pass.stderr).contains("访问控制已拦截"));

    // 自锁保护：cli.change_policy 关掉后，set 与 disable 都被拒并给编辑器指引
    assert!(run_access_cli(
        root,
        &["access", "set", "cli", "change_policy", "off", "--yes"]
    )
    .status
    .success());
    let before = fs::read_to_string(&policy_path).unwrap();
    let locked_set = run_access_cli(root, &["access", "set", "cli", "send_message", "on"]);
    assert!(!locked_set.status.success());
    let locked_err = String::from_utf8_lossy(&locked_set.stderr);
    assert!(
        locked_err.contains("可用本机文本编辑器编辑"),
        "{locked_err}"
    );
    assert!(locked_err.contains(&policy_path.display().to_string()));
    assert!(!run_access_cli(root, &["access", "disable"])
        .status
        .success());
    assert!(!run_access_cli(root, &["access", "enable"]).status.success());
    assert_eq!(fs::read_to_string(&policy_path).unwrap(), before);
}

#[cfg(feature = "host")]
#[test]
fn host_direct_send_never_bypasses_allow_and_dry_run_never_sends() {
    let tmp = TempDir::new("direct-send");
    let root = tmp.path();

    // 1. bot-config 缺失：非 dry_run fail-closed，错误文案完整指引
    let missing_cfg = root.join("missing-dir").join("bot-config.toml");
    let missing_cfg_s = missing_cfg.to_str().unwrap();
    let r1 = run_access_cli(
        root,
        &["send", "wxid_someone", "hi", "--config", missing_cfg_s],
    );
    assert!(!r1.status.success());
    let e1 = String::from_utf8_lossy(&r1.stderr);
    assert!(e1.contains("无法读取 bot-config 的 allow 白名单"), "{e1}");
    assert!(e1.contains("直连发送已拒绝"), "{e1}");
    assert!(e1.contains("请先启动 engine 或修复"), "{e1}");
    assert!(e1.contains("wxlink init"), "{e1}");
    assert!(e1.contains(missing_cfg_s), "{e1}");

    // 缺失 + --dry-run 放最前：stdout 是 ok=false/dry_run=true JSON，退出非零，绝不注入
    let r1_dry = run_access_cli(
        root,
        &[
            "send",
            "--dry-run",
            "wxid_someone",
            "hi",
            "--config",
            missing_cfg_s,
        ],
    );
    assert!(!r1_dry.status.success());
    let v1 = json_stdout(&r1_dry);
    assert!(!v1["ok"].as_bool().unwrap());
    assert!(v1["dry_run"].as_bool().unwrap());

    // 2. bot-config 解析失败：fail-closed
    let bad_cfg = root.join("bad-bot.toml");
    fs::write(&bad_cfg, "allow = [broken\n").unwrap();
    let bad_cfg_s = bad_cfg.to_str().unwrap();
    let r2 = run_access_cli(root, &["send", "wxid_someone", "hi", "--config", bad_cfg_s]);
    assert!(!r2.status.success());
    assert!(String::from_utf8_lossy(&r2.stderr).contains("无法读取 bot-config 的 allow 白名单"));

    // 3. bot-config 有效但 allow 不含目标：非 dry_run 与 dry_run 都拒绝
    let cfg = root.join("valid-bot.toml");
    fs::write(
        &cfg,
        wxlink_paths::DEFAULT_BOT_CONFIG_TOML.replace("allow = []", "allow = [\"wxid_friend_ok\"]"),
    )
    .unwrap();
    let cfg_s = cfg.to_str().unwrap();

    let r3 = run_access_cli(root, &["send", "wxid_stranger", "hi", "--config", cfg_s]);
    assert!(!r3.status.success());
    assert!(String::from_utf8_lossy(&r3.stderr).contains("白名单"));

    let r3_dry = run_access_cli(
        root,
        &[
            "send",
            "wxid_stranger",
            "--config",
            cfg_s,
            "hi",
            "--dry-run",
        ],
    );
    assert!(!r3_dry.status.success());
    let v3 = json_stdout(&r3_dry);
    assert!(!v3["ok"].as_bool().unwrap());
    assert!(v3["dry_run"].as_bool().unwrap());
    assert!(String::from_utf8_lossy(&r3_dry.stderr).contains("不在 allow 白名单内"));

    // 白名单内目标 + --dry-run：成功输出预检 JSON，退出 0
    let ok_dry = run_access_cli(
        root,
        &[
            "send",
            "wxid_friend_ok",
            "任意正文",
            "--config",
            cfg_s,
            "--dry-run",
        ],
    );
    assert!(ok_dry.status.success(), "{ok_dry:?}");
    let vok = json_stdout(&ok_dry);
    assert!(vok["ok"].as_bool().unwrap());
    assert!(vok["dry_run"].as_bool().unwrap());
    assert_eq!(vok["target"].as_str(), Some("wxid_friend_ok"));
    assert_eq!(vok["wxid"].as_str(), Some("wxid_friend_ok"));

    // 4. 参数错误：多余位置参数 / 未知 --flag 均非零退出且不进入发送
    for extra in [
        &["send", "wxid_friend_ok", "hi", "extra", "--config", cfg_s][..],
        &[
            "send",
            "wxid_friend_ok",
            "hi",
            "--unknown-flag",
            "--config",
            cfg_s,
        ][..],
    ] {
        let out = run_access_cli(root, extra);
        assert!(!out.status.success(), "{extra:?} 必须非零退出");
        assert!(!out.stderr.is_empty());
    }
}
