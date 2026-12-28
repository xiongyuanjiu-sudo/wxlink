//! SQLCipher 解密 —— 从微信内存取密钥，离线解密数据库。
//!
//! # 为什么这么做
//!
//! 现在的做法是注入 DLL 借用微信自己的 sqlite3 句柄查库。
//! 好处是不用碰密钥，坏处是**必须先启动微信**，而且每查一次都要注入。
//!
//! 能自己解密文件就能：
//!
//! - **不启动微信**也能读历史消息（备份、迁移、离线分析）
//! - 一次解密后随意查询，不用注入
//! - 不依赖微信的 sqlite3 版本
//!
//! # 加密形态
//!
//! 实测微信 4.1.15.56 的库是**标准 SQLCipher 4**：
//!
//! - AES-256-CBC 加密（页大小 4096，每页末尾留 16 字节放 HMAC）
//! - HMAC-SHA512 校验
//! - PBKDF2-HMAC-SHA512 派生（iter=256000）
//! - 文件头 16 字节是**明文随机 salt**（不是 "SQLite format 3"）
//!
//! 证据：Weixin.dll 里能搜到 `cipher_page_size` / `cipher_hmac_algorithm` /
//! `cipher_kdf_algorithm` / `sqlcipher_export` 等标准 SQLCipher 导出的 PRAGMA。
//!
//! # 关键技巧：怎么在不知道明文的情况下验证密钥
//!
//! 每个库文件第一页前 16 字节是 salt（明文），从第 16 字节开始是密文。
//! 我们不知道明文 —— **但 SQLite 文件头是固定格式的**：
//!
//! ```text
//! 明文 offset 0..16  = "SQLite format 3\0"（16 字节固定常量）
//! ```
//!
//! 所以：**解第一页前 16 字节密文，看是不是那串常量**。
//! 是 → 密钥正确。不是 → 换下一个候选。
//!
//! 一次验证只要 AES 解 16 字节（几十纳秒），扫千万个候选也就几秒。
//!
//! # KDF 变体
//!
//! SQLCipher 4 的文档对 IV 派生写得含糊，社区流传两种说法：
//! IV 用主密钥算，还是用 mac_key 算？salt 要不要 XOR 0x3a？
//!
//! **与其猜，不如全试** —— 见 `KdfVariant`。
//! 验证成本极低，多试几个变体无所谓，而且能实测出哪个对。

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use aes::cipher::{BlockDecryptMut, InnerIvInit, KeyIvInit};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};

use crate::error::{Result, WxError};

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type HmacSha512 = Hmac<Sha512>;

/// SQLCipher 4 默认页大小。
pub const DEFAULT_PAGE_SIZE: usize = 4096;
/// SQLCipher 4 默认 KDF 迭代次数。
pub const DEFAULT_KDF_ITER: u32 = 256_000;

/// SQLite 明文文件头（16 字节）。
pub const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// salt 掩码：密钥派生时 salt 每字节 XOR 0x3a。
const SALT_MASK: u8 = 0x3a;

/// KDF 变体。
///
/// 差别在 IV 从哪来、salt 要不要掩码。
/// 全部试一遍，能验证通过的才是真的 —— 不靠猜。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KdfVariant {
    /// iv = HMAC(key, masked_salt || 0x01)
    KeyIv,
    /// iv = HMAC(mac_key, masked_salt || 0x01)
    MacKeyIv,
    /// iv = HMAC(key, raw_salt || 0x01)
    KeyIvRawSalt,
    /// iv = HMAC(mac_key, raw_salt || 0x01)
    MacKeyIvRawSalt,
}

impl KdfVariant {
    pub const ALL: [KdfVariant; 4] = [
        KdfVariant::KeyIv,
        KdfVariant::MacKeyIv,
        KdfVariant::KeyIvRawSalt,
        KdfVariant::MacKeyIvRawSalt,
    ];

    pub fn name(&self) -> &'static str {
        match self {
            KdfVariant::KeyIv => "key-iv",
            KdfVariant::MacKeyIv => "mackey-iv",
            KdfVariant::KeyIvRawSalt => "key-iv-rawsalt",
            KdfVariant::MacKeyIvRawSalt => "mackey-iv-rawsalt",
        }
    }
}

/// 一个候选密钥的验证结果。
#[derive(Debug, Clone)]
pub struct KeyCheck {
    pub key: [u8; 32],
    /// 页大小
    pub page_size: usize,
    /// 每页末尾留给 HMAC 的字节数
    pub reserve: usize,
    /// 哪个 KDF 变体验证通过 —— 记下来，后续解密直接用
    pub variant: KdfVariant,
}

impl From<KdfVariant> for Combo {
    fn from(v: KdfVariant) -> Self {
        match v {
            KdfVariant::KeyIv => Combo {
                salt_mask: true,
                iv_src: IvSrc::Master,
                sep: Some(0x01),
                tail: false,
            },
            KdfVariant::MacKeyIv => Combo {
                salt_mask: true,
                iv_src: IvSrc::Mac,
                sep: Some(0x01),
                tail: false,
            },
            KdfVariant::KeyIvRawSalt => Combo {
                salt_mask: false,
                iv_src: IvSrc::Master,
                sep: Some(0x01),
                tail: false,
            },
            KdfVariant::MacKeyIvRawSalt => Combo {
                salt_mask: false,
                iv_src: IvSrc::Mac,
                sep: Some(0x01),
                tail: false,
            },
        }
    }
}

/// 从主密钥派生 `(mac_key, iv, aes_key)` —— 直接复用 `derive_combo` 避免双份实现。
pub fn derive(
    master_key: &[u8; 32],
    salt: &[u8],
    variant: KdfVariant,
) -> ([u8; 32], [u8; 16], [u8; 32]) {
    let (mac_key, iv) = derive_combo(master_key, salt, Combo::from(variant));
    (mac_key, iv, *master_key)
}

/// 兼容旧接口。
pub fn derive_page_key(master_key: &[u8; 32], salt: &[u8]) -> ([u8; 32], [u8; 16]) {
    let (mac, iv, _) = derive(master_key, salt, KdfVariant::KeyIv);
    (mac, iv)
}

/// 读文件前 n 字节。
pub fn read_head(path: &Path, n: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .map_err(|e| WxError::Other(format!("打开 {path:?} 失败: {e}")))?;
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    while got < n {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) => return Err(WxError::Other(format!("读 {path:?} 失败: {e}"))),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

/// 用指定变体验证候选密钥。
///
/// 只解第一页的第一块（16 字节），不碰整个文件。
pub fn verify_key(key: &[u8; 32], file_head: &[u8], variant: KdfVariant) -> Option<KeyCheck> {
    if !verify_combo(key, file_head, Combo::from(variant)) {
        return None;
    }
    Some(KeyCheck {
        key: *key,
        page_size: DEFAULT_PAGE_SIZE,
        reserve: 16,
        variant,
    })
}

/// IV 来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IvSrc {
    /// IV 从主密钥派生
    Master,
    /// IV 从 mac_key 派生
    Mac,
}

/// 一个具体的参数组合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Combo {
    pub salt_mask: bool,
    pub iv_src: IvSrc,
    /// IV 的 HMAC 输入带不带分隔字节，带的话是什么
    pub sep: Option<u8>,
    /// IV 取 HMAC 结果的最后 16 字节（否则取前 16）
    pub tail: bool,
}

impl Combo {
    pub fn describe(&self) -> String {
        format!(
            "salt_mask={} iv_src={:?} sep={:?} tail={}",
            self.salt_mask, self.iv_src, self.sep, self.tail
        )
    }
}

/// 按给定组合派生 (mac_key, iv)。
pub fn derive_combo(master_key: &[u8; 32], salt: &[u8], c: Combo) -> ([u8; 32], [u8; 16]) {
    let raw: [u8; 16] = {
        let mut s = [0u8; 16];
        let len = s.len().min(salt.len());
        s[..len].copy_from_slice(&salt[..len]);
        s
    };
    let opt = if c.salt_mask {
        let mut s = raw;
        for b in s.iter_mut() {
            *b ^= SALT_MASK;
        }
        s
    } else {
        raw
    };

    // mac_key = HMAC(master, salt[+sep])[..32]
    let mut m = HmacSha512::new_from_slice(master_key).expect("HMAC 任意长度");
    m.update(&opt);
    if let Some(s) = c.sep {
        m.update(&[s]);
    }
    let mo = m.finalize().into_bytes();
    let mut mac_key = [0u8; 32];
    mac_key.copy_from_slice(&mo[..32]);

    // iv
    let iv_key: &[u8; 32] = match c.iv_src {
        IvSrc::Master => master_key,
        IvSrc::Mac => &mac_key,
    };
    let mut h = HmacSha512::new_from_slice(iv_key).expect("HMAC 任意长度");
    h.update(&opt);
    if let Some(s) = c.sep {
        h.update(&[s]);
    }
    let ho = h.finalize().into_bytes();
    let mut iv = [0u8; 16];
    if c.tail {
        iv.copy_from_slice(&ho[48..]);
    } else {
        iv.copy_from_slice(&ho[..16]);
    }
    (mac_key, iv)
}

/// 按给定组合验证候选密钥（纯栈缓冲零分配）。
pub fn verify_combo(key: &[u8; 32], file_head: &[u8], c: Combo) -> bool {
    if file_head.len() < 32 {
        return false;
    }
    let (_, iv) = derive_combo(key, &file_head[..16], c);
    let mut buf = [0u8; 16];
    buf.copy_from_slice(&file_head[16..32]);
    let Ok(pt) = Aes256CbcDec::new((key).into(), (&iv).into())
        .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut buf)
    else {
        return false;
    };
    pt == SQLITE_HEADER
}

const fn build_all_combos() -> [Combo; 24] {
    let mut out = [Combo {
        salt_mask: true,
        iv_src: IvSrc::Mac,
        sep: Some(0x01),
        tail: false,
    }; 24];
    let masks = [true, false];
    let srcs = [IvSrc::Mac, IvSrc::Master];
    let seps = [Some(0x01u8), Some(0x00), None];
    let tails = [false, true];
    let mut idx = 0usize;
    let mut i0 = 0;
    while i0 < 2 {
        let mut i1 = 0;
        while i1 < 2 {
            let mut i2 = 0;
            while i2 < 3 {
                let mut i3 = 0;
                while i3 < 2 {
                    out[idx] = Combo {
                        salt_mask: masks[i0],
                        iv_src: srcs[i1],
                        sep: seps[i2],
                        tail: tails[i3],
                    };
                    idx += 1;
                    i3 += 1;
                }
                i2 += 1;
            }
            i1 += 1;
        }
        i0 += 1;
    }
    out
}

pub const ALL_COMBOS: [Combo; 24] = build_all_combos();

pub fn all_combos() -> Vec<Combo> {
    ALL_COMBOS.to_vec()
}

/// 用所有组合试一个候选密钥，返回命中的组合。
pub fn brute_combo(key: &[u8; 32], file_head: &[u8]) -> Option<Combo> {
    if file_head.len() < 32 {
        return None;
    }
    use aes::cipher::{BlockDecrypt, KeyInit};
    let Ok(aes) = aes::Aes256::new_from_slice(key) else {
        return None;
    };
    let mut block = [0u8; 16];
    block.copy_from_slice(&file_head[16..32]);
    aes.decrypt_block((&mut block).into());

    let mut required_iv = [0u8; 16];
    for i in 0..16 {
        required_iv[i] = block[i] ^ SQLITE_HEADER[i];
    }

    for &c in &ALL_COMBOS {
        let (_, iv) = derive_combo(key, &file_head[..16], c);
        if iv == required_iv {
            return Some(c);
        }
    }
    None
}

/// 试所有变体。
///
/// # 性能
///
/// 每个变体要算 2 次 HMAC-SHA512（mac_key 和 iv）+ 1 次 AES。
/// 4 个变体 = 8 次 HMAC。对 4000 万候选就是 3.2 亿次 HMAC，
/// 实测要跑十几分钟。
///
/// 优化：先只用**最可能的变体**（SQLCipher 4 官方实现是 MacKeyIv），
/// 失败再试其他。实测标准 SQLCipher 4 用 MacKeyIv，所以第一个就命中。
/// 这让常见情况的成本降到 2 次 HMAC，快 4 倍。
pub fn verify_any_variant(key: &[u8; 32], file_head: &[u8]) -> Option<KeyCheck> {
    // 按可能性排序：MacKeyIv 是 SQLCipher 4 官方实现
    const ORDER: [KdfVariant; 4] = [
        KdfVariant::MacKeyIv,
        KdfVariant::KeyIv,
        KdfVariant::MacKeyIvRawSalt,
        KdfVariant::KeyIvRawSalt,
    ];
    for v in ORDER {
        if let Some(c) = verify_key(key, file_head, v) {
            return Some(c);
        }
    }
    None
}

/// 从候选列表里挑出正确的密钥。
pub fn find_key(candidates: &[[u8; 32]], file_head: &[u8]) -> Option<KeyCheck> {
    for k in candidates {
        if let Some(c) = verify_any_variant(k, file_head) {
            return Some(c);
        }
    }
    None
}

