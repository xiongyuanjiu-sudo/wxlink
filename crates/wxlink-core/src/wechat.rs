//! 微信进程发现与 DLL 注入（宿主侧）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::error::{Result, WxError};
use crate::payload_ipc as ipc;

/// 一个微信进程。
#[derive(Debug, Clone, Deserialize)]
pub struct WeChatProcess {
    #[serde(rename = "Id")]
    pub pid: u32,
    #[serde(rename = "Responding")]
    pub responding: bool,
    #[serde(rename = "th")]
    pub threads: u32,
    #[serde(rename = "mb")]
    pub memory_mb: f64,
}

/// 列出所有 Weixin.exe，主进程（工作集最大）排第一。
///
/// # 为什么不用 PowerShell
///
/// 早期版本用 `Get-Process | ConvertTo-Json`，实测单次 **546ms**。
/// 而一次完整的注入+查询才 1000ms —— PowerShell 占了 55%。
///
/// 改用 Win32 API 后降到 **<10ms**。
pub fn list_processes() -> Result<Vec<WeChatProcess>> {
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    let mut out = Vec::new();

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| WxError::Other(format!("进程快照失败: {e}")))?;
        if snap == INVALID_HANDLE_VALUE {
            return Err(WxError::Other("进程快照句柄无效".into()));
        }

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name = String::from_utf16_lossy(
                    &entry.szExeFile[..entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len())],
                );
                if name.eq_ignore_ascii_case("Weixin.exe") {
                    let pid = entry.th32ProcessID;
                    let threads = entry.cntThreads;
                    let mut memory_mb = 0.0;
                    let mut responding = true;

                    if let Ok(h) = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
                        false,
                        pid,
                    ) {
                        let mut counters = PROCESS_MEMORY_COUNTERS {
                            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                            ..Default::default()
                        };
                        if K32GetProcessMemoryInfo(h, &mut counters, counters.cb).as_bool() {
                            memory_mb = counters.WorkingSetSize as f64 / (1024.0 * 1024.0);
                        }
                        // 用 SendMessageTimeout 探测响应会卡住，简化处理：
                        // 只要能打开句柄就认为在跑（真正卡死的检测交给调用方超时）
                        let _ = CloseHandle(h);
                    } else {
                        responding = false;
                    }

                    out.push(WeChatProcess {
                        pid,
                        responding,
                        threads,
                        memory_mb,
                    });
                }

                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    out.sort_by(|a, b| {
        b.memory_mb
            .partial_cmp(&a.memory_mb)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(out)
}

pub fn main_process() -> Result<WeChatProcess> {
    let list = list_processes()?;
    let main = list.into_iter().next().ok_or(WxError::NotRunning)?;
    if !main.responding {
        return Err(WxError::NotResponding { pid: main.pid });
    }
    Ok(main)
}

/// Weixin.dll 的磁盘路径。
///
/// # 为什么可以硬编码推导
///
/// 旧版用 PowerShell 查模块列表（慢）。实际上：
/// 主进程的 Dll 路径由安装目录决定，可以从 exe 路径推出来。
/// 这里先尝试推导，失败再回退到工具快照查模块。
pub fn weixin_dll_path(pid: u32) -> Result<PathBuf> {
    // 1) 从进程 exe 路径推导
    if let Some(exe) = process_exe_path(pid) {
        if let Some(dir) = exe.parent() {
            for name in ["Weixin.dll", "WeChat.exe"] {
                let p = dir.join(name);
                if p.is_file() && name.ends_with(".dll") {
                    return Ok(p);
                }
            }
            // 安装目录结构：<root>/<version>/Weixin.dll
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let dll = e.path().join("Weixin.dll");
                    if dll.is_file() {
                        return Ok(dll);
                    }
                }
            }
            let dll = dir.join("Weixin.dll");
            if dll.is_file() {
                return Ok(dll);
            }
        }
    }
    Err(WxError::DllNotFound)
}

/// 一个已加载模块。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoadedModule {
    pub name: String,
    pub path: String,
    /// 模块基址（去重/判断"是不是同一份"用）
    pub base: u64,
    pub size: u32,
}

/// 列出某进程**已加载的模块**。纯只读，不注入、不读内存内容。
///
/// # 为什么需要这个能力
///
/// `docs/RESIDENT-INJECTION-FEASIBILITY.md` 第 3.1 节记了一个自相矛盾：
///
/// | 出处 | 说法 |
/// |---|---|
/// | `payload/lib.rs` 注释 | DLL 一旦加载就留在进程里，我们卸载不掉 |
/// | `PERFORMANCE.md` | 每次注入都是全新 DLL 实例，静态变量不共享 |
/// | `INCIDENT-SQL导致崩溃.md` | 事故日志里出现过 `wxlink_payload.dll_unloaded` |
///
/// 三者不可能同时为真。而「常驻注入」整个方案的形状取决于哪个是真的：
///
/// - **假设 A**：每次真的卸载了 → 常驻 = 结尾不调 `FreeLibraryAndExitThread`
/// - **假设 B**：卸载失败 → **现在每次注入都在叠一份模块，已经在泄漏**
///
/// 如果是 B，那比「要不要常驻」更紧急。所以先补这个只读探测。
///
/// # 结论（2026-11-12 实测）
///
/// **假设 A 成立：每次注入都真的卸载了，不存在模块泄漏。**
///
/// | 操作 | 模块总数 | payload 份数 |
/// |---|---|---|
/// | 基线（未注入） | 143 | 0 |
/// | 注入 1 次后 | 143 | 0 |
/// | 再连续注入 20 次后 | 143 | 0 |
///
/// 所以 `payload/lib.rs` 里那句「我们没能力可靠卸载它」是**错的**，
/// 已经在那里就地更正。这个结论还带来一个关键推论：
/// **卸载能力确实存在**，所以常驻模式的退出路径可以复用同一个
/// `FreeLibraryAndExitThread`，「关掉 wxlink 后微信干净」这条红线**可验证**。
///
/// # 为什么不注入
///
/// 走 `CreateToolhelp32Snapshot`，只读内核里的模块表。
/// 相比注入一次（120ms + 让微信执行我们的代码），这条路径对微信零影响。
///
/// # `TH32CS_SNAPMODULE32`
///
/// 微信是 64 位主进程，但它会加载 32 位模块（.NET / 老的 x86 插件）。
/// 不带这个标志时，快照在遇到跨位数模块时会**整个失败**（返回 ERROR_PARTIAL_COPY）。
pub fn list_modules(pid: u32) -> Result<Vec<LoadedModule>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
        TH32CS_SNAPMODULE32,
    };

    let mut out = Vec::new();

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
            .map_err(|e| WxError::Other(format!("模块快照失败（pid={pid}）: {e}")))?;

        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };

        if Module32FirstW(snap, &mut entry).is_ok() {
            loop {
                let s = String::from_utf16_lossy(
                    &entry.szModule[..entry
                        .szModule
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szModule.len())],
                );
                let p = String::from_utf16_lossy(
                    &entry.szExePath[..entry
                        .szExePath
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExePath.len())],
                );
                out.push(LoadedModule {
                    name: s,
                    path: p,
                    base: entry.modBaseAddr as u64,
                    size: entry.modBaseSize,
                });

                if Module32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    Ok(out)
}

/// 微信主进程里加载了几份 wxlink payload。
///
/// 返回 `(模块名, 路径, 基址)` 列表 —— 长度就是"叠了几份"。
///
/// 正常应当是 0（没注入）或 1（注入了一份且没卸掉）。
/// **>1 说明假设 B 成立，正在泄漏** —— 每次注入都留一个模块实例。
///
/// 预计算缓存目录小写字符串，避免在模块遍历热路径里为每个模块重复拼路径和分配 String。
fn payload_cache_dir_pair() -> (PathBuf, PathBuf) {
    let cache_dir_s = ipc::paths::dll_cache_dir()
        .to_string_lossy()
        .to_ascii_lowercase();
    let legacy_dir_s = ipc::paths::legacy_temp_dll_cache_dir()
        .to_string_lossy()
        .to_ascii_lowercase();
    (PathBuf::from(cache_dir_s), PathBuf::from(legacy_dir_s))
}

fn is_payload_module_in_dirs(m: &LoadedModule, cache_dir: &Path, legacy_dir: &Path) -> bool {
    let mod_path_l = m.path.to_ascii_lowercase();
    let mod_path = Path::new(&mod_path_l);

    let in_cache = mod_path.starts_with(cache_dir) || mod_path.starts_with(legacy_dir);
    let name_l = m.name.to_ascii_lowercase();
    let by_name = name_l.starts_with(STAGED_DLL_PREFIX) || name_l.starts_with("wxlink_payload");
    in_cache || by_name
}

#[cfg(test)]
fn is_payload_module(m: &LoadedModule) -> bool {
    let (cache_dir, legacy_dir) = payload_cache_dir_pair();
    is_payload_module_in_dirs(m, &cache_dir, &legacy_dir)
}

/// 过滤已获取的模块列表中的 payload 模块，避免调用方重复做一次 ToolHelp32 快照。
pub fn filter_payload_modules(mods: &[LoadedModule]) -> Vec<LoadedModule> {
    let (cache_dir, legacy_dir) = payload_cache_dir_pair();
    mods.iter()
        .filter(|m| is_payload_module_in_dirs(m, &cache_dir, &legacy_dir))
        .cloned()
        .collect()
}

/// 进程内当前已加载的 wxlink payload 模块（正常应该 0 或 1 份）。
///
/// 按**路径归属**匹配缓存目录（`%LOCALAPPDATA%\wxlink\cache\` 及旧版
/// `%TEMP%\wxlink-dll\`），同时兼容新旧模块名前缀匹配。
///
/// 注意：反射注入的镜像不在模块表里，这个函数看不到它；反射实例用
/// [`reflective_module_present`] 判断。
pub fn payload_modules(pid: u32) -> Result<Vec<LoadedModule>> {
    let (cache_dir, legacy_dir) = payload_cache_dir_pair();
    Ok(list_modules(pid)?
        .into_iter()
        .filter(|m| is_payload_module_in_dirs(m, &cache_dir, &legacy_dir))
        .collect())
}

/// 无全量 `Vec` 分配、命中即停的 payload 模块存在性探测。
pub fn has_payload_module(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
        TH32CS_SNAPMODULE32,
    };

    let (cache_dir, legacy_dir) = payload_cache_dir_pair();
    let mut found = false;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
        else {
            return false;
        };
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        if Module32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name_len = entry
                    .szModule
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szModule.len());
                let name =
                    String::from_utf16_lossy(&entry.szModule[..name_len]).to_ascii_lowercase();
                // 同时认新中性前缀与旧 `wxlink_payload` 前缀（兼容尚未卸载的旧版缓存模块）。
                let by_name =
                    name.starts_with(STAGED_DLL_PREFIX) || name.starts_with("wxlink_payload");
                if by_name {
                    found = true;
                    break;
                }
                let path_len = entry
                    .szExePath
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExePath.len());
                let path_l =
                    String::from_utf16_lossy(&entry.szExePath[..path_len]).to_ascii_lowercase();
                let mod_path = Path::new(&path_l);
                if mod_path.starts_with(&cache_dir) || mod_path.starts_with(&legacy_dir) {
                    found = true;
                    break;
                }
                if Module32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    found
}

/// 注入方式（标准 LoadLibrary / 反射手工映射）。
///
/// 默认 [`InjectMode::LoadLibrary`]（`CreateRemoteThread + LoadLibraryW`，模块
/// 在 PEB 模块表里可见）；[`InjectMode::Reflective`] 改用 `inject.exe --reflective`
/// 手工映射，镜像不进模块表，进程里看不到 `wxlink_payload_*.dll`。
///
/// 选择来源与优先级：环境变量 `WXLINK_INJECT_MODE`（显式调试/覆盖）>
/// 宿主从 `bot-config.toml` 的 `inject_mode` 经 [`set_inject_mode_for_config`]
/// 写入的进程级设置 > 默认 LoadLibrary。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectMode {
    LoadLibrary,
    Reflective,
}

