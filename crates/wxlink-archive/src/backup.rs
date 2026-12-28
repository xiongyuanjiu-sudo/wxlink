//! 加密个人归档（`.wxarc`）—— 把归档目录压成一个带口令的、可校验的离线文件。
//!
//! # 格式与安全边界
//!
//! - 口令经 PBKDF2-HMAC-SHA256 派生（每份归档随机 16 字节 salt）；
//! - 密钥分成加密 / 认证 / IV 派生三份，互不复用；
//! - 载荷先经 zstd 压缩，再按 64 KiB 分块做 AES-256-CBC 加密，
//!   每块附带 HMAC-SHA256 标签（encrypt-then-MAC），文件头也纳入认证；
//! - 每个归档以独立的空块作为结束标记，读取端必须验证它并拒绝尾部垃圾；
//! - 解包先写到同目录的临时目录，全部校验成功后才 rename 到目标目录；
//!   密码错、归档被改、被截断都不会留下半截明文目录。
//!
//! 这不是“军用级”容器：目标是离线个人归档的防偷看与防损坏检测，
//! 不隐藏文件数量/大小（归档总长度可见），也不做抗口令暴力破解的硬件隔离。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use cbc::cipher::block_padding::Pkcs7;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{is_link, ArchiveError as WxError, Result};

type HmacSha256 = Hmac<Sha256>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

/// 归档文件扩展名（CLI 帮助与文档共用）。
pub const ARCHIVE_EXTENSION: &str = "wxarc";
/// 默认 PBKDF2 迭代次数（与归档头里记录的值一致）。
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 120_000;

const MAGIC: &[u8; 8] = b"WXLINKAR";
const FORMAT_VERSION: u8 = 1;
const KDF_PBKDF2_SHA256: u8 = 1;
const CIPHER_AES256CBC_HMAC: u8 = 1;
const CHUNK_LOG2: u8 = 16;
const CHUNK_SIZE: usize = 1 << CHUNK_LOG2;
const SALT_LEN: usize = 16;
const HEADER_LEN: usize = 32;
const TAG_LEN: usize = 32;
const MIN_PBKDF2_ITERATIONS: u32 = 10_000;
const MAX_PBKDF2_ITERATIONS: u32 = 10_000_000;
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const PAYLOAD_MAGIC: &[u8] = b"WXLINK-ARCHIVE-PAYLOAD-V1\n";
const MANIFEST_VERSION: u32 = 1;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 打包结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackReport {
    pub out_path: String,
    pub files: usize,
    pub plain_bytes: u64,
    pub archive_bytes: u64,
    pub chunks: u64,
}

/// 解包结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnpackReport {
    pub out_dir: String,
    pub files: usize,
    pub plain_bytes: u64,
    pub archive_bytes: u64,
}

