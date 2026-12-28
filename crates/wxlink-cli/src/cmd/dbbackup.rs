//! `wxlink dbbackup` —— 把运行中的微信加密库串成一条可重复执行的备份流水线：
//! 只读恢复每库密钥 → 复制源库与 WAL 到暂存区 → 解密并校验 → 内容寻址归档 → 增量跳过。
//!
//! 备份仓库里保存的是**明文 SQLite 快照**（和已有 `export-chat` 输出同级），
//! 不是 `.wxarc` 加密容器。对象名是明文库的 SHA-256，相同内容只存一份；
//! 清单只记录哈希、大小、页数和检查结果，不记录密钥或消息正文。

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use wxlink_common::time::now_ts_and_text;
use wxlink_core::cipher::{decrypt_sqlcipher4_database, SqlCipher4Key, SqlCipher4Params};
use wxlink_core::WxError;
use wxlink_paths::is_link;

use super::decrypt;
use crate::dbbackup_repo::{
    hex, human_bytes, load_manifest, save_manifest, sha256_file, DatabaseRecord, SourceFingerprint,
    VersionRecord,
};

const RETRIES: usize = 3;
const USAGE: &str = "用法:
  wxlink dbbackup run --out <备份目录> [--account <微信账号目录>] [--only <库名子串,...>] [--quiet] [--json]
  wxlink dbbackup media --out <备份目录> --account-dir <微信账号目录> [--only-dir attach,file,video] [--max-mib N] [--json]
  wxlink dbbackup status --out <备份目录> [--json]
  wxlink dbbackup restore --out <备份目录> <库名> <输出明文.db> [--version <SHA-256前缀>]
  wxlink dbbackup restore-media --out <备份目录> <路径或SHA前缀> <输出文件> [--version <SHA前缀>]
  wxlink dbbackup prune --out <备份目录> [--keep-db-versions N] [--keep-media-versions N] [--min-age-hours H] [--apply] [--json]
  wxlink dbbackup schedule --out <备份目录> [--install [--hourly | --daily HH:MM | --minutes N] | --remove | --show]
  wxlink dbbackup pack --repo <备份目录> --out <加密包.wxarc> [--password <口令>] [--json]  （纯离线可用：加密已有备份仓库为 .wxarc，不删明文原件）

run 会只读扫描微信内存取每库密钥，解密并归档 db_storage 下所有 .db。
media 不读进程内存：只把 <账号目录>/msg/{attach,file,video} 下的附件原文件按内容寻址备份到 media/（保留 .dat 原字节，源文件被清理也不丢）。
prune 默认只读预览将移除的历史条目与待删未引用对象清单；确认后加 --apply 才真正清理（绝不删除仍被引用的对象）。
同一内容只存一份；源文件未变化或明文哈希未变时不新增对象。备份目录内容是明文（DB 对象为明文 SQLite，media 为未解密 .dat 原字节），新建/写入目录会自动收紧为当前用户私有 ACL；需要离线归档可用 `pack` 加密为 .wxarc。";

trait KeyResolver {
    fn resolve(&mut self, path: &Path) -> Result<(SqlCipher4Key, String), WxError>;
    /// 在逐库解密前给实现一次看到全部待处理库的机会；单库解析器可忽略。
    fn prefetch(&mut self, _paths: &[&Path]) {}
}

#[cfg(test)]
struct FnResolver<F>(F);

#[cfg(test)]
impl<F> KeyResolver for FnResolver<F>
where
    F: FnMut(&Path) -> Result<(SqlCipher4Key, String), WxError>,
{
    fn resolve(&mut self, path: &Path) -> Result<(SqlCipher4Key, String), WxError> {
        (self.0)(path)
    }
}

impl KeyResolver for decrypt::LiveKeyResolver {
    fn resolve(&mut self, path: &Path) -> Result<(SqlCipher4Key, String), WxError> {
        decrypt::LiveKeyResolver::resolve(self, path)
    }

    fn prefetch(&mut self, paths: &[&Path]) {
        decrypt::LiveKeyResolver::prefetch(self, paths);
    }
}

#[derive(Debug, Clone)]
struct RunOptions {
    out: PathBuf,
    account: Option<PathBuf>,
    only: Vec<String>,
    quiet: bool,
    json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DbOutcome {
    name: String,
    /// stored / unchanged / no_key / error
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wal_frames: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tables: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default)]
    bytes_added: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunSummary {
    out: String,
    total: usize,
    stored: usize,
    unchanged: usize,
    no_key: usize,
    errors: usize,
    bytes_added: u64,
    seconds: f64,
    databases: Vec<DbOutcome>,
}

type RunLock = wxlink_vault::repository::RepoLock;

fn acquire_lock(out: &Path) -> Result<RunLock, WxError> {
    // 与 repository::backup_media / prune 共用同一锁实现和同一个 .run.lock。
    RunLock::acquire(out).map_err(|e| WxError::Other(e.to_string()))
}

#[cfg(test)]
fn cmd_restore(args: &[String]) -> Result<(), WxError> {
    crate::dbbackup_repo::restore(args).map_err(|e| WxError::Other(e.to_string()))
}

struct TempRunDir {
    path: PathBuf,
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

enum DbCheck {
    Ok { tables: u64 },
    FtsTokenizerMissing,
}

impl DbCheck {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Ok { .. } => "ok",
            Self::FtsTokenizerMissing => "fts_tokenizer_missing",
        }
    }

    fn tables(&self) -> Option<u64> {
        match self {
            Self::Ok { tables } => Some(*tables),
            Self::FtsTokenizerMissing => None,
        }
    }
}