/// 用已知密钥流式解密整个数据库文件（单页复用缓冲，不整库读进内存）。
pub fn decrypt_database(src: &Path, dst: &Path, check: &KeyCheck) -> Result<u64> {
    use std::io::{BufReader, BufWriter, Read, Write};

    let src_len = std::fs::metadata(src)
        .map_err(|e| WxError::Other(format!("读 {src:?} 失败: {e}")))?
        .len();
    if src_len < 48 {
        return Err(WxError::Other("文件太短".into()));
    }
    let page_size = check.page_size.max(512);
    let reserve = check.reserve.min(page_size / 4);
    let usable = page_size - reserve;
    if usable == 0 || !usable.is_multiple_of(16) {
        return Err(WxError::Other(format!(
            "页参数不合理: page_size={page_size} reserve={reserve}"
        )));
    }

    let mut reader = BufReader::new(
        std::fs::File::open(src).map_err(|e| WxError::Other(format!("打开 {src:?} 失败: {e}")))?,
    );
    let mut writer = BufWriter::new(
        std::fs::File::create(dst)
            .map_err(|e| WxError::Other(format!("创建 {dst:?} 失败: {e}")))?,
    );

    let mut page = vec![0u8; page_size];
    let mut dec_buf = vec![0u8; page_size];
    let mut iv = [0u8; 16];
    let mut dec_key = check.key;
    let mut total_written: u64 = 0;

    for i in 0.. {
        let mut read_n = 0usize;
        while read_n < page_size {
            let n = reader
                .read(&mut page[read_n..])
                .map_err(|e| WxError::Other(format!("读 {src:?} 失败: {e}")))?;
            if n == 0 {
                break;
            }
            read_n += n;
        }
        if read_n < 32 {
            break;
        }
        if i == 0 {
            let (_, iv0, k) = derive(&check.key, &page[..16], check.variant);
            iv = iv0;
            dec_key = k;
        }

        let ct_start = if i == 0 { 16 } else { 0 };
        let available = usable.saturating_sub(ct_start);
        let ct_len = available.min(read_n.saturating_sub(ct_start)) & !15;
        if ct_len == 0 {
            break;
        }
        let ct = &page[ct_start..ct_start + ct_len];
        let mut next_iv = iv;
        if ct_len >= 16 {
            next_iv.copy_from_slice(&ct[ct_len - 16..ct_len]);
        }

        dec_buf[..ct_len].copy_from_slice(ct);
        let Ok(pt) = Aes256CbcDec::new((&dec_key).into(), (&iv).into())
            .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
            &mut dec_buf[..ct_len],
        ) else {
            return Err(WxError::Other(format!("第 {i} 页解密失败")));
        };
        iv = next_iv;

        if i == 0 && (pt.len() < 16 || &pt[..16] != SQLITE_HEADER) {
            return Err(WxError::Other(
                "第一页解密后不是 SQLite 头，密钥或 KDF 变体不对".into(),
            ));
        }

        writer
            .write_all(pt)
            .map_err(|e| WxError::Other(format!("写 {dst:?} 失败: {e}")))?;
        let pad = page_size.saturating_sub(pt.len());
        if pad > 0 {
            let zeros = [0u8; 64];
            let mut rem = pad;
            while rem > 0 {
                let step = rem.min(zeros.len());
                writer
                    .write_all(&zeros[..step])
                    .map_err(|e| WxError::Other(format!("写 {dst:?} 失败: {e}")))?;
                rem -= step;
            }
        }
        total_written += (pt.len() + pad) as u64;
    }

    writer
        .flush()
        .map_err(|e| WxError::Other(format!("刷新 {dst:?} 失败: {e}")))?;
    Ok(total_written)
}

/// 直接解密并返回内存中的明文（不落盘）。
pub fn decrypt_to_memory(src: &Path, check: &KeyCheck) -> Result<Vec<u8>> {
    let seq = TMP_OUTPUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "wxlink-dec-{}-{seq}-{nanos}.db",
        std::process::id()
    ));
    let _guard = TmpOutputGuard {
        path: tmp.clone(),
        armed: true,
    };
    let n = decrypt_database(src, &tmp, check)?;
    let v = std::fs::read(&tmp).map_err(|e| WxError::Other(format!("读回解密结果失败: {e}")))?;
    debug_assert_eq!(v.len() as u64, n);
    Ok(v)
}

// ============================================================================
// 标准 SQLCipher 4（每页独立 IV + HMAC-SHA512，支持 passphrase / raw key + WAL 合并）
// ============================================================================

/// 标准 SQLCipher 4 的每页 IV 长度（字节）。
pub const SQLCIPHER4_IV_LEN: usize = 16;
/// 标准 SQLCipher 4 的每页 HMAC-SHA512 长度（字节）。
pub const SQLCIPHER4_HMAC_LEN: usize = 64;
/// 标准 SQLCipher 4 默认页末尾保留区：`IV(16) + HMAC-SHA512(64) = 80` 字节。
pub const SQLCIPHER4_RESERVE: usize = SQLCIPHER4_IV_LEN + SQLCIPHER4_HMAC_LEN;
/// 标准 SQLCipher 4 的 mac_key PBKDF2 迭代次数。
pub const SQLCIPHER4_MAC_KDF_ITER: u32 = 2;

/// 标准 SQLCipher 4 页与 KDF 参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlCipher4Params {
    pub page_size: usize,
    pub reserve: usize,
    pub kdf_iter: u32,
}

impl Default for SqlCipher4Params {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            reserve: SQLCIPHER4_RESERVE,
            kdf_iter: DEFAULT_KDF_ITER,
        }
    }
}

impl SqlCipher4Params {
    /// 校验页参数并计算有效数据区长度 `usable = page_size - reserve`。
    pub fn usable(&self) -> Result<usize> {
        if self.page_size < 512 || !self.page_size.is_power_of_two() || self.page_size > 65536 {
            return Err(WxError::Other(format!(
                "SQLCipher 4 页大小不合法（应为 512..=65536 的 2 的幂）: {}",
                self.page_size
            )));
        }
        if self.reserve < SQLCIPHER4_RESERVE || self.reserve >= self.page_size {
            return Err(WxError::Other(format!(
                "SQLCipher 4 reserve 不合法（至少 {SQLCIPHER4_RESERVE} 字节且小于 page_size）: {}",
                self.reserve
            )));
        }
        let usable = self.page_size - self.reserve;
        if usable < 32 || !usable.is_multiple_of(16) {
            return Err(WxError::Other(format!(
                "SQLCipher 4 有效页长度必须 >=32 且按 16 字节对齐: page_size={} reserve={} usable={usable}",
                self.page_size, self.reserve
            )));
        }
        Ok(usable)
    }
}

/// 标准 SQLCipher 4 密钥输入。
#[derive(Debug, Clone)]
pub enum SqlCipher4Key {
    /// 已派生的 32 字节 raw key（`PRAGMA key = "x'...'"`），跳过主 KDF。
    Raw([u8; 32]),
    /// 口令（需按 `PBKDF2-HMAC-SHA512(passphrase, salt, kdf_iter, 32)` 派生）。
    Passphrase(Vec<u8>),
}

impl SqlCipher4Key {
    /// 解析 64 位十六进制密钥（允许 `0x...`、`x'...'` 以及空白分隔）。
    pub fn parse_hex_key(raw: &str) -> Result<[u8; 32]> {
        let mut s = raw.trim();
        if let Some(inner) = s
            .strip_prefix("x'")
            .or_else(|| s.strip_prefix("X'"))
            .and_then(|v| v.strip_suffix('\''))
        {
            s = inner;
        } else if let Some(inner) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            s = inner;
        }
        let compact: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if compact.len() != 64 {
            return Err(WxError::Other(format!(
                "十六进制 raw key 长度必须为 64 个字符（32 字节），当前 {} 个字符",
                compact.len()
            )));
        }
        let mut key = [0u8; 32];
        for (i, slot) in key.iter_mut().enumerate() {
            let pair = &compact[i * 2..i * 2 + 2];
            *slot = u8::from_str_radix(pair, 16)
                .map_err(|_| WxError::Other(format!("raw key 包含非法十六进制字节: {pair}")))?;
        }
        Ok(key)
    }

    /// 结合文件第 1 页的 16 字节 salt 得到 32 字节 `enc_key`。
    pub fn resolve_enc_key(&self, salt: &[u8; 16], kdf_iter: u32) -> [u8; 32] {
        match self {
            SqlCipher4Key::Raw(k) => *k,
            SqlCipher4Key::Passphrase(pw) => derive_sqlcipher4_enc_key(pw, salt, kdf_iter),
        }
    }
}

/// 解密统计结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecryptStats {
    /// 主库解密并校验的页数
    pub pages: u64,
    /// 从 `-wal` 合并进明文库的已提交帧数
    pub wal_frames: u64,
    /// 最终明文库字节数
    pub bytes: u64,
}

/// 已写入明文快照的 WAL 前缀状态。
///
/// `frames` 只统计最后一个完整提交帧以内的帧（未提交尾部不计），`digest` 是
/// WAL 文件头加这批帧的 SHA-256。增量刷新先核对同盐、长度和前缀摘要，确认
/// WAL 没被重置或改写过旧帧，再从 `frames` 之后解密新提交的帧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlCipher4WalState {
    pub salt1: u32,
    pub salt2: u32,
    pub frames: u64,
    pub bytes: u64,
    pub digest: [u8; 32],
}

/// 一次 WAL 增量推进的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlCipher4WalAdvance {
    /// WAL 前缀一致，但没有新的已提交事务；明文库未改动。
    Unchanged { state: Option<SqlCipher4WalState> },
    /// 已把新提交的帧应用到 `dst`。
    Applied {
        state: SqlCipher4WalState,
        frames_applied: u64,
        final_pages: u64,
    },
    /// WAL 被重置、缩短、盐变化或前缀不一致，不能安全复用旧明文库。
    NeedsFullDecrypt(String),
}

/// 已校验、尚未写入目标文件的 WAL 增量页集。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlCipher4WalUpdate {
    pub state: SqlCipher4WalState,
    pub frames_applied: u64,
    pub final_pages: u64,
    pub pages: Vec<(u32, Vec<u8>)>,
}

/// 只做校验与解密、不碰目标文件的增量计划。实时只读层据此决定原地写回
/// 无借用的缓存快照，或把同样的页集应用到一份新副本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlCipher4WalPlan {
    Unchanged { state: Option<SqlCipher4WalState> },
    Update(SqlCipher4WalUpdate),
    NeedsFullDecrypt(String),
}

#[derive(Debug, Clone, Copy)]
struct ParsedWal {
    salt1: u32,
    salt2: u32,
    committed_frames: usize,
    final_pages: Option<u64>,
    frame_size: usize,
}

/// 零外部新依赖的 PBKDF2-HMAC-SHA512 实现（RFC 2898 / PKCS#5）。
pub fn pbkdf2_hmac_sha512(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    let iters = iterations.max(1);
    // 预计算密码对应的 ipad/opad 压缩状态，避免在 256,000 次迭代里重复做密钥调度。
    let base_mac = HmacSha512::new_from_slice(password).expect("HMAC 任意长度");
    let mut block_idx = 1u32;
    let mut offset = 0usize;

    while offset < out.len() {
        let mut mac = base_mac.clone();
        mac.update(salt);
        mac.update(&block_idx.to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u;

        for _ in 1..iters {
            let mut m = base_mac.clone();
            m.update(&u);
            u = m.finalize().into_bytes();
            for (dst, src) in t.iter_mut().zip(u.iter()) {
                *dst ^= *src;
            }
        }

        let take = (out.len() - offset).min(t.len());
        out[offset..offset + take].copy_from_slice(&t[..take]);
        offset += take;
        block_idx += 1;
    }
}

/// 按标准 SQLCipher 4 规则从口令和 salt 派生 `enc_key`（32 字节）。
pub fn derive_sqlcipher4_enc_key(passphrase: &[u8], salt: &[u8; 16], kdf_iter: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2_hmac_sha512(passphrase, salt, kdf_iter, &mut key);
    key
}

/// 按标准 SQLCipher 4 规则从 `enc_key` 和 salt 派生 `mac_key`（32 字节）。
pub fn derive_sqlcipher4_mac_key(enc_key: &[u8; 32], salt: &[u8; 16]) -> [u8; 32] {
    let mut mac_salt = *salt;
    for b in &mut mac_salt {
        *b ^= SALT_MASK;
    }
    let mut mac_key = [0u8; 32];
    pbkdf2_hmac_sha512(enc_key, &mac_salt, SQLCIPHER4_MAC_KDF_ITER, &mut mac_key);
    mac_key
}

/// 计算标准 SQLCipher 4 单页 HMAC-SHA512：`HMAC(mac_key, ct || iv || pgno_le32)`。
pub fn sqlcipher4_page_hmac(
    mac_key: &[u8; 32],
    ct: &[u8],
    iv: &[u8; 16],
    pgno: u32,
) -> [u8; SQLCIPHER4_HMAC_LEN] {
    let mut mac = HmacSha512::new_from_slice(mac_key).expect("HMAC 任意长度");
    mac.update(ct);
    mac.update(iv);
    mac.update(&pgno.to_le_bytes());
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; SQLCIPHER4_HMAC_LEN];
    out.copy_from_slice(&digest);
    out
}