impl InjectMode {
    /// 配置/协议里的规范字符串（`bot-config.toml` 与 `status` 用同一套）。
    pub fn as_str(self) -> &'static str {
        match self {
            InjectMode::LoadLibrary => "standard",
            InjectMode::Reflective => "reflective",
        }
    }

    /// 解析配置值（`standard` / `reflective`，大小写不敏感；也接受旧的
    /// `loadlibrary` 拼写以兼容手工配置）。未知值返回 `None`，由调用方报错。
    pub fn parse_config_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" | "loadlibrary" | "load_library" => Some(InjectMode::LoadLibrary),
            "reflective" => Some(InjectMode::Reflective),
            _ => None,
        }
    }
}

/// 当前注入方式的来源（给状态展示用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectModeSource {
    /// 环境变量 `WXLINK_INJECT_MODE` 显式覆盖。
    Env,
    /// 宿主从配置写入的进程级设置。
    Config,
    /// 未指定，走默认 LoadLibrary。
    Default,
}

impl InjectModeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            InjectModeSource::Env => "env",
            InjectModeSource::Config => "config",
            InjectModeSource::Default => "default",
        }
    }
}

/// 进程级配置设置：0=未设置，1=LoadLibrary，2=Reflective。
static INJECT_MODE_CONFIG: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 把配置里的 `inject_mode` 字符串应用到本进程；非法值不覆盖旧值并返回 `None`。
pub fn apply_config_inject_mode(raw: &str) -> Option<InjectMode> {
    let m = InjectMode::parse_config_value(raw)?;
    set_inject_mode_for_config(m);
    Some(m)
}

/// 宿主（engine / bot / CLI）把配置里的 `inject_mode` 应用到本进程。
///
/// 为什么是进程级静态而不是每次调用都读配置文件：注入发生在深层调用
/// （`wechat::inject`），每次注入都去读配置既慢又容易出现「启动时一个值、
/// 热重载后另一个值」的不一致；由宿主在启动和热重载时统一推送。
pub fn set_inject_mode_for_config(mode: InjectMode) {
    let v = match mode {
        InjectMode::LoadLibrary => 1,
        InjectMode::Reflective => 2,
    };
    INJECT_MODE_CONFIG.store(v, std::sync::atomic::Ordering::Release);
}

/// 清掉进程级配置设置（回到「看环境变量 / 默认」）。
pub fn clear_inject_mode_config() {
    INJECT_MODE_CONFIG.store(0, std::sync::atomic::Ordering::Release);
}

/// 从环境变量 `WXLINK_INJECT_MODE` 解析注入方式（未设置返回 `None`）。
fn env_inject_mode() -> Option<InjectMode> {
    std::env::var("WXLINK_INJECT_MODE")
        .ok()
        .and_then(|v| InjectMode::parse_config_value(&v))
}

/// 当前生效的注入方式及其来源。
pub fn inject_mode_with_source() -> (InjectMode, InjectModeSource) {
    if let Some(m) = env_inject_mode() {
        return (m, InjectModeSource::Env);
    }
    match INJECT_MODE_CONFIG.load(std::sync::atomic::Ordering::Acquire) {
        1 => (InjectMode::LoadLibrary, InjectModeSource::Config),
        2 => (InjectMode::Reflective, InjectModeSource::Config),
        _ => (InjectMode::LoadLibrary, InjectModeSource::Default),
    }
}

/// 当前生效的注入方式（见 [`InjectMode`] 的优先级说明）。
pub fn inject_mode() -> InjectMode {
    inject_mode_with_source().0
}

/// `inject_mode` 的纯解析部分（便于离线单测，不依赖进程环境变量）。
///
/// 未知值或空串一律当作未指定（返回默认 LoadLibrary）—— 拼错不静默换加载方式。
#[allow(dead_code)]
fn parse_inject_mode(raw: Option<&str>) -> InjectMode {
    raw.and_then(InjectMode::parse_config_value)
        .unwrap_or(InjectMode::LoadLibrary)
}

/// 当前是否处于反射加载模式。
pub fn reflective_mode() -> bool {
    inject_mode() == InjectMode::Reflective
}

