//! `wxlink decrypt` —— 离线按标准 SQLCipher 4 解密数据库（零注入）。
//!
//! 密钥来源按优先级解析：显式 `--key` / `--passphrase` → 本机密钥缓存
//! （必须通过当前库第 1 页校验）→ 运行中的微信内存（salt 指针链，纯 `PROCESS_VM_READ`）。
//! 自动路径永远先验证再使用，缓存里的旧密钥或别的库的密钥不会把错误密钥带进解密流程。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use wxlink_core::cipher::{
    decrypt_sqlcipher4_database, read_head, verify_sqlcipher4_page1, SqlCipher4Key,
    SqlCipher4Params, DEFAULT_KDF_ITER, DEFAULT_PAGE_SIZE, SQLCIPHER4_RESERVE,
};
use wxlink_core::{keyfind, wechat, WxError};

use super::key_cache_path;
use super::keyring::{self, KeyToRemember};

const USAGE: &str = "用法: wxlink decrypt <加密库.db> <输出明文.db> [--key <64位十六进制>|auto | --passphrase <口令>] [--page-size 4096] [--reserve 80] [--kdf-iter 256000] [--no-wal]\n  不传 --key/--passphrase 时自动取密钥：先查本机密钥缓存并用当前库第 1 页校验，未命中再只读运行中的微信内存。";

pub fn cmd_decrypt(args: &[String]) -> Result<(), WxError> {
    if args.len() < 2 {
        return Err(WxError::Other(USAGE.into()));
    }

    let src = Path::new(&args[0]);
    let dst = Path::new(&args[1]);
    let mut raw_key: Option<String> = None;
    let mut passphrase: Option<String> = None;
    let mut auto_key = false;
    let mut params = SqlCipher4Params {
        page_size: DEFAULT_PAGE_SIZE,
        reserve: SQLCIPHER4_RESERVE,
        kdf_iter: DEFAULT_KDF_ITER,
    };
    let mut merge_wal = true;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--key" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--key 缺少参数\n".to_string() + USAGE))?;
                if v.eq_ignore_ascii_case("auto") {
                    raw_key = None;
                    auto_key = true;
                } else {
                    raw_key = Some(v.clone());
                    auto_key = false;
                }
                i += 2;
            }
            "--passphrase" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--passphrase 缺少参数\n".to_string() + USAGE))?;
                passphrase = Some(v.clone());
                i += 2;
            }
            "--page-size" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--page-size 缺少参数".into()))?;
                params.page_size = v
                    .parse()
                    .map_err(|_| WxError::Other(format!("无效 --page-size: {v}")))?;
                i += 2;
            }
            "--reserve" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--reserve 缺少参数".into()))?;
                params.reserve = v
                    .parse()
                    .map_err(|_| WxError::Other(format!("无效 --reserve: {v}")))?;
                i += 2;
            }
            "--kdf-iter" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| WxError::Other("--kdf-iter 缺少参数".into()))?;
                params.kdf_iter = v
                    .parse()
                    .map_err(|_| WxError::Other(format!("无效 --kdf-iter: {v}")))?;
                i += 2;
            }
            "--no-wal" => {
                merge_wal = false;
                i += 1;
            }
            other => {
                return Err(WxError::Other(format!("未知参数: {other}\n{USAGE}")));
            }
        }
    }

    let key = match (raw_key, passphrase, auto_key) {
        (Some(_), Some(_), _) => {
            return Err(WxError::Other("--key 和 --passphrase 只能二选一".into()));
        }
        (Some(hex), None, _) => SqlCipher4Key::Raw(SqlCipher4Key::parse_hex_key(&hex)?),
        (None, Some(_), true) => {
            // `--key auto --passphrase x` 语义冲突，明确拒绝而不是悄悄忽略一个。
            return Err(WxError::Other(
                "--key auto 和 --passphrase 只能二选一".into(),
            ));
        }
        (None, Some(pw), false) => SqlCipher4Key::Passphrase(pw.into_bytes()),
        (None, None, _) => {
            let (key, source) = resolve_auto_key(src, &params)?;
            println!("密钥来源: {source}");
            key
        }
    };

    let stats = decrypt_sqlcipher4_database(src, dst, &key, &params, merge_wal)?;
    println!("解密完成: {} -> {}", src.display(), dst.display());
    println!(
        "  主库页数: {} | 合并 WAL 帧: {} | 输出大小: {} 字节",
        stats.pages, stats.wal_frames, stats.bytes
    );
    Ok(())
}

