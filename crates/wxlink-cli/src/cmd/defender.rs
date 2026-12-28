//! `wxlink defender` —— 产物签名/VERSIONINFO 检查与可选本地开发签名。
//!
//! 原来是 `scripts/defender-remediate.ps1`（112 行 PowerShell，调
//! Get-AuthenticodeSignature / New-SelfSignedCertificate / Get-FileHash 等 cmdlet），
//! 2026-12-22 迁入 CLI，统一走 Win32 API：
//!
//! - 验签：`WinVerifyTrust`（等价 Get-AuthenticodeSignature 的 Status）
//! - 版本资源：`GetFileVersionInfoW` / `VerQueryValueW`
//! - 哈希：`wxlink_core::profile::sha256_of_file`
//! - 自签：`CertCreateSelfSignCertificate` + `SignerSign`（等价 signtool sign）
//! - 导入受信任根：`CertAddEncodedCertificateToStore`
//!
//! 默认只做**只读诊断**并输出建议命令；只有显式 `--sign-dev` /
//! `--install-dev-cert` 才会写文件或证书存储 —— 绝不自作主张改系统 Defender 设置。
//!
//! 用法: `wxlink defender [--dir <产物目录>] [--sign-dev] [--install-dev-cert]`

use std::path::{Path, PathBuf};

use wxlink_core::WxError;

/// 与 install.rs::NEEDED 相同的产物清单（这里不引用它，避免两个子命令互相耦合）。
const TARGETS: &[&str] = &[
    "wxlink_payload.dll",
    "wxlink.exe",
    "wxlink-engine.exe",
    "wxlink-ctl.exe",
    "wxlink-mcp.exe",
    "wxlink-bot.exe",
    "wxlink-gui.exe",
    "inject.exe",
];

const DEV_CERT_SUBJECT: &str = "CN=wxlink local developer";

pub fn cmd_defender(args: &[String]) -> Result<(), WxError> {
    let mut dir: Option<PathBuf> = None;
    let mut sign_dev = false;
    let mut install_dev_cert = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sign-dev" => sign_dev = true,
            "--install-dev-cert" => install_dev_cert = true,
            "--dir" | "-d" if i + 1 < args.len() => {
                dir = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            other => {
                return Err(WxError::Other(format!(
                    "wxlink defender 未知参数: {other}\n用法: wxlink defender [--dir <产物目录>] [--sign-dev] [--install-dev-cert]"
                )));
            }
        }
        i += 1;
    }

    let dir = dir.unwrap_or_else(default_dir);
    let targets: Vec<PathBuf> = TARGETS
        .iter()
        .map(|f| dir.join(f))
        .filter(|p| p.is_file())
        .collect();
    if targets.is_empty() {
        return Err(WxError::Other(format!(
            "目录中未找到 wxlink 产物: {}",
            dir.display()
        )));
    }

    #[cfg(windows)]
    {
        win::run(&targets, sign_dev, install_dev_cert)
    }
    #[cfg(not(windows))]
    {
        let _ = (sign_dev, install_dev_cert);
        Err(WxError::Other("wxlink defender 仅支持 Windows".into()))
    }
}

/// PowerShell 单引号字符串不展开 `$变量` 和反引号转义，内部单引号按规则翻倍；
/// 双引号会让 `$release` 等目录名被插值成上级路径，悄悄放大 Defender 排除范围。
#[cfg(any(windows, test))]
fn ps_single_quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(any(windows, test))]
fn exclusion_command(path: &Path) -> String {
    format!(
        "Add-MpPreference -ExclusionPath {}",
        ps_single_quoted(&path.to_string_lossy())
    )
}

