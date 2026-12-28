//! `dbbackup` 中纯文件操作的公共实现：完整版与纯离线版共用，绝不依赖 `wxlink_core`。
//! 包含 `status / restore / media / restore-media / prune / pack`；只有 `run`（内存取 key 解密）和
//! `schedule`（系统计划任务）留在完整版 `cmd::dbbackup`。

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: u32 = 1;
static RESTORE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const PURE_DB_USAGE: &str = "用法（纯离线文件操作，不读微信内存、不取密钥）:
  wxlink dbbackup media --out <备份目录> --account-dir <微信账号目录> [--only-dir attach,file,video] [--max-mib N] [--json]
  wxlink dbbackup status --out <备份目录> [--json]
  wxlink dbbackup restore --out <备份目录> <库名> <输出明文.db> [--version <SHA-256前缀>]
  wxlink dbbackup restore-media --out <备份目录> <路径或SHA前缀> <输出文件> [--version <SHA前缀>]
  wxlink dbbackup prune --out <备份目录> [--keep-db-versions N] [--keep-media-versions N] [--min-age-hours H] [--apply] [--json]
  wxlink dbbackup pack --repo <备份目录> --out <加密包.wxarc> [--password <口令>] [--json]

media 把 msg/{attach,file,video} 下的附件原文件按内容寻址保存到 media/（保留 .dat 原字节，源文件被清理也不丢）。
prune 默认只读预览将移除的历史条目与待删未引用对象清单；确认后加 --apply 才真正清理。
pack 把已有备份仓库目录整体加密为 .wxarc 归档（口令用 --password 或环境变量 WXLINK_ARCHIVE_PASSWORD；不删除原明文目录）。
备份对象（解密后的 SQLite 与 media 原字节文件）落盘目录自动收紧为当前用户私有 ACL。
`run`（从运行中的微信恢复密钥并解密库）与 `schedule`（计划任务）只在完整版提供。";

#[derive(Debug)]
pub struct RepoCliError(pub String);

impl std::fmt::Display for RepoCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RepoCliError {}

fn err(msg: impl Into<String>) -> RepoCliError {
    RepoCliError(msg.into())
}

fn ensure_private_repo_dir(path: &Path) -> Result<(), RepoCliError> {
    wxlink_common::win_acl::ensure_private_dir_all(path).map_err(|e| {
        err(format!(
            "创建/收紧私有目录权限失败（{}）：{e}",
            path.display()
        ))
    })
}

fn restrict_private_file(path: &Path) -> Result<(), RepoCliError> {
    wxlink_common::win_acl::restrict_private_dacl(path)
        .map_err(|e| err(format!("收紧文件私有权限失败（{}）：{e}", path.display())))
}

#[cfg(feature = "host")]
fn now_text() -> String {
    wxlink_common::time::now_ts_and_text().1
}

#[cfg(feature = "host")]
impl From<RepoCliError> for wxlink_core::WxError {
    fn from(e: RepoCliError) -> Self {
        wxlink_core::WxError::Other(e.0)
    }
}

fn replace_existing(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    // Rust std 在 Windows 上使用 MoveFileExW(REPLACE_EXISTING) 原子替换同卷文件。
    fs::rename(tmp, dst)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SourceFingerprint {
    pub db_len: u64,
    pub db_mtime_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_mtime_ns: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VersionRecord {
    pub sha256: String,
    pub size: u64,
    pub pages: u64,
    pub wal_frames: u64,
    /// `ok` 或 `fts_tokenizer_missing`。
    pub check: String,
    pub stored_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DatabaseRecord {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub last_run: String,
    #[serde(default)]
    pub last_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<SourceFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<VersionRecord>,
    #[serde(default)]
    pub history: Vec<VersionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub databases: BTreeMap<String, DatabaseRecord>,
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            created_at: String::new(),
            updated_at: String::new(),
            databases: BTreeMap::new(),
        }
    }
}

pub fn load_manifest(out: &Path) -> Result<Manifest, RepoCliError> {
    let path = out.join("manifest.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Manifest::default()),
        Err(e) => return Err(err(format!("读取备份清单 {} 失败: {e}", path.display()))),
    };
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|e| err(format!("备份清单 {} 损坏: {e}", path.display())))?;
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(err(format!(
            "不支持的备份清单版本 {}（当前支持 {SCHEMA_VERSION}）",
            manifest.schema_version
        )));
    }
    Ok(manifest)
}