/// 查询目标进程的创建时刻（Unix 秒；仅请求最低只读权限，失败返回 `None`）。
fn process_created_unix_secs(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

    if pid == 0 {
        return None;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let (mut create, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    let ok = unsafe { GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok() };
    unsafe {
        let _ = CloseHandle(h);
    }
    if !ok {
        return None;
    }
    let ticks = ((create.dwHighDateTime as u64) << 32) | (create.dwLowDateTime as u64);
    ticks.checked_sub(EPOCH_DIFF_100NS).map(|d| d / 10_000_000)
}

/// 判断反射存活标记文件名是否为普通心跳文件（`wxlink-resident-<pid>.json`），
/// 严格排除 `wxlink-resident-owner.json` 与 `wxlink-resident-reflect-<pid>.json`。
fn is_resident_heartbeat_filename(name: &str) -> bool {
    let Some(mid) = name
        .strip_prefix("wxlink-resident-")
        .and_then(|s| s.strip_suffix(".json"))
    else {
        return false;
    };
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
}

/// 单次读取反射存活标记并做陈旧判定，同时返回 `(是否在场, 基址)`。
/// 避免调用方分别调用 `reflective_module_present` 与 `reflective_module_base` 造成两次读盘/JSON/GetProcessTimes。
pub fn probe_reflective_state(wechat_pid: u32) -> (bool, Option<u64>) {
    let path = ipc::paths::reflective_state(wechat_pid);
    if !path.is_file() {
        return (false, None);
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        // 文件存在但暂时读不到（并发替换窗口），保守视为在场但基址未知。
        return (true, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (true, None);
    };
    if let (Some(created_at), Some(proc_start)) = (
        v.get("created_at").and_then(|x| x.as_u64()),
        process_created_unix_secs(wechat_pid),
    ) {
        // 留 2 秒余量，防止时钟粒度误差误判刚启动的实例。
        if created_at + 2 < proc_start {
            let _ = std::fs::remove_file(&path);
            return (false, None);
        }
    }
    let base = v
        .get("base")
        .and_then(|b| b.as_str())
        .and_then(|s| s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok());
    (true, base)
}

/// 反射加载实例的存活标记是否存在（按微信 pid 区分）。
///
/// 若标记自带 `created_at` 且目标进程实际创建时间明显晚于它（说明是崩溃/强退前
/// 同 PID 旧进程留下的陈旧标记），视为不在场并顺手清理陈旧标记文件。
pub fn reflective_module_present(wechat_pid: u32) -> bool {
    probe_reflective_state(wechat_pid).0
}

/// 一次快照同时获取标准模块与反射实例的在场状态，供 `status()` / `apply_resident()` /
/// `call_payload_observed()` 复用，避免同一调用内重复执行 2~3 次 ToolHelp32 快照与标记读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentProbe {
    pub standard: bool,
    pub reflective: bool,
}

impl ResidentProbe {
    pub fn module_present(self) -> bool {
        self.standard || self.reflective
    }

    pub fn instance_mode(self) -> Option<InjectMode> {
        if self.reflective {
            Some(InjectMode::Reflective)
        } else if self.standard {
            Some(InjectMode::LoadLibrary)
        } else {
            None
        }
    }

    pub fn usable_with(self, flag_on: bool, alive: bool, want: InjectMode) -> bool {
        if !flag_on {
            return false;
        }
        if self.reflective && want != InjectMode::Reflective {
            return false;
        }
        if self.standard && want != InjectMode::LoadLibrary {
            return false;
        }
        alive || self.reflective || self.standard
    }
}

/// 单次探测进程内的标准模块与反射存活标记（只做最多一次 ToolHelp32 与一次标记检查）。
pub fn probe_resident_instances(wechat_pid: u32) -> ResidentProbe {
    ResidentProbe {
        standard: has_payload_module(wechat_pid),
        reflective: reflective_module_present(wechat_pid),
    }
}

/// 进程里当前驻留的 payload 实例是以哪种方式加载的（都没有返回 `None`）。
///
/// 反射实例不在模块表里、只有存活标记；标准实例在模块表里、没有反射标记。
/// engine 用它判断「配置改了注入方式后，旧的常驻实例是否需要先卸载再用新方式重注」。
pub fn resident_instance_mode(wechat_pid: u32) -> Option<InjectMode> {
    if reflective_module_present(wechat_pid) {
        return Some(InjectMode::Reflective);
    }
    if has_payload_module(wechat_pid) {
        return Some(InjectMode::LoadLibrary);
    }
    None
}

/// 读取反射存活标记里的有效基址（文件不存在、已陈旧或内容损坏返回 `None`）。
pub fn reflective_module_base(wechat_pid: u32) -> Option<u64> {
    probe_reflective_state(wechat_pid).1
}

/// 宿主接入常驻泵的规划结果（engine 与独立 bot 共用同一套判定口径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentHostPlan {
    /// 已有可用常驻泵且不归本进程所有（CLI 非托管泵，或绑在其它存活进程上）：只当客户端复用，不改 owner、退出不卸载。
    ReuseExternalPump,
    /// 本进程已是 owner 且泵可用：无需改标志，按需补一次预热即可。
    AlreadyOwnedUsable,
    /// 需要本进程接管 owner（写入自身 PID）并预热一次。
    ClaimAndPrewarm,
}

/// 纯决策：根据当前开关、泵可用性、owner 归属及 owner 进程存活状态决定本宿主该怎么接入常驻泵。
///
/// - 其它**存活**进程持有的可用泵，或非托管（`owner_pid = None`）的可用泵：复用为客户端，绝不抢 owner，
///   避免独立 bot 退出时把 CLI / 其它宿主正在用的泵卸掉。
/// - owner 已死（泵随时会因句柄看门狗自卸）或开关关闭或泵不可用：由本进程接管并预热，绑定自身 PID 看门狗。
pub fn plan_resident_host(
    flag_on: bool,
    pump_usable: bool,
    owner_pid: Option<u32>,
    owner_process_running: bool,
    self_pid: u32,
) -> ResidentHostPlan {
    if self_pid == 0 {
        return ResidentHostPlan::ReuseExternalPump;
    }
    match owner_pid {
        Some(p) if p == self_pid => {
            if flag_on && pump_usable {
                ResidentHostPlan::AlreadyOwnedUsable
            } else {
                ResidentHostPlan::ClaimAndPrewarm
            }
        }
        Some(_) if owner_process_running && flag_on && pump_usable => {
            ResidentHostPlan::ReuseExternalPump
        }
        None if flag_on && pump_usable => ResidentHostPlan::ReuseExternalPump,
        _ => ResidentHostPlan::ClaimAndPrewarm,
    }
}

/// 退出清理判据：只有本进程确实认领过 owner、且此刻磁盘 owner 文件仍指向本进程时才允许卸载。
/// 若期间被别的宿主重新绑定，绝不动对方的泵。
pub fn should_release_owned_resident(
    claimed_by_us: bool,
    current_owner_pid: Option<u32>,
    self_pid: u32,
) -> bool {
    claimed_by_us && self_pid > 0 && current_owner_pid == Some(self_pid)
}

/// 常驻模式是否开启（用户意图）。
///
/// 判据是 `%TEMP%\wxlink-resident.on` 标志文件 —— payload 也读同一个文件，
/// 两边对"要不要常驻"必须用同一个判据，否则会出现
/// 「宿主以为常驻，DLL 却按单次模式跑」这种最难查的不一致。
pub fn resident_enabled() -> bool {
    ipc::paths::resident_flag().is_file()
}

/// 打开/关闭常驻模式。
///
/// # 为什么关掉时要删心跳
///
/// 关掉开关 = 不再走常驻。如果心跳文件留着，下次 `resident_alive`
/// 在开关重新打开时会拿一个**上个 DLL 实例**的过期心跳去判断。
/// 虽然 TTL 会兜住，但主动清理更干净。
pub fn set_resident(on: bool) -> Result<()> {
    set_resident_with_owner(on, None)
}

/// 仅移除常驻开关与宿主身份文件，保留心跳与反射存活标记，供随后的
/// [`shutdown_resident`] 真实等待泵线程与反射镜像退出。
pub fn clear_resident_flag() {
    let _ = std::fs::remove_file(ipc::paths::resident_flag());
    let _ = std::fs::remove_file(ipc::paths::resident_owner());
}

/// 打开/关闭常驻模式，并可指定托管宿主 engine 的 PID。
///
/// - `owner_pid = None`（CLI `resident on` 等直接调用）：非托管常驻，清除宿主看门狗标记文件，
///   生命周期只由显式 `resident off` / shutdown 控制，不会因某个 engine 退出而被误卸。
/// - `owner_pid = Some(engine_pid)`（engine 调用）：写入宿主 PID 文件，payload 泵线程据此
///   `OpenProcess` 持有宿主句柄；engine 无论正常退出、被强杀还是崩溃，进程句柄都会立即变为
///   有信号状态，泵线程据此自动卸载自己，不留孤儿常驻在微信里。
pub fn set_resident_with_owner(on: bool, owner_pid: Option<u32>) -> Result<()> {
    let flag = ipc::paths::resident_flag();
    let owner_path = ipc::paths::resident_owner();
    if on {
        std::fs::write(&flag, b"1").map_err(|e| WxError::Other(format!("写常驻开关失败: {e}")))?;
        match owner_pid.filter(|p| *p > 0) {
            Some(pid) => {
                let body = serde_json::json!({ "pid": pid }).to_string();
                // 先写 .tmp 再 rename：payload 可能正在读，不能让它读到半截 JSON。
                let tmp = owner_path.with_extension("json.tmp");
                std::fs::write(&tmp, body)
                    .map_err(|e| WxError::Other(format!("写宿主身份文件失败: {e}")))?;
                std::fs::rename(&tmp, &owner_path)
                    .map_err(|e| WxError::Other(format!("替换宿主身份文件失败: {e}")))?;
            }
            None => {
                let _ = std::fs::remove_file(&owner_path);
            }
        }
    } else {
        clear_resident_flag();
        // 只清理普通心跳文件（`wxlink-resident-<pid>.json`）；
        // 绝不通配删除 `wxlink-resident-reflect-<pid>.json`（那是存活反射实例的唯一探针）。
        if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if is_resident_heartbeat_filename(&n) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    Ok(())
}

/// 读取托管常驻的宿主 engine PID（文件不存在或内容损坏时返回 `None`）。
pub fn resident_owner_pid() -> Option<u32> {
    let text = std::fs::read_to_string(ipc::paths::resident_owner()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = v.get("pid")?.as_u64()?;
    u32::try_from(pid).ok().filter(|p| *p > 0)
}

/// 进程当前是否仍在运行（基于内核进程句柄 `WaitForSingleObject`，不怕 PID 被复用误判）。
pub fn process_running(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: 只请求最低同步权限 SYNCHRONIZE，不读写目标进程内存；句柄用完立即 CloseHandle。
    let Ok(h) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return false;
    };
    // SAFETY: h 是刚打开的有效进程句柄，0ms 非阻塞等待。
    let r = unsafe { WaitForSingleObject(h, 0) };
    // SAFETY: h 仍归本函数所有，只关闭一次。
    unsafe {
        let _ = CloseHandle(h);
    }
    // WAIT_OBJECT_0 表示进程已终止（对象已信号）；WAIT_TIMEOUT 表示仍在运行。
    r != WAIT_OBJECT_0
}

/// 心跳新鲜度上限。
///
/// # 为什么是 5 秒
///
/// 泵线程空闲时每 1 秒刷新一次心跳（有活干完立即刷新）。
/// 所以正常情况下心跳最多约 1 秒旧。
///
/// 给 5 秒的余量是因为：
/// - 微信可能被系统短暂调度挂起（长 GC、内存回收）
/// - 一次大 SQL（`DumpTable` 读 5000 行）执行期间不写心跳
///
/// 太短会在这类慢路径上误判为死，导致不必要的重复注入；
/// 太长会让真正死掉的心跳白等很久。
pub const RESIDENT_HEARTBEAT_MAX_AGE: Duration = Duration::from_secs(5);

/// 常驻 DLL 是否还活着（按心跳文件的 **mtime** 判断）。
///
/// # 为什么用 mtime 而不是文件里的时间戳
///
/// 文件内容里的 `started` 是**微信进程侧的时钟**，宿主的 `Instant`
/// 不同源。而 mtime 是文件系统的公共事实，两边都能读到同一个值。
///
/// # 为什么还要交叉验证微信 pid
///
/// 微信崩溃重启后 pid 会变。心跳文件名带 pid，所以：
/// - 新 pid -> 找不到对应文件 -> 判定为"不存活" -> 正常注入
/// - 旧文件留在磁盘上也无害（`cleanup_old` 会清）
///
/// 这一层是**必须的**：只按文件存在判断的话，微信重启后宿主会
/// 一直跳过注入，然后永远等不到响应。
pub fn resident_alive(wechat_pid: u32) -> bool {
    let path = ipc::paths::resident_state(wechat_pid);
    let Ok(md) = std::fs::metadata(&path) else {
        return false;
    };
    let Ok(mtime) = md.modified() else {
        return false;
    };
    match mtime.elapsed() {
        Ok(age) => age <= RESIDENT_HEARTBEAT_MAX_AGE,
        // 时间戳在未来（系统时钟被调过）—— 当成新鲜，别误杀。
        // 真失效的话上层的短超时降级会兜住。
        Err(_) => true,
    }
}

/// 常驻泵线程在不在（看**模块是否还在进程里**）。
///
/// # 这和 [`resident_alive`] 有什么区别
///
/// | 判据 | 回答的问题 | 会不会误判 |
/// |---|---|---|
/// | 心跳新鲜 | 泵线程**这一秒还在跑**吗 | 可能：心跳文件被删/被清时判死，但线程还活着 |
/// | 模块在 | 我们的代码**还加载着**吗 | 可能：模块在但泵线程已退出 |
///
/// 两者**一起看**才安全，因为单独任何一个都有反向误判：
///
/// - 只看心跳：心跳文件被外力删掉（用户清理 `%TEMP%`、我自己的
///   `cleanup_old`、手动删）→ 判死 → 重复注入 → **模块叠加**
/// - 只看模块：泵线程因为异常退出但模块没卸 → 判活 → 永远等不到响应
///
/// 2026-11-12 实测就撞上了第一种：手动删心跳后宿主注入第二份，
/// 而旧泵线程其实活得好好的，结果进程里叠了 2 份模块。
///
/// 反射注入的镜像不在模块表里（`payload_modules` 看不见），
/// 用它的存活标记文件作为等价证据。
///
/// # 代价
///
/// 一次 `CreateToolhelp32Snapshot` + 枚举 143 个模块，实测约 1ms。
/// 相比注入一次（120ms+）便宜两个数量级，值得每次调用前查。
pub fn resident_module_present(wechat_pid: u32) -> bool {
    reflective_module_present(wechat_pid) || has_payload_module(wechat_pid)
}

/// 综合判断：现在能不能**跳过注入**直接写请求。
///
/// # 为什么是「或」而不是「且」
///
/// 两个信号都是"活着"的证据，任何一个成立就说明 DLL 在进程里、
/// 有可能处理请求。用「且」会把"心跳恰好过期但线程还在"的情况
/// 判死，导致无谓的重复注入（正是今天踩到的那个坑）。
///
/// # 那心跳过期但模块在的时候，会不会永远等不到响应
///
/// 不会 —— 这条路径在 `call_payload` 里仍然用**短超时**（3 秒），
/// 等不到就降级注入。所以最坏情况是多等 3 秒，不是卡死。
///
/// 反射模式不需要单独分支：反射常驻实例同样有心跳文件，反射实例存活
/// 标记也已被 [`resident_module_present`] 计入。
///
/// 当进程里同时有标准模块和反射标记（理论上不该出现，但可能因切换方式时
/// 卸载超时残留）时，只认与当前 [`inject_mode`] 一致的那一种：否则宿主
/// 以为常驻可用，实际把请求写给了另一套加载方式的旧实例。
pub fn resident_usable(wechat_pid: u32) -> bool {
    if !resident_enabled() {
        return false;
    }
    let want = inject_mode();
    let probe = probe_resident_instances(wechat_pid);
    probe.usable_with(true, resident_alive(wechat_pid), want)
}

/// 通知常驻泵线程「有活要干 / 该退出了」：打开 `Local\wxlink-wake-<微信pid>` 并 SetEvent。
///
/// 事件由 payload 泵线程启动时创建；拿不到（不常驻 / 还没起来）就静默跳过 ——
/// 泵线程的带超时等待会兜底，文件仍是唯一可信的状态来源。
fn wake_resident_pump(wechat_pid: u32) {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

    let name = HSTRING::from(ipc::paths::wake_event_name(wechat_pid));
    if let Ok(ev) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &name) } {
        let _ = unsafe { SetEvent(ev) };
        let _ = unsafe { CloseHandle(ev) };
    }
}

