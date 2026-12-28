//! 离线重导出。不同来源只负责提供快照，过滤和输出共用一条路径。
use crate::sqlite::{
    has_table, load_sqlite_meta, read_sqlite_export_readonly, write_decoded_sqlite,
};
use crate::{ArchiveError, ArchiveFormat, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use wxlink_common::time::now_ts_and_text;
use wxlink_formats::{
    append_markdown, append_unique_csv, csv_max_time, dedup_and_sort_records, merge_snapshot,
    read_csv_watermark, read_html_bundle, read_json_bundle, read_markdown_watermark,
    render_markdown, write_csv_snapshot, write_html_snapshot, write_json_snapshot, ExportBundle,
    ExportBundleMeta, ExportRecord, MediaResolution,
};
/// 支持的导出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Sqlite,
    #[default]
    Html,
    Markdown,
    Json,
    Csv,
}

impl ExportFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Html => "html",
            Self::Markdown => "markdown",
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Sqlite => "db",
            Self::Html => "html",
            Self::Markdown => "md",
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }
}

/// 导出配置与筛选条件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportOptions {
    #[serde(default)]
    pub format: ExportFormat,
    /// 单会话时为输出文件路径（若指向已存在目录则自动命名）；多会话时为输出目录。
    pub out_path: PathBuf,
    /// 起始 Unix 秒级时间戳（含）。
    #[serde(default)]
    pub after_time: Option<i64>,
    /// 截止 Unix 秒级时间戳（含）。
    #[serde(default)]
    pub before_time: Option<i64>,
    /// 发送者过滤（匹配 wxid 或昵称子串，空 = 全部）。
    #[serde(default)]
    pub senders: Vec<String>,
    /// 消息类型过滤（如 text/image/file/quote，空 = 全部）。
    #[serde(default)]
    pub kinds: Vec<String>,
    /// 增量同步：从现有目标文件读取水印，仅拉取并合并新消息。
    #[serde(default)]
    pub incremental: bool,
    /// 非增量模式下目标文件已存在时是否允许覆盖。
    #[serde(default)]
    pub overwrite: bool,
}

/// 异步进度回调载荷。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportProgress {
    pub stage: String,
    pub target: String,
    pub target_index: usize,
    pub target_total: usize,
    pub rows_done: usize,
    pub rows_total: usize,
    pub message: String,
}

/// 单个会话的导出结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportTargetOutcome {
    pub target: String,
    pub wxid: String,
    pub display_name: String,
    pub format: String,
    pub out_path: String,
    pub rows: usize,
    pub new_rows: usize,
    pub media_ok: usize,
    pub media_missing: usize,
    pub media_v2_missing: usize,
    pub shards: Vec<String>,
    pub incremental_skipped: usize,
}

/// 一次批量/单会话导出的汇总报告。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportJobReport {
    pub targets: Vec<ExportTargetOutcome>,
    pub total_rows: usize,
    pub seconds: f64,
    pub canceled: bool,
    pub errors: Vec<String>,
}

fn is_canceled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/// 文件适配器只读已生成的快照。旧版原始表由有权补写的宿主单独处理。
pub fn reexport(
    source: &Path,
    opts: &ExportOptions,
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(ExportProgress),
) -> Result<ExportJobReport> {
    let format = ArchiveFormat::from_path(source)
        .ok_or_else(|| ArchiveError::Other(format!("不支持的快照来源: {}", source.display())))?;
    export_from_source(
        source,
        opts,
        cancel,
        on_progress,
        |path| {
            let bundle = match format {
                ArchiveFormat::Sqlite => return read_sqlite_export_readonly(path),
                ArchiveFormat::Json => read_json_bundle(path),
                ArchiveFormat::Html => read_html_bundle(path),
            }
            .map_err(ArchiveError::Other)?;
            Ok((bundle.meta, bundle.messages))
        },
        |_, _| Ok(None),
    )
}