/// 预计算的单库 AES-256 + HMAC-SHA512 密钥调度：整库或 WAL 多页解密时只展开一次，
/// 避免 500MB 大库在 12.8 万页上重复做 AES 轮密钥扩展与 HMAC ipad/opad 压缩。
struct SqlCipher4KeySchedule {
    aes: aes::Aes256,
    base_mac: HmacSha512,
}

impl SqlCipher4KeySchedule {
    fn new(enc_key: &[u8; 32], mac_key: &[u8; 32]) -> Self {
        Self {
            aes: <aes::Aes256 as aes::cipher::KeyInit>::new(enc_key.into()),
            base_mac: HmacSha512::new_from_slice(mac_key).expect("HMAC 任意长度"),
        }
    }

    fn decrypt_page(
        &self,
        pgno: u32,
        page: &[u8],
        params: &SqlCipher4Params,
        usable: usize,
        out: &mut [u8],
    ) -> Result<()> {
        if page.len() < params.page_size || out.len() < params.page_size {
            return Err(WxError::Other(format!(
                "页缓冲长度不足: page={} out={} 预期>={}",
                page.len(),
                out.len(),
                params.page_size
            )));
        }
        let ct_start = if pgno == 1 { 16 } else { 0 };
        let ct = &page[ct_start..usable];
        let iv_slice = &page[usable..usable + SQLCIPHER4_IV_LEN];
        let stored_mac = &page[usable + SQLCIPHER4_IV_LEN..usable + SQLCIPHER4_RESERVE];
        let mut iv = [0u8; 16];
        iv.copy_from_slice(iv_slice);

        // 先校验 HMAC-SHA512（恒定时间比较），防止用错误密钥或篡改页产出静默脏数据。
        let mut verifier = self.base_mac.clone();
        verifier.update(ct);
        verifier.update(&iv);
        verifier.update(&pgno.to_le_bytes());
        verifier.verify_slice(stored_mac).map_err(|_| {
            WxError::Other(format!(
                "第 {pgno} 页 HMAC-SHA512 校验失败（密钥错误或页面损坏）"
            ))
        })?;

        if pgno == 1 {
            out[..16].copy_from_slice(SQLITE_HEADER);
        }
        out[ct_start..usable].copy_from_slice(ct);
        Aes256CbcDec::inner_iv_init(self.aes.clone(), (&iv).into())
            .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut out[ct_start..usable])
            .map_err(|_| WxError::Other(format!("第 {pgno} 页 AES-256-CBC 解密失败")))?;

        if pgno == 1 {
            if &out[16..32] == SQLITE_HEADER {
                return Err(WxError::Other(
                    "第 1 页布局异常：salt 之后出现重复 SQLite 文件头".into(),
                ));
            }
            let hdr_ps = u16::from_be_bytes([out[16], out[17]]);
            let decoded_ps = if hdr_ps == 1 {
                65536usize
            } else {
                hdr_ps as usize
            };
            if decoded_ps != params.page_size {
                return Err(WxError::Other(format!(
                    "第 1 页解密后页大小不匹配: header={decoded_ps} params={}",
                    params.page_size
                )));
            }
        }

        // 末尾 reserve 区域清零，保持整页长度等于 page_size。
        out[usable..params.page_size].fill(0);
        Ok(())
    }
}

/// 校验并解密标准 SQLCipher 4 的单个页面。
///
/// - `pgno` 为 1-indexed 页号。
/// - `page` 长度必须等于 `params.page_size`。
/// - `out` 至少需要 `params.page_size` 字节，结果保留页大小对齐（末尾 `reserve` 字节填 0）。
pub fn decrypt_sqlcipher4_page(
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    pgno: u32,
    page: &[u8],
    params: &SqlCipher4Params,
    out: &mut [u8],
) -> Result<()> {
    let usable = params.usable()?;
    let sched = SqlCipher4KeySchedule::new(enc_key, mac_key);
    sched.decrypt_page(pgno, page, params, usable, out)
}

/// 单块 AES 快速初筛标准 SQLCipher 4 候选 `enc_key`（零 HMAC，约 10 倍加速）。
///
/// 第 1 页偏移 `16..32` 解密后的 SQLite 文件头包含 6 个固定常量字节：
/// - `[0..2]` = `page_size`（大端 u16，65536 记为 1）
/// - `[4]`    = `reserve`（标准 SQLCipher 4 为 80）
/// - `[5..8]` = `[64, 32, 32]`（嵌入负载比例固定常量）
///
/// 误报率仅 `1 / 2^48`；命中后再用 [`verify_sqlcipher4_page1`] 做完整 HMAC-SHA512 确认。
pub fn fast_check_sqlcipher4_header(
    enc_key: &[u8; 32],
    page1: &[u8],
    params: &SqlCipher4Params,
) -> bool {
    use aes::cipher::{BlockDecrypt, KeyInit};
    if page1.len() < params.page_size {
        return false;
    }
    let usable = match params.page_size.checked_sub(params.reserve) {
        Some(u) if u >= 32 => u,
        _ => return false,
    };
    let Ok(aes) = aes::Aes256::new_from_slice(enc_key) else {
        return false;
    };
    let mut block = [0u8; 16];
    block.copy_from_slice(&page1[16..32]);
    aes.decrypt_block((&mut block).into());
    let iv = &page1[usable..usable + SQLCIPHER4_IV_LEN];
    for i in 0..8 {
        block[i] ^= iv[i];
    }
    let expected_ps = if params.page_size == 65536 {
        1u16
    } else {
        params.page_size as u16
    };
    let ps_bytes = expected_ps.to_be_bytes();
    block[0] == ps_bytes[0]
        && block[1] == ps_bytes[1]
        && block[4] == params.reserve as u8
        && block[5] == 64
        && block[6] == 32
        && block[7] == 32
}

/// 验证标准 SQLCipher 4 第 1 页是否匹配给定 `enc_key`（HMAC-SHA512 + 页大小双重校验）。
pub fn verify_sqlcipher4_page1(
    enc_key: &[u8; 32],
    page1: &[u8],
    params: &SqlCipher4Params,
) -> bool {
    if page1.len() < params.page_size {
        return false;
    }
    let Ok(salt): std::result::Result<[u8; 16], _> = page1[..16].try_into() else {
        return false;
    };
    let mac_key = derive_sqlcipher4_mac_key(enc_key, &salt);
    if params.page_size == DEFAULT_PAGE_SIZE {
        let mut stack_out = [0u8; DEFAULT_PAGE_SIZE];
        decrypt_sqlcipher4_page(
            enc_key,
            &mac_key,
            1,
            &page1[..DEFAULT_PAGE_SIZE],
            params,
            &mut stack_out,
        )
        .is_ok()
    } else {
        let mut out = vec![0u8; params.page_size];
        decrypt_sqlcipher4_page(
            enc_key,
            &mac_key,
            1,
            &page1[..params.page_size],
            params,
            &mut out,
        )
        .is_ok()
    }
}

/// 临时输出文件进程内唯一序号：避免同进程并发解密撞名后互相删文件。
static TMP_OUTPUT_SEQ: AtomicU64 = AtomicU64::new(0);

/// 临时输出文件清理守卫：只在 `create_new` 成功后武装，避免误删撞名预置文件或其它线程的文件。
struct TmpOutputGuard {
    path: std::path::PathBuf,
    armed: bool,
}

impl Drop for TmpOutputGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 按标准 SQLCipher 4 流式解密数据库文件，并可选合并同目录 `<src>-wal` 的已提交帧。
///
/// 安全约束：
/// - 若 `dst` 已存在则拒绝覆盖（避免误删用户文件）。
/// - 先写入同目录临时文件，全部页（及 WAL 帧）HMAC 校验通过后再原子改名发布。
pub fn decrypt_sqlcipher4_database(
    src: &Path,
    dst: &Path,
    key: &SqlCipher4Key,
    params: &SqlCipher4Params,
    merge_wal: bool,
) -> Result<DecryptStats> {
    decrypt_sqlcipher4_database_tracked(src, dst, key, params, merge_wal).map(|(stats, _)| stats)
}

/// 与 [`decrypt_sqlcipher4_database`] 相同，同时返回已合并 WAL 的增量状态，
/// 供实时只读层下次只解密新提交的帧。没有合并到任何帧时状态为 `None`。
pub fn decrypt_sqlcipher4_database_tracked(
    src: &Path,
    dst: &Path,
    key: &SqlCipher4Key,
    params: &SqlCipher4Params,
    merge_wal: bool,
) -> Result<(DecryptStats, Option<SqlCipher4WalState>)> {
    decrypt_sqlcipher4_database_tracked_inner(src, dst, key, params, merge_wal, true)
}

/// 供 `live_read` 临时只读快照使用的版本：跳过 `sync_all()`（`FlushFileBuffers`）。
///
/// 临时快照位于 `%TEMP%\wxlink-read-*` 且进程退出时即删，不需要落盘持久性，
/// 省去每个分片重建时的一次强制刷盘等待。用户导出路径仍走公开函数并执行 `sync_all()`。
pub(crate) fn decrypt_sqlcipher4_database_tracked_ephemeral(
    src: &Path,
    dst: &Path,
    key: &SqlCipher4Key,
    params: &SqlCipher4Params,
    merge_wal: bool,
) -> Result<(DecryptStats, Option<SqlCipher4WalState>)> {
    decrypt_sqlcipher4_database_tracked_inner(src, dst, key, params, merge_wal, false)
}

fn decrypt_sqlcipher4_database_tracked_inner(
    src: &Path,
    dst: &Path,
    key: &SqlCipher4Key,
    params: &SqlCipher4Params,
    merge_wal: bool,
    sync_disk: bool,
) -> Result<(DecryptStats, Option<SqlCipher4WalState>)> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let usable = params.usable()?;
    if dst.exists() {
        return Err(WxError::Other(format!(
            "输出文件已存在，拒绝覆盖: {}（请先删除或换一个路径）",
            dst.display()
        )));
    }
    let src_len = std::fs::metadata(src)
        .map_err(|e| WxError::Other(format!("读取源文件信息失败 {}: {e}", src.display())))?
        .len();
    if src_len < params.page_size as u64 {
        return Err(WxError::Other(format!(
            "加密库文件过短（{} 字节 < 单页 {} 字节）",
            src_len, params.page_size
        )));
    }
    if src_len % params.page_size as u64 != 0 {
        return Err(WxError::Other(format!(
            "加密库文件大小 ({src_len}) 不是页大小 ({}) 的整数倍",
            params.page_size
        )));
    }

    // 追加后缀而不是替换扩展名，避免同目录 out / out.db / out.sqlite 映射到同一个临时路径；
    // 序号加纳秒避免进程内并发撞名或崩溃残留 PID 复用撞上旧文件。
    let seq = TMP_OUTPUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut tmp_name = dst.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}-{seq}-{nanos}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp_name);

    // 守卫必须先于 writer 声明：逆序析构保证出错返回时 writer 先关闭句柄再删文件（Windows 文件被占用时删不掉）。
    // open 本身失败（含 AlreadyExists）时 guard 尚未 armed，绝不误删别人预置的同名文件。
    let mut guard = TmpOutputGuard {
        path: tmp.clone(),
        armed: false,
    };
    let mut reader = std::fs::File::open(src)
        .map_err(|e| WxError::Other(format!("打开源文件失败 {}: {e}", src.display())))?;
    let mut writer = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&tmp)
        .map_err(|e| WxError::Other(format!("创建临时输出文件失败 {}: {e}", tmp.display())))?;
    guard.armed = true;

    let page_count = src_len / params.page_size as u64;
    const BATCH_PAGES: usize = 128;
    let page_size = params.page_size;
    let mut enc_buf = vec![0u8; BATCH_PAGES * page_size];
    let mut plain_buf = vec![0u8; BATCH_PAGES * page_size];

    // 先读第 1 页提取 salt 派生密钥；后续按 128 页（默认 512KB）一批读写，避免每 4KB 一次 Win32 syscall。
    reader
        .read_exact(&mut enc_buf[..page_size])
        .map_err(|e| WxError::Other(format!("读取第 1 页失败: {e}")))?;
    let salt: [u8; 16] = enc_buf[..16]
        .try_into()
        .map_err(|_| WxError::Other("提取第 1 页 salt 失败".into()))?;
    let enc_key = key.resolve_enc_key(&salt, params.kdf_iter);
    let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);
    let sched = SqlCipher4KeySchedule::new(&enc_key, &mac_key);

    sched.decrypt_page(
        1,
        &enc_buf[..page_size],
        params,
        usable,
        &mut plain_buf[..page_size],
    )?;
    writer
        .write_all(&plain_buf[..page_size])
        .map_err(|e| WxError::Other(format!("写入第 1 页失败: {e}")))?;

    let mut pgno: u64 = 2;
    while pgno <= page_count {
        let n_pages = (page_count - pgno + 1).min(BATCH_PAGES as u64) as usize;
        let batch_bytes = n_pages * page_size;
        reader
            .read_exact(&mut enc_buf[..batch_bytes])
            .map_err(|e| WxError::Other(format!("读取第 {pgno} 页起 {n_pages} 页批次失败: {e}")))?;
        for i in 0..n_pages {
            let cur_pgno = (pgno + i as u64) as u32;
            let off = i * page_size;
            sched.decrypt_page(
                cur_pgno,
                &enc_buf[off..off + page_size],
                params,
                usable,
                &mut plain_buf[off..off + page_size],
            )?;
        }
        writer
            .write_all(&plain_buf[..batch_bytes])
            .map_err(|e| WxError::Other(format!("写入第 {pgno} 页起 {n_pages} 页批次失败: {e}")))?;
        pgno += n_pages as u64;
    }

    let mut wal_frames = 0u64;
    let mut final_pages = page_count;
    let mut wal_state = None;
    if merge_wal {
        let wal_path = {
            let mut os = src.as_os_str().to_os_string();
            os.push("-wal");
            std::path::PathBuf::from(os)
        };
        if wal_path.is_file() {
            let (merged, db_pages, state) =
                apply_sqlcipher4_wal(&wal_path, &sched, params, usable, &mut writer)?;
            wal_frames = merged;
            wal_state = state;
            if let Some(n) = db_pages {
                final_pages = n;
                writer
                    .set_len(final_pages * page_size as u64)
                    .map_err(|e| WxError::Other(format!("截断输出库失败: {e}")))?;
            }
        }
    }

    // 保留 header[20] = params.reserve 让 SQLite 按同样可用页尺寸解析内部 cell 偏移。
    writer
        .seek(SeekFrom::End(0))
        .map_err(|e| WxError::Other(format!("定位输出文件失败: {e}")))?;
    writer
        .flush()
        .map_err(|e| WxError::Other(format!("刷新输出文件失败: {e}")))?;
    if sync_disk {
        // std File 的 flush 不落盘，必须 sync_all 确认数据写入磁盘后再 rename 发布，避免崩溃后留下空壳库。
        writer
            .sync_all()
            .map_err(|e| WxError::Other(format!("同步输出文件到磁盘失败: {e}")))?;
    }
    drop(writer);

    std::fs::rename(&tmp, dst).map_err(|e| {
        WxError::Other(format!(
            "发布输出文件失败 {} -> {}: {e}",
            tmp.display(),
            dst.display()
        ))
    })?;
    guard.armed = false;

    Ok((
        DecryptStats {
            pages: page_count,
            wal_frames,
            bytes: final_pages * page_size as u64,
        },
        wal_state,
    ))
}

