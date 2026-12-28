//! 路径诊断、备份/档案库只读检查与完整版共用报告格式。
//!
//! 本模块只依赖文件元数据、JSON 和只读 SQLite，不初始化业务状态，离线 CLI 也能用。
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use wxlink_common::diagnostics::{Level, Report};

pub const DOCTOR_USAGE: &str = "用法:
  wxlink doctor [--json] [--vault <备份仓库>] [--catalog <catalog.sqlite>]
  wxlink doctor --paths-only [--config <文件> | --use-runtime | --data-dir <目录> | --legacy-paths] [--vault <备份仓库>] [--catalog <catalog.sqlite>] [--json]

默认只读检查整条链路；--paths-only 不探测微信进程，只核对目录和离线数据。
--vault 检查 dbbackup 清单和对象引用；--catalog 只读检查档案库与附件落盘。
报告默认只含检查结果、路径和数量，不读取或输出消息正文与密钥。";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DoctorArgs {
    pub help: bool,
    pub paths_only: bool,
    pub vault: Option<PathBuf>,
    pub catalog: Option<PathBuf>,
    /// 只把运行目录选择参数交给 `startup_config`/`paths`，避免诊断专用参数混进去。
    pub runtime_args: Vec<String>,
}

pub fn parse_doctor_args(args: &[String]) -> Result<DoctorArgs, String> {
    let mut parsed = DoctorArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                parsed.help = true;
                return Ok(parsed);
            }
            "--json" => i += 1,
            "--paths-only" => {
                parsed.paths_only = true;
                i += 1;
            }
            "--use-runtime" | "--legacy-paths" => {
                parsed.runtime_args.push(args[i].clone());
                i += 1;
            }
            flag @ ("--config" | "--data-dir" | "--vault" | "--catalog") => {
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"));
                let Some(value) = value else {
                    return Err(format!("{flag} 缺少路径"));
                };
                match flag {
                    "--vault" => parsed.vault = Some(PathBuf::from(value)),
                    "--catalog" => parsed.catalog = Some(PathBuf::from(value)),
                    _ => parsed
                        .runtime_args
                        .extend([flag.to_string(), value.clone()]),
                }
                i += 2;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(parsed)
}

pub fn paths(args: &[String], data_checks_only: bool) -> Result<Report, String> {
    // 诊断必须保持纯只读：不调用会初始化目录的 select_config/activate，也不改全局 OnceLock。
    // 只指定 --vault/--catalog 而未指定运行目录参数时，不因默认运行目录未初始化而判失败。
    let plan = wxlink_paths::plan_for_args(args)?;
    if plan.runtime_root.is_some() && !data_checks_only {
        wxlink_paths::check_runtime(&plan.data_root)?;
    }
    let mut report = Report::default();
    let config = &plan.config;
    let path = config.display().to_string();
    if config.is_file() {
        report.ok("paths.config", "配置文件", path);
    } else if data_checks_only {
        report.optional_file("paths.config", "配置文件", config);
    } else {
        report.fail(
            "paths.config",
            "配置文件",
            path,
            "请检查 --config；运行目录可用 wxlink init 生成初始配置",
        );
    }
    let pipe = std::env::var("WXLINK_TEST_PIPE").ok();
    for (id, title, path) in [
        (
            "paths.drafts",
            "草稿",
            plan.state_path("drafts", pipe.as_deref()),
        ),
        (
            "paths.mood",
            "心情状态",
            plan.state_path("state", pipe.as_deref()),
        ),
        ("paths.runtime", "运行开关", plan.bot_runtime_path()),
        ("paths.tables", "表清单缓存", plan.table_cache_path()),
        ("paths.rate_config", "限流配置", plan.rate_limit_path()),
        (
            "paths.rate_state",
            "共享限流计数",
            wxlink_paths::rate_state_file(),
        ),
        ("paths.quota", "共享配额计数", wxlink_paths::quota_file()),
    ] {
        report.optional_file(id, title, &path);
    }
    report.optional_file("paths.catalog", "默认档案库", &plan.catalog_db());
    Ok(report)
}