/// 只有宿主能提供本机附件。目录和会话确定后初始化一次，随后只处理命中的记录。
pub type MediaResolver = Box<dyn FnMut(&ExportRecord) -> MediaResolution>;

/// 来源负责读取一份规范化快照。保留来源自身的错误类型，调用方无需依赖宿主服务。
pub fn export_from_source<E: From<ArchiveError>>(
    source: &Path,
    opts: &ExportOptions,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(ExportProgress),
    load: impl FnOnce(&Path) -> std::result::Result<(ExportBundleMeta, Vec<ExportRecord>), E>,
    init_media: impl FnOnce(&str, &Path) -> std::result::Result<Option<MediaResolver>, E>,
) -> std::result::Result<ExportJobReport, E> {
    let t0 = Instant::now();
    let canceled = || ExportJobReport {
        canceled: true,
        seconds: t0.elapsed().as_secs_f64(),
        ..Default::default()
    };
    let sqlite = matches!(
        ArchiveFormat::from_path(source),
        Some(ArchiveFormat::Sqlite)
    );
    on_progress(ExportProgress {
        stage: if sqlite {
            "read_sqlite"
        } else {
            "read_snapshot"
        }
        .into(),
        target: source.display().to_string(),
        target_index: 1,
        target_total: 1,
        message: if sqlite {
            "正在从离线数据库加载记录..."
        } else {
            "正在加载离线快照..."
        }
        .into(),
        ..Default::default()
    });
    // 进度回调也可以发起取消；旧库适配器可能补写文件，读取前就要检查。
    if is_canceled(cancel) {
        return Ok(canceled());
    }
    let (meta, all_records) = load(source)?;
    if is_canceled(cancel) {
        return Ok(canceled());
    }

    let filtered = apply_filters(all_records, opts);
    let session_wxid = if meta.session_wxid.is_empty() {
        "offline".to_owned()
    } else {
        meta.session_wxid.clone()
    };
    let display = if meta.session_display.is_empty() {
        session_wxid.clone()
    } else {
        meta.session_display.clone()
    };

    let out_file =
        resolve_output_target_path(&opts.out_path, false, &session_wxid, &display, opts.format);
    if out_file.exists()
        && source.exists()
        && source
            .canonicalize()
            .map_err(|e| ArchiveError::Other(e.to_string()))?
            == out_file
                .canonicalize()
                .map_err(|e| ArchiveError::Other(e.to_string()))?
    {
        return Err(ArchiveError::Other("重导出目标与来源相同，请指定其他文件".into()).into());
    }
    // 增量且目标已存在时，先按目标已有键去重再物化媒体；否则第二次增量会把已导出过的媒体全部重解密/重写。
    let incremental_existing = opts.incremental && out_file.exists();
    let (mut filtered, pre_skipped) = if incremental_existing {
        let (novel, skipped) = dedup_for_incremental_write(opts, &out_file, filtered)?;
        (novel, Some(skipped))
    } else {
        (filtered, None)
    };

    let mut media_ok = 0usize;
    let mut media_missing = 0usize;
    let mut media_v2_missing = 0usize;

    let media = init_media(&session_wxid, &out_file)?;
    let include_media = media.is_some();
    if let Some(mut resolve) = media {
        let total = filtered.len();
        for (i, rec) in filtered.iter_mut().enumerate() {
            if is_canceled(cancel) {
                return Ok(canceled());
            }
            if matches!(
                rec.kind.as_str(),
                "image" | "file" | "video" | "voice" | "emoji"
            ) {
                let res = resolve(rec);
                match res.status.as_str() {
                    "decrypted" | "copied" | "extracted_silk" | "thumb_only" => media_ok += 1,
                    "encrypted_v2_key_missing" => media_v2_missing += 1,
                    "not_downloaded" => media_missing += 1,
                    _ => {}
                }
                rec.media = Some(res);
            }
            if (i + 1) % 200 == 0 || i + 1 == total {
                on_progress(ExportProgress {
                    stage: "media".into(),
                    target: display.clone(),
                    target_index: 1,
                    target_total: 1,
                    rows_done: i + 1,
                    rows_total: total,
                    message: format!("正在处理离线媒体 {}/{}", i + 1, total),
                });
            }
        }
    }

    if is_canceled(cancel) {
        return Ok(canceled());
    }
    let shards = meta.shards.clone();
    let (final_count, new_count, skipped) =
        write_filtered(opts, &out_file, meta, filtered, include_media, pre_skipped)?;

    on_progress(ExportProgress {
        stage: "done".into(),
        target: display.clone(),
        target_index: 1,
        target_total: 1,
        rows_done: final_count,
        rows_total: final_count,
        message: format!("离线导出完成：{final_count} 条"),
    });

    Ok(ExportJobReport {
        targets: vec![ExportTargetOutcome {
            target: source.display().to_string(),
            wxid: session_wxid,
            display_name: display,
            format: opts.format.as_str().into(),
            out_path: out_file.display().to_string(),
            rows: final_count,
            new_rows: new_count,
            media_ok,
            media_missing,
            media_v2_missing,
            shards,
            incremental_skipped: skipped,
        }],
        total_rows: final_count,
        seconds: t0.elapsed().as_secs_f64(),
        canceled: false,
        errors: Vec::new(),
    })
}

