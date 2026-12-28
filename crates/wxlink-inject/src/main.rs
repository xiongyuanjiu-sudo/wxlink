//! inject.exe —— 向已运行的微信进程注入只读探针 DLL。
//!
//! 用法: `inject.exe <pid> <dll-full-path> [--force] [--reflective]`
//!
//! 默认走 `CreateRemoteThread + LoadLibraryW`；加 `--reflective` 时改走
//! [`reflective`] 模块的手工映射加载（不经过加载器、不留模块记录）。
//!
//! 安全约束：只做注入映射；不写目标进程已有代码、不 hook、不改内存数据。
//!
//! # 为什么单独一个可执行文件而不是放进宿主进程
//!
//! 宿主是命名管道客户端，注入要打开微信进程句柄并建远程线程；
//! 单独进程失败时宿主还能拿到退出码和输出（宿主按 `[inject] OK ` 字面量判断成功），
//! 也方便手工复现。本文件是原 `wechat-hook-re/work/04-inject-v2/inject.cpp`
//! 的 Rust 重写，命令行契约、退出码与输出格式保持一致。
//!
//! # 输出协议（宿主 wechat.rs::inject 依赖）
//!
//! - 成功行必须以 `[inject] OK ` 开头（宿主按字节匹配该前缀）
//! - 失败行带 `exitCode=<n>`，宿主用它判断是否清理 staged DLL
//! - 输出统一 UTF-8（Rust println! 天然是 UTF-8，不再走 C++ 的控制台宽字符模式）