/// 自动取密钥：先验证本机缓存，未命中再从运行中的微信只读取。
pub(crate) fn resolve_auto_key(
    src: &Path,
    params: &SqlCipher4Params,
) -> Result<(SqlCipher4Key, String), WxError> {
    LiveKeyResolver::new(*params).resolve(src)
}

fn read_page1(src: &Path, params: &SqlCipher4Params) -> Result<Vec<u8>, WxError> {
    params.usable()?;
    let head = read_head(src, params.page_size)?;
    if head.len() < params.page_size {
        return Err(WxError::Other(format!(
            "源文件不足一页（{} 字节 < {} 字节），无法校验密钥: {}",
            head.len(),
            params.page_size,
            src.display()
        )));
    }
    Ok(head)
}

/// 只信通过当前页校验的缓存：同一 salt 下密钥可能轮换，旧缓存不能硬用。
fn lookup_local_cache(head: &[u8], params: &SqlCipher4Params) -> Option<([u8; 32], String)> {
    lookup_local_cache_at(head, params, &keyring::keyring_path(), &key_cache_path())
}

fn lookup_local_cache_at(
    head: &[u8],
    params: &SqlCipher4Params,
    ring: &Path,
    legacy: &Path,
) -> Option<([u8; 32], String)> {
    let salt: [u8; 16] = head[..16].try_into().ok()?;
    if let Some(key) = keyring::lookup_from(ring, &salt) {
        if verify_sqlcipher4_page1(&key, head, params) {
            return Some((
                key,
                format!("本机多库密钥缓存（{}，已通过当前库页校验）", ring.display()),
            ));
        }
    }
    if let Some(key) = load_cached_key_at(legacy) {
        if verify_sqlcipher4_page1(&key, head, params) {
            return Some((
                key,
                format!("本机密钥缓存（{}，已通过当前库页校验）", legacy.display()),
            ));
        }
    }
    None
}

struct PendingKey {
    salt: [u8; 16],
    path: PathBuf,
    head: Vec<u8>,
}

/// 一次 `dbbackup` 共用的取钥匙会话。
///
/// 冷缓存时，`prefetch` 把所有待处理库的各一页样本交给 core 一次内存扫描；
/// 全部密钥都通过页校验后才合并写一次密钥缓存。后续 `resolve` 只查内存/本地缓存，
/// 不会为第二个库重新把微信堆读一遍。缓存写失败不影响本次已校验的密钥使用。
pub(crate) struct LiveKeyResolver {
    params: SqlCipher4Params,
    pid: Option<u32>,
    live_note: Option<String>,
    keys: HashMap<[u8; 16], [u8; 32]>,
    prefetched: bool,
}

impl LiveKeyResolver {
    pub(crate) fn new(params: SqlCipher4Params) -> Self {
        Self {
            params,
            pid: None,
            live_note: None,
            keys: HashMap::new(),
            prefetched: false,
        }
    }