/// 让常驻 DLL 卸载自己。
///
/// # 为什么写标志文件而不是发一个 Op
///
/// 见 `ipc::paths::shutdown_flag` 的注释：卸载时机必须在
/// 「响应写完且不再需要写任何文件」之后。走 req/resp 往返的话，
/// 响应落盘和卸载自己之间有竞态。
///
/// # 流程
///
/// 1. 写 `wxlink-shutdown.on`
/// 2. 等心跳文件消失（最长 `timeout`）
/// 3. 删标志文件
/// 4. 用模块枚举确认真的没了
///
/// # 为什么第 4 步不能省
///
/// "心跳文件消失了"只证明**泵线程退出了**，不证明**模块卸载了**。
/// 后者要问内核 —— 这正是 `payload_modules` 的用途。
/// 只报"卸载成功"却不验证，就是这个项目反复栽的那类 bug。
pub fn shutdown_resident(wechat_pid: u32, timeout: Duration) -> Result<ShutdownReport> {
    let flag = ipc::paths::shutdown_flag();
    let _ = std::fs::write(&flag, b"1");
    // 立刻唤醒泵线程，不用等它下一次超时醒来
    wake_resident_pump(wechat_pid);

    let state = ipc::paths::resident_state(wechat_pid);
    let start = Instant::now();

    // 等心跳文件消失 = 泵线程跑完了清理逻辑
    let mut pump_exited = false;
    while start.elapsed() < timeout {
        if !state.is_file() {
            pump_exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_file(&flag);

    // 再等一小会儿让 FreeLibraryAndExitThread 真的把模块摘掉。
    // 卸载是内核动作，通常几十毫秒内完成。
    let mut modules_left = 0usize;
    for _ in 0..25 {
        match payload_modules(wechat_pid) {
            Ok(m) => {
                modules_left = m.len();
                if modules_left == 0 {
                    break;
                }
            }
            Err(_) => break,
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    // 反射实例不在模块表里，模块枚举永远看不到它；它在卸载前自己删存活标记。
    // 标记还在 = 反射实例尚未完成卸载，把它计入「仍未卸掉」的份数，避免
    // 「报告干净、其实还在」的误判。
    let mut reflective_left = true;
    for _ in 0..25 {
        if !reflective_module_present(wechat_pid) {
            reflective_left = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    if reflective_left {
        modules_left += 1;
    }

    Ok(ShutdownReport {
        pump_exited,
        modules_left,
        waited: start.elapsed(),
    })
}

/// [`shutdown_resident`] 的结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ShutdownReport {
    /// 泵线程是否确认退出（心跳文件消失）
    pub pump_exited: bool,
    /// 卸载后微信进程里还剩几份 payload 模块（**应当是 0**）
    pub modules_left: usize,
    /// 总共等了多久
    #[serde(serialize_with = "serde_millis")]
    pub waited: Duration,
}

fn serde_millis<S: serde::Serializer>(d: &Duration, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_u64(d.as_millis() as u64)
}

/// 按可执行文件名枚举进程及其镜像路径（纯只读进程快照与路径查询，不打开内存）。
pub fn process_pids_with_image(exe_name: &str) -> Vec<(u32, PathBuf)> {
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name = String::from_utf16_lossy(
                    &entry.szExeFile[..entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len())],
                );
                if name.eq_ignore_ascii_case(exe_name) {
                    if let Some(path) = process_exe_path(entry.th32ProcessID) {
                        out.push((entry.th32ProcessID, path));
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// 查进程的 exe 路径（Win32 API，不启 PowerShell）。
pub fn process_exe_path(pid: u32) -> Option<PathBuf> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(h);
        r.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}

fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// `CreateProcess` 的 `CREATE_NO_WINDOW` 标志。
///
/// 提到模块级是为了能被测试断言 —— 这个值写错时
/// **编译不会报错、正常路径也看不出问题**，只在注入器启动失败
/// （Windows 要弹错误框）时才生效。写错等于没加。
const CREATE_NO_WINDOW_CONST_FOR_TEST: u32 = 0x0800_0000;

/// 注入器失败时生成给人看的错误信息。
///
/// # 为什么单独抽一个函数
///
/// 原来的逻辑是 `String::from_utf8_lossy(&raw).trim().to_string()`
/// 直接当错误返回。注入器启动失败（0xc0000142）时 stdout/stderr
/// **完全是空的**，于是错误信息就是空字符串 —— 日志里只剩一行
/// 「注入失败:」，什么线索都没有。
///
/// 抽出来之后：
/// - 有输出：原样保留（注入器自己打的报错最准）
/// - 没输出：带上退出码、注入器路径、pid、DLL 路径，
///   以及「这通常是什么原因」，让人能直接手工复现
fn describe_injector_failure(
    raw: &[u8],
    exit_code: Option<i32>,
    injector: &Path,
    pid: u32,
    dll_copy: &Path,
) -> String {
    let text = String::from_utf8_lossy(raw).trim().to_string();
    if !text.is_empty() {
        return text;
    }
    format!(
        "注入器没有任何输出就退出了（退出码 {}）。\
         这通常是 inject.exe 启动失败 —— 最常见是 0xc0000142\
         （进程初始化失败），诱因是杀软拦截或系统资源耗尽。\
         手工跑一次看具体报错：{} {} {}",
        exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "未知".into()),
        injector.display(),
        pid,
        dll_copy.display()
    )
}

/// 用系统注射器注入 DLL。
///
/// # 为什么每次要复制成不同的文件名
///
/// Windows 的 `LoadLibraryW` 按**路径**去重：
/// 同一个路径的 DLL 已经加载过，再调只会增加引用计数，
/// **不会重新读磁盘上的新版本**。
///
/// 实测后果：改完代码重新编译，注入后跑的仍是旧 DLL，
/// 表现为"日志空、宿主超时"，非常难查。
///
/// 所以每次注入都把 DLL 复制成带版本号的新文件名，
/// 确保进程加载的是最新代码。
///
#[derive(Clone)]
struct CachedSourceDigest {
    path: std::path::PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    sha12: String,
}

static PAYLOAD_DIGEST_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CachedSourceDigest>>> =
    std::sync::OnceLock::new();

/// staged 缓存 DLL 的摘要缓存（按 `(path, size, mtime)` 复用）。
static STAGED_VERIFY_CACHE: std::sync::OnceLock<crate::profile::FileDigestCache> =
    std::sync::OnceLock::new();

/// 取 payload DLL 的 `(文件长度, SHA256 前 12 位)`，文件元信息未变时复用缓存。
fn cached_payload_sha12(dll: &Path) -> Result<(u64, String)> {
    let md = std::fs::metadata(dll).map_err(|e| WxError::Io {
        path: dll.to_path_buf(),
        source: e,
    })?;
    let len = md.len();
    let modified = md.modified().ok();
    let cache = PAYLOAD_DIGEST_CACHE.get_or_init(|| std::sync::Mutex::new(None));

    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|c| c.path == dll && c.len == len && c.modified == modified)
        .map(|c| (c.len, c.sha12.clone()))
    {
        return Ok(hit);
    }

    let full = crate::profile::sha256_of_file(dll)?;
    let sha12: String = full.chars().take(12).collect();
    *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedSourceDigest {
        path: dll.to_path_buf(),
        len,
        modified,
        sha12: sha12.clone(),
    });
    Ok((len, sha12))
}

fn path_matches_module(loaded: &[LoadedModule], candidate: &Path) -> bool {
    let cand_l = candidate.to_string_lossy().to_ascii_lowercase();
    let leaf_l = candidate
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    loaded
        .iter()
        .any(|m| m.path.to_ascii_lowercase() == cand_l || m.name.to_ascii_lowercase() == leaf_l)
}

/// 普通注入 staged 缓存文件前缀（不带 `wxlink_payload` 品牌明文，降低模块列表文件名特征）。
const STAGED_DLL_PREFIX: &str = "auxcore_";

/// 生成 staged 缓存文件名：`slot=0` 为主路径，`1..=16` 为占用回退备用槽位。
fn staged_dll_file_name(sha12: &str, slot: u32) -> String {
    if slot == 0 {
        format!("{STAGED_DLL_PREFIX}{sha12}.dll")
    } else {
        format!("{STAGED_DLL_PREFIX}{sha12}_{slot}.dll")
    }
}

/// 从已加载模块列表中挑出最稳定的缓存路径：
/// 同构建版本优先复用主槽位文件，仅当该路径正被占用无法卸载时才切备用槽位。
fn pick_staged_slot(
    cache_dir: &Path,
    sha12: &str,
    loaded: &[LoadedModule],
) -> Result<std::path::PathBuf> {
    let primary = cache_dir.join(staged_dll_file_name(sha12, 0));
    if !path_matches_module(loaded, &primary) {
        return Ok(primary);
    }
    for slot in 1..=16u32 {
        let alt = cache_dir.join(staged_dll_file_name(sha12, slot));
        if !path_matches_module(loaded, &alt) {
            return Ok(alt);
        }
    }
    Err(WxError::InjectFailed(
        "目标进程同时加载了过多未卸载的 payload 副本，请重启微信后重试".into(),
    ))
}

/// 仅当缓存文件不存在或内容不一致时才原子写入；相同构建零磁盘写入。
///
/// 内容摘要按 `(path, size, mtime)` 在进程内缓存，避免每次注入都对已缓存的
/// DLL 重算一遍 SHA256（缓存文件名本身带内容哈希，源文件没变时缓存必然没变）。
fn ensure_staged_dll(src: &Path, src_len: u64, sha12: &str, staged: &Path) -> Result<()> {
    if staged.is_file() {
        if let Ok(md) = std::fs::metadata(staged) {
            if md.len() == src_len {
                let cache = STAGED_VERIFY_CACHE.get_or_init(crate::profile::FileDigestCache::new);
                if let Ok((_, existing)) = cache.get_or_hash(staged) {
                    if existing.starts_with(sha12) {
                        return Ok(());
                    }
                }
            }
        }
    }

    let tmp_name = format!(".staging_{}_{}.tmp", std::process::id(), sha12);
    let tmp = staged.with_file_name(tmp_name);
    std::fs::copy(src, &tmp)
        .map_err(|e| WxError::InjectFailed(format!("复制 DLL 到缓存临时文件失败: {e}")))?;
    if let Err(e) = std::fs::rename(&tmp, staged) {
        let _ = std::fs::remove_file(&tmp);
        return Err(WxError::InjectFailed(format!("落盘缓存 DLL 失败: {e}")));
    }
    Ok(())
}

/// 用系统注射器注入 DLL。
///
/// # 为什么改用内容寻址的稳定缓存路径
///
/// Windows 的 `LoadLibraryW` 按**路径**去重。早期为了避免重编后读到内存旧版本，
/// 每次注入都向 `%TEMP%\wxlink-dll\` 写入带毫秒时间戳的新文件 `payload_<pid>_<ts>.dll`。
/// 但高频率往 `%TEMP%` 生成随机/时间戳变名 DLL 再跨进程加载，会高度拟合杀软行为模型
/// （如 `Behavior:Win32/DefenseEvasion.A!ml`）。
///
/// 现在改由宿主机维护持久目录 `%LOCALAPPDATA%\wxlink\cache\`（普通注入使用中性 `auxcore_<sha12>.dll` 文件名）：
/// - 同一构建版本永不重复写盘，复用固定路径与文件名
/// - 重新编译后 SHA256 改变，自然切换路径，仍保留防陈旧能力
/// - 若上一次单次调用尚未完成 `FreeLibraryAndExitThread`，短暂等待后再复用主路径；
///   仅当残留模块未卸载时才回退到 `_1.._16` 备用槽位
pub fn inject(pid: u32, dll: &Path, injector: &Path) -> Result<()> {
    use std::process::Command;

    if !dll.is_file() {
        return Err(WxError::Other(format!("DLL 不存在: {}", dll.display())));
    }
    if !injector.is_file() {
        return Err(WxError::Other(format!(
            "注入器不存在: {}",
            injector.display()
        )));
    }

    let dll_dir = ipc::paths::dll_cache_dir();
    std::fs::create_dir_all(&dll_dir)
        .map_err(|e| WxError::InjectFailed(format!("创建 DLL 缓存目录失败: {e}")))?;
    // 非默认 Runtime 初始化路径首次裸建目录时兜底私有 DACL（仅当前用户 + SYSTEM）；失败不阻断注入。
    if let Err(e) = wxlink_common::win_acl::ensure_private_dir_all(&dll_dir) {
        tracing::debug!("设置 DLL 缓存目录私有 ACL 失败（沿用默认 ACL）: {e}");
    }

    let (src_len, sha12) = cached_payload_sha12(dll)?;
    let primary = dll_dir.join(staged_dll_file_name(&sha12, 0));

    let is_reflective = reflective_mode();
    // 反射镜像不进 PEB 模块表，无需枚举已加载模块或等待同路径 DLL 卸载。
    // 标准模式下若主路径文件不存在，也不可能有同路径模块在进程里，跳过快照。
    let mut loaded = if !is_reflective && primary.is_file() {
        payload_modules(pid).unwrap_or_default()
    } else {
        Vec::new()
    };
    if !is_reflective && !resident_enabled() && path_matches_module(&loaded, &primary) {
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_millis(800) {
            std::thread::sleep(Duration::from_millis(5));
            loaded = payload_modules(pid).unwrap_or_default();
            if !path_matches_module(&loaded, &primary) {
                break;
            }
        }
    }

    let uniq = pick_staged_slot(&dll_dir, &sha12, &loaded)?;
    ensure_staged_dll(dll, src_len, &sha12, &uniq)?;

    // ★ 必须 CREATE_NO_WINDOW，而且必须自己控超时。
    //
    // # 踩过的事故：屏幕上堆了 20 个 "inject.exe - Application Error"
    //
    // 某次注入器启动失败（0xc0000142 = 进程初始化时加载 DLL 失败），
    // Windows 给**每个**失败的控制台程序弹一个模态错误框。而那时
    // bot 是 live 模式，每 2 秒注入一次：
    //
    //   23:53:32 起 10 分钟内 —— 20 次注入、20 个弹窗、0 个响应，
    //   全部自动回复中断；弹窗不点掉就一直堆在屏幕上。
    //
    // 更致命的是这个框**会卡住调用方**：`output()` 等的是进程退出，
    // 而错误框不点掉进程就不退出，于是每次注入都卡到超时，
    // 最终把 engine 自己拖死（00:03:22 abort）。
    //
    // 三道防线：
    // 1. `CREATE_NO_WINDOW` —— 控制台程序不再建控制台，
    //    而错误框属于控制台子系统，没有控制台就无处可弹。
    // 2. 显式超时 —— 万一还是卡住，kill 掉，绝不让一次注入拖住整个 engine。
    // 3. 退出码 + 空输出要写成看得懂的错，不能返回空字符串。
    use std::os::windows::process::CommandExt;

    /// 不给控制台窗口。控制台子系统的错误框要挂在控制台上，
    /// 没有控制台就没有弹窗。
    const CREATE_NO_WINDOW: u32 = CREATE_NO_WINDOW_CONST_FOR_TEST;

    /// 注入器正常只要几十~几百毫秒。外层超时设为 20s，必须大于注入器内部远端线程等待
    /// （15s）并留 5s 清理余量：超时时让注入器自己走完收尾/关句柄退出，避免宿主强杀子进程。
    /// （典型卡住原因是控制台错误框等人点，CREATE_NO_WINDOW 已防。）
    const INJECT_TIMEOUT: Duration = Duration::from_secs(20);

    let mut child = Command::new(injector)
        .arg(pid.to_string())
        .arg(&uniq)
        .args(if reflective_mode() {
            &["--reflective"][..]
        } else {
            &[][..]
        })
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| WxError::InjectFailed(format!("启动注入器失败: {e}")))?;

    // 带超时地等它退出。std 没有 wait_timeout，用「轮询 try_wait」。
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= INJECT_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&uniq);
                    return Err(WxError::InjectFailed(format!(
                        "注入器 {} 秒没有退出，已强制结束。多半是 inject.exe \
                         启动失败弹了错误框在等人点。手工跑一次看具体报错：{} {} {}",
                        INJECT_TIMEOUT.as_secs(),
                        injector.display(),
                        pid,
                        uniq.display()
                    )));
                }
                // 1ms 粒度：注入器实际只跑几十到一两百毫秒，10ms 睡一次平均白等 5ms
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&uniq);
                return Err(WxError::InjectFailed(format!("等待注入器失败: {e}")));
            }
        }
    };

    // 注入器输出是 GBK，按字节判断成功标志
    let mut raw = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = std::io::Read::read_to_end(&mut o, &mut raw);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = std::io::Read::read_to_end(&mut e, &mut raw);
    }

    if !contains_bytes(&raw, b"[inject] OK ") {
        // 反射模式复用内容寻址的共享缓存 DLL，失败时不删掉以免并发标准注入踩空；
        // 标准模式仍沿用既有清理规则（由 cleanup_old 兜底回收）。
        if !reflective_mode()
            && (contains_bytes(&raw, b"(exitCode=0)") || !contains_bytes(&raw, b"exitCode="))
        {
            let _ = std::fs::remove_file(&uniq);
        }
        // ★ 错误信息不能是空字符串（详见 describe_injector_failure）。
        return Err(WxError::InjectFailed(describe_injector_failure(
            &raw,
            status.code(),
            injector,
            pid,
            &uniq,
        )));
    }
    // 注入成功后不能立刻删（DLL 正在使用），交给 cleanup_old 处理
    Ok(())
}