/// 默认检查当前 exe 所在目录（target\release 或安装目录）。
pub(crate) fn default_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;

    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        GetLastError, LocalFree, BOOL, FILETIME, HANDLE, HLOCAL, HWND,
    };
    use windows::Win32::Security::Cryptography::{
        CertAddCertificateContextToStore, CertAddEncodedCertificateToStore, CertCloseStore,
        CertCreateSelfSignCertificate, CertEnumCertificatesInStore, CertFreeCertificateContext,
        CertGetCertificateContextProperty, CertGetNameStringW, CertOpenStore, CertOpenSystemStoreW,
        CertStrToNameW, CryptAcquireContextW, CryptEncodeObjectEx, CryptGenKey,
        CryptReleaseContext, SignerSign, AT_SIGNATURE, CALG_RSA_SIGN, CALG_SHA_256,
        CERT_BASIC_CONSTRAINTS2_INFO, CERT_CONTEXT, CERT_CREATE_SELFSIGN_FLAGS, CERT_EXTENSION,
        CERT_EXTENSIONS, CERT_KEY_PROV_INFO_PROP_ID, CERT_NAME_SIMPLE_DISPLAY_TYPE,
        CERT_OPEN_STORE_FLAGS, CERT_QUERY_ENCODING_TYPE, CERT_STORE_ADD_REPLACE_EXISTING,
        CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_CURRENT_USER, CERT_X500_NAME_STR,
        CRYPT_BIT_BLOB, CRYPT_ENCODE_ALLOC_FLAG, CRYPT_EXPORTABLE, CRYPT_INTEGER_BLOB,
        CRYPT_KEY_PROV_INFO, CRYPT_NEWKEYSET, CRYPT_SILENT, CTL_USAGE, HCERTSTORE,
        HCRYPTPROV_LEGACY, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE, MS_ENH_RSA_AES_PROV_W, PROV_RSA_AES,
        SIGNER_CERT, SIGNER_CERT_0, SIGNER_CERT_POLICY_CHAIN, SIGNER_CERT_STORE,
        SIGNER_CERT_STORE_INFO, SIGNER_FILE_INFO, SIGNER_NO_ATTR, SIGNER_SIGNATURE_INFO,
        SIGNER_SIGNATURE_INFO_0, SIGNER_SUBJECT_FILE, SIGNER_SUBJECT_INFO, SIGNER_SUBJECT_INFO_0,
        X509_ASN_ENCODING, X509_BASIC_CONSTRAINTS2, X509_ENHANCED_KEY_USAGE, X509_KEY_USAGE,
    };
    use windows::Win32::Security::WinTrust::{
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_DATA_UICONTEXT, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE,
        WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
        WTD_UI_NONE,
    };
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };
    use windows::Win32::System::SystemInformation::GetSystemTime;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_to_string(w: &[u16]) -> String {
        let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
        String::from_utf16_lossy(&w[..len])
    }

    pub fn run(targets: &[PathBuf], sign_dev: bool, install_dev_cert: bool) -> Result<(), WxError> {
        if sign_dev || install_dev_cert {
            unsafe { do_sign_dev(targets, install_dev_cert)? };
        }

        println!("=== 产物签名与 VERSIONINFO 检查 ===");
        for file in targets {
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let sig = unsafe { signature_status(file) };
            let (ver, desc) = unsafe { version_info(file) };
            let sha =
                wxlink_core::profile::sha256_of_file(file).unwrap_or_else(|e| format!("<{e}>"));
            println!("{:<22} sig={:<16} ver={:<10} desc={}", name, sig, ver, desc);
            println!("{:<22} sha256={}", "", sha);
        }

        let dir = targets[0]
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let cache_dir = std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("wxlink").join("cache"))
            .unwrap_or_else(|| std::env::temp_dir().join("wxlink-dll"));

        println!();
        println!("=== 建议的窄范围管理员排除项（仅作用于受控构建/固定缓存目录，禁止排除整个 %TEMP%） ===");
        println!("{}", exclusion_command(&dir));
        println!("{}", exclusion_command(&cache_dir));
        println!();
        println!("=== 微软官方误报审核提交入口 ===");
        println!("门户地址: https://www.microsoft.com/en-us/wdsi/submission");
        println!("提交身份: Software developer（附上上述文件 SHA256、工具用途与本地只读/辅助上下文说明）");
        Ok(())
    }

    /// WinVerifyTrust 验签，返回与 PowerShell Get-AuthenticodeSignature 相近的状态名。
    unsafe fn signature_status(path: &Path) -> String {
        let path_w = to_wide(&path.to_string_lossy());
        let file_info = WINTRUST_FILE_INFO {
            cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: PCWSTR(path_w.as_ptr()),
            hFile: HANDLE::default(),
            pgKnownSubject: ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: ptr::null_mut(),
            pSIPClientData: ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &file_info as *const _ as *mut _,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: HANDLE::default(),
            pwszURLReference: PWSTR::null(),
            dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
            dwUIContext: WINTRUST_DATA_UICONTEXT(0),
            pSignatureSettings: ptr::null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let code = WinVerifyTrust(
            HWND(ptr::null_mut()),
            &mut action,
            &mut data as *mut WINTRUST_DATA as *mut c_void,
        );
        // 释放 WINTRUST_DATA 内部状态
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(
            HWND(ptr::null_mut()),
            &mut action,
            &mut data as *mut WINTRUST_DATA as *mut c_void,
        );

        if code == 0 {
            return "Valid".into();
        }
        match code as u32 {
            0x800B0100 | 0x800B0001 | 0x800B0003 => "NotSigned".into(), // TRUST_E_NOSIGNATURE 等
            0x80096010 => "HashMismatch".into(),                        // TRUST_E_BAD_DIGEST
            0x800B0111 | 0x800B0004 => "NotTrusted".into(), // TRUST_E_EXPLICIT_DISTRUST / SUBJECT_NOT_TRUSTED
            0x800B0109 => "UntrustedRoot".into(),           // CERT_E_UNTRUSTEDROOT
            0x800B0101 => "Expired".into(),                 // CERT_E_EXPIRED
            other => format!("Unknown(0x{other:08X})"),
        }
    }

    /// 读 PE 资源里的 FileVersion 与 FileDescription。
    unsafe fn version_info(path: &Path) -> (String, String) {
        let path_w = to_wide(&path.to_string_lossy());
        let size = GetFileVersionInfoSizeW(PCWSTR(path_w.as_ptr()), None);
        if size == 0 {
            return ("?".into(), "?".into());
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            PCWSTR(path_w.as_ptr()),
            0,
            size,
            buf.as_mut_ptr() as *mut c_void,
        )
        .is_err()
        {
            return ("?".into(), "?".into());
        }

        // 固定版本信息 VS_FIXEDFILEINFO
        let mut ver = "?".to_string();
        let mut ptr_to: *mut c_void = ptr::null_mut();
        let mut len: u32 = 0;
        let root = w!("\\");
        if VerQueryValueW(
            buf.as_ptr() as *const c_void,
            PCWSTR(root.as_ptr()),
            &mut ptr_to,
            &mut len,
        )
        .as_bool()
            && !ptr_to.is_null()
            && len as usize >= size_of::<VS_FIXEDFILEINFO>()
        {
            let info = &*(ptr_to as *const VS_FIXEDFILEINFO);
            let a = info.dwFileVersionMS >> 16;
            let b = info.dwFileVersionMS & 0xFFFF;
            let c = info.dwFileVersionLS >> 16;
            let d = info.dwFileVersionLS & 0xFFFF;
            ver = format!("{a}.{b}.{c}.{d}");
        }

        // 字符串资源：先取 Translation 找语言页，失败则直接用 040904b0
        let mut lang = "040904b0".to_string();
        let trans_key = w!("\\VarFileInfo\\Translation");
        let mut ptr_to: *mut c_void = ptr::null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(
            buf.as_ptr() as *const c_void,
            PCWSTR(trans_key.as_ptr()),
            &mut ptr_to,
            &mut len,
        )
        .as_bool()
            && !ptr_to.is_null()
            && len >= 4
        {
            let words = ptr_to as *const u16;
            lang = format!("{:04x}{:04x}", *words, *words.add(1));
        }
        let desc_key = to_wide(&format!("\\StringFileInfo\\{lang}\\FileDescription"));
        let mut desc = "?".to_string();
        let mut ptr_to: *mut c_void = ptr::null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(
            buf.as_ptr() as *const c_void,
            PCWSTR(desc_key.as_ptr()),
            &mut ptr_to,
            &mut len,
        )
        .as_bool()
            && !ptr_to.is_null()
        {
            let w = std::slice::from_raw_parts(ptr_to as *const u16, len as usize);
            desc = wide_to_string(w);
        }
        (ver, desc)
    }

    /// 找一个不晚于现在+2年、带私钥的开发签名证书；没有就现场创建一个。
    unsafe fn ensure_dev_cert() -> Result<*mut CERT_CONTEXT, WxError> {
        let my_store = CertOpenSystemStoreW(HCRYPTPROV_LEGACY(0), w!("MY")).map_err(win_err)?;

        let mut cur = ptr::null_mut::<CERT_CONTEXT>();
        loop {
            cur = CertEnumCertificatesInStore(my_store, Some(cur as *const _));
            if cur.is_null() {
                break;
            }
            let mut name_buf = [0u16; 256];
            let n = CertGetNameStringW(
                cur,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                None,
                Some(&mut name_buf),
            );
            if n == 0 {
                continue;
            }
            let name = wide_to_string(&name_buf[..(n as usize).min(name_buf.len())]);
            if name != "wxlink local developer" {
                continue;
            }
            // 检查是否仍有效（NotAfter > 现在 + 7 天）
            let info = &*(*cur).pCertInfo;
            let now = current_filetime();
            if info.NotAfter.dwHighDateTime < now.dwHighDateTime
                || (info.NotAfter.dwHighDateTime == now.dwHighDateTime
                    && info.NotAfter.dwLowDateTime <= now.dwLowDateTime)
            {
                continue;
            }
            // 有私钥（CERT_KEY_PROV_INFO_PROP_ID）才算可用
            let mut sz: u32 = 0;
            if CertGetCertificateContextProperty(cur, CERT_KEY_PROV_INFO_PROP_ID, None, &mut sz)
                .is_ok()
                && sz > 0
            {
                // 复制一份上下文，枚举时拿到的会被下一次枚举释放
                let dup = windows::Win32::Security::Cryptography::CertDuplicateCertificateContext(
                    Some(cur as *const _),
                );
                let _ = CertCloseStore(my_store, 0);
                return Ok(dup);
            }
        }
        let _ = CertCloseStore(my_store, 0);

        // 没找到：创建自签证书（my_store 已关闭，create_self_signed 会重新打开 MY 存储）
        println!("已生成本地开发签名证书: {DEV_CERT_SUBJECT}");
        create_self_signed()
    }

    fn win_err(e: windows::core::Error) -> WxError {
        WxError::Other(format!("Win32 调用失败: {e}"))
    }

    unsafe fn current_filetime() -> FILETIME {
        let st = GetSystemTime();
        let mut ft = FILETIME::default();
        let _ = windows::Win32::System::Time::SystemTimeToFileTime(&st, &mut ft);
        ft
    }

    /// 用 CertCreateSelfSignCertificate 生成代码签名用途的自签证书并写入 MY 存储。
    unsafe fn create_self_signed() -> Result<*mut CERT_CONTEXT, WxError> {
        // 1) 专用密钥容器 + RSA_AES provider
        let container = format!(
            "wxlink-dev-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
        let container_w = to_wide(&container);
        let mut prov: usize = 0;
        let mut key: usize = 0;
        CryptAcquireContextW(
            &mut prov,
            PCWSTR(container_w.as_ptr()),
            MS_ENH_RSA_AES_PROV_W,
            PROV_RSA_AES,
            CRYPT_NEWKEYSET | CRYPT_SILENT,
        )
        .map_err(win_err)?;

        // 新建的密钥容器是空的，CertCreateSelfSignCertificate 需要容器内
        // 已有一对 RSA 密钥（否则 0x8009000D NTE_NO_KEY）。
        if let Err(e) = CryptGenKey(prov, CALG_RSA_SIGN, CRYPT_EXPORTABLE, &mut key) {
            let _ = CryptReleaseContext(prov, 0);
            return Err(win_err(e));
        }

        let result = (|| -> Result<*mut CERT_CONTEXT, WxError> {
            // 2) subject 名称 DER
            let subject_w = to_wide(DEV_CERT_SUBJECT);
            let mut subj_len: u32 = 0;
            CertStrToNameW(
                X509_ASN_ENCODING,
                PCWSTR(subject_w.as_ptr()),
                CERT_X500_NAME_STR,
                None,
                None,
                &mut subj_len,
                None,
            )
            .map_err(win_err)?;
            let mut subj_buf = vec![0u8; subj_len as usize];
            CertStrToNameW(
                X509_ASN_ENCODING,
                PCWSTR(subject_w.as_ptr()),
                CERT_X500_NAME_STR,
                None,
                Some(subj_buf.as_mut_ptr()),
                &mut subj_len,
                None,
            )
            .map_err(win_err)?;
            let subject_blob = CRYPT_INTEGER_BLOB {
                cbData: subj_len,
                pbData: subj_buf.as_mut_ptr(),
            };

            // 3) 扩展：EKU codeSigning + KeyUsage digitalSignature + BasicConstraints(非CA)
            // rgpszUsageIdentifier 是指向 PSTR 数组的指针 —— 数组必须活得比这次调用长
            // （直接存 `&mut PSTR::from_raw(...)` 的临时值会留下悬垂指针，编码时访问违例）
            let mut eku_oid = b"1.3.6.1.5.5.7.3.3\0".to_vec();
            let mut eku_oids: [windows::core::PSTR; 1] =
                [windows::core::PSTR::from_raw(eku_oid.as_mut_ptr())];
            let mut eku_usage = CTL_USAGE {
                cUsageIdentifier: 1,
                rgpszUsageIdentifier: eku_oids.as_mut_ptr(),
            };
            let mut eku_encoded: *mut c_void = ptr::null_mut();
            let mut eku_len: u32 = 0;
            CryptEncodeObjectEx(
                X509_ASN_ENCODING,
                X509_ENHANCED_KEY_USAGE,
                &mut eku_usage as *mut _ as *const c_void,
                CRYPT_ENCODE_ALLOC_FLAG,
                None,
                Some(&mut eku_encoded as *mut _ as *mut c_void),
                &mut eku_len,
            )
            .map_err(win_err)?;

            let mut ku_bits = [0x80u8]; // bit0 = digitalSignature，7 个未用位
            let mut ku_blob = CRYPT_BIT_BLOB {
                cbData: 1,
                pbData: ku_bits.as_mut_ptr(),
                cUnusedBits: 7,
            };
            let mut ku_encoded: *mut c_void = ptr::null_mut();
            let mut ku_len: u32 = 0;
            CryptEncodeObjectEx(
                X509_ASN_ENCODING,
                X509_KEY_USAGE,
                &mut ku_blob as *mut _ as *const c_void,
                CRYPT_ENCODE_ALLOC_FLAG,
                None,
                Some(&mut ku_encoded as *mut _ as *mut c_void),
                &mut ku_len,
            )
            .map_err(win_err)?;

            let mut bc_info = CERT_BASIC_CONSTRAINTS2_INFO {
                fCA: BOOL(0),
                fPathLenConstraint: BOOL(0),
                dwPathLenConstraint: 0,
            };
            let mut bc_encoded: *mut c_void = ptr::null_mut();
            let mut bc_len: u32 = 0;
            CryptEncodeObjectEx(
                X509_ASN_ENCODING,
                X509_BASIC_CONSTRAINTS2,
                &mut bc_info as *mut _ as *const c_void,
                CRYPT_ENCODE_ALLOC_FLAG,
                None,
                Some(&mut bc_encoded as *mut _ as *mut c_void),
                &mut bc_len,
            )
            .map_err(win_err)?;

            let mut oid_eku = b"2.5.29.37\0".to_vec();
            let mut oid_ku = b"2.5.29.15\0".to_vec();
            let mut oid_bc = b"2.5.29.19\0".to_vec();
            let mut exts: [CERT_EXTENSION; 3] = [
                CERT_EXTENSION {
                    pszObjId: windows::core::PSTR::from_raw(oid_eku.as_mut_ptr()),
                    fCritical: BOOL(0),
                    Value: CRYPT_INTEGER_BLOB {
                        cbData: eku_len,
                        pbData: eku_encoded as *mut u8,
                    },
                },
                CERT_EXTENSION {
                    pszObjId: windows::core::PSTR::from_raw(oid_ku.as_mut_ptr()),
                    fCritical: BOOL(1),
                    Value: CRYPT_INTEGER_BLOB {
                        cbData: ku_len,
                        pbData: ku_encoded as *mut u8,
                    },
                },
                CERT_EXTENSION {
                    pszObjId: windows::core::PSTR::from_raw(oid_bc.as_mut_ptr()),
                    fCritical: BOOL(0),
                    Value: CRYPT_INTEGER_BLOB {
                        cbData: bc_len,
                        pbData: bc_encoded as *mut u8,
                    },
                },
            ];
            let ext_set = CERT_EXTENSIONS {
                cExtension: 3,
                rgExtension: exts.as_mut_ptr(),
            };

            // 4) 密钥容器绑定
            let prov_name_w = to_wide("Microsoft Enhanced RSA and AES Cryptographic Provider");
            let mut container_w2 = container_w.clone();
            let key_info = CRYPT_KEY_PROV_INFO {
                pwszContainerName: PWSTR(container_w2.as_mut_ptr()),
                pwszProvName: PWSTR(prov_name_w.as_ptr() as *mut u16),
                dwProvType: PROV_RSA_AES,
                dwFlags: CRYPT_EXPORTABLE,
                cProvParam: 0,
                rgProvParam: ptr::null_mut(),
                dwKeySpec: AT_SIGNATURE.0,
            };

            // 5) 有效期：现在 ~ 2 年后
            let start = GetSystemTime();
            let mut end = start;
            end.wYear = end.wYear.saturating_add(2);

            let cert = CertCreateSelfSignCertificate(
                HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(prov),
                &subject_blob,
                CERT_CREATE_SELFSIGN_FLAGS(0),
                Some(&key_info),
                None,
                Some(&start),
                Some(&end),
                Some(&ext_set),
            );
            if cert.is_null() {
                return Err(WxError::Other(format!(
                    "CertCreateSelfSignCertificate 失败 GLE={}",
                    GetLastError().0
                )));
            }

            // 自由 LocalAlloc 的编码缓冲（证书已拷贝）
            if !eku_encoded.is_null() {
                LocalFree(HLOCAL(eku_encoded));
            }
            if !ku_encoded.is_null() {
                LocalFree(HLOCAL(ku_encoded));
            }
            if !bc_encoded.is_null() {
                LocalFree(HLOCAL(bc_encoded));
            }

            // 6) 写入 MY 存储（保持证书上下文，稍后由调用方释放）
            let store = CertOpenSystemStoreW(HCRYPTPROV_LEGACY(0), w!("MY")).map_err(win_err)?;
            CertAddCertificateContextToStore(store, cert, CERT_STORE_ADD_REPLACE_EXISTING, None)
                .map_err(win_err)?;
            let _ = CertCloseStore(store, 0);
            Ok(cert)
        })();

        let _ = CryptReleaseContext(prov, 0);
        result
    }

    /// 对每个产物用本地开发证书做 Authenticode 签名（SHA256 / PKCS#7，等价 signtool sign /fd SHA256）。
    unsafe fn do_sign_dev(targets: &[PathBuf], install_dev_cert: bool) -> Result<(), WxError> {
        let cert = ensure_dev_cert()?;
        // ensure_dev_cert 返回的证书上下文在签名完成后统一释放
        let res = (|| -> Result<(), WxError> {
            if install_dev_cert {
                install_cert_to_trusted(cert)?;
            }
            for file in targets {
                sign_one(cert, file)?;
                println!("已签名: {}", file.display());
            }
            Ok(())
        })();

        let _ = CertFreeCertificateContext(Some(cert));
        res
    }

    /// 与 PowerShell Import-Certificate 等价：把 DER 证书加入当前用户的
    /// Root 与 TrustedPublisher 存储（加入 Root 时系统会弹出安全确认框，属预期行为）。
    unsafe fn install_cert_to_trusted(cert: *const CERT_CONTEXT) -> Result<(), WxError> {
        let der = std::slice::from_raw_parts((*cert).pbCertEncoded, (*cert).cbCertEncoded as usize);
        for store_name in ["Root", "TrustedPublisher"] {
            let store_w = to_wide(store_name);
            let store = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(0),
                HCRYPTPROV_LEGACY(0),
                CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_CURRENT_USER),
                Some(store_w.as_ptr() as *const c_void),
            )
            .map_err(win_err)?;
            let r = CertAddEncodedCertificateToStore(
                store,
                X509_ASN_ENCODING,
                der,
                CERT_STORE_ADD_REPLACE_EXISTING,
                None,
            )
            .map_err(win_err);
            let _ = CertCloseStore(store, 0);
            r?;
        }
        println!("已导入当前用户 Root / TrustedPublisher 存储。");
        Ok(())
    }

    unsafe fn sign_one(cert: *const CERT_CONTEXT, file: &Path) -> Result<(), WxError> {
        // 用 ensure_dev_cert 查到的同一份证书上下文（带私钥句柄）签名 ——
        // 重新打开 MY 存储枚举出来的上下文虽然同名，但 SignerSign 要的是
        // 证书私钥句柄能直接用的那份，所以这里直接用传入的 cert。
        let path_w = to_wide(&file.to_string_lossy());
        let file_info = SIGNER_FILE_INFO {
            cbSize: size_of::<SIGNER_FILE_INFO>() as u32,
            pwszFileName: PCWSTR(path_w.as_ptr()),
            hFile: HANDLE::default(),
        };
        let mut index: u32 = 0;
        let subject_info = SIGNER_SUBJECT_INFO {
            cbSize: size_of::<SIGNER_SUBJECT_INFO>() as u32,
            // pdwIndex 不能为 NULL —— 传空指针会让 SignerSign 返回 E_INVALIDARG
            pdwIndex: &mut index,
            dwSubjectChoice: SIGNER_SUBJECT_FILE,
            Anonymous: SIGNER_SUBJECT_INFO_0 {
                pSignerFileInfo: &file_info as *const _ as *mut _,
            },
        };
        let mut store_info = SIGNER_CERT_STORE_INFO {
            cbSize: size_of::<SIGNER_CERT_STORE_INFO>() as u32,
            pSigningCert: cert,
            dwCertPolicy: SIGNER_CERT_POLICY_CHAIN,
            hCertStore: HCERTSTORE(ptr::null_mut()),
        };
        let signer_cert = SIGNER_CERT {
            cbSize: size_of::<SIGNER_CERT>() as u32,
            dwCertChoice: SIGNER_CERT_STORE,
            Anonymous: SIGNER_CERT_0 {
                pCertStoreInfo: &mut store_info,
            },
            hwnd: HWND(ptr::null_mut()),
        };
        let sig_info = SIGNER_SIGNATURE_INFO {
            cbSize: size_of::<SIGNER_SIGNATURE_INFO>() as u32,
            algidHash: CALG_SHA_256,
            dwAttrChoice: SIGNER_NO_ATTR,
            Anonymous: SIGNER_SIGNATURE_INFO_0 {
                pAttrAuthcode: ptr::null_mut(),
            },
            psAuthenticated: ptr::null_mut(),
            psUnauthenticated: ptr::null_mut(),
        };

        SignerSign(
            &subject_info,
            &signer_cert,
            &sig_info,
            None,
            PCWSTR::null(),
            None,
            None,
        )
        .map_err(|e| WxError::Other(format!("签名失败 {}: {e}", file.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_single_quoted_doubles_inner_quote_and_keeps_special_chars_literal() {
        let out = ps_single_quoted("D:\\work\\$release\\`tick\\it's");
        assert_eq!(out, "'D:\\work\\$release\\`tick\\it''s'");
        assert!(!out.contains('"'));
    }

    #[test]
    fn exclusion_command_uses_single_quotes_for_special_paths() {
        let cmd = exclusion_command(Path::new("C:\\Users\\tester\\$release\\`temp's\\cache"));
        assert!(
            cmd.starts_with("Add-MpPreference -ExclusionPath '"),
            "{cmd}"
        );
        assert!(cmd.ends_with('\''), "{cmd}");
        assert!(!cmd.contains('"'), "{cmd}");
        assert!(cmd.contains("$release"), "{cmd}");
        assert!(cmd.contains('`'), "{cmd}");
        assert!(cmd.contains("tester") && cmd.contains("temp''s"), "{cmd}");
    }

    #[test]
    fn exclusion_command_plain_path_has_no_double_quotes() {
        let cmd = exclusion_command(Path::new("C:\\WxLink\\bin"));
        assert_eq!(cmd, "Add-MpPreference -ExclusionPath 'C:\\WxLink\\bin'");
    }
}
