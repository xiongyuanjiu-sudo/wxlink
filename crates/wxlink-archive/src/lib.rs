//! 个人归档（离线）—— 列出导出会话、跨来源检索聊天记录。
//!
//! # 为什么归档检索完全离线
//!
//! 已经导出的 `.db` / `.json` / `.html` 本身就是完整的会话快照。
//! 检索历史消息不应该再要求微信登录、engine 常驻或再次注入 ——
//! 那既慢，又把「只想翻旧记录」变成了一次有风险的操作。
//!
//! 归档来源只认 `export-chat` 的输出格式；单个文件或整个目录都可以作为根。
//! 目录递归时跳过符号链接、构建目录和已导出的 `*_media` 资源目录，
//! 避免误扫媒体文件或跟随链接跑出归档目录。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

#[cfg(feature = "backup")]
pub mod backup;
mod check;
pub mod export;
pub use check::{check_archive, check_archives, ArchiveCheckReport};
mod sources;
use sources::Sources;
pub mod sqlite;
mod stream;
mod writer;
#[cfg(test)]
use wxlink_formats::read_json_bundle;
use wxlink_formats::{ExportBundleMeta, ExportRecord};

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("数据库错误：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("{0}")]
    Other(String),
}

impl From<ArchiveError> for wxlink_common::error::WxError {
    fn from(error: ArchiveError) -> Self {
        match error {
            ArchiveError::Database(e) => Self::Database(e.to_string()),
            ArchiveError::Other(message) => Self::Other(message),
        }
    }
}

type Result<T> = std::result::Result<T, ArchiveError>;

/// 归档来源格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveFormat {
    Sqlite,
    Json,
    Html,
}

impl ArchiveFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Json => "json",
            Self::Html => "html",
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "db" | "sqlite" | "sqlite3" => Some(Self::Sqlite),
            "json" => Some(Self::Json),
            "html" | "htm" => Some(Self::Html),
            _ => None,
        }
    }
}

/// 一个可用的归档来源（通常对应一次 `export-chat` 导出）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveSourceInfo {
    #[serde(skip)]
    own_wxid: String,
    /// 单个输入使用相对路径；多个输入使用绝对路径，区分不同目录中的同名快照。
    pub file: String,
    pub format: String,
    pub session_wxid: String,
    pub session_display: String,
    pub message_count: usize,
    pub max_create_time: i64,
    pub exported_at: String,
}

/// 归档会话列表结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveListReport {
    pub root: String,
    pub sources: Vec<ArchiveSourceInfo>,
    pub warnings: Vec<String>,
}

/// 归档检索条件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveSearchQuery {
    /// 正文或引用里的子串（双方按 Rust `to_lowercase` 转小写；不能为空）。
    #[serde(default)]
    pub text: String,
    /// 仅显式要求时解码 SQLite 详情，普通查询保持逐行借用。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub details: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dedup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_status: Option<String>,
    /// 会话过滤：匹配会话名 / wxid / 来源文件路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// 发送者过滤：匹配发送者 wxid / 显示名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// 消息类型精确匹配（text / image / file / ...）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 起始 Unix 秒级时间戳（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_time: Option<i64>,
    /// 截止 Unix 秒级时间戳（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_time: Option<i64>,
    /// 最多返回多少条；0 按默认 50，最大 500。
    #[serde(default)]
    pub limit: usize,
}

impl ArchiveSearchQuery {
    pub const DEFAULT_LIMIT: usize = 50;
    pub const MAX_LIMIT: usize = 500;

    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            Self::DEFAULT_LIMIT
        } else {
            self.limit.min(Self::MAX_LIMIT)
        }
    }
}

/// 单条检索命中。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveHit {
    pub source_file: String,
    pub session_wxid: String,
    pub session_display: String,
    pub shard: String,
    pub local_id: String,
    pub sort_seq: i64,
    pub create_time: i64,
    pub time_text: String,
    pub kind: String,
    pub is_self: bool,
    pub sender_wxid: String,
    pub sender_display: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_detail: Option<String>,
}

/// 检索报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveSearchReport {
    pub root: String,
    pub query: ArchiveSearchQuery,
    pub scanned_sources: usize,
    pub matched_sources: usize,
    pub total_matches: usize,
    pub truncated: bool,
    pub hits: Vec<ArchiveHit>,
    pub warnings: Vec<String>,
    pub seconds: f64,
}

/// 列出归档里的可用会话来源。
pub fn list_archive_sessions(root: &Path) -> Result<ArchiveListReport> {
    list_archives(&[root])
}

pub fn list_archives(roots: &[impl AsRef<Path>]) -> Result<ArchiveListReport> {
    let Sources {
        root,
        files,
        mut warnings,
    } = Sources::collect(roots)?;
    let mut sources = Vec::new();
    for (path, rel) in files {
        match scan_source(&rel, &path, |_, _| {}) {
            Ok(info) => sources.push(info),
            Err(e) => warnings.push(format!("跳过 {rel}: {e}")),
        }
    }
    sources.sort_by(|a, b| {
        b.max_create_time
            .cmp(&a.max_create_time)
            .then_with(|| a.file.cmp(&b.file))
    });
    Ok(ArchiveListReport {
        root,
        sources,
        warnings,
    })
}

/// 在归档中按条件检索消息（跨 `.db` / `.json` / `.html` 来源）。
pub fn search_archive(root: &Path, query: &ArchiveSearchQuery) -> Result<ArchiveSearchReport> {
    search_archives(&[root], query)
}

pub fn search_archives(
    roots: &[impl AsRef<Path>],
    query: &ArchiveSearchQuery,
) -> Result<ArchiveSearchReport> {
    if query.text.trim().is_empty() {
        return Err(ArchiveError::Other("搜索关键词不能为空".into()));
    }
    query_archive(roots, query)
}

/// 先跨来源选出最近的 N 条，再从早到晚展示，避免取到最旧的 N 条。
pub fn archive_timeline(root: &Path, query: &ArchiveSearchQuery) -> Result<ArchiveSearchReport> {
    archives_timeline(&[root], query)
}