/// `doctor --vault` 的只读体检结果。只统计状态与对象元数据，不携带 `last_error`、
/// 源库绝对路径或任何消息内容。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VaultDiagnosis {
    pub empty: bool,
    pub updated_at: String,
    pub databases: usize,
    pub versions: usize,
    pub ok_versions: usize,
    pub fts_tokenizer_missing: usize,
    pub unknown_checks: usize,
    pub no_key: usize,
    pub errors: usize,
    pub referenced_objects: usize,
    pub missing_objects: usize,
    pub mismatched_objects: usize,
    pub invalid_references: usize,
    pub object_files: usize,
    pub object_bytes: u64,
    #[serde(default)]
    pub media_present: bool,
    #[serde(default)]
    pub media_files_tracked: usize,
    #[serde(default)]
    pub media_versions: usize,
    #[serde(default)]
    pub media_referenced_objects: usize,
    #[serde(default)]
    pub media_missing_objects: usize,
    #[serde(default)]
    pub media_mismatched_objects: usize,
    #[serde(default)]
    pub media_invalid_references: usize,
    #[serde(default)]
    pub media_object_files: usize,
    #[serde(default)]
    pub media_object_bytes: u64,
    #[serde(default)]
    pub media_oversize_records: usize,
    #[serde(default)]
    pub media_error_records: usize,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 只读检查备份清单与引用对象是否存在、大小是否一致；不重算对象哈希。
pub fn diagnose_vault(out: &Path) -> Result<VaultDiagnosis, String> {
    let media = wxlink_vault::repository::media_vault_stats(out)
        .map_err(|e| format!("读取媒体备份统计失败: {e}"))?;
    let path = out.join("manifest.json");
    if !path.is_file() {
        if !media.present {
            return Err(format!("读取备份清单 {} 失败：文件不存在", path.display()));
        }
        return Ok(VaultDiagnosis {
            empty: false,
            media_present: true,
            media_files_tracked: media.files_tracked,
            media_versions: media.versions,
            media_referenced_objects: media.referenced_objects,
            media_missing_objects: media.missing_objects,
            media_mismatched_objects: media.mismatched_objects,
            media_invalid_references: media.invalid_references,
            media_object_files: media.object_files,
            media_object_bytes: media.object_bytes,
            media_oversize_records: media.oversize_records,
            media_error_records: media.error_records,
            ..Default::default()
        });
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取备份清单 {} 失败: {e}", path.display()))?;
    let manifest: Value = serde_json::from_str(&text)
        .map_err(|e| format!("备份清单 {} 损坏: {e}", path.display()))?;
    let schema_version = manifest
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if schema_version != 1 {
        return Err(format!(
            "不支持的备份清单版本 {schema_version}（当前支持 1）"
        ));
    }
    let databases = manifest
        .get("databases")
        .and_then(Value::as_object)
        .ok_or_else(|| "备份清单缺少 databases 对象".to_string())?;
    let updated_at = manifest
        .get("updated_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut d = VaultDiagnosis {
        empty: updated_at.is_empty() && databases.is_empty(),
        updated_at,
        databases: databases.len(),
        ..Default::default()
    };
    let mut objects: BTreeMap<String, u64> = BTreeMap::new();
    for rec in databases.values() {
        match rec.get("last_status").and_then(Value::as_str).unwrap_or("") {
            "no_key" => d.no_key += 1,
            "error" => d.errors += 1,
            _ => {}
        }
        let history = rec
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let versions: Vec<&Value> = if history.is_empty() {
            rec.get("latest").into_iter().collect()
        } else {
            history.iter().collect()
        };
        for v in versions {
            d.versions += 1;
            match v.get("check").and_then(Value::as_str).unwrap_or("") {
                "ok" => d.ok_versions += 1,
                "fts_tokenizer_missing" => d.fts_tokenizer_missing += 1,
                _ => d.unknown_checks += 1,
            }
            let sha = v.get("sha256").and_then(Value::as_str).unwrap_or("");
            if is_sha256_hex(sha) {
                objects
                    .entry(sha.to_string())
                    .or_insert(v.get("size").and_then(Value::as_u64).unwrap_or(0));
            } else {
                d.invalid_references += 1;
            }
        }
    }
    if let Ok(rd) = fs::read_dir(out.join("objects")) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    d.object_files += 1;
                    d.object_bytes = d.object_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    d.referenced_objects = objects.len();
    for (sha, size) in &objects {
        let path = out.join("objects").join(format!("{sha}.db"));
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() == *size => {}
            Ok(meta) if meta.is_file() => d.mismatched_objects += 1,
            _ => d.missing_objects += 1,
        }
    }
    d.media_present = media.present;
    d.media_files_tracked = media.files_tracked;
    d.media_versions = media.versions;
    d.media_referenced_objects = media.referenced_objects;
    d.media_missing_objects = media.missing_objects;
    d.media_mismatched_objects = media.mismatched_objects;
    d.media_invalid_references = media.invalid_references;
    d.media_object_files = media.object_files;
    d.media_object_bytes = media.object_bytes;
    d.media_oversize_records = media.oversize_records;
    d.media_error_records = media.error_records;
    Ok(d)
}