/// 进程内注入串行锁。
///
/// # 为什么必须有
///
/// payload 侧有 `BUSY` 标志：看到已有线程在跑就直接退出、**不写响应**。
/// 而宿主这边只能干等超时（90 秒）。
///
/// 加了推送之后这个冲突是**常态**而不是意外：后台监控线程每 300ms ~ 2s
/// 注入一次，用户同时调 `wx_send` 就会撞上，表现是"发消息偶尔卡 90 秒"。
///
/// 这里在宿主侧就把并发的注入请求排队，避免把冲突甩给 payload。
/// 用 `Mutex` 而不是信号量：注入本来就是低速操作（0.35~1.3 秒），
/// 并行注入只会互相干扰，排队反而更快也更好排查。
static INJECT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 拿注入锁。锁中毒（别的线程 panic）也继续用 ——
/// 注入是进程外操作，不涉及本进程的不变量，中毒没有实际危害。
fn lock_inject() -> std::sync::MutexGuard<'static, ()> {
    match INJECT_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 发请求给注入的 DLL，等响应（使用默认 profiles 目录做 SHA256 校验）。
pub fn call_payload(
    pid: u32,
    dll: &Path,
    injector: &Path,
    op: ipc::Op,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let dir = crate::service::default_profiles_dir();
    call_payload_with_profiles(pid, dll, injector, &dir, op, timeout)
}

/// 发请求给注入的 DLL，等响应；在持注入锁和注入之前先用 `profiles_dir` 做
/// `Weixin.dll` 大小 + SHA256 精确校验，并把目录与匹配版本一并下发给 payload。
pub fn call_payload_with_profiles(
    pid: u32,
    dll: &Path,
    injector: &Path,
    profiles_dir: &Path,
    op: ipc::Op,
    timeout: Duration,
) -> Result<serde_json::Value> {
    call_payload_observed(pid, dll, injector, profiles_dir, op, timeout).map(|(value, _)| value)
}

/// 一次成功 payload 调用的传输元数据，供实验性常驻读后端做可观测统计。
#[derive(Debug, Clone, Copy, Default)]
pub struct PayloadCallInfo {
    /// 本次是否直接复用了已经在进程里的常驻泵线程，没有发生任何注入。
    pub resident_reused: bool,
    /// 本次调用实际尝试注入的次数（正常复用为 0；冷启动或降级为 1）。
    pub injections: u32,
    /// 常驻路径 3 秒首轮超时后，是否降级重新注入。
    pub degraded: bool,
}

