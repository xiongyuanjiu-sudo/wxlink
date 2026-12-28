//! 多库密钥缓存：按 SQLCipher 文件头里的 16 字节 salt 存 32 字节 raw key。
//!
//! 实时只读层的快照采集、CLI 的离线解密与备份共用这份缓存。微信的密钥按库独立，
//! 旧单密钥缓存只能服务最后一次扫描的库；这里按 salt 保存，并在每次使用前
//! 要求调用方拿当前库第 1 页做 HMAC 校验。缓存放在 `%TEMP%`，不进入快照目录或备份仓库。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wxlink_common::time::now_ts_and_text;

use crate::cipher::SqlCipher4Key;

const VERSION: u32 = 1;

fn default_version() -> u32 {
    VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyEntry {
    pub key_hex: String,
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    #[serde(default = "default_reserve")]
    pub reserve: usize,
    #[serde(default)]
    pub sample_db: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_page_size() -> usize {
    4096
}

fn default_reserve() -> usize {
    80
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Keyring {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub keys: BTreeMap<String, KeyEntry>,
}

impl Default for Keyring {
    fn default() -> Self {
        Self {
            version: VERSION,
            keys: BTreeMap::new(),
        }
    }
}

pub fn keyring_path() -> PathBuf {
    std::env::temp_dir().join("wxlink-sqlcipher-keys.json")
}

pub fn salt_hex(salt: &[u8; 16]) -> String {
    salt.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn load_from(path: &Path) -> Result<Keyring, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Keyring::default()),
        Err(e) => Err(format!("读取密钥缓存 {} 失败: {e}", path.display())),
    }
}

pub fn parse(text: &str) -> Result<Keyring, String> {
    let ring: Keyring = serde_json::from_str(text).map_err(|e| format!("密钥缓存格式损坏: {e}"))?;
    if ring.version != VERSION {
        return Err(format!(
            "不支持的密钥缓存版本 {}（当前支持 {VERSION}）",
            ring.version
        ));
    }
    Ok(ring)
}

pub fn save_to(path: &Path, ring: &Keyring) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建密钥缓存目录 {} 失败: {e}", parent.display()))?;
    }
    let text =
        serde_json::to_string_pretty(ring).map_err(|e| format!("序列化密钥缓存失败: {e}"))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("写密钥缓存临时文件失败: {e}"))?;
    replace_file(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("替换密钥缓存 {} 失败: {e}", path.display())
    })
}

/// 记录一把已通过页校验的库密钥；失败只影响下次离线复用，不应中断当前读取。
pub fn remember(salt: &[u8; 16], key: &[u8; 32], sample: &Path) -> Result<(), String> {
    remember_many(&[KeyToRemember { salt, key, sample }])
}

/// 一批已经通过页校验的密钥只读写一次缓存文件。
///
/// 批量取钥匙时逐把“读整份 JSON→改一项→原子替换”既慢，也会在进程中途退出时
/// 只留下半批结果。一次合并写入让同一批发现的密钥要么都在，要么都不在。
pub struct KeyToRemember<'a> {
    pub salt: &'a [u8; 16],
    pub key: &'a [u8; 32],
    pub sample: &'a Path,
}

pub fn remember_many(entries: &[KeyToRemember<'_>]) -> Result<(), String> {
    remember_many_to(&keyring_path(), entries)
}

/// 写入指定缓存文件，供需要隔离目录的实时只读层与测试复用同一原子写入实现。
pub fn remember_many_to(path: &Path, entries: &[KeyToRemember<'_>]) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut ring = load_from(path)?;
    let updated_at = now_ts_and_text().1;
    for entry in entries {
        let hex: String = entry.key.iter().map(|b| format!("{b:02x}")).collect();
        ring.keys.insert(
            salt_hex(entry.salt),
            KeyEntry {
                key_hex: hex,
                page_size: 4096,
                reserve: 80,
                sample_db: entry.sample.display().to_string(),
                updated_at: updated_at.clone(),
            },
        );
    }
    ring.version = VERSION;
    save_to(path, &ring)
}

/// 按 salt 取回 raw key；不验证页 HMAC，调用方必须用当前库第 1 页校验后再解密。
pub fn lookup_from(path: &Path, salt: &[u8; 16]) -> Option<[u8; 32]> {
    let ring = load_from(path).ok()?;
    let entry = ring.keys.get(&salt_hex(salt))?;
    SqlCipher4Key::parse_hex_key(&entry.key_hex).ok()
}

fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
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
            .map_err(std::io::Error::other)
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "wxlink-keyring-test-{tag}-{}-{n}.json",
            std::process::id()
        ))
    }

    #[test]
    fn stores_multiple_salts_and_roundtrips() {
        let path = temp_file("roundtrip");
        let _ = std::fs::remove_file(&path);
        let mut ring = Keyring::default();
        let k1 = [0x11u8; 32];
        let k2 = [0x22u8; 32];
        let s1 = [0xAAu8; 16];
        let s2 = [0xBBu8; 16];
        for (salt, key) in [(s1, k1), (s2, k2)] {
            ring.keys.insert(
                salt_hex(&salt),
                KeyEntry {
                    key_hex: key.iter().map(|b| format!("{b:02x}")).collect(),
                    page_size: 4096,
                    reserve: 80,
                    sample_db: "demo.db".into(),
                    updated_at: String::new(),
                },
            );
        }
        save_to(&path, &ring).unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.keys.len(), 2);
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&loaded.keys[&salt_hex(&s1)].key_hex).unwrap(),
            k1
        );
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&loaded.keys[&salt_hex(&s2)].key_hex).unwrap(),
            k2
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_corrupt_or_unknown_version_cache() {
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"version":99,"keys":{}}"#).is_err());
        let empty = parse(r#"{"keys":{}}"#).unwrap();
        assert!(empty.keys.is_empty());
    }

    #[test]
    fn remember_many_writes_the_whole_batch_once() {
        let path = temp_file("batch");
        let _ = std::fs::remove_file(&path);
        let salt_a = [0x31u8; 16];
        let salt_b = [0x42u8; 16];
        let key_a = [0xAAu8; 32];
        let key_b = [0xBBu8; 32];
        let sample = Path::new("demo.db");
        remember_many_to(
            &path,
            &[
                KeyToRemember {
                    salt: &salt_a,
                    key: &key_a,
                    sample,
                },
                KeyToRemember {
                    salt: &salt_b,
                    key: &key_b,
                    sample,
                },
            ],
        )
        .unwrap();
        let ring = load_from(&path).unwrap();
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&ring.keys[&salt_hex(&salt_a)].key_hex).unwrap(),
            key_a
        );
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&ring.keys[&salt_hex(&salt_b)].key_hex).unwrap(),
            key_b
        );
        let _ = std::fs::remove_file(&path);
    }
}
