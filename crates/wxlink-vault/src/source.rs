//! 定位 `dbbackup` 仓库或已解密目录里的一个逻辑库。
//!
//! 备份清单保留每个库的历史对象；上层默认只消费 `latest.sha256` 指向的明文
//! SQLite。这里只检查对象存在性，不重新计算哈希、不解密，也不写清单。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Result, VaultError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultMode {
    Backup,
    Snapshot,
}

#[derive(Debug, Clone)]
struct DbEntry {
    path: Option<PathBuf>,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultDatabase {
    pub name: String,
    pub size: u64,
    pub available: bool,
}

#[derive(Debug, Clone)]
pub struct Vault {
    root: PathBuf,
    mode: VaultMode,
    dbs: BTreeMap<String, DbEntry>,
}

impl Vault {
    pub fn open(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path).map_err(|e| {
            VaultError::Unavailable(format!("无法解析备份路径 {}：{e}", path.display()))
        })?;
        let (root, manifest) = if path.is_file() {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if !name.eq_ignore_ascii_case("manifest.json") {
                return Err(VaultError::Unavailable(format!(
                    "{} 不是 dbbackup 清单；请传入备份仓库目录、manifest.json 或已解密的快照目录",
                    path.display()
                )));
            }
            let root = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (root, Some(path))
        } else if path.is_dir() {
            let manifest = path.join("manifest.json");
            (path.clone(), manifest.is_file().then_some(manifest))
        } else {
            return Err(VaultError::Unavailable(format!(
                "备份仓库或解密快照目录不存在：{}（先运行 wxlink dbbackup 或 wxlink decrypt）",
                path.display()
            )));
        };

        if let Some(manifest_path) = manifest {
            return Self::from_manifest(root, &manifest_path);
        }
        Self::from_snapshot(root)
    }

    fn from_manifest(root: PathBuf, manifest_path: &Path) -> Result<Self> {
        let text = fs::read_to_string(manifest_path).map_err(|e| {
            VaultError::Unavailable(format!(
                "读取备份清单 {} 失败：{e}",
                manifest_path.display()
            ))
        })?;
        let raw: RawManifest = serde_json::from_str(&text)
            .map_err(|e| VaultError::Invalid(format!("备份清单 JSON 损坏：{e}")))?;
        if raw.schema_version != 1 {
            return Err(VaultError::Invalid(format!(
                "不支持的备份清单版本 {}（当前支持 1）",
                raw.schema_version
            )));
        }
        let mut dbs = BTreeMap::new();
        for (name, record) in raw.databases {
            let key = normalize_name(&name);
            if key.is_empty() {
                continue;
            }
            let Some(latest) = record.latest else {
                continue;
            };
            if latest.sha256.len() != 64 || !latest.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(VaultError::Invalid(format!(
                    "备份清单中 {name} 的 latest.sha256 不是 64 位十六进制"
                )));
            }
            let object = root
                .join("objects")
                .join(format!("{}.db", latest.sha256.to_ascii_lowercase()));
            let available = object.is_file();
            let size = fs::metadata(&object)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .unwrap_or(latest.size.unwrap_or(0));
            dbs.insert(
                key,
                DbEntry {
                    path: available.then_some(object),
                    size,
                },
            );
        }
        if dbs.is_empty() {
            return Err(VaultError::Unavailable(format!(
                "{} 的备份清单里没有任何已归档数据库；先运行 wxlink dbbackup run",
                root.display()
            )));
        }
        Ok(Self {
            root,
            mode: VaultMode::Backup,
            dbs,
        })
    }

    fn from_snapshot(root: PathBuf) -> Result<Self> {
        let mut files = Vec::new();
        walk_db_files(&root, &root, &mut files)?;
        if files.is_empty() {
            return Err(VaultError::Unavailable(format!(
                "{} 下没有找到解密后的 .db 文件（先运行 wxlink dbbackup 或 wxlink decrypt）",
                root.display()
            )));
        }
        let mut dbs = BTreeMap::new();
        for (name, path) in files {
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            dbs.insert(
                name,
                DbEntry {
                    path: Some(path),
                    size,
                },
            );
        }
        Ok(Self {
            root,
            mode: VaultMode::Snapshot,
            dbs,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mode(&self) -> VaultMode {
        self.mode
    }

    pub fn databases(&self) -> Vec<VaultDatabase> {
        self.dbs
            .iter()
            .map(|(name, entry)| VaultDatabase {
                name: name.clone(),
                size: entry.size,
                available: entry.path.is_some(),
            })
            .collect()
    }

    /// 按优先级找第一个存在的逻辑库名，例如 `sns/sns.db`、`sns.db`。
    pub fn resolve(&self, candidates: &[&str]) -> Result<&Path> {
        for candidate in candidates {
            let key = normalize_name(candidate);
            if let Some(entry) = self.dbs.get(&key) {
                if let Some(path) = &entry.path {
                    return Ok(path);
                }
                return Err(VaultError::Unavailable(format!(
                    "备份仓库 {} 的清单有 {candidate}，但对应对象文件缺失；重新运行 wxlink dbbackup run 补采",
                    self.root.display()
                )));
            }
        }
        Err(VaultError::Unavailable(format!(
            "{} 中没有已解密的 {}；先运行 wxlink dbbackup run（确认微信已打开该库、未被 --only 跳过），或传入包含它的快照目录",
            self.root.display(),
            candidates.first().copied().unwrap_or("目标数据库")
        )))
    }

    /// 返回所有符合命名规则的消息分片，按逻辑库名排序。
    pub fn message_shards(&self) -> Vec<(String, &Path)> {
        let mut out = Vec::new();
        for (name, entry) in &self.dbs {
            if let Some(path) = &entry.path {
                let base = name.rsplit('/').next().unwrap_or(name);
                if is_message_shard(base) {
                    out.push((name.clone(), path.as_path()));
                }
            }
        }
        out
    }
}

fn is_message_shard(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("message_") else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".db") else {
        return false;
    };
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())
}