fn now_text() -> String {
    now_ts_and_text().1
}

fn walk_db_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), WxError> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| WxError::Other(format!("读取目录 {} 失败: {e}", dir.display())))?
        .collect::<std::io::Result<_>>()
        .map_err(|e| WxError::Other(format!("枚举目录 {} 失败: {e}", dir.display())))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| WxError::Other(format!("读取 {} 信息失败: {e}", path.display())))?;
        if is_link(&meta) {
            continue;
        }
        if meta.is_dir() {
            walk_db_files(root, &path, out)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let is_db = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("db"));
        if !is_db {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        out.push((rel, path));
    }
    Ok(())
}

fn find_db_storage(explicit: Option<&Path>) -> Result<PathBuf, WxError> {
    if let Some(path) = explicit {
        let abs = std::path::absolute(path)
            .map_err(|e| WxError::Other(format!("解析账号目录 {} 失败: {e}", path.display())))?;
        if abs.join("db_storage").is_dir() {
            return Ok(abs.join("db_storage"));
        }
        if abs.is_dir() {
            return Ok(abs);
        }
        return Err(WxError::Other(format!(
            "账号目录不存在或不是目录: {}（需要账号根目录或其中的 db_storage）",
            abs.display()
        )));
    }

    wxlink_core::live_read::resolve_default_db_storage()
}

fn collect_dbs(db_storage: &Path, only: &[String]) -> Result<Vec<(String, PathBuf)>, WxError> {
    let mut all = Vec::new();
    walk_db_files(db_storage, db_storage, &mut all)?;
    let needles: Vec<String> = only
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    all.retain(|(rel, _)| {
        needles.is_empty() || needles.iter().any(|n| rel.to_lowercase().contains(n))
    });
    Ok(all)
}

fn file_mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn wal_path(db: &Path) -> PathBuf {
    let mut os = db.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn source_fingerprint(db: &Path) -> Result<SourceFingerprint, WxError> {
    let meta = fs::metadata(db)
        .map_err(|e| WxError::Other(format!("读取源库信息 {} 失败: {e}", db.display())))?;
    let wal = wal_path(db);
    let (wal_len, wal_mtime_ns) = match fs::metadata(&wal) {
        Ok(m) if m.is_file() => (Some(m.len()), Some(file_mtime_ns(&m))),
        _ => (None, None),
    };
    Ok(SourceFingerprint {
        db_len: meta.len(),
        db_mtime_ns: file_mtime_ns(&meta),
        wal_len,
        wal_mtime_ns,
    })
}

fn check_plain_db(path: &Path) -> Result<DbCheck, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        Err(e) => {
            let message = e.to_string();
            if message.to_lowercase().contains("no such tokenizer") {
                return Ok(DbCheck::FtsTokenizerMissing);
            }
            return Err(format!("打开明文库失败: {message}"));
        }
    };
    let result: Result<String, rusqlite::Error> =
        conn.query_row("PRAGMA integrity_check", [], |row| row.get(0));
    match result {
        Ok(value) if value.eq_ignore_ascii_case("ok") => {
            let tables: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("读取表数量失败: {e}"))?;
            Ok(DbCheck::Ok {
                tables: tables.max(0) as u64,
            })
        }
        Ok(value) => {
            if schema_mentions_fts_tokenizer(&conn) {
                Ok(DbCheck::FtsTokenizerMissing)
            } else {
                Err(format!("PRAGMA integrity_check 未通过: {value}"))
            }
        }
        Err(e) => {
            let message = e.to_string();
            if message.to_lowercase().contains("no such tokenizer")
                || schema_mentions_fts_tokenizer(&conn)
            {
                Ok(DbCheck::FtsTokenizerMissing)
            } else {
                Err(format!("PRAGMA integrity_check 失败: {message}"))
            }
        }
    }
}

