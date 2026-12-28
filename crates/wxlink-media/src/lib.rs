//! WxLink 离线媒体层：`.dat` 图片解密、本地附件扫描/定位/物化。
//!
//! 这里只处理磁盘文件与字节，不依赖 `wxlink-core`、Service、SQLite 或微信进程。
//! 读取进程内存找 V2 密钥、查 `hardlink.db` 补全路径和从 `media_*.db` 提取语音
//! 属于在线适配，保留在 `wxlink-core::media` 的包装层。
//!
//! # 支持的图片格式与加密方案
//!
//! 1. **明文直通**: JPEG / PNG / GIF / WEBP / BMP 文件头直接识别。
//! 2. **V0 (单字节 XOR)**: 老版微信 `.dat`，全文件同异或字节（从魔数首字节自动推断）。
//! 3. **V1 (`07 08 56 31 08 07`)**: 微信 4.x 新版加密，前部 AES-128-ECB（固定密钥 `cfcd208495d565ef`），
//!    中间原始明文，尾部单字节 XOR（从文件尾魔数如 JPEG `FF D9` / PNG `IEND` / GIF `00 3B` 自动推断）。
//! 4. **V2 (`07 08 56 32 08 07`)**: 同 V1 结构，但使用账号级 16 字节 AES-128-ECB 密钥
//!    （支持显式传入或对给定缓冲区做匹配，缺失时显式标记 `encrypted_v2_key_missing`）。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use wxlink_common::text::sanitize_filename;
pub use wxlink_message::MediaResolution;
use wxlink_message::ParsedMessage;

pub const V1_MAGIC: [u8; 6] = [0x07, 0x08, b'V', b'1', 0x08, 0x07];
pub const V2_MAGIC: [u8; 6] = [0x07, 0x08, b'V', b'2', 0x08, 0x07];
pub const V1_AES_KEY: [u8; 16] = *b"cfcd208495d565ef";
/// 微信 4.2 部分 V2 `.dat` 在图片结束符之后额外追加的 24 字节尾缀：
/// `[4B 标记][00 00 00 00][16B 数据]`（与尾部数据使用同一个单字节 XOR 键）。
pub const V2_TRAILER_LEN: usize = 24;

/// 已识别的图片类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Jpg,
    Png,
    Gif,
    Webp,
    Bmp,
}

impl ImageKind {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpg => "image/jpeg",
            Self::Png => "image/png",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }
}

/// `.dat` 解密结果。
#[derive(Debug, Clone)]
pub struct DecryptedMedia {
    pub bytes: Vec<u8>,
    pub kind: ImageKind,
    pub version: &'static str,
}

/// 从头部魔数检测图片类型。
pub fn detect_image_header(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(ImageKind::Jpg);
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(ImageKind::Png);
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(ImageKind::Gif);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageKind::Webp);
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some(ImageKind::Bmp);
    }
    None
}

/// 检查常见图片签名，适用于只校验单块（16B）解密结果。
fn has_strict_image_magic(block: &[u8]) -> Option<ImageKind> {
    if block.len() >= 4
        && block[0] == 0xFF
        && block[1] == 0xD8
        && block[2] == 0xFF
        && matches!(block[3], 0xE0..=0xEF | 0xDB | 0xC0 | 0xC2 | 0xFE)
    {
        return Some(ImageKind::Jpg);
    }
    detect_image_header(block).filter(|k| !matches!(k, ImageKind::Bmp | ImageKind::Jpg))
}

/// 仅按切片物理末尾的固定签名匹配单字节 XOR 键。
fn detect_tail_xor_at_end(kind: ImageKind, tail: &[u8]) -> Option<u8> {
    let n = tail.len();
    match kind {
        ImageKind::Jpg => {
            if n >= 2 {
                let k0 = tail[n - 2] ^ 0xFF;
                let k1 = tail[n - 1] ^ 0xD9;
                if k0 == k1 {
                    return Some(k0);
                }
            } else if n == 1 {
                return Some(tail[0] ^ 0xD9);
            }
        }
        ImageKind::Png => {
            const IEND: [u8; 8] = [0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82];
            if n >= 8 {
                let k = tail[n - 8] ^ IEND[0];
                if IEND
                    .iter()
                    .enumerate()
                    .all(|(i, b)| tail[n - 8 + i] ^ b == k)
                {
                    return Some(k);
                }
            } else if n >= 4 {
                let k = tail[n - 4] ^ IEND[4];
                if IEND[4..]
                    .iter()
                    .enumerate()
                    .all(|(i, b)| tail[n - 4 + i] ^ b == k)
                {
                    return Some(k);
                }
            } else if n >= 2 {
                let k0 = tail[n - 2] ^ 0x60;
                let k1 = tail[n - 1] ^ 0x82;
                if k0 == k1 {
                    return Some(k0);
                }
            }
        }
        ImageKind::Gif => {
            if n >= 2 {
                let k0 = tail[n - 2];
                let k1 = tail[n - 1] ^ 0x3B;
                if k0 == k1 {
                    return Some(k0);
                }
            } else if n == 1 {
                return Some(tail[0] ^ 0x3B);
            }
        }
        ImageKind::Webp | ImageKind::Bmp => {}
    }
    None
}

/// 若尾部满足微信 4.2 的 24 字节尾缀结构（`[4B][00 00 00 00][16B]` 整体单字节 XOR），
/// 返回其 4 个零字节对应的异或值作为候选 XOR 键。
fn v2_trailer_xor_candidate(tail: &[u8]) -> Option<u8> {
    let n = tail.len();
    if n < V2_TRAILER_LEN + 2 {
        return None;
    }
    let zeros = &tail[n - 20..n - 16];
    if zeros[0] == zeros[1] && zeros[1] == zeros[2] && zeros[2] == zeros[3] {
        Some(zeros[0])
    } else {
        None
    }
}

/// 为 V2 样本选取分级：`0` = 物理末尾即标准 JPG/PNG/GIF 结束符，
/// `1` = 剥离 24 字节尾缀后匹配标准结束符，`2` = 其它（如私有 `wxgf`）。
pub fn v2_sample_priority(tail: &[u8]) -> u8 {
    let matches_any = |slice: &[u8]| {
        [ImageKind::Jpg, ImageKind::Png, ImageKind::Gif]
            .into_iter()
            .any(|kind| detect_tail_xor_at_end(kind, slice).is_some())
    };
    if tail.len() >= 2 && matches_any(tail) {
        return 0;
    }
    if let Some(tk) = v2_trailer_xor_candidate(tail) {
        let body = &tail[..tail.len() - V2_TRAILER_LEN];
        let matched = [ImageKind::Jpg, ImageKind::Png, ImageKind::Gif]
            .into_iter()
            .any(|kind| detect_tail_xor_at_end(kind, body) == Some(tk));
        if matched {
            return 1;
        }
    }
    2
}

/// 根据图片尾部固定签名反推尾部单字节 XOR 密钥及需剥离的附加尾缀长度（0 或 24）。
/// 无法确认时返回 `None`（区别于 `key = 0`）。
fn try_detect_tail_xor_with_strip(
    kind: ImageKind,
    tail: &[u8],
    hint: Option<u8>,
) -> Option<(u8, usize)> {
    if let Some(k) = hint {
        if v2_trailer_xor_candidate(tail) == Some(k)
            && detect_tail_xor_at_end(kind, &tail[..tail.len() - V2_TRAILER_LEN]) == Some(k)
        {
            return Some((k, V2_TRAILER_LEN));
        }
        return Some((k, 0));
    }
    if let Some(k) = detect_tail_xor_at_end(kind, tail) {
        return Some((k, 0));
    }
    if let Some(tk) = v2_trailer_xor_candidate(tail) {
        if detect_tail_xor_at_end(kind, &tail[..tail.len() - V2_TRAILER_LEN]) == Some(tk) {
            return Some((tk, V2_TRAILER_LEN));
        }
    }
    None
}

/// 按图片尾部签名推断单字节 XOR key（无法推断时返回 0，兼容历史调用；解密主流程用严格 Option 版本）。
pub fn detect_tail_xor(kind: ImageKind, tail: &[u8], hint: Option<u8>) -> u8 {
    try_detect_tail_xor_with_strip(kind, tail, hint)
        .map(|(k, _)| k)
        .unwrap_or(0)
}

fn aes_ecb_decrypt(ciphertext: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut out = ciphertext.to_vec();
    for chunk in out.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
    }
    out
}

fn aes_ecb_decrypt_block16(block: &[u8; 16], key: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut blk = *block;
    cipher.decrypt_block(GenericArray::from_mut_slice(&mut blk));
    blk
}

struct V1V2Parts<'a> {
    is_v2: bool,
    aes_plain: Vec<u8>,
    middle: &'a [u8],
    tail_raw: &'a [u8],
    head_probe: Vec<u8>,
}

fn unpack_v1_v2(raw: &[u8], v2_aes_key: Option<[u8; 16]>) -> Result<V1V2Parts<'_>, String> {
    let is_v2 = raw.starts_with(&V2_MAGIC);
    let aes_size = u32::from_le_bytes([raw[6], raw[7], raw[8], raw[9]]) as usize;
    let xor_size = u32::from_le_bytes([raw[10], raw[11], raw[12], raw[13]]) as usize;

    let key = if is_v2 {
        v2_aes_key.ok_or_else(|| "encrypted_v2_key_missing".to_string())?
    } else {
        V1_AES_KEY
    };

    let pkcs7_pad = if aes_size == 0 {
        0
    } else {
        (aes_size / 16 + 1) * 16
    };
    let min_pad = if aes_size == 0 {
        0
    } else {
        aes_size.div_ceil(16) * 16
    };
    let pad_len = if 15 + pkcs7_pad + xor_size <= raw.len() {
        pkcs7_pad
    } else if 15 + min_pad + xor_size <= raw.len() {
        min_pad
    } else {
        return Err(format!(
            "dat_truncated(len={}, aes_size={}, xor_size={})",
            raw.len(),
            aes_size,
            xor_size
        ));
    };

    let mut aes_plain = aes_ecb_decrypt(&raw[15..15 + pad_len], &key);
    if aes_plain.len() > aes_size {
        aes_plain.truncate(aes_size);
    }

    let mid_start = 15 + pad_len;
    let tail_start = raw.len() - xor_size;
    let middle = &raw[mid_start..tail_start];
    let tail_raw = &raw[tail_start..];

    let mut head_probe = Vec::with_capacity(16);
    head_probe.extend_from_slice(&aes_plain[..aes_plain.len().min(16)]);
    if head_probe.len() < 16 {
        let need = 16 - head_probe.len();
        head_probe.extend_from_slice(&middle[..middle.len().min(need)]);
    }
    Ok(V1V2Parts {
        is_v2,
        aes_plain,
        middle,
        tail_raw,
        head_probe,
    })
}