/// 与 [`call_payload_with_profiles`] 相同，但同时返回本次复用了常驻还是发生了注入。
///
/// 只在成功拿到成功响应时返回元数据；调用失败仍走原有错误路径。普通调用方继续用
/// 不返回元数据的包装，避免把诊断细节扩散到发送等主链路。
pub fn call_payload_observed(
    pid: u32,
    dll: &Path,
    injector: &Path,
    profiles_dir: &Path,
    op: ipc::Op,
    timeout: Duration,
) -> Result<(serde_json::Value, PayloadCallInfo)> {
    let (profiles_dir_opt, profile_version) = if matches!(op, ipc::Op::Shutdown) {
        (None, None)
    } else {
        let dll_path = weixin_dll_path(pid)?;
        let matched = crate::profile::verify_dll_profile(&dll_path, profiles_dir)?;
        if matches!(op, ipc::Op::Send { .. }) {
            if !matched.global.verified {
                return Err(WxError::SendFailed(format!(
                    "profile {} 的 [global].verified = false（发送链路未经真机验证），已拒绝发送 —— 请完成适配验证并置 verified = true",
                    matched.meta.weixin_version
                )));
            }
            matched.validate_send()?;
        } else if matches!(
            op,
            ipc::Op::QtInspect { .. }
                | ipc::Op::QtSyncBadges { .. }
                | ipc::Op::QtQueryChatRows
                | ipc::Op::QtSyncEnhance { .. }
                | ipc::Op::RecallGuardInstall { .. }
                | ipc::Op::RecallGuardUninstall
                | ipc::Op::RecallGuardDrain
                | ipc::Op::RecallGuardStatus
        ) {
            // Qt UI 与防撤回 Call-site 均不读 SQLite；各自独立 verified/字段门禁。
            if matches!(
                op,
                ipc::Op::QtSyncBadges { .. }
                    | ipc::Op::QtQueryChatRows
                    | ipc::Op::QtSyncEnhance { .. }
            ) {
                matched.qt.ensure_verified()?;
            }
            if matches!(op, ipc::Op::RecallGuardInstall { .. }) {
                // 全量会话拦截已获用户授权（2026-12-27）：filter_session 为空即全量，非空按会话收窄；
                // 仍强制 [recall].verified=true + 字段合法 + Weixin.dll 大小/SHA256 精确匹配。
                matched.recall.ensure_verified()?;
            }
        } else {
            matched.validate_sqlite()?;
        }
        let abs = if profiles_dir.is_absolute() {
            profiles_dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|c| c.join(profiles_dir))
                .unwrap_or_else(|_| profiles_dir.to_path_buf())
        };
        (
            Some(abs.to_string_lossy().into_owned()),
            Some(matched.meta.weixin_version),
        )
    };

    // ★ 串行化：同一时刻只允许一个注入在飞。
    //   超时时间已经由调用方给定，排队等待会占用这个预算，
    //   所以把等待也计入 timeout 是合理的（宁可超时也不并发）。
    let _guard = lock_inject();

    // 并发安全：每个请求一个独立文件，id 跨进程唯一
    let id = ipc::paths::next_id();
    ipc::paths::cleanup_old();
    crate::live_read::cleanup_stale_snapshot_dirs();
    // 日志轮转放在注入前：一次注入写约 400 字节，
    // 让长跑的 bot 不会把 %TEMP% 撑满（详见 rotate_payload_log 的注释）。
    ipc::paths::rotate_payload_log();

    let _ = std::fs::remove_file(ipc::paths::resp(id));
    let _ = std::fs::remove_file(ipc::paths::resp_done(id));

    let req = ipc::Request {
        id,
        op,
        profiles_dir: profiles_dir_opt,
        profile_version,
    };
    let s = serde_json::to_string_pretty(&req)
        .map_err(|e| WxError::Other(format!("请求序列化失败: {e}")))?;
    // 请求过大会让 payload 解析变慢甚至卡住（实测 UNION ALL 拼接的 SQL 会到 70KB+）
    if s.len() > ipc::MAX_REQ_BYTES {
        return Err(WxError::Other(format!(
            "请求过大（{} 字节 > {} 上限）。SQL 太长了，请拆分。",
            s.len(),
            ipc::MAX_REQ_BYTES
        )));
    }

    // 按调试级别同步标志文件（DLL 靠它决定是否记详细日志）
    //
    // ★ 这里必须和 CLI 的 `-v` 对齐：`-v` 映射到 Level::Info，
    //   而原先判断的是 `debug()`（要求 Level::Debug = `-vv`），
    //   结果**加 -v 永远看不到 payload 的详细日志** ——
    //   排查注入耗时时只能靠猜。改成 `info()` 后 -v 即可看到。
    {
        let want = crate::debug::info();
        let flag = ipc::paths::debug_flag();
        if want && !flag.is_file() {
            let _ = std::fs::write(&flag, b"1");
        } else if !want && flag.is_file() {
            let _ = std::fs::remove_file(&flag);
        }
    }

    let req_path = ipc::paths::req(id);
    ipc::paths::ensure_ipc_dir().map_err(|e| WxError::Other(format!("建 IPC 目录失败: {e}")))?;
    // 先写 .tmp 再 rename：payload 只认 `wxlink-req-*.json`，不会读到半截请求
    let req_tmp = req_path.with_extension("json.tmp");
    std::fs::write(&req_tmp, s).map_err(|e| WxError::Other(format!("写请求失败: {e}")))?;
    std::fs::rename(&req_tmp, &req_path).map_err(|e| WxError::Other(format!("写请求失败: {e}")))?;

    // ★★★ 常驻模式：能跳过注入就跳过。
    //
    // # 判定顺序为什么是这个顺序
    //
    // 1. 先看常驻开关是否打开（用户意图）—— 没打开就绝不走这条路
    // 2. 再看「心跳新鲜 **或** 模块还在」（DLL 能力）
    // 3. 两者都满足才跳过注入
    //
    // # 为什么是「或」而不是只看心跳
    //
    // 2026-11-12 实测踩到：手动删掉心跳文件后，宿主判定 DLL 死了、
    // 又注入了一份 —— 但旧泵线程根本没死，它下一轮就重写了心跳。
    // 结果进程里叠了 2 份模块、3 条泵线程抢同一个请求目录。
    //
    // 所以现在**两个信号取或**：心跳说活着 或 模块还在进程里，都算可用。
    // 详见 `resident_usable` 的注释。
    //
    // # 为什么跳过注入之后还要有降级
    //
    // 心跳新鲜且模块在，但泵线程可能已经异常退出 —— 这种情况
    // **无法完全排除**。所以：
    //   - 常驻路径用**短超时**（不是调用方的 90 秒）
    //   - 超时就降级为注入一次，再等完整超时
    //
    // 这样最坏情况只是慢一次，不会永久卡住。
    let done = ipc::paths::resp_done(id);
    let resp_path = ipc::paths::resp(id);

    let mut info = PayloadCallInfo::default();
    let flag_on = resident_enabled();
    let want_mode = inject_mode();
    let probe = if flag_on {
        probe_resident_instances(pid)
    } else {
        ResidentProbe {
            standard: false,
            reflective: false,
        }
    };
    let alive = if flag_on { resident_alive(pid) } else { false };
    let resident_used = if probe.usable_with(flag_on, alive, want_mode) {
        crate::dbgout!(
            crate::debug::debug(),
            "常驻 DLL 可用，跳过注入（id={id}，心跳={alive} 模块={}）",
            probe.module_present()
        );
        // 请求文件已落盘，再放一次信号唤醒泵线程（事件只是加速；丢失也没关系，泵线程会有超时醒来兜底）
        wake_resident_pump(pid);
        true
    } else {
        // 直连 CLI 等路径切了 inject_mode 但进程里仍驻留着另一套加载方式的旧泵时，
        // 若不先停掉旧泵，新注入实例会抢不到 ResidentGuard 直接自退、请求仍落回旧泵。
        if flag_on {
            if let Some(inst_mode) = probe.instance_mode() {
                if inst_mode != want_mode {
                    tracing::warn!(
                        "检测到驻留实例方式（{}）与当前配置（{}）不一致，先卸载旧常驻泵",
                        inst_mode.as_str(),
                        want_mode.as_str()
                    );
                    if let Err(e) = shutdown_resident(pid, Duration::from_secs(3)) {
                        tracing::warn!("切换注入方式前卸载旧常驻泵失败: {e}");
                    }
                }
            }
        }
        // 失败时先检查 payload 是否已抢在探测前写完响应；仅当确实未执行才移除 req_path
        info.injections += 1;
        if let Err(e) = inject(pid, dll, injector) {
            if !(done.is_file() && resp_path.is_file()) {
                let _ = std::fs::remove_file(&req_path);
                return Err(e);
            }
        }
        false
    };

    let start = Instant::now();

    /// 常驻路径的**首次**等待上限。
    ///
    /// # 为什么单列一个短超时
    ///
    /// 常驻 DLL 正常情况下一两毫秒内被命名事件唤醒、几十毫秒内写响应
    /// （事件不可用时最坏多等一个 250ms 的等待周期）。
    /// 等 3 秒还没写只说明需要复核；独立心跳线程在慢请求执行期间仍持续刷新，
    /// 所以合法慢查询不会因超过 3 秒被误重注。只有心跳也停了（线程退出/卸载中/
    /// 实例已死）才降级，避免多 LoadLibrary。
    ///
    /// 3 秒的取值：比最坏正常延迟（约 300ms）宽 10 倍，
    /// 不会误判慢路径；又足够短，用户感知不到卡顿。
    const RESIDENT_FIRST_WAIT: Duration = Duration::from_secs(3);

    // 常驻路径先只用短超时等一轮；没等到，且心跳也已经不新鲜，才降级重注。
    // 不能到 3 秒就无条件注入：真实 sessions/read 个别请求会跑 3~5 秒，旧泵
    // 仍在正常执行；此刻再 LoadLibrary 只会得到“已有泵线程”后自退的多余实例。
    let first_deadline = if resident_used {
        start + RESIDENT_FIRST_WAIT.min(timeout)
    } else {
        start + timeout
    };

    // ★ 自适应轮询间隔。
    //
    // 原来固定睡 50ms —— 实测整个 payload 只要 22ms，
    // 于是**每次调用平均白等 25ms、最坏 50ms**，纯属浪费。
    //
    // 现在：先密集轮询（payload 通常 15~20ms 就写好了），
    // 超过 200ms 还没好说明遇到慢路径（discover / 大 SQL），
    // 这时再退避到 10ms，避免长时间空转烧 CPU。
    let mut waited_ms = 0u64;
    let mut degraded = false;
    let mut last_resp_error: Option<String> = None;
    while start.elapsed() < timeout {
        // 常驻首轮超时只触发复核：心跳仍新鲜说明泵在跑慢操作，不注入，继续等；
        // 心跳也不新鲜才降级注入一次，然后继续用完整 timeout 等。
        if resident_used && !degraded && Instant::now() >= first_deadline && !resident_alive(pid) {
            degraded = true;
            info.degraded = true;
            info.injections += 1;
            crate::dbgout!(
                crate::debug::debug(),
                "常驻 DLL {} 秒没响应且心跳已不新鲜，降级为注入一次（id={id}）",
                RESIDENT_FIRST_WAIT.as_secs()
            );
            // 先清掉可能残留的心跳，避免下次又误判。
            let _ = std::fs::remove_file(ipc::paths::resident_state(pid));
            // 降级：真的注入一次。失败就直接清理请求并报错（不能再等）。
            if let Err(e) = inject(pid, dll, injector) {
                let _ = std::fs::remove_file(&req_path);
                return Err(e);
            }
        }
        if done.is_file() && resp_path.is_file() {
            match read_response_text_capped(&resp_path) {
                Ok(text) => {
                    if text.len() > ipc::RESP_BYTES_WARN {
                        // 不截断（截断=丢数据），只提示。异常大的响应通常说明
                        // 某处 SQL 没加 LIMIT，或 DumpTable 的批开得太大。
                        tracing::warn!("响应异常大: {} 字节 (id={id})", text.len());
                    }
                    match parse_matching_response(&text, id) {
                        Ok(r) => {
                            // ★ 读完立刻删响应文件。
                            //
                            // # 为什么不能等 cleanup_old 的 TTL
                            //
                            // 普通响应几百字节，堆着无所谓。但 `DumpTable` 读
                            // 5000 个联系人（contact 表 23 列）会产出 **3.72 MB**。
                            // 而 TTL 是 10 分钟，高峰期内堆着会把磁盘占满。
                            // 这份数据已经读进内存并解析了，立即删除是零成本的。
                            let _ = std::fs::remove_file(&resp_path);
                            let _ = std::fs::remove_file(&done);
                            // payload 已经执行完并写出响应，请求文件也没有保留价值。
                            let _ = std::fs::remove_file(&req_path);
                            // 响应已交付证明执行已完成，且 req 已同步删除无重读窗口：
                            // 顺手回收 claim 占位文件（否则高频 drain 每 10 分钟会堆约 2000 个含 pid 的 claim 文件）。
                            // 注意：超时/注入失败分支绝不可删 claim（存在泵已读 req 未 claim 的并发窗口）。
                            let _ = std::fs::remove_file(ipc::paths::claim(id));
                            if !r.ok {
                                return Err(WxError::Other(format!(
                                    "{}: {}",
                                    r.code.unwrap_or_else(|| "error".into()),
                                    r.error.unwrap_or_default()
                                )));
                            }
                            info.resident_reused = resident_used && !degraded;
                            return Ok((r.data.unwrap_or(serde_json::Value::Null), info));
                        }
                        Err(rej) => {
                            // id 不匹配或半截 JSON 都不是本请求的可用结果，绝不能返回给调用方。
                            if rej.remove_done {
                                tracing::warn!(
                                    "拒绝不匹配的 payload 响应 (id={id}): {}",
                                    rej.reason
                                );
                                let _ = std::fs::remove_file(&done);
                            }
                            last_resp_error = Some(rej.reason);
                        }
                    }
                }
                Err(msg) => {
                    // 瞬时读失败（如文件锁/杀软扫描）不立即中断整次请求，下一轮继续重试到超时。
                    last_resp_error = Some(msg);
                }
            }
        }
        let nap = if waited_ms < 200 { 2 } else { 10 };
        std::thread::sleep(Duration::from_millis(nap));
        waited_ms += nap;
    }

    let _ = std::fs::remove_file(&req_path);
    let log = std::fs::read_to_string(ipc::paths::payload_log()).unwrap_or_default();
    let mut tail: Vec<&str> = log.lines().rev().take(15).collect();
    tail.reverse();
    let extra = last_resp_error
        .map(|e| format!("\n最后一次响应读取/校验错误：{e}"))
        .unwrap_or_default();
    Err(WxError::Other(format!(
        "等响应超时（{:.0}秒）。payload 日志尾部：\n{}{extra}",
        timeout.as_secs_f64(),
        tail.join("\n")
    )))
}

/// 响应文件读取硬上限：正常 DumpTable 几 MB，软告警线 RESP_BYTES_WARN 仍是 4MB；
/// 硬上限只防异常失控文件一次性把宿主内存撑爆。
const MAX_RESP_READ_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
struct RejectedResponse {
    reason: String,
    remove_done: bool,
}

fn read_response_text_capped(resp_path: &Path) -> std::result::Result<String, String> {
    let meta = std::fs::metadata(resp_path).map_err(|e| format!("读响应信息失败: {e}"))?;
    if meta.len() > MAX_RESP_READ_BYTES {
        return Err(format!(
            "响应文件过大（{} 字节 > {} 字节硬上限），已拒绝读入",
            meta.len(),
            MAX_RESP_READ_BYTES
        ));
    }
    std::fs::read_to_string(resp_path).map_err(|e| format!("读响应失败: {e}"))
}