struct Keys {
    enc: [u8; 32],
    mac: [u8; 32],
    iv: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveManifest {
    version: u32,
    files: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestEntry {
    path: String,
    size: u64,
}

struct PackFile {
    rel: String,
    path: PathBuf,
    size: u64,
}

/// 把一个目录（或单个文件）压缩并加密成 `.wxarc` 文件。
///
/// 输出先写临时文件，成功后再替换目标；输入目录里的输出文件自身会被排除，
/// 因此把归档放在被归档目录里也不会把旧归档打进去。
pub fn pack_encrypted_dir(input_dir: &Path, out_file: &Path, password: &str) -> Result<PackReport> {
    pack_encrypted_dir_excluding(input_dir, out_file, password, &[])
}

/// 与 `pack_encrypted_dir` 相同，但按根目录下第一段名称跳过指定文件或子目录。
///
/// 仓库打包在持 `.run.lock` 期间调用它排除 `.run.lock` 与 `.staging`，
/// 避免解包出的仓库残留旧锁文件，随后被误判为「另一个进程正在备份」。
pub fn pack_encrypted_dir_excluding(
    input_dir: &Path,
    out_file: &Path,
    password: &str,
    exclude_root_names: &[&str],
) -> Result<PackReport> {
    validate_password(password)?;
    let input = absolute_path(input_dir)?;
    let out_file = absolute_path(out_file)?;
    let input_meta = fs::symlink_metadata(&input)
        .map_err(|e| WxError::Other(format!("打不开输入 {}: {e}", input.display())))?;
    if is_link(&input_meta) {
        return Err(WxError::Other("请直接指定输入路径，不能打包链接".into()));
    }
    if !input_meta.is_file() && !input_meta.is_dir() {
        return Err(WxError::Other(format!(
            "输入既不是文件也不是目录: {}",
            input.display()
        )));
    }
    let out_name = out_file
        .file_name()
        .ok_or_else(|| WxError::Other("输出归档路径缺少文件名".into()))?
        .to_os_string();
    let out_parent = out_file.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(out_parent).map_err(|e| WxError::Other(format!("创建输出目录失败: {e}")))?;
    let parent_canon = fs::canonicalize(out_parent)
        .map_err(|e| WxError::Other(format!("解析输出目录失败: {e}")))?;
    let out_abs = if out_file
        .try_exists()
        .map_err(|e| WxError::Other(format!("检查输出文件失败: {e}")))?
    {
        let meta = fs::symlink_metadata(&out_file)
            .map_err(|e| WxError::Other(format!("读取输出文件信息失败: {e}")))?;
        let mut magic = [0; 8];
        if is_link(&meta)
            || !meta.is_file()
            || File::open(&out_file)
                .and_then(|mut f| f.read_exact(&mut magic))
                .is_err()
            || &magic != MAGIC
        {
            return Err(WxError::Other(
                "拒绝覆盖链接或非 wxlink 归档，请更换输出路径".into(),
            ));
        }
        fs::canonicalize(&out_file).map_err(|e| WxError::Other(format!("解析输出文件失败: {e}")))?
    } else {
        parent_canon.join(&out_name)
    };
    let input_canon =
        fs::canonicalize(&input).map_err(|e| WxError::Other(format!("解析输入路径失败: {e}")))?;
    if input_canon == out_abs {
        return Err(WxError::Other("输入文件与输出归档不能是同一个文件".into()));
    }

    let files = collect_pack_files(&input, Some(&out_abs), exclude_root_names)?;
    let mut seen = HashSet::new();
    if files.iter().any(|f| !seen.insert(f.rel.to_lowercase())) {
        return Err(WxError::Other(
            "归档内存在大小写冲突的路径，请先重命名".into(),
        ));
    }
    let plain_bytes: u64 = files.iter().map(|f| f.size).sum();
    let manifest = ArchiveManifest {
        version: MANIFEST_VERSION,
        files: files
            .iter()
            .map(|f| ManifestEntry {
                path: f.rel.clone(),
                size: f.size,
            })
            .collect(),
    };
    let manifest_json = serde_json::to_vec(&manifest)
        .map_err(|e| WxError::Other(format!("序列化归档清单失败: {e}")))?;
    if manifest_json.len() > MAX_MANIFEST_BYTES {
        return Err(WxError::Other(format!(
            "归档文件数量过多，清单超过 {} MiB 上限",
            MAX_MANIFEST_BYTES / 1024 / 1024
        )));
    }
    if manifest_json.len() > u32::MAX as usize {
        return Err(WxError::Other("归档清单过大".into()));
    }

    let mut salt = [0u8; SALT_LEN];
    random_bytes(&mut salt)?;
    let header = encode_header(&salt, DEFAULT_PBKDF2_ITERATIONS);
    let keys = derive_keys(password, &salt, DEFAULT_PBKDF2_ITERATIONS)?;

    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        out_name.to_string_lossy(),
        std::process::id(),
        unique_nanos()
    );
    let tmp_path = parent_canon.join(tmp_name);
    let file = File::create_new(&tmp_path)
        .map_err(|e| WxError::Other(format!("创建临时归档失败: {e}")))?;
    let mut tmp_guard = TempGuard::new(tmp_path.clone(), false);
    {
        let mut buffered = BufWriter::new(file);
        buffered
            .write_all(&header)
            .map_err(|e| WxError::Other(format!("写入归档文件头失败: {e}")))?;
        let chunk_writer = ChunkWriter::new(buffered, header, keys);
        let mut encoder = zstd::stream::write::Encoder::new(chunk_writer, 3)
            .map_err(|e| WxError::Other(format!("初始化压缩器失败: {e}")))?;
        encoder
            .write_all(PAYLOAD_MAGIC)
            .map_err(|e| WxError::Other(format!("写入归档载荷头失败: {e}")))?;
        encoder
            .write_all(&(manifest_json.len() as u32).to_le_bytes())
            .map_err(|e| WxError::Other(format!("写入归档清单长度失败: {e}")))?;
        encoder
            .write_all(&manifest_json)
            .map_err(|e| WxError::Other(format!("写入归档清单失败: {e}")))?;
        for pf in &files {
            let mut src = File::open(&pf.path).map_err(|e| {
                WxError::Other(format!("打开待归档文件 {} 失败: {e}", pf.path.display()))
            })?;
            let mut limited = Read::by_ref(&mut src).take(pf.size.saturating_add(1));
            let copied = io::copy(&mut limited, &mut encoder)
                .map_err(|e| WxError::Other(format!("写入归档数据 {} 失败: {e}", pf.rel)))?;
            if copied != pf.size {
                return Err(WxError::Other(format!(
                    "打包过程中文件大小发生变化: {}（清单 {} 字节，实际读到 {} 字节）",
                    pf.path.display(),
                    pf.size,
                    copied
                )));
            }
        }
        let chunk_writer = encoder
            .finish()
            .map_err(|e| WxError::Other(format!("结束压缩失败: {e}")))?;
        let (mut buffered, chunks, _plain) = chunk_writer
            .finish()
            .map_err(|e| WxError::Other(format!("结束加密写入失败: {e}")))?;
        buffered
            .flush()
            .map_err(|e| WxError::Other(format!("刷新归档缓冲失败: {e}")))?;
        let file = buffered
            .into_inner()
            .map_err(|e| WxError::Other(format!("写归档文件失败: {}", e.error())))?;
        file.sync_all()
            .map_err(|e| WxError::Other(format!("同步归档文件失败: {e}")))?;
        drop(file);

        // 同目录直接替换，避免先删除旧备份后改名失败导致两份都丢失。
        fs::rename(&tmp_path, &out_abs)
            .map_err(|e| WxError::Other(format!("落盘归档文件失败: {e}")))?;
        tmp_guard.disarm();
        let archive_bytes = fs::metadata(&out_abs)
            .map_err(|e| WxError::Other(format!("读取归档大小失败: {e}")))?
            .len();
        Ok(PackReport {
            out_path: out_file.display().to_string(),
            files: files.len(),
            plain_bytes,
            archive_bytes,
            chunks,
        })
    }
}

/// 校验口令并解密 `.wxarc` 到目标目录（目标目录必须不存在）。
pub fn unpack_encrypted_archive(
    archive_file: &Path,
    out_dir: &Path,
    password: &str,
) -> Result<UnpackReport> {
    validate_password(password)?;
    let archive = absolute_path(archive_file)?;
    let archive_meta = fs::metadata(&archive)
        .map_err(|e| WxError::Other(format!("打不开归档 {}: {e}", archive.display())))?;
    if !archive_meta.is_file() {
        return Err(WxError::Other(format!(
            "归档不是文件: {}",
            archive.display()
        )));
    }
    let out_dir = absolute_path(out_dir)?;
    if out_dir.exists() {
        return Err(WxError::Other(format!(
            "输出目录已存在，请换一个不存在的目录或先手动移走: {}",
            out_dir.display()
        )));
    }
    let out_name = out_dir
        .file_name()
        .ok_or_else(|| WxError::Other("输出目录不能是盘符根目录".into()))?
        .to_os_string();
    let out_parent = out_dir.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(out_parent)
        .map_err(|e| WxError::Other(format!("创建输出父目录失败: {e}")))?;
    let parent_canon = fs::canonicalize(out_parent)
        .map_err(|e| WxError::Other(format!("解析输出父目录失败: {e}")))?;

    let stage_name = format!(
        ".{}.unpack-{}-{}",
        out_name.to_string_lossy(),
        std::process::id(),
        unique_nanos()
    );
    let stage_path = parent_canon.join(stage_name);
    fs::create_dir(&stage_path)
        .map_err(|e| WxError::Other(format!("创建临时解包目录失败: {e}")))?;
    let mut stage_guard = TempGuard::new(stage_path.clone(), true);

    let file = File::open(&archive).map_err(|e| WxError::Other(format!("打开归档失败: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut header = [0u8; HEADER_LEN];
    reader
        .read_exact(&mut header)
        .map_err(|e| WxError::Other(format!("归档文件头不完整: {e}")))?;
    let (iterations, salt) = parse_header(&header)?;
    let keys = derive_keys(password, &salt, iterations)?;
    let chunk_reader = ChunkReader::new(reader, header, keys);
    let mut decoder = zstd::stream::read::Decoder::new(chunk_reader)
        .map_err(|e| WxError::Other(format!("初始化解压器失败: {e}")))?;

    let mut magic = [0u8; PAYLOAD_MAGIC.len()];
    read_payload_exact(&mut decoder, &mut magic, "载荷头")?;
    if magic != PAYLOAD_MAGIC {
        return Err(WxError::Other(
            "归档载荷头不匹配（密码错误或文件损坏）".into(),
        ));
    }
    let mut len_buf = [0u8; 4];
    read_payload_exact(&mut decoder, &mut len_buf, "清单长度")?;
    let manifest_len = u32::from_le_bytes(len_buf) as usize;
    if manifest_len > MAX_MANIFEST_BYTES {
        return Err(WxError::Other(format!(
            "归档清单长度超限: {manifest_len} 字节"
        )));
    }
    let mut manifest_buf = vec![0u8; manifest_len];
    read_payload_exact(&mut decoder, &mut manifest_buf, "清单内容")?;
    let manifest: ArchiveManifest = serde_json::from_slice(&manifest_buf)
        .map_err(|e| WxError::Other(format!("归档清单损坏: {e}")))?;
    if manifest.version != MANIFEST_VERSION {
        return Err(WxError::Other(format!(
            "不支持的归档清单版本: {}（请升级 wxlink）",
            manifest.version
        )));
    }
    let mut seen = HashSet::new();
    for entry in &manifest.files {
        validate_manifest_path(&entry.path)?;
        // Windows 文件系统不区分大小写：清单里同时出现 A.txt / a.txt 会落到同一文件。
        if !seen.insert(entry.path.to_lowercase()) {
            return Err(WxError::Other(format!(
                "归档清单里有重复路径: {}",
                entry.path
            )));
        }
    }

    let mut plain_bytes = 0u64;
    for entry in &manifest.files {
        let rel_path = manifest_to_path(&entry.path);
        let dest = stage_path.join(&rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| WxError::Other(format!("创建解包目录失败: {e}")))?;
        }
        let out = File::create_new(&dest)
            .map_err(|e| WxError::Other(format!("创建解包文件 {} 失败: {e}", entry.path)))?;
        let mut writer = BufWriter::new(out);
        let mut limited = (&mut decoder).take(entry.size);
        let copied = io::copy(&mut limited, &mut writer)
            .map_err(|e| WxError::Other(format!("解包文件 {} 失败: {e}", entry.path)))?;
        if copied != entry.size {
            return Err(WxError::Other(format!(
                "归档内容不完整: {}（期望 {} 字节，实际 {} 字节）",
                entry.path, entry.size, copied
            )));
        }
        writer
            .flush()
            .map_err(|e| WxError::Other(format!("写入解包文件 {} 失败: {e}", entry.path)))?;
        drop(writer);
        plain_bytes = plain_bytes.saturating_add(entry.size);
    }

    // 把 zstd 流读到 EOF：这样才会触发加密层读取结束块并校验最后一块；
    // 如果多出明文字节，说明载荷本身被塞了东西，也要拒绝。
    let mut probe = [0u8; 1];
    match decoder.read(&mut probe) {
        Ok(0) => (),
        Ok(_) => return Err(WxError::Other("归档载荷末尾有多余数据".into())),
        Err(e) => return Err(WxError::Other(format!("校验归档末尾失败: {e}"))),
    }
    let buffered = decoder.finish();
    if !buffered.buffer().is_empty() {
        return Err(WxError::Other("归档载荷末尾有多余数据".into()));
    }
    let mut chunk_reader = buffered.into_inner();
    chunk_reader.verify_finished()?;

    fs::rename(&stage_path, &out_dir)
        .map_err(|e| WxError::Other(format!("落盘解包目录失败: {e}")))?;
    stage_guard.disarm();

    Ok(UnpackReport {
        out_dir: out_dir.display().to_string(),
        files: manifest.files.len(),
        plain_bytes,
        archive_bytes: archive_meta.len(),
    })
}

fn validate_password(password: &str) -> Result<()> {
    if password.is_empty() {
        return Err(WxError::Other("归档密码不能为空".into()));
    }
    Ok(())
}

fn encode_header(salt: &[u8; SALT_LEN], iterations: u32) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(MAGIC);
    header[8] = FORMAT_VERSION;
    header[9] = KDF_PBKDF2_SHA256;
    header[10] = CIPHER_AES256CBC_HMAC;
    header[11] = CHUNK_LOG2;
    header[12..16].copy_from_slice(&iterations.to_le_bytes());
    header[16..32].copy_from_slice(salt);
    header
}

fn parse_header(header: &[u8; HEADER_LEN]) -> Result<(u32, [u8; SALT_LEN])> {
    if &header[0..8] != MAGIC {
        return Err(WxError::Other(
            "不是 wxlink 加密归档（文件头不匹配）".into(),
        ));
    }
    if header[8] != FORMAT_VERSION {
        return Err(WxError::Other(format!(
            "不支持的加密归档版本: {}（当前支持版本 {FORMAT_VERSION}）",
            header[8]
        )));
    }
    if header[9] != KDF_PBKDF2_SHA256 || header[10] != CIPHER_AES256CBC_HMAC {
        return Err(WxError::Other("加密归档使用了不支持的算法参数".into()));
    }
    if header[11] != CHUNK_LOG2 {
        return Err(WxError::Other("加密归档使用了不支持的分块大小".into()));
    }
    let iterations = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    if !(MIN_PBKDF2_ITERATIONS..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
        return Err(WxError::Other(format!(
            "加密归档的密钥派生迭代次数不合理: {iterations}"
        )));
    }
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&header[16..32]);
    Ok((iterations, salt))
}

fn derive_keys(password: &str, salt: &[u8; SALT_LEN], iterations: u32) -> Result<Keys> {
    let mut out = [0u8; 96];
    pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations, &mut out);
    let mut keys = Keys {
        enc: [0u8; 32],
        mac: [0u8; 32],
        iv: [0u8; 32],
    };
    keys.enc.copy_from_slice(&out[0..32]);
    keys.mac.copy_from_slice(&out[32..64]);
    keys.iv.copy_from_slice(&out[64..96]);
    Ok(keys)
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    // HMAC 的 inner/outer pad 只由 password 决定，预算一次后逐轮 clone 即可；
    // 与原每次 new_from_slice 的数学结果逐位一致，省去几十万次 key pad 重算。
    let base_mac = HmacSha256::new_from_slice(password).expect("HMAC-SHA256 接受任意长度密钥");
    let iterations = iterations.max(1);
    let mut offset = 0usize;
    let mut block_index = 1u32;
    while offset < out.len() {
        let mut mac = base_mac.clone();
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u;
        for _ in 1..iterations {
            let mut mac = base_mac.clone();
            mac.update(&u);
            u = mac.finalize().into_bytes();
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= b;
            }
        }
        let take = (out.len() - offset).min(t.len());
        out[offset..offset + take].copy_from_slice(&t[..take]);
        offset += take;
        block_index = block_index.wrapping_add(1);
    }
}