    /// 只为缓存未命中且确实需要处理的库建一次索引；重复调用无副作用。
    pub(crate) fn prefetch(&mut self, paths: &[&Path]) {
        if self.prefetched {
            return;
        }
        self.prefetched = true;
        let mut pending: Vec<PendingKey> = Vec::new();
        let mut seen: HashSet<[u8; 16]> = HashSet::new();
        for &path in paths {
            let Ok(head) = read_page1(path, &self.params) else {
                continue; // resolve 阶段会给出具体的文件/页参数错误
            };
            let salt: [u8; 16] = head[..16].try_into().expect("固定 16 字节");
            if seen.contains(&salt) || self.keys.contains_key(&salt) {
                continue;
            }
            if lookup_local_cache(&head, &self.params).is_some() {
                continue;
            }
            seen.insert(salt);
            pending.push(PendingKey {
                salt,
                path: path.to_path_buf(),
                head,
            });
        }
        if pending.is_empty() {
            return;
        }

        let main = match wechat::main_process() {
            Ok(main) => main,
            Err(e) => {
                self.live_note = Some(format!("微信主进程不可用: {e}"));
                return;
            }
        };
        self.pid = Some(main.pid);
        let samples: Vec<&[u8]> = pending.iter().map(|p| p.head.as_slice()).collect();
        let found = match keyfind::find_keys_via_salt(main.pid, &samples) {
            Ok(found) => found,
            Err(e) => {
                self.live_note = Some(format!("读取微信内存失败: {e}"));
                return;
            }
        };

        let mut fresh: Vec<(&PendingKey, [u8; 32])> = Vec::new();
        for (pending, item) in pending.iter().zip(found) {
            let Some(found) = item else { continue };
            let key = found.check.key;
            self.keys.insert(pending.salt, key);
            fresh.push((pending, key));
        }
        if !fresh.is_empty() {
            let entries: Vec<KeyToRemember<'_>> = fresh
                .iter()
                .map(|(pending, key)| KeyToRemember {
                    salt: &pending.salt,
                    key,
                    sample: &pending.path,
                })
                .collect();
            // 缓存只影响下次离线复用；写失败时本次仍可使用刚校验过的内存结果。
            let _ = keyring::remember_many(&entries);
        }
    }

    pub(crate) fn resolve(&mut self, src: &Path) -> Result<(SqlCipher4Key, String), WxError> {
        if !self.prefetched {
            self.prefetch(&[src]);
        }
        let head = read_page1(src, &self.params)?;
        let salt: [u8; 16] = head[..16].try_into().expect("固定 16 字节");
        if let Some(key) = self.keys.get(&salt).copied() {
            if verify_sqlcipher4_page1(&key, &head, &self.params) {
                return Ok((
                    SqlCipher4Key::Raw(key),
                    format!(
                        "从微信内存只读恢复（pid={}，零注入，HMAC-SHA512 已校验）",
                        self.pid.unwrap_or_default()
                    ),
                ));
            }
        }
        if let Some((key, source)) = lookup_local_cache(&head, &self.params) {
            return Ok((SqlCipher4Key::Raw(key), source));
        }

        let note = self.live_note.clone().unwrap_or_else(|| match self.pid {
            Some(pid) => {
                format!("微信进程 {pid} 在运行，但内存里没找到该库的密钥（库可能尚未被微信打开）")
            }
            None => "微信主进程不可用".to_string(),
        });
        Err(WxError::Other(format!(
            "无法自动取得密钥：{note}；多库缓存 {} 与旧缓存 {} 里也没有通过当前库校验的可用密钥。\n请确认微信正在运行并已登录、目标库已被打开，或显式传 --key <64位十六进制> / --passphrase <口令>。",
            keyring::keyring_path().display(),
            key_cache_path().display()
        )))
    }
}

/// 读取 `wxlink key` 留下的缓存；格式不对直接当没有，由页校验兜底。
fn load_cached_key_at(path: &Path) -> Option<[u8; 32]> {
    parse_cached_key(&std::fs::read_to_string(path).ok()?)
}

