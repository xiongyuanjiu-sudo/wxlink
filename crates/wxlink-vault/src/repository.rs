//! 备份仓库的纯文件层：附件媒体内容寻址保全、媒体还原、备份历史清理（prune）与共享运行锁。
//!
//! 这里不读微信进程、不取密钥、不执行 SQL 写操作。数据库快照解密与入库由 CLI 的 host 路径负责，
//! 但它们与本模块共用同一个 `<仓库>/.run.lock`，防止备份写入与 prune 删除同时发生。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use wxlink_common::time::now_ts_and_text;

const MEDIA_SCHEMA_VERSION: u32 = 1;
const MEDIA_MANIFEST_FILE: &str = "media-manifest.json";
const STALE_LOCK_AGE: Duration = Duration::from_secs(6 * 60 * 60);
const STALE_PART_AGE: Duration = Duration::from_secs(24 * 60 * 60);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error("文件错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type RepoResult<T> = std::result::Result<T, RepositoryError>;

fn other(msg: impl Into<String>) -> RepositoryError {
    RepositoryError::Other(msg.into())
}

fn now_text() -> String {
    now_ts_and_text().1
}

fn is_link_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn hex_of(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn unique_tmp(dir: &Path, label: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{label}-{}-{seq}.tmp", std::process::id()))
}

fn write_json_atomic(path: &Path, value: &impl Serialize) -> RepoResult<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    wxlink_common::win_acl::ensure_private_dir_all(parent)?;
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|e| other(format!("序列化清单失败: {e}")))?;
    let tmp = unique_tmp(parent, "manifest");
    let write_result = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(RepositoryError::Io(e));
    }
    Ok(())
}

/// 与 `dbbackup run` 共用的单实例锁（同一 `.run.lock`）。
pub struct RepoLock {
    path: PathBuf,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl RepoLock {
    pub fn acquire(out: &Path) -> RepoResult<Self> {
        if out.exists() {
            let meta = fs::symlink_metadata(out)?;
            if !meta.is_dir() || is_link_meta(&meta) {
                return Err(other(format!(
                    "备份仓库路径不是普通目录：{}",
                    out.display()
                )));
            }
        } else {
            fs::create_dir_all(out)?;
        }
        // 仓库根目录私有 DACL（OICI）：后续在其中新建的子目录与对象文件自动继承当前用户私有权限。
        wxlink_common::win_acl::ensure_private_dir_all(out)?;
        let path = out.join(".run.lock");
        if let Ok(meta) = fs::metadata(&path) {
            let stale = meta
                .modified()
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age > STALE_LOCK_AGE);
            if stale {
                let _ = fs::remove_file(&path);
            }
        }
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(other(format!(
                    "备份仓库 {} 正在被另一个 dbbackup 进程使用（锁文件 {}）。若确认没有任务在跑，删除锁文件后重试。",
                    out.display(),
                    path.display()
                )))
            }
            Err(e) => return Err(RepositoryError::Io(e)),
        };
        let _ = writeln!(file, "pid={}", std::process::id());
        let _ = writeln!(file, "started_at={}", now_text());
        Ok(Self { path })
    }
}

