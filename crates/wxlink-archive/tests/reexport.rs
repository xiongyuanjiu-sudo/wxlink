//! 只使用公开入口，验证更换来源不需要更换过滤、写入或进度处理代码。
use std::{fs, path::PathBuf, sync::atomic::AtomicBool};
use wxlink_archive::{
    export::{export_from_source, export_records, reexport, ExportFormat, ExportOptions},
    sqlite::{read_sqlite_export_readonly, write_decoded_sqlite},
    ArchiveError,
};
use wxlink_formats::{
    read_json_bundle, write_json_snapshot, ExportBundle, ExportBundleMeta, ExportRecord,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("wxlink-reexport-{tag}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn snapshot() -> ExportBundle {
    let messages = [
        (9, "甲", "text"),
        (10, "甲", "text"),
        (11, "乙", "text"),
        (12, "甲", "image"),
        (13, "甲", "text"),
        (14, "甲", "text"),
    ]
    .into_iter()
    .map(|(ts, name, kind)| ExportRecord {
        shard: "demo".into(),
        local_id: ts.to_string(),
        sort_seq: ts,
        create_time: ts,
        time_text: ts.to_string(),
        local_type: if kind == "image" { 3 } else { 1 },
        kind: kind.into(),
        is_self: false,
        sender_id: name.into(),
        sender_wxid: format!("user_{name}"),
        sender_display: name.into(),
        text: format!("记录{ts}"),
        quote_text: Some("引用".into()),
        detail: Default::default(),
        media: None,
        error: None,
    })
    .collect();
    ExportBundle {
        schema_version: 2,
        meta: ExportBundleMeta {
            schema_version: 2,
            session_wxid: "demo".into(),
            session_display: "讨论组".into(),
            shards: vec!["demo".into()],
            ..Default::default()
        },
        messages,
    }
}

#[test]
fn json_and_sqlite_drive_the_same_filtered_export() {
    let dir = Fixture::new("sources");
    let json = dir.0.join("input.json");
    let db = dir.0.join("input.db");
    let bundle = snapshot();
    write_json_snapshot(&json, &bundle).unwrap();
    write_decoded_sqlite(&db, &bundle.meta, &bundle.messages).unwrap();
    let mut results = Vec::new();
    let opts = ExportOptions {
        format: ExportFormat::Json,
        after_time: Some(10),
        before_time: Some(13),
        senders: vec![" USER_甲 ".into()],
        kinds: vec!["TEXT".into()],
        ..Default::default()
    };
    for (index, source) in [&json, &db].into_iter().enumerate() {
        let original = fs::read(source).unwrap();
        let opts = ExportOptions {
            out_path: dir.0.join(format!("out-{index}.json")),
            ..opts.clone()
        };
        let mut progress = Vec::new();
        let report = reexport(source, &opts, None, |p| progress.push(p)).unwrap();
        assert_eq!(report.total_rows, 2);
        assert_eq!(report.targets[0].new_rows, 2);
        assert_eq!(report.targets[0].wxid, "demo");
        assert_eq!(progress.last().unwrap().stage, "done");
        assert_eq!(progress.last().unwrap().rows_done, 2);
        let saved = read_json_bundle(&opts.out_path).unwrap();
        assert_eq!(saved.meta.max_create_time, 13);
        assert_eq!(
            saved
                .messages
                .iter()
                .map(|r| r.create_time)
                .collect::<Vec<_>>(),
            [10, 13]
        );
        results.push(serde_json::to_value(saved.messages).unwrap());
        assert_eq!(fs::read(source).unwrap(), original);
    }
    assert_eq!(results[0], results[1]);
    // 实时适配器也使用此入口；在这里直接提供规范化记录，无需启动任何宿主。
    let output = dir.0.join("records.json");
    assert_eq!(
        export_records(&opts, &output, bundle.meta, bundle.messages, false).unwrap(),
        (2, 2, 0)
    );
    let saved = read_json_bundle(&output).unwrap();
    assert_eq!(results[0], serde_json::to_value(saved.messages).unwrap());
}

#[test]
fn failed_or_canceled_load_never_replaces_existing_output() {
    let dir = Fixture::new("failure");
    let source = dir.0.join("source.json");
    write_json_snapshot(&source, &snapshot()).unwrap();
    let original = fs::read(&source).unwrap();
    let mut opts = ExportOptions {
        format: ExportFormat::Json,
        out_path: source.clone(),
        overwrite: true,
        ..Default::default()
    };
    assert!(reexport(&source, &opts, None, |_| {}).is_err());
    assert_eq!(fs::read(&source).unwrap(), original);
    opts.out_path = dir.0.join("existing.json");
    fs::write(&opts.out_path, b"keep").unwrap();
    let canceled = AtomicBool::new(true);
    let report = export_from_source::<ArchiveError>(
        &source,
        &opts,
        Some(&canceled),
        |_| {},
        |_| panic!("取消后不应读取"),
        |_, _| panic!("取消后不应准备附件"),
    )
    .unwrap();
    assert!(report.canceled);
    let error = export_from_source(
        &source,
        &opts,
        None,
        |_| {},
        |_| Err(ArchiveError::Other("来源不可用".into())),
        |_, _| panic!("读取失败后不应准备附件"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "来源不可用");
    assert_eq!(fs::read(&opts.out_path).unwrap(), b"keep");
}

#[test]
fn switching_sources_preserves_history_and_rejects_other_sessions() {
    let dir = Fixture::new("merge");
    let json = dir.0.join("source.json");
    let db = dir.0.join("source.db");
    let mut bundle = snapshot();
    write_json_snapshot(&json, &bundle).unwrap();
    write_decoded_sqlite(&db, &bundle.meta, &bundle.messages).unwrap();
    let mut opts = ExportOptions {
        format: ExportFormat::Sqlite,
        out_path: dir.0.join("out.db"),
        incremental: true,
        before_time: Some(11),
        ..Default::default()
    };
    assert_eq!(reexport(&json, &opts, None, |_| {}).unwrap().total_rows, 3);
    opts.before_time = None;
    opts.after_time = Some(11);
    let rep = reexport(&db, &opts, None, |_| {}).unwrap();
    let target = &rep.targets[0];
    assert_eq!(
        (target.rows, target.new_rows, target.incremental_skipped),
        (6, 3, 1)
    );
    assert_eq!(
        reexport(&db, &opts, None, |_| {}).unwrap().targets[0].new_rows,
        0
    );
    let (_, rows) = read_sqlite_export_readonly(&opts.out_path).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.create_time).collect::<Vec<_>>(),
        [9, 10, 11, 12, 13, 14]
    );
    let before = fs::read(&opts.out_path).unwrap();
    bundle.meta.session_wxid = "other".into();
    write_json_snapshot(&json, &bundle).unwrap();
    assert!(reexport(&json, &opts, None, |_| {}).is_err());
    assert_eq!(fs::read(&opts.out_path).unwrap(), before);

    // 显式覆盖应生成独立的新库，不继承旧文件中与快照无关的表。
    rusqlite::Connection::open(&opts.out_path)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated(id INTEGER)")
        .unwrap();
    opts.incremental = false;
    opts.overwrite = true;
    reexport(&json, &opts, None, |_| {}).unwrap();
    let (meta, rows) = read_sqlite_export_readonly(&opts.out_path).unwrap();
    assert_eq!(meta.session_wxid, "other");
    assert_eq!(rows.len(), 4);
    let conn = rusqlite::Connection::open(&opts.out_path).unwrap();
    assert!(!wxlink_archive::sqlite::has_table(&conn, "unrelated"));
}