#[cfg(feature = "host")]
pub fn save_manifest(out: &Path, manifest: &mut Manifest) -> Result<(), RepoCliError> {
    let now = now_text();
    if manifest.created_at.is_empty() {
        manifest.created_at = now.clone();
    }
    manifest.updated_at = now;
    manifest.schema_version = SCHEMA_VERSION;
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|e| err(format!("序列化备份清单失败: {e}")))?;
    let path = out.join("manifest.json");
    let tmp = out.join(format!(".manifest.json.{}.tmp", std::process::id()));
    fs::write(&tmp, text).map_err(|e| err(format!("写备份清单临时文件失败: {e}")))?;
    replace_existing(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        err(format!("替换备份清单 {} 失败: {e}", path.display()))
    })
}

// 离线构建不编译 cmd::dbbackup，仅保留给 host 下的 run 计算解密产物哈希。
#[cfg(feature = "host")]
pub fn sha256_file(path: &Path) -> Result<[u8; 32], RepoCliError> {
    let mut file =
        File::open(path).map_err(|e| err(format!("打开 {} 失败: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| err(format!("读取 {} 失败: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if n < 1024 {
        format!("{n} B")
    } else if (n as f64) < MIB {
        format!("{:.1} KiB", n as f64 / KIB)
    } else if (n as f64) < GIB {
        format!("{:.1} MiB", n as f64 / MIB)
    } else {
        format!("{:.2} GiB", n as f64 / GIB)
    }
}

fn need_arg<'a>(args: &'a [String], i: usize, flag: &str) -> Result<&'a str, RepoCliError> {
    args.get(i + 1)
        .map(String::as_str)
        .ok_or_else(|| err(format!("{flag} 需要参数\n{PURE_DB_USAGE}")))
}

fn abs_path(p: &Path) -> Result<PathBuf, RepoCliError> {
    std::path::absolute(p).map_err(|e| err(format!("解析路径 {} 失败: {e}", p.display())))
}

pub fn status(args: &[String]) -> Result<(), RepoCliError> {
    let mut out: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(err(format!("未知参数: {other}\n{PURE_DB_USAGE}"))),
        }
    }
    let out = abs_path(&out.ok_or_else(|| err("status 需要 --out <备份目录>"))?)?;
    let manifest = load_manifest(&out)?;
    let media_stats =
        wxlink_vault::repository::media_vault_stats(&out).map_err(|e| err(e.to_string()))?;
    if manifest.updated_at.is_empty() && !media_stats.present {
        return Err(err(format!(
            "{} 还没有备份内容；请先运行 wxlink dbbackup run 或 dbbackup media（--out {}）",
            out.display(),
            out.display()
        )));
    }
    if json {
        let mut value =
            serde_json::to_value(&manifest).map_err(|e| err(format!("序列化清单失败: {e}")))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "media".into(),
                serde_json::to_value(&media_stats).map_err(|e| err(e.to_string()))?,
            );
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(|e| err(e.to_string()))?
        );
        return Ok(());
    }

    let object_bytes: u64 = fs::read_dir(out.join("objects"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0);
    let versions: usize = manifest.databases.values().map(|d| d.history.len()).sum();
    println!("备份仓库: {}", out.display());
    println!(
        "更新时间: {} | 数据库 {} 个 | 历史版本 {} 个 | 对象占用 {}",
        manifest.updated_at,
        manifest.databases.len(),
        versions,
        human_bytes(object_bytes)
    );
    for (name, rec) in &manifest.databases {
        let hash = rec
            .latest
            .as_ref()
            .map(|v| &v.sha256[..8.min(v.sha256.len())])
            .unwrap_or("-");
        let size = rec
            .latest
            .as_ref()
            .map(|v| human_bytes(v.size))
            .unwrap_or_else(|| "-".into());
        let check = rec.latest.as_ref().map(|v| v.check.as_str()).unwrap_or("-");
        let status = if rec.last_status.is_empty() {
            "-"
        } else {
            rec.last_status.as_str()
        };
        println!(
            "  {name}  [{status}]  {hash}  {size}  {check}  最近 {}",
            rec.last_run
        );
        if let Some(e) = &rec.last_error {
            if status != "unchanged" {
                println!("    ! {}", e.replace('\n', " "));
            }
        }
    }
    if media_stats.present {
        println!(
            "附件媒体: {} 个已归档路径 / {} 个历史版本 / {} 个媒体对象文件（{}）",
            media_stats.files_tracked,
            media_stats.versions,
            media_stats.object_files,
            human_bytes(media_stats.object_bytes)
        );
        println!(
            "  引用对象 {} 个：缺失 {}，大小不符 {}；超限跳过 {} 个路径，复制错误 {} 个路径",
            media_stats.referenced_objects,
            media_stats.missing_objects,
            media_stats.mismatched_objects,
            media_stats.oversize_records,
            media_stats.error_records
        );
    }
    Ok(())
}