/// 解密 V1/V2 `.dat` 内的微信私有 `wxgf`（WxAM）原始容器字节。
///
/// 尾部单字节 XOR 键优先使用 `xor_hint`（如 `kvcomm` 派生的 `code & 0xFF`），
/// 否则从 24 字节尾缀中的 4 个重复零字节反推。
pub fn decrypt_wxgf_raw(
    raw: &[u8],
    v2_aes_key: Option<[u8; 16]>,
    xor_hint: Option<u8>,
) -> Result<Vec<u8>, String> {
    if raw.len() < 15 || !(raw.starts_with(&V1_MAGIC) || raw.starts_with(&V2_MAGIC)) {
        return Err("not_v1_v2_dat".to_string());
    }
    let parts = unpack_v1_v2(raw, v2_aes_key)?;
    if !parts.head_probe.starts_with(b"wxgf") {
        return Err("not_wxgf_payload".to_string());
    }
    let tail_key = if parts.tail_raw.is_empty() {
        0
    } else {
        xor_hint
            .or_else(|| v2_trailer_xor_candidate(parts.tail_raw))
            .ok_or_else(|| "wxgf_tail_xor_key_missing".to_string())?
    };
    let mut out =
        Vec::with_capacity(parts.aes_plain.len() + parts.middle.len() + parts.tail_raw.len());
    out.extend_from_slice(&parts.aes_plain);
    out.extend_from_slice(parts.middle);
    out.extend(parts.tail_raw.iter().map(|b| b ^ tail_key));
    Ok(out)
}

/// 从已解密的 `wxgf` 容器中提取主 HEVC (H.265) Annex-B 码流切片。
///
/// 微信 `wxgf` 头部可能带有 ICC 色彩配置文件（`mntrRGB XYZ `），其后是若干个
/// `[4B 大端长度][00 00 00 01 <NAL>]` 分块；双流（alpha 掩码 + 彩色主图）时自动挑最大的 VPS 分块。
pub fn extract_wxgf_hevc(wxgf: &[u8]) -> Option<&[u8]> {
    if wxgf.len() < 16 || !wxgf.starts_with(b"wxgf") {
        return None;
    }
    let is_hevc_vps = |buf: &[u8], off: usize| -> bool {
        off + 5 <= buf.len()
            && buf[off] == 0
            && buf[off + 1] == 0
            && buf[off + 2] == 0
            && buf[off + 3] == 1
            && ((buf[off + 4] >> 1) & 0x3F) == 32
    };
    let scan_limit = wxgf.len().saturating_sub(5).min(32 * 1024);
    let vps = (4..=scan_limit).find(|&i| is_hevc_vps(wxgf, i))?;

    // 沿 [beU32 len][Annex-B chunk] 链挑选最大的 VPS 主图分块（跳过 alpha 小掩码分块）。
    let mut pos = vps - 4;
    let mut best: Option<&[u8]> = None;
    while pos + 4 <= wxgf.len() {
        let clen =
            u32::from_be_bytes([wxgf[pos], wxgf[pos + 1], wxgf[pos + 2], wxgf[pos + 3]]) as usize;
        if clen <= 4 || pos + 4 + clen > wxgf.len() {
            break;
        }
        let start = pos + 4;
        if is_hevc_vps(wxgf, start) && best.is_none_or(|b| clen > b.len()) {
            best = Some(&wxgf[start..start + clen]);
        }
        pos = start + clen;
    }
    if best.is_some() {
        return best;
    }

    // 兜底：若长度头不符合连续分块约定，直接从 VPS 切到末尾（有 24B 尾缀则剥离）。
    let mut end = wxgf.len();
    if end >= vps + V2_TRAILER_LEN && wxgf[end - 20..end - 16] == [0, 0, 0, 0] {
        end -= V2_TRAILER_LEN;
    }
    (end > vps + 5).then_some(&wxgf[vps..end])
}

/// 解密微信图片 `.dat`（自动识别明文、V1、V2 与 V0 单字节 XOR）。
pub fn decrypt_dat(
    raw: &[u8],
    v2_aes_key: Option<[u8; 16]>,
    xor_hint: Option<u8>,
) -> Result<DecryptedMedia, String> {
    if raw.is_empty() {
        return Err("empty_file".into());
    }
    if let Some(kind) = detect_image_header(raw) {
        return Ok(DecryptedMedia {
            bytes: raw.to_vec(),
            kind,
            version: "plain",
        });
    }

    if raw.len() >= 15 && (raw.starts_with(&V1_MAGIC) || raw.starts_with(&V2_MAGIC)) {
        let parts = unpack_v1_v2(raw, v2_aes_key)?;
        if parts.head_probe.starts_with(b"wxgf") {
            return Err("unsupported_wxgf_format".to_string());
        }
        let kind = detect_image_header(&parts.head_probe).ok_or_else(|| {
            if parts.is_v2 {
                "encrypted_v2_key_mismatch".to_string()
            } else {
                "dat_v1_header_mismatch".to_string()
            }
        })?;

        // 尾部非空却无法从结束魔数（或 24B 尾缀前的结束魔数）确认 XOR key 时，
        // 绝不能拿 key=0 把加密乱码拼进图片——JPEG 容错解码会把残缺流解成「顶部正常+其余全灰」。
        let (tail_key, strip_len) = if parts.tail_raw.is_empty() {
            (0, 0)
        } else {
            try_detect_tail_xor_with_strip(kind, parts.tail_raw, xor_hint)
                .ok_or_else(|| "dat_tail_xor_key_unresolved".to_string())?
        };
        let tail_payload = &parts.tail_raw[..parts.tail_raw.len() - strip_len];
        let mut out =
            Vec::with_capacity(parts.aes_plain.len() + parts.middle.len() + tail_payload.len());
        out.extend_from_slice(&parts.aes_plain);
        out.extend_from_slice(parts.middle);
        out.extend(tail_payload.iter().map(|b| b ^ tail_key));

        return Ok(DecryptedMedia {
            bytes: out,
            kind,
            version: if parts.is_v2 { "v2_aes" } else { "v1_aes" },
        });
    }

    // V0：老版微信单字节 XOR
    const PREFIXES: &[(&[u8], ImageKind)] = &[
        (&[0xFF, 0xD8, 0xFF], ImageKind::Jpg),
        (
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
            ImageKind::Png,
        ),
        (b"GIF87a", ImageKind::Gif),
        (b"GIF89a", ImageKind::Gif),
        (b"BM", ImageKind::Bmp),
    ];
    for (sig, _) in PREFIXES {
        if raw.len() >= sig.len() {
            let k = raw[0] ^ sig[0];
            if sig.iter().enumerate().all(|(i, b)| raw[i] ^ b == k) {
                let out: Vec<u8> = raw.iter().map(|b| b ^ k).collect();
                if let Some(kind) = detect_image_header(&out) {
                    return Ok(DecryptedMedia {
                        bytes: out,
                        kind,
                        version: "v0_xor",
                    });
                }
            }
        }
    }

    Err("unknown_dat_format".into())
}

/// 读取并解密 `.dat` 文件，写入 `<dst_without_ext>.<ext>`。
pub fn decrypt_dat_file(
    src: &Path,
    dst_without_ext: &Path,
    v2_aes_key: Option<[u8; 16]>,
    xor_hint: Option<u8>,
) -> Result<(PathBuf, &'static str, &'static str, u64), String> {
    // 明文判定与 decrypt_dat 共用纯函数 detect_image_header（最长只看前 12 字节）。
    // 命中明文头直接系统级复制，避免整文件读入内存再复制一份写出（20MB 图原先双缓冲 40MB）；
    // 读头失败则回退 fs::read，保持原 read 错误文案不变。
    if let Ok(head) = read_head(src, 12) {
        if let Some(kind) = detect_image_header(&head) {
            let out_path = dst_without_ext.with_extension(kind.ext());
            // 极端情况下目标路径与源路径相同时回退内存读写，避免 fs::copy 自覆盖。
            if out_path != src {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                let size = fs::copy(src, &out_path)
                    .map_err(|e| format!("write {}: {e}", out_path.display()))?;
                // ver = "plain" 时 resolve_image 对应 status = "copied"，与原 decrypt_dat 明文分支一致。
                return Ok((out_path, kind.mime(), "plain", size));
            }
        }
    }

    let raw = fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let dec = decrypt_dat(&raw, v2_aes_key, xor_hint)?;
    let out_path = dst_without_ext.with_extension(dec.kind.ext());
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let size = dec.bytes.len() as u64;
    fs::write(&out_path, &dec.bytes).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok((out_path, dec.kind.mime(), dec.version, size))
}

/// 解析 16 字符 ASCII 密钥（如 `cfcd208495d565ef`）或 32 位十六进制密钥。
pub fn parse_aes16_key(s: &str) -> Result<[u8; 16], String> {
    let trimmed = s.trim();
    if trimmed.len() == 16 && trimmed.is_ascii() {
        let mut out = [0u8; 16];
        out.copy_from_slice(trimmed.as_bytes());
        return Ok(out);
    }
    if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16)
                .map_err(|e| format!("invalid hex key: {e}"))?;
        }
        return Ok(out);
    }
    Err("图片 AES 密钥必须是 16 字符 ASCII 或 32 位十六进制字符串".into())
}

fn try_hex32_candidate(slice: &[u8], sample_block: &[u8; 16]) -> Option<[u8; 16]> {
    if slice.len() != 32 {
        return None;
    }
    // 变体 A：32 位 hex 字符串取前 16 个 ASCII 字节
    let mut prefix16 = [0u8; 16];
    prefix16.copy_from_slice(&slice[..16]);
    if has_strict_image_magic(&aes_ecb_decrypt_block16(sample_block, &prefix16)).is_some() {
        return Some(prefix16);
    }
    // 变体 B：32 位 hex 解码为 16 字节原始密钥
    if let Ok(hex_str) = std::str::from_utf8(slice) {
        if let Ok(raw16) = parse_aes16_key(hex_str) {
            if has_strict_image_magic(&aes_ecb_decrypt_block16(sample_block, &raw16)).is_some() {
                return Some(raw16);
            }
        }
    }
    None
}

/// 从账号目录名（如 `wxid_demo_self_da91`）提取裸 `wxid` 候选（去重、保序）。
pub fn account_wxid_candidates(account_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Some(name) = account_root.file_name().and_then(|s| s.to_str()) else {
        return out;
    };
    let name = name.trim();
    if name.is_empty() {
        return out;
    }
    if let Some((base, suffix)) = name.rsplit_once('_') {
        if !base.is_empty() && suffix.len() == 4 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push(base.to_string());
        }
    }
    if !out.iter().any(|s| s == name) {
        out.push(name.to_string());
    }
    out
}