fn schema_mentions_fts_tokenizer(conn: &Connection) -> bool {
    // FTS 索引库一打开虚拟表就会触发分词器加载；直接查 sqlite_master 的建表 SQL
    // 不依赖分词器，标准 SQLite 报的笼统 “SQL logic error” 也能被正确归类。
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE lower(coalesce(sql,'')) LIKE '%mmftstokenizer%'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

fn ensure_private_backup_dir(path: &Path, label: &str) -> Result<(), WxError> {
    wxlink_common::win_acl::ensure_private_dir_all(path)
        .map_err(|e| WxError::Other(format!("{label}（{}）失败：{e}", path.display())))
}

fn copy_source(db: &Path, dir: &Path) -> Result<PathBuf, WxError> {
    ensure_private_backup_dir(dir, "创建/收紧暂存目录私有权限")?;
    let dest = dir.join("source.db");
    fs::copy(db, &dest)
        .map_err(|e| WxError::Other(format!("复制源库 {} 到暂存区失败: {e}", db.display())))?;
    let wal = wal_path(db);
    if wal.is_file() {
        let dest_wal = dir.join("source.db-wal");
        fs::copy(&wal, &dest_wal)
            .map_err(|e| WxError::Other(format!("复制 WAL {} 失败: {e}", wal.display())))?;
    }
    Ok(dest)
}

fn is_no_key_error(error: &WxError) -> bool {
    let text = error.to_string();
    text.contains("无法自动取得密钥") || text.contains("没找到该库的密钥")
}

fn short_no_key_message(error: &WxError) -> String {
    let text = error.to_string();
    let first = text.lines().next().unwrap_or("").trim();
    first
        .split_once("；多库缓存")
        .map(|(head, _)| head.to_string())
        .unwrap_or_else(|| first.to_string())
}

fn outcome_from_record(
    name: &str,
    status: &str,
    record: Option<&VersionRecord>,
    message: Option<String>,
) -> DbOutcome {
    DbOutcome {
        name: name.to_string(),
        status: status.to_string(),
        sha256: record.map(|r| r.sha256.clone()),
        size: record.map(|r| r.size),
        pages: record.map(|r| r.pages),
        wal_frames: record.map(|r| r.wal_frames),
        check: record.map(|r| r.check.clone()),
        tables: record.and_then(|r| r.tables),
        message,
        bytes_added: 0,
    }
}

fn latest_object_present(out_dir: &Path, entry: &DatabaseRecord) -> bool {
    let Some(latest) = entry.latest.as_ref() else {
        return false;
    };
    let object = out_dir
        .join("objects")
        .join(format!("{}.db", latest.sha256));
    fs::metadata(object)
        .map(|m| m.is_file() && m.len() == latest.size)
        .unwrap_or(false)
}

fn process_db<K: KeyResolver + ?Sized>(
    db_path: &Path,
    name: &str,
    out: &Path,
    entry: &mut DatabaseRecord,
    resolver: &mut K,
    run_id: &str,
) -> DbOutcome {
    let fp_before = match source_fingerprint(db_path) {
        Ok(fp) => fp,
        Err(e) => {
            return outcome_from_record(name, "error", entry.latest.as_ref(), Some(e.to_string()))
        }
    };

    if matches!(entry.last_status.as_str(), "stored" | "unchanged")
        && latest_object_present(out, entry)
        && entry.source_fingerprint.as_ref() == Some(&fp_before)
    {
        entry.last_status = "unchanged".into();
        entry.last_error = None;
        entry.last_run = now_text();
        return outcome_from_record(
            name,
            "unchanged",
            entry.latest.as_ref(),
            Some("源库与 WAL 的时间戳/大小未变，跳过解密".into()),
        );
    }

    let mut last_error: Option<String> = None;
    for attempt in 1..=RETRIES {
        let safe_name = name.replace('/', "_");
        let run_dir = out
            .join(".staging")
            .join(format!("{run_id}-{safe_name}-{attempt}"));
        let _guard = TempRunDir {
            path: run_dir.clone(),
        };
        if let Err(e) = wxlink_common::win_acl::ensure_private_dir_all(&run_dir) {
            last_error = Some(format!("创建暂存目录失败: {e}"));
            continue;
        }

        let copy_db = match copy_source(db_path, &run_dir) {
            Ok(path) => path,
            Err(e) => {
                last_error = Some(e.to_string());
                continue;
            }
        };

        let (key, _source) = match resolver.resolve(&copy_db) {
            Ok(found) => found,
            Err(e) => {
                if is_no_key_error(&e) {
                    let text = short_no_key_message(&e);
                    entry.last_status = "no_key".into();
                    entry.last_error = Some(text.clone());
                    entry.last_run = now_text();
                    return outcome_from_record(name, "no_key", entry.latest.as_ref(), Some(text));
                }
                last_error = Some(e.to_string());
                continue;
            }
        };

        let plain = run_dir.join("plain.db");
        let params = SqlCipher4Params::default();
        let stats = match decrypt_sqlcipher4_database(&copy_db, &plain, &key, &params, true) {
            Ok(stats) => stats,
            Err(e) => {
                last_error = Some(e.to_string());
                continue;
            }
        };
        // 解密完成后源副本和 WAL 副本不再需要，先释放暂存空间。
        let _ = fs::remove_file(&copy_db);
        let _ = fs::remove_file(run_dir.join("source.db-wal"));

        let check = match check_plain_db(&plain) {
            Ok(check) => check,
            Err(e) => {
                last_error = Some(e);
                continue;
            }
        };
        let fp_after = match source_fingerprint(db_path) {
            Ok(fp) => fp,
            Err(e) => {
                last_error = Some(e.to_string());
                continue;
            }
        };
        let digest = match sha256_file(&plain) {
            Ok(digest) => digest,
            Err(e) => {
                last_error = Some(e.to_string());
                continue;
            }
        };
        let sha_hex = hex(&digest);
        let size = fs::metadata(&plain).map(|m| m.len()).unwrap_or(stats.bytes);
        let object = out.join("objects").join(format!("{sha_hex}.db"));
        // 同名对象存在但大小不符属于损坏/半截文件，不能因路径已存在就丢弃刚解密出的完整明文。
        let object_complete = fs::metadata(&object)
            .map(|m| m.is_file() && m.len() == size)
            .unwrap_or(false);
        let object_was_new = !object_complete;
        let moved = (|| -> std::io::Result<()> {
            if object_complete {
                return fs::remove_file(&plain);
            }
            // Windows 下 rename 遇到已存在的半截损坏对象会失败，先移除再落位。
            if object.exists() {
                fs::remove_file(&object)?;
            }
            fs::rename(&plain, &object)
        })()
        .map_err(|e| e.to_string());
        if let Err(e) = moved {
            last_error = Some(format!("归档对象 {} 失败: {e}", object.display()));
            continue;
        }

        let previous_hash = entry.latest.as_ref().map(|v| v.sha256.clone());
        let unchanged = previous_hash.as_deref() == Some(sha_hex.as_str());
        let version = VersionRecord {
            sha256: sha_hex.clone(),
            size,
            pages: stats.pages,
            wal_frames: stats.wal_frames,
            check: check.as_str().to_string(),
            stored_at: now_text(),
            tables: check.tables(),
        };
        if !entry.history.iter().any(|v| v.sha256 == sha_hex) {
            entry.history.push(version.clone());
        }
        entry.latest = Some(version);
        entry.source = db_path.display().to_string();
        // 复制/解密期间源文件有写入时，不把旧指纹记成“可跳过”，下次仍会重新校验。
        entry.source_fingerprint = if fp_after == fp_before {
            Some(fp_before)
        } else {
            None
        };
        entry.last_status = if unchanged { "unchanged" } else { "stored" }.into();
        entry.last_error = None;
        entry.last_run = now_text();

        let message = if unchanged {
            "源文件有写入，但明文哈希与上次一致".to_string()
        } else if entry.source_fingerprint.is_none() {
            "已归档；源文件在备份期间发生变化，下次运行会重新校验".to_string()
        } else {
            String::new()
        };
        let mut outcome = outcome_from_record(
            name,
            entry.last_status.as_str(),
            entry.latest.as_ref(),
            (!message.is_empty()).then_some(message),
        );
        outcome.bytes_added = if object_was_new { size } else { 0 };
        return outcome;
    }

    let message = last_error.unwrap_or_else(|| "未知错误".into());
    entry.last_status = "error".into();
    entry.last_error = Some(message.clone());
    entry.last_run = now_text();
    outcome_from_record(name, "error", entry.latest.as_ref(), Some(message))
}

fn run_pipeline<K: KeyResolver + ?Sized>(
    opts: &RunOptions,
    resolver: &mut K,
) -> Result<RunSummary, WxError> {
    let db_storage = find_db_storage(opts.account.as_deref())?;
    let dbs = collect_dbs(&db_storage, &opts.only)?;
    if dbs.is_empty() {
        return Err(WxError::Other(format!(
            "在 {} 下没有找到匹配的 .db 文件{}",
            db_storage.display(),
            if opts.only.is_empty() {
                String::new()
            } else {
                format!("（--only {}）", opts.only.join(","))
            }
        )));
    }

    ensure_private_backup_dir(&opts.out, "创建/收紧备份根目录私有权限")?;
    ensure_private_backup_dir(&opts.out.join("objects"), "创建/收紧对象目录私有权限")?;
    ensure_private_backup_dir(&opts.out.join("media"), "创建/收紧媒体目录私有权限")?;
    let _lock = acquire_lock(&opts.out)?;
    let staging = opts.out.join(".staging");
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .map_err(|e| WxError::Other(format!("清理旧暂存目录失败: {e}")))?;
    }
    ensure_private_backup_dir(&staging, "创建/收紧暂存目录私有权限")?;
    let mut manifest = load_manifest(&opts.out)?;

    let started = Instant::now();
    // 只把这次确实要重新解密的库交给取钥匙器；未变的库和已缓存有效的库
    // 都不该进入内存扫描，否则一次冷启动仍会为没有变化的库重建索引。
    let pending: Vec<&Path> = dbs
        .iter()
        .filter_map(|(name, path)| {
            let unchanged = manifest.databases.get(name).is_some_and(|entry| {
                matches!(entry.last_status.as_str(), "stored" | "unchanged")
                    && latest_object_present(&opts.out, entry)
                    && source_fingerprint(path)
                        .ok()
                        .is_some_and(|fp| entry.source_fingerprint.as_ref() == Some(&fp))
            });
            (!unchanged).then_some(path.as_path())
        })
        .collect();
    resolver.prefetch(&pending);

    let run_id = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut summary = RunSummary {
        out: opts.out.display().to_string(),
        total: dbs.len(),
        stored: 0,
        unchanged: 0,
        no_key: 0,
        errors: 0,
        bytes_added: 0,
        seconds: 0.0,
        databases: Vec::with_capacity(dbs.len()),
    };

    for (name, path) in dbs {
        let entry = manifest.databases.entry(name.clone()).or_default();
        entry.name = name.clone();
        entry.source = path.display().to_string();
        let outcome = process_db(&path, &name, &opts.out, entry, &mut *resolver, &run_id);
        match outcome.status.as_str() {
            "stored" => summary.stored += 1,
            "unchanged" => summary.unchanged += 1,
            "no_key" => summary.no_key += 1,
            _ => summary.errors += 1,
        }
        summary.bytes_added += outcome.bytes_added;
        if !opts.quiet && !opts.json {
            let label = match outcome.status.as_str() {
                "stored" => "新增",
                "unchanged" => "未变",
                "no_key" => "无密钥",
                _ => "失败",
            };
            let mut detail = outcome.message.clone().unwrap_or_default();
            if outcome.status == "stored" {
                let sha = outcome
                    .sha256
                    .as_deref()
                    .map(|s| &s[..8.min(s.len())])
                    .unwrap_or("-");
                let size = human_bytes(outcome.size.unwrap_or(0));
                detail = if detail.is_empty() {
                    format!("{sha}，{size}")
                } else {
                    format!("{detail}；{sha}，{size}")
                };
            }
            if detail.is_empty() {
                println!("  [{label}] {name}");
            } else {
                println!("  [{label}] {name} — {detail}");
            }
        }
        summary.databases.push(outcome);
        save_manifest(&opts.out, &mut manifest)?;
    }

    let _ = fs::remove_dir_all(&staging);
    summary.seconds = started.elapsed().as_secs_f64();

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&summary)
                .map_err(|e| WxError::Other(format!("输出 JSON 失败: {e}")))?
        );
    } else {
        println!(
            "数据库备份完成：{} 个库，新增 {}，未变 {}，无密钥 {}，失败 {}；新归档 {}，耗时 {:.2}s",
            summary.total,
            summary.stored,
            summary.unchanged,
            summary.no_key,
            summary.errors,
            human_bytes(summary.bytes_added),
            summary.seconds
        );
        println!("备份仓库: {}", opts.out.display());
    }

    if summary.stored + summary.unchanged == 0 && summary.no_key + summary.errors > 0 {
        return Err(WxError::Other(format!(
            "没有成功备份任何数据库：无密钥 {} 个，失败 {} 个。请确认微信正在运行且对应库已打开。",
            summary.no_key, summary.errors
        )));
    }
    Ok(summary)
}