/// 顺序读满 `buf` 返回 `Ok(true)`；中途 EOF（如 WAL 被并发截断）返回 `Ok(false)` 交由调用方回退，不 panic。
fn read_full_or_eof<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(WxError::Other(format!("读取 WAL 失败: {e}"))),
        }
    }
    Ok(true)
}

/// 流式扫描 WAL 结构：只解析 32B 头与每帧 24B 帧头，页体按需跳过（`apply_sqlcipher4_wal`
/// 第一遍）或边读边算 SHA-256（`plan_sqlcipher4_wal` 单遍消除第二遍重读）。
/// 扫描帧数以打开时的 `file_len` 快照为上限，避免读取过程中 WAL 增长导致边界漂移。
struct ParsedWalWithDigests {
    parsed: ParsedWal,
    prev_digest: Option<[u8; 32]>,
    committed_digest: Option<[u8; 32]>,
}

fn parse_sqlcipher4_wal_stream_skip_bodies(
    reader: &mut std::io::BufReader<std::fs::File>,
    file_len: u64,
    params: &SqlCipher4Params,
) -> Result<Option<ParsedWal>> {
    if file_len < 32 {
        return Ok(None);
    }
    let mut hdr = [0u8; 32];
    if !read_full_or_eof(reader, &mut hdr)? {
        return Ok(None);
    }
    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if magic != 0x377f_0682 && magic != 0x377f_0683 {
        return Err(WxError::Other(format!("WAL magic 无效: {magic:#X}")));
    }
    let wal_ps = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if wal_ps != params.page_size {
        return Err(WxError::Other(format!(
            "WAL 页大小 ({wal_ps}) 与主库 ({}) 不一致",
            params.page_size
        )));
    }
    let salt1 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let salt2 = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    let frame_size = 24 + params.page_size;
    let total_frames = ((file_len - 32) / frame_size as u64) as usize;
    let mut last_commit_idx: Option<usize> = None;
    let mut final_pages = None;
    let mut fhdr = [0u8; 24];
    let page_skip = params.page_size as i64;
    for i in 0..total_frames {
        if !read_full_or_eof(reader, &mut fhdr)? {
            break;
        }
        let pgno = u32::from_be_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
        let db_size = u32::from_be_bytes([fhdr[4], fhdr[5], fhdr[6], fhdr[7]]);
        let s1 = u32::from_be_bytes([fhdr[8], fhdr[9], fhdr[10], fhdr[11]]);
        let s2 = u32::from_be_bytes([fhdr[12], fhdr[13], fhdr[14], fhdr[15]]);
        if s1 != salt1 || s2 != salt2 || pgno == 0 {
            break;
        }
        // 页体在第二遍顺序解密并校验 HMAC/SHA-256 时才消费，这里直接 seek_relative 跳过。
        if reader.seek_relative(page_skip).is_err() {
            break;
        }
        if db_size != 0 {
            last_commit_idx = Some(i);
            final_pages = Some(db_size as u64);
        }
    }
    Ok(Some(ParsedWal {
        salt1,
        salt2,
        committed_frames: last_commit_idx.map_or(0, |i| i + 1),
        final_pages,
        frame_size,
    }))
}

/// 单遍扫描 WAL 结构并同步计算旧前缀（若给定 `prev_frames`）与最新提交前缀的 SHA-256。
fn parse_sqlcipher4_wal_stream_hashed(
    reader: &mut std::io::BufReader<std::fs::File>,
    file_len: u64,
    params: &SqlCipher4Params,
    page_scratch: &mut [u8],
    prev_frames: Option<u64>,
) -> Result<Option<ParsedWalWithDigests>> {
    if file_len < 32 || page_scratch.len() < params.page_size {
        return Ok(None);
    }
    let mut hdr = [0u8; 32];
    if !read_full_or_eof(reader, &mut hdr)? {
        return Ok(None);
    }
    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if magic != 0x377f_0682 && magic != 0x377f_0683 {
        return Err(WxError::Other(format!("WAL magic 无效: {magic:#X}")));
    }
    let wal_ps = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if wal_ps != params.page_size {
        return Err(WxError::Other(format!(
            "WAL 页大小 ({wal_ps}) 与主库 ({}) 不一致",
            params.page_size
        )));
    }
    let salt1 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let salt2 = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    let frame_size = 24 + params.page_size;
    let total_frames = ((file_len - 32) / frame_size as u64) as usize;
    let mut hasher = Sha256::new();
    hasher.update(hdr);
    let mut prev_digest: Option<[u8; 32]> = None;
    let mut committed_digest: Option<[u8; 32]> = None;
    let mut last_commit_idx: Option<usize> = None;
    let mut final_pages = None;
    let mut fhdr = [0u8; 24];
    for i in 0..total_frames {
        if !read_full_or_eof(reader, &mut fhdr)? {
            break;
        }
        let pgno = u32::from_be_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
        let db_size = u32::from_be_bytes([fhdr[4], fhdr[5], fhdr[6], fhdr[7]]);
        let s1 = u32::from_be_bytes([fhdr[8], fhdr[9], fhdr[10], fhdr[11]]);
        let s2 = u32::from_be_bytes([fhdr[12], fhdr[13], fhdr[14], fhdr[15]]);
        if s1 != salt1 || s2 != salt2 || pgno == 0 {
            break;
        }
        if !read_full_or_eof(reader, &mut page_scratch[..params.page_size])? {
            break;
        }
        hasher.update(fhdr);
        hasher.update(&page_scratch[..params.page_size]);
        let frames_so_far = (i + 1) as u64;
        if prev_frames == Some(frames_so_far) {
            let mut d = [0u8; 32];
            d.copy_from_slice(&hasher.clone().finalize());
            prev_digest = Some(d);
        }
        if db_size != 0 {
            last_commit_idx = Some(i);
            final_pages = Some(db_size as u64);
            let mut d = [0u8; 32];
            d.copy_from_slice(&hasher.clone().finalize());
            committed_digest = Some(d);
        }
    }
    Ok(Some(ParsedWalWithDigests {
        parsed: ParsedWal {
            salt1,
            salt2,
            committed_frames: last_commit_idx.map_or(0, |i| i + 1),
            final_pages,
            frame_size,
        },
        prev_digest,
        committed_digest,
    }))
}

fn write_wal_frames(
    dst: &mut std::fs::File,
    params: &SqlCipher4Params,
    pages: &[(u32, Vec<u8>)],
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    for (pgno, plain) in pages {
        dst.seek(SeekFrom::Start(
            (*pgno as u64 - 1) * params.page_size as u64,
        ))
        .map_err(|e| WxError::Other(format!("定位目标页 {pgno} 失败: {e}")))?;
        dst.write_all(plain)
            .map_err(|e| WxError::Other(format!("写入 WAL 页 {pgno} 失败: {e}")))?;
    }
    Ok(())
}

/// 读取 `<src>-wal`，将最后一个完整提交事务前的所有匹配 salt 帧解密写回明文库，
/// 并返回已应用前缀状态供后续增量刷新使用。
///
/// 流式两遍（结构扫描 + 边算 SHA-256 边解密写盘），峰值内存只占 O(page_size)。
/// 调用方传入的是未发布的私有临时库，中途 HMAC 失败立即返回 Err 由外层守卫清理临时文件。
fn apply_sqlcipher4_wal(
    wal_path: &Path,
    sched: &SqlCipher4KeySchedule,
    params: &SqlCipher4Params,
    usable: usize,
    dst: &mut std::fs::File,
) -> Result<(u64, Option<u64>, Option<SqlCipher4WalState>)> {
    use std::io::{BufReader, Seek, SeekFrom};

    let file = std::fs::File::open(wal_path)
        .map_err(|e| WxError::Other(format!("打开 WAL 失败 {}: {e}", wal_path.display())))?;
    let file_len = file
        .metadata()
        .map_err(|e| WxError::Other(format!("读取 WAL 信息失败 {}: {e}", wal_path.display())))?
        .len();
    if file_len < 32 {
        return Ok((0, None, None));
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let Some(parsed) = parse_sqlcipher4_wal_stream_skip_bodies(&mut reader, file_len, params)?
    else {
        return Ok((0, None, None));
    };
    if parsed.committed_frames == 0 {
        return Ok((0, None, None));
    }

    let start_pos = reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| WxError::Other(format!("定位 WAL 文件头失败: {e}")))?;
    if start_pos != 0 {
        return Err(WxError::Other(format!("WAL 定位起点异常: {start_pos}")));
    }
    let mut hdr = [0u8; 32];
    if !read_full_or_eof(&mut reader, &mut hdr)? {
        return Err(WxError::Other("读取 WAL 文件头时文件缩短".into()));
    }
    // 顺序读帧的同时把原始帧字节喂给同一个 SHA-256，前缀摘要无需再扫一遍 WAL。
    let mut page = vec![0u8; params.page_size];
    let mut plain = vec![0u8; params.page_size];
    let mut hasher = Sha256::new();
    hasher.update(hdr);
    let mut fhdr = [0u8; 24];
    for _ in 0..parsed.committed_frames {
        if !read_full_or_eof(&mut reader, &mut fhdr)? {
            return Err(WxError::Other("读取 WAL 帧头时文件缩短".into()));
        }
        if !read_full_or_eof(&mut reader, &mut page)? {
            return Err(WxError::Other("读取 WAL 页体时文件缩短".into()));
        }
        hasher.update(fhdr);
        hasher.update(&page);
        let pgno = u32::from_be_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
        if pgno == 0 {
            return Err(WxError::Other("WAL 已提交帧页号不能为 0".into()));
        }
        sched.decrypt_page(pgno, &page, params, usable, &mut plain)?;
        dst.seek(SeekFrom::Start((pgno as u64 - 1) * params.page_size as u64))
            .map_err(|e| WxError::Other(format!("定位目标页 {pgno} 失败: {e}")))?;
        dst.write_all(&plain)
            .map_err(|e| WxError::Other(format!("写入 WAL 页 {pgno} 失败: {e}")))?;
    }
    // 所有 read_full_or_eof 均从偏移 0 顺序读满固定长度，逻辑消费位置必等于已提交前缀长度；
    // 不用 BufReader 底层物理位置核对，避免预读缓冲把位置算大。
    let prefix_bytes = 32 + (parsed.committed_frames as u64) * (parsed.frame_size as u64);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&hasher.finalize());
    let state = SqlCipher4WalState {
        salt1: parsed.salt1,
        salt2: parsed.salt2,
        frames: parsed.committed_frames as u64,
        bytes: prefix_bytes,
        digest,
    };
    Ok((
        parsed.committed_frames as u64,
        parsed.final_pages,
        Some(state),
    ))
}