fn parse_cached_key(text: &str) -> Option<[u8; 32]> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let hex = value.get("key_hex")?.as_str()?;
    SqlCipher4Key::parse_hex_key(hex).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_mentions_auto_mode() {
        assert!(USAGE.contains("自动取密钥"));
        assert!(USAGE.contains("--key <64位十六进制>|auto"));
    }

    #[test]
    fn parses_key_cache_and_rejects_garbage() {
        let hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let ok = format!(r#"{{"key_hex":"{hex}","page_size":4096}}"#);
        assert_eq!(
            parse_cached_key(&ok),
            Some(std::array::from_fn(|i| i as u8))
        );
        assert_eq!(parse_cached_key("not json"), None);
        assert_eq!(parse_cached_key(r#"{"key_hex":"abcd"}"#), None);
        assert_eq!(parse_cached_key(r#"{"other":"x"}"#), None);
    }

    fn synthetic_page1(key: &[u8; 32], salt: &[u8; 16]) -> Vec<u8> {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let params = SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let mac_key = wxlink_core::cipher::derive_sqlcipher4_mac_key(key, salt);
        let iv = [0x5Au8; 16];
        let mut plain = vec![0u8; params.page_size];
        plain[..16].copy_from_slice(wxlink_core::cipher::SQLITE_HEADER);
        plain[16..18].copy_from_slice(&(params.page_size as u16).to_be_bytes());
        plain[18] = 1;
        plain[19] = 1;
        plain[20] = params.reserve as u8;
        plain[21] = 64;
        plain[22] = 32;
        plain[23] = 32;
        let mut page = vec![0u8; params.page_size];
        page[..16].copy_from_slice(salt);
        page[16..usable].copy_from_slice(&plain[16..usable]);
        let ct_len = usable - 16;
        Enc::new(key.into(), (&iv).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                &mut page[16..usable],
                ct_len,
            )
            .unwrap();
        let tag = wxlink_core::cipher::sqlcipher4_page_hmac(&mac_key, &page[16..usable], &iv, 1);
        page[usable..usable + 16].copy_from_slice(&iv);
        page[usable + 16..usable + 80].copy_from_slice(&tag);
        page
    }

    fn hex_of(key: &[u8; 32]) -> String {
        key.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn write_ring(path: &Path, salt: &[u8; 16], key: &[u8; 32]) {
        let mut ring = keyring::Keyring::default();
        ring.keys.insert(
            keyring::salt_hex(salt),
            keyring::KeyEntry {
                key_hex: hex_of(key),
                page_size: 4096,
                reserve: 80,
                sample_db: "demo.db".into(),
                updated_at: String::new(),
            },
        );
        keyring::save_to(path, &ring).unwrap();
    }

    #[test]
    fn cached_keys_are_always_checked_against_the_current_page() {
        let salt = [0x6Bu8; 16];
        let good = [0x37u8; 32];
        let wrong = [0x91u8; 32];
        let head = synthetic_page1(&good, &salt);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-decrypt-cache-test-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ring = dir.join("ring.json");
        let legacy = dir.join("legacy.json");
        let params = SqlCipher4Params::default();

        // 多库缓存里同 salt 的旧钥匙先试且校验失败，仍要回退到旧格式缓存里有效的钥匙。
        write_ring(&ring, &salt, &wrong);
        std::fs::write(&legacy, format!(r#"{{"key_hex":"{}"}}"#, hex_of(&good))).unwrap();
        let (key, source) = lookup_local_cache_at(&head, &params, &ring, &legacy).unwrap();
        assert_eq!(key, good);
        assert!(source.contains("本机密钥缓存"));

        // 多库缓存有效时优先使用它。
        write_ring(&ring, &salt, &good);
        std::fs::write(&legacy, format!(r#"{{"key_hex":"{}"}}"#, hex_of(&wrong))).unwrap();
        let (key, source) = lookup_local_cache_at(&head, &params, &ring, &legacy).unwrap();
        assert_eq!(key, good);
        assert!(source.contains("本机多库密钥缓存"));

        // 两份缓存都是错的：宁可报告没有密钥，也不能把错误密钥交给解密器。
        write_ring(&ring, &salt, &wrong);
        assert!(lookup_local_cache_at(&head, &params, &ring, &legacy).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