pub fn archives_timeline(
    roots: &[impl AsRef<Path>],
    query: &ArchiveSearchQuery,
) -> Result<ArchiveSearchReport> {
    let mut report = query_archive(roots, query)?;
    report.hits.reverse();
    Ok(report)
}

fn query_archive(
    roots: &[impl AsRef<Path>],
    query: &ArchiveSearchQuery,
) -> Result<ArchiveSearchReport> {
    let t0 = Instant::now();
    let Sources {
        root,
        files,
        mut warnings,
    } = Sources::collect(roots)?;
    let needle_text = query.text.trim().to_lowercase();
    let needles = SearchNeedles {
        text: needle_text,
        target: normalize_opt(query.target.as_deref()),
        sender: normalize_opt(query.sender.as_deref()),
        kind: normalize_opt(query.kind.as_deref()),
    };
    let limit = query.effective_limit();

    let mut scanned_sources = 0usize;
    let mut matched_sources = 0usize;
    let mut hits: Vec<ArchiveHit> = Vec::new();
    let mut total_matches = 0;
    let newest = |a: &ArchiveHit, b: &ArchiveHit| {
        b.create_time
            .cmp(&a.create_time)
            .then_with(|| b.sort_seq.cmp(&a.sort_seq))
            .then_with(|| {
                b.local_id
                    .parse::<i64>()
                    .unwrap_or(0)
                    .cmp(&a.local_id.parse::<i64>().unwrap_or(0))
            })
            .then_with(|| a.source_file.cmp(&b.source_file))
    };

    let mut seen = HashMap::<_, HashSet<_>>::new();
    for (path, rel) in files {
        // 文件末尾可能损坏，扫描成功后再合并，避免残留部分命中。
        let mut pending = HashSet::new();
        let mut previous = None;
        let mut local = Vec::new();
        let mut cutoff = hits.get(limit - 1).map(|h| h.create_time);
        let mut count = 0;
        // 同一来源的会话名、标识和路径固定，名称过滤只需计算一次。
        let mut target_matches = None;
        let result = scan_source(&rel, &path, |info, rec| {
            let selected = target_matches.get_or_insert_with(|| {
                needles.target.as_ref().is_none_or(|target| {
                    info.session_wxid.to_lowercase().contains(target)
                        || info.session_display.to_lowercase().contains(target)
                        || info.file.to_lowercase().contains(target)
                })
            });
            if !*selected || !passes_filters(&rec, query, &needles) {
                return;
            }
            let matches = |s: &str| s.to_lowercase().contains(&needles.text);
            let mut detail = None;
            if !needles.text.is_empty()
                && !matches(rec.text)
                && !rec.quote_text.is_some_and(matches)
            {
                if !query.details {
                    return;
                }
                detail = rec.detail.find(matches);
                if detail.is_none() {
                    return;
                }
            }
            // 不用正文猜测身份，缺少稳定标识的旧快照保留每次命中。
            if query.dedup
                && !info.own_wxid.is_empty()
                && !info.session_wxid.is_empty()
                && !rec.shard.is_empty()
                && !rec.local_id.is_empty()
            {
                let existing = previous.get_or_insert_with(|| {
                    seen.get(&(info.own_wxid.clone(), info.session_wxid.clone()))
                });
                let key = (
                    rec.shard.to_owned(),
                    rec.local_id.to_owned(),
                    rec.sort_seq,
                    rec.create_time,
                );
                if existing.is_some_and(|set| set.contains(&key)) || !pending.insert(key) {
                    return;
                }
            }
            count += 1;
            // 已进入前 N 的旧来源和本地批次共同提供时间下界；同秒消息仍需按序号比较。
            if cutoff.is_some_and(|time| rec.create_time < time) {
                return;
            }
            let mut hit = hit_from_record(info, rec);
            hit.matched_detail = detail;
            local.push(hit);
            // 常见词可能命中整份归档，只保留仍可能进入最终结果的记录。
            if local.len() == 2 * limit {
                local.sort_by(newest);
                local.truncate(limit);
                cutoff = Some(local[limit - 1].create_time);
            }
        });
        let info = match result {
            Ok(info) => info,
            Err(e) => {
                warnings.push(format!("跳过 {rel}: {e}"));
                continue;
            }
        };
        if !pending.is_empty() {
            match seen.entry((info.own_wxid, info.session_wxid)) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(pending);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().extend(pending)
                }
            }
        }
        scanned_sources += 1;
        if count > 0 {
            matched_sources += 1;
            total_matches += count;
            hits.extend(local);
            hits.sort_by(newest);
            hits.truncate(limit);
        }
    }

    let truncated = total_matches > limit;

    let mut effective_query = query.clone();
    effective_query.limit = limit;

    Ok(ArchiveSearchReport {
        root,
        query: effective_query,
        scanned_sources,
        matched_sources,
        total_matches,
        truncated,
        hits,
        warnings,
        seconds: t0.elapsed().as_secs_f64(),
    })
}

fn normalize_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
}

struct SearchNeedles {
    text: String,
    target: Option<String>,
    sender: Option<String>,
    kind: Option<String>,
}

enum Details<'a> {
    Fields(&'a BTreeMap<String, String>),
    Json(&'a str),
}

impl Details<'_> {
    fn find(&self, matches: impl Fn(&str) -> bool) -> Option<String> {
        let decoded;
        let fields = match self {
            Self::Fields(fields) => *fields,
            Self::Json(raw) => {
                if raw.is_empty() || *raw == "{}" {
                    return None;
                }
                decoded = serde_json::from_str::<BTreeMap<String, String>>(raw).ok()?;
                &decoded
            }
        };
        // 只查展示字段，避免命中内部编号、文件摘要或 JSON 键名。
        for key in ["trans", "des", "file_name"] {
            if let Some(value) = fields.get(key).filter(|v| matches(v)) {
                return Some(value.clone());
            }
        }
        if let Some(raw) = fields.get("record_items_json") {
            if let Ok(items) = serde_json::from_str::<Vec<wxlink_formats::RecordItem>>(raw) {
                if let Some(value) = find_item(&items, &matches) {
                    return Some(value.into());
                }
            }
        }
        #[derive(Deserialize)]
        struct Article {
            title: String,
            #[serde(default)]
            digest: String,
        }
        let articles = serde_json::from_str::<Vec<Article>>(fields.get("articles_json")?).ok()?;
        articles
            .into_iter()
            .flat_map(|a| [a.title, a.digest])
            .find(|s| matches(s))
    }
}