/// 从 `%APPDATA%\Tencent\xwechat\net*\kvcomm\` 的 `key_<code>_*.statistic` 文件名
/// 离线收集候选数字 `code`（跳过 0 与非数字，去重并保持 `net/kvcomm` 优先）。
pub fn collect_kvcomm_codes(xwechat_appdata_dir: &Path) -> Vec<u64> {
    let Ok(rd) = fs::read_dir(xwechat_appdata_dir) else {
        return Vec::new();
    };
    let mut net_dirs: Vec<PathBuf> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let is_net = s == "net" || s.starts_with("net_");
            (is_net && e.file_type().is_ok_and(|t| t.is_dir())).then(|| e.path().join("kvcomm"))
        })
        .filter(|p| p.is_dir())
        .collect();
    net_dirs.sort_by_key(|p| {
        let is_primary = p
            .parent()
            .and_then(|par| par.file_name())
            .and_then(|n| n.to_str())
            == Some("net");
        (!is_primary, p.clone())
    });

    let mut codes = Vec::new();
    for kv_dir in net_dirs {
        let Ok(files) = fs::read_dir(&kv_dir) else {
            continue;
        };
        let mut names: Vec<String> = files
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        names.sort();
        for fname in names {
            if !fname.ends_with(".statistic") {
                continue;
            }
            let Some(rest) = fname.strip_prefix("key_") else {
                continue;
            };
            let Some(code_str) = rest.split('_').next() else {
                continue;
            };
            if let Ok(code) = code_str.parse::<u64>() {
                if code != 0 && !codes.contains(&code) {
                    codes.push(code);
                }
            }
        }
    }
    codes
}

/// 按微信 4.x `kvcomm` 统计文件名离线派生 V2 图片 AES-128 密钥：
/// `key = md5(format!("{code}{wxid}"))[..16]`，`xor_hint = (code & 0xFF) as u8`。
///
/// 仅在本地目录与样本字节间做只读计算并交叉验证，不接触进程内存、不落盘保存密钥。
pub fn derive_v2_image_key_from_kvcomm(
    xwechat_appdata_dir: &Path,
    account_root: &Path,
    samples: &[&[u8]],
) -> Option<([u8; 16], u8)> {
    if samples.is_empty() {
        return None;
    }
    let codes = collect_kvcomm_codes(xwechat_appdata_dir);
    let wxids = account_wxid_candidates(account_root);
    if codes.is_empty() || wxids.is_empty() {
        return None;
    }

    let mut candidates = Vec::with_capacity(codes.len() * wxids.len());
    for code in codes {
        let xor_hint = (code & 0xFF) as u8;
        for wxid in &wxids {
            let digest = format!("{:x}", md5::compute(format!("{code}{wxid}").as_bytes()));
            let mut key = [0u8; 16];
            key.copy_from_slice(&digest.as_bytes()[..16]);
            candidates.push((key, xor_hint));
        }
    }

    // 第一轮：严格校验至少一个标准 JPG/PNG/GIF 样本能完整解密（零误判）
    for &(key, xor_hint) in &candidates {
        for sample in samples {
            if sample.len() >= 31
                && sample.starts_with(&V2_MAGIC)
                && (decrypt_dat(sample, Some(key), Some(xor_hint)).is_ok()
                    || decrypt_dat(sample, Some(key), None).is_ok())
            {
                return Some((key, xor_hint));
            }
        }
    }
    // 第二轮：若样本全是私有 wxgf 原图，允许精确 `wxgf` 头作为弱兜底匹配
    for &(key, xor_hint) in &candidates {
        for sample in samples {
            if sample.len() >= 31
                && sample.starts_with(&V2_MAGIC)
                && decrypt_dat(sample, Some(key), Some(xor_hint))
                    .is_err_and(|e| e == "unsupported_wxgf_format")
            {
                return Some((key, xor_hint));
            }
        }
    }
    None
}