fn resolve_entry<'a>(
    manifest: &'a Manifest,
    key: &'a str,
) -> Result<(&'a str, &'a DatabaseRecord), RepoCliError> {
    if let Some(rec) = manifest.databases.get(key) {
        return Ok((key, rec));
    }
    let mut matches: Vec<(&str, &DatabaseRecord)> = manifest
        .databases
        .iter()
        .filter(|(name, _)| {
            Path::new(name)
                .file_name()
                .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(key))
        })
        .map(|(name, rec)| (name.as_str(), rec))
        .collect();
    match matches.len() {
        0 => Err(err(format!("备份清单里没有数据库 {key}"))),
        1 => Ok(matches.remove(0)),
        _ => Err(err(format!(
            "库名 {key} 匹配到多个数据库，请写完整相对路径: {}",
            matches
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

pub fn restore(args: &[String]) -> Result<(), RepoCliError> {
    let mut out: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--version" => {
                version = Some(need_arg(args, i, "--version")?.to_lowercase());
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(err(format!("未知参数: {other}\n{PURE_DB_USAGE}")));
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    if positional.len() != 2 {
        return Err(err("restore 需要 <库名> <输出明文.db>"));
    }
    let out = abs_path(&out.ok_or_else(|| err("restore 需要 --out <备份目录>"))?)?;
    let manifest = load_manifest(&out)?;
    let (name, rec) = resolve_entry(&manifest, &positional[0])?;
    let record = if let Some(prefix) = &version {
        if prefix.is_empty() {
            return Err(err("--version 不能为空"));
        }
        let mut found: Vec<&VersionRecord> = rec
            .history
            .iter()
            .filter(|v| v.sha256.starts_with(prefix))
            .collect();
        match found.len() {
            0 => return Err(err(format!("{name} 没有 SHA-256 以 {prefix} 开头的版本"))),
            1 => found.remove(0),
            _ => {
                return Err(err(format!(
                    "{name} 有多个版本匹配前缀 {prefix}，请写更长的前缀"
                )))
            }
        }
    } else {
        rec.latest
            .as_ref()
            .ok_or_else(|| err(format!("{name} 还没有成功归档的版本")))?
    };
    let object = out.join("objects").join(format!("{}.db", record.sha256));
    if !object.is_file() {
        return Err(err(format!("归档对象不存在: {}", object.display())));
    }
    let dst = abs_path(Path::new(&positional[1]))?;
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(err(format!("输出文件已存在，拒绝覆盖: {}", dst.display())));
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| err(format!("创建输出目录失败: {e}")))?;
    }
    let tmp = dst.with_file_name(format!(
        ".restore-{}-{}-{}.tmp",
        std::process::id(),
        RESTORE_TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    // 只对「本次实际写进 tmp 的字节」核对哈希与大小，消除先验哈希再复制的 TOCTOU 窗口。
    let (actual, actual_size) = match copy_and_hash(&object, &tmp) {
        Ok(pair) => pair,
        Err(e) => return Err(err(format!("复制归档对象失败: {e}"))),
    };
    if actual != record.sha256 || actual_size != record.size {
        let _ = fs::remove_file(&tmp);
        return Err(err(format!(
            "归档对象校验失败: {} 的实际 SHA-256 为 {actual}，清单记录为 {}（本次写入 {actual_size} 字节，记录 {} 字节）",
            object.display(),
            record.sha256,
            record.size
        )));
    }
    if let Err(e) = restrict_private_file(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = replace_existing(&tmp, &dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err(format!("发布还原文件 {} 失败: {e}", dst.display())));
    }
    println!(
        "已还原 {name} -> {}（{}，SHA-256 {}）",
        dst.display(),
        human_bytes(record.size),
        record.sha256
    );
    Ok(())
}

fn copy_and_hash(src: &Path, tmp: &Path) -> io::Result<(String, u64)> {
    let mut reader = File::open(src)?;
    // create_new 不覆盖已有文件也不跟随同名链接；唯一文件名由调用方用 pid+序号+纳秒生成。
    let mut writer = OpenOptions::new().write(true).create_new(true).open(tmp)?;
    let write_result = (|| -> io::Result<(String, u64)> {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 128 * 1024];
        let mut size = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        writer.flush()?;
        writer.sync_all()?;
        Ok((hex(&hasher.finalize()), size))
    })();
    drop(writer);
    match write_result {
        Ok(pair) => Ok(pair),
        Err(e) => {
            // 只有本次成功 create_new 打开后才走到这里，清理本次临时文件不会误删他人文件。
            let _ = fs::remove_file(tmp);
            Err(e)
        }
    }
}

pub fn media(args: &[String]) -> Result<(), RepoCliError> {
    let mut out: Option<PathBuf> = None;
    let mut account_dir: Option<PathBuf> = None;
    let mut media_opts = wxlink_vault::repository::MediaBackupOptions::default();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--account-dir" => {
                account_dir = Some(PathBuf::from(need_arg(args, i, "--account-dir")?));
                i += 2;
            }
            "--only-dir" => {
                media_opts.roots = need_arg(args, i, "--only-dir")?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                i += 2;
            }
            "--max-mib" => {
                let raw = need_arg(args, i, "--max-mib")?;
                let mib: u64 = raw
                    .parse()
                    .map_err(|_| err(format!("--max-mib 需要非负整数（0=不限）：{raw}")))?;
                media_opts.max_file_bytes = mib.saturating_mul(1024 * 1024);
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(err(format!("未知参数: {other}\n{PURE_DB_USAGE}"))),
        }
    }
    let out = out.ok_or_else(|| err("media 需要 --out <备份目录>"))?;
    let account_dir = account_dir.ok_or_else(|| {
        err("media 需要显式指定 --account-dir <微信账号目录>（含 msg/attach 等子目录，纯文件复制不读进程内存）")
    })?;
    ensure_private_repo_dir(&out)?;
    ensure_private_repo_dir(&out.join("objects"))?;
    ensure_private_repo_dir(&out.join("media"))?;
    let rep = wxlink_vault::repository::backup_media(&out, &account_dir, &media_opts, &mut |_| {})
        .map_err(|e| err(e.to_string()))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rep).map_err(|e| err(e.to_string()))?
        );
    } else {
        println!(
            "附件媒体备份完成：扫描 {} 个（新入库 {}，未变 {}，超限跳过 {}），非普通文件/链接跳过 {}，缺失源目录 {}，失败 {}",
            rep.scanned,
            rep.stored,
            rep.unchanged,
            rep.oversize,
            rep.skipped_special,
            rep.missing_source_dirs,
            rep.errors
        );
        println!(
            "本次新增对象物理字节 {}（{}），仓库：{}",
            rep.bytes_added,
            human_bytes(rep.bytes_added),
            rep.repo
        );
        for w in &rep.warnings {
            eprintln!("  ! {w}");
        }
    }
    if rep.errors > 0 {
        return Err(err(format!(
            "附件媒体备份有 {} 个文件失败；已成功的对象已保留，可直接重跑（未变项会自动跳过）",
            rep.errors
        )));
    }
    Ok(())
}

