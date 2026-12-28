//! 导出宿主：实时会话、旧库补写、本机媒体和兼容入口。规范化记录交给归档库处理。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{types::ValueRef, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wxlink_archive::sqlite::{
    has_table, load_decoded_messages_table, load_sqlite_meta, write_snapshot_tables,
};
pub use wxlink_message::contact::ContactSnapshot;

use crate::contact::Contact;
use crate::error::{Result, WxError};
use crate::export_fmt::{
    dedup_and_sort_records, format_unix_ts, now_ts_and_text, ExportBundleMeta, ExportRecord,
};
use crate::media::{
    find_account_dir, find_v2_image_key_in_process, parse_aes16_key, MediaIndex, MediaOutput,
};
use crate::sender::{SenderMap, PROBE_NAME2ID};
use crate::service::{dump_cell_to_rusqlite, looks_like_wxid, Service};
use crate::session::table_of;
use crate::wechat;
pub use offline::{ExportJobReport, ExportProgress, ExportTargetOutcome};
use wxlink_archive::export as offline;

/// 旧接口保留 `parse` 的 WxError 返回值；输出格式与扩展名由归档库决定。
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
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sqlite" | "db" => Ok(Self::Sqlite),
            "html" | "htm" => Ok(Self::Html),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            other => Err(WxError::Other(format!(
                "不支持的导出格式: {other}（可选: sqlite, html, markdown, json, csv）"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        offline::ExportFormat::from(self).as_str()
    }
    pub fn ext(self) -> &'static str {
        offline::ExportFormat::from(self).ext()
    }
}

/// 导出配置与筛选条件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportOptions {
    #[serde(default)]
    pub format: ExportFormat,
    /// 要导出的会话列表（备注 / 昵称 / wxid）；离线 `.db` 重导出时可为空。
    #[serde(default)]
    pub targets: Vec<String>,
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
    /// 是否解析并复制/解密本地图片、文件、视频与语音。
    #[serde(default)]
    pub include_media: bool,
    /// 增量同步：从现有目标文件读取水印，仅拉取并合并新消息。
    #[serde(default)]
    pub incremental: bool,
    /// 非增量模式下目标文件已存在时是否允许覆盖。
    #[serde(default)]
    pub overwrite: bool,
    /// 显式指定微信账号根目录（`xwechat_files\wxid_...`），离线导出媒体时尤为有用。
    #[serde(default)]
    pub xwechat_dir: Option<PathBuf>,
    /// 显式传入账号图片 V2 AES-128 密钥（16 字符 ASCII 或 32 位 hex）。
    #[serde(default)]
    pub img_key: Option<String>,
    /// 从已导出的明文 `.db` 文件离线转换/再导出，无需运行微信。
    #[serde(default)]
    pub from_db: Option<PathBuf>,
}

impl From<ExportFormat> for offline::ExportFormat {
    fn from(fmt: ExportFormat) -> Self {
        match fmt {
            ExportFormat::Sqlite => Self::Sqlite,
            ExportFormat::Html => Self::Html,
            ExportFormat::Markdown => Self::Markdown,
            ExportFormat::Json => Self::Json,
            ExportFormat::Csv => Self::Csv,
        }
    }
}