/// 宿主已完成逐条解析时，复用离线过滤、元数据与格式写入。返回总数、新增数和跳过数。
pub fn export_records(
    opts: &ExportOptions,
    out_file: &Path,
    meta: ExportBundleMeta,
    records: Vec<ExportRecord>,
    include_media: bool,
) -> Result<(usize, usize, usize)> {
    write_filtered(
        opts,
        out_file,
        meta,
        apply_filters(records, opts),
        include_media,
        None,
    )
}

fn write_filtered(
    opts: &ExportOptions,
    out_file: &Path,
    mut meta: ExportBundleMeta,
    filtered: Vec<ExportRecord>,
    include_media: bool,
    pre_skipped: Option<usize>,
) -> Result<(usize, usize, usize)> {
    (meta.exported_ts, meta.exported_at) = now_ts_and_text();
    meta.total_messages = filtered.len();
    meta.max_create_time = filtered.iter().map(|r| r.create_time).max().unwrap_or(0);
    meta.max_sort_seq = filtered.iter().map(|r| r.sort_seq).max().unwrap_or(0);
    meta.filters = filters_json(opts, include_media);
    write_formatted_output(opts, out_file, meta, filtered, pre_skipped)
}

/// 增量且目标已存在时，用与 write_formatted_output 各增量分支完全相同的读取方式和键规则算出 novel 与 skipped。
/// 非增量（或目标尚不存在）不调用本函数，仍走 write_formatted_output 原逻辑，保持原有报告口径不变。
fn dedup_for_incremental_write(
    opts: &ExportOptions,
    out_file: &Path,
    filtered: Vec<ExportRecord>,
) -> Result<(Vec<ExportRecord>, usize)> {
    let batch = filtered.len();
    let novel = match opts.format {
        ExportFormat::Json | ExportFormat::Html => {
            // JSON/HTML 的增量分支直接读完整 bundle 的 messages 合并去重；
            // read_existing_watermark 对 JSON/HTML 特意返回空 seen，这里不能误用。
            let read = if opts.format == ExportFormat::Json {
                read_json_bundle
            } else {
                read_html_bundle
            };
            let prev = read(out_file).map_err(ArchiveError::Other)?;
            let mut seen: HashSet<String> =
                prev.messages.iter().map(ExportRecord::dedup_key).collect();
            let mut novel = filtered;
            novel.retain(|r| seen.insert(r.dedup_key()));
            novel
        }
        ExportFormat::Markdown => {
            let (_, mut seen) = read_existing_watermark(opts.format, out_file)?;
            let mut novel = filtered;
            novel.retain(|r| seen.insert(r.dedup_key()));
            novel
        }
        ExportFormat::Csv => {
            // append_unique_csv 只按 CSV 已有的 (shard, local_id) 剔除两键非空的记录：
            // 缺 shard/local_id 的记录原样保留，同批内相同 (shard, local_id) 也不互相剔除，所以这里不回插新键。
            // CSV 文件名列（shard）不含冒号分隔歧义，read_csv_watermark 的 key 格式与下方拼接一致。
            let (_, existing_ids) = read_csv_watermark(out_file).map_err(ArchiveError::Other)?;
            filtered
                .into_iter()
                .filter(|r| {
                    r.shard.is_empty()
                        || r.local_id.is_empty()
                        || !existing_ids.contains(&format!("{}:{}", r.shard, r.local_id))
                })
                .collect()
        }
        ExportFormat::Sqlite => {
            let (_, messages) = read_sqlite_export_readonly(out_file)?;
            let mut seen: HashSet<String> = messages.iter().map(ExportRecord::dedup_key).collect();
            let mut novel = filtered;
            novel.retain(|r| seen.insert(r.dedup_key()));
            novel
        }
    };
    let skipped = batch - novel.len();
    Ok((novel, skipped))
}

