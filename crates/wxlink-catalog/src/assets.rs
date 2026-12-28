//! 从档案库复制出的原始附件中恢复可离线查看的图片。
//!
//! Catalog 只保存原始字节，不保存密钥；这里复用 `wxlink-media` 的纯文件解密，
//! 不访问微信进程。普通图片、V0 XOR 和 V1 AES 可直接恢复；V2 图片必须由调用方
//! 在本次操作中显式给出账号级 AES 密钥，缺失或错误时保留原始密文并明确报告。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub use wxlink_media::parse_aes16_key;
use wxlink_media::{decrypt_dat, detect_image_header};

/// 单张预览/发布图片的内存上限。超过时拒绝整文件读入，避免一张异常附件拖垮 GUI。
pub const MAX_OFFLINE_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// 已恢复为明文的离线图片。`bytes` 只存在内存，不覆盖归档里的原始密文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineImage {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub extension: &'static str,
    /// `plain` / `v0_xor` / `v1_aes` / `v2_aes`
    pub version: &'static str,
}

impl OfflineImage {
    pub fn was_decrypted(&self) -> bool {
        self.version != "plain"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineImageError {
    Missing(PathBuf),
    TooLarge { path: PathBuf, bytes: u64, max: u64 },
    EncryptedV2KeyMissing,
    EncryptedV2KeyMismatch,
    Unsupported(String),
    Io(String),
}

impl fmt::Display for OfflineImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "归档附件文件缺失：{}", path.display()),
            Self::TooLarge { path, bytes, max } => write!(
                f,
                "图片 {} 大小 {} 字节，超过离线预览上限 {} 字节；可用原导出工具单独解密",
                path.display(),
                bytes,
                max
            ),
            Self::EncryptedV2KeyMissing => {
                f.write_str("V2 加密图片需要账号密钥；请在本次操作中提供图片密钥后重试")
            }
            Self::EncryptedV2KeyMismatch => {
                f.write_str("提供的密钥无法解密这张 V2 图片；请核对图片密钥")
            }
            Self::Unsupported(reason) => write!(f, "无法离线预览该附件：{reason}"),
            Self::Io(reason) => write!(f, "读取归档附件失败：{reason}"),
        }
    }
}

impl std::error::Error for OfflineImageError {}

/// 读取一个已归档文件并尝试得到明文图片字节。只读源文件，绝不写回 Catalog。
pub fn load_offline_image(
    path: &Path,
    v2_key: Option<[u8; 16]>,
) -> Result<OfflineImage, OfflineImageError> {
    load_offline_image_limited(path, v2_key, MAX_OFFLINE_IMAGE_BYTES)
}