// 宿主参数保留在原接口，归档层无需知道账号目录、图片密钥或实时目标。
impl From<&ExportOptions> for offline::ExportOptions {
    fn from(opts: &ExportOptions) -> Self {
        Self {
            format: opts.format.into(),
            out_path: opts.out_path.clone(),
            after_time: opts.after_time,
            before_time: opts.before_time,
            senders: opts.senders.clone(),
            kinds: opts.kinds.clone(),
            incremental: opts.incremental,
            overwrite: opts.overwrite,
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
    offline::resolve_output_target_path(base_out, multi, wxid, display, fmt.into())
}

fn is_canceled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/// 明确区分会话标识、显示名与账号，避免多个相邻字符串错位。
pub struct SnapshotSource<'a> {
    pub table: &'a str,
    pub session_wxid: &'a str,
    pub session_display: &'a str,
    pub own_wxid: Option<&'a str>,
    pub shards: &'a [String],
}

/// 在已有明文导出库中写入 `_wxlink_meta`、`_wxlink_contacts`、`_wxlink_senders` 与 `decoded_messages`，
/// 保留原始 `"{table}"` 不变；可供在线导出与旧版 `.db` 补全复用。
pub fn enrich_exported_sqlite(
    svc_opt: Option<&Service>,
    db_path: &Path,
    source: SnapshotSource<'_>,
    mut media_export: Option<(&mut MediaIndex, &MediaOutput)>,
) -> Result<Vec<ExportRecord>> {
    let SnapshotSource {
        table,
        session_wxid,
        session_display,
        own_wxid,
        shards,
    } = source;
    let conn =
        Connection::open(db_path).map_err(|e| WxError::Other(format!("打开导出库失败: {e}")))?;

    let mut existing_contacts = load_sqlite_contacts(&conn);
    let mut existing_senders = load_sqlite_senders(&conn);

    // 读取原始行
    let raw_rows = read_raw_msg_rows(&conn, table)?;

    // 若在线服务可用，补全所有分片的 (shard, real_sender_id) -> wxid 以及联系人显示名
    let mut own = own_wxid.map(String::from).or_else(|| {
        existing_senders
            .values()
            .find(|(wx, is_s, _)| *is_s && !wx.is_empty())
            .map(|(wx, _, _)| wx.clone())
    });
    if let Some(svc) = svc_opt {
        if own.is_none() {
            own = crate::sender::own_wxid(svc);
        }
        resolve_senders_online(svc, &raw_rows, &mut existing_senders, own.as_deref());
    }

    // 第一遍先做 XML/zstd 解码，收集出现过的所有 wxid 用于查 contact.db
    let sender_map = build_sender_map(own.as_deref(), &existing_senders);
    let mut need_wxids: BTreeSet<String> = BTreeSet::new();
    if !session_wxid.is_empty() {
        need_wxids.insert(session_wxid.to_string());
    }
    if let Some(o) = &own {
        need_wxids.insert(o.clone());
    }
    for (wxid, _, _) in existing_senders.values() {
        if !wxid.is_empty() {
            need_wxids.insert(wxid.clone());
        }
    }

    let mut preliminary: Vec<(RawMsgRow, crate::parse::ParsedMessage, String, bool)> =
        Vec::with_capacity(raw_rows.len());
    for raw in raw_rows {
        let mapped_wxid = sender_map.username(&raw.shard, raw.sender_id).to_string();
        let known_sender = (!mapped_wxid.is_empty()).then_some(mapped_wxid.as_str());
        let p = crate::parse::parse_message_with_sender(raw.local_type, &raw.content, known_sender);
        let stored_is_self = existing_senders
            .get(&(raw.shard.clone(), raw.sender_id))
            .map(|(_, s, _)| *s)
            .unwrap_or(false);
        let is_self = stored_is_self
            || if raw.sender_id > 0 {
                sender_map.is_self(&raw.shard, raw.sender_id)
                    || own
                        .as_deref()
                        .map(|o| !o.is_empty() && mapped_wxid == o)
                        .unwrap_or(false)
            } else {
                false
            };
        let sender_wxid = p
            .group_sender
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or(mapped_wxid);
        if !sender_wxid.is_empty() {
            need_wxids.insert(sender_wxid.clone());
        }
        preliminary.push((raw, p, sender_wxid, is_self));
    }

    if let Some(svc) = svc_opt {
        let room_opt = (!session_wxid.is_empty()).then_some(session_wxid);
        fetch_contacts_online_for_room(svc, room_opt, &need_wxids, &mut existing_contacts);
        if let Some((idx, _)) = &mut media_export {
            let md5s: Vec<String> = preliminary
                .iter()
                .filter_map(|(_, p, _, _)| {
                    p.detail
                        .get("md5")
                        .or_else(|| p.detail.get("file_md5"))
                        .or_else(|| p.detail.get("cdnthumbmd5"))
                        .cloned()
                })
                .collect();
            idx.enrich_for_md5s(svc, &md5s);
        }
    }

    // 构造规范化 ExportRecord，并在需要时物化媒体
    let mut records = Vec::with_capacity(preliminary.len());
    let mut max_create_time = 0i64;
    let mut max_sort_seq = 0i64;
    let mut max_local_id = 0i64;

    for (raw, p, sender_wxid, is_self) in preliminary {
        max_create_time = max_create_time.max(raw.create_time);
        max_sort_seq = max_sort_seq.max(raw.sort_seq);
        if let Ok(lid) = raw.local_id.parse::<i64>() {
            max_local_id = max_local_id.max(lid);
        }

        let is_sys = crate::msgtype::decode(raw.local_type).base == 10000;
        let sender_display = if is_sys {
            String::new()
        } else if is_self {
            "我".to_string()
        } else if let Some(snap) = existing_contacts.get(&sender_wxid) {
            snap.display()
        } else if let Some((_, _, disp)) = existing_senders.get(&(raw.shard.clone(), raw.sender_id))
        {
            if !disp.is_empty() {
                disp.clone()
            } else {
                fallback_sender_display(&sender_wxid, raw.sender_id)
            }
        } else {
            fallback_sender_display(&sender_wxid, raw.sender_id)
        };

        let media = if let Some((idx, output)) = &mut media_export {
            let res = idx.resolve_message(&p, &raw.local_id, raw.create_time, output, svc_opt);
            if res.status.is_empty() && res.rel_path.is_empty() {
                None
            } else {
                Some(res)
            }
        } else {
            None
        };

        records.push(ExportRecord {
            shard: raw.shard,
            local_id: raw.local_id,
            sort_seq: raw.sort_seq,
            create_time: raw.create_time,
            time_text: format_unix_ts(raw.create_time),
            local_type: raw.local_type,
            kind: p.kind,
            is_self,
            sender_id: raw.sender_id.to_string(),
            sender_wxid,
            sender_display,
            text: p.text,
            quote_text: p.quote,
            detail: p.detail,
            media,
            error: p.error,
        });
    }

    let records = dedup_and_sort_records(records);
    let (_, exported_at) = now_ts_and_text();

    // 写入元数据与解码视图表
    write_snapshot_tables(
        &conn,
        &ExportBundleMeta {
            session_wxid: session_wxid.to_owned(),
            session_display: session_display.to_owned(),
            own_wxid: own.unwrap_or_default(),
            table_name: table.to_owned(),
            shards: shards.to_vec(),
            exported_at,
            max_create_time,
            max_sort_seq,
            ..Default::default()
        },
        max_local_id,
        &existing_contacts,
        &existing_senders,
        &records,
    )?;

    Ok(records)
}

/// 只读加载一份已导出的 `.db`（要求库内已有 `decoded_messages`）。
///
/// # 为什么和 `read_or_decode_sqlite_export` 分开
///
/// 后者兼容只有原始 `Msg_*` 表的旧库，会在原文件里补写解码表。
/// 归档检索/静态站点面对的是用户已经整理好的归档文件，不应该因为
/// “看一眼/搜一下”就改动文件内容，所以这里用只读连接、缺表直接报错。
pub fn read_sqlite_export_readonly(
    db_path: &Path,
) -> Result<(ExportBundleMeta, Vec<ExportRecord>)> {
    wxlink_archive::sqlite::read_sqlite_export_readonly(db_path).map_err(Into::into)
}

/// 从已导出的 `.db` 文件离线加载记录；若库内没有 `decoded_messages`，自动现场从原始表解码。
pub fn read_or_decode_sqlite_export(
    db_path: &Path,
) -> Result<(ExportBundleMeta, Vec<ExportRecord>)> {
    if !db_path.is_file() {
        return Err(WxError::Other(format!(
            "离线数据库不存在: {}",
            db_path.display()
        )));
    }
    let conn =
        Connection::open(db_path).map_err(|e| WxError::Other(format!("打开离线库失败: {e}")))?;

    let mut meta = load_sqlite_meta(&conn);
    if has_table(&conn, "decoded_messages") {
        let recs = load_decoded_messages_table(&conn)?;
        if meta.total_messages == 0 {
            meta.total_messages = recs.len();
        }
        return Ok((meta, recs));
    }

    // 兼容旧版仅导出了 raw Msg_* 表的 .db
    let raw_table = if !meta.table_name.is_empty() && has_table(&conn, &meta.table_name) {
        meta.table_name.clone()
    } else {
        find_first_msg_table(&conn).ok_or_else(|| {
            WxError::Database("数据库既没有 decoded_messages，也找不到 Msg_* 原始表".into())
        })?
    };
    meta.table_name = raw_table.clone();

    let own_ref = (!meta.own_wxid.is_empty()).then_some(meta.own_wxid.as_str());
    let records = enrich_exported_sqlite(
        None,
        db_path,
        SnapshotSource {
            table: &raw_table,
            session_wxid: &meta.session_wxid,
            session_display: &meta.session_display,
            own_wxid: own_ref,
            shards: &meta.shards,
        },
        None,
    )?;
    meta = load_sqlite_meta(&conn);
    Ok((meta, records))
}

/// 纯离线把 `.db` 转换成 HTML / Markdown / JSON / CSV 或过滤后的子集 `.db`。
pub fn export_from_sqlite<F>(
    opts: &ExportOptions,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<ExportJobReport>
where
    F: FnMut(ExportProgress),
{
    let db_path = opts
        .from_db
        .as_deref()
        .ok_or_else(|| WxError::Other("未指定离线来源数据库 from_db".into()))?;
    offline::export_from_source(
        db_path,
        &opts.into(),
        cancel,
        on_progress,
        |path| {
            let (mut meta, records) = read_or_decode_sqlite_export(path)?;
            if meta.session_wxid.is_empty() {
                meta.session_wxid = opts.targets.first().cloned().unwrap_or_default();
            }
            Ok((meta, records))
        },
        |session, out| {
            if !opts.include_media {
                return Ok(None);
            }
            let acct = find_account_dir(opts.xwechat_dir.as_deref());
            let key = parse_opt_key(opts.img_key.as_deref())?;
            let mut idx = MediaIndex::build(acct.as_deref(), session, key);
            let output = media_output(out);
            Ok(Some(Box::new(move |rec| {
                let pm = crate::parse::ParsedMessage {
                    kind: rec.kind.clone(),
                    text: rec.text.clone(),
                    detail: rec.detail.clone(),
                    quote: rec.quote_text.clone(),
                    group_sender: None,
                    error: rec.error.clone(),
                };
                idx.resolve_message(&pm, &rec.local_id, rec.create_time, &output, None)
            })))
        },
    )
}

/// 在线导出（支持单会话与批量多会话、筛选、增量同步、`.dat` 解密与后台进度回调）。
pub fn export_with_service<F>(
    svc: &Service,
    opts: &ExportOptions,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<ExportJobReport>
where
    F: FnMut(ExportProgress),
{
    if opts.from_db.is_some() {
        return export_from_sqlite(opts, cancel, on_progress);
    }
    if opts.targets.is_empty() {
        return Err(WxError::Other("至少需要指定一个导出会话 target".into()));
    }

    let t0 = Instant::now();
    let multi = opts.targets.len() > 1 || opts.out_path.is_dir();
    let acct_dir = if opts.include_media {
        if opts.xwechat_dir.is_some() {
            find_account_dir(opts.xwechat_dir.as_deref())
        } else {
            svc.read_account_root().or_else(|| find_account_dir(None))
        }
    } else {
        None
    };
    let mut cached_v2_key = parse_opt_key(opts.img_key.as_deref())?;
    let mut v2_probed = false;

    let mut report = ExportJobReport::default();
    let total_targets = opts.targets.len();

    for (idx, target) in opts.targets.iter().enumerate() {
        if is_canceled(cancel) {
            report.canceled = true;
            break;
        }
        on_progress(ExportProgress {
            stage: "discover".into(),
            target: target.clone(),
            target_index: idx + 1,
            target_total: total_targets,
            rows_done: 0,
            rows_total: 0,
            message: format!("正在解析会话 ({}/{total_targets}): {target}", idx + 1),
        });

        let resolved = match resolve_target_with_display(svc, target) {
            Ok(v) => v,
            Err(e) => {
                if total_targets == 1 {
                    return Err(e);
                }
                report.errors.push(format!("{target}: {e}"));
                continue;
            }
        };

        let table = table_of(&resolved.wxid);
        let shards = match svc.shards_of(&table) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => {
                let err = WxError::Database(format!("没有任何已打开的库包含表 {table}"));
                if total_targets == 1 {
                    return Err(err);
                }
                report.errors.push(format!("{target}: {err}"));
                continue;
            }
            Err(e) => {
                if total_targets == 1 {
                    return Err(e);
                }
                report.errors.push(format!("{target}: {e}"));
                continue;
            }
        };

        let out_file = resolve_output_target_path(
            &opts.out_path,
            multi,
            &resolved.wxid,
            &resolved.display,
            opts.format,
        );

        let mut outcome = match export_single_live_target(
            svc,
            opts,
            &resolved,
            &table,
            &shards,
            &out_file,
            acct_dir.as_deref(),
            &mut cached_v2_key,
            &mut v2_probed,
            idx + 1,
            total_targets,
            cancel,
            &mut on_progress,
        ) {
            Ok(o) => o,
            Err(e) => {
                if total_targets == 1 {
                    return Err(e);
                }
                report.errors.push(format!("{target}: {e}"));
                continue;
            }
        };

        if is_canceled(cancel) {
            report.canceled = true;
            break;
        }
        report.total_rows += outcome.rows;
        outcome.target = target.clone();
        report.targets.push(outcome);
    }

    report.seconds = t0.elapsed().as_secs_f64();
    on_progress(ExportProgress {
        stage: if report.canceled { "canceled" } else { "done" }.into(),
        target: String::new(),
        target_index: total_targets,
        target_total: total_targets,
        rows_done: report.total_rows,
        rows_total: report.total_rows,
        message: if report.canceled {
            "导出已取消".into()
        } else {
            format!(
                "导出完成：{} 个会话，共 {} 条",
                report.targets.len(),
                report.total_rows
            )
        },
    });
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn export_single_live_target<F>(
    svc: &Service,
    opts: &ExportOptions,
    resolved: &ResolvedTarget,
    table: &str,
    shards: &[String],
    out_file: &Path,
    acct_dir: Option<&Path>,
    cached_v2_key: &mut Option<[u8; 16]>,
    v2_probed: &mut bool,
    target_idx: usize,
    target_total: usize,
    cancel: Option<&AtomicBool>,
    on_progress: &mut F,
) -> Result<ExportTargetOutcome>
where
    F: FnMut(ExportProgress),
{
    if let Some(parent) = out_file.parent() {
        fs::create_dir_all(parent).map_err(|e| WxError::Other(format!("创建输出目录失败: {e}")))?;
    }
    if out_file.exists() && !opts.incremental && !opts.overwrite {
        return Err(WxError::Other(format!(
            "输出文件已存在，不覆盖: {}（如需增量更新请启用 incremental，或指定 overwrite）",
            out_file.display()
        )));
    }

    let own = crate::sender::own_wxid(svc);
    let existing_wm = if opts.incremental && out_file.exists() {
        offline::read_existing_watermark(opts.format.into(), out_file)?
    } else {
        (0, HashSet::new())
    };
    let effective_after = match (opts.after_time, opts.incremental && existing_wm.0 > 0) {
        (Some(a), true) => Some(a.max(existing_wm.0.saturating_sub(5))),
        (None, true) => Some(existing_wm.0.saturating_sub(5)),
        (a, false) => a,
    };

    // 如果是 SQLite 且并非增量追加到已有库，支持整库流式导出原始行 + 元数据快照
    if opts.format == ExportFormat::Sqlite {
        return export_live_sqlite_target(
            svc,
            opts,
            resolved,
            table,
            shards,
            out_file,
            own.as_deref(),
            acct_dir,
            cached_v2_key,
            v2_probed,
            existing_wm,
            effective_after,
            target_idx,
            target_total,
            cancel,
            on_progress,
        );
    }

    // 非 SQLite 格式：高效拉取原始消息行（增量 / 带起始时间时下推 SQL 过滤）
    let raw_rows = pull_raw_rows_cancellable(
        svc,
        RowSelection {
            shards,
            table,
            after_time: effective_after,
            before_time: opts.before_time,
        },
        target_idx,
        target_total,
        &resolved.display,
        cancel,
        on_progress,
    )?;

    if is_canceled(cancel) {
        return Ok(ExportTargetOutcome::default());
    }

    let mut contacts = HashMap::new();
    let mut senders = HashMap::new();
    resolve_senders_online(svc, &raw_rows, &mut senders, own.as_deref());
    let sender_map = build_sender_map(own.as_deref(), &senders);

    let mut parsed_rows = Vec::with_capacity(raw_rows.len());
    let mut need_wxids: BTreeSet<String> = BTreeSet::new();
    need_wxids.insert(resolved.wxid.clone());
    if let Some(o) = &own {
        need_wxids.insert(o.clone());
    }
    for raw in raw_rows {
        let mapped = sender_map.username(&raw.shard, raw.sender_id).to_string();
        let known_sender = (!mapped.is_empty()).then_some(mapped.as_str());
        let p = crate::parse::parse_message_with_sender(raw.local_type, &raw.content, known_sender);
        let is_self = if raw.sender_id > 0 {
            sender_map.is_self(&raw.shard, raw.sender_id)
                || own
                    .as_deref()
                    .map(|o| !o.is_empty() && mapped == o)
                    .unwrap_or(false)
        } else {
            false
        };
        let wx = p
            .group_sender
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or(mapped);
        if !wx.is_empty() {
            need_wxids.insert(wx.clone());
        }
        parsed_rows.push((raw, p, wx, is_self));
    }
    fetch_contacts_online_for_room(
        svc,
        Some(resolved.wxid.as_str()),
        &need_wxids,
        &mut contacts,
    );

    let needed_md5s: Vec<String> = parsed_rows
        .iter()
        .filter_map(|(_, p, _, _)| {
            p.detail
                .get("md5")
                .or_else(|| p.detail.get("file_md5"))
                .or_else(|| p.detail.get("cdnthumbmd5"))
                .cloned()
        })
        .collect();
    let mut media_idx = if opts.include_media {
        Some(build_enriched_media_index(
            svc,
            acct_dir,
            &resolved.wxid,
            &needed_md5s,
            cached_v2_key,
            v2_probed,
        ))
    } else {
        None
    };

    let output = media_output(out_file);
    let mut media_ok = 0usize;
    let mut media_missing = 0usize;
    let mut media_v2_missing = 0usize;
    let mut records = Vec::with_capacity(parsed_rows.len());

    let total_p = parsed_rows.len();
    for (i, (raw, p, sender_wxid, is_self)) in parsed_rows.into_iter().enumerate() {
        if is_canceled(cancel) {
            return Ok(ExportTargetOutcome::default());
        }
        let is_sys = crate::msgtype::decode(raw.local_type).base == 10000;
        let sender_display = if is_sys {
            String::new()
        } else if is_self {
            "我".to_string()
        } else if let Some(snap) = contacts.get(&sender_wxid) {
            snap.display()
        } else {
            fallback_sender_display(&sender_wxid, raw.sender_id)
        };

        let media = if let Some(idx) = media_idx.as_mut() {
            if matches!(
                p.kind.as_str(),
                "image" | "file" | "video" | "voice" | "emoji"
            ) {
                let res =
                    idx.resolve_message(&p, &raw.local_id, raw.create_time, &output, Some(svc));
                match res.status.as_str() {
                    "decrypted" | "copied" | "extracted_silk" | "thumb_only" => media_ok += 1,
                    "encrypted_v2_key_missing" => media_v2_missing += 1,
                    "not_downloaded" => media_missing += 1,
                    _ => {}
                }
                Some(res)
            } else {
                None
            }
        } else {
            None
        };

        records.push(ExportRecord {
            shard: raw.shard,
            local_id: raw.local_id,
            sort_seq: raw.sort_seq,
            create_time: raw.create_time,
            time_text: format_unix_ts(raw.create_time),
            local_type: raw.local_type,
            kind: p.kind,
            is_self,
            sender_id: raw.sender_id.to_string(),
            sender_wxid,
            sender_display,
            text: p.text,
            quote_text: p.quote,
            detail: p.detail,
            media,
            error: p.error,
        });

        if (i + 1) % 500 == 0 || i + 1 == total_p {
            on_progress(ExportProgress {
                stage: if opts.include_media { "media" } else { "parse" }.into(),
                target: resolved.display.clone(),
                target_index: target_idx,
                target_total,
                rows_done: i + 1,
                rows_total: total_p,
                message: format!("已解析/处理 {}/{}", i + 1, total_p),
            });
        }
    }

    let meta = ExportBundleMeta {
        schema_version: 2,
        session_wxid: resolved.wxid.clone(),
        session_display: resolved.display.clone(),
        own_wxid: own.unwrap_or_default(),
        table_name: table.to_string(),
        shards: shards.to_vec(),
        ..Default::default()
    };
    let (final_rows, new_rows, skipped) =
        offline::export_records(&opts.into(), out_file, meta, records, opts.include_media)?;
    Ok(ExportTargetOutcome {
        target: resolved.display.clone(),
        wxid: resolved.wxid.clone(),
        display_name: resolved.display.clone(),
        format: opts.format.as_str().into(),
        out_path: out_file.display().to_string(),
        rows: final_rows,
        new_rows,
        media_ok,
        media_missing,
        media_v2_missing,
        shards: shards.to_vec(),
        incremental_skipped: skipped,
    })
}

#[allow(clippy::too_many_arguments)]
fn export_live_sqlite_target<F>(
    svc: &Service,
    opts: &ExportOptions,
    resolved: &ResolvedTarget,
    table: &str,
    shards: &[String],
    out_file: &Path,
    own: Option<&str>,
    acct_dir: Option<&Path>,
    cached_v2_key: &mut Option<[u8; 16]>,
    v2_probed: &mut bool,
    existing_wm: (i64, HashSet<String>),
    effective_after: Option<i64>,
    target_idx: usize,
    target_total: usize,
    cancel: Option<&AtomicBool>,
    on_progress: &mut F,
) -> Result<ExportTargetOutcome>
where
    F: FnMut(ExportProgress),
{
    let is_append_existing = opts.incremental && out_file.exists();
    let (staging, new_rows, skipped): (Option<SqliteStagingFile>, usize, usize) =
        if is_append_existing {
            // 增量追加的是用户已有的归档库：保持它原本的 journal / synchronous 设置，
            // 绝不在这里切到 MEMORY/OFF——进程中途崩溃也不能把用户原库写坏。
            let conn = Connection::open(out_file)
                .map_err(|e| WxError::Other(format!("打开输出库失败: {e}")))?;
            let pull_opts_rows = pull_raw_rows_cancellable(
                svc,
                RowSelection {
                    shards,
                    table,
                    after_time: effective_after,
                    before_time: opts.before_time,
                },
                target_idx,
                target_total,
                &resolved.display,
                cancel,
                on_progress,
            )?;
            if is_canceled(cancel) {
                return Ok(ExportTargetOutcome::default());
            }
            if !has_table(&conn, table) {
                return Err(WxError::Other(format!(
                    "增量目标库缺少原始消息表 {table}，无法追加，请改用非增量覆盖导出"
                )));
            }
            let appended =
                append_raw_rows_incremental(&conn, table, &pull_opts_rows, &existing_wm.1, cancel)?;
            drop(conn);
            let Some((added, skip)) = appended else {
                return Ok(ExportTargetOutcome::default());
            };
            (None, added, skip)
        } else {
            // 非追加（含覆盖已有库）一律先写同目录 staging：任何失败或取消都只删 staging，
            // 原 out_file 的字节保持不动，绝不先删用户原文件再慢慢建库。
            let st = SqliteStagingFile::new(out_file);
            let conn = Connection::open(st.path())
                .map_err(|e| WxError::Other(format!("打开临时导出库失败: {e}")))?;
            conn.pragma_update(None, "journal_mode", "MEMORY")
                .map_err(|e| WxError::Other(format!("设置临时库 journal_mode 失败: {e}")))?;
            conn.pragma_update(None, "synchronous", "OFF")
                .map_err(|e| WxError::Other(format!("设置临时库 synchronous 失败: {e}")))?;
            let dumped = dump_raw_pages_into_conn(
                &conn,
                table,
                shards,
                &resolved.display,
                target_idx,
                target_total,
                cancel,
                |db, after, limit| svc.dump_table_page(db, table, after, limit),
                on_progress,
            );
            // 即使分页写入报错也先显式关闭句柄，确保 Windows 上随后能删除或替换临时文件。
            let closed = conn
                .close()
                .map_err(|(_, e)| WxError::Other(format!("关闭临时导出库失败: {e}")));
            let done = dumped?;
            closed?;
            let Some(dumped_rows) = done else {
                return Ok(ExportTargetOutcome::default());
            };
            (Some(st), dumped_rows, 0)
        };

    let target_db = staging.as_ref().map_or(out_file, |s| s.path());
    if is_canceled(cancel) {
        return Ok(ExportTargetOutcome::default());
    }

    let mut media_idx = if opts.include_media {
        Some(build_enriched_media_index(
            svc,
            acct_dir,
            &resolved.wxid,
            &[],
            cached_v2_key,
            v2_probed,
        ))
    } else {
        None
    };

    // 媒体目录仍按最终 out_file 命名，只是数据库读写先落在 staging 上。
    let output = media_output(out_file);
    let recs = enrich_exported_sqlite(
        Some(svc),
        target_db,
        SnapshotSource {
            table,
            session_wxid: &resolved.wxid,
            session_display: &resolved.display,
            own_wxid: own,
            shards,
        },
        media_idx.as_mut().map(|idx| (idx, &output)),
    )?;

    if is_canceled(cancel) {
        return Ok(ExportTargetOutcome::default());
    }
    if let Some(st) = &staging {
        // enrich 内部连接已随函数返回关闭；staging 连接上面也已 close，Windows 下可原子替换。
        replace_sqlite_file(st.path(), out_file)?;
    }

    let mut media_ok = 0;
    let mut media_missing = 0;
    let mut media_v2_missing = 0;
    for r in &recs {
        if let Some(m) = &r.media {
            match m.status.as_str() {
                "decrypted" | "copied" | "extracted_silk" | "thumb_only" => media_ok += 1,
                "encrypted_v2_key_missing" => media_v2_missing += 1,
                "not_downloaded" => media_missing += 1,
                _ => {}
            }
        }
    }

    Ok(ExportTargetOutcome {
        target: resolved.display.clone(),
        wxid: resolved.wxid.clone(),
        display_name: resolved.display.clone(),
        format: "sqlite".into(),
        out_path: out_file.display().to_string(),
        rows: recs.len(),
        new_rows,
        media_ok,
        media_missing,
        media_v2_missing,
        shards: shards.to_vec(),
        incremental_skipped: skipped,
    })
}

// 与 read_raw_msg_rows 共用同一组列别名，保证增量 INSERT 与后续读取对旧版列名的理解一致。
const COL_ALIASES_SHARD: &[&str] = &["_shard"];
const COL_ALIASES_LOCAL_ID: &[&str] = &["local_id", "local_id_2"];
const COL_ALIASES_SORT_SEQ: &[&str] = &["sort_seq"];
const COL_ALIASES_SENDER: &[&str] = &["real_sender_id", "sender_id"];
const COL_ALIASES_TYPE: &[&str] = &["local_type"];
const COL_ALIASES_CREATE_TIME: &[&str] = &["create_time"];
const COL_ALIASES_CONTENT: &[&str] = &["message_content"];

pub(crate) fn quote_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 非追加构建专用的同目录临时库；析构只清理带 .building- 标记的临时路径及其副产物。
/// 成功原子替换后临时主文件已改名为 out_file，Drop 只会清掉残留的临时 journal，绝不碰 out_file。
struct SqliteStagingFile(PathBuf);

impl SqliteStagingFile {
    fn new(out_file: &Path) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let name = out_file
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "export.db".to_string());
        let parent = out_file.parent().unwrap_or_else(|| Path::new("."));
        Self(parent.join(format!(
            ".{name}.building-{}-{nanos}-{seq}.db",
            std::process::id()
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SqliteStagingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = self.0.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = fs::remove_file(PathBuf::from(sidecar));
        }
    }
}

fn replace_sqlite_file(tmp: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        fn wide(path: &Path) -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }

        let src = wide(tmp);
        let dst = wide(dst);
        unsafe {
            MoveFileExW(
                PCWSTR(src.as_ptr()),
                PCWSTR(dst.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
            .map_err(|e| WxError::Other(format!("原子替换导出库失败: {e}")))
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dst).map_err(|e| WxError::Other(format!("原子替换导出库失败: {e}")))
    }
}

#[derive(Clone, Copy)]
enum AppendColumn {
    Shard,
    LocalId,
    SortSeq,
    SenderId,
    LocalType,
    CreateTime,
    Content,
}

fn col_matches_alias(col: &str, aliases: &[&str]) -> bool {
    aliases.iter().any(|a| col.eq_ignore_ascii_case(a))
}

fn append_column_kind(col: &str) -> Option<AppendColumn> {
    if col_matches_alias(col, COL_ALIASES_SHARD) {
        Some(AppendColumn::Shard)
    } else if col_matches_alias(col, COL_ALIASES_LOCAL_ID) {
        Some(AppendColumn::LocalId)
    } else if col_matches_alias(col, COL_ALIASES_SORT_SEQ) {
        Some(AppendColumn::SortSeq)
    } else if col_matches_alias(col, COL_ALIASES_SENDER) {
        Some(AppendColumn::SenderId)
    } else if col_matches_alias(col, COL_ALIASES_TYPE) {
        Some(AppendColumn::LocalType)
    } else if col_matches_alias(col, COL_ALIASES_CREATE_TIME) {
        Some(AppendColumn::CreateTime)
    } else if col_matches_alias(col, COL_ALIASES_CONTENT) {
        Some(AppendColumn::Content)
    } else {
        None
    }
}

fn sqlite_table_column_names(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let sql = format!("PRAGMA table_info({})", quote_sqlite_ident(table));
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| WxError::Database(format!("读取表 {table} 结构失败: {e}")))?;
    let iter = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| WxError::Database(format!("读取表 {table} 列信息失败: {e}")))?;
    let mut cols = Vec::new();
    for item in iter {
        cols.push(item.map_err(|e| WxError::Database(format!("读取表 {table} 列名失败: {e}")))?);
    }
    Ok(cols)
}

/// 把增量拉到的原始行追加到目标库已有的原始表。
/// 返回 Ok(None) 表示用户取消且事务已整体回滚；任何 SQL / 约束错误直接返回 Err 回滚整批，
/// 绝不吞错后虚报 new_rows。
fn append_raw_rows_incremental(
    conn: &Connection,
    table: &str,
    rows: &[RawMsgRow],
    existing_keys: &HashSet<String>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<(usize, usize)>> {
    let target_cols = sqlite_table_column_names(conn, table)?;
    if target_cols.is_empty() || find_col_idx(&target_cols, COL_ALIASES_LOCAL_ID).is_none() {
        return Err(WxError::Other(format!(
            "目标表 {table} 结构不兼容：缺少可识别的 local_id/local_id_2 列，无法增量追加，请改用非增量覆盖导出"
        )));
    }

    // 按 PRAGMA table_info 返回的原列顺序挑选能识别的列，旧表缺 _shard 或叫 local_id_2 / sender_id 都能写。
    let mut insert_cols = Vec::new();
    let mut fields = Vec::new();
    for col in &target_cols {
        if let Some(kind) = append_column_kind(col) {
            insert_cols.push(quote_sqlite_ident(col));
            fields.push(kind);
        }
    }
    if fields.is_empty() {
        return Err(WxError::Other(format!(
            "目标表 {table} 结构不兼容：没有可写入的消息列，无法增量追加"
        )));
    }
    let placeholders = vec!["?"; fields.len()].join(", ");
    let insert_sql = format!(
        "INSERT INTO {} ({}) VALUES ({placeholders})",
        quote_sqlite_ident(table),
        insert_cols.join(", ")
    );

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| WxError::Other(format!("开启增量写入事务失败: {e}")))?;
    let mut new_rows = 0usize;
    let mut skipped = 0usize;
    {
        let mut stmt = tx
            .prepare(&insert_sql)
            .map_err(|e| WxError::Other(format!("准备增量写入语句失败: {e}")))?;
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(fields.len());
        for r in rows {
            if is_canceled(cancel) {
                // 先析构 stmt 再析构 tx（自动 ROLLBACK），取消时目标表保持进入函数前的状态。
                return Ok(None);
            }
            let key = format!("{}:{}:{}", r.shard, r.local_id, r.sort_seq);
            let alt_key = format!("{}:{}", r.shard, r.local_id);
            if existing_keys.contains(&key) || existing_keys.contains(&alt_key) {
                skipped += 1;
                continue;
            }
            vals.clear();
            for &field in &fields {
                vals.push(match field {
                    AppendColumn::Shard => rusqlite::types::Value::Text(r.shard.clone()),
                    AppendColumn::LocalId => {
                        rusqlite::types::Value::Integer(r.local_id.parse::<i64>().unwrap_or(0))
                    }
                    AppendColumn::SortSeq => rusqlite::types::Value::Integer(r.sort_seq),
                    AppendColumn::SenderId => rusqlite::types::Value::Integer(r.sender_id),
                    AppendColumn::LocalType => rusqlite::types::Value::Integer(r.local_type),
                    AppendColumn::CreateTime => rusqlite::types::Value::Integer(r.create_time),
                    AppendColumn::Content => rusqlite::types::Value::Blob(r.content.clone()),
                });
            }
            let affected = stmt
                .execute(rusqlite::params_from_iter(vals.iter()))
                .map_err(|e| {
                    WxError::Other(format!("增量写入目标表 {table} 失败，已回滚整批: {e}"))
                })?;
            new_rows += affected;
        }
    }
    tx.commit()
        .map_err(|e| WxError::Other(format!("提交增量导出事务失败: {e}")))?;
    Ok(Some((new_rows, skipped)))
}

/// 向已打开的新建 staging 连接分页搬运原始表；只在 staging 上运行，由调用方决定是否原子发布。
#[allow(clippy::too_many_arguments)]
fn dump_raw_pages_into_conn<F, P>(
    conn: &Connection,
    table: &str,
    shards: &[String],
    target_label: &str,
    target_idx: usize,
    target_total: usize,
    cancel: Option<&AtomicBool>,
    mut fetch_page: P,
    on_progress: &mut F,
) -> Result<Option<usize>>
where
    F: FnMut(ExportProgress),
    P: FnMut(&str, i64, usize) -> Result<Value>,
{
    // 新建 SQLite：使用 DumpTable 按页流式无损搬运原始表（带取消和实时进度）
    const BATCH: usize = 2000;
    let mut cols: Vec<String> = Vec::new();
    let mut total_dumped = 0usize;
    let qtable = quote_sqlite_ident(table);
    for db in shards {
        let mut after: i64 = i64::MIN;
        loop {
            if is_canceled(cancel) {
                return Ok(None);
            }
            let v = fetch_page(db, after, BATCH)?;
            let empty = Vec::new();
            let rows = v.get("rows").and_then(|x| x.as_array()).unwrap_or(&empty);
            if cols.is_empty() {
                cols = v
                    .get("columns")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                if !cols.is_empty() {
                    let uniq = crate::service::dedup_columns(&cols);
                    let defs: Vec<String> = uniq.iter().map(|n| quote_sqlite_ident(n)).collect();
                    conn.execute_batch(&format!(
                        "CREATE TABLE {qtable} (\"_shard\" TEXT, {})",
                        defs.join(", ")
                    ))
                    .map_err(|e| WxError::Other(format!("建表失败: {e}")))?;
                }
            }
            if rows.is_empty() {
                break;
            }
            let types = v.get("types").and_then(|x| x.as_array());
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| WxError::Other(e.to_string()))?;
            {
                let ncol = cols.len() + 1;
                let ph = vec!["?"; ncol].join(",");
                let mut stmt = tx
                    .prepare(&format!("INSERT INTO {qtable} VALUES ({ph})"))
                    .map_err(|e| WxError::Other(e.to_string()))?;
                let empty_cells = Vec::new();
                let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(ncol);
                for (r_idx, row) in rows.iter().enumerate() {
                    let arr = row.as_array().unwrap_or(&empty_cells);
                    let tag_chars = types
                        .and_then(|t| t.get(r_idx))
                        .and_then(|s| s.as_str())
                        .map(|s| s.as_bytes());
                    vals.clear();
                    vals.push(rusqlite::types::Value::Text(db.clone()));
                    for (c_idx, c) in arr.iter().enumerate() {
                        let tag = tag_chars.and_then(|b| b.get(c_idx)).map(|ch| *ch as char);
                        vals.push(dump_cell_to_rusqlite(c, tag));
                    }
                    stmt.execute(rusqlite::params_from_iter(vals.iter()))
                        .map_err(|e| WxError::Other(e.to_string()))?;
                }
            }
            if is_canceled(cancel) {
                return Ok(None);
            }
            tx.commit().map_err(|e| WxError::Other(e.to_string()))?;
            total_dumped += rows.len();
            on_progress(ExportProgress {
                stage: "dump_db".into(),
                target: target_label.to_string(),
                target_index: target_idx,
                target_total,
                rows_done: total_dumped,
                rows_total: total_dumped,
                message: format!("已从 {db} 导出 {total_dumped} 条原始行"),
            });
            let new_after = v
                .get("last_rowid")
                .and_then(|x| x.as_i64())
                .unwrap_or(after);
            if rows.len() < BATCH || new_after <= after {
                break;
            }
            after = new_after;
        }
    }
    if is_canceled(cancel) {
        return Ok(None);
    }
    // 个别旧表若没有 create_time 列，缺索引不影响数据完整性，维持原有 best-effort 语义。
    let _ = conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_create_time ON {qtable} (create_time);
         CREATE INDEX IF NOT EXISTS idx_shard ON {qtable} (_shard);"
    ));
    Ok(Some(total_dumped))
}