pub fn restore_media(args: &[String]) -> Result<(), RepoCliError> {
    let mut out: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--version" => {
                version = Some(need_arg(args, i, "--version")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(err(format!("未知参数: {other}\n{PURE_DB_USAGE}")));
            }
            other => {
                pos.push(other.to_string());
                i += 1;
            }
        }
    }
    let out = out.ok_or_else(|| err("restore-media 需要 --out"))?;
    if pos.len() != 2 {
        return Err(err("restore-media 需要 <路径或SHA前缀> <输出文件>"));
    }
    let n = wxlink_vault::repository::restore_media(
        &out,
        &pos[0],
        version.as_deref(),
        Path::new(&pos[1]),
    )
    .map_err(|e| err(e.to_string()))?;
    if json {
        println!("{}", serde_json::json!({"out": pos[1], "bytes": n}));
    } else {
        println!("已还原媒体文件：{}（{} 字节，SHA-256 已校验）", pos[1], n);
    }
    Ok(())
}

pub fn prune(args: &[String]) -> Result<(), RepoCliError> {
    let mut out: Option<PathBuf> = None;
    let mut opts = wxlink_vault::repository::PruneOptions::default();
    let mut apply = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--keep-db-versions" | "--keep-media-versions" | "--min-age-hours" => {
                let flag = args[i].as_str();
                let raw = need_arg(args, i, flag)?;
                let n: u64 = raw
                    .parse()
                    .map_err(|_| err(format!("{flag} 需要非负整数: {raw}")))?;
                match flag {
                    "--keep-db-versions" => {
                        opts.keep_db_versions = usize::try_from(n).map_err(|_| err("数值过大"))?
                    }
                    "--keep-media-versions" => {
                        opts.keep_media_versions =
                            usize::try_from(n).map_err(|_| err("数值过大"))?
                    }
                    _ => opts.min_object_age_hours = n,
                }
                i += 2;
            }
            "--apply" => {
                apply = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(err(format!("未知参数: {other}\n{PURE_DB_USAGE}"))),
        }
    }
    let out = out.ok_or_else(|| err("prune 需要 --out <备份目录>"))?;
    let rep = wxlink_vault::repository::prune_repository(&out, &opts, apply)
        .map_err(|e| err(e.to_string()))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rep).map_err(|e| err(e.to_string()))?
        );
        return Ok(());
    }
    if !rep.applied {
        println!("备份清理预览（未改动任何清单或文件）：");
        println!(
            "  保留策略：数据库每库最近 {} 个版本，媒体每路径最近 {} 个版本，新对象年龄保护 {} 小时",
            rep.keep_db_versions, rep.keep_media_versions, rep.min_object_age_hours
        );
        println!(
            "  将从清单移除历史条目 {} 条；待删未被引用对象文件 {} 个，预计释放 {}（{} 字节）",
            rep.history_entries_to_remove,
            rep.object_files_to_delete,
            human_bytes(rep.candidate_bytes),
            rep.candidate_bytes
        );
        for item in rep.items.iter().take(30) {
            println!(
                "    待删 {}  ·  {}  ·  {}",
                item.object_path,
                human_bytes(item.size),
                item.reason
            );
        }
        if rep.items.len() > 30 {
            println!(
                "    … 其余 {} 个文件（加 --json 查看完整清单）",
                rep.items.len() - 30
            );
        }
        println!(
            "  已跳过非对象命名文件/链接 {} 个（永不删除）。确认以上清单后加 --apply 执行。",
            rep.skipped_unmanaged_files
        );
    } else {
        println!(
            "备份清理完成：清单移除历史条目 {} 条，实际删除未引用对象文件 {} 个，释放 {}（{} 字节）",
            rep.history_entries_to_remove,
            rep.object_files_deleted,
            human_bytes(rep.bytes_freed),
            rep.bytes_freed
        );
        for w in &rep.warnings {
            eprintln!("  ! {w}");
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct PackArgs {
    repo: PathBuf,
    out: PathBuf,
    password: Option<String>,
    json: bool,
}

fn parse_pack_args(args: &[String]) -> Result<PackArgs, RepoCliError> {
    let mut repo: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut password: Option<String> = None;
    let mut json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => {
                repo = Some(PathBuf::from(need_arg(args, i, "--repo")?));
                i += 2;
            }
            "--out" | "-o" => {
                out = Some(PathBuf::from(need_arg(args, i, "--out")?));
                i += 2;
            }
            "--password" => {
                password = Some(need_arg(args, i, "--password")?.to_string());
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => return Err(err(format!("pack 未知参数: {other}\n{PURE_DB_USAGE}"))),
        }
    }
    let repo = repo.ok_or_else(|| err(format!("pack 需要 --repo <备份目录>\n{PURE_DB_USAGE}")))?;
    let out = out.ok_or_else(|| {
        err(format!(
            "pack 需要 --out <加密包.wxarc 文件>\n{PURE_DB_USAGE}"
        ))
    })?;
    Ok(PackArgs {
        repo,
        out,
        password,
        json,
    })
}

/// 把已存在的备份仓库目录整体加密打包为 `.wxarc`，默认保留原明文目录不删除。
/// 纯文件加密操作，不读微信内存、不依赖 `wxlink-core`，完整版与纯离线版共用。
pub fn pack_repo(args: &[String]) -> Result<(), RepoCliError> {
    let parsed = parse_pack_args(args)?;
    let repo_abs =
        std::path::absolute(&parsed.repo).map_err(|e| err(format!("解析 --repo 路径失败: {e}")))?;
    let out_abs =
        std::path::absolute(&parsed.out).map_err(|e| err(format!("解析 --out 路径失败: {e}")))?;
    let meta = fs::symlink_metadata(&repo_abs)
        .map_err(|e| err(format!("备份仓库目录不可读（{}）：{e}", repo_abs.display())))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(err(format!(
            "--repo 必须是普通目录（不能是文件或符号链接）：{}",
            repo_abs.display()
        )));
    }
    if out_abs.starts_with(&repo_abs) {
        return Err(err(format!(
            "--out 不能放在被加密的仓库目录内部，避免把输出包打包进自身：{}",
            out_abs.display()
        )));
    }
    // 打包全程持有仓库单实例锁，避免与并发 run/media 边写边读导致归档内容撕裂；
    // 锁文件由本次 acquire 创建，落包时排除它，解包出的新仓库才不会带着新 mtime 锁文件被拒绝运行。
    let _lock =
        wxlink_vault::repository::RepoLock::acquire(&repo_abs).map_err(|e| err(e.to_string()))?;
    let password =
        crate::archive::resolve_password(parsed.password).map_err(|e| err(e.to_string()))?;
    let rep = wxlink_archive::backup::pack_encrypted_dir_excluding(
        &repo_abs,
        &out_abs,
        &password,
        &[".staging", ".run.lock"],
    )
    .map_err(|e| err(e.to_string()))?;
    restrict_private_file(&out_abs)?;
    if parsed.json {
        let v = serde_json::json!({
            "ok": true,
            "repo": repo_abs.display().to_string(),
            "out": out_abs.display().to_string(),
            "files": rep.files,
            "chunks": rep.chunks,
            "plain_bytes": rep.plain_bytes,
            "archive_bytes": rep.archive_bytes,
            "plaintext_source_kept": true,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| err(e.to_string()))?
        );
    } else {
        println!(
            "备份仓库已加密打包：{} 个文件，{} -> {}（{} 个数据块）",
            rep.files,
            human_bytes(rep.plain_bytes),
            human_bytes(rep.archive_bytes),
            rep.chunks
        );
        println!("加密包: {}（已设为当前用户私有权限）", out_abs.display());
        println!(
            "原明文仓库保留未删：{}（请自行妥善保管或确认加密包可解后手动清理）",
            repo_abs.display()
        );
    }
    Ok(())
}