pub fn check_vault(r: &mut Report, raw: &Path) {
    let out = std::path::absolute(raw).unwrap_or_else(|_| raw.to_path_buf());
    if !out.is_dir() {
        r.fail(
            "vault.path",
            "备份仓库",
            format!("目录不存在: {}", out.display()),
            "先运行 `wxlink dbbackup run --out <备份目录>`，或核对 --vault 路径",
        );
        return;
    }
    if !out.join("manifest.json").is_file() && !out.join("media-manifest.json").is_file() {
        r.warn(
            "vault.manifest",
            "备份仓库",
            format!("尚无备份清单: {}", out.display()),
            "还没有快照属正常；首次运行 `wxlink dbbackup run` 或 `wxlink dbbackup media`（--out <备份目录>）",
        );
        return;
    }
    let d = match diagnose_vault(&out) {
        Ok(d) => d,
        Err(e) => {
            r.fail(
                "vault.manifest",
                "备份仓库",
                format!("清单无法读取: {e}"),
                "确认 manifest.json / media-manifest.json 完整且版本受支持；不要手工改清单或删除对象",
            );
            return;
        }
    };

    if !out.join("manifest.json").is_file() {
        r.warn(
            "vault.manifest",
            "备份仓库",
            "尚无数据库备份清单（当前仅有附件媒体备份）",
            format!(
                "需要数据库快照时运行 `wxlink dbbackup run --out {}`",
                out.display()
            ),
        );
    } else if d.empty {
        r.warn(
            "vault.manifest",
            "备份仓库",
            format!("备份清单为空（还没有数据库快照）: {}", out.display()),
            "运行 `wxlink dbbackup run --out <备份目录>` 生成首份快照",
        );
    } else {
        let level = if d.errors > 0 {
            Level::Fail
        } else if d.no_key > 0 || d.fts_tokenizer_missing > 0 || d.unknown_checks > 0 {
            Level::Warn
        } else {
            Level::Ok
        };
        let hint = if d.errors > 0 {
            Some(format!(
                "最近有 {} 个库备份报错；运行 `wxlink dbbackup status --out {}` 查看失败原因并重试",
                d.errors,
                out.display()
            ))
        } else if d.no_key > 0 {
            Some(
                "部分库当前未被微信打开，内存里没有密钥；保持微信运行并打开对应功能后再备份".into(),
            )
        } else if d.fts_tokenizer_missing > 0 {
            Some(
                "FTS 索引库已解密归档，但标准 SQLite 缺少微信分词器，不能直接查询；原始对象仍可用"
                    .into(),
            )
        } else if d.unknown_checks > 0 {
            Some("有快照记录了未知的完整性检查结果，运行 `wxlink dbbackup restore` 抽检".into())
        } else {
            None
        };
        r.add(
            "vault.manifest",
            level,
            "备份仓库",
            format!(
                "{} 个数据库 / {} 个历史版本（正常 {}，FTS 缺分词器 {}，未知检查 {}）；无密钥 {}，错误 {}；更新于 {}",
                d.databases,
                d.versions,
                d.ok_versions,
                d.fts_tokenizer_missing,
                d.unknown_checks,
                d.no_key,
                d.errors,
                d.updated_at
            ),
            hint,
        );
        if d.invalid_references > 0 || d.missing_objects > 0 || d.mismatched_objects > 0 {
            r.fail(
                "vault.objects",
                "备份对象",
                format!(
                    "引用 {} 个对象：缺失 {}，大小不符 {}，哈希引用格式无效 {}（仅核对存在与大小，未重算 SHA-256）",
                    d.referenced_objects,
                    d.missing_objects,
                    d.mismatched_objects,
                    d.invalid_references
                ),
                "不要删除 objects；从其他副本恢复缺失或损坏对象，或在源库仍在时重新运行 `wxlink dbbackup run` 补采",
            );
        } else {
            r.ok(
                "vault.objects",
                "备份对象",
                format!(
                    "引用 {} 个对象均存在且大小一致（目录共 {} 个文件 / {} 字节；未重算 SHA-256）",
                    d.referenced_objects, d.object_files, d.object_bytes
                ),
            );
        }
    }

    if d.media_present {
        let detail = format!(
            "{} 个已归档路径 / {} 个媒体对象文件（{} 字节）；引用 {} 个对象：缺失 {}，大小不符 {}，超限跳过 {} 个路径，复制错误 {}（未重算 SHA-256）",
            d.media_files_tracked,
            d.media_object_files,
            d.media_object_bytes,
            d.media_referenced_objects,
            d.media_missing_objects,
            d.media_mismatched_objects,
            d.media_oversize_records,
            d.media_error_records
        );
        if d.media_missing_objects > 0
            || d.media_mismatched_objects > 0
            || d.media_invalid_references > 0
            || d.media_error_records > 0
        {
            r.fail(
                "vault.media",
                "媒体备份",
                detail,
                "媒体对象缺失/大小不符或最近复制有错误：先重跑 `wxlink dbbackup media --out <仓库> --account-dir <账号目录>` 补采；若源文件已被清理请从其它副本核对恢复",
            );
        } else if d.media_oversize_records > 0 {
            r.warn(
                "vault.media",
                "媒体备份",
                detail,
                "有文件超过单文件大小上限未复制；如需全部保全请调大 --max-mib（或设为 0 表示不限）后重跑 dbbackup media",
            );
        } else {
            r.ok("vault.media", "媒体备份", detail);
        }
    }
}