/// 在给定内存缓冲区中搜索与 V2 `.dat` 首块匹配的 AES-128 密钥
/// （支持独立 16/32 位 ASCII hex 与 UTF-16LE 16/32 位 hex，含大小写及原字节解码）。
pub fn find_v2_image_key_in_buffer(buf: &[u8], sample_block: &[u8; 16]) -> Option<[u8; 16]> {
    if buf.len() < 16 {
        return None;
    }
    let is_hex = |b: u8| b.is_ascii_hexdigit();
    let mut run = 0usize;
    for (i, &b) in buf.iter().enumerate() {
        if is_hex(b) {
            run += 1;
            let next_hex = i + 1 < buf.len() && is_hex(buf[i + 1]);
            if !next_hex {
                if run == 16 {
                    let mut cand = [0u8; 16];
                    cand.copy_from_slice(&buf[i + 1 - 16..=i]);
                    let dec = aes_ecb_decrypt_block16(sample_block, &cand);
                    if has_strict_image_magic(&dec).is_some() {
                        return Some(cand);
                    }
                } else if run == 32 {
                    if let Some(found) = try_hex32_candidate(&buf[i + 1 - 32..=i], sample_block) {
                        return Some(found);
                    }
                }
            }
        } else {
            run = 0;
        }
    }

    // 变体 C：Qt QString UTF-16LE 连续 16 或 32 个 hex 字符
    if buf.len() >= 32 {
        let mut i = 0usize;
        while i + 32 <= buf.len() {
            if is_hex(buf[i]) && buf[i + 1] == 0 {
                let mut u16_hex = [0u8; 32];
                let mut len = 0usize;
                while len < 32 && i + (len + 1) * 2 <= buf.len() {
                    let ch = buf[i + len * 2];
                    if !is_hex(ch) || buf[i + len * 2 + 1] != 0 {
                        break;
                    }
                    u16_hex[len] = ch;
                    len += 1;
                }
                if len == 16 || len == 32 {
                    let next_u16 = i + (len + 1) * 2 <= buf.len()
                        && is_hex(buf[i + len * 2])
                        && buf[i + len * 2 + 1] == 0;
                    if !next_u16 {
                        if len == 16 {
                            let mut cand = [0u8; 16];
                            cand.copy_from_slice(&u16_hex[..16]);
                            if has_strict_image_magic(&aes_ecb_decrypt_block16(sample_block, &cand))
                                .is_some()
                            {
                                return Some(cand);
                            }
                        } else if let Some(found) = try_hex32_candidate(&u16_hex, sample_block) {
                            return Some(found);
                        }
                    }
                    i += len * 2;
                    continue;
                }
                if len > 0 {
                    // 跳过整段非 16/32 的 hex run（若超过 32 则继续向后吞完以免切出假边界）
                    let mut end = i + len * 2;
                    while end + 2 <= buf.len() && is_hex(buf[end]) && buf[end + 1] == 0 {
                        end += 2;
                    }
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
    }
    None
}
pub fn resolve_account_from_path(p: &Path) -> Option<PathBuf> {
    // 若传入的是某个 db 或内部文件，向上回溯找 db_storage 的父目录
    let mut cur = if p.is_file() { p.parent() } else { Some(p) };
    while let Some(dir) = cur {
        if dir.file_name().and_then(|s| s.to_str()) == Some("db_storage") {
            return dir.parent().map(Path::to_path_buf);
        }
        if dir.join("db_storage").is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    // 若传入的是 xwechat_files 根目录，挑下面最近改动的包含 db_storage 的账号目录
    if p.is_dir() {
        if let Ok(rd) = fs::read_dir(p) {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            for entry in rd.flatten() {
                let sub = entry.path();
                if sub.is_dir() && sub.join("db_storage").is_dir() {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    candidates.push((mtime, sub));
                }
            }
            candidates.sort_by_key(|item| std::cmp::Reverse(item.0));
            if let Some((_, best)) = candidates.into_iter().next() {
                return Some(best);
            }
        }
    }
    None
}
/// 文件写入目录和导出文档里的相对路径必须指向同一组附件。
pub struct MediaOutput {
    pub dir: PathBuf,
    pub rel_prefix: String,
    pub copy_assets: bool,
}

/// 会话级本地媒体索引（图片、文件、视频、表情与语音）。
#[derive(Debug, Clone, Default)]
pub struct MediaIndex {
    account_root: Option<PathBuf>,
    session_hash: String,
    v2_key: Option<[u8; 16]>,
    pub v2_probe_attempted: bool,
    /// lowercase stem/md5 -> paths (ordered: full-size before `_t` thumbnail)
    by_md5: HashMap<String, Vec<PathBuf>>,
    /// lowercase filename -> path
    by_name: HashMap<String, PathBuf>,
    /// all attach/video/file paths scanned (capped) for suffix/prefix matching
    all_images: Vec<PathBuf>,
    all_videos: Vec<PathBuf>,
    all_files: Vec<PathBuf>,
    /// 预构建的全局 file/video 索引（其自身不含 shared_global，避免嵌套）。
    /// 多会话 ingest 共享同一 Arc，避免每个会话重复遍历全局目录。
    shared_global: Option<Arc<MediaIndex>>,
}

impl MediaIndex {
    pub fn build(
        account_root: Option<&Path>,
        session_wxid: &str,
        v2_key: Option<[u8; 16]>,
    ) -> Self {
        let Some(root) = account_root else {
            return Self::empty_for_session(None, session_wxid, v2_key);
        };
        let global = Arc::new(Self::build_global(Some(root), v2_key));
        Self::build_with_shared_global(Some(root), session_wxid, v2_key, global)
    }

    /// 只扫描账号级全局 `msg/file` 与 `msg/video` 目录，构建可跨会话共享的全局索引。
    ///
    /// 返回值的 `by_name` / `by_md5` / `all_files` / `all_videos` 保存全局部分，
    /// 供 [`Self::build_with_shared_global`] 叠加会话 `attach` 目录后等价还原一次完整 `build`。
    pub fn build_global(account_root: Option<&Path>, v2_key: Option<[u8; 16]>) -> Self {
        let mut idx = Self {
            account_root: account_root.map(Path::to_path_buf),
            v2_key,
            ..Default::default()
        };
        let Some(root) = account_root else {
            return idx;
        };
        let file_dir = root.join("msg").join("file");
        if file_dir.is_dir() {
            for p in walk_files_bounded(&file_dir, 20_000) {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    idx.by_name
                        .entry(name.to_ascii_lowercase())
                        .or_insert_with(|| p.clone());
                }
                idx.all_files.push(p);
            }
        }
        let video_dir = root.join("msg").join("video");
        if video_dir.is_dir() {
            for p in walk_files_bounded(&video_dir, 20_000) {
                idx.index_video_path(p);
            }
        }
        for list in idx.by_md5.values_mut() {
            sort_media_candidates(list);
        }
        idx
    }

    /// 在预建共享全局索引基础上只扫描本会话 `msg/attach/<md5(session)>`，构造会话媒体索引。
    ///
    /// 会话 `attach` 的图片名优先于全局 `file` 同名文件；会话图片与全局视频候选合并后
    /// 按 `sort_media_candidates` 排序，查找结果与逐会话单独 `build` 完全一致。
    pub fn build_with_shared_global(
        account_root: Option<&Path>,
        session_wxid: &str,
        v2_key: Option<[u8; 16]>,
        global: Arc<MediaIndex>,
    ) -> Self {
        let session_hash = format!("{:x}", md5::compute(session_wxid.as_bytes()));
        let mut idx = Self {
            account_root: account_root.map(Path::to_path_buf),
            session_hash,
            v2_key,
            shared_global: Some(global),
            ..Default::default()
        };
        let Some(root) = account_root else {
            return idx;
        };
        let attach_dir = root.join("msg").join("attach").join(&idx.session_hash);
        if attach_dir.is_dir() {
            for p in walk_files_bounded(&attach_dir, 40_000) {
                idx.index_image_path(p);
            }
        }
        for list in idx.by_md5.values_mut() {
            sort_media_candidates(list);
        }
        idx
    }

    fn global_ref(&self) -> Option<&MediaIndex> {
        self.shared_global.as_deref()
    }

    /// 会话 attach 的 by_name 优先，未命中再查全局 file（对应原一次 build 中 or_insert 的先后顺序）。
    fn by_name_lookup(&self, lower_name: &str) -> Option<&PathBuf> {
        self.by_name
            .get(lower_name)
            .or_else(|| self.global_ref().and_then(|g| g.by_name.get(lower_name)))
    }

    fn by_md5_contains(&self, key: &str) -> bool {
        self.by_md5.contains_key(key)
            || self
                .global_ref()
                .is_some_and(|g| g.by_md5.contains_key(key))
    }

    /// `by_md5` 有序首项：两侧都有时取各自首项中排序键更小者（等价于合并稳定排序后的首项）。
    fn first_by_md5_candidate(&self, md5_key: &str) -> Option<PathBuf> {
        let local = self.by_md5.get(md5_key).and_then(|l| l.first());
        let global = self
            .global_ref()
            .and_then(|g| g.by_md5.get(md5_key))
            .and_then(|l| l.first());
        match (local, global) {
            (Some(a), Some(b)) => {
                if media_candidate_key(b) < media_candidate_key(a) {
                    Some(b.clone())
                } else {
                    Some(a.clone())
                }
            }
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        }
    }

    /// 返回与一次完整 build 后 `by_md5[key]` 相同的排序候选列表（合并会话图片与全局视频）。
    fn by_md5_candidates(&self, key: &str) -> Vec<PathBuf> {
        let local = self.by_md5.get(key);
        let global = self.global_ref().and_then(|g| g.by_md5.get(key));
        match (local, global) {
            (Some(a), Some(b)) => {
                let mut out = Vec::with_capacity(a.len() + b.len());
                out.extend_from_slice(a);
                out.extend_from_slice(b);
                sort_media_candidates(&mut out);
                out
            }
            (Some(a), None) => a.clone(),
            (None, Some(b)) => b.clone(),
            (None, None) => Vec::new(),
        }
    }

    fn index_image_path(&mut self, p: PathBuf) {
        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            let lower = name.to_ascii_lowercase();
            self.by_name
                .entry(lower.clone())
                .or_insert_with(|| p.clone());
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                let stem_low = stem.to_ascii_lowercase();
                let key = stem_low
                    .strip_suffix("_t")
                    .or_else(|| stem_low.strip_suffix("_h"))
                    .unwrap_or(&stem_low)
                    .to_string();
                self.by_md5.entry(key).or_default().push(p.clone());
            }
        }
        self.all_images.push(p);
    }

    fn index_video_path(&mut self, p: PathBuf) {
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            let stem_low = stem.to_ascii_lowercase();
            let key = stem_low
                .strip_suffix("_thumb")
                .unwrap_or(&stem_low)
                .to_string();
            self.by_md5.entry(key).or_default().push(p.clone());
        }
        self.all_videos.push(p);
    }

    pub fn account_root(&self) -> Option<&Path> {
        self.account_root.as_deref()
    }

    /// 构造一个不预先全盘遍历目录的轻量索引（用于按消息 md5 精确查询路径后再解密）。
    ///
    /// 与 [`Self::build`] 的差别：在线多模态每次只读 1~2 张新图，若每次 `build` 都遍历会话目录下
    /// 几万个历史文件会浪费数百毫秒；这里只初始化会话哈希，路径由后续 `insert_md5_candidate`
    /// / 在线 `enrich_for_md5s` 按需精确填入 `by_md5`。
    pub fn empty_for_session(
        account_root: Option<&Path>,
        session_wxid: &str,
        v2_key: Option<[u8; 16]>,
    ) -> Self {
        let session_hash = format!("{:x}", md5::compute(session_wxid.as_bytes()));
        Self {
            account_root: account_root.map(Path::to_path_buf),
            session_hash,
            v2_key,
            ..Default::default()
        }
    }

    pub fn set_v2_key(&mut self, key: [u8; 16]) {
        self.v2_key = Some(key);
    }

    pub fn v2_key(&self) -> Option<[u8; 16]> {
        self.v2_key
    }

    pub fn has_files(&self) -> bool {
        !self.all_images.is_empty()
            || !self.all_files.is_empty()
            || !self.all_videos.is_empty()
            || self
                .global_ref()
                .is_some_and(|g| !g.all_files.is_empty() || !g.all_videos.is_empty())
    }

    /// 找出一个 V2 `.dat` 样本文件，用于按需只读探测账号 V2 图片密钥。
    pub fn first_v2_sample(&self) -> Option<PathBuf> {
        let mut seen = std::collections::HashSet::new();
        for p in self
            .by_md5
            .values()
            .flatten()
            .chain(self.all_images.iter())
            .chain(
                self.global_ref()
                    .into_iter()
                    .flat_map(|g| g.by_md5.values().flatten()),
            )
        {
            if !seen.insert(p) {
                continue;
            }
            if p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("dat"))
                .unwrap_or(false)
            {
                if let Ok(head) = read_head(p, 32) {
                    if head.starts_with(&V2_MAGIC) {
                        return Some(p.clone());
                    }
                }
            }
        }
        None
    }

    pub fn insert_md5_candidate(&mut self, md5_low: String, path: PathBuf) {
        // 使用共享全局索引时跨本地与全局两张表去重，避免合并查询出现重复路径。
        if self
            .global_ref()
            .and_then(|g| g.by_md5.get(&md5_low))
            .is_some_and(|l| l.contains(&path))
        {
            return;
        }
        let entry = self.by_md5.entry(md5_low).or_default();
        if !entry.contains(&path) {
            entry.push(path);
            sort_media_candidates(entry);
        }
    }

    /// 在线适配层补全 hardlink.db 映射时只读这两个稳定访问器，不直接暴露内部表。
    pub fn session_hash(&self) -> &str {
        &self.session_hash
    }

    pub fn name_candidate(&self, name: &str) -> Option<PathBuf> {
        self.by_name_lookup(&name.to_ascii_lowercase()).cloned()
    }

    /// 在线补全只查询这些尚未映射的 md5；去重并保持稳定顺序，避免把同一批
    /// 查询重复发回微信。本地索引本身不关心 hardlink.db 或 Service。
    pub fn missing_md5s(&self, md5s: &[String]) -> Vec<String> {
        md5s.iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && !self.by_md5_contains(s))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// 离线定位并物化（解密 / 复制）一条消息的附件媒体。
    ///
    /// 图片、文件、视频、表情完全从本地文件处理；语音只报告 `db_voice_offline`。
    /// 需要在线语音提取或 hardlink 补全时由 `wxlink-core::media::MediaIndex` 包装层处理。
    pub fn resolve_message(
        &mut self,
        msg: &ParsedMessage,
        msg_id: &str,
        create_time: i64,
        output: &MediaOutput,
    ) -> MediaResolution {
        match msg.kind.as_str() {
            "image" => self.resolve_image(msg, msg_id, create_time, output),
            "file" => self.resolve_file(msg, msg_id, output),
            "video" => self.resolve_video(msg, msg_id, output),
            "voice" => MediaResolution {
                status: "db_voice_offline".into(),
                ..Default::default()
            },
            "emoji" => {
                if let Some(url) = msg.detail.get("cdnurl").filter(|s| !s.is_empty()) {
                    MediaResolution {
                        status: "remote_only".into(),
                        rel_path: url.clone(),
                        mime: "image/gif".into(),
                        size: msg
                            .detail
                            .get("size")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0),
                        source_path: String::new(),
                    }
                } else {
                    MediaResolution {
                        status: "not_downloaded".into(),
                        ..Default::default()
                    }
                }
            }
            _ => MediaResolution::default(),
        }
    }

    /// 按消息 XML 里的 md5（或时间戳文件名）返回全部本地图片候选路径（原图/高清优先，`_t` 缩略图兜底）。
    pub fn find_image_candidates(&self, msg: &ParsedMessage, create_time: i64) -> Vec<PathBuf> {
        let md5_key = msg
            .detail
            .get("md5")
            .or_else(|| msg.detail.get("cdnthumbmd5"))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        if !md5_key.is_empty() {
            let list = self.by_md5_candidates(&md5_key);
            if !list.is_empty() {
                return list;
            }
        }
        if create_time > 0 {
            let ts_token = format!("_{create_time}");
            if let Some(found) = self
                .all_images
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map(|s| s.contains(&ts_token))
                        .unwrap_or(false)
                })
                .cloned()
            {
                return vec![found];
            }
        }
        Vec::new()
    }

    /// 只取首选图片候选，不构造整份候选 Vec；顺序与 `find_image_candidates` 首项一致。
    fn first_image_candidate(&self, msg: &ParsedMessage, create_time: i64) -> Option<PathBuf> {
        let md5_key = msg
            .detail
            .get("md5")
            .or_else(|| msg.detail.get("cdnthumbmd5"))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        if !md5_key.is_empty() {
            if let Some(first) = self.first_by_md5_candidate(&md5_key) {
                return Some(first);
            }
        }
        if create_time > 0 {
            let ts_token = format!("_{create_time}");
            return self
                .all_images
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map(|s| s.contains(&ts_token))
                        .unwrap_or(false)
                })
                .cloned();
        }
        None
    }

    /// 按消息 XML 里的 md5（或时间戳文件名）定位本地首选图片文件路径。
    fn find_image_path(&self, msg: &ParsedMessage, create_time: i64) -> Option<PathBuf> {
        self.first_image_candidate(msg, create_time)
    }

    /// 定位并**在内存中**解密一张图片消息，返回 `(明文图片字节, MIME, 是否从原图回退到缩略图)`。
    ///
    /// 当微信 4.2 原图为私有 `wxgf` 格式或尾缀不可解析时，自动尝试同 `md5` 的 `_t.dat` JPEG 缩略图。
    pub fn read_image_bytes_with_fallback(
        &self,
        msg: &ParsedMessage,
        create_time: i64,
    ) -> Result<(Vec<u8>, &'static str, bool), String> {
        const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
        let candidates = self.find_image_candidates(msg, create_time);
        if candidates.is_empty() {
            return Err("not_downloaded".to_string());
        }
        let mut saw_key_missing = false;
        let mut primary_err: Option<String> = None;
        for (idx, src) in candidates.iter().enumerate() {
            let Ok(meta) = fs::metadata(src) else {
                continue;
            };
            if meta.len() > MAX_READ_BYTES {
                if primary_err.is_none() {
                    primary_err = Some(format!(
                        "图片文件过大（{} 字节），超过 32MB 上限",
                        meta.len()
                    ));
                }
                continue;
            }
            let raw = match fs::read(src) {
                Ok(b) => b,
                Err(e) => {
                    if primary_err.is_none() {
                        primary_err = Some(format!("读取图片文件失败：{e}"));
                    }
                    continue;
                }
            };
            let is_thumb = src
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.to_ascii_lowercase().ends_with("_t"));
            if let Some(kind) = detect_image_header(&raw) {
                return Ok((raw, kind.mime(), idx > 0 && is_thumb));
            }
            match decrypt_dat(&raw, self.v2_key, None) {
                Ok(dec) => {
                    return Ok((dec.bytes, dec.kind.mime(), idx > 0 && is_thumb));
                }
                Err(e) => {
                    if e == "encrypted_v2_key_missing" {
                        saw_key_missing = true;
                    }
                    if primary_err.is_none() {
                        primary_err = Some(e);
                    }
                }
            }
        }
        if saw_key_missing {
            Err("encrypted_v2_key_missing".to_string())
        } else {
            Err(primary_err.unwrap_or_else(|| "not_downloaded".to_string()))
        }
    }

    /// 定位并**在内存中**解密一张图片消息，返回 `(明文图片字节, MIME)`，**不写任何输出文件**。
    ///
    /// 供在线多模态直接转 base64 发给模型，避免为了发模型把明文图片写进临时目录留下隐私残留。
    /// 返回 `Err("not_downloaded")` 表示本地还没下载该图；`Err("encrypted_v2_key_missing")` 表示缺 V2 密钥。
    pub fn read_image_bytes(
        &self,
        msg: &ParsedMessage,
        create_time: i64,
    ) -> Result<(Vec<u8>, &'static str), String> {
        self.read_image_bytes_with_fallback(msg, create_time)
            .map(|(bytes, mime, _)| (bytes, mime))
    }

    fn resolve_image(
        &mut self,
        msg: &ParsedMessage,
        msg_id: &str,
        create_time: i64,
        output: &MediaOutput,
    ) -> MediaResolution {
        let cand = self.find_image_path(msg, create_time);

        let Some(src) = cand else {
            return MediaResolution {
                status: "not_downloaded".into(),
                ..Default::default()
            };
        };

        let stem = sanitize_filename(&format!("img_{msg_id}"));
        let src_str = src.display().to_string();

        if !output.copy_assets {
            return MediaResolution {
                status: "located".into(),
                rel_path: src_str.clone(),
                mime: "image/jpeg".into(),
                size: fs::metadata(&src).map(|m| m.len()).unwrap_or(0),
                source_path: src_str,
            };
        }

        let ext = src
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "dat" {
            let dst_base = output.dir.join(&stem);
            match decrypt_dat_file(&src, &dst_base, self.v2_key, None) {
                Ok((out_path, mime, ver, size)) => {
                    let fname = out_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    MediaResolution {
                        status: if ver == "plain" {
                            "copied".into()
                        } else {
                            "decrypted".into()
                        },
                        rel_path: join_rel(&output.rel_prefix, fname),
                        mime: mime.to_string(),
                        size,
                        source_path: src_str,
                    }
                }
                Err(reason) => MediaResolution {
                    status: reason,
                    rel_path: String::new(),
                    mime: String::new(),
                    size: 0,
                    source_path: src_str,
                },
            }
        } else {
            copy_plain_asset(&src, &output.dir, &stem, &output.rel_prefix, &src_str)
        }
    }

    fn resolve_file(
        &self,
        msg: &ParsedMessage,
        msg_id: &str,
        output: &MediaOutput,
    ) -> MediaResolution {
        let name = msg.detail.get("file_name").cloned().unwrap_or_default();
        let md5_key = msg
            .detail
            .get("file_md5")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let cand = (!md5_key.is_empty())
            .then(|| self.first_by_md5_candidate(&md5_key))
            .flatten()
            .or_else(|| {
                (!name.is_empty())
                    .then(|| self.by_name_lookup(&name.to_ascii_lowercase()).cloned())
                    .flatten()
            });

        let Some(src) = cand else {
            return MediaResolution {
                status: "not_downloaded".into(),
                ..Default::default()
            };
        };
        let src_str = src.display().to_string();
        if !output.copy_assets {
            return MediaResolution {
                status: "located".into(),
                rel_path: src_str.clone(),
                mime: "application/octet-stream".into(),
                size: fs::metadata(&src).map(|m| m.len()).unwrap_or(0),
                source_path: src_str,
            };
        }
        let target_name = if !name.is_empty() {
            format!("file_{msg_id}_{}", sanitize_filename(&name))
        } else {
            format!(
                "file_{msg_id}_{}",
                src.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment")
            )
        };
        copy_exact_file(
            &src,
            &output.dir,
            &target_name,
            &output.rel_prefix,
            &src_str,
        )
    }

    fn resolve_video(
        &self,
        msg: &ParsedMessage,
        msg_id: &str,
        output: &MediaOutput,
    ) -> MediaResolution {
        let md5_key = msg
            .detail
            .get("md5")
            .or_else(|| msg.detail.get("cdnthumbmd5"))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let cands = if !md5_key.is_empty() {
            self.by_md5_candidates(&md5_key)
        } else {
            Vec::new()
        };
        let mp4 = cands.iter().find(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false)
        });
        let thumb = cands.iter().find(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| !s.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false)
        });
        let chosen = mp4.or(thumb);
        let Some(src) = chosen else {
            return MediaResolution {
                status: "not_downloaded".into(),
                ..Default::default()
            };
        };
        let is_thumb_only = mp4.is_none();
        let src_str = src.display().to_string();
        if !output.copy_assets {
            return MediaResolution {
                status: if is_thumb_only {
                    "thumb_only"
                } else {
                    "located"
                }
                .into(),
                rel_path: src_str.clone(),
                mime: if is_thumb_only {
                    "image/jpeg"
                } else {
                    "video/mp4"
                }
                .into(),
                size: fs::metadata(src).map(|m| m.len()).unwrap_or(0),
                source_path: src_str,
            };
        }
        let stem = sanitize_filename(&format!("video_{msg_id}"));
        let mut res = copy_plain_asset(src, &output.dir, &stem, &output.rel_prefix, &src_str);
        if is_thumb_only && res.status == "copied" {
            res.status = "thumb_only".into();
        }
        res
    }
}

