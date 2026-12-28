//! Workspace 共用的 Windows PE `VERSIONINFO`（及可选 `.ico` 图标）资源嵌入辅助。
//!
//! 只调用系统 Windows SDK 自带的 `rc.exe`（`build.bat` 的 `vcvars64` 环境或标准 Kits 目录），
//! 无需额外第三方 `build-dependencies`，离线即可工作。

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WinResTarget<'a> {
    pub bin_name: &'a str,
    pub original_filename: &'a str,
    pub description: &'a str,
    pub is_dll: bool,
}

// 各 crate 的 build.rs 按需要选择 embed_targets 或 embed_targets_with_icon 入口。
#[allow(dead_code)]
pub fn embed_targets(targets: &[WinResTarget<'_>]) {
    embed_targets_with_icon(targets, None);
}

/// 同 `embed_targets`，额外把 `icon_ico_path` 以资源 ID `1` 编译进非 DLL 目标。
///
/// 只写 VERSIONINFO 不写 `ICON` 资源时，Windows Explorer / 固定到任务栏 / 资源管理器取 exe 图标
/// 只能回退到系统默认白框程序图标，必须靠 `1 ICON "..."` 生成 `RT_GROUP_ICON`（ID=1）。
#[allow(dead_code)]
pub fn embed_targets_with_icon(targets: &[WinResTarget<'_>], icon_ico_path: Option<&Path>) {
    println!("cargo:rerun-if-changed=../winres_helper.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // 发布构建可复现：/Brepro 让 PE 时间戳变成内容哈希；/DEBUG:NONE 去掉每次随机的
    // CodeView RSDS GUID 和绝对 PDB 路径。发布 profile 本来就 strip=true，去掉调试目录
    // 不会丢可用信息，反而让两次干净构建的 8 个产物字节一致。调试构建保留 PDB 方便排查。
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        println!("cargo:rustc-link-arg=/Brepro");
        println!("cargo:rustc-link-arg=/DEBUG:NONE");
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=未找到 rc.exe，跳过嵌入 Windows VERSIONINFO 资源");
        return;
    };

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let version_str = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let (maj, min, pat) = parse_ver_tuple(&version_str);

    for t in targets {
        let rc_path = out_dir.join(format!("{}_ver.rc", t.bin_name));
        let res_path = out_dir.join(format!("{}_ver.res", t.bin_name));
        let file_type = if t.is_dll { "0x2L" } else { "0x1L" };
        let icon_stmt = icon_ico_path
            .filter(|_| !t.is_dll)
            .map(|p| format!("1 ICON \"{}\"\r\n", escape_rc_str(&p.to_string_lossy())))
            .unwrap_or_default();

        let rc_body = format!(
            "#pragma code_page(65001)\r\n\
             {icon_stmt}\
             1 VERSIONINFO\r\n\
             FILEVERSION {maj},{min},{pat},0\r\n\
             PRODUCTVERSION {maj},{min},{pat},0\r\n\
             FILEFLAGSMASK 0x3fL\r\n\
             FILEFLAGS 0x0L\r\n\
             FILEOS 0x40004L\r\n\
             FILETYPE {file_type}\r\n\
             FILESUBTYPE 0x0L\r\n\
             BEGIN\r\n\
                 BLOCK \"StringFileInfo\"\r\n\
                 BEGIN\r\n\
                     BLOCK \"040904b0\"\r\n\
                     BEGIN\r\n\
                         VALUE \"CompanyName\", \"wxlink contributors\\0\"\r\n\
                         VALUE \"FileDescription\", \"{desc}\\0\"\r\n\
                         VALUE \"FileVersion\", \"{version_str}\\0\"\r\n\
                         VALUE \"InternalName\", \"{orig}\\0\"\r\n\
                         VALUE \"LegalCopyright\", \"MIT License\\0\"\r\n\
                         VALUE \"OriginalFilename\", \"{orig}\\0\"\r\n\
                         VALUE \"ProductName\", \"wxlink\\0\"\r\n\
                         VALUE \"ProductVersion\", \"{version_str}\\0\"\r\n\
                     END\r\n\
                 END\r\n\
                 BLOCK \"VarFileInfo\"\r\n\
                 BEGIN\r\n\
                     VALUE \"Translation\", 0x0409, 1200\r\n\
                 END\r\n\
             END\r\n",
            desc = escape_rc_str(t.description),
            orig = escape_rc_str(t.original_filename),
        );

        std::fs::write(&rc_path, rc_body.as_bytes()).expect("写入 version.rc 失败");

        let out = Command::new(&rc_exe)
            .args(["/nologo", "/c65001", "/fo"])
            .arg(&res_path)
            .arg(&rc_path)
            .output()
            .expect("执行 rc.exe 失败");

        if !out.status.success() {
            panic!(
                "rc.exe 编译 {} 失败 (code {:?}):\nstdout: {}\nstderr: {}",
                rc_path.display(),
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }

        if t.is_dll {
            println!("cargo:rustc-link-arg-cdylib={}", res_path.display());
        } else {
            println!(
                "cargo:rustc-link-arg-bin={}={}",
                t.bin_name,
                res_path.display()
            );
        }
    }
}

/// 为注入用 DLL 嵌入中性完整 VERSIONINFO（保留全部 8 个标准字符串字段的完整元数据画像，
/// 延续历史上「有完整 VERSIONINFO 降低行为误报」的对策，但字段值不含品牌名与宿主描述；
/// CompanyName 写诚实的 "Local Build"，不伪造微软/腾讯等厂商；保留 release `/Brepro` `/DEBUG:NONE`）。
#[allow(dead_code)]
pub fn embed_neutral_dll_version_info(bin_name: &str) {
    println!("cargo:rerun-if-changed=../winres_helper.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        println!("cargo:rustc-link-arg=/Brepro");
        println!("cargo:rustc-link-arg=/DEBUG:NONE");
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=未找到 rc.exe，跳过嵌入中性 VERSIONINFO 资源");
        return;
    };

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let version_str = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let (maj, min, pat) = parse_ver_tuple(&version_str);

    let rc_path = out_dir.join(format!("{}_ver.rc", bin_name));
    let res_path = out_dir.join(format!("{}_ver.res", bin_name));
    let rc_body = format!(
        "#pragma code_page(65001)\r\n\
         1 VERSIONINFO\r\n\
         FILEVERSION {maj},{min},{pat},0\r\n\
         PRODUCTVERSION {maj},{min},{pat},0\r\n\
         FILEFLAGSMASK 0x3fL\r\n\
         FILEFLAGS 0x0L\r\n\
         FILEOS 0x40004L\r\n\
         FILETYPE 0x2L\r\n\
         FILESUBTYPE 0x0L\r\n\
         BEGIN\r\n\
             BLOCK \"StringFileInfo\"\r\n\
             BEGIN\r\n\
                 BLOCK \"040904b0\"\r\n\
                 BEGIN\r\n\
                     VALUE \"CompanyName\", \"Local Build\\0\"\r\n\
                     VALUE \"FileDescription\", \"Runtime Support Library\\0\"\r\n\
                     VALUE \"FileVersion\", \"{version_str}\\0\"\r\n\
                     VALUE \"InternalName\", \"auxcore_rt.dll\\0\"\r\n\
                     VALUE \"LegalCopyright\", \"MIT License\\0\"\r\n\
                     VALUE \"OriginalFilename\", \"auxcore_rt.dll\\0\"\r\n\
                     VALUE \"ProductName\", \"Runtime Support Library\\0\"\r\n\
                     VALUE \"ProductVersion\", \"{version_str}\\0\"\r\n\
                 END\r\n\
             END\r\n\
             BLOCK \"VarFileInfo\"\r\n\
             BEGIN\r\n\
                 VALUE \"Translation\", 0x0409, 1200\r\n\
             END\r\n\
         END\r\n"
    );

    std::fs::write(&rc_path, rc_body.as_bytes()).expect("写入 neutral version.rc 失败");
    let out = Command::new(&rc_exe)
        .args(["/nologo", "/c65001", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .expect("执行 rc.exe 失败");
    if !out.status.success() {
        panic!(
            "rc.exe 编译 {} 失败 (code {:?}):\nstdout: {}\nstderr: {}",
            rc_path.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
    println!("cargo:rustc-link-arg-cdylib={}", res_path.display());
}

fn escape_rc_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_ver_tuple(ver: &str) -> (u16, u16, u16) {
    let clean = ver.split(['-', '+']).next().unwrap_or(ver);
    let mut parts = clean.split('.').filter_map(|p| p.parse::<u16>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(0),
    )
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let arch = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86") {
        "x86"
    } else {
        "x64"
    };

    for root_env in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(base) = std::env::var_os(root_env) else {
            continue;
        };
        for kit in ["10", "11"] {
            let bin_root = PathBuf::from(&base)
                .join("Windows Kits")
                .join(kit)
                .join("bin");
            let Ok(rd) = std::fs::read_dir(&bin_root) else {
                continue;
            };
            let mut vers: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join(arch).join("rc.exe"))
                .filter(|p| Path::is_file(p))
                .collect();
            vers.sort();
            if let Some(best) = vers.pop() {
                return Some(best);
            }
        }
    }

    None
}