pub fn check_catalog(r: &mut Report, raw: &Path) {
    let path = std::path::absolute(raw).unwrap_or_else(|_| raw.to_path_buf());
    if !path.is_file() {
        r.fail(
            "catalog.path",
            "解析档案库",
            format!("档案库不存在: {}", path.display()),
            "核对 --catalog 路径；首次使用运行 `wxlink catalog init --db <catalog.sqlite>`",
        );
        return;
    }
    match wxlink_catalog::diagnose(&path) {
        Err(e) => r.fail(
            "catalog.open",
            "解析档案库",
            format!("无法只读检查: {e}"),
            "确认它是 WxLink 生成的 SQLite 档案库；文件损坏时先复制保留，再从原始快照重建 Catalog",
        ),
        Ok(d) => {
            r.ok(
                "catalog.schema",
                "解析档案库",
                format!(
                    "schema_version={}，来源 {} 个，会话 {} 个，消息 {} 条",
                    d.schema_version, d.sources, d.conversations, d.messages
                ),
            );
            if d.quick_check == "ok" {
                r.ok(
                    "catalog.integrity",
                    "档案库完整性",
                    format!(
                        "quick_check=ok；附件记录 {} 个 / {} 字节",
                        d.attachments, d.attachment_bytes
                    ),
                );
            } else {
                r.fail(
                    "catalog.integrity",
                    "档案库完整性",
                    format!("quick_check={}", d.quick_check),
                    "档案库可能损坏；先复制保留原文件，再从原始快照重建 Catalog",
                );
            }
            if d.missing_attachments > 0 || d.mismatched_attachments > 0 {
                r.fail(
                    "catalog.attachments",
                    "附件归档",
                    format!(
                        "登记 {} 个附件：缺失 {}，大小不符 {}（只核对本地文件）",
                        d.attachments, d.missing_attachments, d.mismatched_attachments
                    ),
                    "检查 Catalog 同级 attachments/ 是否被移动或清理；缺失文件需从原始快照重新 ingest",
                );
            } else {
                r.ok(
                    "catalog.attachments",
                    "附件归档",
                    format!(
                        "登记的 {} 个附件文件齐全且大小一致（{} 字节）",
                        d.attachments, d.attachment_bytes
                    ),
                );
            }
        }
    }
}