fn apply_filters(records: Vec<ExportRecord>, opts: &ExportOptions) -> Vec<ExportRecord> {
    let sender_needles: Vec<String> = opts
        .senders
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let kind_needles: Vec<String> = opts
        .kinds
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    records
        .into_iter()
        .filter(|r| {
            if let Some(after) = opts.after_time {
                if r.create_time < after {
                    return false;
                }
            }
            if let Some(before) = opts.before_time {
                if r.create_time > before {
                    return false;
                }
            }
            if !sender_needles.is_empty() {
                let wx = r.sender_wxid.to_ascii_lowercase();
                let dp = r.sender_display.to_ascii_lowercase();
                if !sender_needles
                    .iter()
                    .any(|n| wx.contains(n) || dp.contains(n))
                {
                    return false;
                }
            }
            if !kind_needles.is_empty() {
                let k = r.kind.to_ascii_lowercase();
                if !kind_needles.iter().any(|n| &k == n) {
                    return false;
                }
            }
            true
        })
        .collect()
}

pub fn read_existing_watermark(fmt: ExportFormat, path: &Path) -> Result<(i64, HashSet<String>)> {
    match fmt {
        ExportFormat::Sqlite => {
            let conn =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let meta = load_sqlite_meta(&conn);
            let mut seen = HashSet::new();
            if has_table(&conn, "decoded_messages") {
                let mut stmt =
                    conn.prepare("SELECT shard, local_id, sort_seq FROM decoded_messages")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let s: String = row.get(0)?;
                    let l: String = row.get(1)?;
                    let q: i64 = row.get(2)?;
                    seen.insert(format!("{s}:{l}:{q}"));
                    seen.insert(format!("{s}:{l}"));
                }
            }
            Ok((meta.max_create_time, seen))
        }
        ExportFormat::Json | ExportFormat::Html => {
            // 只有 SQLite 追加需要在这里保留键集合，完整快照在合并时统一去重。
            let read = if fmt == ExportFormat::Json {
                read_json_bundle
            } else {
                read_html_bundle
            };
            Ok((
                read(path)
                    .map_err(ArchiveError::Other)?
                    .meta
                    .max_create_time,
                HashSet::new(),
            ))
        }
        ExportFormat::Csv => Ok((
            csv_max_time(path).map_err(ArchiveError::Other)?,
            HashSet::new(),
        )),
        ExportFormat::Markdown => read_markdown_watermark(path).map_err(ArchiveError::Other),
    }
}