// ==================== 内部数据结构与辅助 ====================

fn build_enriched_media_index(
    svc: &Service,
    acct_dir: Option<&Path>,
    wxid: &str,
    needed_md5s: &[String],
    cached_v2_key: &mut Option<[u8; 16]>,
    v2_probed: &mut bool,
) -> MediaIndex {
    let mut idx = MediaIndex::build(acct_dir, wxid, *cached_v2_key);
    idx.enrich_from_service(svc);
    if !needed_md5s.is_empty() {
        idx.enrich_for_md5s(svc, needed_md5s);
    }
    if idx.v2_key().is_none() && !*v2_probed {
        *v2_probed = true;
        if let Some(sample_path) = idx.first_v2_sample() {
            if let (Ok(sample_bytes), Ok(main)) = (fs::read(&sample_path), wechat::main_process()) {
                if let Ok(Some(found)) = find_v2_image_key_in_process(main.pid, &sample_bytes) {
                    *cached_v2_key = Some(found);
                    idx.set_v2_key(found);
                }
            }
        }
    }
    idx
}

struct ResolvedTarget {
    wxid: String,
    display: String,
}

fn resolve_target_with_display(svc: &Service, target: &str) -> Result<ResolvedTarget> {
    let (wxid, mut display) = if looks_like_wxid(target) {
        let mut contacts = HashMap::new();
        let mut set = BTreeSet::new();
        set.insert(target.to_string());
        fetch_contacts_online_for_room(svc, None, &set, &mut contacts);
        let display = contacts
            .get(target)
            .map(ContactSnapshot::display)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.to_string());
        (target.to_string(), display)
    } else {
        let c = svc.resolve(target)?;
        (c.username.clone(), c.display())
    };
    crate::group::fill_unnamed_chatroom_display(svc, &wxid, &mut display);
    Ok(ResolvedTarget { wxid, display })
}