#[cfg(windows)]
mod reflective;

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;

    use windows::core::{s, w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, HMODULE, STILL_ACTIVE, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesW, GetFullPathNameW, INVALID_FILE_ATTRIBUTES,
    };
    use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Memory::{
        VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };
    use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleBaseNameW};
    use windows::Win32::System::Threading::{
        CreateRemoteThread, GetCurrentProcess, GetExitCodeThread, OpenProcess, OpenProcessToken,
        QueryFullProcessImageNameW, WaitForSingleObject, LPTHREAD_START_ROUTINE,
        PROCESS_CREATE_THREAD, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION,
        PROCESS_VM_READ, PROCESS_VM_WRITE,
    };

    fn to_wide(s: &OsString) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn wide_lossy(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// 启用 `SeDebugPrivilege`（失败不影响后续，`OpenProcess` 会给出真实错误）。
    fn enable_privilege(name: PCWSTR) -> bool {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .is_err()
            {
                return false;
            }
            let mut luid = windows::Win32::Foundation::LUID::default();
            if LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid).is_err() {
                let _ = CloseHandle(token);
                return false;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let ok = AdjustTokenPrivileges(
                token,
                false,
                Some(&tp),
                std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                None,
                None,
            )
            .is_ok();
            // AdjustTokenPrivileges 即使没拿到权限也会返回成功，必须再看 GetLastError
            let err = GetLastError();
            let _ = CloseHandle(token);
            ok && err == ERROR_SUCCESS
        }
    }

    /// 在目标进程里枚举模块，按文件名（不区分大小写）找 DLL 的实际基址。
    ///
    /// # 为什么不能直接用 CreateRemoteThread 的退出码
    ///
    /// `LoadLibraryW` 返回 HMODULE（64 位），但线程退出码是 32 位 DWORD，
    /// 高位会被截断成 0x103 之类的假值。
    fn find_module_base(proc: HANDLE, dll_full: &[u16]) -> usize {
        let leaf = dll_full
            .iter()
            .rposition(|&c| c == b'\\' as u16)
            .map(|i| &dll_full[i + 1..])
            .unwrap_or(dll_full)
            .to_vec();
        let leaf = wide_lossy(&leaf);

        unsafe {
            let mut mods = [HMODULE::default(); 1024];
            let mut need = 0u32;
            if EnumProcessModules(
                proc,
                mods.as_mut_ptr(),
                (mods.len() * std::mem::size_of::<HMODULE>()) as u32,
                &mut need,
            )
            .is_err()
            {
                return 0;
            }
            let cnt = (need as usize / std::mem::size_of::<HMODULE>()).min(mods.len());
            for m in mods.iter().take(cnt) {
                let mut name = [0u16; 260];
                let n = GetModuleBaseNameW(proc, *m, &mut name);
                if n > 0 {
                    let nm = String::from_utf16_lossy(&name[..n as usize]);
                    if nm.eq_ignore_ascii_case(&leaf) {
                        return m.0 as usize;
                    }
                }
            }
        }
        0
    }

    pub fn run() -> i32 {
        let args: Vec<OsString> = std::env::args_os().collect();
        // 选项可以出现在 pid/dll 后面任意位置（宿主以后可能按需追加）
        let force = args.iter().skip(1).any(|a| a == "--force");
        let reflective = args.iter().skip(1).any(|a| a == "--reflective");
        let positional: Vec<&OsString> = args
            .iter()
            .skip(1)
            .filter(|a| !a.to_string_lossy().starts_with("--"))
            .collect();
        if positional.len() < 2 {
            println!("用法: inject.exe <pid> <dll-full-path> [--force] [--reflective]");
            return 2;
        }
        let pid: u32 = match positional[0].to_string_lossy().parse() {
            Ok(v) => v,
            Err(_) => {
                println!("用法: inject.exe <pid> <dll-full-path> [--force] [--reflective]");
                return 2;
            }
        };
        let dll_arg = positional[1];

        // 取绝对路径：目标进程的当前目录与这里不同，必须给全路径
        let dll_w = to_wide(dll_arg);
        let mut full_buf = vec![0u16; 32768];
        let n = unsafe { GetFullPathNameW(PCWSTR(dll_w.as_ptr()), Some(&mut full_buf), None) };
        if n == 0 || n as usize >= full_buf.len() {
            println!("GetFullPathName 失败或路径过长 (n={n})");
            return 3;
        }
        let full: Vec<u16> = full_buf[..n as usize]
            .iter()
            .copied()
            .chain(std::iter::once(0))
            .collect();

        if unsafe { GetFileAttributesW(PCWSTR(full.as_ptr())) } == INVALID_FILE_ATTRIBUTES {
            println!("[inject] DLL 不存在: {}", wide_lossy(&full));
            return 4;
        }
        println!(
            "[inject] pid={} dll={} force={} reflective={}",
            pid,
            wide_lossy(&full),
            if force { 1 } else { 0 },
            if reflective { 1 } else { 0 }
        );

        enable_privilege(w!("SeDebugPrivilege"));

        let hproc = match unsafe {
            OpenProcess(
                PROCESS_CREATE_THREAD
                    | PROCESS_QUERY_INFORMATION
                    | PROCESS_VM_OPERATION
                    | PROCESS_VM_WRITE
                    | PROCESS_VM_READ,
                false,
                pid,
            )
        } {
            Ok(h) => h,
            Err(_) => {
                println!("[inject] OpenProcess 失败 GLE={}", unsafe {
                    GetLastError().0
                });
                return 5;
            }
        };

        // 进程信息（只读，用于日志与安全检查）
        {
            let mut img = [0u16; 1024];
            let mut sz = img.len() as u32;
            if unsafe {
                QueryFullProcessImageNameW(
                    hproc,
                    PROCESS_NAME_WIN32,
                    PWSTR(img.as_mut_ptr()),
                    &mut sz,
                )
            }
            .is_ok()
            {
                println!("[inject] 目标映像: {}", wide_lossy(&img[..sz as usize]));
            }
        }

        if reflective {
            let dll_path = std::path::PathBuf::from(wide_lossy(&full));
            let r = crate::reflective::reflective_inject(hproc, &dll_path);
            unsafe {
                let _ = CloseHandle(hproc);
            }
            match r {
                Ok(base) => {
                    println!("[inject] OK 反射注入成功，镜像基址=0x{base:X}");
                    return 0;
                }
                Err(e) => {
                    // 带 `(exitCode=0)` 让宿主按既有规则清理 staged 副本
                    println!("[inject] FAIL 反射注入失败: {e} (exitCode=0)");
                    return 9;
                }
            }
        }

        let bytes = full.len() * std::mem::size_of::<u16>();
        let remote =
            unsafe { VirtualAllocEx(hproc, None, bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if remote.is_null() {
            println!("[inject] VirtualAllocEx 失败 GLE={}", unsafe {
                GetLastError().0
            });
            unsafe {
                let _ = CloseHandle(hproc);
            }
            return 6;
        }

        if let Err(e) =
            unsafe { WriteProcessMemory(hproc, remote, full.as_ptr().cast(), bytes, None) }
        {
            println!("[inject] WriteProcessMemory 失败 GLE={}", e.code().0);
            unsafe {
                let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
                let _ = CloseHandle(hproc);
            }
            return 7;
        }

        // 取本进程 kernel32!LoadLibraryW 地址（同一系统内 k32 基址在各进程一致，ASLR 共享）
        let load_library_w = unsafe {
            let k32 = match GetModuleHandleW(w!("kernel32.dll")) {
                Ok(h) => h,
                Err(_) => {
                    println!("[inject] GetModuleHandleW(kernel32) 失败");
                    let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
                    let _ = CloseHandle(hproc);
                    return 8;
                }
            };
            GetProcAddress(k32, s!("LoadLibraryW"))
        };
        let Some(start) = load_library_w else {
            println!("[inject] GetProcAddress(LoadLibraryW) 失败");
            unsafe {
                let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
                let _ = CloseHandle(hproc);
            }
            return 8;
        };
        println!(
            "[inject] LoadLibraryW={:p}，准备 CreateRemoteThread",
            start as *const ()
        );

        let th = match unsafe {
            CreateRemoteThread(
                hproc,
                None,
                0,
                std::mem::transmute::<unsafe extern "system" fn() -> isize, LPTHREAD_START_ROUTINE>(
                    start,
                ),
                Some(remote),
                0,
                None,
            )
        } {
            Ok(h) => h,
            Err(_) => {
                println!("[inject] CreateRemoteThread 失败 GLE={}", unsafe {
                    GetLastError().0
                });
                unsafe {
                    let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
                    let _ = CloseHandle(hproc);
                }
                return 8;
            }
        };

        // 内层 15s 小于宿主 wechat.rs 外层 20s：超时也由本注入器自行走到清理/关句柄退出，
        // 避免宿主先超时 TerminateProcess 强杀本进程。远端线程未确认退出仍绝不释放缓冲（防 UAF）。
        let wr = unsafe { WaitForSingleObject(th, 15_000) };
        let mut exit_code = 0u32;
        unsafe {
            let _ = GetExitCodeThread(th, &mut exit_code);
            let _ = CloseHandle(th);
        }
        if wr != WAIT_OBJECT_0 {
            // 超时/失败时远程线程 LoadLibraryW 可能仍在读取 remote 路径缓冲，
            // 绝不能调用 VirtualFreeEx 释放它，也不能把 STILL_ACTIVE(259) 误判为成功。
            println!(
                "[inject] FAIL 等待远程线程超时/失败 wr={} exitCode={} (保留远端参数缓冲以防 UAF)",
                wr.0, exit_code
            );
            unsafe {
                let _ = CloseHandle(hproc);
            }
            return 9;
        }

        let real_base = find_module_base(hproc, &full);

        if real_base != 0 {
            println!(
                "[inject] OK 注入成功，DLL 实际基址=0x{:X} (exitCode={})",
                real_base, exit_code
            );
        } else if exit_code != 0 && exit_code != STILL_ACTIVE.0 as u32 {
            println!(
                "[inject] OK 注入成功（LoadLibraryW 返回非零且模块已快速自卸载 exitCode={}）",
                exit_code
            );
        } else {
            println!(
                "[inject] FAIL 未在目标进程找到该模块 (exitCode={})",
                exit_code
            );
        }

        unsafe {
            let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(hproc);
        }
        if real_base != 0 || (exit_code != 0 && exit_code != STILL_ACTIVE.0 as u32) {
            0
        } else {
            9
        }
    }
}

fn main() {
    wxlink_ipc::crash::install_panic_hook("inject");
    #[cfg(windows)]
    {
        std::process::exit(win::run());
    }
    #[cfg(not(windows))]
    {
        eprintln!("inject.exe 仅支持 Windows");
        std::process::exit(2);
    }
}