/// 校验并解出同一个 WAL 中新增的已提交帧，但不写目标文件。
///
/// 只有旧 WAL 前缀完整匹配时才复用旧明文：盐必须一致、长度不能缩短、
/// `[0..previous.bytes]` 的 SHA-256 必须相同。否则返回 `NeedsFullDecrypt`，
/// 调用方应丢弃这份副本，重新解密主库加 WAL。所有新帧先解密到内存并逐个
/// 通过 HMAC 校验，之后调用方才可以写目标（调用方原地写回前依赖该契约备份旧页）。
pub fn plan_sqlcipher4_wal(
    wal_path: &Path,
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    params: &SqlCipher4Params,
    previous: Option<&SqlCipher4WalState>,
) -> Result<SqlCipher4WalPlan> {
    use std::io::{BufReader, Seek, SeekFrom};

    let usable = params.usable()?;
    let file = match std::fs::File::open(wal_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(match previous {
                Some(_) => SqlCipher4WalPlan::NeedsFullDecrypt("WAL 已消失".into()),
                None => SqlCipher4WalPlan::Unchanged { state: None },
            });
        }
        Err(e) => {
            return Err(WxError::Other(format!(
                "读取 WAL {} 失败: {e}",
                wal_path.display()
            )));
        }
    };
    // 以打开时的长度快照限定扫描与摘要边界；读取过程中 WAL 追加更多字节也不会被误扫进来。
    let file_len = file
        .metadata()
        .map_err(|e| WxError::Other(format!("读取 WAL {} 信息失败: {e}", wal_path.display())))?
        .len();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut page_buf = vec![0u8; params.page_size];
    let prev_frames = previous.map(|p| p.frames).filter(|&f| f > 0);
    let scanned = match parse_sqlcipher4_wal_stream_hashed(
        &mut reader,
        file_len,
        params,
        &mut page_buf,
        prev_frames,
    ) {
        Ok(Some(scanned)) => scanned,
        Ok(None) => {
            return Ok(match previous {
                Some(_) => SqlCipher4WalPlan::NeedsFullDecrypt("WAL 短于文件头".into()),
                None => SqlCipher4WalPlan::Unchanged { state: None },
            });
        }
        Err(e) => {
            return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(format!(
                "WAL 无法解析: {e}"
            )));
        }
    };
    let parsed = scanned.parsed;
    let committed_bytes = 32 + (parsed.committed_frames as u64) * (parsed.frame_size as u64);

    let (start_frame, final_pages, state) = match previous {
        None => {
            if parsed.committed_frames == 0 {
                return Ok(SqlCipher4WalPlan::Unchanged { state: None });
            }
            let Some(digest) = scanned.committed_digest else {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "读取 WAL 提交前缀时文件长度变化".into(),
                ));
            };
            let Some(final_pages) = parsed.final_pages else {
                return Err(WxError::Other("WAL 缺少提交页数".into()));
            };
            let state = SqlCipher4WalState {
                salt1: parsed.salt1,
                salt2: parsed.salt2,
                frames: parsed.committed_frames as u64,
                bytes: committed_bytes,
                digest,
            };
            (0, final_pages, state)
        }
        Some(prev) => {
            if prev.salt1 != parsed.salt1 || prev.salt2 != parsed.salt2 {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "WAL salt 已变化（可能已重置）".into(),
                ));
            }
            if prev.frames == 0
                || prev.frames > parsed.committed_frames as u64
                || prev.bytes > committed_bytes
                || file_len < prev.bytes
            {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "WAL 已缩短或提交帧数回退".into(),
                ));
            }
            let Some(prev_digest) = scanned.prev_digest else {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "读取 WAL 前缀时文件长度变化".into(),
                ));
            };
            if prev_digest != prev.digest {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "WAL 已应用前缀摘要不一致".into(),
                ));
            }
            if prev.frames == parsed.committed_frames as u64 {
                return Ok(SqlCipher4WalPlan::Unchanged {
                    state: Some(SqlCipher4WalState {
                        salt1: parsed.salt1,
                        salt2: parsed.salt2,
                        frames: prev.frames,
                        bytes: prev.bytes,
                        digest: prev_digest,
                    }),
                });
            }
            let Some(digest) = scanned.committed_digest else {
                return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                    "读取 WAL 新增前缀时文件长度变化".into(),
                ));
            };
            let Some(final_pages) = parsed.final_pages else {
                return Err(WxError::Other("WAL 缺少提交页数".into()));
            };
            let state = SqlCipher4WalState {
                salt1: parsed.salt1,
                salt2: parsed.salt2,
                frames: parsed.committed_frames as u64,
                bytes: committed_bytes,
                digest,
            };
            (prev.frames as usize, final_pages, state)
        }
    };

    // 新帧密文逐帧流式读取到复用缓冲；仍在返回前全部解出并通过 HMAC，写目标前失败不会半更新明文库。
    // 同一 pgno 出现多帧时逐帧验证 HMAC，但仅保留最新一帧明文（原地复用 Vec 缓冲），避免重复落盘与内存膨胀。
    let sched = SqlCipher4KeySchedule::new(enc_key, mac_key);
    let new_start_offset = 32 + (start_frame as u64) * (parsed.frame_size as u64);
    let seek_pos = reader
        .seek(SeekFrom::Start(new_start_offset))
        .map_err(|e| WxError::Other(format!("定位 WAL 新帧失败: {e}")))?;
    if seek_pos != new_start_offset {
        return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
            "定位 WAL 新帧起始位置异常".into(),
        ));
    }
    let new_frame_count = parsed.committed_frames - start_frame;
    let mut pages: Vec<(u32, Vec<u8>)> = Vec::with_capacity(new_frame_count.min(256));
    let mut pgno_slot: HashMap<u32, usize> = HashMap::with_capacity(new_frame_count.min(256));
    let mut fhdr = [0u8; 24];
    let mut frames_read = 0usize;
    for _ in start_frame..parsed.committed_frames {
        let ok_hdr = read_full_or_eof(&mut reader, &mut fhdr)?;
        let ok_page = ok_hdr && read_full_or_eof(&mut reader, &mut page_buf)?;
        if !ok_page {
            return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                "读取 WAL 新提交帧时文件缩短".into(),
            ));
        }
        let pgno = u32::from_be_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
        if pgno == 0 {
            return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
                "WAL 新提交帧页号异常".into(),
            ));
        }
        if let Some(&slot) = pgno_slot.get(&pgno) {
            sched.decrypt_page(pgno, &page_buf, params, usable, &mut pages[slot].1)?;
        } else {
            let mut plain = vec![0u8; params.page_size];
            sched.decrypt_page(pgno, &page_buf, params, usable, &mut plain)?;
            let slot = pages.len();
            pages.push((pgno, plain));
            pgno_slot.insert(pgno, slot);
        }
        frames_read += 1;
    }
    // 从已核对的 seek_pos 起每帧精确消费 frame_size 字节，累计末尾逻辑位置必须等于 committed_bytes。
    let end_pos = new_start_offset + (frames_read as u64) * (parsed.frame_size as u64);
    if end_pos != committed_bytes {
        return Ok(SqlCipher4WalPlan::NeedsFullDecrypt(
            "WAL 新帧读取末尾位置异常".into(),
        ));
    }

    Ok(SqlCipher4WalPlan::Update(SqlCipher4WalUpdate {
        state,
        frames_applied: new_frame_count as u64,
        final_pages,
        pages,
    }))
}

/// 把已经校验过的增量页集写入目标明文库，并按提交帧声明的页数截断。
pub fn apply_sqlcipher4_wal_update(
    dst: &mut std::fs::File,
    params: &SqlCipher4Params,
    update: &SqlCipher4WalUpdate,
) -> Result<()> {
    write_wal_frames(dst, params, &update.pages)?;
    dst.set_len(update.final_pages * params.page_size as u64)
        .map_err(|e| WxError::Other(format!("截断增量目标库失败: {e}")))?;
    dst.flush()
        .map_err(|e| WxError::Other(format!("刷新增量目标库失败: {e}")))
}