fn parse_run_options(args: &[String]) -> Result<RunOptions, WxError> {
    let mut out: Option<PathBuf> = None;
    let mut account: Option<PathBuf> = None;
    let mut only: Vec<String> = Vec::new();
    let mut quiet = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |i: usize, flag: &str| -> Result<String, WxError> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| WxError::Other(format!("{flag} 需要参数\n{USAGE}")))
        };
        match a {
            "--out" | "-o" => {
                out = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--account" => {
                account = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--only" => {
                for part in next(i, a)?.split(',') {
                    if !part.trim().is_empty() {
                        only.push(part.trim().to_string());
                    }
                }
                i += 2;
            }
            "--quiet" => {
                quiet = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(WxError::Other(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let out = out.ok_or_else(|| WxError::Other(format!("run 需要 --out <备份目录>\n{USAGE}")))?;
    Ok(RunOptions {
        out: std::path::absolute(&out)
            .map_err(|e| WxError::Other(format!("解析备份目录失败: {e}")))?,
        account,
        only,
        quiet,
        json,
    })
}

fn cmd_run(args: &[String]) -> Result<(), WxError> {
    let opts = parse_run_options(args)?;
    let mut resolver = decrypt::LiveKeyResolver::new(SqlCipher4Params::default());
    run_pipeline(&opts, &mut resolver).map(|_| ())
}

#[derive(Debug, Clone, Copy)]
enum ScheduleSpec {
    Hourly,
    Daily(u32, u32),
    Minutes(u32),
}

fn task_name(out: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    out.to_string_lossy().to_lowercase().hash(&mut hasher);
    format!("WxLink-DBBackup-{:08x}", hasher.finish() as u32)
}

fn batch_escape(text: &str) -> String {
    text.replace('%', "%%")
}

fn launcher_path(out: &Path) -> PathBuf {
    out.join("run-backup.cmd")
}

fn write_launcher(out: &Path) -> Result<PathBuf, WxError> {
    let exe = std::env::current_exe()
        .map_err(|e| WxError::Other(format!("无法确定当前 wxlink.exe 路径: {e}")))?;
    let logs = out.join("logs");
    ensure_private_backup_dir(&logs, "创建/收紧日志目录私有权限")?;
    let log = logs.join("scheduled.log");
    let launcher = launcher_path(out);
    let content = format!(
        "@echo off\r\nsetlocal\r\nchcp 65001 >nul\r\n\"{}\" dbbackup run --out \"{}\" --quiet >> \"{}\" 2>&1\r\n",
        batch_escape(&exe.display().to_string()),
        batch_escape(&out.display().to_string()),
        batch_escape(&log.display().to_string()),
    );
    fs::write(&launcher, content).map_err(|e| {
        WxError::Other(format!(
            "写计划任务启动脚本 {} 失败: {e}",
            launcher.display()
        ))
    })?;
    Ok(launcher)
}

fn run_schtasks(args: &[String]) -> Result<String, WxError> {
    let output = Command::new("schtasks")
        .args(args)
        .output()
        .map_err(|e| WxError::Other(format!("调用 schtasks 失败: {e}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(WxError::Other(format!(
            "schtasks {} 失败（退出码 {:?}）: {}{}{}",
            args.first().map(String::as_str).unwrap_or(""),
            output.status.code(),
            stdout,
            if stdout.is_empty() || stderr.is_empty() {
                ""
            } else {
                " | "
            },
            stderr
        )))
    }
}

fn task_exists(task: &str) -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", task])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn parse_hhmm(raw: &str) -> Result<(u32, u32), WxError> {
    let mut parts = raw.split(':');
    let h: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WxError::Other("--daily 需要 HH:MM，例如 03:30".into()))?;
    let m: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WxError::Other("--daily 需要 HH:MM，例如 03:30".into()))?;
    if parts.next().is_some() || h > 23 || m > 59 {
        return Err(WxError::Other(
            "--daily 时间不合法，需要 00:00 到 23:59".into(),
        ));
    }
    Ok((h, m))
}