fn random_bytes(buf: &mut [u8]) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        let status = unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status.0 < 0 {
            return Err(WxError::Other(format!(
                "系统随机数生成失败: NTSTATUS 0x{:08X}",
                status.0 as u32
            )));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .map_err(|e| WxError::Other(format!("系统随机数不可用: {e}")))
    }
}

fn unique_nanos() -> u128 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    nanos.wrapping_add(seq)
}

fn derive_iv(keys: &Keys, index: u64) -> [u8; 16] {
    let mut mac = HmacSha256::new_from_slice(&keys.iv).expect("HMAC-SHA256 接受任意长度密钥");
    mac.update(b"wxarc-iv-v1");
    mac.update(&index.to_le_bytes());
    let out = mac.finalize().into_bytes();
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&out[..16]);
    iv
}

fn compute_tag(
    keys: &Keys,
    header: &[u8; HEADER_LEN],
    index: u64,
    len: usize,
    ciphertext: &[u8],
) -> [u8; TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(&keys.mac).expect("HMAC-SHA256 接受任意长度密钥");
    mac.update(b"wxarc-chunk-v1");
    mac.update(header);
    mac.update(&index.to_le_bytes());
    mac.update(&(len as u32).to_le_bytes());
    mac.update(ciphertext);
    let out = mac.finalize().into_bytes();
    let mut tag = [0u8; TAG_LEN];
    tag.copy_from_slice(&out);
    tag
}