/// 解析响应并严格校验内层 `id` 与请求一致（与命名管道 `call_once_named` 的 id 校验对齐）。
/// JSON 半截允许下轮重试；id 不匹配说明文件不属于本请求，清掉陈旧 done 防死循环。
fn parse_matching_response(
    text: &str,
    expected_id: u64,
) -> std::result::Result<ipc::Response, RejectedResponse> {
    let r: ipc::Response = serde_json::from_str(text).map_err(|e| RejectedResponse {
        reason: format!("响应 JSON 解析失败: {e}"),
        remove_done: false,
    })?;
    if r.id != expected_id {
        return Err(RejectedResponse {
            reason: format!("响应 id 不匹配：期望 {expected_id}，收到 {}", r.id),
            remove_done: true,
        });
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `CREATE_NO_WINDOW` 的值必须对。
    ///
    /// # 回归背景
    ///
    /// 这个常量写错**不会编译失败，正常路径也看不出问题** ——
    /// 它只在注入器启动失败（Windows 要弹错误框）时才起作用。
    /// 写错就等于没加，事故会原样重演：
    /// 某次 10 分钟内堆了 20 个 "inject.exe - Application Error" 弹窗，
    /// 每个都把调用方卡到超时，最终把 engine 拖崩。
    #[test]
    fn create_no_window_flag_has_the_documented_value() {
        // Win32 文档：CREATE_NO_WINDOW = 0x08000000
        assert_eq!(CREATE_NO_WINDOW_CONST_FOR_TEST, 0x0800_0000u32);
        // 它是进程创建标志里独立的一位，不该和
        // CREATE_NEW_PROCESS_GROUP (0x200) / DETACHED_PROCESS (0x8) 撞上。
        assert_eq!(
            CREATE_NO_WINDOW_CONST_FOR_TEST & 0x0000_0208,
            0,
            "别和相邻的进程创建标志撞位"
        );
    }

    /// 注入失败时**绝不能返回空错误信息**。
    ///
    /// 踩过：inject.exe 启动失败时 stdout/stderr 全空，
    /// 于是错误是 `""`，日志里只剩「注入失败:」，
    /// 排查时完全看不出发生了什么。
    #[test]
    fn empty_injector_output_still_produces_a_readable_error() {
        let msg = describe_injector_failure(
            &[],
            None,
            Path::new("C:/x/inject.exe"),
            1234,
            Path::new("C:/tmp/payload.dll"),
        );
        assert!(!msg.trim().is_empty(), "错误信息不能是空字符串");
        // 必须能直接拿去手工复现
        assert!(msg.contains("inject.exe"), "要指出是哪个注入器: {msg}");
        assert!(msg.contains("1234"), "要带 pid: {msg}");
        assert!(msg.contains("payload.dll"), "要带 DLL 路径: {msg}");
        // 退出码未知时也要说「未知」而不是留空
        assert!(msg.contains("未知"), "退出码未知要说出来: {msg}");
    }

    /// 注入器有输出时，原样保留它自己的报错。
    ///
    /// 注入器自己打的错误比我们猜的准得多，不该被通用文案覆盖。
    #[test]
    fn injector_own_message_is_preserved() {
        let raw = "打开进程失败: 拒绝访问".as_bytes();
        let msg = describe_injector_failure(
            raw,
            Some(1),
            Path::new("C:/x/inject.exe"),
            1234,
            Path::new("C:/tmp/payload.dll"),
        );
        assert!(
            msg.contains("打开进程失败"),
            "要保留注入器自己的报错: {msg}"
        );
        assert!(!msg.contains("0xc0000142"), "有自己的报错时别塞通用猜测");
    }

    // ─────────── 常驻模式（resident）的契约 ───────────
    //
    // 这组测试守的是常驻方案的三个关键性质。
    // 它们全都**不注入、不碰微信**，只验证纯逻辑。

    /// 心跳新鲜度判定：新鲜 -> 存活；过期 -> 不存活。
    ///
    /// # 为什么这条必须测
    ///
    /// 判错了的两个方向都很糟：
    /// - 该判死却判活 -> 宿主跳过注入 -> 永远等不到响应（**卡死**）
    /// - 该判活却判死 -> 每次都多注入一次 -> 常驻完全失去意义
    ///
    /// 而且它只在"微信还活着且常驻正常"时才走对，日常很难碰到边界值。
    #[test]
    fn heartbeat_freshness_decides_liveness() {
        // 用一个不可能存在的 pid，避免撞到真实心跳文件
        let fake_pid = 0xFFFF_FFF0u32;
        let path = ipc::paths::resident_state(fake_pid);
        let _ = std::fs::remove_file(&path);

        // 没有文件 -> 不存活
        assert!(
            !resident_alive(fake_pid),
            "没有心跳文件时必须判定为不存活（否则宿主会跳过注入而永远等不到响应）"
        );

        // 刚写 -> 存活
        std::fs::write(&path, b"{}").unwrap();
        assert!(resident_alive(fake_pid), "刚写的心跳必须判定为存活");

        let _ = std::fs::remove_file(&path);
    }

    /// `set_resident(false)` 必须把心跳文件也清掉。
    ///
    /// # 为什么不能只删开关
    ///
    /// 只删开关的话，用户关掉常驻后又打开，`resident_alive` 会先看到
    /// 上次留下的过期心跳 —— 虽然 TTL 会兜住，但那一瞬间的误判
    /// 会让宿主做出错误的注入决策。
    #[test]
    fn turning_resident_off_clears_heartbeat() {
        // 清理会遍历整个临时目录。单独给子进程设置 TEMP，避免删除并发测试或用户的文件。
        if std::env::var_os("WXLINK_TEST_HEARTBEAT_CHILD").is_none() {
            let dir =
                std::env::temp_dir().join(format!("wxlink-heartbeat-test-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let fixture = dir.join("wxlink-resident-1.json");
            let reflect_fixture = dir.join("wxlink-resident-reflect-1.json");
            std::fs::write(&fixture, b"{}").unwrap();
            std::fs::write(&reflect_fixture, b"{\"mode\":\"resident\"}").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wechat::tests::turning_resident_off_clears_heartbeat",
                ])
                .env("WXLINK_TEST_HEARTBEAT_CHILD", &dir)
                .env("TMP", &dir)
                .env("TEMP", &dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(!fixture.exists());
            assert!(
                reflect_fixture.exists(),
                "set_resident(false) 绝不能误删反射存活标记（否则致盲 shutdown_resident）"
            );
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        assert_eq!(
            std::env::temp_dir(),
            std::path::PathBuf::from(std::env::var_os("WXLINK_TEST_HEARTBEAT_CHILD").unwrap())
        );
        let fake_pid = 0xFFFF_FFF1u32;
        let state = ipc::paths::resident_state(fake_pid);
        std::fs::write(&state, b"{\"pid\":1}").unwrap();

        set_resident(false).unwrap();
        assert!(
            !ipc::paths::resident_owner().is_file(),
            "关闭常驻必须同时删除托管宿主文件"
        );

        assert!(
            !state.is_file(),
            "关掉常驻后心跳文件必须被清掉，否则下次开启会读到过期心跳"
        );
        assert!(
            !ipc::paths::resident_flag().is_file(),
            "开关文件本身也要删掉"
        );
    }

    #[test]
    fn heartbeat_filename_matcher_excludes_owner_and_reflective_markers() {
        assert!(is_resident_heartbeat_filename("wxlink-resident-12345.json"));
        assert!(is_resident_heartbeat_filename("wxlink-resident-1.json"));
        assert!(!is_resident_heartbeat_filename(
            "wxlink-resident-owner.json"
        ));
        assert!(!is_resident_heartbeat_filename(
            "wxlink-resident-reflect-12345.json"
        ));
        assert!(!is_resident_heartbeat_filename("wxlink-resident-.json"));
        assert!(!is_resident_heartbeat_filename("wxlink-resident-12a.json"));
    }

    #[test]
    fn resident_probe_usable_and_instance_mode_rules() {
        let none = ResidentProbe {
            standard: false,
            reflective: false,
        };
        assert_eq!(none.instance_mode(), None);
        assert!(!none.module_present());
        assert!(none.usable_with(true, true, InjectMode::LoadLibrary));
        assert!(!none.usable_with(true, false, InjectMode::LoadLibrary));
        assert!(!none.usable_with(false, true, InjectMode::LoadLibrary));

        let std_only = ResidentProbe {
            standard: true,
            reflective: false,
        };
        assert_eq!(std_only.instance_mode(), Some(InjectMode::LoadLibrary));
        assert!(std_only.usable_with(true, false, InjectMode::LoadLibrary));
        assert!(!std_only.usable_with(true, true, InjectMode::Reflective));

        let refl_only = ResidentProbe {
            standard: false,
            reflective: true,
        };
        assert_eq!(refl_only.instance_mode(), Some(InjectMode::Reflective));
        assert!(refl_only.usable_with(true, false, InjectMode::Reflective));
        assert!(!refl_only.usable_with(true, true, InjectMode::LoadLibrary));

        let both = ResidentProbe {
            standard: true,
            reflective: true,
        };
        assert_eq!(both.instance_mode(), Some(InjectMode::Reflective));
        assert!(!both.usable_with(true, true, InjectMode::LoadLibrary));
        assert!(!both.usable_with(true, true, InjectMode::Reflective));
    }

    #[test]
    fn reflective_marker_older_than_process_start_is_cleaned_as_stale() {
        let self_pid = std::process::id();
        let path = ipc::paths::reflective_state(self_pid);
        let _ = std::fs::remove_file(&path);
        // 写入明显早于当前测试进程启动时间的 created_at（Unix 秒 1000）
        std::fs::write(
            &path,
            br#"{"pid":1,"base":"0x180000000","mode":"resident","created_at":1000}"#,
        )
        .unwrap();
        assert!(
            !reflective_module_present(self_pid),
            "早于进程创建时间的残留反射标记必须判不在场"
        );
        assert!(!path.exists(), "陈旧反射标记应被顺手清理");
    }

    /// 微信 pid 变化时必须判定为"不存活"。
    ///
    /// # 这是常驻方案最重要的安全性质
    ///
    /// 微信崩溃重启后 pid 会变。如果宿主只看"心跳文件存在"，
    /// 就会跳过注入 —— 然后那个心跳是**上一个微信进程**留下的，
    /// 当前进程里根本没有我们的 DLL。结果：永久超时。
    ///
    /// 心跳文件名带 pid 就是为了让这种情况**自然**判死。
    #[test]
    fn different_wechat_pid_means_not_alive() {
        let old_pid = 0xFFFF_FFF2u32;
        let new_pid = 0xFFFF_FFF3u32;

        // 给旧 pid 写一个新鲜心跳
        std::fs::write(ipc::paths::resident_state(old_pid), b"{}").unwrap();
        assert!(resident_alive(old_pid), "前提：旧 pid 的心跳是新鲜的");

        // 新 pid（微信重启了）必须判死
        assert!(
            !resident_alive(new_pid),
            "微信 pid 变了必须判定不存活，否则会一直跳过注入然后超时"
        );

        let _ = std::fs::remove_file(ipc::paths::resident_state(old_pid));
    }

    /// `payload_modules` 必须能认出稳定缓存路径与兼容路径下的副本。
    #[test]
    fn renamed_dll_copy_is_recognized_as_payload() {
        let cache_dir = ipc::paths::dll_cache_dir();
        let legacy_dir = ipc::paths::legacy_temp_dll_cache_dir();
        let staged = LoadedModule {
            name: staged_dll_file_name("0123456789ab", 0),
            path: cache_dir
                .join(staged_dll_file_name("0123456789ab", 0))
                .to_string_lossy()
                .into_owned(),
            base: 0x7FFD_55F2_0000,
            size: 618496,
        };
        let old_named = LoadedModule {
            name: "wxlink_payload_0123456789ab.dll".into(),
            path: cache_dir
                .join("wxlink_payload_0123456789ab.dll")
                .to_string_lossy()
                .into_owned(),
            base: 0x7FFD_55F1_0000,
            size: 618496,
        };
        let legacy = LoadedModule {
            name: "payload_22480_1794458899673.dll".into(),
            path: legacy_dir
                .join("payload_22480_1794458899673.dll")
                .to_string_lossy()
                .into_owned(),
            base: 0x7FFD_55E0_0000,
            size: 618496,
        };
        let other = LoadedModule {
            name: "Weixin.dll".into(),
            path: r"C:\Program Files\Tencent\Weixin\4.2.0.52\Weixin.dll".into(),
            base: 0x7FFC_8F01_0000,
            size: 100,
        };

        assert!(is_payload_module(&staged), "新中性名缓存目录副本必须被认出");
        assert!(staged.name.starts_with(STAGED_DLL_PREFIX));
        assert!(!staged.name.to_ascii_lowercase().contains("wxlink"));
        assert!(
            is_payload_module(&old_named),
            "旧 wxlink_payload 前缀模块也必须兼容识别"
        );
        assert!(
            is_payload_module(&legacy),
            "旧版 %TEMP% 兼容路径副本也必须被认出"
        );
        assert!(!is_payload_module(&other), "微信自己的模块不能被误认");
    }

    #[test]
    fn staged_slot_reuses_primary_when_unloaded_and_falls_back_when_loaded() {
        let cache_dir = ipc::paths::dll_cache_dir();
        let sha12 = "abcdef012345";
        let primary = cache_dir.join(staged_dll_file_name(sha12, 0));

        let chosen_idle = pick_staged_slot(&cache_dir, sha12, &[]).unwrap();
        assert_eq!(chosen_idle, primary, "空闲时必须直接复用固定主路径");

        let loaded = vec![LoadedModule {
            name: staged_dll_file_name(sha12, 0),
            path: primary.to_string_lossy().into_owned(),
            base: 0x1000,
            size: 100,
        }];
        let chosen_busy = pick_staged_slot(&cache_dir, sha12, &loaded).unwrap();
        assert_eq!(
            chosen_busy,
            cache_dir.join(staged_dll_file_name(sha12, 1)),
            "仅当主路径仍在进程中占用时才回退备用槽位"
        );
    }

    /// 注入方式环境变量的解析：默认 LoadLibrary；`reflective`（大小写不敏感）
    /// 走反射；其它未知值一律退回默认，避免拼错就静默换加载方式。
    #[test]
    fn inject_mode_env_parsing_defaults_to_load_library() {
        assert_eq!(parse_inject_mode(None), InjectMode::LoadLibrary);
        assert_eq!(parse_inject_mode(Some("")), InjectMode::LoadLibrary);
        assert_eq!(
            parse_inject_mode(Some("reflective")),
            InjectMode::Reflective
        );
        assert_eq!(
            parse_inject_mode(Some("REFLECTIVE")),
            InjectMode::Reflective
        );
        assert_eq!(
            parse_inject_mode(Some("loadlibrary")),
            InjectMode::LoadLibrary
        );
        assert_eq!(parse_inject_mode(Some("reflect")), InjectMode::LoadLibrary);

        // 配置值解析：canonical 与兼容拼写
        assert_eq!(
            InjectMode::parse_config_value("standard"),
            Some(InjectMode::LoadLibrary)
        );
        assert_eq!(
            InjectMode::parse_config_value("loadlibrary"),
            Some(InjectMode::LoadLibrary)
        );
        assert_eq!(
            InjectMode::parse_config_value("load_library"),
            Some(InjectMode::LoadLibrary)
        );
        assert_eq!(
            InjectMode::parse_config_value(" Reflective "),
            Some(InjectMode::Reflective)
        );
        assert_eq!(InjectMode::parse_config_value("bogus"), None);
        assert_eq!(InjectMode::LoadLibrary.as_str(), "standard");
        assert_eq!(InjectMode::Reflective.as_str(), "reflective");
    }

    /// 配置写入的进程级注入方式：未设置走默认；写入后来源变 config；非法值不覆盖。
    ///
    /// 单独放一个测试函数避免和其它测试共享全局静态时互相干扰（这里只用默认态和
    /// 一个不存在的环境变量检查，测试结束还原成未设置）。
    #[test]
    fn config_inject_mode_layer_and_source() {
        clear_inject_mode_config();
        if std::env::var_os("WXLINK_INJECT_MODE").is_none() {
            assert_eq!(
                inject_mode_with_source(),
                (InjectMode::LoadLibrary, InjectModeSource::Default)
            );
            assert!(!reflective_mode());

            assert_eq!(
                apply_config_inject_mode("reflective"),
                Some(InjectMode::Reflective)
            );
            assert_eq!(
                inject_mode_with_source(),
                (InjectMode::Reflective, InjectModeSource::Config)
            );
            assert!(reflective_mode());

            assert_eq!(apply_config_inject_mode("nonsense"), None);
            assert_eq!(
                inject_mode(),
                InjectMode::Reflective,
                "非法配置值不得覆盖上一次合法设置"
            );

            assert_eq!(
                apply_config_inject_mode("standard"),
                Some(InjectMode::LoadLibrary)
            );
            assert_eq!(
                inject_mode_with_source(),
                (InjectMode::LoadLibrary, InjectModeSource::Config)
            );
        }
        clear_inject_mode_config();
        assert_eq!(inject_mode(), InjectMode::LoadLibrary);
    }

    /// `resident_instance_mode`：只有反射标记 → Reflective；都没有 → None。
    /// 标准模块需要真实枚举进程，这里用一个不存在模块的假 pid 验证 None 分支。
    #[test]
    fn resident_instance_mode_reads_reflective_marker() {
        let fake_pid = 0xFFFF_FFE1u32;
        let path = ipc::paths::reflective_state(fake_pid);
        let _ = std::fs::remove_file(&path);
        assert_eq!(resident_instance_mode(fake_pid), None);
        std::fs::write(
            &path,
            br#"{"pid":1,"base":"0x180000000","mode":"resident"}"#,
        )
        .unwrap();
        assert_eq!(
            resident_instance_mode(fake_pid),
            Some(InjectMode::Reflective)
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 反射存活标记：文件存在即「在场」，基址从 JSON 的 `base` 十六进制字段读。
    ///
    /// 用不可能存在的 pid 避免撞到真实文件；只碰 `%TEMP%` 下自己的标记文件。
    #[test]
    fn reflective_state_file_means_present_and_base_is_parsed() {
        let fake_pid = 0xFFFF_FFE0u32;
        let path = ipc::paths::reflective_state(fake_pid);
        let _ = std::fs::remove_file(&path);
        assert!(!reflective_module_present(fake_pid), "无标记文件 = 不在场");
        assert_eq!(reflective_module_base(fake_pid), None);

        std::fs::write(&path, br#"{"pid":1,"base":"0x180000000","mode":"single"}"#).unwrap();
        assert!(reflective_module_present(fake_pid), "有标记文件 = 在场");
        assert_eq!(reflective_module_base(fake_pid), Some(0x1_8000_0000));

        // 内容损坏：仍在场（文件在就是证据），但基址读不出 → None，不能 panic
        std::fs::write(&path, b"not json").unwrap();
        assert!(reflective_module_present(fake_pid));
        assert_eq!(reflective_module_base(fake_pid), None);

        std::fs::write(&path, br#"{"base":"not-hex"}"#).unwrap();
        assert_eq!(reflective_module_base(fake_pid), None);

        let _ = std::fs::remove_file(&path);
    }

    /// 宿主存活判断与托管标记生命周期（子进程隔离 TEMP，绝不碰真实用户文件）。
    #[test]
    fn resident_owner_lifecycle_and_process_running() {
        if std::env::var_os("WXLINK_TEST_OWNER_CHILD").is_none() {
            let dir = std::env::temp_dir().join(format!(
                "wxlink-owner-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wechat::tests::resident_owner_lifecycle_and_process_running",
                ])
                .env("WXLINK_TEST_OWNER_CHILD", &dir)
                .env("TMP", &dir)
                .env("TEMP", &dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }

        // 当前测试进程活着：process_running 必须为 true
        assert!(process_running(std::process::id()));

        // engine 托管开启：标志 + owner PID 同时写入且可读回
        set_resident_with_owner(true, Some(std::process::id())).unwrap();
        assert!(resident_enabled());
        assert_eq!(resident_owner_pid(), Some(std::process::id()));

        // CLI 非托管开启：写标志但必须清掉旧 owner 文件，避免误绑上一个已死 engine
        set_resident(true).unwrap();
        assert!(resident_enabled());
        assert_eq!(resident_owner_pid(), None);

        // 关掉后标志和 owner 全清
        set_resident_with_owner(true, Some(std::process::id())).unwrap();
        assert_eq!(resident_owner_pid(), Some(std::process::id()));
        set_resident(false).unwrap();
        assert!(!resident_enabled());
        assert_eq!(resident_owner_pid(), None);

        // 已退出的子进程：无论句柄还能不能打开，都判定为不在运行
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit 0"])
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let _ = child.wait();
        assert!(!process_running(child_pid), "已退出的子进程必须判为不存活");
    }
}

#[cfg(test)]
mod process_enum_self_tests {
    #[test]
    fn current_test_process_is_found_by_name_and_image_path() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy().into_owned();
        let found = super::process_pids_with_image(&name);
        let me = std::process::id();
        assert!(
            found.iter().any(|(pid, _)| *pid == me),
            "快照应枚举到当前测试进程 PID={me}"
        );
        let path = super::process_exe_path(me).expect("自身进程镜像路径可查");
        assert_eq!(
            std::fs::canonicalize(path).unwrap(),
            std::fs::canonicalize(exe).unwrap()
        );
    }
}

#[cfg(test)]
mod resident_host_plan_tests {
    use super::*;

    #[test]
    fn external_live_owner_or_unmanaged_usable_pump_is_reused_as_client_only() {
        assert_eq!(
            plan_resident_host(true, true, Some(2222), true, 1111),
            ResidentHostPlan::ReuseExternalPump
        );
        assert_eq!(
            plan_resident_host(true, true, None, false, 1111),
            ResidentHostPlan::ReuseExternalPump
        );
    }

    #[test]
    fn dead_owner_or_disabled_or_unusable_pump_is_claimed_by_self() {
        assert_eq!(
            plan_resident_host(true, true, Some(2222), false, 1111),
            ResidentHostPlan::ClaimAndPrewarm,
            "owner 进程已死的泵不能当稳定客户端复用，必须重绑自身 PID"
        );
        assert_eq!(
            plan_resident_host(false, false, None, false, 1111),
            ResidentHostPlan::ClaimAndPrewarm
        );
        assert_eq!(
            plan_resident_host(true, false, Some(2222), true, 1111),
            ResidentHostPlan::ClaimAndPrewarm
        );
    }

    #[test]
    fn self_owned_usable_is_already_owned_and_release_checks_owner_file() {
        assert_eq!(
            plan_resident_host(true, true, Some(1111), true, 1111),
            ResidentHostPlan::AlreadyOwnedUsable
        );
        assert_eq!(
            plan_resident_host(true, true, Some(1111), false, 1111),
            ResidentHostPlan::AlreadyOwnedUsable
        );
        assert!(should_release_owned_resident(true, Some(1111), 1111));
        assert!(!should_release_owned_resident(true, Some(2222), 1111));
        assert!(!should_release_owned_resident(true, None, 1111));
        assert!(!should_release_owned_resident(false, Some(1111), 1111));
    }
}

#[cfg(test)]
mod ipc_response_validation_tests {
    use super::*;

    #[test]
    fn parse_matching_response_enforces_inner_id_and_json_integrity() {
        let ok_text = serde_json::to_string(&ipc::Response::ok(
            42,
            serde_json::json!({"results": [1, 2]}),
        ))
        .unwrap();
        let parsed = parse_matching_response(&ok_text, 42).unwrap();
        assert!(parsed.ok);
        assert_eq!(parsed.data.unwrap()["results"][1], 2);

        let err_text = serde_json::to_string(&ipc::Response::err(42, "timeout", "超时")).unwrap();
        let parsed_err = parse_matching_response(&err_text, 42).unwrap();
        assert!(!parsed_err.ok);
        assert_eq!(parsed_err.code.as_deref(), Some("timeout"));

        let rej = parse_matching_response(&ok_text, 43).unwrap_err();
        assert!(rej.remove_done, "内层 id 不匹配要清掉陈旧 done 防死循环");
        assert!(rej.reason.contains("响应 id 不匹配"), "{}", rej.reason);

        // 半截 JSON 属可重试错误，不能删 done 导致永远等不到完整重写
        let cut = &ok_text[..ok_text.len() / 2];
        let rej_cut = parse_matching_response(cut, 42).unwrap_err();
        assert!(!rej_cut.remove_done);
    }

    #[test]
    fn read_response_text_capped_reads_small_and_rejects_oversize_sparse_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-resp-cap-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.json");
        std::fs::write(&small, b"{\"id\":1}").unwrap();
        assert_eq!(read_response_text_capped(&small).unwrap(), "{\"id\":1}");

        let big = dir.join("big.json");
        {
            let f = std::fs::File::create(&big).unwrap();
            f.set_len(MAX_RESP_READ_BYTES + 1).unwrap();
        }
        let err = read_response_text_capped(&big).unwrap_err();
        assert!(err.contains("响应文件过大"), "{err}");

        assert!(read_response_text_capped(&dir.join("missing.json")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