/// 供纯离线 main 与完整版 `cmd_dbbackup` 共同调用的统一入口。
pub fn cmd_dbbackup_pure(args: &[String]) -> Result<(), RepoCliError> {
    let Some(action) = args.first().map(String::as_str) else {
        println!("{PURE_DB_USAGE}");
        return Ok(());
    };
    if matches!(action, "-h" | "--help" | "help")
        || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("{PURE_DB_USAGE}");
        return Ok(());
    }
    match action {
        "status" => status(&args[1..]),
        "restore" => restore(&args[1..]),
        "media" => media(&args[1..]),
        "restore-media" => restore_media(&args[1..]),
        "prune" => prune(&args[1..]),
        "pack" => pack_repo(&args[1..]),
        "run" | "schedule" => Err(err(format!(
            "`dbbackup {action}` 只在完整版提供；当前为纯离线模式。纯离线可用：media / status / restore / restore-media / prune / pack。"
        ))),
        other => Err(err(format!("未知 dbbackup 子命令: {other}\n{PURE_DB_USAGE}"))),
    }
}

#[cfg(test)]
mod pack_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TDir(PathBuf);
    impl TDir {
        fn new(tag: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p = std::env::temp_dir()
                .join(format!("wxlink-dbpack-{tag}-{}-{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn pack_args_reject_missing_repo_out_and_unknown_flags() {
        assert!(parse_pack_args(&[s("--out"), s("a.wxarc"), s("--password"), s("pw")]).is_err());
        assert!(parse_pack_args(&[s("--repo"), s("r"), s("--password"), s("pw")]).is_err());
        assert!(parse_pack_args(&[s("--repo"), s("r"), s("--out")]).is_err());
        assert!(parse_pack_args(&[s("--bogus")]).is_err());
        let ok = parse_pack_args(&[
            s("--repo"),
            s("r"),
            s("--out"),
            s("a.wxarc"),
            s("--password"),
            s("pw"),
        ])
        .unwrap();
        assert_eq!(ok.repo, PathBuf::from("r"));
        assert_eq!(ok.password.as_deref(), Some("pw"));
        assert!(!ok.json);
    }

    #[test]
    fn pack_repo_produces_private_decryptable_wxarc_and_keeps_plain_repo() {
        let tmp = TDir::new("e2e");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(repo.join("objects")).unwrap();
        fs::write(repo.join("manifest.json"), br#"{"schema_version":1}"#).unwrap();
        fs::write(
            repo.join("objects").join("abc.db"),
            b"decrypted sqlite payload bytes",
        )
        .unwrap();
        let out = tmp.0.join("backup.wxarc");
        let out_str = out.to_str().unwrap().to_string();
        let repo_str = repo.to_str().unwrap().to_string();

        cmd_dbbackup_pure(&[
            s("pack"),
            s("--repo"),
            repo_str.clone(),
            s("--out"),
            out_str.clone(),
            s("--password"),
            s("pack-test-pw-123"),
            s("--json"),
        ])
        .expect("pack 子命令应成功");

        assert!(out.is_file(), ".wxarc 加密包应已生成");
        assert!(
            repo.join("objects/abc.db").is_file(),
            "原明文仓库对象不得被删除"
        );

        // 输出不能放在仓库目录内部
        let inner_out = repo.join("inside.wxarc").to_str().unwrap().to_string();
        let err = cmd_dbbackup_pure(&[
            s("pack"),
            s("--repo"),
            repo_str,
            s("--out"),
            inner_out,
            s("--password"),
            s("pack-test-pw-123"),
        ])
        .unwrap_err();
        assert!(
            err.to_string().contains("内部"),
            "自包含路径报错应解释原因: {err}"
        );

        // 用正确口令解包后能还原原字节；错误口令解不开
        let unpack_dir = tmp.0.join("unpacked");
        wxlink_archive::backup::unpack_encrypted_archive(&out, &unpack_dir, "pack-test-pw-123")
            .expect("正确口令应能解包 .wxarc");
        assert_eq!(
            fs::read(unpack_dir.join("objects/abc.db")).unwrap(),
            b"decrypted sqlite payload bytes"
        );
        assert!(
            wxlink_archive::backup::unpack_encrypted_archive(
                &out,
                &tmp.0.join("wrong-pw"),
                "wrong-password"
            )
            .is_err(),
            "错误口令绝不能解开"
        );
    }

    #[test]
    fn pack_repo_excludes_lock_and_staging_and_rejects_busy_repo() {
        let tmp = TDir::new("lock-exclude");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(repo.join("objects")).unwrap();
        fs::create_dir_all(repo.join(".staging")).unwrap();
        fs::write(repo.join("manifest.json"), br#"{"schema_version":1}"#).unwrap();
        fs::write(repo.join("objects").join("abc"), b"object-abc-bytes").unwrap();
        fs::write(repo.join(".staging").join("plain.db"), b"partial").unwrap();

        // 预放一个过期残留的 .run.lock（mtime 超过 6 小时阈值），pack_repo 应接管并在返回时清理。
        {
            let mut f = File::create(repo.join(".run.lock")).unwrap();
            f.write_all(b"stale pid").unwrap();
            let old = SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(7 * 3600))
                .unwrap_or(SystemTime::now());
            f.set_times(fs::FileTimes::new().set_modified(old)).unwrap();
        }

        let out = tmp.0.join("packed.wxarc");
        let repo_str = repo.to_str().unwrap().to_string();
        let out_str = out.to_str().unwrap().to_string();
        pack_repo(&[
            s("--repo"),
            repo_str.clone(),
            s("--out"),
            out_str,
            s("--password"),
            s("pack-pw-123"),
        ])
        .expect("残留过期锁不应阻碍 pack_repo");
        assert!(out.is_file());
        assert!(
            !repo.join(".run.lock").exists(),
            "pack_repo 返回后自身 RepoLock 必须已释放并删除 .run.lock"
        );

        // ① 解包结果无 .run.lock、无 .staging，有 manifest.json 与 objects/abc
        let unpack_dir = tmp.0.join("unpacked");
        wxlink_archive::backup::unpack_encrypted_archive(&out, &unpack_dir, "pack-pw-123")
            .expect("解包应成功");
        assert!(!unpack_dir.join(".run.lock").exists(), "不得解出 .run.lock");
        assert!(!unpack_dir.join(".staging").exists(), "不得解出 .staging");
        assert!(unpack_dir.join("manifest.json").is_file());
        assert_eq!(
            fs::read(unpack_dir.join("objects/abc")).unwrap(),
            b"object-abc-bytes"
        );

        // ② 对新解出的仓库立即 RepoLock::acquire 当场成功（无 6 小时残留锁误判）
        let lock_on_unpacked = wxlink_vault::repository::RepoLock::acquire(&unpack_dir)
            .expect("新解出的仓库不应带残留 .run.lock");
        drop(lock_on_unpacked);

        // ④ 不带排除的 pack_encrypted_dir 行为不变：不过滤 .run.lock 与 .staging
        fs::write(repo.join(".run.lock"), b"manual-lock").unwrap();
        let raw_all = tmp.0.join("raw_all.wxarc");
        wxlink_archive::backup::pack_encrypted_dir(&repo, &raw_all, "pack-pw-123").unwrap();
        let unpack_all = tmp.0.join("unpacked_all");
        wxlink_archive::backup::unpack_encrypted_archive(&raw_all, &unpack_all, "pack-pw-123")
            .unwrap();
        assert!(unpack_all.join(".run.lock").is_file());
        assert!(unpack_all.join(".staging/plain.db").is_file());
        fs::remove_file(repo.join(".run.lock")).unwrap();

        // ③ 外部持 RepoLock 时调 pack_repo 立即 Err 且不产生 .wxarc
        let busy_out = tmp.0.join("busy.wxarc");
        {
            let _held = wxlink_vault::repository::RepoLock::acquire(&repo).unwrap();
            let err = pack_repo(&[
                s("--repo"),
                repo_str,
                s("--out"),
                s(busy_out.to_str().unwrap()),
                s("--password"),
                s("pack-pw-123"),
            ])
            .expect_err("外部持锁时 pack_repo 必须立即报错");
            assert!(
                err.to_string().contains("正在被另一个 dbbackup 进程使用"),
                "应返回锁占用错误: {err}"
            );
        }
        assert!(!busy_out.exists(), "仓库忙时绝不能产生 .wxarc 输出文件");
    }

    #[test]
    fn restore_hashes_written_bytes_and_cleans_tmp_on_tamper() {
        let tmp = TDir::new("restore-hash");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(repo.join("objects")).unwrap();
        let payload = b"sqlite restore payload bytes 0123456789".to_vec();
        let sha = hex(&Sha256::digest(&payload));
        let obj_path = repo.join("objects").join(format!("{sha}.db"));
        fs::write(&obj_path, &payload).unwrap();

        let mut manifest = Manifest::default();
        manifest.databases.insert(
            "message_0.db".into(),
            DatabaseRecord {
                name: "message_0.db".into(),
                last_status: "stored".into(),
                latest: Some(VersionRecord {
                    sha256: sha,
                    size: payload.len() as u64,
                    pages: 1,
                    wal_frames: 0,
                    check: "ok".into(),
                    stored_at: "2026-01-01 00:00:00".into(),
                    tables: Some(1),
                }),
                ..DatabaseRecord::default()
            },
        );
        fs::write(
            repo.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let repo_arg = repo.to_str().unwrap().to_string();
        let ok_dst = tmp.0.join("ok.db");
        restore(&[
            s("--out"),
            repo_arg.clone(),
            s("message_0.db"),
            s(ok_dst.to_str().unwrap()),
        ])
        .expect("正常 restore 应成功");
        assert_eq!(fs::read(&ok_dst).unwrap(), payload);

        // 篡改对象内容但保持大小不变
        let mut tampered = payload.clone();
        tampered[0] ^= 0xFF;
        fs::write(&obj_path, &tampered).unwrap();

        // 已存在目标文件：拒绝且原字节不变
        let keep_dst = tmp.0.join("keep.db");
        fs::write(&keep_dst, b"pre-existing target").unwrap();
        let err_keep = restore(&[
            s("--out"),
            repo_arg.clone(),
            s("message_0.db"),
            s(keep_dst.to_str().unwrap()),
        ])
        .unwrap_err();
        assert_eq!(fs::read(&keep_dst).unwrap(), b"pre-existing target");
        assert!(err_keep.to_string().contains("拒绝覆盖"));

        // 新目标文件：报哈希校验失败、不落盘目标文件
        let new_dst = tmp.0.join("should_not_exist.db");
        let err_new = restore(&[
            s("--out"),
            repo_arg,
            s("message_0.db"),
            s(new_dst.to_str().unwrap()),
        ])
        .unwrap_err();
        assert!(
            err_new.to_string().contains("归档对象校验失败"),
            "篡改对象应报校验失败: {err_new}"
        );
        assert!(!new_dst.exists());

        let tmp_leftovers: Vec<_> = fs::read_dir(&tmp.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".restore-"))
            .collect();
        assert!(
            tmp_leftovers.is_empty(),
            "不得残留 .restore-* 临时文件: {tmp_leftovers:?}"
        );
    }
}