fn verify_tag(
    keys: &Keys,
    header: &[u8; HEADER_LEN],
    index: u64,
    len: usize,
    ciphertext: &[u8],
    tag: &[u8; TAG_LEN],
) -> Result<()> {
    let mut mac = HmacSha256::new_from_slice(&keys.mac).expect("HMAC-SHA256 接受任意长度密钥");
    mac.update(b"wxarc-chunk-v1");
    mac.update(header);
    mac.update(&index.to_le_bytes());
    mac.update(&(len as u32).to_le_bytes());
    mac.update(ciphertext);
    mac.verify_slice(tag).map_err(|_| {
        WxError::Other(format!(
            "加密归档第 {index} 块认证失败：密码错误、文件被篡改或已损坏"
        ))
    })
}

fn encrypt_chunk_into(
    keys: &Keys,
    header: &[u8; HEADER_LEN],
    index: u64,
    plain: &[u8],
    out: &mut Vec<u8>,
) -> Result<[u8; TAG_LEN]> {
    if plain.len() > CHUNK_SIZE {
        return Err(WxError::Other("归档分块超过上限".into()));
    }
    let pad = 16 - (plain.len() % 16);
    out.clear();
    out.extend_from_slice(plain);
    out.resize(plain.len() + pad, 0);
    let iv = derive_iv(keys, index);
    let enc = Aes256CbcEnc::new((&keys.enc).into(), (&iv).into());
    let _ = enc
        .encrypt_padded_mut::<Pkcs7>(out.as_mut_slice(), plain.len())
        .map_err(|_| WxError::Other("加密归档分块失败".into()))?;
    Ok(compute_tag(
        keys,
        header,
        index,
        plain.len(),
        out.as_slice(),
    ))
}

fn decrypt_chunk_into(
    keys: &Keys,
    header: &[u8; HEADER_LEN],
    index: u64,
    expected_len: usize,
    ciphertext: &[u8],
    tag: &[u8; TAG_LEN],
    out: &mut Vec<u8>,
) -> Result<()> {
    verify_tag(keys, header, index, expected_len, ciphertext, tag)?;
    let ct_len = ((expected_len / 16) + 1) * 16;
    if expected_len > CHUNK_SIZE || ciphertext.len() != ct_len {
        return Err(WxError::Other("加密归档分块长度不合法".into()));
    }
    out.clear();
    out.extend_from_slice(ciphertext);
    let iv = derive_iv(keys, index);
    let dec = Aes256CbcDec::new((&keys.enc).into(), (&iv).into());
    let plain_len = match dec.decrypt_padded_mut::<Pkcs7>(out.as_mut_slice()) {
        Ok(plain) => plain.len(),
        Err(_) => {
            // 失败时清空 out，保证调用方复用的明文缓冲绝不暴露未通过校验的字节。
            out.clear();
            return Err(WxError::Other("加密归档解密失败：分块长度异常".into()));
        }
    };
    if plain_len != expected_len {
        out.clear();
        return Err(WxError::Other(
            "加密归档解密长度与记录不一致（文件已损坏）".into(),
        ));
    }
    out.truncate(plain_len);
    Ok(())
}