fn diagnose_keyring(path: &Path) -> Result<usize, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("读取密钥缓存 {} 失败: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("密钥缓存格式损坏: {e}"))?;
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(1);
    if version != 1 {
        return Err(format!("不支持的密钥缓存版本 {version}（当前支持 1）"));
    }
    let keys = value
        .get("keys")
        .and_then(Value::as_object)
        .ok_or_else(|| "密钥缓存格式损坏: 缺少 keys".to_string())?;
    for (salt, entry) in keys {
        if salt.len() != 32 || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("密钥缓存里有格式损坏的 salt 条目".into());
        }
        let key = entry.get("key_hex").and_then(Value::as_str).unwrap_or("");
        if !is_sha256_hex(key) {
            return Err("密钥缓存里有长度或格式损坏的 key 条目".into());
        }
    }
    Ok(keys.len())
}

pub fn check_keyring(r: &mut Report) {
    let path = std::env::temp_dir().join("wxlink-sqlcipher-keys.json");
    match fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => r.ok(
            "keyring.cache",
            "密钥缓存",
            "尚无多库密钥缓存（首次解密或备份时采集；位置 %TEMP%\\wxlink-sqlcipher-keys.json）",
        ),
        Err(e) => r.warn(
            "keyring.cache",
            "密钥缓存",
            format!("无法检查: {e}"),
            "核对 %TEMP% 访问权限；不影响源码与备份对象，只影响离线复用密钥",
        ),
        Ok(meta) if !meta.is_file() => r.warn(
            "keyring.cache",
            "密钥缓存",
            format!("缓存位置被非文件占用: {}", path.display()),
            "移走同名目录后重试；下次解密或备份会重新采集密钥",
        ),
        Ok(_) => match diagnose_keyring(&path) {
            Ok(n) => r.ok(
                "keyring.cache",
                "密钥缓存",
                format!("缓存 {n} 个库密钥（只读统计，不显示密钥）"),
            ),
            Err(e) => r.warn(
                "keyring.cache",
                "密钥缓存",
                format!("缓存不可用: {e}"),
                "删除损坏的缓存文件后，下次解密或备份会重新采集；不要把缓存内容贴到报告里",
            ),
        },
    }
}