fn media_candidate_key(p: &Path) -> (bool, bool, bool, PathBuf) {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let is_thumb = stem.ends_with("_t") || stem.ends_with("_thumb");
    let is_hd = stem.ends_with("_h");
    let is_plain_img = matches!(
        p.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "mp4")
    );
    (is_thumb, !is_plain_img, !is_hd, p.to_path_buf())
}

fn sort_media_candidates(list: &mut [PathBuf]) {
    list.sort_by_key(|p| media_candidate_key(p));
}

fn copy_plain_asset(
    src: &Path,
    media_dir: &Path,
    stem: &str,
    rel_prefix: &str,
    src_str: &str,
) -> MediaResolution {
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "bin".to_string());
    let fname = format!("{stem}.{ext}");
    let res = copy_exact_file(src, media_dir, &fname, rel_prefix, src_str);
    MediaResolution {
        mime: mime_for_ext(&ext).to_string(),
        ..res
    }
}

fn copy_exact_file(
    src: &Path,
    media_dir: &Path,
    fname: &str,
    rel_prefix: &str,
    src_str: &str,
) -> MediaResolution {
    if let Err(e) = fs::create_dir_all(media_dir) {
        return MediaResolution {
            status: format!("io_error: {e}"),
            source_path: src_str.to_string(),
            ..Default::default()
        };
    }
    let dst = media_dir.join(fname);
    match fs::copy(src, &dst) {
        Ok(size) => MediaResolution {
            status: "copied".into(),
            rel_path: join_rel(rel_prefix, fname),
            mime: src
                .extension()
                .and_then(|s| s.to_str())
                .map(mime_for_ext)
                .unwrap_or("application/octet-stream")
                .to_string(),
            size,
            source_path: src_str.to_string(),
        },
        Err(e) => MediaResolution {
            status: format!("copy_error: {e}"),
            source_path: src_str.to_string(),
            ..Default::default()
        },
    }
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "silk" => "audio/silk",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn join_rel(prefix: &str, fname: &str) -> String {
    if prefix.is_empty() {
        fname.to_string()
    } else {
        format!("{}/{}", prefix.trim_end_matches('/'), fname)
    }
}
fn read_head(p: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = fs::File::open(p)?;
    let mut buf = vec![0u8; max];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn walk_files_bounded(root: &Path, limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut q = VecDeque::new();
    q.push_back(root.to_path_buf());
    while let Some(dir) = q.pop_front() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            // DirEntry::file_type 直接来自 readdir（Windows 零额外 stat 系统调用）；
            // 仅符号链接回退 p.is_dir()/p.is_file() 以保持原跟随链接语义。
            let Ok(ft) = entry.file_type() else {
                if p.is_dir() {
                    q.push_back(p);
                } else if p.is_file() {
                    out.push(p);
                    if out.len() >= limit {
                        return out;
                    }
                }
                continue;
            };
            if ft.is_dir() || (ft.is_symlink() && p.is_dir()) {
                q.push_back(p);
            } else if ft.is_file() || (ft.is_symlink() && p.is_file()) {
                out.push(p);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
    use aes::Aes128;

    fn aes_ecb_encrypt_pkcs7(plain: &[u8], key: &[u8; 16]) -> Vec<u8> {
        let pad_val = 16 - (plain.len() % 16);
        let mut buf = plain.to_vec();
        buf.resize(plain.len() + pad_val, pad_val as u8);
        let cipher = Aes128::new(GenericArray::from_slice(key));
        for chunk in buf.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
        buf
    }

    fn make_synthetic_dat(
        magic: [u8; 6],
        key: &[u8; 16],
        plain: &[u8],
        aes_len: usize,
        xor_len: usize,
        xor_byte: u8,
    ) -> Vec<u8> {
        let aes_part = &plain[..aes_len];
        let enc_head = aes_ecb_encrypt_pkcs7(aes_part, key);
        let mid_end = plain.len() - xor_len;
        let mid_part = &plain[aes_len..mid_end];
        let tail_part: Vec<u8> = plain[mid_end..].iter().map(|b| b ^ xor_byte).collect();

        let mut out = Vec::new();
        out.extend_from_slice(&magic);
        out.extend_from_slice(&(aes_len as u32).to_le_bytes());
        out.extend_from_slice(&(xor_len as u32).to_le_bytes());
        out.push(0x01);
        out.extend_from_slice(&enc_head);
        out.extend_from_slice(mid_part);
        out.extend_from_slice(&tail_part);
        out
    }

    #[test]
    fn decrypts_v0_xor_jpeg_and_png() {
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.extend(std::iter::repeat_n(0x42, 64));
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        let enc: Vec<u8> = jpg.iter().map(|b| b ^ 0x5A).collect();
        let dec = decrypt_dat(&enc, None, None).expect("v0 jpg");
        assert_eq!(dec.version, "v0_xor");
        assert_eq!(dec.kind, ImageKind::Jpg);
        assert_eq!(dec.bytes, jpg);
    }

    #[test]
    fn decrypts_v1_aes_plus_tail_xor_jpeg() {
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        jpg.resize(2000, 0x33);
        jpg[1998] = 0xFF;
        jpg[1999] = 0xD9;

        let dat = make_synthetic_dat(V1_MAGIC, &V1_AES_KEY, &jpg, 1024, 512, 0x1E);
        let dec = decrypt_dat(&dat, None, None).expect("v1 dat");
        assert_eq!(dec.version, "v1_aes");
        assert_eq!(dec.kind, ImageKind::Jpg);
        assert_eq!(dec.bytes, jpg);
    }

    #[test]
    fn decrypts_v2_aes_and_finds_key_in_memory_buffer() {
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.resize(1500, 0x77);
        png.splice(1492..1500, [0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);

        let key_str = "a1b2c3d4e5f60718";
        let key = parse_aes16_key(key_str).unwrap();
        let dat = make_synthetic_dat(V2_MAGIC, &key, &png, 1024, 256, 0x99);

        // 缺省无 key 时应明确报错而不是静默损坏
        assert_eq!(
            decrypt_dat(&dat, None, None).unwrap_err(),
            "encrypted_v2_key_missing"
        );

        // 内存扫描应能在噪音缓冲区中精确命中 key
        let mut mem = vec![b'x'; 500];
        mem.extend_from_slice(key_str.as_bytes());
        mem.extend_from_slice(&[0u8; 300]);
        let mut sample_blk = [0u8; 16];
        sample_blk.copy_from_slice(&dat[15..31]);
        let found = find_v2_image_key_in_buffer(&mem, &sample_blk).expect("find v2 key");
        assert_eq!(found, key);

        let dec = decrypt_dat(&dat, Some(found), None).expect("v2 dat");
        assert_eq!(dec.version, "v2_aes");
        assert_eq!(dec.kind, ImageKind::Png);
        assert_eq!(dec.bytes, png);

        // 也验证 UTF-16LE 与 32 位 hex 前缀格式都能命中
        let mut u16_mem = Vec::new();
        for &b in key_str.as_bytes() {
            u16_mem.push(b);
            u16_mem.push(0);
        }
        assert_eq!(
            find_v2_image_key_in_buffer(&u16_mem, &sample_blk),
            Some(key)
        );

        let mut h32 = key_str.as_bytes().to_vec();
        h32.extend_from_slice(b"0011223344556677");
        assert_eq!(find_v2_image_key_in_buffer(&h32, &sample_blk), Some(key));

        // 大写 32 位 hex 字符串也能命中并解码为 16 字节原始 key
        let hex32_lower: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let upper_hex: Vec<u8> = hex32_lower.to_ascii_uppercase().into_bytes();
        assert_eq!(upper_hex.len(), 32);
        assert_eq!(
            find_v2_image_key_in_buffer(&upper_hex, &sample_blk),
            Some(key)
        );

        // 尾部 XOR key 无法确认时必须报错，绝不输出「前半对+后半密文」的残缺图
        let mut bad_tail = dat.clone();
        let last = bad_tail.len() - 1;
        bad_tail[last] ^= 0x55;
        assert_eq!(
            decrypt_dat(&bad_tail, Some(found), None).unwrap_err(),
            "dat_tail_xor_key_unresolved"
        );
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p = std::env::temp_dir().join(format!(
                "wxlink_media_test_{tag}_{n}_{}",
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

    #[test]
    fn media_index_resolves_and_decrypts_image_and_copies_file() {
        let dir = TempDir::new("idx");
        let account = dir.path().join("wxid_test_001");
        let wxid = "wxid_friend_999";
        let hash = format!("{:x}", md5::compute(wxid.as_bytes()));
        let img_dir = account
            .join("msg")
            .join("attach")
            .join(&hash)
            .join("2026-12")
            .join("Img");
        let file_dir = account.join("msg").join("file").join("2026-12");
        fs::create_dir_all(&img_dir).unwrap();
        fs::create_dir_all(&file_dir).unwrap();

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.resize(1500, 0x22);
        jpg[1498] = 0xFF;
        jpg[1499] = 0xD9;
        let dat = make_synthetic_dat(V1_MAGIC, &V1_AES_KEY, &jpg, 1024, 300, 0x1E);
        fs::write(img_dir.join("abc123def456_t.dat"), &dat).unwrap();
        fs::write(file_dir.join("budget.pdf"), b"%PDF-1.4\n...").unwrap();

        let mut idx = MediaIndex::build(Some(&account), wxid, None);
        let output = MediaOutput {
            dir: dir.path().join("out_media"),
            rel_prefix: "media".into(),
            copy_assets: true,
        };

        let mut img_msg = wxlink_message::parse::parse_message(3, b"invalid"); // override kind
        img_msg.kind = "image".into();
        img_msg.detail.insert("md5".into(), "ABC123DEF456".into());
        let res_img = idx.resolve_message(&img_msg, "101", 0, &output);
        assert_eq!(res_img.status, "decrypted");
        assert_eq!(res_img.rel_path, "media/img_101.jpg");
        assert_eq!(fs::read(output.dir.join("img_101.jpg")).unwrap(), jpg);

        let mut file_msg = img_msg.clone();
        file_msg.kind = "file".into();
        file_msg.detail.clear();
        file_msg
            .detail
            .insert("file_name".into(), "budget.pdf".into());
        let res_file = idx.resolve_message(&file_msg, "102", 0, &output);
        assert_eq!(res_file.status, "copied");
        assert_eq!(res_file.rel_path, "media/file_102_budget.pdf");
        assert_eq!(
            fs::read(output.dir.join("file_102_budget.pdf")).unwrap(),
            b"%PDF-1.4\n..."
        );

        let locate_only = MediaOutput {
            dir: dir.path().join("no_copy"),
            copy_assets: false,
            ..output
        };
        let file = idx.resolve_message(&file_msg, "103", 0, &locate_only);
        assert_eq!(file.status, "located");
        assert_eq!(Path::new(&file.rel_path), file_dir.join("budget.pdf"));
        assert!(!locate_only.dir.exists());
    }

    #[test]
    fn read_image_bytes_decrypts_v2_in_memory_without_writing_files() {
        let dir = TempDir::new("mem-only");
        let account = dir.path().join("wxid_test_001");
        let wxid = "wxid_friend_999";
        let hash = format!("{:x}", md5::compute(wxid.as_bytes()));
        let img_dir = account
            .join("msg")
            .join("attach")
            .join(&hash)
            .join("2026-12")
            .join("Img");
        fs::create_dir_all(&img_dir).unwrap();

        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.resize(1500, 0x77);
        png.splice(1492..1500, [0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);
        let key = parse_aes16_key("a1b2c3d4e5f60718").unwrap();
        let dat = make_synthetic_dat(V2_MAGIC, &key, &png, 1024, 256, 0x99);
        let dat_path = img_dir.join("feedbeef0011.dat");
        fs::write(&dat_path, &dat).unwrap();

        let mut msg = wxlink_message::parse::parse_message(3, b"invalid");
        msg.kind = "image".into();
        msg.detail.insert("md5".into(), "feedbeef0011".into());

        let mut idx = MediaIndex::empty_for_session(Some(&account), wxid, None);
        idx.insert_md5_candidate("feedbeef0011".into(), dat_path.clone());

        // 1) 未设置 V2 key 时明确返回缺 key，且不生成任何解密文件
        assert_eq!(
            idx.read_image_bytes(&msg, 0).unwrap_err(),
            "encrypted_v2_key_missing"
        );

        // 2) 设置 key 后内存直接得到原始 PNG 字节与 mime
        idx.set_v2_key(key);
        let (bytes, mime) = idx.read_image_bytes(&msg, 0).unwrap();
        assert_eq!(bytes, png);
        assert_eq!(mime, "image/png");

        // 3) 检查 Img 目录里依然只有原始那一个 .dat 文件，绝无明文图片落盘
        let entries: Vec<_> = fs::read_dir(&img_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            entries,
            vec![dat_path],
            "内存解密不得在磁盘留下明文图片文件"
        );
    }

    #[test]
    fn decrypts_v2_jpeg_with_24_byte_trailer_and_strips_it() {
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        jpg.resize(2000, 0x44);
        jpg[1998] = 0xFF;
        jpg[1999] = 0xD9;

        let mut payload = jpg.clone();
        // 微信 4.2 真实尾缀结构：[4B 标记][00 00 00 00][16B 数据]
        payload.extend_from_slice(&[0x83, 0x99, 0xB6, 0x0E]);
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        payload.extend_from_slice(&[
            0x7A, 0xFF, 0xEB, 0x26, 0x0C, 0x95, 0x4A, 0xDF, 0xD0, 0xEF, 0xAA, 0x43, 0x48, 0xA2,
            0xC7, 0x2D,
        ]);

        let key = parse_aes16_key("a1b2c3d4e5f60718").unwrap();
        let xor_byte = 0x1E;
        let dat = make_synthetic_dat(V2_MAGIC, &key, &payload, 1024, 512, xor_byte);

        // 样本优先级：无尾缀 0 < 24B 尾缀 1 < 未知/wxgf 2
        assert_eq!(v2_sample_priority(&dat[dat.len() - 32..]), 1);
        let clean_dat = make_synthetic_dat(V2_MAGIC, &key, &jpg, 1024, 512, xor_byte);
        assert_eq!(v2_sample_priority(&clean_dat[clean_dat.len() - 32..]), 0);
        let rand_tail = [0x11u8; 32];
        assert_eq!(v2_sample_priority(&rand_tail), 2);

        // 不传 hint 与传入 hint 都必须成功解密并剥离 24 字节尾缀
        let dec = decrypt_dat(&dat, Some(key), None).expect("v2 with 24B trailer");
        assert_eq!(dec.version, "v2_aes");
        assert_eq!(dec.kind, ImageKind::Jpg);
        assert_eq!(dec.bytes, jpg);

        let dec_hint = decrypt_dat(&dat, Some(key), Some(xor_byte)).expect("v2 trailer with hint");
        assert_eq!(dec_hint.bytes, jpg);
    }

    #[test]
    fn finds_utf16le_32_hex_v2_key_in_buffer() {
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.resize(1500, 0x55);
        png.splice(1492..1500, [0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);

        // 变体 A：UTF-16LE 32 位 hex 字符串取前 16 ASCII 字节
        let key_str = "a1b2c3d4e5f60718";
        let key_prefix = parse_aes16_key(key_str).unwrap();
        let dat_prefix = make_synthetic_dat(V2_MAGIC, &key_prefix, &png, 1024, 256, 0x1E);
        let mut blk_prefix = [0u8; 16];
        blk_prefix.copy_from_slice(&dat_prefix[15..31]);
        let mut u16_32_prefix = vec![0x20, 0x00];
        for b in format!("{key_str}0011223344556677").bytes() {
            u16_32_prefix.push(b);
            u16_32_prefix.push(0);
        }
        u16_32_prefix.extend_from_slice(&[0x00, 0x00]);
        assert_eq!(
            find_v2_image_key_in_buffer(&u16_32_prefix, &blk_prefix),
            Some(key_prefix)
        );

        // 变体 B：UTF-16LE 32 位 hex 解码为 16 字节原始密钥
        let raw_hex: String = key_prefix.iter().map(|b| format!("{b:02X}")).collect();
        let mut u16_32_raw = vec![b':', 0x00];
        for b in raw_hex.bytes() {
            u16_32_raw.push(b);
            u16_32_raw.push(0);
        }
        u16_32_raw.extend_from_slice(&[b',', 0x00]);
        assert_eq!(
            find_v2_image_key_in_buffer(&u16_32_raw, &blk_prefix),
            Some(key_prefix)
        );
    }

    #[test]
    fn wxgf_primary_falls_back_to_thumb_jpeg_with_trailer() {
        let dir = TempDir::new("wxgf-fallback");
        let account = dir.path().join("wxid_test_002");
        let wxid = "wxid_friend_888";
        let hash = format!("{:x}", md5::compute(wxid.as_bytes()));
        let img_dir = account
            .join("msg")
            .join("attach")
            .join(&hash)
            .join("2026-12")
            .join("Img");
        fs::create_dir_all(&img_dir).unwrap();

        let key = parse_aes16_key("a1b2c3d4e5f60718").unwrap();
        let mut wxgf = b"wxgf\x00\x00\x00\x00".to_vec();
        wxgf.resize(1500, 0x33);
        let primary_dat = make_synthetic_dat(V2_MAGIC, &key, &wxgf, 1024, 256, 0x1E);
        assert_eq!(
            decrypt_dat(&primary_dat, Some(key), None).unwrap_err(),
            "unsupported_wxgf_format"
        );

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.resize(1500, 0x77);
        jpg[1498] = 0xFF;
        jpg[1499] = 0xD9;
        let mut thumb_payload = jpg.clone();
        thumb_payload.extend_from_slice(&[0x35, 0x3D, 0xD9, 0x0B, 0x00, 0x00, 0x00, 0x00]);
        thumb_payload.extend_from_slice(&[0xAA; 16]);
        let thumb_dat = make_synthetic_dat(V2_MAGIC, &key, &thumb_payload, 1024, 256, 0x1E);

        let p_primary = img_dir.join("deadbeef1234.dat");
        let p_thumb = img_dir.join("deadbeef1234_t.dat");
        fs::write(&p_primary, &primary_dat).unwrap();
        fs::write(&p_thumb, &thumb_dat).unwrap();

        let mut idx = MediaIndex::empty_for_session(Some(&account), wxid, Some(key));
        idx.insert_md5_candidate("deadbeef1234".into(), p_primary);
        idx.insert_md5_candidate("deadbeef1234".into(), p_thumb);

        let mut msg = wxlink_message::parse::parse_message(3, b"invalid");
        msg.kind = "image".into();
        msg.detail.insert("md5".into(), "deadbeef1234".into());

        let (bytes, mime, used_fallback) = idx.read_image_bytes_with_fallback(&msg, 0).unwrap();
        assert_eq!(bytes, jpg);
        assert_eq!(mime, "image/jpeg");
        assert!(used_fallback);
    }

    #[test]
    fn derives_v2_key_offline_from_kvcomm_statistic_filename() {
        let dir = TempDir::new("kvcomm-derive");
        let kv_dir = dir.path().join("xwechat").join("net").join("kvcomm");
        let kv_alt = dir.path().join("xwechat").join("net_1").join("kvcomm");
        fs::create_dir_all(&kv_dir).unwrap();
        fs::create_dir_all(&kv_alt).unwrap();
        fs::write(
            kv_alt.join("key_0_2000000001_1_1700000100_4755_3600_input.statistic"),
            b"",
        )
        .unwrap();
        fs::write(
            kv_dir.join("key_1234567890_2000000001_1_1700000200_26489_3600_input.statistic"),
            b"",
        )
        .unwrap();
        fs::write(
            kv_dir.join("key_reportnow_0_0_1_1791033736_723_3600_input.statistic"),
            b"",
        )
        .unwrap();

        let account = dir.path().join("xwechat_files").join("wxid_demo_self_da91");
        assert_eq!(
            account_wxid_candidates(&account),
            vec!["wxid_demo_self", "wxid_demo_self_da91"]
        );
        assert_eq!(
            collect_kvcomm_codes(&dir.path().join("xwechat")),
            vec![1_234_567_890]
        );

        let digest = format!("{:x}", md5::compute(b"1234567890wxid_demo_self"));
        let key = parse_aes16_key(&digest[..16]).unwrap();
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.resize(1500, 0x22);
        jpg[1498] = 0xFF;
        jpg[1499] = 0xD9;
        let xor_byte = (1_234_567_890u64 & 0xFF) as u8;
        let dat = make_synthetic_dat(V2_MAGIC, &key, &jpg, 1024, 256, xor_byte);

        let got = derive_v2_image_key_from_kvcomm(
            &dir.path().join("xwechat"),
            &account,
            &[dat.as_slice()],
        )
        .expect("derive v2 key from kvcomm");
        assert_eq!(got, (key, xor_byte));
        assert_eq!(
            decrypt_dat(&dat, Some(got.0), Some(got.1)).unwrap().bytes,
            jpg
        );
    }

    #[test]
    fn extracts_single_and_dual_stream_wxgf_hevc_and_decrypts_raw() {
        let mut alpha = vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01];
        alpha.extend((0..155u8).map(|i| i.wrapping_mul(3).wrapping_add(1)));
        let mut color = vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01];
        color.extend((0..1592usize).map(|i| ((i * 7 + 13) % 251) as u8));

        // 双流（alpha + color，无 24B 尾缀）：应跳过小掩码并提取主图 color 分块
        let mut dual = b"wxgf".to_vec();
        dual.resize(36, 0x00);
        dual.extend_from_slice(&(alpha.len() as u32).to_be_bytes());
        dual.extend_from_slice(&alpha);
        dual.extend_from_slice(&(color.len() as u32).to_be_bytes());
        dual.extend_from_slice(&color);
        assert_eq!(extract_wxgf_hevc(&dual), Some(color.as_slice()));

        let key = parse_aes16_key("a1b2c3d4e5f60718").unwrap();
        let dat = make_synthetic_dat(V2_MAGIC, &key, &dual, 1024, 512, 0x1E);
        assert_eq!(
            decrypt_wxgf_raw(&dat, Some(key), None).unwrap_err(),
            "wxgf_tail_xor_key_missing"
        );
        let raw_wxgf = decrypt_wxgf_raw(&dat, Some(key), Some(0x1E)).unwrap();
        assert_eq!(raw_wxgf, dual);
        assert_eq!(extract_wxgf_hevc(&raw_wxgf), Some(color.as_slice()));

        // 单流 + ICC 模拟头 + 24B 尾缀：无 hint 也能从 24B 尾缀反推 XOR 键
        let mut single = b"wxgf".to_vec();
        single.resize(500, 0x20);
        single.extend_from_slice(&(color.len() as u32).to_be_bytes());
        single.extend_from_slice(&color);
        single.extend_from_slice(&[0x83, 0x99, 0xB6, 0x0E, 0, 0, 0, 0]);
        single.extend_from_slice(&[0xCC; 16]);
        let dat_single = make_synthetic_dat(V2_MAGIC, &key, &single, 1024, 512, 0x1E);
        let raw_single = decrypt_wxgf_raw(&dat_single, Some(key), None).unwrap();
        assert_eq!(extract_wxgf_hevc(&raw_single), Some(color.as_slice()));
    }

    #[test]
    fn first_image_candidate_matches_find_image_candidates_first() {
        let dir = TempDir::new("first-img-cand");
        let account = dir.path().join("wxid_test_cand");
        let wxid = "wxid_cand_session";
        let hash = format!("{:x}", md5::compute(wxid.as_bytes()));
        let img_dir = account
            .join("msg")
            .join("attach")
            .join(&hash)
            .join("2026-12")
            .join("Img");
        fs::create_dir_all(&img_dir).unwrap();

        // 同一 md5 多候选：_t 缩略图、_h 高清、原图与普通扩展名混合，覆盖排序优先级。
        for name in ["aaa111_t.dat", "aaa111_h.dat", "aaa111.dat", "aaa111.jpg"] {
            fs::write(img_dir.join(name), b"0123456789abcdef").unwrap();
        }
        fs::write(img_dir.join("ts_1700000123_t.dat"), b"0123456789abcdef").unwrap();
        fs::write(img_dir.join("ts_1700000123_h.dat"), b"0123456789abcdef").unwrap();
        fs::write(img_dir.join("other_1700000999.dat"), b"0123456789abcdef").unwrap();

        let mut idx = MediaIndex::build(Some(&account), wxid, None);
        idx.insert_md5_candidate("bbb222".into(), img_dir.join("ts_1700000123_t.dat"));
        idx.insert_md5_candidate("bbb222".into(), img_dir.join("ts_1700000123_h.dat"));
        idx.insert_md5_candidate("bbb222".into(), img_dir.join("aaa111.jpg"));

        let check = |msg: &ParsedMessage, ts: i64| {
            let first = idx.find_image_path(msg, ts);
            let all_first = idx.find_image_candidates(msg, ts).into_iter().next();
            assert_eq!(first, all_first, "find_image_path 首项不一致 ts={ts}");
            assert_eq!(idx.first_image_candidate(msg, ts), all_first);
        };

        let mut m_md5 = wxlink_message::parse::parse_message(3, b"invalid");
        m_md5.kind = "image".into();
        m_md5.detail.insert("md5".into(), "AAA111".into());
        check(&m_md5, 0);
        check(&m_md5, 1_700_000_123);

        let mut m_cdn = m_md5.clone();
        m_cdn.detail.clear();
        m_cdn.detail.insert("cdnthumbmd5".into(), "bbb222".into());
        check(&m_cdn, 0);

        let mut m_ts = wxlink_message::parse::parse_message(3, b"invalid");
        m_ts.detail.clear();
        check(&m_ts, 1_700_000_123);
        check(&m_ts, 1_700_000_999);

        let mut m_miss = m_ts.clone();
        m_miss.detail.insert("md5".into(), "no-such-md5".into());
        check(&m_miss, 1_700_000_123);
        check(&m_miss, 0);
        assert_eq!(idx.find_image_path(&m_miss, 0), None);
    }

    #[test]
    fn decrypt_dat_file_plain_fast_path_matches_memory_decrypt_and_v1_v2() {
        let dir = TempDir::new("plain-copy");
        let check_file = |tag: &str, raw: &[u8], key: Option<[u8; 16]>, hint: Option<u8>| {
            let src = dir.path().join(format!("{tag}.dat"));
            let dst_base = dir.path().join("out").join(tag);
            fs::write(&src, raw).unwrap();
            let dec = decrypt_dat(raw, key, hint);
            let got = decrypt_dat_file(&src, &dst_base, key, hint);
            match (dec, got) {
                (Ok(dec), Ok((out_path, mime, ver, size))) => {
                    assert_eq!(out_path, dst_base.with_extension(dec.kind.ext()));
                    assert_eq!(mime, dec.kind.mime(), "{tag} mime 不一致");
                    assert_eq!(ver, dec.version, "{tag} version 不一致");
                    assert_eq!(size, dec.bytes.len() as u64, "{tag} size 不一致");
                    assert_eq!(
                        fs::read(&out_path).unwrap(),
                        dec.bytes,
                        "{tag} 输出字节不一致"
                    );
                }
                (Err(e1), Err(e2)) => assert_eq!(e1, e2, "{tag} 错误文案不一致"),
                (a, b) => panic!(
                    "{tag} 成败不一致: dec_ok={} file_ok={}",
                    a.is_ok(),
                    b.is_ok()
                ),
            }
        };

        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.resize(4096, 0x77);
        png.splice(4088..4096, [0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82]);
        check_file("plain_png", &png, None, None);

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.resize(4096, 0x33);
        jpg[4094] = 0xFF;
        jpg[4095] = 0xD9;
        check_file("plain_jpg", &jpg, None, None);

        let mut bmp = b"BM".to_vec();
        bmp.resize(128, 0x5A);
        check_file("plain_bmp", &bmp, None, None);
        // 小于 12 字节的极短 BMP 头同样按 detect_image_header 原条件命中明文。
        check_file("tiny_bmp", b"BM", None, None);
        check_file("empty", b"", None, None);
        check_file("unknown", b"not-an-image-file-at-all", None, None);

        let v1 = make_synthetic_dat(V1_MAGIC, &V1_AES_KEY, &jpg, 1024, 512, 0x1E);
        check_file("v1_jpg", &v1, None, None);

        let key = parse_aes16_key("a1b2c3d4e5f60718").unwrap();
        let v2 = make_synthetic_dat(V2_MAGIC, &key, &png, 1024, 256, 0x99);
        check_file("v2_png", &v2, Some(key), Some(0x99));
    }

    fn mk_test_image(md5_val: &str) -> ParsedMessage {
        let mut m = wxlink_message::parse::parse_message(1, b"text");
        m.kind = "image".to_string();
        m.detail.clear();
        m.detail.insert("md5".to_string(), md5_val.to_string());
        m
    }

    #[test]
    fn shared_global_media_index_matches_per_session_build() {
        let dir = TempDir::new("shared-global-idx");
        let account = dir.path().join("wxid_shared_account");
        let s1 = "wxid_session_one";
        let s2 = "wxid_session_two";
        let h1 = format!("{:x}", md5::compute(s1.as_bytes()));
        let h2 = format!("{:x}", md5::compute(s2.as_bytes()));
        let attach1 = account.join("msg").join("attach").join(&h1).join("2026-12");
        let attach2 = account.join("msg").join("attach").join(&h2).join("2026-12");
        let file_dir = account.join("msg").join("file").join("2026-12");
        let video_dir = account.join("msg").join("video").join("2026-12");
        for d in [&attach1, &attach2, &file_dir, &video_dir] {
            fs::create_dir_all(d).unwrap();
        }

        // s1 的 attach 放一份明文 JPEG 便于验证 copy 路径，另放 _t/_h 多候选与同名文件。
        let mut plain_jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        plain_jpg.resize(2048, 0x44);
        plain_jpg[2046] = 0xFF;
        plain_jpg[2047] = 0xD9;
        fs::write(attach1.join("img1_s1_h.dat"), &plain_jpg).unwrap();
        fs::write(attach1.join("img1_s1_t.dat"), b"thumb-bytes-0001").unwrap();
        fs::write(attach1.join("1700001111_pic.jpg"), &plain_jpg).unwrap();
        fs::write(attach1.join("dup.pdf"), b"session1-dup-pdf-content").unwrap();

        fs::write(attach2.join("img2_s2_h.dat"), &plain_jpg).unwrap();
        fs::write(attach2.join("img2_s2_t.dat"), b"thumb-bytes-0002").unwrap();
        fs::write(attach2.join("1700002222_pic.jpg"), &plain_jpg).unwrap();

        fs::write(file_dir.join("report.pdf"), b"global-pdf-content-1234").unwrap();
        fs::write(file_dir.join("dup.pdf"), b"global-dup-pdf-longer-content").unwrap();

        fs::write(video_dir.join("vid001.mp4"), b"fake-mp4-bytes-123456").unwrap();
        fs::write(video_dir.join("vid001_thumb.dat"), b"fake-thumb-dat-bytes").unwrap();
        // 全局 video 与 s1 图片共享 md5 前缀，用于覆盖 by_md5 跨来源合并排序。
        fs::write(video_dir.join("img1_s1.mp4"), b"fake-video-same-stem-mp4").unwrap();

        let shared = Arc::new(MediaIndex::build_global(Some(&account), None));
        let mut full1 = MediaIndex::build(Some(&account), s1, None);
        let mut sh1 =
            MediaIndex::build_with_shared_global(Some(&account), s1, None, Arc::clone(&shared));
        let mut full2 = MediaIndex::build(Some(&account), s2, None);
        let mut sh2 =
            MediaIndex::build_with_shared_global(Some(&account), s2, None, Arc::clone(&shared));

        assert_eq!(full1.has_files(), sh1.has_files());
        assert_eq!(
            full1.name_candidate("DUP.PDF"),
            sh1.name_candidate("DUP.PDF")
        );
        assert_eq!(
            full1.name_candidate("report.pdf"),
            sh1.name_candidate("report.pdf")
        );
        assert_eq!(
            full2.name_candidate("DUP.PDF"),
            sh2.name_candidate("DUP.PDF")
        );
        // 共享索引下动态插入 md5 候选时同样能查到，且不重复已有全局候选。
        let vid_path = video_dir.join("vid001.mp4");
        sh1.insert_md5_candidate("vid001".into(), vid_path.clone());
        assert_eq!(
            sh1.find_image_candidates(&mk_test_image("vid001"), 0),
            full1.find_image_candidates(&mk_test_image("vid001"), 0)
        );
        assert_eq!(
            full1.missing_md5s(&["img1_s1".into(), "vid001".into(), "unknown".into()]),
            sh1.missing_md5s(&["img1_s1".into(), "vid001".into(), "unknown".into()])
        );

        let mut msgs = Vec::new();
        let mk = |kind: &str, kv: &[(&str, &str)]| -> ParsedMessage {
            let mut m = wxlink_message::parse::parse_message(1, b"text");
            m.kind = kind.to_string();
            m.detail.clear();
            for (k, v) in kv {
                m.detail.insert((*k).to_string(), (*v).to_string());
            }
            m
        };
        msgs.push(mk("image", &[("md5", "img1_s1")]));
        msgs.push(mk("image", &[("md5", "img1_s1_t")]));
        msgs.push(mk("image", &[("md5", "img2_s2")]));
        msgs.push(mk("image", &[("cdnthumbmd5", "img2_s2")]));
        msgs.push(mk("image", &[]));
        msgs.push(mk("image", &[("md5", "absent_md5")]));
        msgs.push(mk("file", &[("file_name", "report.pdf")]));
        msgs.push(mk("file", &[("file_name", "dup.pdf")]));
        msgs.push(mk("file", &[("file_name", "img1_s1_t.dat")]));
        msgs.push(mk("file", &[("file_name", "absent.bin")]));
        msgs.push(mk("video", &[("md5", "vid001")]));
        msgs.push(mk("video", &[("md5", "img1_s1")]));
        msgs.push(mk("voice", &[]));
        msgs.push(mk(
            "emoji",
            &[("cdnurl", "https://example.invalid/e.gif"), ("size", "42")],
        ));
        msgs.push(mk("emoji", &[]));
        msgs.push(mk("text", &[]));

        let assert_same = |a: &MediaResolution, b: &MediaResolution| {
            assert_eq!(a.status, b.status);
            assert_eq!(a.rel_path, b.rel_path);
            assert_eq!(a.mime, b.mime);
            assert_eq!(a.size, b.size);
            assert_eq!(a.source_path, b.source_path);
        };

        for copy_assets in [false, true] {
            let out_a = MediaOutput {
                dir: dir.path().join(format!("out_full_{copy_assets}")),
                rel_prefix: "media".into(),
                copy_assets,
            };
            let out_b = MediaOutput {
                dir: dir.path().join(format!("out_shared_{copy_assets}")),
                rel_prefix: "media".into(),
                copy_assets,
            };
            for (idx_n, (full, sh)) in [(&mut full1, &mut sh1), (&mut full2, &mut sh2)]
                .into_iter()
                .enumerate()
            {
                for (mi, m) in msgs.iter().enumerate() {
                    for ts in [0, 1_700_001_111, 1_700_002_222] {
                        let id = format!("{idx_n}_{mi}");
                        let ra = full.resolve_message(m, &id, ts, &out_a);
                        let rb = sh.resolve_message(m, &id, ts, &out_b);
                        assert_same(&ra, &rb);
                    }
                }
            }
        }

        // 显式断言跨来源优先级确实生效（不是两边一起错）：
        // s1 的 dup.pdf 在会话 attach 中，优先于全局 file；s2 没有则取全局 file。
        let fmsg = mk("file", &[("file_name", "DUP.PDF")]);
        let locate = MediaOutput {
            dir: dir.path().join("locate_only"),
            rel_prefix: "media".into(),
            copy_assets: false,
        };
        let r1 = sh1.resolve_message(&fmsg, "f1", 0, &locate);
        assert_eq!(Path::new(&r1.source_path), attach1.join("dup.pdf"));
        let r2 = sh2.resolve_message(&fmsg, "f2", 0, &locate);
        assert_eq!(Path::new(&r2.source_path), file_dir.join("dup.pdf"));
    }
}