fn crypto_io(e: WxError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

struct ChunkWriter<W: Write> {
    inner: W,
    header: [u8; HEADER_LEN],
    keys: Keys,
    buf: Vec<u8>,
    ct_buf: Vec<u8>,
    index: u64,
    chunks: u64,
    plain_bytes: u64,
}

impl<W: Write> ChunkWriter<W> {
    fn new(inner: W, header: [u8; HEADER_LEN], keys: Keys) -> Self {
        Self {
            inner,
            header,
            keys,
            buf: Vec::with_capacity(CHUNK_SIZE),
            ct_buf: Vec::with_capacity(CHUNK_SIZE + 16),
            index: 0,
            chunks: 0,
            plain_bytes: 0,
        }
    }

    // 直接借 self.buf 切片写出后 clear 复用容量，密文也写进复用 ct_buf，
    // 避免每满 64 KiB 就 mem::replace 换新 Vec 并额外分配密文 Vec。
    fn emit_pending(&mut self) -> io::Result<()> {
        let tag = encrypt_chunk_into(
            &self.keys,
            &self.header,
            self.index,
            &self.buf,
            &mut self.ct_buf,
        )
        .map_err(crypto_io)?;
        self.inner
            .write_all(&(self.buf.len() as u32).to_le_bytes())?;
        self.inner.write_all(&self.ct_buf)?;
        self.inner.write_all(&tag)?;
        self.plain_bytes += self.buf.len() as u64;
        self.index += 1;
        self.chunks += 1;
        self.buf.clear();
        Ok(())
    }

    fn finish(mut self) -> io::Result<(W, u64, u64)> {
        if !self.buf.is_empty() {
            self.emit_pending()?;
        }
        self.inner.write_all(&0u32.to_le_bytes())?;
        let tag = compute_tag(&self.keys, &self.header, self.index, 0, &[]);
        self.inner.write_all(&tag)?;
        self.inner.flush()?;
        Ok((self.inner, self.chunks, self.plain_bytes))
    }
}

impl<W: Write> Write for ChunkWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut offset = 0usize;
        while offset < data.len() {
            let room = CHUNK_SIZE - self.buf.len();
            let take = room.min(data.len() - offset);
            self.buf.extend_from_slice(&data[offset..offset + take]);
            offset += take;
            if self.buf.len() == CHUNK_SIZE {
                self.emit_pending()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct ChunkReader<R: Read> {
    inner: R,
    header: [u8; HEADER_LEN],
    keys: Keys,
    index: u64,
    buf: Vec<u8>,
    ct_buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<R: Read> ChunkReader<R> {
    fn new(inner: R, header: [u8; HEADER_LEN], keys: Keys) -> Self {
        Self {
            inner,
            header,
            keys,
            index: 0,
            buf: Vec::new(),
            ct_buf: Vec::new(),
            pos: 0,
            eof: false,
        }
    }

    fn read_next_chunk(&mut self) -> Result<bool> {
        let mut len_buf = [0u8; 4];
        self.inner
            .read_exact(&mut len_buf)
            .map_err(|e| WxError::Other(format!("加密归档被截断或读取失败: {e}")))?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > CHUNK_SIZE {
            return Err(WxError::Other(format!("加密归档分块长度超限: {len}")));
        }
        if len == 0 {
            let mut tag = [0u8; TAG_LEN];
            self.inner
                .read_exact(&mut tag)
                .map_err(|e| WxError::Other(format!("加密归档结束块不完整: {e}")))?;
            verify_tag(&self.keys, &self.header, self.index, 0, &[], &tag)?;
            let mut extra = [0u8; 1];
            match self.inner.read(&mut extra) {
                Ok(0) => {}
                Ok(_) => return Err(WxError::Other("加密归档结束标记后还有多余数据".into())),
                Err(e) => return Err(WxError::Other(format!("读取加密归档末尾失败: {e}"))),
            }
            self.eof = true;
            self.buf.clear();
            self.pos = 0;
            return Ok(false);
        }
        let ct_len = ((len / 16) + 1) * 16;
        self.ct_buf.clear();
        self.ct_buf.resize(ct_len, 0);
        self.inner
            .read_exact(&mut self.ct_buf)
            .map_err(|e| WxError::Other(format!("加密归档分块不完整: {e}")))?;
        let mut tag = [0u8; TAG_LEN];
        self.inner
            .read_exact(&mut tag)
            .map_err(|e| WxError::Other(format!("加密归档认证标签不完整: {e}")))?;
        self.buf.clear();
        decrypt_chunk_into(
            &self.keys,
            &self.header,
            self.index,
            len,
            &self.ct_buf,
            &tag,
            &mut self.buf,
        )?;
        self.pos = 0;
        self.index += 1;
        Ok(true)
    }

    fn verify_finished(&mut self) -> Result<()> {
        if self.pos < self.buf.len() {
            return Err(WxError::Other("加密归档载荷末尾有多余数据".into()));
        }
        if !self.eof {
            match self.read_next_chunk()? {
                false => {}
                true => return Err(WxError::Other("加密归档载荷末尾有多余数据".into())),
            }
        }
        if self.pos < self.buf.len() {
            return Err(WxError::Other("加密归档载荷末尾有多余数据".into()));
        }
        Ok(())
    }
}

impl<R: Read> Read for ChunkReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            match self.read_next_chunk() {
                Ok(true) => continue,
                Ok(false) => return Ok(0),
                Err(e) => return Err(crypto_io(e)),
            }
        }
    }
}

fn is_excluded_root_name(rel: &Path, exclude_root_names: &[&str]) -> bool {
    if exclude_root_names.is_empty() {
        return false;
    }
    match rel.components().next() {
        Some(Component::Normal(name)) => exclude_root_names
            .iter()
            .any(|ex| name == std::ffi::OsStr::new(*ex)),
        _ => false,
    }
}

fn collect_pack_files(
    input: &Path,
    exclude: Option<&Path>,
    exclude_root_names: &[&str],
) -> Result<Vec<PackFile>> {
    let meta = fs::metadata(input)
        .map_err(|e| WxError::Other(format!("打不开输入 {}: {e}", input.display())))?;
    let mut out = Vec::new();
    if meta.is_file() {
        let name = input
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| WxError::Other("输入文件名不是 UTF-8，无法写入归档清单".into()))?;
        validate_manifest_path(name)?;
        if is_excluded_root_name(Path::new(name), exclude_root_names) {
            return Ok(out);
        }
        if let Some(ex) = exclude {
            if let Ok(canon) = fs::canonicalize(input) {
                if canon == ex {
                    return Err(WxError::Other("输入文件与输出归档不能是同一个文件".into()));
                }
            }
        }
        out.push(PackFile {
            rel: name.to_string(),
            path: input.to_path_buf(),
            size: meta.len(),
        });
        return Ok(out);
    }
    let root =
        fs::canonicalize(input).map_err(|e| WxError::Other(format!("解析输入目录失败: {e}")))?;
    walk_pack_dir(&root, &root, exclude, exclude_root_names, &mut out)?;
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

fn walk_pack_dir(
    root: &Path,
    dir: &Path,
    exclude: Option<&Path>,
    exclude_root_names: &[&str],
    out: &mut Vec<PackFile>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| WxError::Other(format!("读取目录 {} 失败: {e}", dir.display())))?
        .collect::<io::Result<_>>()
        .map_err(|e| WxError::Other(format!("枚举待归档文件失败: {e}")))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .map_err(|_| WxError::Other("计算归档相对路径失败".into()))?;
        // 只按根目录下的第一段名称过滤：命中目录整棵跳过，不递归也不检查里面的链接。
        if is_excluded_root_name(rel, exclude_root_names) {
            continue;
        }
        let ft = entry
            .metadata()
            .map_err(|e| WxError::Other(format!("读取文件类型失败: {e}")))?;
        if is_link(&ft) {
            return Err(WxError::Other(format!(
                "不支持打包符号链接: {}",
                path.display()
            )));
        }
        if let Some(ex) = exclude {
            if path == ex {
                continue;
            }
        }
        if ft.is_dir() {
            walk_pack_dir(root, &path, exclude, exclude_root_names, out)?;
        } else if ft.is_file() {
            let rel_s = path_to_slash(rel)?;
            validate_manifest_path(&rel_s)?;
            let size = ft.len();
            out.push(PackFile {
                rel: rel_s,
                path,
                size,
            });
        }
    }
    Ok(())
}