/// 把同一个 WAL 中新增的已提交帧应用到已有的明文快照副本。
///
/// 内部拆成 [`plan_sqlcipher4_wal`] 和 [`apply_sqlcipher4_wal_update`]；直接
/// 调用时只适合写临时副本，实时只读层用自己的原地/复制策略。
pub fn advance_sqlcipher4_wal(
    wal_path: &Path,
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    params: &SqlCipher4Params,
    dst: &mut std::fs::File,
    previous: Option<&SqlCipher4WalState>,
) -> Result<SqlCipher4WalAdvance> {
    match plan_sqlcipher4_wal(wal_path, enc_key, mac_key, params, previous)? {
        SqlCipher4WalPlan::Unchanged { state } => Ok(SqlCipher4WalAdvance::Unchanged { state }),
        SqlCipher4WalPlan::NeedsFullDecrypt(reason) => {
            Ok(SqlCipher4WalAdvance::NeedsFullDecrypt(reason))
        }
        SqlCipher4WalPlan::Update(update) => {
            apply_sqlcipher4_wal_update(dst, params, &update)?;
            Ok(SqlCipher4WalAdvance::Applied {
                state: update.state,
                frames_applied: update.frames_applied,
                final_pages: update.final_pages,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 性能基准：测单候选验证耗时。
    #[test]
    #[ignore]
    fn bench_verify_speed() {
        let key = [0x42u8; 32];
        let mut head = vec![0u8; 48];
        for (i, b) in head.iter_mut().enumerate() {
            *b = (i * 7) as u8;
        }
        let fast = Combo {
            salt_mask: true,
            iv_src: IvSrc::Mac,
            sep: Some(0x01),
            tail: false,
        };

        let n = 100_000u32;
        let t0 = std::time::Instant::now();
        for i in 0..n {
            let mut k = key;
            k[0] = (i & 0xff) as u8;
            k[1] = ((i >> 8) & 0xff) as u8;
            let _ = verify_combo(&k, &head, fast);
        }
        let dt = t0.elapsed();
        println!(
            "ONE-COMBO: {} iters / {:?} = {:.0} ns each",
            n,
            dt,
            dt.as_nanos() as f64 / n as f64
        );

        let t1 = std::time::Instant::now();
        for i in 0..n {
            let mut k = key;
            k[0] = (i & 0xff) as u8;
            k[1] = ((i >> 8) & 0xff) as u8;
            let _ = brute_combo(&k, &head);
        }
        let dt1 = t1.elapsed();
        println!(
            "24-COMBO: {} iters / {:?} = {:.0} ns each",
            n,
            dt1,
            dt1.as_nanos() as f64 / n as f64
        );
    }

    /// **穷举组合的自洽测试**：对每个 combo 自己加密再验证。
    ///
    /// 24 个组合全过，说明参数空间的实现没有低级错误。
    #[test]
    fn every_combo_roundtrips() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let key = [0x42u8; 32];
        let salt = [0x11u8; 16];
        let combos = all_combos();
        assert_eq!(combos.len(), 24, "组合数应为 2*2*3*2");

        for c in combos {
            let (_, iv) = derive_combo(&key, &salt, c);
            let mut buf = SQLITE_HEADER.to_vec();
            let enc = Enc::new((&key).into(), (&iv).into());
            enc.encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut buf, 16)
                .expect("加密 16 字节");
            let mut head = salt.to_vec();
            head.extend_from_slice(&buf);

            assert!(
                verify_combo(&key, &head, c),
                "组合 {} 自己加密的自己认不出",
                c.describe()
            );
            assert!(
                !verify_combo(&[0x43u8; 32], &head, c),
                "组合 {} 错误密钥通过了",
                c.describe()
            );
        }
    }

    /// **自洽性测试**：自己加密再用自己验证。
    ///
    /// 这个测试能抓出 AES/KDF 实现里的低级错误（比如 IV 用错、字节序搞反）。
    /// 它不能证明「和 SQLCipher 规范一致」，但能证明「实现不矛盾」。
    #[test]
    fn roundtrip_encrypt_then_verify() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let key = [0x42u8; 32];
        let salt = [0x11u8; 16];

        for v in KdfVariant::ALL {
            let (_, iv, aes_key) = derive(&key, &salt, v);
            // 加密 SQLite 头（16 字节，正好一个块）
            let mut buf = SQLITE_HEADER.to_vec();
            let enc = Enc::new((&aes_key).into(), (&iv).into());
            enc.encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut buf, 16)
                .expect("加密 16 字节");

            // 拼成「文件头」：salt || 密文
            let mut head = salt.to_vec();
            head.extend_from_slice(&buf);

            // 用 verify_key 应该能认出来
            let got = verify_key(&key, &head, v);
            assert!(got.is_some(), "变体 {v:?} 自己加密的自己认不出");

            // 错误密钥必须失败
            assert!(
                verify_key(&[0x43u8; 32], &head, v).is_none(),
                "变体 {v:?} 错误密钥居然通过了"
            );
        }
    }

    /// **穷举组合的自洽测试**：对每个 combo 自己加密再验证。
    #[test]
    fn iv_depends_on_salt() {
        let key = [0x42u8; 32];
        for v in KdfVariant::ALL {
            assert_ne!(
                derive(&key, &[0xAA; 16], v).1,
                derive(&key, &[0xBB; 16], v).1,
                "{v:?}"
            );
        }
    }

    #[test]
    fn sqlite_header_constant() {
        assert_eq!(SQLITE_HEADER.len(), 16);
        assert_eq!(&SQLITE_HEADER[..6], b"SQLite");
        assert_eq!(SQLITE_HEADER[15], 0);
    }

    #[test]
    fn derive_is_deterministic() {
        let key = [7u8; 32];
        let salt = [9u8; 16];
        for v in KdfVariant::ALL {
            let a = derive(&key, &salt, v);
            let b = derive(&key, &salt, v);
            assert_eq!(a.0, b.0, "{v:?}");
            assert_eq!(a.1, b.1, "{v:?}");
        }
    }

    #[test]
    fn variants_produce_different_ivs() {
        let key = [7u8; 32];
        let salt = [9u8; 16];
        let ivs: Vec<[u8; 16]> = KdfVariant::ALL
            .iter()
            .map(|v| derive(&key, &salt, *v).1)
            .collect();
        // 至少要有两种不同结果，否则变体没意义
        assert!(ivs.windows(2).any(|w| w[0] != w[1]), "变体产生了相同 IV");
    }

    #[test]
    fn different_salt_gives_different_iv() {
        let key = [7u8; 32];
        for v in KdfVariant::ALL {
            assert_ne!(
                derive(&key, &[1u8; 16], v).1,
                derive(&key, &[2u8; 16], v).1,
                "{v:?}"
            );
        }
    }

    #[test]
    fn wrong_key_fails_verification() {
        let head = vec![0u8; 64];
        assert!(verify_any_variant(&[1u8; 32], &head).is_none());
    }

    #[test]
    fn short_head_does_not_panic() {
        assert!(verify_any_variant(&[1u8; 32], &[]).is_none());
        assert!(verify_any_variant(&[1u8; 32], &[1, 2, 3]).is_none());
    }

    #[test]
    fn decrypt_database_preserves_multipage_offsets() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let key = [0x42u8; 32];
        let salt = [0x22u8; 16];
        let variant = KdfVariant::KeyIv;
        let (_, iv0, aes_key) = derive(&key, &salt, variant);

        let page_size = DEFAULT_PAGE_SIZE;
        let reserve = 80usize; // usable = 4016 (aligned to 16)
        let usable = page_size - reserve;

        let mut ct0 = vec![0xAAu8; usable - 16];
        ct0[..16].copy_from_slice(SQLITE_HEADER);
        let ct0_len = ct0.len();
        Enc::new((&aes_key).into(), (&iv0).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut ct0, ct0_len)
            .unwrap();
        let iv1: [u8; 16] = ct0[ct0.len() - 16..].try_into().unwrap();

        let mut page0 = vec![0u8; page_size];
        page0[..16].copy_from_slice(&salt);
        page0[16..usable].copy_from_slice(&ct0);

        let mut ct1 = vec![0x55u8; usable];
        ct1[..16].copy_from_slice(b"PAGE1_SENTINEL!!");
        let ct1_len = ct1.len();
        Enc::new((&aes_key).into(), (&iv1).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut ct1, ct1_len)
            .unwrap();
        let mut page1 = vec![0u8; page_size];
        page1[..usable].copy_from_slice(&ct1);

        let dir = std::env::temp_dir().join(format!("wxlink-cipher-mp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("enc.db");
        let dst = dir.join("dec.db");
        let mut raw = Vec::with_capacity(page_size * 2);
        raw.extend_from_slice(&page0);
        raw.extend_from_slice(&page1);
        std::fs::write(&src, &raw).unwrap();

        let mut check = verify_key(&key, &page0, variant).expect("verify_key 应识别第 0 页");
        check.reserve = reserve;
        let written = decrypt_database(&src, &dst, &check).unwrap();
        assert_eq!(
            written,
            (page_size * 2) as u64,
            "两页输出总大小必须按 page_size 对齐"
        );
        let dec = std::fs::read(&dst).unwrap();
        assert_eq!(&dec[..16], SQLITE_HEADER);
        assert_eq!(
            &dec[page_size..page_size + 16],
            b"PAGE1_SENTINEL!!",
            "第 1 页正文必须在精确 page_size 偏移处对齐"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 辅助函数：按标准 SQLCipher 4 格式加密单页（独立 IV + HMAC-SHA512）。
    fn encrypt_sqlcipher4_page(
        enc_key: &[u8; 32],
        mac_key: &[u8; 32],
        salt: &[u8; 16],
        pgno: u32,
        plain: &[u8],
        iv: &[u8; 16],
        params: &SqlCipher4Params,
    ) -> Vec<u8> {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let usable = params.page_size - params.reserve;
        let ct_start = if pgno == 1 { 16 } else { 0 };
        let mut out = vec![0u8; params.page_size];
        if pgno == 1 {
            out[..16].copy_from_slice(salt);
        }
        out[ct_start..usable].copy_from_slice(&plain[ct_start..usable]);
        let ct_len = usable - ct_start;
        Enc::new(enc_key.into(), iv.into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                &mut out[ct_start..usable],
                ct_len,
            )
            .unwrap();
        let tag = sqlcipher4_page_hmac(mac_key, &out[ct_start..usable], iv, pgno);
        out[usable..usable + SQLCIPHER4_IV_LEN].copy_from_slice(iv);
        out[usable + SQLCIPHER4_IV_LEN..usable + SQLCIPHER4_RESERVE].copy_from_slice(&tag);
        out
    }

    /// 构造一个带 reserve=80 的合法空白 SQLite 第 1 页（可被 rusqlite 直接打开并通过 integrity_check）。
    fn make_valid_sqlite_page1(page_size: usize, reserve: usize, db_pages: u32) -> Vec<u8> {
        let mut page = vec![0u8; page_size];
        page[..16].copy_from_slice(SQLITE_HEADER);
        page[16..18].copy_from_slice(&(page_size as u16).to_be_bytes());
        page[18] = 1; // write version
        page[19] = 1; // read version
        page[20] = reserve as u8;
        page[21] = 64; // max embedded payload fraction
        page[22] = 32; // min embedded payload fraction
        page[23] = 32; // leaf payload fraction
        page[28..32].copy_from_slice(&db_pages.to_be_bytes());
        if db_pages > 1 {
            page[32..36].copy_from_slice(&2u32.to_be_bytes()); // first freelist trunk page
            page[36..40].copy_from_slice(&(db_pages - 1).to_be_bytes()); // freelist page count
        }
        page[40..44].copy_from_slice(&1u32.to_be_bytes()); // schema cookie
        page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
        page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8 encoding
        page[96..100].copy_from_slice(&3_045_000u32.to_be_bytes()); // sqlite version

        // offset 100 起是 sqlite_schema 的空叶 B-tree 页头
        page[100] = 0x0d; // leaf table b-tree
        let usable = (page_size - reserve) as u16;
        page[105..107].copy_from_slice(&usable.to_be_bytes());
        page
    }

    #[test]
    fn sqlcipher4_parse_hex_key_accepts_common_formats() {
        let raw = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let expected: [u8; 32] = std::array::from_fn(|i| i as u8);
        assert_eq!(SqlCipher4Key::parse_hex_key(raw).unwrap(), expected);
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&format!("0x{raw}")).unwrap(),
            expected
        );
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&format!("x'{raw}'")).unwrap(),
            expected
        );
        assert_eq!(
            SqlCipher4Key::parse_hex_key(&format!("  {} {}  ", &raw[..32], &raw[32..])).unwrap(),
            expected
        );
        assert!(SqlCipher4Key::parse_hex_key("abcd").is_err());
        assert!(SqlCipher4Key::parse_hex_key(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn sqlcipher4_roundtrip_multipage_wal_and_tamper_detection() {
        let params = SqlCipher4Params {
            page_size: DEFAULT_PAGE_SIZE,
            reserve: SQLCIPHER4_RESERVE,
            kdf_iter: 1_000, // 测试里用低迭代次数加快执行
        };
        let salt: [u8; 16] = [0xA1; 16];
        let passphrase = b"wxlink-test-passphrase";
        let enc_key = derive_sqlcipher4_enc_key(passphrase, &salt, params.kdf_iter);
        let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);

        let p1_plain = make_valid_sqlite_page1(params.page_size, params.reserve, 2);
        let mut p2_plain = vec![0u8; params.page_size];
        p2_plain[16..28].copy_from_slice(b"OLD_PAGE2_!!");
        let mut p2_wal_plain = vec![0u8; params.page_size];
        p2_wal_plain[16..28].copy_from_slice(b"NEW_WAL_P2!!");
        let mut p2_uncommitted = vec![0u8; params.page_size];
        p2_uncommitted[16..28].copy_from_slice(b"UNCOMMITTED!");

        let iv1 = [0x10u8; 16];
        let iv2 = [0x20u8; 16];
        let iv2_wal = [0x30u8; 16];
        let iv2_un = [0x40u8; 16];

        let enc_p1 =
            encrypt_sqlcipher4_page(&enc_key, &mac_key, &salt, 1, &p1_plain, &iv1, &params);
        let enc_p2 =
            encrypt_sqlcipher4_page(&enc_key, &mac_key, &salt, 2, &p2_plain, &iv2, &params);
        let enc_p2_wal = encrypt_sqlcipher4_page(
            &enc_key,
            &mac_key,
            &salt,
            2,
            &p2_wal_plain,
            &iv2_wal,
            &params,
        );
        let enc_p2_un = encrypt_sqlcipher4_page(
            &enc_key,
            &mac_key,
            &salt,
            2,
            &p2_uncommitted,
            &iv2_un,
            &params,
        );

        assert!(verify_sqlcipher4_page1(&enc_key, &enc_p1, &params));
        assert!(!verify_sqlcipher4_page1(&[0x99u8; 32], &enc_p1, &params));

        let dir = std::env::temp_dir().join(format!("wxlink-sc4-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("cipher4.db");
        let wal = dir.join("cipher4.db-wal");
        let dst_raw = dir.join("plain_raw.db");
        let dst_pw = dir.join("plain_pw.db");
        let dst_nowal = dir.join("plain_nowal.db");

        let mut db_bytes = Vec::new();
        db_bytes.extend_from_slice(&enc_p1);
        db_bytes.extend_from_slice(&enc_p2);
        std::fs::write(&src, &db_bytes).unwrap();

        // 构造带 1 个提交帧 + 1 个未提交尾帧的 WAL 文件
        let (s1, s2) = (0x1122_3344u32, 0x5566_7788u32);
        let mut wal_bytes = vec![0u8; 32];
        wal_bytes[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        wal_bytes[8..12].copy_from_slice(&(params.page_size as u32).to_be_bytes());
        wal_bytes[16..20].copy_from_slice(&s1.to_be_bytes());
        wal_bytes[20..24].copy_from_slice(&s2.to_be_bytes());
        // 帧 1: 已提交 (db_size = 2)
        let mut fh1 = [0u8; 24];
        fh1[0..4].copy_from_slice(&2u32.to_be_bytes());
        fh1[4..8].copy_from_slice(&2u32.to_be_bytes());
        fh1[8..12].copy_from_slice(&s1.to_be_bytes());
        fh1[12..16].copy_from_slice(&s2.to_be_bytes());
        wal_bytes.extend_from_slice(&fh1);
        wal_bytes.extend_from_slice(&enc_p2_wal);
        // 帧 2: 未提交 (db_size = 0)，应被忽略
        let mut fh2 = [0u8; 24];
        fh2[0..4].copy_from_slice(&2u32.to_be_bytes());
        fh2[4..8].copy_from_slice(&0u32.to_be_bytes());
        fh2[8..12].copy_from_slice(&s1.to_be_bytes());
        fh2[12..16].copy_from_slice(&s2.to_be_bytes());
        wal_bytes.extend_from_slice(&fh2);
        wal_bytes.extend_from_slice(&enc_p2_un);
        std::fs::write(&wal, &wal_bytes).unwrap();

        // Raw key + WAL 合并
        let stats = decrypt_sqlcipher4_database(
            &src,
            &dst_raw,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            true,
        )
        .unwrap();
        assert_eq!(stats.pages, 2);
        assert_eq!(stats.wal_frames, 1);
        let out_raw = std::fs::read(&dst_raw).unwrap();
        assert_eq!(&out_raw[..16], SQLITE_HEADER);
        assert_eq!(
            &out_raw[params.page_size + 16..params.page_size + 28],
            b"NEW_WAL_P2!!"
        );
        // 确保末尾 reserve 区域清零
        assert!(out_raw[params.page_size - params.reserve..params.page_size]
            .iter()
            .all(|&b| b == 0));

        // 真正用 rusqlite 打开解密结果并检查完整性
        let conn = rusqlite::Connection::open(&dst_raw).unwrap();
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(conn);

        // Passphrase + WAL 合并必须产出完全相同字节
        decrypt_sqlcipher4_database(
            &src,
            &dst_pw,
            &SqlCipher4Key::Passphrase(passphrase.to_vec()),
            &params,
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dst_pw).unwrap(), out_raw);

        // 拒绝覆盖已存在输出
        assert!(decrypt_sqlcipher4_database(
            &src,
            &dst_raw,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            true,
        )
        .is_err());

        // 关闭 WAL 合并时应保留主库旧第 2 页
        let stats_nowal = decrypt_sqlcipher4_database(
            &src,
            &dst_nowal,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            false,
        )
        .unwrap();
        assert_eq!(stats_nowal.wal_frames, 0);
        let out_nowal = std::fs::read(&dst_nowal).unwrap();
        assert_eq!(
            &out_nowal[params.page_size + 16..params.page_size + 28],
            b"OLD_PAGE2_!!"
        );

        // 篡改密文必须触发 HMAC 校验失败且不留下目标文件
        let tampered = dir.join("tampered.db");
        let dst_tampered = dir.join("tampered_out.db");
        db_bytes[params.page_size + 5] ^= 0xFF;
        std::fs::write(&tampered, &db_bytes).unwrap();
        assert!(decrypt_sqlcipher4_database(
            &tampered,
            &dst_tampered,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            false,
        )
        .is_err());
        assert!(!dst_tampered.exists(), "校验失败后不得发布输出文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlcipher4_wal_incremental_matches_full_decrypt_and_rejects_resets() {
        use std::io::{Seek, SeekFrom};

        let params = SqlCipher4Params::default();
        let salt = [0xB2u8; 16];
        let enc_key = [0x6Du8; 32];
        let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);
        let (s1, s2) = (0x1020_3040u32, 0x5060_7080u32);

        let mut pages: Vec<Vec<u8>> = (0..3)
            .map(|i| {
                let mut p = vec![0u8; params.page_size];
                if i > 0 {
                    p[16..20].copy_from_slice(&(i as u32 + 1).to_le_bytes());
                }
                p
            })
            .collect();
        pages[0] = make_valid_sqlite_page1(params.page_size, params.reserve, 3);
        let enc_page = |pgno: u32, plain: &[u8], iv_byte: u8| {
            encrypt_sqlcipher4_page(
                &enc_key,
                &mac_key,
                &salt,
                pgno,
                plain,
                &[iv_byte; 16],
                &params,
            )
        };
        let enc1 = enc_page(1, &pages[0], 0x11);
        let enc2_old = enc_page(2, &pages[1], 0x12);
        let enc3_old = enc_page(3, &pages[2], 0x13);
        let mut main = Vec::new();
        main.extend_from_slice(&enc1);
        main.extend_from_slice(&enc2_old);
        main.extend_from_slice(&enc3_old);

        let mut p2_a = pages[1].clone();
        p2_a[128..136].copy_from_slice(b"WAL_P2_A");
        let mut p2_b = pages[1].clone();
        p2_b[128..136].copy_from_slice(b"WAL_P2_B");
        let mut p2_uncommitted = pages[1].clone();
        p2_uncommitted[128..136].copy_from_slice(b"UNCOMMIT");
        let mut p3_c = pages[2].clone();
        p3_c[128..136].copy_from_slice(b"WAL_P3_C");

        let wal_header = |salt1: u32, salt2: u32| {
            let mut h = vec![0u8; 32];
            h[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
            h[8..12].copy_from_slice(&(params.page_size as u32).to_be_bytes());
            h[16..20].copy_from_slice(&salt1.to_be_bytes());
            h[20..24].copy_from_slice(&salt2.to_be_bytes());
            h
        };
        let wal_frame = |pgno: u32, db_size: u32, salt1: u32, salt2: u32, page: &[u8]| {
            let mut f = vec![0u8; 24];
            f[0..4].copy_from_slice(&pgno.to_be_bytes());
            f[4..8].copy_from_slice(&db_size.to_be_bytes());
            f[8..12].copy_from_slice(&salt1.to_be_bytes());
            f[12..16].copy_from_slice(&salt2.to_be_bytes());
            f.extend_from_slice(page);
            f
        };
        let frame_a = wal_frame(2, 3, s1, s2, &enc_page(2, &p2_a, 0x21));
        let frame_b = wal_frame(2, 3, s1, s2, &enc_page(2, &p2_b, 0x22));
        let frame_c = wal_frame(3, 3, s1, s2, &enc_page(3, &p3_c, 0x23));
        let frame_un = wal_frame(2, 0, s1, s2, &enc_page(2, &p2_uncommitted, 0x24));

        let dir = std::env::temp_dir().join(format!("wxlink-sc4-inc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("message.db");
        let wal = dir.join("message.db-wal");
        std::fs::write(&src, &main).unwrap();

        // 第一份 WAL：1 个提交帧 + 1 个未提交尾帧。
        let mut wal1 = wal_header(s1, s2);
        wal1.extend_from_slice(&frame_a);
        wal1.extend_from_slice(&frame_un);
        std::fs::write(&wal, &wal1).unwrap();
        let base = dir.join("base.db");
        let (stats, old_state) = decrypt_sqlcipher4_database_tracked(
            &src,
            &base,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            true,
        )
        .unwrap();
        assert_eq!(stats.wal_frames, 1);
        let old_state = old_state.expect("应返回 WAL 增量状态");
        assert_eq!(old_state.frames, 1);
        let base_bytes = std::fs::read(&base).unwrap();
        assert_eq!(
            &base_bytes[params.page_size + 128..params.page_size + 136],
            b"WAL_P2_A"
        );

        // 追加两个提交帧（包括覆盖同一页和新增页）再跟一个未提交帧。
        let mut wal2 = wal_header(s1, s2);
        wal2.extend_from_slice(&frame_a);
        wal2.extend_from_slice(&frame_b);
        wal2.extend_from_slice(&frame_c);
        wal2.extend_from_slice(&frame_un);
        std::fs::write(&wal, &wal2).unwrap();

        let inc = dir.join("incremental.db");
        std::fs::copy(&base, &inc).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&inc)
            .unwrap();
        let applied =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&old_state))
                .unwrap();
        let (new_state, frames_applied) = match applied {
            SqlCipher4WalAdvance::Applied {
                state,
                frames_applied,
                final_pages,
            } => {
                assert_eq!(final_pages, 3);
                (state, frames_applied)
            }
            other => panic!("应应用两个新提交帧，实际 {other:?}"),
        };
        assert_eq!(frames_applied, 2);
        assert_eq!(new_state.frames, 3);

        let fresh = dir.join("fresh.db");
        decrypt_sqlcipher4_database(&src, &fresh, &SqlCipher4Key::Raw(enc_key), &params, true)
            .unwrap();
        let inc_bytes = std::fs::read(&inc).unwrap();
        let fresh_bytes = std::fs::read(&fresh).unwrap();
        assert_eq!(
            inc_bytes, fresh_bytes,
            "增量结果必须与整库重新解密逐字节一致"
        );
        assert_eq!(
            &inc_bytes[params.page_size + 128..params.page_size + 136],
            b"WAL_P2_B"
        );
        assert_eq!(
            &inc_bytes[2 * params.page_size + 128..2 * params.page_size + 136],
            b"WAL_P3_C"
        );

        // 相同已提交前缀 + 新的未提交尾巴：不应用、不改明文。
        let mut wal3 = wal_header(s1, s2);
        wal3.extend_from_slice(&frame_a);
        wal3.extend_from_slice(&frame_b);
        wal3.extend_from_slice(&frame_c);
        let frame_un2 = wal_frame(2, 0, s1, s2, &enc_page(2, &p2_uncommitted, 0x25));
        wal3.extend_from_slice(&frame_un2);
        std::fs::write(&wal, &wal3).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let unchanged =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&new_state))
                .unwrap();
        assert!(matches!(unchanged, SqlCipher4WalAdvance::Unchanged { .. }));
        assert_eq!(std::fs::read(&inc).unwrap(), inc_bytes);

        // 旧 WAL 缩短（checkpoint/reset 常见）：必须要求整库重建。
        let mut short = wal_header(s1, s2);
        short.extend_from_slice(&frame_a);
        std::fs::write(&wal, &short).unwrap();
        let reset =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&new_state))
                .unwrap();
        assert!(
            matches!(reset, SqlCipher4WalAdvance::NeedsFullDecrypt(_)),
            "{reset:?}"
        );

        // 同长度但 salt 改变，或旧前缀内容被改写：必须回退整库。
        let mut new_salt = wal_header(s1.wrapping_add(1), s2);
        new_salt.extend_from_slice(&frame_b);
        new_salt.extend_from_slice(&frame_c);
        std::fs::write(&wal, &new_salt).unwrap();
        let salt_changed =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&new_state))
                .unwrap();
        assert!(matches!(
            salt_changed,
            SqlCipher4WalAdvance::NeedsFullDecrypt(_)
        ));

        let mut prefix_modified = wal2.clone();
        prefix_modified[32 + 24 + 64] ^= 0x01;
        std::fs::write(&wal, &prefix_modified).unwrap();
        let tampered_prefix =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&old_state))
                .unwrap();
        assert!(matches!(
            tampered_prefix,
            SqlCipher4WalAdvance::NeedsFullDecrypt(_)
        ));

        // 新帧密文被篡改：HMAC 校验先失败，目标副本保持旧字节，不半更新。
        let mut new_frame_tampered = wal2.clone();
        let new_frame_page_offset = 32 + 2 * (24 + params.page_size) + 24 + 64;
        new_frame_tampered[new_frame_page_offset] ^= 0x01;
        std::fs::write(&wal, &new_frame_tampered).unwrap();
        let before = std::fs::read(&inc).unwrap();
        let bad =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&old_state));
        assert!(bad.is_err(), "篡改的新帧必须校验失败");
        assert_eq!(
            std::fs::read(&inc).unwrap(),
            before,
            "校验失败不能改动目标明文"
        );

        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("wxlink-sc4-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_wal_header(page_size: usize, s1: u32, s2: u32) -> Vec<u8> {
        let mut h = vec![0u8; 32];
        h[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        h[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
        h[16..20].copy_from_slice(&s1.to_be_bytes());
        h[20..24].copy_from_slice(&s2.to_be_bytes());
        h
    }

    fn test_wal_frame(pgno: u32, db_size: u32, s1: u32, s2: u32, page: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 24];
        f[0..4].copy_from_slice(&pgno.to_be_bytes());
        f[4..8].copy_from_slice(&db_size.to_be_bytes());
        f[8..12].copy_from_slice(&s1.to_be_bytes());
        f[12..16].copy_from_slice(&s2.to_be_bytes());
        f.extend_from_slice(page);
        f
    }

    fn build_sc4_test_enc_pages(
        enc_key: &[u8; 32],
        mac_key: &[u8; 32],
        salt: &[u8; 16],
        params: &SqlCipher4Params,
        total_pages: usize,
    ) -> Vec<Vec<u8>> {
        (1..=total_pages)
            .map(|pgno| {
                let plain = if pgno == 1 {
                    make_valid_sqlite_page1(params.page_size, params.reserve, total_pages as u32)
                } else {
                    let mut p = vec![0u8; params.page_size];
                    for (j, b) in p.iter_mut().enumerate() {
                        *b = (pgno.wrapping_mul(13).wrapping_add(j.wrapping_mul(7)) & 0xff) as u8;
                    }
                    p
                };
                let mut iv = [0u8; 16];
                iv[..4].copy_from_slice(&(pgno as u32).to_be_bytes());
                iv[4..8].copy_from_slice(&0xA5A5_5A5Au32.to_be_bytes());
                iv[8] = (pgno & 0xff) as u8;
                encrypt_sqlcipher4_page(enc_key, mac_key, salt, pgno as u32, &plain, &iv, params)
            })
            .collect()
    }

    #[test]
    fn sqlcipher4_wal_plan_unchanged_and_append_streaming() {
        let params = SqlCipher4Params {
            page_size: DEFAULT_PAGE_SIZE,
            reserve: SQLCIPHER4_RESERVE,
            kdf_iter: 1_000,
        };
        let salt = [0xC3u8; 16];
        let enc_key = [0x5Au8; 32];
        let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);
        let ps = params.page_size;

        let enc_pages = build_sc4_test_enc_pages(&enc_key, &mac_key, &salt, &params, 4);
        let mut main_raw = Vec::new();
        for p in &enc_pages {
            main_raw.extend_from_slice(p);
        }

        let wal_page = |pgno: u32, marker: u8| {
            let mut plain = vec![0u8; ps];
            plain[64] = marker;
            plain[65..72].copy_from_slice(b"WALTEST");
            let mut iv = [marker; 16];
            iv[0] ^= (pgno & 0xff) as u8;
            iv[15] = (pgno >> 8) as u8 ^ 0x5C;
            encrypt_sqlcipher4_page(&enc_key, &mac_key, &salt, pgno, &plain, &iv, &params)
        };
        let (s1, s2) = (0x1111_2222u32, 0x3333_4444u32);

        let dir = unique_test_dir("wal-plan");
        let src = dir.join("main.db");
        let wal = dir.join("main.db-wal");
        std::fs::write(&src, &main_raw).unwrap();

        let mut wal1 = test_wal_header(ps, s1, s2);
        wal1.extend_from_slice(&test_wal_frame(2, 4, s1, s2, &wal_page(2, 0xA1)));
        wal1.extend_from_slice(&test_wal_frame(2, 0, s1, s2, &wal_page(2, 0xB3)));
        std::fs::write(&wal, &wal1).unwrap();

        let base = dir.join("base.db");
        let (stats, prev_state) = decrypt_sqlcipher4_database_tracked(
            &src,
            &base,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            true,
        )
        .unwrap();
        assert_eq!(stats.wal_frames, 1);
        let prev_state = prev_state.expect("应有已提交 WAL 状态");
        assert_eq!(prev_state.frames, 1);
        assert_eq!(prev_state.bytes, (32 + 24 + ps) as u64);

        // 只触碰 mtime（同字节重写）：前缀与提交帧数都没变，必须直接 Unchanged。
        std::fs::write(&wal, &wal1).unwrap();
        let plan =
            plan_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, Some(&prev_state)).unwrap();
        match plan {
            SqlCipher4WalPlan::Unchanged { state: Some(s) } => assert_eq!(s, prev_state),
            other => panic!("mtime 触碰不应触发增量更新: {other:?}"),
        }

        // 已提交前缀不动、只在尾部追加完整未提交帧：同样 Unchanged 且状态完全不变。
        let mut wal_b = wal1.clone();
        wal_b.extend_from_slice(&test_wal_frame(3, 0, s1, s2, &wal_page(3, 0xB1)));
        wal_b.extend_from_slice(&test_wal_frame(4, 0, s1, s2, &wal_page(4, 0xB2)));
        std::fs::write(&wal, &wal_b).unwrap();
        let plan =
            plan_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, Some(&prev_state)).unwrap();
        match plan {
            SqlCipher4WalPlan::Unchanged { state: Some(s) } => assert_eq!(s, prev_state),
            other => panic!("纯未提交尾帧追加不应触发增量更新: {other:?}"),
        }

        // 在未提交尾帧之后再追加提交帧：之前的未提交帧一并进入已提交前缀，增量结果必须与整库全解一致。
        let mut wal_c = wal_b.clone();
        wal_c.extend_from_slice(&test_wal_frame(4, 4, s1, s2, &wal_page(4, 0xC1)));
        wal_c.extend_from_slice(&test_wal_frame(2, 0, s1, s2, &wal_page(2, 0xD1)));
        std::fs::write(&wal, &wal_c).unwrap();

        let inc = dir.join("inc.db");
        std::fs::copy(&base, &inc).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&inc)
            .unwrap();
        let adv =
            advance_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, &mut f, Some(&prev_state))
                .unwrap();
        drop(f);
        match adv {
            SqlCipher4WalAdvance::Applied {
                frames_applied,
                final_pages,
                ..
            } => {
                assert_eq!(frames_applied, 4, "旧前缀 1 帧，新提交到第 5 帧共 4 帧");
                assert_eq!(final_pages, 4);
            }
            other => panic!("应推进 4 个新提交帧: {other:?}"),
        }

        let fresh = dir.join("fresh.db");
        decrypt_sqlcipher4_database(&src, &fresh, &SqlCipher4Key::Raw(enc_key), &params, true)
            .unwrap();
        assert_eq!(
            std::fs::read(&inc).unwrap(),
            std::fs::read(&fresh).unwrap(),
            "跨未提交尾的增量合并必须与整库全解逐字节一致"
        );

        // previous=None 的全量计划分支：覆盖流式全前缀摘要与帧读取，结果同样与全解一致。
        let no_wal_dst = dir.join("main_nowal.db");
        decrypt_sqlcipher4_database(
            &src,
            &no_wal_dst,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            false,
        )
        .unwrap();
        let mut nw_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&no_wal_dst)
            .unwrap();
        match plan_sqlcipher4_wal(&wal, &enc_key, &mac_key, &params, None).unwrap() {
            SqlCipher4WalPlan::Update(update) => {
                assert_eq!(update.frames_applied, 5);
                assert_eq!(update.state.frames, 5);
                apply_sqlcipher4_wal_update(&mut nw_file, &params, &update).unwrap();
            }
            other => panic!("previous=None 且有提交帧应返回 Update: {other:?}"),
        }
        drop(nw_file);
        assert_eq!(
            std::fs::read(&no_wal_dst).unwrap(),
            std::fs::read(&fresh).unwrap(),
            "previous=None 计划应用结果必须与全量解密一致"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlcipher4_decrypt_300_pages_multibatch_matches_reference() {
        let params = SqlCipher4Params::default();
        let salt = [0x77u8; 16];
        let enc_key = [0x39u8; 32];
        let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);
        let ps = params.page_size;
        let total_pages = 300usize; // 2 个满批（256 页）+ 44 页余数批

        let enc_pages = build_sc4_test_enc_pages(&enc_key, &mac_key, &salt, &params, total_pages);
        let mut main_raw = Vec::with_capacity(total_pages * ps);
        for p in &enc_pages {
            main_raw.extend_from_slice(p);
        }

        // 独立逐页参考解密，不共享主库分批读写逻辑。
        let mut expected_main = Vec::with_capacity(total_pages * ps);
        for (idx, enc) in enc_pages.iter().enumerate() {
            let mut plain = vec![0u8; ps];
            decrypt_sqlcipher4_page(
                &enc_key,
                &mac_key,
                (idx + 1) as u32,
                enc,
                &params,
                &mut plain,
            )
            .unwrap();
            expected_main.extend_from_slice(&plain);
        }

        let dir = unique_test_dir("300p");
        let src = dir.join("big.db");
        let wal = dir.join("big.db-wal");
        std::fs::write(&src, &main_raw).unwrap();

        let dst_main = dir.join("main_plain.db");
        let stats_main = decrypt_sqlcipher4_database(
            &src,
            &dst_main,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            false,
        )
        .unwrap();
        assert_eq!(stats_main.pages, total_pages as u64);
        assert_eq!(stats_main.wal_frames, 0);
        assert_eq!(stats_main.bytes, (total_pages * ps) as u64);
        assert_eq!(std::fs::read(&dst_main).unwrap(), expected_main);

        // WAL 跨批边界更新已有页、写入超出主库的新页并触发 set_len 扩页，末尾跟未提交帧。
        let (s1, s2) = (0x5151_6262u32, 0x7373_8484u32);
        let targets: [u32; 8] = [2, 128, 129, 256, 300, 301, 302, 305];
        let mut wal_bytes = test_wal_header(ps, s1, s2);
        let mut committed_dec: Vec<(u32, Vec<u8>)> = Vec::new();
        for (k, &pgno) in targets.iter().enumerate() {
            let mut plain = vec![0u8; ps];
            plain[100..108].copy_from_slice(format!("WALP{pgno:04}").as_bytes());
            let mut iv = [0u8; 16];
            iv[0] = (k + 1) as u8;
            iv[1] = 0xEE;
            let enc =
                encrypt_sqlcipher4_page(&enc_key, &mac_key, &salt, pgno, &plain, &iv, &params);
            let db_size = if k == targets.len() - 1 { 305u32 } else { 0u32 };
            wal_bytes.extend_from_slice(&test_wal_frame(pgno, db_size, s1, s2, &enc));
            committed_dec.push((pgno, plain));
        }
        let un_plain = vec![0xEEu8; ps];
        let un_iv = [0xEEu8; 16];
        let un_enc =
            encrypt_sqlcipher4_page(&enc_key, &mac_key, &salt, 3, &un_plain, &un_iv, &params);
        wal_bytes.extend_from_slice(&test_wal_frame(3, 0, s1, s2, &un_enc));
        std::fs::write(&wal, &wal_bytes).unwrap();

        let dst_wal = dir.join("merged_plain.db");
        let stats_wal = decrypt_sqlcipher4_database(
            &src,
            &dst_wal,
            &SqlCipher4Key::Raw(enc_key),
            &params,
            true,
        )
        .unwrap();
        assert_eq!(stats_wal.wal_frames, 8);
        assert_eq!(stats_wal.bytes, 305 * ps as u64);

        let mut expected_wal = expected_main;
        expected_wal.resize(305 * ps, 0);
        for (pgno, plain) in &committed_dec {
            let off = (*pgno as usize - 1) * ps;
            expected_wal[off..off + ps].copy_from_slice(plain);
        }
        let got = std::fs::read(&dst_wal).unwrap();
        assert_eq!(
            got, expected_wal,
            "300 页跨批解密 + WAL 流式合并必须与逐页参考逐字节一致"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlcipher4_tmp_collision_and_failure_preserve_preset_files() {
        let params = SqlCipher4Params {
            page_size: DEFAULT_PAGE_SIZE,
            reserve: SQLCIPHER4_RESERVE,
            kdf_iter: 1_000,
        };
        let salt = [0x88u8; 16];
        let enc_key = [0x44u8; 32];
        let mac_key = derive_sqlcipher4_mac_key(&enc_key, &salt);
        let ps = params.page_size;

        let good_pages = build_sc4_test_enc_pages(&enc_key, &mac_key, &salt, &params, 200);
        let mut good_raw = Vec::new();
        for p in &good_pages {
            good_raw.extend_from_slice(p);
        }
        let mut bad_early_raw = good_raw.clone();
        bad_early_raw[4 * ps + 40] ^= 0xFF; // 第 5 页 HMAC 失败（第 1 批内）
        let mut bad_late_raw = good_raw.clone();
        bad_late_raw[159 * ps + 40] ^= 0xFF; // 第 160 页 HMAC 失败（第 2 批，tmp 已写入前几批数据）

        let dir = unique_test_dir("tmp-guard");
        let src_good = dir.join("good.db");
        let bad_early = dir.join("bad_early.db");
        let bad_late = dir.join("bad_late.db");
        std::fs::write(&src_good, &good_raw).unwrap();
        std::fs::write(&bad_early, &bad_early_raw).unwrap();
        std::fs::write(&bad_late, &bad_late_raw).unwrap();

        // 预置旧式碰撞路径 out.db.tmp.<pid>：旧实现里 out / out.db / out.sqlite 会争用并误删它。
        let dst_b = dir.join("out.db");
        let preset_legacy = dst_b.with_extension(format!("db.tmp.{}", std::process::id()));
        std::fs::write(&preset_legacy, b"PRESET_LEGACY_BYTES").unwrap();
        let preset_new_style = dir.join("out.db.tmp.12345-1-1");
        std::fs::write(&preset_new_style, b"PRESET_NEW_BYTES").unwrap();

        // 确定性验证 open(create_new) 撞名失败时，未武装守卫绝不删除预置文件。
        let unarmed = TmpOutputGuard {
            path: preset_new_style.clone(),
            armed: false,
        };
        match std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&preset_new_style)
        {
            Ok(_) => panic!("create_new 不应打开已存在的预置文件"),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists),
        }
        drop(unarmed);
        assert_eq!(
            std::fs::read(&preset_new_style).unwrap(),
            b"PRESET_NEW_BYTES"
        );

        // 并发写 out / out.db / out.sqlite：两个失败一个成功，不能互相删 tmp 或留下半成品 tmp。
        let out_a = dir.join("out");
        let out_c = dir.join("out.sqlite");
        let (r_early, r_good, r_late) = std::thread::scope(|s| {
            let p_a = out_a.as_path();
            let p_b = dst_b.as_path();
            let p_c = out_c.as_path();
            let h1 = s.spawn(move || {
                decrypt_sqlcipher4_database(
                    &bad_early,
                    p_a,
                    &SqlCipher4Key::Raw(enc_key),
                    &params,
                    false,
                )
            });
            let h2 = s.spawn(move || {
                decrypt_sqlcipher4_database(
                    &src_good,
                    p_b,
                    &SqlCipher4Key::Raw(enc_key),
                    &params,
                    false,
                )
            });
            let h3 = s.spawn(move || {
                decrypt_sqlcipher4_database(
                    &bad_late,
                    p_c,
                    &SqlCipher4Key::Raw(enc_key),
                    &params,
                    false,
                )
            });
            (h1.join().unwrap(), h2.join().unwrap(), h3.join().unwrap())
        });
        assert!(r_early.is_err(), "第 5 页篡改必须解密失败");
        assert!(r_good.is_ok(), "并发正常解密应成功: {r_good:?}");
        assert!(r_late.is_err(), "第 160 页篡改必须解密失败");
        assert!(!out_a.exists());
        assert!(dst_b.exists());
        assert!(!out_c.exists());

        assert_eq!(
            std::fs::read(&preset_legacy).unwrap(),
            b"PRESET_LEGACY_BYTES",
            "预置旧式碰撞 tmp 文件必须原样保留"
        );
        assert_eq!(
            std::fs::read(&preset_new_style).unwrap(),
            b"PRESET_NEW_BYTES"
        );
        assert_eq!(std::fs::metadata(&dst_b).unwrap().len(), 200 * ps as u64);

        // 目录里除两个预置文件外不得残留任何 .tmp. 临时文件（成功已改名，失败已由守卫清理）。
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.contains(".tmp.") {
                assert!(
                    path == preset_legacy || path == preset_new_style,
                    "发现残留临时文件: {name}"
                );
            }
        }

        // 武装后的守卫在 writer 关闭后负责清理自己创建的临时文件。
        let owned_tmp = dir.join("owned.db.tmp.guard");
        let mut guard = TmpOutputGuard {
            path: owned_tmp.clone(),
            armed: false,
        };
        let mut w = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&owned_tmp)
            .unwrap();
        guard.armed = true;
        w.write_all(b"partial").unwrap();
        drop(w);
        drop(guard);
        assert!(!owned_tmp.exists(), "武装守卫析构应清理临时文件");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