fn find_item<'a>(
    items: &'a [wxlink_formats::RecordItem],
    matches: &impl Fn(&str) -> bool,
) -> Option<&'a str> {
    items.iter().find_map(|item| {
        [item.title.as_str(), item.desc.as_str()]
            .into_iter()
            .find(|s| matches(s))
            .or_else(|| find_item(&item.items, matches))
    })
}

// SQLite 的文本只在当前行有效。列表和未命中的行无需复制字符串。
struct MessageRef<'a> {
    media_status: &'a str,
    media_path: &'a str,
    media_size: u64,
    detail: Details<'a>,
    shard: &'a str,
    local_id: &'a str,
    sort_seq: i64,
    create_time: i64,
    time_text: &'a str,
    kind: &'a str,
    is_self: bool,
    sender_wxid: &'a str,
    sender_display: &'a str,
    text: &'a str,
    quote_text: Option<&'a str>,
}

impl<'a> From<&'a ExportRecord> for MessageRef<'a> {
    fn from(r: &'a ExportRecord) -> Self {
        Self {
            shard: &r.shard,
            media_status: r.media.as_ref().map_or("", |m| m.status.as_str()),
            media_path: r.media.as_ref().map_or("", |m| m.rel_path.as_str()),
            media_size: r.media.as_ref().map_or(0, |m| m.size),
            local_id: &r.local_id,
            sort_seq: r.sort_seq,
            create_time: r.create_time,
            time_text: &r.time_text,
            kind: &r.kind,
            is_self: r.is_self,
            sender_wxid: &r.sender_wxid,
            sender_display: &r.sender_display,
            text: &r.text,
            quote_text: r.quote_text.as_deref(),
            detail: Details::Fields(&r.detail),
        }
    }
}

fn passes_filters(
    rec: &MessageRef<'_>,
    query: &ArchiveSearchQuery,
    needles: &SearchNeedles,
) -> bool {
    if let Some(wanted) = &query.media_status {
        let status = match rec.media_status {
            "" => "none",
            "ok_copied" => "copied",
            s => s,
        };
        if wanted != status && wanted != rec.media_status {
            return false;
        }
    }
    if let Some(after) = query.after_time {
        if rec.create_time < after {
            return false;
        }
    }
    if let Some(before) = query.before_time {
        if rec.create_time > before {
            return false;
        }
    }
    if let Some(kind) = &needles.kind {
        if rec.kind.to_lowercase() != *kind {
            return false;
        }
    }
    if let Some(sender) = &needles.sender {
        let hit = rec.sender_wxid.to_lowercase().contains(sender)
            || rec.sender_display.to_lowercase().contains(sender)
            || (rec.is_self && sender == "我");
        if !hit {
            return false;
        }
    }
    true
}

fn hit_from_record(info: &ArchiveSourceInfo, rec: MessageRef<'_>) -> ArchiveHit {
    ArchiveHit {
        source_file: info.file.clone(),
        session_wxid: info.session_wxid.clone(),
        session_display: info.session_display.clone(),
        shard: rec.shard.into(),
        local_id: rec.local_id.into(),
        sort_seq: rec.sort_seq,
        create_time: rec.create_time,
        time_text: rec.time_text.into(),
        kind: rec.kind.into(),
        is_self: rec.is_self,
        sender_wxid: rec.sender_wxid.into(),
        sender_display: rec.sender_display.into(),
        text: rec.text.into(),
        quote_text: rec.quote_text.filter(|s| !s.is_empty()).map(str::to_owned),
        matched_detail: None,
    }
}

fn scan_source(
    file: &str,
    path: &Path,
    mut visit: impl FnMut(&ArchiveSourceInfo, MessageRef<'_>),
) -> Result<ArchiveSourceInfo> {
    let format = ArchiveFormat::from_path(path)
        .ok_or_else(|| ArchiveError::Other(format!("不支持的归档来源类型: {}", path.display())))?;
    let mut accept = |info: &mut ArchiveSourceInfo, rec: MessageRef<'_>| {
        info.message_count += 1;
        info.max_create_time = info.max_create_time.max(rec.create_time);
        visit(info, rec);
    };
    match format {
        ArchiveFormat::Sqlite => {
            let conn = sqlite::open_snapshot(path)?;
            let mut info = build_source_info(file, path, format, sqlite::load_sqlite_meta(&conn));
            sqlite::scan(&conn, |rec| accept(&mut info, rec))?;
            Ok(info)
        }
        ArchiveFormat::Json | ArchiveFormat::Html => stream::scan(file, path, format, accept),
    }
}

fn build_source_info(
    file: &str,
    path: &Path,
    format: ArchiveFormat,
    meta: ExportBundleMeta,
) -> ArchiveSourceInfo {
    let mut display = if meta.session_display.is_empty() {
        meta.session_wxid.clone()
    } else {
        meta.session_display.clone()
    };
    if display.is_empty() {
        display = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "未知会话".into());
    }
    ArchiveSourceInfo {
        own_wxid: meta.own_wxid,
        file: file.to_owned(),
        format: format.as_str().to_string(),
        session_wxid: meta.session_wxid,
        session_display: display,
        message_count: 0,
        max_create_time: meta.max_create_time,
        exported_at: meta.exported_at,
    }
}

pub use wxlink_paths::is_link;