// ───────────────────────── 媒体文件保全 ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceFingerprint {
    pub size: u64,
    pub mtime_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaVersion {
    pub sha256: String,
    pub size: u64,
    pub stored_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFileRecord {
    pub name: String,
    pub source: String,
    pub last_status: String,
    pub last_run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<SourceFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<MediaVersion>,
    #[serde(default)]
    pub history: Vec<MediaVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaRootStatus {
    pub source: String,
    pub scanned: usize,
    pub last_run: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaManifest {
    pub schema_version: u32,
    pub created_at: String,
    pub updated_at: String,
    pub source_account_dir: String,
    #[serde(default)]
    pub files: BTreeMap<String, MediaFileRecord>,
    #[serde(default)]
    pub roots: BTreeMap<String, MediaRootStatus>,
}

impl Default for MediaManifest {
    fn default() -> Self {
        Self {
            schema_version: MEDIA_SCHEMA_VERSION,
            created_at: String::new(),
            updated_at: String::new(),
            source_account_dir: String::new(),
            files: BTreeMap::new(),
            roots: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaBackupOptions {
    /// 单文件上限（字节）；0 表示不限。超限只统计跳过，绝不静默。
    pub max_file_bytes: u64,
    /// `<account_dir>/msg/` 下的子目录白名单，默认 attach / file / video。
    pub roots: Vec<String>,
}

impl Default for MediaBackupOptions {
    fn default() -> Self {
        Self {
            max_file_bytes: 512 * 1024 * 1024,
            roots: vec!["attach".into(), "file".into(), "video".into()],
        }
    }
}

fn validate_media_root_name(root: &str) -> RepoResult<()> {
    if root.is_empty()
        || !root
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(other(format!(
            "媒体子目录名 {root:?} 不合法（只允许字母、数字、-、_，如 attach,file,video）"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaBackupReport {
    pub repo: String,
    pub source_account_dir: String,
    pub roots: Vec<String>,
    pub scanned: usize,
    pub stored: usize,
    pub unchanged: usize,
    pub oversize: usize,
    pub skipped_special: usize,
    pub missing_source_dirs: usize,
    pub errors: usize,
    pub bytes_added: u64,
    pub seconds: f64,
    pub warnings: Vec<String>,
}

pub fn read_media_manifest(repo: &Path) -> RepoResult<Option<MediaManifest>> {
    let path = repo.join(MEDIA_MANIFEST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RepositoryError::Io(e)),
    };
    let manifest: MediaManifest = serde_json::from_str(&text)
        .map_err(|e| other(format!("媒体备份清单 {} 损坏: {e}", path.display())))?;
    if manifest.schema_version != MEDIA_SCHEMA_VERSION {
        return Err(other(format!(
            "不支持的媒体备份清单版本 {}（当前支持 {MEDIA_SCHEMA_VERSION}）",
            manifest.schema_version
        )));
    }
    Ok(Some(manifest))
}

fn save_media_manifest(repo: &Path, manifest: &mut MediaManifest) -> RepoResult<()> {
    manifest.schema_version = MEDIA_SCHEMA_VERSION;
    if manifest.created_at.is_empty() {
        manifest.created_at = now_text();
    }
    manifest.updated_at = now_text();
    write_json_atomic(&repo.join(MEDIA_MANIFEST_FILE), manifest)
}

fn clean_stale_parts(repo: &Path) {
    let staging = repo.join(".staging");
    if let Ok(rd) = fs::read_dir(&staging) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|ext| ext == "part") {
                let old = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > STALE_PART_AGE);
                if old {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
}

fn copy_media_to_part(src: &Path, part: &Path) -> RepoResult<(String, u64, fs::Metadata)> {
    let mut input = File::open(src)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(part)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    output.sync_all()?;
    drop(output);
    let meta = fs::metadata(src)?;
    Ok((hex_of(&hasher.finalize()), total, meta))
}

fn default_record(key: &str, source: &Path) -> MediaFileRecord {
    MediaFileRecord {
        name: key.to_string(),
        source: source.display().to_string(),
        last_status: String::new(),
        last_run: String::new(),
        last_error: None,
        source_fingerprint: None,
        latest: None,
        history: Vec::new(),
    }
}

/// 把 `<account_dir>/msg/<root>/` 下的附件文件按内容寻址备份到 `<repo>/media/<sha256>`。
/// 源文件后来被微信清理也不会删除已归档对象；同一路径内容变更时保留历史版本供 prune 前恢复。
pub fn backup_media(
    repo: &Path,
    account_dir: &Path,
    opts: &MediaBackupOptions,
    progress: &mut dyn FnMut(&str),
) -> RepoResult<MediaBackupReport> {
    let started = std::time::Instant::now();
    let account_abs = std::path::absolute(account_dir)?;
    if !account_abs.is_dir() {
        return Err(other(format!(
            "账号目录不存在或不是目录：{}",
            account_abs.display()
        )));
    }
    for r in &opts.roots {
        validate_media_root_name(r)?;
    }
    let _lock = RepoLock::acquire(repo)?;
    clean_stale_parts(repo);
    let repo_abs = std::path::absolute(repo)?;
    let mut manifest = read_media_manifest(&repo_abs)?.unwrap_or_default();
    manifest.source_account_dir = account_abs.display().to_string();
    wxlink_common::win_acl::ensure_private_dir_all(&repo_abs.join("media"))?;
    wxlink_common::win_acl::ensure_private_dir_all(&repo_abs.join(".staging"))?;

    let mut report = MediaBackupReport {
        repo: repo_abs.display().to_string(),
        source_account_dir: account_abs.display().to_string(),
        roots: opts.roots.clone(),
        ..Default::default()
    };
    let run_stamp = now_text();

    for root_name in &opts.roots {
        let base = account_abs.join("msg").join(root_name);
        if !base.is_dir() {
            report.missing_source_dirs += 1;
            manifest.roots.insert(
                root_name.clone(),
                MediaRootStatus {
                    source: base.display().to_string(),
                    scanned: 0,
                    last_run: run_stamp.clone(),
                },
            );
            continue;
        }
        let mut stack = vec![base.clone()];
        let mut root_scanned = 0usize;
        while let Some(dir) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("读取目录失败 {}: {e}", dir.display()));
                    continue;
                }
            };
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for path in entries {
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("读取文件信息失败 {}: {e}", path.display()));
                        continue;
                    }
                };
                if is_link_meta(&meta) {
                    report.skipped_special += 1;
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !meta.is_file() {
                    report.skipped_special += 1;
                    continue;
                }

                report.scanned += 1;
                root_scanned += 1;
                if report.scanned.is_multiple_of(500) {
                    progress(&format!("已扫描 {} 个附件文件…", report.scanned));
                }

                let rel = path
                    .strip_prefix(&base)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let key = format!("{root_name}/{rel}");
                let size = meta.len();
                let mtime = mtime_ns(&meta);
                let fp = SourceFingerprint {
                    size,
                    mtime_ns: mtime,
                };

                if opts.max_file_bytes > 0 && size > opts.max_file_bytes {
                    report.oversize += 1;
                    let rec = manifest
                        .files
                        .entry(key.clone())
                        .or_insert_with(|| default_record(&key, &path));
                    rec.last_status = "oversize".into();
                    rec.last_run = run_stamp.clone();
                    rec.source = path.display().to_string();
                    continue;
                }

                let already_archived = {
                    let existing = manifest.files.get(&key);
                    match existing {
                        Some(rec)
                            if rec.source_fingerprint.as_ref() == Some(&fp)
                                && rec.latest.is_some() =>
                        {
                            let v = rec.latest.as_ref().unwrap();
                            let obj = repo_abs.join("media").join(&v.sha256);
                            fs::metadata(&obj)
                                .map(|m| m.is_file() && m.len() == v.size)
                                .unwrap_or(false)
                        }
                        _ => false,
                    }
                };
                if already_archived {
                    report.unchanged += 1;
                    if let Some(rec) = manifest.files.get_mut(&key) {
                        rec.last_status = "unchanged".into();
                        rec.last_run = run_stamp.clone();
                    }
                    continue;
                }

                // 复制并边写边算 SHA-256；复制期间源 mtime/size 变化则重试最多 3 次。
                let mut copied: Option<(PathBuf, String, u64)> = None;
                for _attempt in 0..3 {
                    let part =
                        unique_tmp(&repo_abs.join(".staging"), "media").with_extension("part");
                    match copy_media_to_part(&path, &part) {
                        Ok((sha, written, after_meta)) => {
                            if written != size || mtime_ns(&after_meta) != mtime {
                                let _ = fs::remove_file(&part);
                                continue;
                            }
                            copied = Some((part, sha, written));
                            break;
                        }
                        Err(_) => {
                            let _ = fs::remove_file(&part);
                        }
                    }
                }

                let Some((part, sha, written)) = copied else {
                    report.errors += 1;
                    let rec = manifest
                        .files
                        .entry(key.clone())
                        .or_insert_with(|| default_record(&key, &path));
                    rec.last_status = "error".into();
                    rec.last_error =
                        Some("复制期间源文件持续变化或读取失败，本次未入库，下次重试".into());
                    rec.last_run = run_stamp.clone();
                    rec.source = path.display().to_string();
                    report
                        .warnings
                        .push(format!("附件未能稳定复制，已跳过待下次重试：{key}"));
                    continue;
                };

                let obj = repo_abs.join("media").join(&sha);
                if obj.exists() {
                    let meta_ok = fs::metadata(&obj)
                        .map(|m| m.is_file() && m.len() == written)
                        .unwrap_or(false);
                    let _ = fs::remove_file(&part);
                    if !meta_ok {
                        report.errors += 1;
                        report.warnings.push(format!(
                            "内容寻址对象已存在但大小不符，未覆盖原对象：{}",
                            obj.display()
                        ));
                        continue;
                    }
                } else if let Err(e) = fs::rename(&part, &obj) {
                    let _ = fs::remove_file(&part);
                    if obj.exists() {
                        // 已有同哈希对象落盘时直接复用；否则记失败留待下次。
                    } else {
                        report.errors += 1;
                        let rec = manifest
                            .files
                            .entry(key.clone())
                            .or_insert_with(|| default_record(&key, &path));
                        rec.last_status = "error".into();
                        rec.last_error = Some(format!("写入媒体对象失败: {e}"));
                        rec.last_run = run_stamp.clone();
                        report.warnings.push(format!("写入媒体对象失败 {key}: {e}"));
                        continue;
                    }
                } else {
                    report.bytes_added += written;
                }

                let rec = manifest
                    .files
                    .entry(key.clone())
                    .or_insert_with(|| default_record(&key, &path));
                rec.source = path.display().to_string();
                rec.source_fingerprint = Some(fp);
                rec.last_run = run_stamp.clone();
                rec.last_error = None;
                let version = MediaVersion {
                    sha256: sha.clone(),
                    size: written,
                    stored_at: run_stamp.clone(),
                };
                if rec.latest.as_ref().map(|v| &v.sha256) != Some(&sha) {
                    rec.history.push(version.clone());
                    rec.latest = Some(version);
                    rec.last_status = "stored".into();
                    report.stored += 1;
                } else {
                    rec.last_status = "unchanged".into();
                    report.unchanged += 1;
                }
            }
        }
        manifest.roots.insert(
            root_name.clone(),
            MediaRootStatus {
                source: base.display().to_string(),
                scanned: root_scanned,
                last_run: run_stamp.clone(),
            },
        );
    }

    manifest.updated_at = run_stamp;
    save_media_manifest(&repo_abs, &mut manifest)?;
    report.seconds = started.elapsed().as_secs_f64();
    Ok(report)
}

/// 从媒体备份仓库还原一个文件到新路径（校验 SHA-256，拒绝覆盖已有输出）。
pub fn restore_media(
    repo: &Path,
    selector: &str,
    version_prefix: Option<&str>,
    out_file: &Path,
) -> RepoResult<u64> {
    if selector.trim().is_empty() {
        return Err(other("selector 不能为空（传相对路径 key 或 SHA-256 前缀）"));
    }
    let manifest = read_media_manifest(repo)?.ok_or_else(|| {
        other(format!(
            "{} 还没有媒体备份清单（先运行 wxlink dbbackup media）",
            repo.display()
        ))
    })?;
    let selector_key = selector.replace('\\', "/");
    let looks_like_sha =
        selector_key.len() >= 8 && selector_key.chars().all(|c| c.is_ascii_hexdigit());
    let mut selected_sha: Option<String> = None;
    let rec: &MediaFileRecord = if let Some(rec) = manifest.files.get(&selector_key) {
        rec
    } else if looks_like_sha {
        // SHA 前缀选择器：命中哪个版本就默认还原哪个版本（不是误还原该路径的 latest）。
        let p = selector_key.to_ascii_lowercase();
        let mut pairs: Vec<(&MediaFileRecord, String)> = Vec::new();
        for rec in manifest.files.values() {
            let versions: Vec<&MediaVersion> = if rec.history.is_empty() {
                rec.latest.iter().collect()
            } else {
                rec.history.iter().collect()
            };
            for v in versions {
                if v.sha256.to_ascii_lowercase().starts_with(&p) {
                    pairs.push((rec, v.sha256.clone()));
                }
            }
        }
        pairs.sort_by(|a, b| a.0.name.cmp(&b.0.name).then(a.1.cmp(&b.1)));
        pairs.dedup_by(|a, b| a.0.name == b.0.name && a.1 == b.1);
        match pairs.len() {
            0 => {
                return Err(other(format!(
                    "媒体清单里没有 SHA-256 以 {selector} 开头的对象"
                )))
            }
            1 => {
                selected_sha = Some(pairs[0].1.clone());
                pairs[0].0
            }
            _ => {
                return Err(other(format!(
                    "SHA 前缀 {selector} 匹配到 {} 个版本，请写更长的前缀",
                    pairs.len()
                )))
            }
        }
    } else {
        let suffix = format!("/{selector_key}");
        let matches: Vec<&MediaFileRecord> = manifest
            .files
            .values()
            .filter(|rec| rec.name.ends_with(&suffix))
            .collect();
        match matches.len() {
            0 => return Err(other(format!("媒体清单里没有匹配路径 {selector} 的条目"))),
            1 => matches[0],
            _ => {
                let names: Vec<&str> = matches.iter().take(8).map(|r| r.name.as_str()).collect();
                return Err(other(format!(
                    "{selector} 匹配到 {} 个条目，请写更完整的相对路径（例如 {}）",
                    matches.len(),
                    names.join(", ")
                )));
            }
        }
    };

    let target = if let Some(sha) = selected_sha.filter(|_| version_prefix.is_none()) {
        rec.history
            .iter()
            .chain(rec.latest.iter())
            .find(|v| v.sha256 == sha)
            .ok_or_else(|| other(format!("媒体清单记录缺少选中版本 {sha}")))?
    } else if let Some(prefix) = version_prefix {
        if prefix.is_empty() {
            return Err(other("--version 不能为空"));
        }
        let p = prefix.to_ascii_lowercase();
        // A→B→A 会让 history 重复出现同一 sha；按去重后唯一哈希数判歧义，完整 SHA 也能命中。
        let mut matched_shas: BTreeSet<String> = BTreeSet::new();
        for v in rec.history.iter().chain(rec.latest.iter()) {
            let lower = v.sha256.to_ascii_lowercase();
            if lower.starts_with(&p) {
                matched_shas.insert(lower);
            }
        }
        match matched_shas.len() {
            0 => {
                return Err(other(format!(
                    "{} 没有以 {prefix} 开头的历史版本",
                    rec.name
                )))
            }
            1 => {
                let sha = matched_shas
                    .into_iter()
                    .next()
                    .ok_or_else(|| other(format!("{} 没有以 {prefix} 开头的历史版本", rec.name)))?;
                rec.history
                    .iter()
                    .chain(rec.latest.iter())
                    .find(|v| v.sha256.eq_ignore_ascii_case(&sha))
                    .ok_or_else(|| other(format!("{} 缺少版本 {sha} 的记录", rec.name)))?
            }
            _ => return Err(other(format!("版本前缀 {prefix} 不唯一，请写更长前缀"))),
        }
    } else {
        rec.latest
            .as_ref()
            .ok_or_else(|| other(format!("{} 还没有成功归档的版本", rec.name)))?
    };

    if !is_sha256_hex(&target.sha256) {
        return Err(other(format!(
            "清单中的媒体 SHA-256 非法：{}",
            target.sha256
        )));
    }
    let obj = repo.join("media").join(&target.sha256);
    let meta =
        fs::metadata(&obj).map_err(|e| other(format!("媒体对象不存在 {}: {e}", obj.display())))?;
    if !meta.is_file() || meta.len() != target.size {
        return Err(other(format!(
            "媒体对象大小不符或不是普通文件：{}",
            obj.display()
        )));
    }
    let dst = std::path::absolute(out_file)?;
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(other(format!(
            "输出文件已存在，拒绝覆盖: {}",
            dst.display()
        )));
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = unique_tmp(parent, "restore-media");
    let write_result = (|| -> RepoResult<()> {
        // 单遍流式复制并在落盘时同步算 SHA-256 + sync_all：校验的就是实际写出的字节，消除多次读文件的 TOCTOU。
        let (copied_sha, copied_size, _) = copy_media_to_part(&obj, &tmp)?;
        if copied_sha != target.sha256.to_ascii_lowercase() {
            return Err(other(format!(
                "媒体对象 SHA-256 校验失败：实际 {copied_sha}，清单 {}（拒绝还原损坏对象）",
                target.sha256
            )));
        }
        if copied_size != target.size {
            return Err(other(format!(
                "媒体对象大小不符或不是普通文件：{}",
                obj.display()
            )));
        }
        fs::rename(&tmp, &dst)?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(target.size)
}

/// 只读媒体仓库统计：不返回源路径或文件名，供 `doctor` 和 `status` 共用。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaVaultStats {
    pub present: bool,
    pub files_tracked: usize,
    pub versions: usize,
    pub referenced_objects: usize,
    pub missing_objects: usize,
    pub mismatched_objects: usize,
    pub invalid_references: usize,
    pub object_files: usize,
    pub object_bytes: u64,
    pub oversize_records: usize,
    pub error_records: usize,
}

pub fn media_vault_stats(repo: &Path) -> RepoResult<MediaVaultStats> {
    let Some(manifest) = read_media_manifest(repo)? else {
        return Ok(MediaVaultStats::default());
    };
    let mut s = MediaVaultStats {
        present: true,
        files_tracked: manifest.files.len(),
        ..Default::default()
    };
    let mut objects: BTreeMap<String, u64> = BTreeMap::new();
    for rec in manifest.files.values() {
        if rec.last_status == "error" {
            s.error_records += 1;
        } else if rec.last_status == "oversize" {
            s.oversize_records += 1;
        }
        let versions: Vec<&MediaVersion> = if rec.history.is_empty() {
            rec.latest.iter().collect()
        } else {
            rec.history.iter().collect()
        };
        for v in versions {
            s.versions += 1;
            if is_sha256_hex(&v.sha256) {
                objects
                    .entry(v.sha256.to_ascii_lowercase())
                    .or_insert(v.size);
            } else {
                s.invalid_references += 1;
            }
        }
    }
    if let Ok(rd) = fs::read_dir(repo.join("media")) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    s.object_files += 1;
                    s.object_bytes = s.object_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    s.referenced_objects = objects.len();
    for (sha, size) in &objects {
        let p = repo.join("media").join(sha);
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.is_file() && !is_link_meta(&meta) && meta.len() == *size => {}
            Ok(meta) if meta.is_file() && meta.len() != *size => s.mismatched_objects += 1,
            _ => s.missing_objects += 1,
        }
    }
    Ok(s)
}

// ───────────────────────── 备份清理（prune） ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneOptions {
    pub keep_db_versions: usize,
    pub keep_media_versions: usize,
    pub min_object_age_hours: u64,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            keep_db_versions: 5,
            keep_media_versions: 3,
            min_object_age_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PruneItem {
    pub object_path: String,
    pub sha256: String,
    pub size: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PruneReport {
    pub applied: bool,
    pub keep_db_versions: usize,
    pub keep_media_versions: usize,
    pub min_object_age_hours: u64,
    /// 会从清单 history 数组里移除的版本条目数（元数据计数，不等于删除同样数量的文件）。
    pub history_entries_to_remove: usize,
    /// 确定不再被任何保留版本引用、且已过最小年龄保护的待删对象文件数。
    pub object_files_to_delete: usize,
    pub candidate_bytes: u64,
    pub object_files_deleted: usize,
    pub bytes_freed: u64,
    pub skipped_unmanaged_files: usize,
    pub items: Vec<PruneItem>,
    pub warnings: Vec<String>,
}

struct PrunePlan {
    report: PruneReport,
    db_manifest_new: Option<(PathBuf, Value)>,
    media_manifest_new: Option<MediaManifest>,
}

fn trim_typed_history(
    history: Vec<MediaVersion>,
    latest: Option<MediaVersion>,
    keep: usize,
) -> (Vec<MediaVersion>, usize, BTreeSet<String>) {
    let mut protected: BTreeSet<String> = BTreeSet::new();
    if let Some(l) = &latest {
        if is_sha256_hex(&l.sha256) {
            protected.insert(l.sha256.to_ascii_lowercase());
        }
    }
    let valid_positions: Vec<usize> = history
        .iter()
        .enumerate()
        .filter_map(|(i, v)| is_sha256_hex(&v.sha256).then_some(i))
        .collect();
    let keep_from = valid_positions.len().saturating_sub(keep);
    let mut keep_positions: BTreeSet<usize> = valid_positions.into_iter().skip(keep_from).collect();
    let mut dropped = 0usize;
    let mut new_history = Vec::new();
    for (i, item) in history.into_iter().enumerate() {
        if !is_sha256_hex(&item.sha256) || keep_positions.remove(&i) {
            if is_sha256_hex(&item.sha256) {
                protected.insert(item.sha256.to_ascii_lowercase());
            }
            new_history.push(item);
        } else {
            dropped += 1;
        }
    }
    if let Some(l) = latest {
        if is_sha256_hex(&l.sha256)
            && !new_history
                .iter()
                .any(|v| v.sha256.eq_ignore_ascii_case(&l.sha256))
        {
            new_history.push(l);
        }
    }
    (new_history, dropped, protected)
}

fn plan_prune(repo: &Path, opts: &PruneOptions) -> RepoResult<PrunePlan> {
    if opts.keep_db_versions == 0 || opts.keep_media_versions == 0 {
        return Err(other("保留版本数必须 >= 1（当前最新版本永不清理）"));
    }
    if !repo.is_dir() {
        return Err(other(format!("备份仓库目录不存在：{}", repo.display())));
    }

    let mut report = PruneReport {
        applied: false,
        keep_db_versions: opts.keep_db_versions,
        keep_media_versions: opts.keep_media_versions,
        min_object_age_hours: opts.min_object_age_hours,
        ..Default::default()
    };
    let mut protected_db: BTreeSet<String> = BTreeSet::new();
    let mut protected_media: BTreeSet<String> = BTreeSet::new();
    let mut db_manifest_new = None;
    let mut media_manifest_new = None;

    let db_manifest_path = repo.join("manifest.json");
    if db_manifest_path.is_file() {
        let text = fs::read_to_string(&db_manifest_path)?;
        let mut value: Value =
            serde_json::from_str(&text).map_err(|e| other(format!("备份清单损坏: {e}")))?;
        let mut removed_total = 0usize;
        if let Some(dbs) = value.get_mut("databases").and_then(Value::as_object_mut) {
            for rec in dbs.values_mut() {
                let history = rec
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let latest = rec.get("latest").filter(|v| v.is_object()).cloned();
                let (new_hist, dropped, shas) =
                    trim_json_history_inner(history, latest, opts.keep_db_versions);
                removed_total += dropped;
                protected_db.extend(shas);
                if dropped > 0 {
                    rec["history"] = Value::Array(new_hist);
                }
            }
        }
        report.history_entries_to_remove += removed_total;
        if removed_total > 0 {
            db_manifest_new = Some((db_manifest_path, value));
        }
    }

    if let Some(mut mm) = read_media_manifest(repo)? {
        let mut removed_total = 0usize;
        for rec in mm.files.values_mut() {
            let (new_hist, dropped, shas) = trim_typed_history(
                std::mem::take(&mut rec.history),
                rec.latest.clone(),
                opts.keep_media_versions,
            );
            removed_total += dropped;
            rec.history = new_hist;
            protected_media.extend(shas);
        }
        report.history_entries_to_remove += removed_total;
        if removed_total > 0 {
            media_manifest_new = Some(mm);
        }
    }

    collect_unreferenced_objects(
        &repo.join("objects"),
        "objects",
        true,
        &protected_db,
        opts.min_object_age_hours,
        &mut report,
    );
    collect_unreferenced_objects(
        &repo.join("media"),
        "media",
        false,
        &protected_media,
        opts.min_object_age_hours,
        &mut report,
    );
    report
        .items
        .sort_by(|a, b| a.object_path.cmp(&b.object_path));
    report.object_files_to_delete = report.items.len();
    report.candidate_bytes = report.items.iter().map(|i| i.size).sum();

    Ok(PrunePlan {
        report,
        db_manifest_new,
        media_manifest_new,
    })
}

fn trim_json_history_inner(
    history: Vec<Value>,
    latest: Option<Value>,
    keep: usize,
) -> (Vec<Value>, usize, BTreeSet<String>) {
    let mut protected: BTreeSet<String> = BTreeSet::new();
    if let Some(l) = &latest {
        if let Some(sha) = l
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| is_sha256_hex(s))
        {
            protected.insert(sha.to_ascii_lowercase());
        }
    }
    let valid_positions: Vec<usize> = history
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let sha = v.get("sha256").and_then(Value::as_str)?;
            is_sha256_hex(sha).then_some(i)
        })
        .collect();
    let keep_from = valid_positions.len().saturating_sub(keep);
    let mut keep_positions: BTreeSet<usize> = valid_positions.into_iter().skip(keep_from).collect();
    let mut dropped = 0usize;
    let mut new_history = Vec::new();
    for (i, item) in history.into_iter().enumerate() {
        let valid = item
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(is_sha256_hex);
        if !valid || keep_positions.remove(&i) {
            if let Some(sha) = item.get("sha256").and_then(Value::as_str) {
                protected.insert(sha.to_ascii_lowercase());
            }
            new_history.push(item);
        } else {
            dropped += 1;
        }
    }
    if let Some(l) = latest {
        if let Some(sha) = l.get("sha256").and_then(Value::as_str) {
            if is_sha256_hex(sha)
                && !new_history
                    .iter()
                    .filter_map(|v| v.get("sha256").and_then(Value::as_str))
                    .any(|s| s.eq_ignore_ascii_case(sha))
            {
                new_history.push(l);
            }
        }
    }
    (new_history, dropped, protected)
}

fn collect_unreferenced_objects(
    dir: &Path,
    label: &str,
    is_db: bool,
    protected: &BTreeSet<String>,
    min_age_hours: u64,
    report: &mut PruneReport,
) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || is_link_meta(&meta) {
            report.skipped_unmanaged_files += 1;
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let sha_candidate = if is_db {
            name.strip_suffix(".db")
                .filter(|stem| is_sha256_hex(stem))
                .map(str::to_string)
        } else if is_sha256_hex(&name) {
            Some(name.clone())
        } else {
            None
        };
        let Some(sha) = sha_candidate else {
            // 非对象命名文件（如用户放的说明文件）永不触碰。
            report.skipped_unmanaged_files += 1;
            continue;
        };
        let sha_l = sha.to_ascii_lowercase();
        if protected.contains(&sha_l) {
            continue;
        }
        let old_enough = meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= Duration::from_secs(min_age_hours.saturating_mul(3600)));
        if !old_enough {
            continue;
        }
        report.items.push(PruneItem {
            object_path: format!("{label}/{name}"),
            sha256: sha_l,
            size: meta.len(),
            reason: if is_db {
                "未被保留的数据库快照版本引用".into()
            } else {
                "未被保留的媒体备份版本引用".into()
            },
        });
    }
}