fn cmd_schedule(args: &[String]) -> Result<(), WxError> {
    let mut out: Option<PathBuf> = None;
    let mut install = false;
    let mut remove = false;
    let mut show = false;
    let mut spec: Option<ScheduleSpec> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--out" | "-o" => {
                out = Some(PathBuf::from(
                    args.get(i + 1)
                        .ok_or_else(|| WxError::Other("--out 需要参数".into()))?,
                ));
                i += 2;
            }
            "--install" => {
                install = true;
                i += 1;
            }
            "--remove" => {
                remove = true;
                i += 1;
            }
            "--show" => {
                show = true;
                i += 1;
            }
            "--hourly" => {
                if spec.is_some() {
                    return Err(WxError::Other(
                        "--hourly / --daily / --minutes 只能选一个".into(),
                    ));
                }
                spec = Some(ScheduleSpec::Hourly);
                i += 1;
            }
            "--daily" => {
                if spec.is_some() {
                    return Err(WxError::Other(
                        "--hourly / --daily / --minutes 只能选一个".into(),
                    ));
                }
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--daily 需要 HH:MM".into()))?;
                let (h, m) = parse_hhmm(raw)?;
                spec = Some(ScheduleSpec::Daily(h, m));
                i += 2;
            }
            "--minutes" => {
                if spec.is_some() {
                    return Err(WxError::Other(
                        "--hourly / --daily / --minutes 只能选一个".into(),
                    ));
                }
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--minutes 需要 1..=1439 的整数".into()))?;
                let minutes: u32 = raw
                    .parse()
                    .map_err(|_| WxError::Other("--minutes 需要 1..=1439 的整数".into()))?;
                if minutes == 0 || minutes > 1439 {
                    return Err(WxError::Other("--minutes 需要 1..=1439 的整数".into()));
                }
                spec = Some(ScheduleSpec::Minutes(minutes));
                i += 2;
            }
            other => return Err(WxError::Other(format!("未知参数: {other}\n{USAGE}"))),
        }
    }
    let out =
        out.ok_or_else(|| WxError::Other(format!("schedule 需要 --out <备份目录>\n{USAGE}")))?;
    let out =
        std::path::absolute(&out).map_err(|e| WxError::Other(format!("解析备份目录失败: {e}")))?;
    let task = task_name(&out);
    let actions = install as u8 + remove as u8 + show as u8;
    if actions > 1 {
        return Err(WxError::Other(
            "--install / --remove / --show 只能选一个".into(),
        ));
    }
    if remove {
        if !task_exists(&task) {
            println!("计划任务未安装: {task}");
            return Ok(());
        }
        run_schtasks(&["/Delete".into(), "/TN".into(), task.clone(), "/F".into()])?;
        println!("已移除计划任务: {task}");
        return Ok(());
    }
    if !install {
        if !task_exists(&task) {
            println!("计划任务未安装: {task}");
            println!("备份目录: {}", out.display());
            return Ok(());
        }
        let text = run_schtasks(&[
            "/Query".into(),
            "/TN".into(),
            task.clone(),
            "/FO".into(),
            "LIST".into(),
        ])?;
        println!("{text}");
        return Ok(());
    }

    let spec = spec.unwrap_or(ScheduleSpec::Hourly);
    ensure_private_backup_dir(&out, "创建/收紧备份目录私有权限")?;
    let launcher = write_launcher(&out)?;
    let mut create: Vec<String> = vec![
        "/Create".into(),
        "/TN".into(),
        task.clone(),
        "/TR".into(),
        format!("\"{}\"", launcher.display()),
        "/F".into(),
        "/RL".into(),
        "LIMITED".into(),
    ];
    match spec {
        ScheduleSpec::Hourly => {
            create.extend(["/SC".into(), "HOURLY".into(), "/MO".into(), "1".into()]);
        }
        ScheduleSpec::Daily(h, m) => {
            create.extend([
                "/SC".into(),
                "DAILY".into(),
                "/ST".into(),
                format!("{h:02}:{m:02}"),
            ]);
        }
        ScheduleSpec::Minutes(n) => {
            create.extend(["/SC".into(), "MINUTE".into(), "/MO".into(), n.to_string()]);
        }
    }
    let _ = run_schtasks(&create)?;
    let when = match spec {
        ScheduleSpec::Hourly => "每小时".to_string(),
        ScheduleSpec::Daily(h, m) => format!("每天 {h:02}:{m:02}"),
        ScheduleSpec::Minutes(n) => format!("每 {n} 分钟"),
    };
    println!("已安装计划任务: {task}（{when}）");
    println!("启动脚本: {}", launcher.display());
    println!("日志: {}", out.join("logs").join("scheduled.log").display());
    Ok(())
}

