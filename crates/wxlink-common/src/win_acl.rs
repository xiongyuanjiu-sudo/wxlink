//! Windows 私有目录/文件 DACL：只保留当前用户与 LocalSystem，阻断继承来的其它主体权限。

use std::collections::HashSet;
use std::ffi::c_void;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, BOOL, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetSecurityDescriptorDacl, GetSecurityDescriptorLength, GetTokenInformation,
    IsValidSecurityDescriptor, TokenUser, ACL, DACL_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn to_io_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// HLOCAL 内存块守卫：ConvertSidToStringSidW / ConvertStringSecurityDescriptorToSecurityDescriptorW
/// 返回后任何提前 `?` 返回都必须自动 LocalFree，不能靠函数末尾手动释放。
struct LocalGuard(HLOCAL);
impl Drop for LocalGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.0 .0.is_null() {
                let _ = LocalFree(self.0);
            }
        }
    }
}

struct SdGuard(PSECURITY_DESCRIPTOR);
impl Drop for SdGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.0 .0.is_null() {
                let _ = LocalFree(HLOCAL(self.0 .0));
            }
        }
    }
}

fn current_user_sid_string() -> io::Result<String> {
    // 进程内当前用户 SID 在进程生命周期内不变；只缓存成功结果，瞬时失败不永久缓存。
    static SID_CACHE: OnceLock<String> = OnceLock::new();
    if let Some(cached) = SID_CACHE.get() {
        return Ok(cached.clone());
    }
    let sid = compute_current_user_sid_string()?;
    let _ = SID_CACHE.set(sid.clone());
    Ok(sid)
}

fn compute_current_user_sid_string() -> io::Result<String> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| io::Error::other(format!("OpenProcessToken 失败：{e}")))?;
    }
    let _guard = HandleGuard(token);

    let mut needed = 0u32;
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
    }
    if needed == 0 {
        return Err(io::Error::other(
            "GetTokenInformation 未返回 TOKEN_USER 长度",
        ));
    }
    let mut buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .map_err(|e| io::Error::other(format!("GetTokenInformation 失败：{e}")))?;
    }
    if buf.len() < std::mem::size_of::<TOKEN_USER>() {
        return Err(io::Error::other("TOKEN_USER 缓冲区长度异常"));
    }
    let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    let mut sid_str = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(sid, &mut sid_str)
            .map_err(|e| io::Error::other(format!("ConvertSidToStringSidW 失败：{e}")))?;
    }
    // 转换成功后立即交给 RAII 守卫：to_string()? 提前返回也会 LocalFree，末尾不再重复手动释放。
    let _sid_guard = LocalGuard(HLOCAL(sid_str.0 as *mut c_void));
    let text = unsafe { sid_str.to_string() }
        .map_err(|e| io::Error::other(format!("SID 字符串解码失败：{e}")))?;
    Ok(text)
}

/// 私有 DACL 的自包含安全描述符字节缓存。
///
/// ConvertStringSecurityDescriptorToSecurityDescriptorW 产出的是自相对（self-relative）SD，
/// 内部偏移不依赖原 HLOCAL 地址，因此按 GetSecurityDescriptorLength 复制出的字节可独立使用。
/// Box 一旦放进静态 OnceLock，其堆地址永不移动、进程存活期间不释放，指针可安全交给 SetNamedSecurityInfoW。
fn private_sd_bytes() -> io::Result<&'static [u8]> {
    static PRIVATE_SD: OnceLock<Box<[u8]>> = OnceLock::new();
    if let Some(bytes) = PRIVATE_SD.get() {
        return Ok(bytes.as_ref());
    }
    let user_sid = current_user_sid_string()?;
    let sddl = format!("D:P(A;OICI;FA;;;{user_sid})(A;OICI;FA;;;SY)");
    let sddl_w = to_wide_null(&sddl);
    let mut psd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut psd,
            None,
        )
        .map_err(|e| io::Error::other(format!("SDDL 转换失败：{e}")))?;
    }
    let _guard = SdGuard(psd);
    let len = unsafe { GetSecurityDescriptorLength(psd) } as usize;
    if len == 0 || !unsafe { IsValidSecurityDescriptor(psd).as_bool() } {
        return Err(io::Error::other("转换得到的私有安全描述符无效"));
    }
    let bytes = unsafe { std::slice::from_raw_parts(psd.0 as *const u8, len) }
        .to_vec()
        .into_boxed_slice();
    let _ = PRIVATE_SD.set(bytes);
    PRIVATE_SD
        .get()
        .map(|b| b.as_ref())
        .ok_or_else(|| io::Error::other("私有安全描述符缓存写入失败"))
}

/// 对目录或普通文件写入受保护 DACL（关闭继承，只允许当前用户与 SYSTEM 完全控制）。
pub fn restrict_private_dacl(path: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("拒绝收紧链接/重解析点权限：{}", path.display()),
        ));
    }
    if !meta.is_dir() && !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("拒绝收紧非普通文件权限：{}", path.display()),
        ));
    }

    // 只缓存 SD 字节，不缓存「已设置结果」：每个新 tmp 文件仍照常调用 SetNamedSecurityInfoW。
    let sd_bytes = private_sd_bytes()?;
    let psd = PSECURITY_DESCRIPTOR(sd_bytes.as_ptr() as *mut c_void);
    let mut dacl_present = BOOL(0);
    let mut defaulted = BOOL(0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    unsafe {
        GetSecurityDescriptorDacl(psd, &mut dacl_present, &mut dacl, &mut defaulted)
            .map_err(|e| io::Error::other(format!("GetSecurityDescriptorDacl 失败：{e}")))?;
    }
    if !dacl_present.as_bool() || dacl.is_null() {
        return Err(io::Error::other("安全描述符缺少有效 DACL"));
    }

    let path_w = to_wide_null(&path.to_string_lossy());
    let rc = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            PSID(std::ptr::null_mut()),
            PSID(std::ptr::null_mut()),
            Some(dacl as *const ACL),
            None,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(to_io_error(rc.0));
    }
    Ok(())
}