fn collect_candidates(root: &Path) -> Result<Vec<PathBuf>> {
    let meta = fs::symlink_metadata(root)
        .map_err(|e| ArchiveError::Other(format!("打不开归档路径 {}: {e}", root.display())))?;
    if is_link(&meta) {
        return Err(ArchiveError::Other(
            "请直接指定归档路径，不能使用链接".into(),
        ));
    }
    if meta.is_file() {
        if ArchiveFormat::from_path(root).is_none() {
            return Err(ArchiveError::Other(format!(
                "不支持的归档文件类型（支持 .db/.sqlite/.sqlite3/.json/.html/.htm）: {}",
                root.display()
            )));
        }
        return Ok(vec![root.to_path_buf()]);
    }
    if !meta.is_dir() {
        return Err(ArchiveError::Other(format!(
            "归档路径既不是文件也不是目录: {}",
            root.display()
        )));
    }
    let mut out = Vec::new();
    walk_dir(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| ArchiveError::Other(format!("读取归档目录 {} 失败: {e}", dir.display())))?
        .collect::<std::io::Result<_>>()
        .map_err(|e| ArchiveError::Other(format!("枚举归档目录失败: {e}")))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        // 不跟随符号链接/联接点：归档目录里不该出现，跟随还可能成环或跑出根目录。
        let ft = entry
            .metadata()
            .map_err(|e| ArchiveError::Other(format!("读取归档文件信息失败: {e}")))?;
        if is_link(&ft) {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if matches!(name_text.as_ref(), ".git" | "target" | "node_modules")
                || name_text.ends_with("_media")
            {
                continue;
            }
            walk_dir(&path, out)?;
        } else if ft.is_file() && ArchiveFormat::from_path(&path).is_some() {
            out.push(path);
        }
    }
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| ArchiveError::Other(format!("取当前目录失败: {e}")))?;
        Ok(cwd.join(path))
    }
}