#[derive(Debug, Clone)]
struct RawMsgRow {
    shard: String,
    local_id: String,
    sort_seq: i64,
    sender_id: i64,
    local_type: i64,
    create_time: i64,
    content: Vec<u8>,
}

struct RowSelection<'a> {
    shards: &'a [String],
    table: &'a str,
    after_time: Option<i64>,
    before_time: Option<i64>,
}

fn pull_raw_rows_cancellable<F>(
    svc: &Service,
    selection: RowSelection<'_>,
    target_idx: usize,
    target_total: usize,
    display: &str,
    cancel: Option<&AtomicBool>,
    on_progress: &mut F,
) -> Result<Vec<RawMsgRow>>
where
    F: FnMut(ExportProgress),
{
    const BATCH: usize = 2000;
    // 快照后端 Op::Sql 硬上限 READ_LIMIT=500：时间窗 keyset 分页必须按 500 要页并按 500 判停，
    // 否则 LIMIT 2000 只拿回 500 行就被 `< 2000` 当成最后一页，每个分片只导出前 500 条。
    const SQL_PAGE: usize = 500;
    const MAX_SQL_PAGES: usize = 1_000_000;
    let RowSelection {
        shards,
        table,
        after_time,
        before_time,
    } = selection;
    let mut out = Vec::new();
    let use_time_window = after_time.is_some() || before_time.is_some();

    for db in shards {
        if use_time_window {
            let mut cursor_ts = after_time.unwrap_or(0);
            let mut cursor_lid = -1i64;
            let mut pages = 0usize;
            let upper_sql = before_time
                .map(|b| format!(" AND m.create_time <= {b}"))
                .unwrap_or_default();
            loop {
                if is_canceled(cancel) {
                    return Ok(out);
                }
                pages += 1;
                if pages > MAX_SQL_PAGES {
                    break;
                }
                let prev_cursor = (cursor_ts, cursor_lid);
                let sql = format!(
                    "SELECT m.local_id, COALESCE(m.sort_seq, 0), m.real_sender_id, m.local_type, \
                     m.create_time, hex(m.message_content) \
                     FROM \"{table}\" AS m \
                     WHERE (m.create_time > {cursor_ts} OR (m.create_time = {cursor_ts} AND m.local_id > {cursor_lid})) \
                     {upper_sql} \
                     ORDER BY m.create_time ASC, m.local_id ASC LIMIT {SQL_PAGE}"
                );
                let rs = svc.sql(db, &sql)?;
                let Some(first) = rs.first() else { break };
                if first.rows.is_empty() {
                    break;
                }
                for r in &first.rows {
                    if r.len() < 6 {
                        continue;
                    }
                    let ts = r[4].parse::<i64>().unwrap_or(0);
                    let lid = r[0].parse::<i64>().unwrap_or(0);
                    cursor_ts = ts;
                    cursor_lid = lid;
                    let content = crate::parse::decode_hex(&r[5]).unwrap_or_default();
                    out.push(RawMsgRow {
                        shard: db.clone(),
                        local_id: r[0].clone(),
                        sort_seq: r[1].parse().unwrap_or(0),
                        sender_id: r[2].parse().unwrap_or(0),
                        local_type: r[3].parse().unwrap_or(0),
                        create_time: ts,
                        content,
                    });
                }
                on_progress(ExportProgress {
                    stage: "pull_sql".into(),
                    target: display.to_string(),
                    target_index: target_idx,
                    target_total,
                    rows_done: out.len(),
                    rows_total: out.len(),
                    message: format!("已从 {db} 增量拉取 {} 条", out.len()),
                });
                if first.rows.len() < SQL_PAGE || (cursor_ts, cursor_lid) <= prev_cursor {
                    break;
                }
            }
        } else {
            let mut after: i64 = 0;
            loop {
                if is_canceled(cancel) {
                    return Ok(out);
                }
                let v = svc.dump_table_page(db, table, after, BATCH)?;
                let empty = Vec::new();
                let rows = v.get("rows").and_then(|x| x.as_array()).unwrap_or(&empty);
                if rows.is_empty() {
                    break;
                }
                let cols: Vec<String> = v
                    .get("columns")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let types = v.get("types").and_then(|x| x.as_array());
                let idx_lid = find_col_idx(&cols, &["local_id"]);
                let idx_seq = find_col_idx(&cols, &["sort_seq"]);
                let idx_sid = find_col_idx(&cols, &["real_sender_id", "sender_id"]);
                let idx_typ = find_col_idx(&cols, &["local_type"]);
                let idx_ts = find_col_idx(&cols, &["create_time"]);
                let idx_body = find_col_idx(&cols, &["message_content"]);

                let empty_cells = Vec::new();
                for (r_idx, row) in rows.iter().enumerate() {
                    let arr = row.as_array().unwrap_or(&empty_cells);
                    let tag_chars = types
                        .and_then(|t| t.get(r_idx))
                        .and_then(|s| s.as_str())
                        .map(|s| s.as_bytes());
                    out.push(RawMsgRow {
                        shard: db.clone(),
                        local_id: idx_lid
                            .and_then(|i| arr.get(i))
                            .map(val_to_string)
                            .unwrap_or_default(),
                        sort_seq: idx_seq
                            .and_then(|i| arr.get(i))
                            .and_then(val_to_i64)
                            .unwrap_or(0),
                        sender_id: idx_sid
                            .and_then(|i| arr.get(i))
                            .and_then(val_to_i64)
                            .unwrap_or(0),
                        local_type: idx_typ
                            .and_then(|i| arr.get(i))
                            .and_then(val_to_i64)
                            .unwrap_or(0),
                        create_time: idx_ts
                            .and_then(|i| arr.get(i))
                            .and_then(val_to_i64)
                            .unwrap_or(0),
                        content: idx_body
                            .and_then(|i| {
                                arr.get(i).map(|c| {
                                    dump_cell_bytes(
                                        c,
                                        tag_chars.and_then(|b| b.get(i)).map(|ch| *ch as char),
                                    )
                                })
                            })
                            .unwrap_or_default(),
                    });
                }
                on_progress(ExportProgress {
                    stage: "dump_raw".into(),
                    target: display.to_string(),
                    target_index: target_idx,
                    target_total,
                    rows_done: out.len(),
                    rows_total: out.len(),
                    message: format!("已从 {db} 读取 {} 条原始消息", out.len()),
                });
                let new_after = v
                    .get("last_rowid")
                    .and_then(|x| x.as_i64())
                    .unwrap_or(after);
                if rows.len() < BATCH || new_after <= after {
                    break;
                }
                after = new_after;
            }
        }
    }
    Ok(out)
}