/// `apply=false` 为纯只读预览（不拿锁、不写清单、不删文件）；`apply=true` 拿共享锁后重新计算再执行。
pub fn prune_repository(repo: &Path, opts: &PruneOptions, apply: bool) -> RepoResult<PruneReport> {
    if !apply {
        return Ok(plan_prune(repo, opts)?.report);
    }
    let _lock = RepoLock::acquire(repo)?;
    let mut plan = plan_prune(repo, opts)?;

    // 先原子更新所有清单，确保没有任何清单条目再指向待删对象；清单写失败则一个文件都不删。
    if let Some((path, value)) = &plan.db_manifest_new {
        write_json_atomic(path, value)?;
    }
    if let Some(mm) = &mut plan.media_manifest_new {
        save_media_manifest(repo, mm)?;
    }

    let mut deleted = 0usize;
    let mut freed = 0u64;
    for item in &plan.report.items {
        let p = repo.join(&item.object_path);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() || is_link_meta(&meta) {
            continue;
        }
        match fs::remove_file(&p) {
            Ok(()) => {
                deleted += 1;
                freed += meta.len();
            }
            Err(e) => plan.report.warnings.push(format!(
                "删除未引用对象失败 {}: {e}（清单已不再引用它）",
                p.display()
            )),
        }
    }
    plan.report.applied = true;
    plan.report.object_files_deleted = deleted;
    plan.report.bytes_freed = freed;
    Ok(plan.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "wxlink-repo-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn media_backup_preserves_after_source_deletion_and_restores_verified() {
        let tmp = Temp::new("media-roundtrip");
        let repo = tmp.0.join("repo");
        let account = tmp.0.join("account");
        let attach = account.join("msg/attach/abcd");
        fs::create_dir_all(&attach).unwrap();
        let f1 = attach.join("pic.dat");
        let f2 = attach.join("sub").join("clip.mp4");
        fs::create_dir_all(f2.parent().unwrap()).unwrap();
        fs::write(&f1, b"image-bytes-v1").unwrap();
        fs::write(&f2, b"video-bytes").unwrap();
        fs::create_dir_all(account.join("msg/file")).unwrap();
        fs::write(account.join("msg/file/doc.pdf"), b"pdf-bytes").unwrap();

        let opts = MediaBackupOptions {
            max_file_bytes: 1024 * 1024,
            ..Default::default()
        };
        let r1 = backup_media(&repo, &account, &opts, &mut |_| {}).unwrap();
        assert_eq!(
            (r1.scanned, r1.stored, r1.unchanged, r1.errors),
            (3, 3, 0, 0)
        );
        assert!(r1.bytes_added > 0);

        // 第二次未变全部走指纹跳过。
        let r2 = backup_media(&repo, &account, &opts, &mut |_| {}).unwrap();
        assert_eq!((r2.stored, r2.unchanged), (0, 3));

        // 同内容不同文件只存一份对象。
        fs::write(account.join("msg/file/copy-of-pic.bin"), b"image-bytes-v1").unwrap();
        let r3 = backup_media(&repo, &account, &opts, &mut |_| {}).unwrap();
        assert_eq!(r3.stored, 1);
        assert_eq!(
            r3.bytes_added, 0,
            "相同 SHA-256 的对象已存在，物理占用不增加"
        );

        // 用户删除源文件并改内容后，旧内容仍保留在仓库且可还原。
        fs::remove_file(&f1).unwrap();
        fs::write(&f2, b"video-bytes-v2").unwrap();
        let r4 = backup_media(&repo, &account, &opts, &mut |_| {}).unwrap();
        assert_eq!(r4.stored, 1, "只有内容变更的 video 产生新版本");
        let s = media_vault_stats(&repo).unwrap();
        assert!(s.missing_objects == 0 && s.mismatched_objects == 0);
        assert_eq!(s.missing_objects, 0);

        let restored = tmp.0.join("restored-pic.dat");
        let n = restore_media(&repo, "pic.dat", None, &restored).unwrap();
        assert_eq!(n, b"image-bytes-v1".len() as u64);
        assert_eq!(fs::read(&restored).unwrap(), b"image-bytes-v1");
        assert!(
            restore_media(&repo, "pic.dat", None, &restored).is_err(),
            "拒绝覆盖已有输出"
        );

        // 历史版本可按 sha 前缀还原。
        let mm = read_media_manifest(&repo).unwrap().unwrap();
        let vid_rec = mm
            .files
            .values()
            .find(|r| r.name.ends_with("clip.mp4"))
            .unwrap();
        assert_eq!(vid_rec.history.len(), 2);
        let first_sha = vid_rec.history[0].sha256.clone();
        let restored_old = tmp.0.join("old-video.bin");
        restore_media(&repo, &first_sha[..16], None, &restored_old).unwrap();
        assert_eq!(fs::read(&restored_old).unwrap(), b"video-bytes");

        // 超限文件明确计数且不入对象库。
        fs::write(account.join("msg/file/huge.bin"), vec![1u8; 2048]).unwrap();
        let small = MediaBackupOptions {
            max_file_bytes: 100,
            ..Default::default()
        };
        let r5 = backup_media(&repo, &account, &small, &mut |_| {}).unwrap();
        assert!(r5.oversize >= 1);
    }

    #[test]
    fn prune_dry_run_protects_references_then_apply_frees_only_unreferenced() {
        let tmp = Temp::new("prune");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(repo.join("objects")).unwrap();
        fs::create_dir_all(repo.join("media")).unwrap();

        let sha = |ch: char| ch.to_string().repeat(64);
        // 4 个数据库历史对象 + 1 个被其它库引用的共享对象 + 1 个未引用孤儿对象 + 1 个普通说明文件。
        for ch in ['a', 'b', 'c', 'd', 'e', 'f'] {
            fs::write(
                repo.join("objects").join(format!("{}.db", sha(ch))),
                ch.to_string().repeat(10),
            )
            .unwrap();
        }
        fs::write(repo.join("objects/README.txt"), b"do not touch").unwrap();
        let ver = |ch: char| serde_json::json!({"sha256": sha(ch), "size": 10, "pages": 1, "wal_frames": 0, "check": "ok", "stored_at": "2026-01-01"});
        let db_manifest = serde_json::json!({
            "schema_version": 1, "created_at": "x", "updated_at": "x",
            "databases": {
                "message_0.db": {
                    "name": "message_0.db", "latest": ver('d'),
                    "history": [ver('a'), ver('b'), ver('c'), ver('d')],
                    "custom_future_field": {"keep": true}
                },
                "other.db": {
                    "name": "other.db", "latest": ver('e'), "history": [ver('e')]
                }
            }
        });
        fs::write(
            repo.join("manifest.json"),
            serde_json::to_vec_pretty(&db_manifest).unwrap(),
        )
        .unwrap();

        // 把所有对象 mtime 回拨到 48 小时前，确保通过 24h 最小年龄保护。
        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 3600);
        for ch in ['a', 'b', 'c', 'd', 'e', 'f'] {
            let p = repo.join("objects").join(format!("{}.db", sha(ch)));
            let f = OpenOptions::new().write(true).open(&p).unwrap();
            f.set_times(fs::FileTimes::new().set_modified(two_days_ago))
                .unwrap();
        }

        let opts = PruneOptions {
            keep_db_versions: 2,
            keep_media_versions: 2,
            min_object_age_hours: 24,
        };
        let preview = prune_repository(&repo, &opts, false).unwrap();
        assert!(!preview.applied);
        assert_eq!(
            preview.history_entries_to_remove, 2,
            "history 里只去掉 a、b 两条"
        );
        // 保留 history 为 c、d，latest=d；被引用的是 c、d、e；b 虽然删出 history，但这里 b 无别处引用所以可删；
        // f 本来就无引用，a 也是无引用 -> 待删文件应为 a、b、f 共 3 个，c/d/e 全保留！
        let candidates: Vec<&str> = preview.items.iter().map(|i| i.sha256.as_str()).collect();
        assert_eq!(
            preview.object_files_to_delete, 3,
            "候选文件: {candidates:?}"
        );
        assert!(preview.items.iter().any(|i| i.sha256 == sha('a')));
        assert!(preview.items.iter().any(|i| i.sha256 == sha('b')));
        assert!(preview.items.iter().any(|i| i.sha256 == sha('f')));
        assert!(!preview.items.iter().any(|i| i.sha256 == sha('c')));
        assert!(!preview.items.iter().any(|i| i.sha256 == sha('e')));
        assert_eq!(preview.candidate_bytes, 30);

        // 预览后所有文件与清单字节原封不动。
        for ch in ['a', 'b', 'c', 'd', 'e', 'f'] {
            assert!(repo
                .join("objects")
                .join(format!("{}.db", sha(ch)))
                .exists());
        }
        assert!(repo.join("objects/README.txt").exists());

        let applied = prune_repository(&repo, &opts, true).unwrap();
        assert!(applied.applied);
        assert_eq!(applied.object_files_deleted, 3);
        assert_eq!(applied.bytes_freed, 30);
        assert!(!repo
            .join("objects")
            .join(format!("{}.db", sha('a')))
            .exists());
        assert!(!repo
            .join("objects")
            .join(format!("{}.db", sha('b')))
            .exists());
        assert!(repo
            .join("objects")
            .join(format!("{}.db", sha('c')))
            .exists());
        assert!(repo
            .join("objects")
            .join(format!("{}.db", sha('e')))
            .exists());
        assert!(repo.join("objects/README.txt").exists());

        // 清单里未来的扩展字段没有被 prune 抹掉，latest 字段不变。
        let after: Value =
            serde_json::from_str(&fs::read_to_string(repo.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(
            after["databases"]["message_0.db"]["custom_future_field"]["keep"],
            true
        );
        assert_eq!(
            after["databases"]["message_0.db"]["latest"]["sha256"],
            sha('d')
        );
        assert_eq!(
            after["databases"]["message_0.db"]["history"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // 保留数为 0 必须拒绝。
        assert!(prune_repository(
            &repo,
            &PruneOptions {
                keep_db_versions: 0,
                ..opts
            },
            true
        )
        .is_err());
        assert!(
            prune_repository(&repo, &opts, true).is_ok(),
            "幂等再跑不误删"
        );

        // 新产生的孤儿对象受 min_object_age_hours 保护。
        let fresh_sha = sha('9');
        fs::write(
            repo.join("objects").join(format!("{fresh_sha}.db")),
            b"fresh",
        )
        .unwrap();
        let still = prune_repository(&repo, &opts, true).unwrap();
        assert!(!still.items.iter().any(|i| i.sha256 == fresh_sha));
        let immediate = prune_repository(
            &repo,
            &PruneOptions {
                min_object_age_hours: 0,
                ..opts
            },
            true,
        )
        .unwrap();
        assert!(immediate.items.iter().any(|i| i.sha256 == fresh_sha));
    }

    #[test]
    fn shared_lock_blocks_concurrent_media_backup_and_prune() {
        let tmp = Temp::new("lock");
        let repo = tmp.0.join("repo");
        let account = tmp.0.join("account");
        fs::create_dir_all(account.join("msg/attach")).unwrap();
        let _held = RepoLock::acquire(&repo).unwrap();
        assert!(
            RepoLock::acquire(&repo).is_err(),
            "同一把 .run.lock 不能重复获取"
        );
        assert!(prune_repository(&repo, &PruneOptions::default(), true).is_err());
        assert!(
            backup_media(&repo, &account, &MediaBackupOptions::default(), &mut |_| {}).is_err()
        );
        drop(_held);
        assert!(prune_repository(&repo, &PruneOptions::default(), true).is_ok());
        // dry-run prune 不拿锁也不因锁存在而失败。
        let _held2 = RepoLock::acquire(&repo).unwrap();
        assert!(prune_repository(&repo, &PruneOptions::default(), false).is_ok());
    }

    #[test]
    fn restore_version_dedups_ab_a_and_single_pass_restore_checks_hash() {
        let tmp = Temp::new("restore-version");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(repo.join("media")).unwrap();

        let bytes_a = b"media-bytes-version-A".to_vec();
        let bytes_b = b"media-bytes-version-B-longer".to_vec();
        let sha_a = hex_of(&Sha256::digest(&bytes_a));
        let sha_b = hex_of(&Sha256::digest(&bytes_b));
        fs::write(repo.join("media").join(&sha_a), &bytes_a).unwrap();
        fs::write(repo.join("media").join(&sha_b), &bytes_b).unwrap();

        // 找两个真实 SHA-256 共享 3 位十六进制前缀的对象，构造真实歧义场景。
        let mut by_prefix: std::collections::HashMap<String, (Vec<u8>, String)> =
            std::collections::HashMap::new();
        let mut found_pair = None;
        for n in 0u32..200_000 {
            let content = format!("collision-probe-{n}").into_bytes();
            let sha = hex_of(&Sha256::digest(&content));
            let p = sha[..3].to_string();
            if let Some((prev_bytes, prev_sha)) = by_prefix.get(&p) {
                if prev_sha != &sha {
                    found_pair = Some((prev_bytes.clone(), prev_sha.clone(), content, sha, p));
                    break;
                }
            } else {
                by_prefix.insert(p, (content, sha));
            }
        }
        let (bytes_c, sha_c, bytes_d, sha_d, cp) = found_pair.expect("前缀碰撞查找应成功");
        fs::write(repo.join("media").join(&sha_c), &bytes_c).unwrap();
        fs::write(repo.join("media").join(&sha_d), &bytes_d).unwrap();

        let ver = |sha: &str, size: usize| MediaVersion {
            sha256: sha.to_string(),
            size: size as u64,
            stored_at: "2026-01-01T00:00:00".into(),
        };
        let size_a = bytes_a.len();
        // A→B→A：history=[A, B, A]（末条再放大写 SHA 验证大小写折叠去重），latest=A。
        let rec_ab = MediaFileRecord {
            name: "attach/ab/pic.dat".into(),
            source: "src-a".into(),
            last_status: "stored".into(),
            last_run: now_text(),
            last_error: None,
            source_fingerprint: None,
            latest: Some(ver(&sha_a, size_a)),
            history: vec![
                ver(&sha_a, size_a),
                ver(&sha_b, bytes_b.len()),
                ver(&sha_a.to_ascii_uppercase(), size_a),
            ],
        };
        let rec_cd = MediaFileRecord {
            name: "attach/cd/other.dat".into(),
            source: "src-cd".into(),
            last_status: "stored".into(),
            last_run: now_text(),
            last_error: None,
            source_fingerprint: None,
            latest: Some(ver(&sha_c, bytes_c.len())),
            history: vec![ver(&sha_c, bytes_c.len()), ver(&sha_d, bytes_d.len())],
        };
        let mut manifest = MediaManifest {
            schema_version: 0,
            created_at: String::new(),
            updated_at: String::new(),
            source_account_dir: "synthetic-account".into(),
            files: BTreeMap::from([
                ("attach/ab/pic.dat".to_string(), rec_ab),
                ("attach/cd/other.dat".to_string(), rec_cd),
            ]),
            roots: BTreeMap::new(),
        };
        save_media_manifest(&repo, &mut manifest).unwrap();
        assert_eq!(manifest.schema_version, MEDIA_SCHEMA_VERSION);
        assert!(!manifest.created_at.is_empty() && !manifest.updated_at.is_empty());
        assert_eq!(manifest.source_account_dir, "synthetic-account");
        let created_once = manifest.created_at.clone();
        save_media_manifest(&repo, &mut manifest).unwrap();
        assert_eq!(
            manifest.created_at, created_once,
            "原地更新保留已有 created_at"
        );

        // A→B→A 下完整 SHA 与可区分短前缀都还原为 A 的字节。
        let out_full = tmp.0.join("out-full.bin");
        let n = restore_media(&repo, "pic.dat", Some(&sha_a), &out_full).unwrap();
        assert_eq!(n, bytes_a.len() as u64);
        assert_eq!(fs::read(&out_full).unwrap(), bytes_a);

        let min_len = (1usize..=64)
            .find(|k| !sha_b.starts_with(&sha_a[..*k]))
            .unwrap_or(64);
        let short_a = &sha_a[..min_len];
        let out_short = tmp.0.join("out-short.bin");
        restore_media(&repo, "pic.dat", Some(short_a), &out_short).unwrap();
        assert_eq!(fs::read(&out_short).unwrap(), bytes_a);

        let upper_prefix = sha_a[..16].to_ascii_uppercase();
        let out_upper = tmp.0.join("out-upper.bin");
        restore_media(&repo, "pic.dat", Some(&upper_prefix), &out_upper).unwrap();
        assert_eq!(fs::read(&out_upper).unwrap(), bytes_a);

        // 两个不同哈希共享短前缀仍报歧义，且不落盘。
        let out_amb = tmp.0.join("out-amb.bin");
        let err = restore_media(&repo, "other.dat", Some(cp.as_str()), &out_amb).unwrap_err();
        assert!(err.to_string().contains("不唯一"), "实际错误：{err}");
        assert!(!out_amb.exists());

        // 对象同长但内容损坏：单遍边写边哈希必须拒绝，清掉 tmp 且不生成目标文件。
        let mut corrupted = bytes_d.clone();
        corrupted[0] ^= 0xFF;
        fs::write(repo.join("media").join(&sha_d), &corrupted).unwrap();
        let out_bad = tmp.0.join("out-bad.bin");
        let err = restore_media(&repo, "other.dat", Some(&sha_d), &out_bad).unwrap_err();
        assert!(
            err.to_string().contains("SHA-256 校验失败"),
            "实际错误：{err}"
        );
        assert!(!out_bad.exists());
        assert!(fs::read_dir(&tmp.0)
            .unwrap()
            .flatten()
            .all(|e| e.path().extension().is_none_or(|ext| ext != "tmp")));
    }
}