/// 创建目录并把目标目录设为私有 DACL；返回前目录内尚未写入任何明文文件。
pub fn ensure_private_dir_all(path: &Path) -> io::Result<()> {
    static ENSURED_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

    if path.exists() {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("目录不是普通目录或是重解析点：{}", path.display()),
            ));
        }
    } else {
        std::fs::create_dir_all(path)?;
    }

    // 目录内容靠 DACL 的 OICI 继承标志自动获得私有权限；同一路径已设过就不必每次重复
    // SetNamedSecurityInfoW（全仓核对无「外部篡改目录 ACL 后靠 ensure 恢复」的测试预期）。
    // 键用规范化路径避免 ./ 或大小写差异绕过缓存；互斥锁中毒用 into_inner 恢复而非 unwrap 级联。
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cache = ENSURED_DIRS.get_or_init(|| Mutex::new(HashSet::new()));
    {
        let set = cache.lock().unwrap_or_else(|e| e.into_inner());
        if set.contains(&key) {
            return Ok(());
        }
    }

    // 锁外执行系统调用，只在成功后才记入集合；失败不缓存，下次调用仍会重试。
    restrict_private_dacl(path)?;
    let mut set = cache.lock().unwrap_or_else(|e| e.into_inner());
    set.insert(key);
    Ok(())
}

#[cfg(test)]
fn read_dacl_sddl(path: &Path) -> io::Result<(u16, String)> {
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
    };
    use windows::Win32::Security::GetSecurityDescriptorControl;

    let path_w = to_wide_null(&path.to_string_lossy());
    let mut psd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
    let rc = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            &mut psd,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(to_io_error(rc.0));
    }
    let _guard = SdGuard(psd);
    let mut control = 0u16;
    let mut rev = 0u32;
    unsafe {
        GetSecurityDescriptorControl(psd, &mut control, &mut rev)
            .map_err(|e| io::Error::other(format!("GetSecurityDescriptorControl 失败：{e}")))?;
    }
    let mut text = PWSTR::null();
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            psd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            None,
        )
        .map_err(|e| io::Error::other(format!("读取 SDDL 失败：{e}")))?;
    }
    let s = unsafe { text.to_string() }
        .map_err(|e| io::Error::other(format!("SDDL UTF-16 解码失败：{e}")))?;
    unsafe {
        let _ = LocalFree(HLOCAL(text.0 as *mut c_void));
    }
    Ok((control, s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::SE_DACL_PROTECTED;

    #[test]
    fn private_dacl_blocks_inherited_groups_and_allows_owner_io() {
        let base = std::env::temp_dir().join(format!(
            "wxlink-acl-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        ensure_private_dir_all(&base).unwrap();

        let user_sid = current_user_sid_string().unwrap();
        let (control, sddl) = read_dacl_sddl(&base).unwrap();
        assert_ne!(
            control & SE_DACL_PROTECTED.0,
            0,
            "DACL 必须关闭继承：{sddl}"
        );
        // Windows 内置本地管理员（RID -500，如 GitHub Actions runneradmin）在 SDDL 中会被缩写为 `LA`。
        let has_current_user = sddl.contains(&user_sid)
            || (user_sid.starts_with("S-1-5-21-")
                && user_sid.ends_with("-500")
                && sddl.contains(";;;LA)"));
        assert!(has_current_user, "DACL 缺少当前用户：{sddl}");
        assert!(sddl.contains("SY"), "DACL 缺少 SYSTEM：{sddl}");
        for broad in [";;;WD)", ";;;BU)", ";;;AU)", "S-1-1-0", "S-1-5-32-545"] {
            assert!(
                !sddl.contains(broad),
                "DACL 仍包含宽权限主体 {broad}：{sddl}"
            );
        }

        let child_dir = base.join("snap");
        ensure_private_dir_all(&child_dir).unwrap();
        let file = child_dir.join("plain.db");
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file)
                .unwrap();
            std::io::Write::write_all(&mut f, b"sqlite-test").unwrap();
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"sqlite-test");
        let (_, child_sddl) = read_dacl_sddl(&file).unwrap();
        for broad in [";;;WD)", ";;;BU)", ";;;AU)", "S-1-1-0", "S-1-5-32-545"] {
            assert!(
                !child_sddl.contains(broad),
                "子文件仍含宽权限 ACE：{child_sddl}"
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// SD 字节缓存生效后：同目录重复 ensure 幂等返回，且每个新建文件仍逐个写入私有 DACL。
    #[test]
    fn cached_sd_still_applies_private_dacl_to_each_new_file() {
        let base = std::env::temp_dir().join(format!(
            "wxlink-acl-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        ensure_private_dir_all(&base).unwrap();
        // 第二次命中目录缓存，仍应幂等成功
        ensure_private_dir_all(&base).unwrap();

        for name in ["a.tmp", "b.tmp"] {
            let file = base.join(name);
            std::fs::write(&file, b"x").unwrap();
            restrict_private_dacl(&file).unwrap();
            let (control, sddl) = read_dacl_sddl(&file).unwrap();
            assert_ne!(
                control & SE_DACL_PROTECTED.0,
                0,
                "{name} DACL 未关继承：{sddl}"
            );
            for broad in [";;;WD)", ";;;BU)", ";;;AU)", "S-1-1-0", "S-1-5-32-545"] {
                assert!(!sddl.contains(broad), "{name} 含宽权限 ACE {broad}：{sddl}");
            }
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