#[test]
fn injected_reader_and_media_resolver_only_process_selected_rows() {
    let dir = Fixture::new("memory");
    let opts = ExportOptions {
        format: ExportFormat::Html,
        out_path: dir.0.join("saved.html"),
        kinds: vec!["image".into()],
        ..Default::default()
    };
    let report = export_from_source::<ArchiveError>(
        &dir.0.join("memory"),
        &opts,
        None,
        |_| {},
        |_| {
            let bundle = snapshot();
            Ok((bundle.meta, bundle.messages))
        },
        |session, path| {
            assert_eq!(session, "demo");
            assert_eq!(path, opts.out_path);
            Ok(Some(Box::new(|row| {
                assert_eq!(row.local_id, "12");
                wxlink_formats::MediaResolution {
                    status: "not_downloaded".into(),
                    ..Default::default()
                }
            })))
        },
    )
    .unwrap();
    assert_eq!(report.targets[0].media_missing, 1);
    let csv = ExportOptions {
        format: ExportFormat::Csv,
        out_path: dir.0.join("out.csv"),
        ..Default::default()
    };
    let canceled = AtomicBool::new(true);
    assert!(
        reexport(&opts.out_path, &csv, Some(&canceled), |_| {})
            .unwrap()
            .canceled
    );
    assert!(!csv.out_path.exists());
    assert_eq!(
        reexport(&opts.out_path, &csv, None, |_| {})
            .unwrap()
            .total_rows,
        1
    );
    let saved = fs::read_to_string(&csv.out_path).unwrap();
    assert!(saved.contains("记录12"));
    assert!(!saved.contains("记录13"));
}