fn rel_display(root: &Path, path: &Path) -> String {
    let base = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    let rel = path.strip_prefix(base).unwrap_or(path);
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            parts.push(seg.to_string_lossy().replace('\\', "/"));
        }
    }
    if parts.is_empty() {
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string())
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use std::sync::atomic::{AtomicU64, Ordering};
    use wxlink_formats::render_html;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "wxlink-archive-test-{tag}-{}-{n}-{seq}",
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

    struct Row<'a> {
        id: &'a str,
        ts: i64,
        sender: &'a str,
        display: &'a str,
        kind: &'a str,
        text: &'a str,
        quote: Option<&'a str>,
    }

    fn make_record(r: &Row<'_>) -> ExportRecord {
        ExportRecord {
            shard: "message_0.db".into(),
            local_id: r.id.into(),
            sort_seq: r.ts,
            create_time: r.ts,
            time_text: format!(
                "1970-01-01 {:02}:{:02}:{:02}",
                r.ts / 3600,
                r.ts / 60 % 60,
                r.ts % 60
            ),
            local_type: 1,
            kind: r.kind.into(),
            is_self: r.sender == "wxid_me",
            sender_id: "1".into(),
            sender_wxid: r.sender.into(),
            sender_display: r.display.into(),
            text: r.text.into(),
            quote_text: r.quote.map(String::from),
            detail: Default::default(),
            media: None,
            error: None,
        }
    }

    #[test]
    fn sqlite_snapshot_rebuild_rolls_back_schema_and_data() {
        let dir = TempDir::new("rollback");
        let path = dir.path().join("snapshot.db");
        let meta = ExportBundleMeta {
            session_wxid: "demo".into(),
            ..Default::default()
        };
        let record = make_record(&Row {
            id: "7",
            ts: 42,
            sender: "a",
            display: "甲",
            kind: "text",
            text: "旧记录",
            quote: Some("引用"),
        });
        sqlite::write_decoded_sqlite(&path, &meta, &[record]).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_write BEFORE INSERT ON _wxlink_meta WHEN NEW.key='row_count'
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
            )
            .unwrap();
        let error =
            sqlite::write_decoded_sqlite(&path, &ExportBundleMeta::default(), &[]).unwrap_err();
        assert!(error.to_string().contains("fixture"));
        let (saved, rows) = sqlite::read_sqlite_export_readonly(&path).unwrap();
        assert_eq!(saved.session_wxid, "demo");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "旧记录");
        assert_eq!(rows[0].quote_text.as_deref(), Some("引用"));
    }

    fn write_db(path: &Path, wxid: &str, display: &str, exported_at: &str, rows: &[Row<'_>]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE _wxlink_meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE decoded_messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 shard TEXT, local_id TEXT, sort_seq INTEGER, create_time INTEGER,
                 time_text TEXT, local_type INTEGER, kind TEXT, is_self INTEGER,
                 sender_id TEXT, sender_wxid TEXT, sender_display TEXT,
                 text TEXT, quote_text TEXT, detail_json TEXT,
                 media_rel_path TEXT, media_status TEXT, media_mime TEXT, error TEXT
             );",
        )
        .unwrap();
        let max_ts = rows.iter().map(|r| r.ts).max().unwrap_or(0);
        let meta = [
            ("schema_version", "2".to_string()),
            ("session_wxid", wxid.to_string()),
            ("session_display", display.to_string()),
            ("exported_at", exported_at.to_string()),
            ("max_create_time", max_ts.to_string()),
            ("row_count", rows.len().to_string()),
        ];
        for (k, v) in meta {
            conn.execute(
                "INSERT INTO _wxlink_meta (key, value) VALUES (?1, ?2)",
                params![k, v],
            )
            .unwrap();
        }
        for r in rows {
            let rec = make_record(r);
            conn.execute(
                "INSERT INTO decoded_messages (
                    shard, local_id, sort_seq, create_time, time_text, local_type,
                    kind, is_self, sender_id, sender_wxid, sender_display, text,
                    quote_text, detail_json, media_rel_path, media_status, media_mime, error
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![
                    rec.shard,
                    rec.local_id,
                    rec.sort_seq,
                    rec.create_time,
                    rec.time_text,
                    rec.local_type,
                    rec.kind,
                    if rec.is_self { 1 } else { 0 },
                    rec.sender_id,
                    rec.sender_wxid,
                    rec.sender_display,
                    rec.text,
                    rec.quote_text.as_deref().unwrap_or(""),
                    "",
                    "",
                    "",
                    "",
                    "",
                ],
            )
            .unwrap();
        }
    }

    fn write_html_and_json(dir: &Path) {
        let meta = ExportBundleMeta {
            schema_version: 2,
            session_wxid: "123@chatroom".into(),
            session_display: "项目群".into(),
            exported_at: "2026-01-02 10:00:00".into(),
            max_create_time: 5000,
            ..Default::default()
        };
        let group_rows = [
            Row {
                id: "10",
                ts: 4000,
                sender: "wxid_bob",
                display: "李四",
                kind: "text",
                text: "Hello World",
                quote: None,
            },
            Row {
                id: "11",
                ts: 5000,
                sender: "wxid_bob",
                display: "李四",
                kind: "text",
                text: "今天吃什么？",
                quote: None,
            },
        ];
        let bundle = wxlink_formats::ExportBundle {
            schema_version: 2,
            meta,
            messages: group_rows.iter().map(make_record).collect(),
        };
        let html = render_html(&bundle).unwrap();
        fs::write(dir.join("group.html"), html).unwrap();

        let notes_meta = ExportBundleMeta {
            schema_version: 2,
            session_wxid: "wxid_notes".into(),
            session_display: "笔记".into(),
            exported_at: "2026-01-01 12:00:00".into(),
            max_create_time: 1500,
            ..Default::default()
        };
        let notes_rows = [Row {
            id: "1",
            ts: 1500,
            sender: "wxid_me",
            display: "我",
            kind: "text",
            text: "今天的笔记",
            quote: None,
        }];
        let notes_bundle = wxlink_formats::ExportBundle {
            schema_version: 2,
            meta: notes_meta,
            messages: notes_rows.iter().map(make_record).collect(),
        };
        fs::write(
            dir.join("notes.json"),
            serde_json::to_string_pretty(&notes_bundle).unwrap(),
        )
        .unwrap();
    }

    fn make_archive(tag: &str) -> TempDir {
        let dir = TempDir::new(tag);
        let root = dir.path();
        let alice_rows = [
            Row {
                id: "1",
                ts: 1000,
                sender: "wxid_alice",
                display: "张三",
                kind: "text",
                text: "今天吃什么",
                quote: None,
            },
            Row {
                id: "2",
                ts: 2000,
                sender: "wxid_me",
                display: "我",
                kind: "text",
                text: "随便",
                quote: Some("旧引用"),
            },
            Row {
                id: "3",
                ts: 3000,
                sender: "wxid_alice",
                display: "张三",
                kind: "image",
                text: "[图片]",
                quote: None,
            },
        ];
        write_db(
            &root.join("alice.db"),
            "wxid_alice",
            "张三",
            "2026-01-01 10:00:00",
            &alice_rows,
        );
        write_html_and_json(root);
        // 无 decoded_messages 的旧库应被跳过并进入 warnings，而不是让整个检索失败。
        let bad = Connection::open(root.join("legacy.db")).unwrap();
        bad.execute_batch("CREATE TABLE raw_msg (id INTEGER);")
            .unwrap();
        dir
    }

    fn base_query(text: &str) -> ArchiveSearchQuery {
        ArchiveSearchQuery {
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn overlapping_roots_keep_first_valid_copy_and_resolve_media_locally() {
        let dir = make_archive("roots");
        let root = dir.path();
        let backup = root.join("backup");
        fs::create_dir(&backup).unwrap();
        let path = root.join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        bundle.meta.own_wxid = "me".into();
        bundle.messages[0].media = Some(wxlink_formats::MediaResolution {
            status: "copied".into(),
            rel_path: "test.pdf".into(),
            ..Default::default()
        });
        fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        fs::write(backup.join("notes.html"), render_html(&bundle).unwrap()).unwrap();
        fs::write(backup.join("test.pdf"), b"synthetic").unwrap();
        let roots = [
            backup.clone(),
            path.clone(),
            backup.join("notes.html"),
            root.join("alice.db"),
        ];
        let checks = check_archives(&roots).unwrap();
        assert_eq!(checks.sources.len(), 3);
        assert_eq!(checks.sources[0].present, 1);
        assert_eq!(checks.sources[1].problems, 1);
        let mut query = base_query("今天的笔记");
        assert_eq!(search_archives(&roots, &query).unwrap().total_matches, 2);
        query.dedup = true;
        let result = search_archives(&roots, &query).unwrap();
        assert_eq!(result.total_matches, 1);
        assert_eq!(result.scanned_sources, 3);
        assert!(result.hits[0].source_file.ends_with("backup/notes.html"));
        let reversed = search_archives(&[path, backup], &query).unwrap();
        assert!(reversed.hits[0].source_file.ends_with("notes.json"));
    }

    #[test]
    fn check_counts_local_references_and_skips_nonlocal_media() {
        let dir = make_archive("check");
        let root = dir.path();
        let path = root.join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        let template = bundle.messages.pop().unwrap();
        fs::create_dir(root.join("notes_media")).unwrap();
        fs::write(root.join("notes_media/test #1.pdf"), b"123").unwrap();
        for (status, relative, size) in [
            ("copied", "notes_media/test #1.pdf", 3),
            ("ok_copied", "notes_media/test #1.pdf", 4),
            ("thumb_only", "notes_media/missing.jpg", 2),
            ("decrypted", "../outside", 0),
            ("extracted_silk", "", 0),
            ("copied", "notes_media", 0),
            ("remote_only", "https://example.org/test", 3),
            ("located", "../outside", 0),
            ("not_downloaded", "", 0),
        ] {
            let mut row = template.clone();
            row.media = Some(wxlink_formats::MediaResolution {
                status: status.into(),
                rel_path: relative.into(),
                size,
                mime: String::new(),
                source_path: "ignored".into(),
            });
            bundle.messages.push(row);
        }
        fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        fs::write(root.join("group.html"), render_html(&bundle).unwrap()).unwrap();
        let db = Connection::open(root.join("alice.db")).unwrap();
        db.execute("UPDATE decoded_messages SET media_status='copied',media_rel_path='notes_media/test #1.pdf' WHERE id=3",[]).unwrap();
        drop(db);
        let report = check_archive(root).unwrap();
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(report.sources.len(), 3);
        let db = &report.sources[0];
        assert_eq!((db.present, db.size_checked, db.problems), (1, 0, 0));
        assert_eq!(db.kinds["image"], 1);
        for source in &report.sources[1..] {
            assert_eq!(source.messages, 9);
            assert_eq!(source.days["1970-01-01"], 9);
            assert_eq!(source.media_statuses["remote_only"], 1);
            assert_eq!(
                (
                    source.local,
                    source.present,
                    source.size_checked,
                    source.problems
                ),
                (6, 2, 2, 5)
            );
            assert!(source.examples[0].contains("大小不符"));
            assert!(source.examples[1].contains("附件缺失"));
            assert!(source.examples[2].contains("路径不在归档内"));
        }
        assert_eq!(
            fs::read(root.join("notes_media/test #1.pdf")).unwrap(),
            b"123"
        );
    }

    #[test]
    fn check_limits_examples_and_discards_invalid_sources() {
        let dir = TempDir::new("check-limit");
        let root = dir.path();
        write_html_and_json(root);
        let path = root.join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        let mut row = bundle.messages.pop().unwrap();
        row.media = Some(wxlink_formats::MediaResolution {
            status: "copied".into(),
            rel_path: "missing".into(),
            size: 0,
            mime: String::new(),
            source_path: String::new(),
        });
        bundle.messages = vec![row; 25];
        fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        let html = render_html(&bundle).unwrap();
        fs::write(
            root.join("group.html"),
            html.split("</script>").next().unwrap(),
        )
        .unwrap();
        let report = check_archive(root).unwrap();
        assert_eq!(report.sources.len(), 1);
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(report.sources[0].problems, 25);
        assert_eq!(report.sources[0].examples.len(), 20);
    }

    #[test]
    fn dedup_respects_owner_session_and_valid_source_boundaries() {
        let dir = TempDir::new("dedup");
        let root = dir.path();
        write_html_and_json(root);
        let path = root.join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        bundle.meta.own_wxid = "me".into();
        let html = render_html(&bundle).unwrap();
        fs::write(root.join("a.html"), html.split("</script>").next().unwrap()).unwrap();
        fs::write(
            root.join("b.json"),
            format!("{}!", serde_json::to_string(&bundle).unwrap()),
        )
        .unwrap();
        fs::write(root.join("c.html"), html).unwrap();
        fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        let mut q = base_query("今天的笔记");
        assert_eq!(search_archive(root, &q).unwrap().total_matches, 2);
        q.dedup = true;
        let report = search_archive(root, &q).unwrap();
        assert_eq!(report.total_matches, 1);
        assert_eq!(report.hits[0].source_file, "c.html");
        assert_eq!(report.warnings.len(), 2);
        for (name, owner, session) in [
            ("other", "other", "wxid_notes"),
            ("room", "me", "room"),
            ("old1", "", "room"),
            ("old2", "", "room"),
        ] {
            bundle.meta.own_wxid = owner.into();
            bundle.meta.session_wxid = session.into();
            fs::write(
                root.join(format!("{name}.json")),
                serde_json::to_vec(&bundle).unwrap(),
            )
            .unwrap();
        }
        q.limit = 2;
        let report = search_archive(root, &q).unwrap();
        assert_eq!(report.total_matches, 5);
        assert_eq!(report.hits.len(), 2);
        assert!(report.truncated);
    }

    #[test]
    fn reordered_json_and_sqlite_share_media_filters_and_message_identity() {
        let dir = TempDir::new("media");
        let root = dir.path();
        write_html_and_json(root);
        let path = root.join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        bundle.meta.own_wxid = "me".into();
        bundle.messages[0].media = Some(wxlink_formats::MediaResolution {
            status: "ok_copied".into(),
            rel_path: "media/test.pdf".into(),
            mime: "application/pdf".into(),
            size: 10,
            source_path: String::new(),
        });
        fs::write(
            &path,
            format!(
                r#"{{"messages":{},"extra":true,"meta":{},"schema_version":2}}"#,
                serde_json::to_string(&bundle.messages).unwrap(),
                serde_json::to_string(&bundle.meta).unwrap()
            ),
        )
        .unwrap();
        let db_path = root.join("a.db");
        write_db(
            &db_path,
            "wxid_notes",
            "笔记",
            "",
            &[Row {
                id: "1",
                ts: 1500,
                sender: "wxid_me",
                display: "我",
                kind: "text",
                text: "今天的笔记",
                quote: None,
            }],
        );
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("INSERT INTO _wxlink_meta VALUES ('own_wxid','me'); UPDATE decoded_messages SET media_status='not_downloaded';").unwrap();
        drop(db);
        let mut q = base_query("今天的笔记");
        q.dedup = true;
        assert_eq!(search_archive(root, &q).unwrap().total_matches, 1);
        for (status, source) in [("copied", "notes.json"), ("not_downloaded", "a.db")] {
            q.media_status = Some(status.into());
            let report = search_archive(root, &q).unwrap();
            assert_eq!(report.hits[0].source_file, source);
        }
        q.media_status = Some("none".into());
        assert_eq!(search_archive(root, &q).unwrap().total_matches, 0);
    }

    #[test]
    fn details_are_optional_and_match_display_fields_once_per_parent() {
        let dir = make_archive("details");
        let path = dir.path().join("notes.json");
        let mut bundle = read_json_bundle(&path).unwrap();
        let fields = &mut bundle.messages[0].detail;
        fields.insert(
            "record_items_json".into(),
            r#"[{"items":[{"desc":"周末 Plan","data_id":"hidden-id"},{"title":"周末"}]}]"#.into(),
        );
        fields.insert(
            "articles_json".into(),
            r#"[{"title":"早报","digest":"新闻摘要"}]"#.into(),
        );
        fields.insert("trans".into(), "会议转写".into());
        let db = Connection::open(dir.path().join("alice.db")).unwrap();
        db.execute(
            "UPDATE decoded_messages SET detail_json=?1 WHERE id=1",
            [serde_json::to_string(fields).unwrap()],
        )
        .unwrap();
        drop(db);
        fs::write(&path, serde_json::to_string(&bundle).unwrap()).unwrap();
        fs::write(dir.path().join("group.html"), render_html(&bundle).unwrap()).unwrap();
        for (term, value) in [
            ("周末", "周末 Plan"),
            ("pLaN", "周末 Plan"),
            ("摘要", "新闻摘要"),
            ("转写", "会议转写"),
        ] {
            let mut q = base_query(term);
            assert_eq!(search_archive(dir.path(), &q).unwrap().total_matches, 0);
            q.details = true;
            let report = search_archive(dir.path(), &q).unwrap();
            assert_eq!(report.total_matches, 3);
            assert!(report
                .hits
                .iter()
                .all(|h| h.matched_detail.as_deref() == Some(value)));
            q.kind = Some("image".into());
            assert_eq!(search_archive(dir.path(), &q).unwrap().total_matches, 0);
        }
        for term in ["hidden-id", "record_items_json"] {
            let mut q = base_query(term);
            q.details = true;
            assert_eq!(search_archive(dir.path(), &q).unwrap().total_matches, 0);
        }
    }

    #[test]
    fn timeline_limits_after_combining_sources_and_preserves_search_contract() {
        let dir = make_archive("timeline");
        let mut q = ArchiveSearchQuery {
            limit: 4,
            ..Default::default()
        };
        let report = archive_timeline(dir.path(), &q).unwrap();
        assert_eq!(report.total_matches, 6);
        assert_eq!(report.matched_sources, 3);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.truncated);
        assert_eq!(
            report
                .hits
                .iter()
                .map(|h| h.create_time)
                .collect::<Vec<_>>(),
            [2000, 3000, 4000, 5000]
        );
        assert_eq!(report.hits[0].quote_text.as_deref(), Some("旧引用"));
        assert!(search_archive(dir.path(), &q).is_err());
        q.after_time = Some(1500);
        q.before_time = Some(4000);
        q.kind = Some("text".into());
        let report = archive_timeline(dir.path(), &q).unwrap();
        assert_eq!(
            report
                .hits
                .iter()
                .map(|h| h.create_time)
                .collect::<Vec<_>>(),
            [1500, 2000, 4000]
        );
        q.target = Some("项目群".into());
        q.sender = Some("李四".into());
        assert_eq!(archive_timeline(dir.path(), &q).unwrap().total_matches, 1);
    }

    #[test]
    fn timeline_cutoff_counts_old_rows_and_keeps_late_ties() {
        let dir = TempDir::new("timeline-ties");
        let path = dir.path().join("rows.db");
        let rows = [1, 9, 8, 7, 2, 9, 3, 9].map(|ts| Row {
            id: "1",
            ts,
            sender: "demo",
            display: "甲",
            kind: "text",
            text: "记录",
            quote: None,
        });
        write_db(&path, "demo", "测试", "", &rows);
        let db = Connection::open(&path).unwrap();
        db.execute("UPDATE decoded_messages SET local_id=CAST(id AS TEXT)", [])
            .unwrap();
        drop(db);
        let q = ArchiveSearchQuery {
            limit: 2,
            ..Default::default()
        };
        let report = archive_timeline(&path, &q).unwrap();
        assert_eq!(report.total_matches, 8);
        assert_eq!(
            report
                .hits
                .iter()
                .map(|h| h.local_id.as_str())
                .collect::<Vec<_>>(),
            ["6", "8"]
        );
    }

    #[test]
    fn listing_and_search_leave_both_snapshot_and_legacy_file_unchanged() {
        let dir = make_archive("readonly");
        let snapshot = dir.path().join("alice.db");
        let legacy = dir.path().join("legacy.db");
        let before = fs::read(&snapshot).unwrap();
        let raw = fs::read(&legacy).unwrap();
        list_archive_sessions(dir.path()).unwrap();
        search_archive(dir.path(), &base_query("项目")).unwrap();
        assert_eq!(before, fs::read(snapshot).unwrap());
        assert_eq!(raw, fs::read(legacy).unwrap());
        let missing = dir.path().join("missing.db");
        assert!(sqlite::read_sqlite_export_readonly(&missing).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn lists_sessions_across_formats_sorted_by_time() {
        let dir = make_archive("list");
        let rep = list_archive_sessions(dir.path()).unwrap();
        assert_eq!(rep.sources.len(), 3, "应识别 db/html/json 3 个来源");
        assert_eq!(rep.warnings.len(), 1, "旧库应给出跳过告警");
        assert!(rep.warnings[0].contains("legacy.db"));
        assert_eq!(rep.sources[0].session_display, "项目群");
        assert_eq!(rep.sources[0].format, "html");
        assert_eq!(rep.sources[0].message_count, 2);
        assert_eq!(rep.sources[1].session_display, "张三");
        assert_eq!(rep.sources[1].format, "sqlite");
        assert_eq!(rep.sources[1].file, "alice.db");
        assert_eq!(rep.sources[2].session_display, "笔记");
        assert_eq!(rep.sources[2].format, "json");

        // 单文件作为根也能直接列出。
        let single = list_archive_sessions(&dir.path().join("alice.db")).unwrap();
        assert_eq!(single.sources.len(), 1);
        assert_eq!(single.sources[0].file, "alice.db");
        assert_eq!(single.sources[0].session_wxid, "wxid_alice");
    }

    #[test]
    fn bad_final_row_discards_earlier_hits_from_that_source() {
        let dir = make_archive("bad-row");
        let db = Connection::open(dir.path().join("alice.db")).unwrap();
        db.execute("UPDATE decoded_messages SET text = NULL WHERE id = 3", [])
            .unwrap();
        drop(db);
        let report = search_archive(dir.path(), &base_query("今天")).unwrap();
        assert_eq!(
            (
                report.scanned_sources,
                report.matched_sources,
                report.total_matches
            ),
            (2, 2, 2)
        );
        assert!(report.hits.iter().all(|hit| hit.source_file != "alice.db"));
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("alice.db")));
        assert_eq!(list_archive_sessions(dir.path()).unwrap().sources.len(), 2);
    }

    #[test]
    fn scan_rejects_invalid_unused_columns_even_when_target_is_excluded() {
        let dir = make_archive("bad-optional-column");
        let path = dir.path().join("alice.db");
        let db = Connection::open(&path).unwrap();
        db.execute(
            "UPDATE decoded_messages SET media_mime=CAST(x'FF' AS TEXT) WHERE id=3",
            [],
        )
        .unwrap();
        drop(db);
        let mut q = base_query("今天");
        q.target = Some("项目群".into());
        let report = search_archive(&path, &q).unwrap();
        assert_eq!(report.scanned_sources, 0);
        assert_eq!(report.warnings.len(), 1);
        assert!(list_archive_sessions(&path).unwrap().sources.is_empty());
    }

    #[test]
    fn borrowed_scan_and_full_export_agree_on_message_fields() {
        let dir = make_archive("borrowed-scan");
        let path = dir.path().join("alice.db");
        let db = Connection::open(&path).unwrap();
        db.execute("UPDATE decoded_messages SET text='École', quote_text='ÉCOLE', detail_json=?1, media_status='ok', media_rel_path='demo.png', error='fixture' WHERE id=2", [r#"{"key":"value"}"#]).unwrap();
        drop(db);
        let report = search_archive(&path, &base_query("éCOLE")).unwrap();
        assert_eq!(report.total_matches, 1);
        let (_, rows) = sqlite::read_sqlite_export_readonly(&path).unwrap();
        let row = rows.iter().find(|r| r.text == "École").unwrap();
        let source = list_archive_sessions(&path).unwrap().sources.remove(0);
        let expected = hit_from_record(&source, MessageRef::from(row));
        assert_eq!(
            serde_json::to_value(&report.hits[0]).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(row.detail["key"], "value");
        assert_eq!(row.media.as_ref().unwrap().rel_path, "demo.png");
        assert_eq!(row.error.as_deref(), Some("fixture"));
    }

    #[test]
    fn scan_order_does_not_change_latest_hits_or_full_export_order() {
        let dir = make_archive("order");
        let path = dir.path().join("alice.db");
        let db = Connection::open(&path).unwrap();
        db.execute(
            "UPDATE decoded_messages SET text='相同', create_time=4000-id*1000",
            [],
        )
        .unwrap();
        drop(db);
        let mut q = base_query("相同");
        q.limit = 1;
        let report = search_archive(&path, &q).unwrap();
        assert_eq!(report.total_matches, 3);
        assert_eq!(report.hits[0].create_time, 3000);
        let (_, rows) = sqlite::read_sqlite_export_readonly(&path).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.create_time).collect::<Vec<_>>(),
            [1000, 2000, 3000]
        );
    }

    #[test]
    fn searches_text_quote_and_filters() {
        let dir = make_archive("search");
        let rep = search_archive(dir.path(), &base_query("今天")).unwrap();
        assert_eq!(rep.scanned_sources, 3);
        assert_eq!(rep.matched_sources, 3);
        assert_eq!(rep.total_matches, 3);
        assert!(!rep.truncated);
        assert_eq!(rep.warnings.len(), 1);
        // 按时间倒序：群聊 5000 -> 笔记 1500 -> 张三 1000
        assert_eq!(
            rep.hits.iter().map(|h| h.create_time).collect::<Vec<_>>(),
            vec![5000, 1500, 1000]
        );
        assert_eq!(rep.hits[0].session_display, "项目群");
        assert_eq!(rep.hits[1].source_file, "notes.json");

        // 引用内容也能搜到。
        let quoted = search_archive(dir.path(), &base_query("旧引用")).unwrap();
        assert_eq!(quoted.total_matches, 1);
        assert_eq!(quoted.hits[0].create_time, 2000);
        assert_eq!(quoted.hits[0].sender_display, "我");

        // 大小写不敏感。
        let english = search_archive(dir.path(), &base_query("hELLo")).unwrap();
        assert_eq!(english.total_matches, 1);
        assert_eq!(english.hits[0].text, "Hello World");

        let mut q = base_query("今天");
        q.target = Some("项目".into());
        let target = search_archive(dir.path(), &q).unwrap();
        assert_eq!(target.total_matches, 1);
        assert_eq!(target.hits[0].session_wxid, "123@chatroom");

        let mut q = base_query("今天");
        q.sender = Some("李四".into());
        let sender = search_archive(dir.path(), &q).unwrap();
        assert_eq!(sender.total_matches, 1);
        assert_eq!(sender.hits[0].create_time, 5000);

        let mut q = base_query("图");
        q.kind = Some("image".into());
        let kind = search_archive(dir.path(), &q).unwrap();
        assert_eq!(kind.total_matches, 1);
        assert_eq!(kind.hits[0].source_file, "alice.db");

        let mut q = base_query("今天");
        q.after_time = Some(1600);
        q.before_time = Some(5000);
        let timed = search_archive(dir.path(), &q).unwrap();
        assert_eq!(timed.total_matches, 1);
        assert_eq!(timed.hits[0].create_time, 5000);

        let mut q = base_query("今天");
        q.limit = 1;
        let limited = search_archive(dir.path(), &q).unwrap();
        assert_eq!(limited.total_matches, 3);
        assert_eq!(limited.hits.len(), 1);
        assert_eq!(limited.hits[0].create_time, 5000);
        assert!(limited.truncated);
        assert_eq!(limited.query.limit, 1);

        let none = search_archive(dir.path(), &base_query("不存在的词")).unwrap();
        assert_eq!(none.total_matches, 0);
        assert!(none.hits.is_empty());
        assert!(!none.truncated);
    }

    #[test]
    fn empty_query_and_missing_root_are_rejected() {
        let dir = make_archive("errors");
        let err = search_archive(dir.path(), &base_query("   ")).unwrap_err();
        assert!(err.to_string().contains("关键词不能为空"), "{err}");
        let missing = dir.path().join("nope");
        assert!(list_archive_sessions(&missing).is_err());
        let bad_ext = dir.path().join("x.bin");
        fs::write(&bad_ext, b"x").unwrap();
        assert!(list_archive_sessions(&bad_ext).is_err());
    }
}