pub fn print(args: &[String], result: Result<Report, String>) {
    let report = result.unwrap_or_else(|e| {
        let mut report = Report::default();
        report.fail(
            "paths.selection",
            "运行目录",
            e,
            "用 wxlink paths 核对目录和迁移结果",
        );
        report
    });
    if args.iter().any(|a| a == "--json") {
        println!("{:#}", report.to_json());
    } else {
        print!("{}", report.render_text());
    }
    if report.exit_code() != 0 {
        std::process::exit(report.exit_code());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "wxlink-diagnostics-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn doctor_arguments_help_and_unknown_flags() {
        let help = parse_doctor_args(&["--help".into(), "--bogus".into()]).unwrap();
        assert!(help.help);

        let parsed = parse_doctor_args(&[
            "--json".into(),
            "--paths-only".into(),
            "--data-dir".into(),
            "D:\\演示 数据".into(),
            "--vault".into(),
            "D:\\备份".into(),
            "--catalog".into(),
            "D:\\档案.sqlite".into(),
        ])
        .unwrap();
        assert!(parsed.paths_only);
        assert_eq!(parsed.vault.unwrap(), PathBuf::from("D:\\备份"));
        assert_eq!(parsed.catalog.unwrap(), PathBuf::from("D:\\档案.sqlite"));
        assert_eq!(
            parsed.runtime_args,
            vec!["--data-dir".to_string(), "D:\\演示 数据".to_string()]
        );

        assert!(parse_doctor_args(&["--unknown".into()]).is_err());
        assert!(parse_doctor_args(&["--catalog".into()]).is_err());
        assert!(parse_doctor_args(&["--vault".into(), "--json".into()]).is_err());
    }

    #[test]
    fn vault_diagnosis_counts_status_and_missing_objects_without_error_text() {
        let tmp = TempDir::new("vault");
        let out = tmp.0.join("repo");
        fs::create_dir_all(out.join("objects")).unwrap();
        let good = "a".repeat(64);
        let missing = "b".repeat(64);
        fs::write(out.join("objects").join(format!("{good}.db")), b"abc").unwrap();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "created_at": "2026-12-24",
            "updated_at": "2026-12-24",
            "databases": {
                "message/message_0.db": {
                    "name": "message/message_0.db",
                    "last_status": "stored",
                    "latest": {"sha256": missing, "size": 3, "check": "fts_tokenizer_missing"},
                    "history": [
                        {"sha256": good, "size": 3, "check": "ok"},
                        {"sha256": missing, "size": 3, "check": "fts_tokenizer_missing"}
                    ]
                },
                "biz/biz.db": {"name": "biz/biz.db", "last_status": "no_key"},
                "message/message_revoke.db": {
                    "name": "message/message_revoke.db",
                    "last_status": "error",
                    "last_error": "synthetic-private-error-marker"
                }
            }
        });
        fs::write(
            out.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let d = diagnose_vault(&out).unwrap();
        assert!(!d.empty);
        assert_eq!(d.databases, 3);
        assert_eq!(d.versions, 2);
        assert_eq!((d.ok_versions, d.fts_tokenizer_missing), (1, 1));
        assert_eq!((d.no_key, d.errors), (1, 1));
        assert_eq!(d.referenced_objects, 2);
        assert_eq!((d.missing_objects, d.mismatched_objects), (1, 0));
        assert_eq!((d.object_files, d.object_bytes), (1, 3));
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("synthetic-private-error-marker"), "{json}");

        fs::write(out.join("objects").join(format!("{missing}.db")), b"xy").unwrap();
        let d = diagnose_vault(&out).unwrap();
        assert_eq!((d.missing_objects, d.mismatched_objects), (0, 1));
    }

    #[test]
    fn keyring_diagnosis_counts_entries_without_echoing_secrets() {
        let tmp = TempDir::new("keyring");
        let path = tmp.0.join("keys.json");
        assert!(diagnose_keyring(&path).is_err());
        let salt = "aa".repeat(16);
        let entry = serde_json::json!({
            "key_hex": "11".repeat(32),
            "sample_db": "synthetic-secret-name.db"
        });
        let mut keys = serde_json::Map::new();
        keys.insert(salt, entry);
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({"version":1,"keys":keys})).unwrap(),
        )
        .unwrap();
        assert_eq!(diagnose_keyring(&path).unwrap(), 1);
        let valid_key = "11".repeat(32);
        let damaged = fs::read_to_string(&path).unwrap().replace(&valid_key, "zz");
        fs::write(&path, damaged).unwrap();
        let err = diagnose_keyring(&path).unwrap_err();
        assert!(!err.contains("synthetic-secret-name.db"), "{err}");
    }
}