fn path_to_slash(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let text = seg.to_str().ok_or_else(|| {
                    WxError::Other(format!("文件名不是 UTF-8，无法归档: {}", rel.display()))
                })?;
                parts.push(text.to_string());
            }
            _ => {
                return Err(WxError::Other(format!(
                    "归档路径包含不支持的片段: {}",
                    rel.display()
                )))
            }
        }
    }
    if parts.is_empty() {
        return Err(WxError::Other(format!("归档路径为空: {}", rel.display())));
    }
    Ok(parts.join("/"))
}

fn validate_manifest_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 4096
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
    {
        return Err(WxError::Other(format!("归档清单路径不合法: {path:?}")));
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(WxError::Other(format!("归档清单路径不合法: {path:?}")));
        }
        // 清单路径来自归档输入，必须按 Windows 规则收紧：结尾的点/空格会被
        // 文件系统悄悄吞掉，CON/NUL 等设备名会被映射到设备，结果都是两个
        // 不同的清单路径落到同一个文件（或根本写不进去）。
        if part.ends_with('.')
            || part.ends_with(' ')
            || part
                .chars()
                .any(|c| (c as u32) < 0x20 || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_name(part)
        {
            return Err(WxError::Other(format!("归档清单路径不合法: {path:?}")));
        }
    }
    Ok(())
}

fn is_windows_reserved_name(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

fn manifest_to_path(rel: &str) -> PathBuf {
    let mut path = PathBuf::new();
    for part in rel.split('/') {
        path.push(part);
    }
    path
}

fn read_payload_exact<R: Read>(reader: &mut R, buf: &mut [u8], what: &str) -> Result<()> {
    reader.read_exact(buf).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidData || e.kind() == io::ErrorKind::UnexpectedEof {
            WxError::Other(format!("读取归档{what}失败: {e}（密码错误或归档不完整）"))
        } else {
            WxError::Other(format!("读取归档{what}失败: {e}"))
        }
    })
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd =
            std::env::current_dir().map_err(|e| WxError::Other(format!("取当前目录失败: {e}")))?;
        Ok(cwd.join(path))
    }
}