fn find_col_idx(cols: &[String], names: &[&str]) -> Option<usize> {
    for want in names {
        if let Some(pos) = cols.iter().position(|c| c.eq_ignore_ascii_case(want)) {
            return Some(pos);
        }
    }
    None
}

fn val_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        _ => String::new(),
    }
}

fn val_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn dump_cell_bytes(v: &Value, tag: Option<char>) -> Vec<u8> {
    let Some(s) = v.as_str() else {
        return v.to_string().into_bytes();
    };
    if tag == Some('b') {
        return crate::parse::decode_hex(s).unwrap_or_else(|| s.as_bytes().to_vec());
    }
    s.as_bytes().to_vec()
}

fn resolve_senders_online(
    svc: &Service,
    rows: &[RawMsgRow],
    out: &mut HashMap<(String, i64), (String, bool, String)>,
    own_wxid: Option<&str>,
) {
    let mut by_shard: HashMap<String, BTreeSet<i64>> = HashMap::new();
    for r in rows {
        if r.sender_id > 0 && !out.contains_key(&(r.shard.clone(), r.sender_id)) {
            by_shard
                .entry(r.shard.clone())
                .or_default()
                .insert(r.sender_id);
        }
    }
    if by_shard.is_empty() {
        return;
    }

    let mut shard_list = Vec::new();
    let mut queries = Vec::new();
    for (db, ids) in &by_shard {
        let vec_ids: Vec<i64> = ids.iter().copied().collect();
        for chunk in vec_ids.chunks(200) {
            let id_csv = chunk
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT rowid, user_name FROM Name2Id WHERE rowid IN ({id_csv})");
            shard_list.push(db.clone());
            queries.push((db.clone(), sql));
        }
    }
    let probe_start = queries.len();
    let probe_dbs: Vec<String> = by_shard.keys().cloned().collect();
    for db in &probe_dbs {
        queries.push((db.clone(), PROBE_NAME2ID.to_string()));
    }

    if let Ok(rs) = svc.sql_batch(queries) {
        let mut fallback_ids: Vec<(String, i64)> = Vec::new();
        for (i, r) in rs.iter().take(probe_start).enumerate() {
            let db = &shard_list[i];
            if r.error.is_some() {
                continue;
            }
            for row in &r.rows {
                if row.len() >= 2 {
                    if let Ok(id) = row[0].parse::<i64>() {
                        let wxid = row[1].clone();
                        let is_self = own_wxid
                            .map(|o| !o.is_empty() && o == wxid)
                            .unwrap_or(false);
                        out.insert((db.clone(), id), (wxid, is_self, String::new()));
                    }
                }
            }
        }
        // 对未解析出的 id，若分库缺 Name2Id，则走全局兜底表
        for (i, db) in probe_dbs.iter().enumerate() {
            let has_n2i = rs
                .get(probe_start + i)
                .and_then(|r| r.rows.first())
                .and_then(|row| row.first())
                .map(|c| c != "0")
                .unwrap_or(true);
            if !has_n2i {
                if let Some(ids) = by_shard.get(db) {
                    for &id in ids {
                        if !out.contains_key(&(db.clone(), id)) {
                            fallback_ids.push((db.clone(), id));
                        }
                    }
                }
            }
        }
        if !fallback_ids.is_empty() {
            let id_only: Vec<i64> = fallback_ids.iter().map(|(_, id)| *id).collect();
            if let Ok(global) = crate::sender::resolve_senders(svc, &id_only) {
                for (db, id) in fallback_ids {
                    if let Some(wxid) = global.get(&id) {
                        let is_self = own_wxid
                            .map(|o| !o.is_empty() && o == wxid)
                            .unwrap_or(false);
                        out.insert((db, id), (wxid.clone(), is_self, String::new()));
                    }
                }
            }
        }
    }
}