fn write_formatted_output(
    opts: &ExportOptions,
    out_file: &Path,
    mut meta: ExportBundleMeta,
    filtered: Vec<ExportRecord>,
    pre_skipped: Option<usize>,
) -> Result<(usize, usize, usize)> {
    if let Some(parent) = out_file.parent() {
        fs::create_dir_all(parent).map_err(|e| ArchiveError::Other(e.to_string()))?;
    }
    if out_file.exists() && !opts.incremental && !opts.overwrite {
        return Err(ArchiveError::Other(format!(
            "输出文件已存在，不覆盖: {}",
            out_file.display()
        )));
    }

    match opts.format {
        ExportFormat::Json | ExportFormat::Html => {
            let json = opts.format == ExportFormat::Json;
            let previous = if opts.incremental && out_file.exists() {
                let read = if json {
                    read_json_bundle
                } else {
                    read_html_bundle
                };
                Some(read(out_file).map_err(ArchiveError::Other)?)
            } else {
                None
            };
            let (bundle, added, skipped) =
                merge_snapshot(previous, meta, filtered).map_err(ArchiveError::Other)?;
            let write = if json {
                write_json_snapshot
            } else {
                write_html_snapshot
            };
            write(out_file, &bundle).map_err(ArchiveError::Other)?;
            Ok((bundle.messages.len(), added, pre_skipped.unwrap_or(skipped)))
        }
        ExportFormat::Csv if opts.incremental && out_file.exists() => {
            let batch = filtered.len();
            let added = append_unique_csv(out_file, filtered).map_err(ArchiveError::Other)?;
            Ok((added, added, pre_skipped.unwrap_or(batch - added)))
        }
        ExportFormat::Markdown if opts.incremental && out_file.exists() => {
            let (_, mut seen) = read_existing_watermark(opts.format, out_file)?;
            let batch = filtered.len();
            let mut novel = filtered;
            novel.retain(|r| seen.insert(r.dedup_key()));
            append_markdown(out_file, &meta, &novel).map_err(ArchiveError::Other)?;
            Ok((
                novel.len(),
                novel.len(),
                pre_skipped.unwrap_or(batch - novel.len()),
            ))
        }
        ExportFormat::Csv | ExportFormat::Markdown => {
            let batch = filtered.len();
            let ordered = dedup_and_sort_records(filtered);
            let total = ordered.len();
            if opts.format == ExportFormat::Csv {
                write_csv_snapshot(out_file, &ordered).map_err(ArchiveError::Other)?;
            } else {
                meta.total_messages = total;
                let txt = render_markdown(&ExportBundle {
                    schema_version: 2,
                    meta,
                    messages: ordered,
                });
                fs::write(out_file, txt).map_err(|e| ArchiveError::Other(e.to_string()))?;
            }
            Ok((total, total, batch - total))
        }
        ExportFormat::Sqlite => {
            if opts.incremental && out_file.exists() {
                let (old, messages) = read_sqlite_export_readonly(out_file)?;
                let previous = ExportBundle {
                    schema_version: old.schema_version,
                    meta: old,
                    messages,
                };
                let (bundle, added, skipped) =
                    merge_snapshot(Some(previous), meta, filtered).map_err(ArchiveError::Other)?;
                write_decoded_sqlite(out_file, &bundle.meta, &bundle.messages)?;
                return Ok((bundle.messages.len(), added, pre_skipped.unwrap_or(skipped)));
            }
            crate::writer::replace_snapshot(out_file, &meta, &filtered)?;
            Ok((filtered.len(), filtered.len(), 0))
        }
    }
}

pub fn resolve_output_target_path(
    base_out: &Path,
    multi: bool,
    wxid: &str,
    display: &str,
    fmt: ExportFormat,
) -> PathBuf {
    if multi || base_out.is_dir() {
        let safe_disp = sanitize_filename(if display.is_empty() { wxid } else { display });
        let safe_wxid = sanitize_filename(wxid);
        let fname = if safe_disp == safe_wxid {
            format!("{safe_disp}.{}", fmt.ext())
        } else {
            format!("{safe_disp}_{safe_wxid}.{}", fmt.ext())
        };
        return base_out.join(fname);
    }
    if base_out.extension().is_none() {
        base_out.with_extension(fmt.ext())
    } else {
        base_out.to_path_buf()
    }
}