pub fn cmd_dbbackup(args: &[String]) -> Result<(), WxError> {
    let Some(action) = args.first().map(String::as_str) else {
        println!("{USAGE}");
        return Ok(());
    };
    if matches!(action, "-h" | "--help" | "help")
        || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    if matches!(
        action,
        "media" | "status" | "restore" | "restore-media" | "prune" | "pack"
    ) {
        return crate::dbbackup_repo::cmd_dbbackup_pure(args)
            .map_err(|e| WxError::Other(e.to_string()));
    }
    match action {
        "run" => cmd_run(&args[1..]),
        "schedule" => cmd_schedule(&args[1..]),
        other => Err(WxError::Other(format!(
            "未知 dbbackup 子命令: {other}\n{USAGE}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncryptMut, KeyIvInit};
    use std::sync::atomic::{AtomicU64, Ordering};
    use wxlink_core::cipher;

    type Enc = cbc::Encryptor<aes::Aes256>;
    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wxlink-dbbackup-test-{tag}-{}-{n}-{seq}",
                std::process::id()
            ));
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

    fn make_valid_page1(schema_cookie: u32) -> Vec<u8> {
        let params = SqlCipher4Params::default();
        let mut page = vec![0u8; params.page_size];
        page[..16].copy_from_slice(cipher::SQLITE_HEADER);
        page[16..18].copy_from_slice(&(params.page_size as u16).to_be_bytes());
        page[18] = 1;
        page[19] = 1;
        page[20] = params.reserve as u8;
        page[21] = 64;
        page[22] = 32;
        page[23] = 32;
        page[28..32].copy_from_slice(&1u32.to_be_bytes());
        page[40..44].copy_from_slice(&schema_cookie.to_be_bytes());
        page[44..48].copy_from_slice(&4u32.to_be_bytes());
        page[56..60].copy_from_slice(&1u32.to_be_bytes());
        page[96..100].copy_from_slice(&3_045_000u32.to_be_bytes());
        page[100] = 0x0d;
        let usable = (params.page_size - params.reserve) as u16;
        page[105..107].copy_from_slice(&usable.to_be_bytes());
        page
    }

    fn encrypt_page1(plain: &[u8], enc_key: &[u8; 32], salt: &[u8; 16]) -> Vec<u8> {
        let params = SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let mac_key = cipher::derive_sqlcipher4_mac_key(enc_key, salt);
        let iv = [0x5Au8; 16];
        let mut out = vec![0u8; params.page_size];
        out[..16].copy_from_slice(salt);
        out[16..usable].copy_from_slice(&plain[16..usable]);
        Enc::new(enc_key.into(), (&iv).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                &mut out[16..usable],
                usable - 16,
            )
            .unwrap();
        let tag = cipher::sqlcipher4_page_hmac(&mac_key, &out[16..usable], &iv, 1);
        out[usable..usable + 16].copy_from_slice(&iv);
        out[usable + 16..usable + 80].copy_from_slice(&tag);
        out
    }

    fn write_encrypted_db(path: &Path, enc_key: &[u8; 32], salt: &[u8; 16], schema_cookie: u32) {
        let plain = make_valid_page1(schema_cookie);
        let enc = encrypt_page1(&plain, enc_key, salt);
        fs::write(path, enc).unwrap();
    }

    struct PrefetchSpy {
        key: [u8; 32],
        prefetch_calls: Vec<Vec<PathBuf>>,
        resolves: usize,
    }

    impl KeyResolver for PrefetchSpy {
        fn prefetch(&mut self, paths: &[&Path]) {
            self.prefetch_calls
                .push(paths.iter().map(|p| p.to_path_buf()).collect());
        }

        fn resolve(&mut self, _path: &Path) -> Result<(SqlCipher4Key, String), WxError> {
            self.resolves += 1;
            Ok((SqlCipher4Key::Raw(self.key), "test".into()))
        }
    }

    #[test]
    fn prefetch_only_receives_databases_that_will_be_decrypted() {
        let tmp = TempDir::new("prefetch");
        let account = tmp.path().join("account");
        let db_storage = account.join("db_storage").join("message");
        fs::create_dir_all(&db_storage).unwrap();
        let db = db_storage.join("message_0.db");
        let key = [0x42u8; 32];
        let salt = [0xA1u8; 16];
        write_encrypted_db(&db, &key, &salt, 1);
        let out = tmp.path().join("repo");
        let opts = RunOptions {
            out,
            account: Some(account),
            only: vec!["message_0.db".into()],
            quiet: true,
            json: false,
        };
        let mut spy = PrefetchSpy {
            key,
            prefetch_calls: Vec::new(),
            resolves: 0,
        };

        let first = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(first.stored, 1);
        assert_eq!(spy.prefetch_calls.len(), 1);
        assert_eq!(spy.prefetch_calls[0], vec![db.clone()]);
        assert_eq!(spy.resolves, 1);

        let second = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(second.unchanged, 1);
        assert_eq!(spy.prefetch_calls.len(), 2);
        assert!(spy.prefetch_calls[1].is_empty());
        assert_eq!(spy.resolves, 1, "未变的库不能再向取钥匙器要密钥");

        write_encrypted_db(&db, &key, &salt, 2);
        let third = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(third.stored, 1);
        assert_eq!(spy.prefetch_calls[2], vec![db]);
        assert_eq!(spy.resolves, 2);
    }

    #[test]
    fn manifest_and_restore_roundtrip_across_versions() {
        let tmp = TempDir::new("roundtrip");
        let account = tmp.path().join("account");
        let db_storage = account.join("db_storage").join("message");
        fs::create_dir_all(&db_storage).unwrap();
        let db = db_storage.join("message_0.db");
        let key = [0x42u8; 32];
        let salt = [0xA1u8; 16];
        write_encrypted_db(&db, &key, &salt, 1);

        let out = tmp.path().join("repo");
        let opts = RunOptions {
            out: out.clone(),
            account: Some(account.clone()),
            only: vec!["message_0.db".into()],
            quiet: true,
            json: false,
        };
        let mut resolver = FnResolver(|_path: &Path| Ok((SqlCipher4Key::Raw(key), "test".into())));
        let first = run_pipeline(&opts, &mut resolver).unwrap();
        assert_eq!((first.total, first.stored, first.unchanged), (1, 1, 0));
        let first_manifest = load_manifest(&out).unwrap();
        let rec = first_manifest
            .databases
            .get("message/message_0.db")
            .unwrap();
        let first_hash = rec.latest.as_ref().unwrap().sha256.clone();
        assert_eq!(rec.latest.as_ref().unwrap().check, "ok");
        assert!(rec.history.len() == 1);

        // 第二次相同源：指纹未变，直接跳过解密。
        let second = run_pipeline(&opts, &mut resolver).unwrap();
        assert_eq!((second.total, second.stored, second.unchanged), (1, 0, 1));
        assert_eq!(second.bytes_added, 0);

        // 改动源库内容（schema cookie 变化会改变明文哈希），产生第二个对象。
        write_encrypted_db(&db, &key, &salt, 2);
        let third = run_pipeline(&opts, &mut resolver).unwrap();
        assert_eq!((third.total, third.stored, third.unchanged), (1, 1, 0));
        let manifest = load_manifest(&out).unwrap();
        let rec = manifest.databases.get("message/message_0.db").unwrap();
        assert_eq!(rec.history.len(), 2);
        assert_ne!(rec.latest.as_ref().unwrap().sha256, first_hash);
        assert_eq!(fs::read_dir(out.join("objects")).unwrap().count(), 2);

        // 还原最新版本，字节应与当前解密结果一致。
        let restored = tmp.path().join("restored.db");
        cmd_restore(&[
            "--out".into(),
            out.display().to_string(),
            "message_0.db".into(),
            restored.display().to_string(),
        ])
        .unwrap();
        let expected = make_valid_page1(2);
        assert_eq!(fs::read(&restored).unwrap(), expected);

        // 还原第一个版本。
        let restored_old = tmp.path().join("restored-old.db");
        cmd_restore(&[
            "--out".into(),
            out.display().to_string(),
            "message/message_0.db".into(),
            restored_old.display().to_string(),
            "--version".into(),
            first_hash[..12].into(),
        ])
        .unwrap();
        assert_eq!(fs::read(&restored_old).unwrap(), make_valid_page1(1));
        // 不覆盖已存在文件。
        assert!(cmd_restore(&[
            "--out".into(),
            out.display().to_string(),
            "message_0.db".into(),
            restored.display().to_string(),
        ])
        .is_err());
    }

    #[test]
    fn no_key_is_reported_without_creating_an_object() {
        let tmp = TempDir::new("nokey");
        let account = tmp.path().join("account");
        let db_storage = account.join("db_storage").join("message");
        fs::create_dir_all(&db_storage).unwrap();
        let db = db_storage.join("message_0.db");
        let key = [0x42u8; 32];
        let salt = [0xA1u8; 16];
        write_encrypted_db(&db, &key, &salt, 1);
        let out = tmp.path().join("repo");
        let opts = RunOptions {
            out: out.clone(),
            account: Some(account),
            only: vec![],
            quiet: true,
            json: false,
        };
        let mut resolver = FnResolver(|_path: &Path| {
            Err(WxError::Other(
                "无法自动取得密钥：微信进程在运行，但内存里没找到该库的密钥".into(),
            ))
        });
        assert!(run_pipeline(&opts, &mut resolver).is_err());
        let manifest = load_manifest(&out).unwrap();
        let rec = manifest.databases.get("message/message_0.db").unwrap();
        assert_eq!(rec.last_status, "no_key");
        assert!(rec.latest.is_none());
        assert_eq!(fs::read_dir(out.join("objects")).unwrap().count(), 0);
        assert!(
            !out.join(".staging").exists()
                || fs::read_dir(out.join(".staging")).unwrap().count() == 0
        );
    }

    #[test]
    fn task_name_is_stable_and_path_specific() {
        let a = task_name(Path::new(r"C:\Backups\WeChat"));
        let b = task_name(Path::new(r"c:\backups\wechat"));
        let c = task_name(Path::new(r"D:\Other"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("WxLink-DBBackup-"));
    }

    #[test]
    fn missing_or_truncated_object_triggers_rebackup() {
        let tmp = TempDir::new("repair-object");
        let account = tmp.path().join("account");
        let db_storage = account.join("db_storage").join("message");
        fs::create_dir_all(&db_storage).unwrap();
        let db = db_storage.join("message_0.db");
        let key = [0x42u8; 32];
        let salt = [0xA1u8; 16];
        write_encrypted_db(&db, &key, &salt, 1);
        let out = tmp.path().join("repo");
        let opts = RunOptions {
            out: out.clone(),
            account: Some(account),
            only: vec!["message_0.db".into()],
            quiet: true,
            json: false,
        };
        let mut spy = PrefetchSpy {
            key,
            prefetch_calls: Vec::new(),
            resolves: 0,
        };

        let first = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!((first.stored, first.unchanged), (1, 0));
        let manifest = load_manifest(&out).unwrap();
        let entry = manifest.databases.get("message/message_0.db").unwrap();
        let latest = entry.latest.as_ref().unwrap();
        let obj_path = out.join("objects").join(format!("{}.db", latest.sha256));
        let expected_bytes = fs::read(&obj_path).unwrap();
        assert_eq!(expected_bytes.len() as u64, latest.size);

        // 源库与对象都未变：走未变快路径，不进预取也不重新取密钥。
        let second = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(second.unchanged, 1);
        assert!(spy.prefetch_calls[1].is_empty());
        assert_eq!(spy.resolves, 1);

        // 删掉对象：源库和指纹不变，但必须重新解密补齐对象，不能因 unchanged 快路径漏掉。
        fs::remove_file(&obj_path).unwrap();
        let third = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(third.bytes_added, latest.size);
        assert_eq!(spy.prefetch_calls[2], vec![db.clone()]);
        assert_eq!(
            spy.resolves, 2,
            "对象丢失时必须重新取密钥解密而非报未变跳过"
        );
        assert_eq!(fs::read(&obj_path).unwrap(), expected_bytes);

        // 把对象截短一半字节：同样触发重补齐，落盘对象恢复完整字节。
        let half = expected_bytes.len() / 2;
        fs::write(&obj_path, &expected_bytes[..half]).unwrap();
        let fourth = run_pipeline(&opts, &mut spy).unwrap();
        assert_eq!(fourth.bytes_added, latest.size);
        assert_eq!(spy.prefetch_calls[3], vec![db]);
        assert_eq!(spy.resolves, 3, "对象大小不符时必须重新解密修复");
        assert_eq!(fs::read(&obj_path).unwrap(), expected_bytes);
    }
}