fn normalize_name(raw: &str) -> String {
    raw.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_ascii_lowercase()
}

fn walk_db_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let entries = fs::read_dir(dir)
        .map_err(|e| VaultError::Unavailable(format!("读取目录 {} 失败：{e}", dir.display())))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| VaultError::Unavailable(format!("枚举目录失败：{e}")))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_db_files(root, &path, out)?;
            continue;
        }
        if !meta.is_file()
            || !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("db"))
        {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .filter_map(|c| match c {
                Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/")
            .to_ascii_lowercase();
        out.push((rel, path));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RawManifest {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    databases: BTreeMap<String, RawDatabase>,
}

#[derive(Deserialize, Default)]
struct RawDatabase {
    #[serde(default)]
    latest: Option<RawVersion>,
}

#[derive(Deserialize)]
struct RawVersion {
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-vault-source-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn manifest_latest_objects_resolve_without_touching_manifest() {
        let dir = temp_dir("manifest");
        fs::create_dir_all(dir.join("objects")).unwrap();
        let sha = "a".repeat(64);
        fs::write(dir.join("objects").join(format!("{sha}.db")), b"not sqlite").unwrap();
        fs::write(
            dir.join("manifest.json"),
            format!(
                r#"{{"schema_version":1,"databases":{{"sns/sns.db":{{"latest":{{"sha256":"{sha}","size":11}}}},"favorite/favorite.db":{{"latest":null}}}}}}"#
            ),
        )
        .unwrap();
        let before = fs::read(dir.join("manifest.json")).unwrap();
        let vault = Vault::open(&dir).unwrap();
        assert_eq!(vault.mode(), VaultMode::Backup);
        assert!(vault.resolve(&["sns/sns.db"]).unwrap().is_file());
        assert!(matches!(
            vault.resolve(&["favorite/favorite.db", "favorite.db"]),
            Err(VaultError::Unavailable(_))
        ));
        assert_eq!(vault.databases().len(), 1);
        assert_eq!(fs::read(dir.join("manifest.json")).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_supports_nested_and_flat_database_names() {
        let dir = temp_dir("snapshot");
        fs::create_dir_all(dir.join("sns")).unwrap();
        fs::write(dir.join("sns").join("sns.db"), b"a").unwrap();
        fs::write(dir.join("favorite.db"), b"b").unwrap();
        fs::write(dir.join("ignore.db-wal"), b"c").unwrap();
        let vault = Vault::open(&dir).unwrap();
        assert_eq!(vault.mode(), VaultMode::Snapshot);
        assert_eq!(
            vault.resolve(&["sns/sns.db", "sns.db"]).unwrap(),
            dir.join("sns").join("sns.db")
        );
        assert_eq!(
            vault
                .resolve(&["favorite/favorite.db", "favorite.db"])
                .unwrap(),
            dir.join("favorite.db")
        );
        let names: Vec<_> = vault.databases().into_iter().map(|d| d.name).collect();
        assert_eq!(names, vec!["favorite.db", "sns/sns.db"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_manifest_and_missing_path_are_distinct_errors() {
        let dir = temp_dir("invalid");
        assert!(matches!(
            Vault::open(&dir.join("missing")),
            Err(VaultError::Unavailable(_))
        ));
        fs::write(dir.join("manifest.json"), b"{broken").unwrap();
        assert!(matches!(Vault::open(&dir), Err(VaultError::Invalid(_))));
        let _ = fs::remove_dir_all(&dir);
    }
}