fn filters_json(opts: &ExportOptions, include_media: bool) -> Value {
    json!({
        "after_time": opts.after_time,
        "before_time": opts.before_time,
        "senders": opts.senders,
        "kinds": opts.kinds,
        "include_media": include_media,
        "incremental": opts.incremental,
    })
}

// 文件名清洗属于离线基础文本工具；旧 `wxlink_archive::export::sanitize_filename`
// 路径保留为转发，避免已有调用方或 core 的再导出失效。
pub use wxlink_common::text::sanitize_filename;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};
    use wxlink_common::time::format_unix_ts;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p = std::env::temp_dir().join(format!(
                "wxlink_export_test_{tag}_{n}_{}",
                std::process::id()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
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

    #[test]
    fn incremental_html_and_json_merge_without_duplicates() {
        let tmp = TempDir::new("inc");
        let json_out = tmp.path().join("inc.json");
        let html_out = tmp.path().join("inc.html");

        let make_rec = |lid: &str, ts: i64, text: &str| ExportRecord {
            shard: "message_0.db".into(),
            local_id: lid.into(),
            sort_seq: ts,
            create_time: ts,
            time_text: format_unix_ts(ts),
            local_type: 1,
            kind: "text".into(),
            is_self: false,
            sender_id: "2".into(),
            sender_wxid: "wxid_a".into(),
            sender_display: "Alice".into(),
            text: text.into(),
            quote_text: None,
            detail: std::collections::BTreeMap::new(),
            media: None,
            error: None,
        };

        let meta = ExportBundleMeta {
            schema_version: 2,
            session_wxid: "wxid_a".into(),
            session_display: "Alice".into(),
            table_name: "Msg_a".into(),
            shards: vec!["message_0.db".into()],
            exported_at: "2026-12-09 08:00:00".into(),
            ..Default::default()
        };

        let initial = vec![make_rec("1", 100, "第一条")];
        let opts_json = ExportOptions {
            format: ExportFormat::Json,
            out_path: json_out.clone(),
            incremental: true,
            ..Default::default()
        };
        write_formatted_output(&opts_json, &json_out, meta.clone(), initial.clone(), None).unwrap();

        // 第二次带重复第一条 + 新第二条
        let batch2 = vec![
            make_rec("1", 100, "第一条"),
            make_rec("2", 200, "第二条"),
            make_rec("2", 200, "同批重复"),
        ];
        let (total, new_cnt, skipped) =
            write_formatted_output(&opts_json, &json_out, meta.clone(), batch2.clone(), None)
                .unwrap();
        assert_eq!(total, 2);
        assert_eq!(new_cnt, 1);
        assert_eq!(skipped, 2);

        let opts_html = ExportOptions {
            format: ExportFormat::Html,
            out_path: html_out.clone(),
            incremental: true,
            ..Default::default()
        };
        write_formatted_output(&opts_html, &html_out, meta.clone(), initial, None).unwrap();
        let (htot, hnew, hskip) =
            write_formatted_output(&opts_html, &html_out, meta.clone(), batch2.clone(), None)
                .unwrap();
        assert_eq!(htot, 2);
        assert_eq!(hnew, 1);
        assert_eq!(hskip, 2);
        for opts in [&opts_json, &opts_html] {
            let path = &opts.out_path;
            let before = fs::read(path).unwrap();
            let mut other = meta.clone();
            other.session_wxid = "other".into();
            assert!(write_formatted_output(opts, path, other, batch2.clone(), None).is_err());
            assert_eq!(fs::read(path).unwrap(), before);
        }
        for format in [ExportFormat::Csv, ExportFormat::Markdown] {
            let path = tmp.path().join(format!("inc.{}", format.ext()));
            let opts = ExportOptions {
                format,
                incremental: true,
                ..Default::default()
            };
            let mut first = meta.clone();
            first.max_create_time = 100;
            write_formatted_output(
                &opts,
                &path,
                first,
                vec![make_rec("1", 100, "第一条")],
                None,
            )
            .unwrap();
            assert_eq!(
                write_formatted_output(&opts, &path, meta.clone(), batch2.clone(), None).unwrap(),
                (1, 1, 2)
            );
        }
    }

    fn media_test_rec(id: &str, ts: i64, kind: &str) -> ExportRecord {
        ExportRecord {
            shard: "message_0.db".into(),
            local_id: id.into(),
            sort_seq: ts,
            create_time: ts,
            time_text: format_unix_ts(ts),
            local_type: if kind == "image" { 3 } else { 49 },
            kind: kind.into(),
            is_self: false,
            sender_id: "2".into(),
            sender_wxid: "wxid_sender".into(),
            sender_display: "Sender".into(),
            text: format!("附件消息-{id}"),
            quote_text: None,
            detail: std::collections::BTreeMap::new(),
            media: None,
            error: None,
        }
    }

    fn counting_media_init(
        calls: Arc<AtomicUsize>,
    ) -> impl FnOnce(&str, &Path) -> std::result::Result<Option<MediaResolver>, ArchiveError> {
        move |_session, _path| {
            let counter = calls.clone();
            let resolver: MediaResolver = Box::new(move |rec: &ExportRecord| {
                counter.fetch_add(1, Ordering::SeqCst);
                MediaResolution {
                    status: "decrypted".into(),
                    rel_path: format!("media/{}.bin", rec.local_id),
                    mime: "application/octet-stream".into(),
                    size: 32,
                    source_path: String::new(),
                }
            });
            Ok(Some(resolver))
        }
    }

    #[test]
    fn incremental_media_resolver_only_processes_novel_records() {
        let tmp = TempDir::new("inc_media_once");
        let source_path = tmp.path().join("offline-source.json");
        let formats = [
            ExportFormat::Json,
            ExportFormat::Html,
            ExportFormat::Markdown,
            ExportFormat::Csv,
            ExportFormat::Sqlite,
        ];
        let meta = ExportBundleMeta {
            schema_version: 2,
            session_wxid: "wxid_media_test".into(),
            session_display: "媒体测试".into(),
            table_name: "Msg_media".into(),
            shards: vec!["message_0.db".into()],
            ..Default::default()
        };
        let initial: Vec<ExportRecord> = (1..=5i32)
            .map(|i| {
                let ts = 1_700_000_000 + i64::from(i);
                let kind = if i % 2 == 0 { "file" } else { "image" };
                media_test_rec(&i.to_string(), ts, kind)
            })
            .collect();
        let source_records = Arc::new(Mutex::new(initial));

        for (idx, format) in formats.into_iter().enumerate() {
            let out_file = tmp.path().join(format!("out-{idx}.{}", format.ext()));
            let opts = ExportOptions {
                format,
                out_path: out_file.clone(),
                incremental: true,
                ..Default::default()
            };
            let calls = Arc::new(AtomicUsize::new(0));

            // ① 首次导出 5 条媒体记录：resolver 被调用 5 次。
            let rep1 = export_from_source::<ArchiveError>(
                &source_path,
                &opts,
                None,
                |_| {},
                {
                    let src = source_records.clone();
                    let m = meta.clone();
                    move |_p| {
                        let recs = src.lock().unwrap().clone();
                        Ok((m, recs))
                    }
                },
                counting_media_init(calls.clone()),
            )
            .unwrap();
            let t1 = &rep1.targets[0];
            assert_eq!(
                calls.load(Ordering::SeqCst),
                5,
                "首轮应解析 5 条媒体: {format:?}"
            );
            assert_eq!((t1.new_rows, t1.incremental_skipped), (5, 0), "{format:?}");
            assert_eq!(t1.media_ok, 5);

            // ② 同一批来源第二次增量：resolver 新增调用 0 次、skipped=5、new_count=0，内容不重复。
            let bytes_after_first = fs::read(&out_file).unwrap();
            let rep2 = export_from_source::<ArchiveError>(
                &source_path,
                &opts,
                None,
                |_| {},
                {
                    let src = source_records.clone();
                    let m = meta.clone();
                    move |_p| {
                        let recs = src.lock().unwrap().clone();
                        Ok((m, recs))
                    }
                },
                counting_media_init(calls.clone()),
            )
            .unwrap();
            let t2 = &rep2.targets[0];
            assert_eq!(
                calls.load(Ordering::SeqCst),
                5,
                "第二次增量不应重复 resolve 已导出媒体: {format:?}"
            );
            assert_eq!((t2.new_rows, t2.incremental_skipped), (0, 5), "{format:?}");
            assert_eq!(t2.media_ok, 0);
            match format {
                ExportFormat::Json => {
                    assert_eq!(read_json_bundle(&out_file).unwrap().messages.len(), 5);
                }
                ExportFormat::Html => {
                    assert_eq!(read_html_bundle(&out_file).unwrap().messages.len(), 5);
                }
                ExportFormat::Sqlite => {
                    let (_, rows) = read_sqlite_export_readonly(&out_file).unwrap();
                    assert_eq!(rows.len(), 5);
                }
                ExportFormat::Markdown | ExportFormat::Csv => {
                    assert_eq!(
                        fs::read(&out_file).unwrap(),
                        bytes_after_first,
                        "无新增时文件内容不应重复追加: {format:?}"
                    );
                }
            }

            // ③ 来源追加 2 条新媒体再增量：resolver 只多调 2 次、new_count=2、skipped=5。
            {
                let mut guard = source_records.lock().unwrap();
                guard.push(media_test_rec("101", 1_700_000_101, "image"));
                guard.push(media_test_rec("102", 1_700_000_102, "file"));
            }
            let rep3 = export_from_source::<ArchiveError>(
                &source_path,
                &opts,
                None,
                |_| {},
                {
                    let src = source_records.clone();
                    let m = meta.clone();
                    move |_p| {
                        let recs = src.lock().unwrap().clone();
                        Ok((m, recs))
                    }
                },
                counting_media_init(calls.clone()),
            )
            .unwrap();
            let t3 = &rep3.targets[0];
            assert_eq!(
                calls.load(Ordering::SeqCst),
                7,
                "第三次增量只应多处理新增的 2 条媒体: {format:?}"
            );
            assert_eq!((t3.new_rows, t3.incremental_skipped), (2, 5), "{format:?}");
            assert_eq!(t3.media_ok, 2);
            match format {
                ExportFormat::Json => {
                    assert_eq!(read_json_bundle(&out_file).unwrap().messages.len(), 7);
                }
                ExportFormat::Html => {
                    assert_eq!(read_html_bundle(&out_file).unwrap().messages.len(), 7);
                }
                ExportFormat::Sqlite => {
                    let (_, rows) = read_sqlite_export_readonly(&out_file).unwrap();
                    assert_eq!(rows.len(), 7);
                }
                ExportFormat::Markdown | ExportFormat::Csv => {
                    let txt = fs::read_to_string(&out_file).unwrap();
                    assert_eq!(txt.matches("附件消息-").count(), 7, "{format:?}");
                    assert_eq!(txt.matches("附件消息-101").count(), 1);
                    assert_eq!(txt.matches("附件消息-102").count(), 1);
                }
            }

            // 每个格式独立准备初始来源，避免上一格式的 101/102 残留影响下一格式首轮计数。
            {
                let mut guard = source_records.lock().unwrap();
                guard.retain(|r| r.local_id != "101" && r.local_id != "102");
            }
        }
    }
}