fn fetch_contacts_online_for_room(
    svc: &Service,
    room_wxid: Option<&str>,
    wxids: &BTreeSet<String>,
    out: &mut HashMap<String, ContactSnapshot>,
) {
    let missing: Vec<&String> = wxids
        .iter()
        .filter(|w| !w.is_empty() && !out.contains_key(w.as_str()))
        .collect();
    let room = room_wxid
        .map(str::trim)
        .filter(|s| s.ends_with("@chatroom"));
    if missing.is_empty() && room.is_none() {
        return;
    }

    let mut queries = Vec::new();
    for chunk in missing.chunks(200) {
        let in_list = chunk
            .iter()
            .map(|w| format!("'{}'", w.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        queries.push((
            "contact.db".to_string(),
            format!("SELECT username, nick_name, remark, alias, local_type FROM contact WHERE username IN ({in_list})"),
        ));
    }
    let ext_idx = if let Some(r) = room {
        let esc = r.replace('\'', "''");
        let idx = queries.len();
        queries.push((
            "contact.db".to_string(),
            format!("SELECT hex(ext_buffer) FROM chat_room WHERE username = '{esc}' LIMIT 1"),
        ));
        Some(idx)
    } else {
        None
    };

    if queries.is_empty() {
        return;
    }
    if let Ok(rs) = svc.sql_batch(queries) {
        let contact_len = ext_idx.unwrap_or(rs.len());
        for r in rs.iter().take(contact_len) {
            for row in &r.rows {
                if row.len() >= 5 {
                    let c = Contact {
                        username: row[0].clone(),
                        nick_name: row[1].clone(),
                        remark: row[2].clone(),
                        alias: row[3].clone(),
                        local_type: row[4].clone(),
                    };
                    out.insert(c.username.clone(), ContactSnapshot::from_contact(&c));
                }
            }
        }
        // stranger 兜底（非好友群成员）
        let still_missing: Vec<&&String> = missing
            .iter()
            .filter(|w| !out.contains_key(w.as_str()))
            .collect();
        for chunk in still_missing.chunks(200) {
            let in_list = chunk
                .iter()
                .map(|w| format!("'{}'", w.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            if let Ok(srs) = svc.sql(
                "contact.db",
                &format!("SELECT username, nick_name, remark, alias, local_type FROM stranger WHERE username IN ({in_list})"),
            ) {
                for r in srs {
                    for row in &r.rows {
                        if row.len() >= 5 && !out.contains_key(row[0].as_str()) {
                            let c = Contact {
                                username: row[0].clone(),
                                nick_name: row[1].clone(),
                                remark: row[2].clone(),
                                alias: row[3].clone(),
                                local_type: row[4].clone(),
                            };
                            out.insert(c.username.clone(), ContactSnapshot::from_contact(&c));
                        }
                    }
                }
            }
        }
        if let Some(hex) = ext_idx
            .and_then(|idx| rs.get(idx))
            .filter(|r| r.error.is_none())
            .and_then(|r| r.rows.first())
            .and_then(|row| row.first())
        {
            for (u, gnick) in crate::group::parse_room_ext_buffer_hex(hex) {
                if let Some(snap) = out.get_mut(&u) {
                    snap.group_nick = gnick;
                } else if wxids.contains(&u) {
                    out.insert(
                        u.clone(),
                        ContactSnapshot {
                            username: u,
                            group_nick: gnick,
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
}

fn build_sender_map(
    own: Option<&str>,
    resolved: &HashMap<(String, i64), (String, bool, String)>,
) -> SenderMap {
    let mut map = SenderMap::new(own.map(String::from));
    for ((db, id), (wxid, _, _)) in resolved {
        if !wxid.is_empty() {
            map.insert_ref(db, *id, wxid);
        }
    }
    map
}

fn fallback_sender_display(wxid: &str, sender_id: i64) -> String {
    if !wxid.is_empty() {
        wxid.to_string()
    } else if sender_id > 0 {
        format!("id={sender_id}")
    } else {
        String::new()
    }
}

// ==================== SQLite 读写辅助 ====================

fn find_first_msg_table(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%' LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

fn read_raw_msg_rows(conn: &Connection, table: &str) -> Result<Vec<RawMsgRow>> {
    let mut pragma = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))
        .map_err(|e| WxError::Database(format!("读取表结构失败: {e}")))?;
    let cols: Vec<String> = pragma
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| WxError::Database(e.to_string()))?
        .filter_map(|r| r.ok())
        .collect();

    let i_shard = find_col_idx(&cols, COL_ALIASES_SHARD);
    let i_lid = find_col_idx(&cols, COL_ALIASES_LOCAL_ID);
    let i_seq = find_col_idx(&cols, COL_ALIASES_SORT_SEQ);
    let i_sid = find_col_idx(&cols, COL_ALIASES_SENDER);
    let i_typ = find_col_idx(&cols, COL_ALIASES_TYPE);
    let i_ts = find_col_idx(&cols, COL_ALIASES_CREATE_TIME);
    let i_body = find_col_idx(&cols, COL_ALIASES_CONTENT);

    let mut stmt = conn
        .prepare(&format!("SELECT * FROM \"{table}\""))
        .map_err(|e| WxError::Database(format!("查询原始消息表 {table} 失败: {e}")))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| WxError::Database(e.to_string()))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| WxError::Database(e.to_string()))? {
        let shard = i_shard
            .map(|i| cell_text(row.get_ref_unwrap(i)))
            .unwrap_or_else(|| "db".into());
        let local_id = i_lid
            .map(|i| cell_text(row.get_ref_unwrap(i)))
            .unwrap_or_default();
        let sort_seq = i_seq.map(|i| cell_i64(row.get_ref_unwrap(i))).unwrap_or(0);
        let sender_id = i_sid.map(|i| cell_i64(row.get_ref_unwrap(i))).unwrap_or(0);
        let local_type = i_typ.map(|i| cell_i64(row.get_ref_unwrap(i))).unwrap_or(0);
        let create_time = i_ts.map(|i| cell_i64(row.get_ref_unwrap(i))).unwrap_or(0);
        let content = i_body
            .map(|i| cell_bytes(row.get_ref_unwrap(i)))
            .unwrap_or_default();
        out.push(RawMsgRow {
            shard,
            local_id,
            sort_seq,
            sender_id,
            local_type,
            create_time,
            content,
        });
    }
    Ok(out)
}

fn cell_text(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn cell_i64(v: ValueRef<'_>) -> i64 {
    match v {
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) => f as i64,
        ValueRef::Text(t) => std::str::from_utf8(t)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

fn cell_bytes(v: ValueRef<'_>) -> Vec<u8> {
    match v {
        ValueRef::Blob(b) => b.to_vec(),
        ValueRef::Text(t) => t.to_vec(),
        _ => Vec::new(),
    }
}

fn load_sqlite_contacts(conn: &Connection) -> HashMap<String, ContactSnapshot> {
    let mut map = HashMap::new();
    if !has_table(conn, "_wxlink_contacts") {
        return map;
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT username, nick_name, remark, alias, local_type FROM _wxlink_contacts")
    {
        if let Ok(iter) = stmt.query_map([], |row| {
            Ok(ContactSnapshot {
                username: row.get(0)?,
                nick_name: row.get(1)?,
                remark: row.get(2)?,
                alias: row.get(3)?,
                local_type: cell_text(row.get_ref_unwrap(4)),
                group_nick: String::new(),
            })
        }) {
            for c in iter.flatten() {
                map.insert(c.username.clone(), c);
            }
        }
    }
    map
}

fn load_sqlite_senders(conn: &Connection) -> HashMap<(String, i64), (String, bool, String)> {
    let mut map = HashMap::new();
    if !has_table(conn, "_wxlink_senders") {
        return map;
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT db, sender_id, wxid, is_self, display FROM _wxlink_senders")
    {
        if let Ok(iter) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, String>(4)?,
            ))
        }) {
            for (db, id, wxid, is_self, disp) in iter.flatten() {
                map.insert((db, id), (wxid, is_self, disp));
            }
        }
    }
    map
}

/// 直接由规范化记录创建带 `_wxlink_meta` 与 `decoded_messages` 的明文 SQLite 库。
pub fn write_decoded_sqlite(
    db_path: &Path,
    meta: &ExportBundleMeta,
    records: &[ExportRecord],
) -> Result<()> {
    Ok(wxlink_archive::sqlite::write_decoded_sqlite(
        db_path, meta, records,
    )?)
}
fn media_output(out_file: &Path) -> MediaOutput {
    let stem = out_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("export");
    let folder = format!("{stem}_media");
    let parent = out_file.parent().unwrap_or_else(|| Path::new("."));
    MediaOutput {
        dir: parent.join(&folder),
        rel_prefix: folder,
        copy_assets: true,
    }
}

fn parse_opt_key(k: Option<&str>) -> Result<Option<[u8; 16]>> {
    match k.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => parse_aes16_key(s).map(Some).map_err(WxError::Other),
        None => Ok(None),
    }
}

/// 解析时间字符串（支持 Unix 秒级数字、`YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS` 本地时间）。
pub fn parse_time_spec(s: &str) -> Result<i64> {
    wxlink_common::time::parse_time_spec(s).map_err(WxError::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::io::Write;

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

    fn zstd_compress(data: &[u8]) -> Vec<u8> {
        let mut enc = zstd::Encoder::new(Vec::new(), 3).unwrap();
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn build_synthetic_legacy_sqlite(dir: &Path) -> PathBuf {
        let db_path = dir.join("legacy.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE Msg_test001 (
                _shard TEXT, local_id INTEGER, sort_seq INTEGER,
                real_sender_id INTEGER, local_type INTEGER, create_time INTEGER, message_content
             );
             CREATE TABLE _wxlink_contacts (
                username TEXT PRIMARY KEY, nick_name TEXT, remark TEXT, alias TEXT, display TEXT, local_type INTEGER
             );
             CREATE TABLE _wxlink_senders (
                db TEXT, sender_id INTEGER, wxid TEXT, is_self INTEGER, display TEXT,
                PRIMARY KEY (db, sender_id)
             );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO _wxlink_contacts VALUES ('wxid_alice', 'AliceNick', '爱丽丝', '', '爱丽丝', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _wxlink_senders VALUES ('message_0.db', 2, 'wxid_alice', 0, '爱丽丝')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO _wxlink_senders VALUES ('message_0.db', 4, 'wxid_me', 1, '我')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO Msg_test001 VALUES ('message_0.db', 1, 10, 2, 1, 1700000100, ?1)",
            params!["早上好！".as_bytes()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Msg_test001 VALUES ('message_0.db', 2, 20, 4, 1, 1700000200, ?1)",
            params!["早安，看附件".as_bytes()],
        )
        .unwrap();
        let rec_xml = zstd_compress(
            r#"<msg><appmsg><title>合并记录</title><type>19</type><recorditem><![CDATA[<recordinfo><datalist count="1"><dataitem datatype="1" dataid="1"><sourcename>Bob</sourcename><datadesc>内部条文</datadesc></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#.as_bytes(),
        );
        conn.execute(
            "INSERT INTO Msg_test001 VALUES ('message_0.db', 3, 30, 2, 49, 1700000300, ?1)",
            params![rec_xml],
        )
        .unwrap();
        db_path
    }

    #[test]
    fn offline_reexport_decodes_raw_table_writes_snapshot_and_renders_all_formats() {
        let tmp = TempDir::new("offline");
        let db = build_synthetic_legacy_sqlite(tmp.path());

        let (meta, recs) = read_or_decode_sqlite_export(&db).unwrap();
        assert_eq!(meta.table_name, "Msg_test001");
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].sender_display, "爱丽丝");
        assert!(recs[1].is_self);
        assert_eq!(recs[1].sender_display, "我");
        assert_eq!(recs[2].kind, "chat_record");
        assert!(recs[2].detail.contains_key("record_items_json"));

        // 确认原库已被补全 decoded_messages + _wxlink_meta
        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM decoded_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);

        // 导出为 HTML（带时间过滤）
        let html_out = tmp.path().join("chat.html");
        let opts = ExportOptions {
            format: ExportFormat::Html,
            out_path: html_out.clone(),
            after_time: Some(1700000150),
            from_db: Some(db.clone()),
            ..Default::default()
        };
        let rep = export_from_sqlite(&opts, None, |_| {}).unwrap();
        assert_eq!(rep.total_rows, 2);
        let html = fs::read_to_string(&html_out).unwrap();
        assert!(html.contains("早安，看附件"));
        assert!(!html.contains("早上好！"));

        // 导出为 Markdown / JSON / CSV
        for (fmt, name) in [
            (ExportFormat::Markdown, "chat.md"),
            (ExportFormat::Json, "chat.json"),
            (ExportFormat::Csv, "chat.csv"),
        ] {
            let p = tmp.path().join(name);
            let o = ExportOptions {
                format: fmt,
                out_path: p.clone(),
                from_db: Some(db.clone()),
                ..Default::default()
            };
            let r = export_from_sqlite(&o, None, |_| {}).unwrap();
            assert_eq!(r.total_rows, 3);
            assert!(p.is_file());
        }
    }

    fn test_raw_row(
        local_id: &str,
        sort_seq: i64,
        sender_id: i64,
        local_type: i64,
        ts: i64,
        content: &[u8],
    ) -> RawMsgRow {
        RawMsgRow {
            shard: "message_0.db".to_string(),
            local_id: local_id.to_string(),
            sort_seq,
            sender_id,
            local_type,
            create_time: ts,
            content: content.to_vec(),
        }
    }

    fn building_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().contains(".building-"))
                    .unwrap_or(false)
            })
            .collect()
    }

    fn journal_mode_of(conn: &Connection) -> String {
        conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap()
    }

    #[test]
    fn sqlite_incremental_insert_failure_rolls_back_and_keeps_target_untouched() {
        let tmp = TempDir::new("inc_sql_fail");

        // 1) 目标表既没有 local_id 也没有 local_id_2：明确报结构不兼容 Err，文件字节不动。
        let incompatible_db = tmp.path().join("incompatible.db");
        {
            let c = Connection::open(&incompatible_db).unwrap();
            c.execute_batch(
                "CREATE TABLE Msg_bad (sort_seq INTEGER, create_time INTEGER);
                 INSERT INTO Msg_bad VALUES (1, 1700000100);",
            )
            .unwrap();
        }
        let before_bad = fs::read(&incompatible_db).unwrap();
        {
            let conn = Connection::open(&incompatible_db).unwrap();
            let rows = [test_raw_row("2", 2, 5, 1, 1700000200, b"bad")];
            let err = append_raw_rows_incremental(&conn, "Msg_bad", &rows, &HashSet::new(), None)
                .unwrap_err();
            assert!(
                err.to_string().contains("结构不兼容"),
                "unexpected err: {err}"
            );
        }
        assert_eq!(fs::read(&incompatible_db).unwrap(), before_bad);

        // 2) 同批第 1 条可插入、第 2 条违反 CHECK 约束：整批必须回滚返回 Err，绝不虚报 new_rows。
        let fail_db = tmp.path().join("constraint_fail.db");
        {
            let c = Connection::open(&fail_db).unwrap();
            c.execute_batch(
                "CREATE TABLE Msg_chk (
                    _shard TEXT, local_id INTEGER, sort_seq INTEGER, real_sender_id INTEGER,
                    local_type INTEGER CHECK (local_type > 0), create_time INTEGER, message_content BLOB
                 );
                 INSERT INTO Msg_chk VALUES ('message_0.db', 1, 10, 7, 1, 1700000100, x'6f6c64');",
            )
            .unwrap();
        }
        let before_fail = fs::read(&fail_db).unwrap();
        {
            let conn = Connection::open(&fail_db).unwrap();
            assert_eq!(journal_mode_of(&conn), "delete");
            let rows = [
                test_raw_row("2", 20, 8, 1, 1700000200, b"would-pass"),
                test_raw_row("3", 30, 8, -1, 1700000300, b"violates-check"),
            ];
            let res = append_raw_rows_incremental(&conn, "Msg_chk", &rows, &HashSet::new(), None);
            assert!(res.is_err(), "约束失败必须返回 Err，不能虚报 Ok: {res:?}");
        }
        assert_eq!(fs::read(&fail_db).unwrap(), before_fail);
        {
            let conn = Connection::open(&fail_db).unwrap();
            let count: i64 = conn
                .query_row("SELECT count(*) FROM Msg_chk", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
            assert_eq!(journal_mode_of(&conn), "delete");
        }
    }

    #[test]
    fn sqlite_incremental_append_maps_legacy_columns_and_dedups_exactly() {
        let tmp = TempDir::new("inc_sql_legacy");
        let db = tmp.path().join("legacy_append.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE Msg_old (
                    local_id_2 INTEGER, sort_seq INTEGER, sender_id INTEGER, local_type INTEGER,
                    create_time INTEGER, message_content BLOB,
                    extra_col TEXT NOT NULL DEFAULT 'legacy-default'
                 );
                 INSERT INTO Msg_old (local_id_2, sort_seq, sender_id, local_type, create_time, message_content)
                 VALUES (10, 100, 7, 1, 1700000100, x'6f6c64');",
            )
            .unwrap();
        }

        let mut existing_keys = HashSet::new();
        existing_keys.insert("message_0.db:10:100".to_string());
        existing_keys.insert("message_0.db:10".to_string());

        let rows = [
            // key 精确命中（shard:local_id:sort_seq）→ skipped
            test_raw_row("10", 100, 99, 1, 1700000100, b"dup-key"),
            // alt_key 命中（sort_seq 不同但 shard:local_id 相同）→ skipped
            test_raw_row("10", 999, 98, 1, 1700000999, b"dup-alt-key"),
            // 真正新增的 2 条
            test_raw_row("11", 110, 42, 1, 1700000200, b"new-11"),
            test_raw_row("12", 120, 43, 3, 1700000300, b"new-12"),
        ];
        {
            let conn = Connection::open(&db).unwrap();
            let res = append_raw_rows_incremental(&conn, "Msg_old", &rows, &existing_keys, None)
                .unwrap()
                .expect("未取消应提交");
            assert_eq!(
                res,
                (2, 2),
                "(new_rows, skipped) 必须精确等于实际新增与去重数"
            );
            assert_eq!(journal_mode_of(&conn), "delete");
        }

        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM Msg_old", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3, "实际表行数只应比原来多 new_rows=2 条");
        let mut stmt = conn
            .prepare(
                "SELECT local_id_2, sender_id, sort_seq, message_content, extra_col \
                 FROM Msg_old ORDER BY local_id_2",
            )
            .unwrap();
        let got: Vec<(i64, i64, i64, Vec<u8>, String)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                (10, 7, 100, b"old".to_vec(), "legacy-default".to_string()),
                (
                    11,
                    42,
                    110,
                    b"new-11".to_vec(),
                    "legacy-default".to_string()
                ),
                (
                    12,
                    43,
                    120,
                    b"new-12".to_vec(),
                    "legacy-default".to_string()
                ),
            ]
        );
    }

    #[test]
    fn sqlite_overwrite_staging_cancel_and_failure_keep_original_and_replace_cleanly() {
        let tmp = TempDir::new("sqlite_staging");
        let out_file = tmp.path().join("overwrite.db");
        {
            let c = Connection::open(&out_file).unwrap();
            c.execute_batch(
                "CREATE TABLE keep_me (v TEXT);
                 INSERT INTO keep_me VALUES ('original-bytes-marker');",
            )
            .unwrap();
        }
        let before = fs::read(&out_file).unwrap();
        let shards = ["message_0.db".to_string(), "message_1.db".to_string()];

        // A. 入口已取消：走真实 export_live_sqlite_target，返回原取消默认 outcome，原库字节不动。
        {
            let svc = Service::new(crate::service::Config::default());
            let opts = ExportOptions {
                format: ExportFormat::Sqlite,
                out_path: out_file.clone(),
                incremental: false,
                overwrite: true,
                include_media: false,
                ..Default::default()
            };
            let resolved = ResolvedTarget {
                wxid: "wxid_t".to_string(),
                display: "测试会话".to_string(),
            };
            let cancel = AtomicBool::new(true);
            let mut cached_key = None;
            let mut v2_probed = false;
            let outcome = export_live_sqlite_target(
                &svc,
                &opts,
                &resolved,
                "Msg_new",
                &shards,
                &out_file,
                None,
                None,
                &mut cached_key,
                &mut v2_probed,
                (0, HashSet::new()),
                None,
                1,
                1,
                Some(&cancel),
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(outcome.out_path, "");
            assert_eq!(outcome.new_rows, 0);
            assert_eq!(outcome.rows, 0);
            assert_eq!(fs::read(&out_file).unwrap(), before);
            assert!(building_files(tmp.path()).is_empty());
        }

        let page_json = || {
            serde_json::json!({
                "columns": ["local_id", "sort_seq", "real_sender_id", "local_type", "create_time", "message_content"],
                "types": ["iiiiib"],
                "rows": [
                    ["11", "110", "42", "1", "1700000200", "6e65773131"],
                    ["12", "120", "43", "1", "1700000300", "6e65773132"]
                ],
                "last_rowid": 12
            })
        };

        // B. 分页写入第一页后在进度回调里触发取消（跨到第二分片时中止），原库字节不变且无 staging 残留。
        {
            let staging = SqliteStagingFile::new(&out_file);
            let conn = Connection::open(staging.path()).unwrap();
            conn.pragma_update(None, "journal_mode", "MEMORY").unwrap();
            conn.pragma_update(None, "synchronous", "OFF").unwrap();
            let cancel = AtomicBool::new(false);
            let res = dump_raw_pages_into_conn(
                &conn,
                "Msg_new",
                &shards,
                "测试会话",
                1,
                1,
                Some(&cancel),
                |_db, _after, _limit| Ok(page_json()),
                &mut |_p: ExportProgress| {
                    cancel.store(true, Ordering::Relaxed);
                },
            );
            conn.close().unwrap();
            assert!(matches!(res, Ok(None)), "取消应返回 Ok(None): {res:?}");
            drop(staging);
            assert_eq!(fs::read(&out_file).unwrap(), before);
            assert!(building_files(tmp.path()).is_empty());
        }

        // C. 分页拉取中途报错：staging 被清理，原库字节保持不动，也不留下最终空文件之外的残留。
        {
            let staging = SqliteStagingFile::new(&out_file);
            let conn = Connection::open(staging.path()).unwrap();
            let res = dump_raw_pages_into_conn(
                &conn,
                "Msg_new",
                &shards,
                "测试会话",
                1,
                1,
                None,
                |_db, _after, _limit| Err(WxError::Other("模拟分页拉取失败".to_string())),
                &mut |_| {},
            );
            conn.close().unwrap();
            assert!(res.is_err());
            drop(staging);
            assert_eq!(fs::read(&out_file).unwrap(), before);
            assert!(building_files(tmp.path()).is_empty());
        }

        // D. 成功覆盖：staging 完整构建 + 离线 enrich 后原子替换，目标是新内容且目录零残留。
        {
            let staging = SqliteStagingFile::new(&out_file);
            let conn = Connection::open(staging.path()).unwrap();
            conn.pragma_update(None, "journal_mode", "MEMORY").unwrap();
            conn.pragma_update(None, "synchronous", "OFF").unwrap();
            let dumped = dump_raw_pages_into_conn(
                &conn,
                "Msg_new",
                &shards[..1],
                "新会话",
                1,
                1,
                None,
                |_db, _after, _limit| Ok(page_json()),
                &mut |_| {},
            )
            .unwrap()
            .expect("未取消");
            assert_eq!(dumped, 2);
            conn.close().unwrap();
            let recs = enrich_exported_sqlite(
                None,
                staging.path(),
                SnapshotSource {
                    table: "Msg_new",
                    session_wxid: "wxid_new",
                    session_display: "新会话",
                    own_wxid: None,
                    shards: &shards[..1],
                },
                None,
            )
            .unwrap();
            assert_eq!(recs.len(), 2);
            replace_sqlite_file(staging.path(), &out_file).unwrap();
            drop(staging);
        }

        assert!(building_files(tmp.path()).is_empty());
        {
            let conn = Connection::open(&out_file).unwrap();
            assert!(!has_table(&conn, "keep_me"), "成功覆盖后不应残留旧库的表");
            assert!(has_table(&conn, "Msg_new"));
            assert!(has_table(&conn, "decoded_messages"));
            let n: i64 = conn
                .query_row("SELECT count(*) FROM Msg_new", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 2);
            let dn: i64 = conn
                .query_row("SELECT count(*) FROM decoded_messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!(dn, 2);
        }
    }

    type RawRowTuple = (String, String, i64, i64, i64, i64, Vec<u8>);

    fn query_cell_strings(
        conn: &Connection,
        query: &str,
        cap: usize,
    ) -> std::result::Result<(Vec<String>, Vec<Vec<String>>), String> {
        let mut stmt = conn.prepare(query).map_err(|e| e.to_string())?;
        let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
        let ncols = columns.len();
        let mut cursor = stmt.query([]).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        while rows.len() < cap {
            let Some(row) = cursor.next().map_err(|e| e.to_string())? else {
                break;
            };
            let mut cells = Vec::with_capacity(ncols);
            for i in 0..ncols {
                let v: rusqlite::types::Value = row.get(i).map_err(|e| e.to_string())?;
                cells.push(match v {
                    rusqlite::types::Value::Null => String::new(),
                    rusqlite::types::Value::Integer(n) => n.to_string(),
                    rusqlite::types::Value::Real(f) => f.to_string(),
                    rusqlite::types::Value::Text(s) => s,
                    rusqlite::types::Value::Blob(b) => {
                        let mut s = String::with_capacity(b.len() * 2);
                        for byte in b {
                            s.push_str(&format!("{byte:02x}"));
                        }
                        s
                    }
                });
            }
            rows.push(cells);
        }
        Ok((columns, rows))
    }

    struct CappedSqlBackend {
        conn: std::sync::Mutex<Connection>,
        queries: std::sync::Mutex<Vec<String>>,
        cap: usize,
    }

    impl crate::service::ReadBackend for CappedSqlBackend {
        fn call(&self, op: &crate::payload_ipc::Op) -> Result<Value> {
            match op {
                crate::payload_ipc::Op::Sql { db, query } => {
                    self.queries
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(query.clone());
                    let guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
                    let (columns, rows) =
                        query_cell_strings(&guard, query, self.cap).map_err(WxError::Database)?;
                    let items: Vec<Value> = rows
                        .into_iter()
                        .map(|r| Value::Array(r.into_iter().map(Value::String).collect()))
                        .collect();
                    Ok(serde_json::json!({
                        "results": [{ "db": db, "columns": columns, "rows": items }]
                    }))
                }
                other => Err(WxError::Other(format!("测试替身不支持该操作: {other:?}"))),
            }
        }

        fn mode(&self) -> &'static str {
            "export_capped_sql_fixture"
        }
    }

    fn raw_row_tuple(r: &RawMsgRow) -> RawRowTuple {
        (
            r.shard.clone(),
            r.local_id.clone(),
            r.sort_seq,
            r.sender_id,
            r.local_type,
            r.create_time,
            r.content.clone(),
        )
    }

    #[test]
    fn time_window_export_pulls_all_1234_rows_past_snapshot_500_cap() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE Msg_timecap (local_id INTEGER, sort_seq INTEGER, real_sender_id INTEGER, \
             local_type INTEGER, create_time INTEGER, message_content BLOB);",
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0i64..1234 {
            // local_id 与插入序错开，create_time 仅 23 个不同值制造大量同秒平局。
            let lid = (i * 7919) % 1234 + 1;
            let ct = 1_700_000_000i64 + (i * 37) % 23;
            tx.execute(
                "INSERT INTO Msg_timecap VALUES (?1, ?2, ?3, 1, ?4, ?5)",
                params![
                    lid,
                    lid * 3,
                    (i % 5) + 1,
                    ct,
                    format!("body-{lid}").as_bytes()
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let backend = std::sync::Arc::new(CappedSqlBackend {
            conn: std::sync::Mutex::new(conn),
            queries: std::sync::Mutex::new(Vec::new()),
            cap: 500,
        });
        let svc =
            Service::new(crate::service::Config::default()).with_read_backend(backend.clone());
        let shards = vec!["message_0.db".to_string()];
        let table = "Msg_timecap";

        // 先实证旧分页为什么漏：旧 SQL LIMIT 2000 经过 500 行硬截断只回 500 行，触发 < 2000 提前 break。
        let legacy_sql = format!(
            "SELECT m.local_id, COALESCE(m.sort_seq, 0), m.real_sender_id, m.local_type, \
             m.create_time, hex(m.message_content) FROM \"{table}\" AS m \
             WHERE (m.create_time > 1699999999 OR (m.create_time = 1699999999 AND m.local_id > -1)) \
              ORDER BY m.create_time ASC, m.local_id ASC LIMIT 2000"
        );
        let legacy_first = svc.sql("message_0.db", &legacy_sql).unwrap();
        assert_eq!(legacy_first[0].rows.len(), 500, "快照硬上限必须只回 500 行");

        for (after_time, before_time) in [
            (Some(1_699_999_999i64), None),
            (Some(1_700_000_005i64), Some(1_700_000_019i64)),
            (None, Some(1_700_000_002i64)),
        ] {
            backend
                .queries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            let got = pull_raw_rows_cancellable(
                &svc,
                RowSelection {
                    shards: &shards,
                    table,
                    after_time,
                    before_time,
                },
                0,
                1,
                "测试会话",
                None,
                &mut |_| {},
            )
            .unwrap();

            // 参考值：同一 WHERE 初值语义与 ORDER BY，不分页、不经过 500 行截断直接取全集。
            let cursor_ts = after_time.unwrap_or(0);
            let upper_sql = before_time
                .map(|b| format!(" AND m.create_time <= {b}"))
                .unwrap_or_default();
            let ref_sql = format!(
                "SELECT m.local_id, COALESCE(m.sort_seq, 0), m.real_sender_id, m.local_type, \
                 m.create_time, hex(m.message_content) FROM \"{table}\" AS m \
                 WHERE (m.create_time > {cursor_ts} OR (m.create_time = {cursor_ts} AND m.local_id > -1)) \
                 {upper_sql} ORDER BY m.create_time ASC, m.local_id ASC"
            );
            let expected_tuples: Vec<RawRowTuple> = {
                let guard = backend.conn.lock().unwrap_or_else(|p| p.into_inner());
                let (_, rows) = query_cell_strings(&guard, &ref_sql, usize::MAX).unwrap();
                rows.into_iter()
                    .map(|r| {
                        (
                            "message_0.db".to_string(),
                            r[0].clone(),
                            r[1].parse().unwrap_or(0),
                            r[2].parse().unwrap_or(0),
                            r[3].parse().unwrap_or(0),
                            r[4].parse().unwrap_or(0),
                            crate::parse::decode_hex(&r[5]).unwrap_or_default(),
                        )
                    })
                    .collect()
            };
            let got_tuples: Vec<RawRowTuple> = got.iter().map(raw_row_tuple).collect();
            assert_eq!(
                got_tuples, expected_tuples,
                "窗口 ({after_time:?}, {before_time:?}) 不漏不重且顺序一致"
            );
            if after_time == Some(1_699_999_999) && before_time.is_none() {
                assert_eq!(got.len(), 1234, "完整时间窗必须拉到全部 1234 行");
            } else {
                assert!(!got.is_empty() && got.len() < 1234);
            }
            let recorded = backend.queries.lock().unwrap_or_else(|p| p.into_inner());
            if !expected_tuples.is_empty() {
                assert!(!recorded.is_empty(), "至少发起一次分页查询");
            }
            for q in recorded.iter() {
                assert!(
                    q.contains("LIMIT 500"),
                    "时间窗分页 SQL 必须 LIMIT 500: {q}"
                );
                assert!(!q.contains("LIMIT 2000"), "不得再发 LIMIT 2000: {q}");
                assert!(
                    crate::sqlguard::check(q).is_ok(),
                    "分页 SQL 必须过 sqlguard"
                );
            }
        }

        // 取消检查保持原行为：取消标志置位时直接返回空结果且不发起 SQL。
        let cancel = AtomicBool::new(true);
        backend
            .queries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let canceled = pull_raw_rows_cancellable(
            &svc,
            RowSelection {
                shards: &shards,
                table,
                after_time: Some(1_699_999_999),
                before_time: None,
            },
            0,
            1,
            "测试会话",
            Some(&cancel),
            &mut |_| {},
        )
        .unwrap();
        assert!(canceled.is_empty());
        assert!(backend
            .queries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
    }
}