fn load_offline_image_limited(
    path: &Path,
    v2_key: Option<[u8; 16]>,
    max_bytes: u64,
) -> Result<OfflineImage, OfflineImageError> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(OfflineImageError::Missing(path.to_path_buf()));
        }
        Err(err) => return Err(OfflineImageError::Io(err.to_string())),
    };
    if !meta.is_file() {
        return Err(OfflineImageError::Unsupported(format!(
            "{} 不是普通文件",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(OfflineImageError::TooLarge {
            path: path.to_path_buf(),
            bytes: meta.len(),
            max: max_bytes,
        });
    }
    let raw = fs::read(path).map_err(|err| OfflineImageError::Io(err.to_string()))?;
    if detect_image_header(&raw).is_some() {
        let kind = detect_image_header(&raw).expect("上一步已确认图片头");
        return Ok(OfflineImage {
            bytes: raw,
            mime: kind.mime(),
            extension: kind.ext(),
            version: "plain",
        });
    }
    let is_dat = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dat"));
    if !is_dat {
        return Err(OfflineImageError::Unsupported(
            "只有普通图片或微信 .dat 图片可以在界面中预览；其他文件请用系统程序打开".into(),
        ));
    }
    match decrypt_dat(&raw, v2_key, None) {
        Ok(decrypted) => Ok(OfflineImage {
            bytes: decrypted.bytes,
            mime: decrypted.kind.mime(),
            extension: decrypted.kind.ext(),
            version: decrypted.version,
        }),
        Err(reason) if reason == "encrypted_v2_key_missing" => {
            Err(OfflineImageError::EncryptedV2KeyMissing)
        }
        Err(reason) if reason == "encrypted_v2_key_mismatch" => {
            Err(OfflineImageError::EncryptedV2KeyMismatch)
        }
        Err(reason) => Err(OfflineImageError::Unsupported(format!(
            "无法识别或解密 .dat 图片（{reason}）"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "wxlink-catalog-assets-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn plain_png_and_docx_are_distinguished_without_modifying_source() {
        let tmp = TempDir::new("plain");
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01, 0x02, 0x03,
        ];
        let path = tmp.file("stored.bin", &png);
        let image = load_offline_image(&path, None).unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.extension, "png");
        assert_eq!(image.version, "plain");
        assert!(!image.was_decrypted());
        assert_eq!(image.bytes, png);
        assert_eq!(fs::read(&path).unwrap(), png);

        let doc = tmp.file("stored.pdf", b"%PDF-1.4 synthetic");
        let err = load_offline_image(&doc, None).unwrap_err();
        assert!(matches!(err, OfflineImageError::Unsupported(_)));
        assert!(err.to_string().contains("系统程序打开"));
    }

    #[test]
    fn v0_xor_is_recovered_in_memory_for_v2_and_limits_fail_closed() {
        let tmp = TempDir::new("xor");
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x10, 0x20, 0x30,
        ];
        let encrypted: Vec<u8> = png.iter().map(|b| b ^ 0x5a).collect();
        let path = tmp.file("raw.dat", &encrypted);
        let image = load_offline_image(&path, None).unwrap();
        assert_eq!(image.version, "v0_xor");
        assert_eq!(image.mime, "image/png");
        assert!(image.was_decrypted());
        assert_eq!(image.bytes, png);
        assert_eq!(fs::read(&path).unwrap(), encrypted);

        let mut v2 = Vec::new();
        v2.extend_from_slice(&wxlink_media::V2_MAGIC);
        v2.extend_from_slice(&32u32.to_le_bytes());
        v2.extend_from_slice(&16u32.to_le_bytes());
        v2.extend_from_slice(&[0x01, 0x02, 0x03]);
        let v2path = tmp.file("v2.dat", &v2);
        assert_eq!(
            load_offline_image(&v2path, None).unwrap_err(),
            OfflineImageError::EncryptedV2KeyMissing
        );

        let big = tmp.file("big.dat", &[0u8; 32]);
        assert_eq!(
            load_offline_image_limited(&big, None, 16).unwrap_err(),
            OfflineImageError::TooLarge {
                path: big,
                bytes: 32,
                max: 16
            }
        );
        assert_eq!(
            load_offline_image(&tmp.0.join("gone.dat"), None).unwrap_err(),
            OfflineImageError::Missing(tmp.0.join("gone.dat"))
        );
    }

    fn make_synthetic_v2(plain: &[u8], key: &[u8; 16]) -> Vec<u8> {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        use aes::Aes128;
        const AES_LEN: usize = 1024;
        const XOR_LEN: usize = 256;
        let pad_val = 16 - (AES_LEN % 16);
        let mut head = plain[..AES_LEN].to_vec();
        head.resize(AES_LEN + pad_val, pad_val as u8);
        let cipher = Aes128::new(GenericArray::from_slice(key));
        for chunk in head.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
        let mid_end = plain.len() - XOR_LEN;
        let mut out = Vec::new();
        out.extend_from_slice(&wxlink_media::V2_MAGIC);
        out.extend_from_slice(&(AES_LEN as u32).to_le_bytes());
        out.extend_from_slice(&(XOR_LEN as u32).to_le_bytes());
        out.push(0x01);
        out.extend_from_slice(&head);
        out.extend_from_slice(&plain[AES_LEN..mid_end]);
        out.extend_from_slice(
            &plain[mid_end..]
                .iter()
                .map(|b| b ^ 0x99)
                .collect::<Vec<_>>(),
        );
        out
    }

    #[test]
    fn v2_explicit_key_recovers_original_and_wrong_key_is_distinct() {
        let tmp = TempDir::new("v2");
        let mut png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        png.resize(1500, 0x77);
        // 微信的尾部 XOR 判定依赖图片真实文件尾；用合法 PNG IEND 结尾，而不是随机填充。
        png.splice(1492..1500, [0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82]);
        let key = [0x13; 16];
        let encrypted = make_synthetic_v2(&png, &key);
        let path = tmp.file("v2.dat", &encrypted);
        let image = load_offline_image(&path, Some(key)).unwrap();
        assert_eq!(image.version, "v2_aes");
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.bytes, png);
        assert!(image.was_decrypted());
        assert_eq!(fs::read(&path).unwrap(), encrypted);
        assert_eq!(
            load_offline_image(&path, Some([0x57; 16])).unwrap_err(),
            OfflineImageError::EncryptedV2KeyMismatch
        );
        assert_eq!(
            load_offline_image(&path, None).unwrap_err(),
            OfflineImageError::EncryptedV2KeyMissing
        );
    }
}