struct TempGuard {
    path: PathBuf,
    is_dir: bool,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf, is_dir: bool) -> Self {
        Self {
            path,
            is_dir,
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.is_dir {
            let _ = fs::remove_dir_all(&self.path);
        } else {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "wxlink-wxarc-test-{tag}-{}-{}",
                std::process::id(),
                unique_nanos()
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

    fn hex_bytes(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0);
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn pbkdf2_hmac_sha256_matches_rfc_vectors() {
        // RFC 7914（亦与 RFC 8018 一致）PBKDF2-HMAC-SHA256 标准向量，dkLen=32。
        let mut out = [0u8; 32];
        for (iters, expected_hex) in [
            (
                1u32,
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            ),
            (
                2,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                4096,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
        ] {
            pbkdf2_hmac_sha256(b"password", b"salt", iters, &mut out);
            assert_eq!(
                out.as_slice(),
                hex_bytes(expected_hex).as_slice(),
                "c={iters}"
            );
        }
    }

    fn pseudo_random_bytes(len: usize, mut state: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state & 0xFF) as u8);
        }
        out
    }

    #[test]
    fn chunk_writer_reader_reuse_buffers_across_boundaries() {
        let salt = [0x5Au8; SALT_LEN];
        let header = encode_header(&salt, MIN_PBKDF2_ITERATIONS);
        for size in [
            0usize,
            1,
            15,
            16,
            17,
            65535,
            65536,
            65537,
            3 * 1024 * 1024 + 123,
        ] {
            let data = pseudo_random_bytes(size, 0x9E37_79B9_7F4A_7C15 ^ size as u64);
            let wkeys = derive_keys("pw", &salt, MIN_PBKDF2_ITERATIONS).unwrap();
            let mut writer = ChunkWriter::new(Vec::new(), header, wkeys);
            for part in data.chunks(977) {
                writer.write_all(part).unwrap();
            }
            let (raw, _chunks, plain_bytes) = writer.finish().unwrap();
            assert_eq!(plain_bytes, size as u64);

            let rkeys = derive_keys("pw", &salt, MIN_PBKDF2_ITERATIONS).unwrap();
            let mut reader = ChunkReader::new(io::Cursor::new(raw), header, rkeys);
            let mut got = Vec::with_capacity(size);
            let mut small = [0u8; 1021];
            loop {
                let n = reader.read(&mut small).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&small[..n]);
            }
            reader.verify_finished().unwrap();
            assert_eq!(got, data, "size={size}");
        }
    }

    #[test]
    fn pack_unpack_roundtrip_boundary_sizes() {
        let tmp = TempDir::new("boundaries");
        let input = tmp.path().join("src");
        fs::create_dir_all(&input).unwrap();
        let sizes = [
            0usize,
            1,
            15,
            16,
            17,
            65535,
            65536,
            65537,
            3 * 1024 * 1024 + 57,
        ];
        let mut expected = Vec::new();
        for (i, &size) in sizes.iter().enumerate() {
            let seed = 0xA5A5_1234_5678_9ABCu64 ^ (size as u64).wrapping_mul(i as u64 + 1);
            let data = pseudo_random_bytes(size, seed);
            let name = format!("f{i:02}_{size}.bin");
            fs::write(input.join(&name), &data).unwrap();
            expected.push((name, data));
        }
        let out = tmp.path().join("b.wxarc");
        pack_encrypted_dir(&input, &out, "pw").unwrap();
        let restored = tmp.path().join("dst");
        let rep = unpack_encrypted_archive(&out, &restored, "pw").unwrap();
        assert_eq!(rep.files, sizes.len());
        for (name, data) in &expected {
            assert_eq!(&fs::read(restored.join(name)).unwrap(), data, "{name}");
        }
    }

    #[test]
    fn manifest_path_validation_rejects_escape() {
        for bad in [
            "", "/abs", "a/../b", "../x", "a//b", "a\\b", "C:/x", "a/", "a\0b", "a/b.", "a/b ",
            "a/co:l", "CON", "nul.txt", "sub/COM1", "LPT9.log", "a<b", "a\u{1}b",
        ] {
            assert!(validate_manifest_path(bad).is_err(), "应拒绝 {bad:?}");
        }
        assert!(validate_manifest_path("a/b.txt").is_ok());
        assert!(validate_manifest_path("中文 文件.bin").is_ok());
        assert!(validate_manifest_path("com10.txt").is_ok());
        assert!(validate_manifest_path("a..b").is_ok());
    }

    fn sample_input(dir: &Path) {
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(
            dir.join("a.txt"),
            "机密内容-绝不能在归档里明文出现\nsecond line\n".as_bytes(),
        )
        .unwrap();
        fs::write(dir.join("empty.dat"), b"").unwrap();
        let mut big = Vec::with_capacity(70_000);
        // 用伪随机数据而不是重复字节：zstd 会把重复内容压到 64 KiB 以内，
        // 那样就测不到跨块加密/解密路径了。
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..70_000usize {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            big.push((state & 0xFF) as u8);
        }
        fs::write(dir.join("sub/b.bin"), big).unwrap();
    }

    #[test]
    fn pack_and_unpack_roundtrip_and_wrong_password() {
        let tmp = TempDir::new("roundtrip");
        let input = tmp.path().join("archive");
        sample_input(&input);
        let out = tmp.path().join("secret.wxarc");
        let password = "正确的口令-abc123";

        let pack = pack_encrypted_dir(&input, &out, password).unwrap();
        assert_eq!(pack.files, 3);
        assert!(pack.plain_bytes > 70_000);
        assert!(pack.chunks >= 2, "超过 64KiB 的载荷应分成多块");
        assert_eq!(pack.archive_bytes, fs::metadata(&out).unwrap().len());
        let raw = fs::read(&out).unwrap();
        let marker = "机密内容-绝不能在归档里明文出现".as_bytes();
        assert!(
            !raw.windows(marker.len()).any(|w| w == marker),
            "归档里不应出现明文内容"
        );

        let wrong_out = tmp.path().join("wrong");
        let err = unpack_encrypted_archive(&out, &wrong_out, "错误口令").unwrap_err();
        assert!(
            err.to_string().contains("密码错误") || err.to_string().contains("认证失败"),
            "{err}"
        );
        assert!(!wrong_out.exists(), "密码错误不能留下输出目录");
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".unpack-"))
            .collect();
        assert!(leftovers.is_empty(), "临时解包目录必须清理: {leftovers:?}");

        let ok_out = tmp.path().join("restored");
        let unpack = unpack_encrypted_archive(&out, &ok_out, password).unwrap();
        assert_eq!(unpack.files, 3);
        assert_eq!(unpack.plain_bytes, pack.plain_bytes);
        assert_eq!(
            fs::read(ok_out.join("a.txt")).unwrap(),
            fs::read(input.join("a.txt")).unwrap()
        );
        assert_eq!(
            fs::read(ok_out.join("sub/b.bin")).unwrap(),
            fs::read(input.join("sub/b.bin")).unwrap()
        );
        assert_eq!(
            fs::read(ok_out.join("empty.dat")).unwrap(),
            Vec::<u8>::new()
        );

        // 同一路径再解包必须被拒绝，避免覆盖已有明文目录。
        assert!(unpack_encrypted_archive(&out, &ok_out, password).is_err());
    }

    #[test]
    fn tampered_or_truncated_archive_is_rejected_without_leftovers() {
        let tmp = TempDir::new("tamper");
        let input = tmp.path().join("src");
        fs::create_dir_all(&input).unwrap();
        fs::write(input.join("only.txt"), b"hello archive").unwrap();
        let out = tmp.path().join("a.wxarc");
        let password = "pw";
        pack_encrypted_dir(&input, &out, password).unwrap();
        let raw = fs::read(&out).unwrap();

        // 修改第一块密文中的一个字节。
        let mut tampered = raw.clone();
        let target_offset = HEADER_LEN + 4 + 3;
        assert!(target_offset < tampered.len());
        tampered[target_offset] ^= 0x40;
        let tampered_path = tmp.path().join("tampered.wxarc");
        fs::write(&tampered_path, &tampered).unwrap();
        let out1 = tmp.path().join("out1");
        let err = unpack_encrypted_archive(&tampered_path, &out1, password).unwrap_err();
        assert!(
            err.to_string().contains("认证失败") || err.to_string().contains("密码错误"),
            "{err}"
        );
        assert!(!out1.exists());

        // 截断末尾 8 字节（结束块标签不完整）。
        let truncated_path = tmp.path().join("truncated.wxarc");
        fs::write(&truncated_path, &raw[..raw.len() - 8]).unwrap();
        let out2 = tmp.path().join("out2");
        let err = unpack_encrypted_archive(&truncated_path, &out2, password).unwrap_err();
        assert!(
            err.to_string().contains("结束块") || err.to_string().contains("截断"),
            "{err}"
        );
        assert!(!out2.exists());

        // 尾部追加垃圾字节也要被结束块后的检查拒绝。
        let mut extra = raw.clone();
        extra.extend_from_slice(b"junk");
        let extra_path = tmp.path().join("extra.wxarc");
        fs::write(&extra_path, &extra).unwrap();
        let out3 = tmp.path().join("out3");
        let err = unpack_encrypted_archive(&extra_path, &out3, password).unwrap_err();
        assert!(err.to_string().contains("多余数据"), "{err}");
        assert!(!out3.exists());

        // 空口令/缺失输入直接报错。
        assert!(pack_encrypted_dir(&input, &tmp.path().join("x.wxarc"), "").is_err());
        assert!(unpack_encrypted_archive(&out, &tmp.path().join("out4"), "").is_err());
        assert!(
            pack_encrypted_dir(&tmp.path().join("nope"), &tmp.path().join("y.wxarc"), "pw")
                .is_err()
        );
    }

    #[test]
    fn empty_directory_roundtrips_and_existing_out_is_refused() {
        let tmp = TempDir::new("emptydir");
        let input = tmp.path().join("empty");
        fs::create_dir_all(&input).unwrap();
        let out = tmp.path().join("empty.wxarc");
        let pack = pack_encrypted_dir(&input, &out, "pw").unwrap();
        assert_eq!(pack.files, 0);
        assert_eq!(pack.plain_bytes, 0);
        let restored = tmp.path().join("restored");
        let unpack = unpack_encrypted_archive(&out, &restored, "pw").unwrap();
        assert_eq!(unpack.files, 0);
        assert!(restored.is_dir());
        assert_eq!(fs::read_dir(&restored).unwrap().count(), 0);

        // 已存在的目录（即使为空）也不覆盖，避免把东西混进旧目录。
        let existing = tmp.path().join("existing");
        fs::create_dir_all(&existing).unwrap();
        assert!(unpack_encrypted_archive(&out, &existing, "pw").is_err());
        assert_eq!(fs::read_dir(&existing).unwrap().count(), 0);
    }

    #[test]
    fn replace_inside_source_preserves_unrelated_files() {
        let tmp = TempDir::new("replace");
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        let note = src.join("note.txt");
        let out = src.join("copy.wxarc");
        fs::write(&note, b"first").unwrap();
        assert!(pack_encrypted_dir(&src, &note, "pw").is_err());
        assert_eq!(fs::read(&note).unwrap(), b"first");
        pack_encrypted_dir(&src, &out, "pw").unwrap();
        fs::write(&note, b"second").unwrap();
        assert_eq!(pack_encrypted_dir(&src, &out, "pw").unwrap().files, 1);
        let dest = tmp.path().join("restored");
        unpack_encrypted_archive(&out, &dest, "pw").unwrap();
        assert_eq!(fs::read(dest.join("note.txt")).unwrap(), b"second");
    }

    #[test]
    fn pack_single_file_uses_basename() {
        let tmp = TempDir::new("single");
        let src = tmp.path().join("note.txt");
        fs::write(&src, b"single-file").unwrap();
        let out = tmp.path().join("one.wxarc");
        let rep = pack_encrypted_dir(&src, &out, "pw").unwrap();
        assert_eq!(rep.files, 1);
        let restored = tmp.path().join("restored");
        let unpack = unpack_encrypted_archive(&out, &restored, "pw").unwrap();
        assert_eq!(unpack.files, 1);
        assert_eq!(fs::read(restored.join("note.txt")).unwrap(), b"single-file");
        // 同一个文件不能既做输入又做输出。
        assert!(pack_encrypted_dir(&src, &src, "pw").is_err());
    }

    #[test]
    fn pack_excluding_skips_only_root_names_and_default_keeps_all() {
        let tmp = TempDir::new("exclude");
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join(".staging/nested")).unwrap();
        fs::create_dir_all(src.join("sub/.staging")).unwrap();
        fs::create_dir_all(src.join("objects")).unwrap();
        fs::write(src.join(".run.lock"), b"lock").unwrap();
        fs::write(src.join(".staging/plain.db"), b"staging").unwrap();
        fs::write(src.join(".staging/nested/x"), b"x").unwrap();
        fs::write(src.join("sub/.staging/keep.txt"), b"nested keep").unwrap();
        fs::write(src.join("objects/abc"), b"abc").unwrap();

        let out_ex = tmp.path().join("ex.wxarc");
        pack_encrypted_dir_excluding(&src, &out_ex, "pw", &[".staging", ".run.lock"]).unwrap();
        let dst_ex = tmp.path().join("dst_ex");
        unpack_encrypted_archive(&out_ex, &dst_ex, "pw").unwrap();
        assert!(!dst_ex.join(".run.lock").exists());
        assert!(!dst_ex.join(".staging").exists());
        assert!(dst_ex.join("objects/abc").is_file());
        // 只排除根目录同名项，子目录里的同名目录不受影响。
        assert_eq!(
            fs::read(dst_ex.join("sub/.staging/keep.txt")).unwrap(),
            b"nested keep"
        );

        // 原接口不排除 .run.lock / .staging，行为保持不变。
        let out_all = tmp.path().join("all.wxarc");
        pack_encrypted_dir(&src, &out_all, "pw").unwrap();
        let dst_all = tmp.path().join("dst_all");
        unpack_encrypted_archive(&out_all, &dst_all, "pw").unwrap();
        assert_eq!(fs::read(dst_all.join(".run.lock")).unwrap(), b"lock");
        assert_eq!(
            fs::read(dst_all.join(".staging/plain.db")).unwrap(),
            b"staging"
        );
    }
}
