//! 反射加载器（`inject.exe --reflective`）：不经过 `LoadLibrary` 把 DLL 映射进目标进程。
//!
//! # 为什么需要它
//!
//! `LoadLibrary` 注入会让模块出现在 PEB 的 `InLoadOrder` / `InMemoryOrder` /
//! `InInitializationOrder` 三条链表及 `CreateToolhelp32Snapshot` 的模块表里，
//! 任何模块枚举都能看到 `wxlink_payload_<sha>.dll` 以及加载后的同路径 DLL
//! 特征。反射加载把镜像手工映射进目标进程的私有内存，不留下模块记录。
//!
//! # 映射步骤（与标准反射加载器同构）
//!
//! 1. 读 DLL 文件，在本地构造内存镜像（头 + 各节按 `VirtualAddress` 摆好）；
//! 2. `VirtualAllocEx` 分配 `SizeOfImage`（优先尝试首选基址）；
//! 3. 应用 `IMAGE_REL_BASED_DIR64` 重定位（delta = 远端基址 - 首选基址）；
//! 4. 解析导入表：在**本进程** `LoadLibraryA` + `GetProcAddress` 得到地址写进 IAT。
//!    系统 DLL（kernel32/ntdll/oleaut32/bcryptprimitives 与 api-set 转发目标）在
//!    Windows 的跨进程 ASLR 下基址一致，本进程解析出的地址在目标进程同样有效；
//! 5. 处理静态 TLS：枚举目标进程现有静态 TLS 索引的最大值 `max`，令
//!    `K = max + 64`，把镜像里 `_tls_index` 改成 `K`、导出配置块
//!    `AUX_RT_CONFIG` 写成 `{MAGIC, K, max+1, 0}`。payload 的每个
//!    线程由它自己把 `gs:[0x58]` 切到私有向量并填 `[K]`（见 payload 的
//!    `reflective.rs`），加载器不需要替它维护线程 TLS；
//! 6. 整块 `WriteProcessMemory`，再按节特性 `VirtualProtectEx` 设置 RW/RX/RO；
//! 7. `CreateRemoteThread` 调到导出的 `aux_rt_boot(base)`：在目标进程里
//!    注册 `.pdata`（`RtlAddFunctionTable`，保证异常展开/`RtlLookupFunctionEntry`
//!    能找到函数）、切入口线程 TLS、调 CRT 入口（DllMain 起 worker）。
//!
//! 入口线程返回后 payload 的 worker 继续干活；单次/常驻的卸载由 payload 自己完成。
//!
//! # 为什么不在加载器里逐节分配
//!
//! 一次 `VirtualAllocEx` 拿到连续 `SizeOfImage` 后逐节 `VirtualProtectEx` 就够了，
//! 并且镜像内所有 RIP 相对寻址、重定位后的绝对地址、`RtlAddFunctionTable` 的
//! 基址都落在同一块连续区域，最接近真实加载器行为。逐节 `VirtualAlloc` 会让
//! 节间出现空洞，也更容易被内存扫描识别为拼接块。

use std::ffi::c_void;
use std::path::Path;

use windows::core::PCSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, VirtualProtectEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS,
    PAGE_READONLY, PAGE_READWRITE,
};
use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleInformation, MODULEINFO};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, WaitForSingleObject,
};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};

pub use wxlink_ipc::reflective_abi::{
    BOOT_ERR_CONTROL_ALLOC, BOOT_ERR_PDATA, BOOT_ERR_PE_HEADER, BOOT_ERR_TLS_INIT,
    BOOT_EXPORT_NAME, BOOT_OK, CONFIG_EXPORT_NAME, REFLECTIVE_MAGIC,
};

/// 新 TLS 索引与目标现有最大值之间的间隙：留出之后新加载静态 TLS 模块的余量，
/// 防止它们的索引很快撞上我们固定占用的 `K`。
const TLS_INDEX_GAP: u32 = 64;

const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

/// 合理静态 TLS 索引上限（超过说明读到了异常/损坏的 TLS 字段，避免按错误值分配数 GB 向量）。
const MAX_REASONABLE_TLS_INDEX: u32 = 0x10_000;

const MAX_MODULES: usize = 4096;

/// 反射加载失败原因（给日志用）。
#[derive(Debug)]
pub struct LoadError(pub String);

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err(msg: impl Into<String>) -> LoadError {
    LoadError(msg.into())
}

// ───────────── 文件侧 PE 解析（纯字节操作，便于单测） ─────────────

#[derive(Debug, Clone)]
pub struct Section {
    pub va: u32,
    pub vsize: u32,
    pub raw: u32,
    pub raw_size: u32,
    pub characteristics: u32,
}

#[derive(Debug, Clone)]
pub struct PeFile {
    pub bytes: Vec<u8>,
    pub image_base: u64,
    pub size_of_image: usize,
    pub size_of_headers: usize,
    pub entry_rva: u32,
    pub sections: Vec<Section>,
    pub reloc_rva: u32,
    pub reloc_size: u32,
    pub import_rva: u32,
    pub import_size: u32,
    pub tls_rva: u32,
    pub export_rva: u32,
    pub export_size: u32,
}

fn rd_u16(b: &[u8], off: usize) -> Result<u16, LoadError> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| err(format!("PE 越界读 u16 @{off:#x}")))
}
fn rd_u32(b: &[u8], off: usize) -> Result<u32, LoadError> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| err(format!("PE 越界读 u32 @{off:#x}")))
}
fn rd_u64(b: &[u8], off: usize) -> Result<u64, LoadError> {
    let s = b
        .get(off..off + 8)
        .ok_or_else(|| err(format!("PE 越界读 u64 @{off:#x}")))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

impl PeFile {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, LoadError> {
        if rd_u16(&bytes, 0)? != 0x5A4D {
            return Err(err("不是 MZ 文件"));
        }
        let e_lfanew = rd_u32(&bytes, 0x3c)? as usize;
        if rd_u32(&bytes, e_lfanew)? != 0x0000_4550 {
            return Err(err("缺少 PE 签名"));
        }
        let fh = e_lfanew + 4;
        let nsec = rd_u16(&bytes, fh + 2)? as usize;
        let opt_size = rd_u16(&bytes, fh + 16)? as usize;
        let opt = fh + 20;
        if rd_u16(&bytes, opt)? != 0x20B {
            return Err(err("只支持 PE32+（x64）"));
        }
        let entry_rva = rd_u32(&bytes, opt + 16)?;
        let image_base = rd_u64(&bytes, opt + 24)?;
        let size_of_image = rd_u32(&bytes, opt + 56)? as usize;
        let size_of_headers = rd_u32(&bytes, opt + 60)? as usize;
        let dd = opt + 112;
        if opt_size < 112 {
            return Err(err("可选头太短，没有数据目录"));
        }
        let dir = |i: usize| -> Result<(u32, u32), LoadError> {
            if opt_size < 112 + (i + 1) * 8 {
                return Ok((0, 0));
            }
            Ok((rd_u32(&bytes, dd + i * 8)?, rd_u32(&bytes, dd + i * 8 + 4)?))
        };
        let (reloc_rva, reloc_size) = dir(5)?;
        let (import_rva, import_size) = dir(1)?;
        let (tls_rva, _) = dir(9)?;
        let (export_rva, export_size) = dir(0)?;

        let sec_off = opt + opt_size;
        let mut sections = Vec::with_capacity(nsec);
        for i in 0..nsec {
            let o = sec_off + i * 40;
            if o + 40 > bytes.len() {
                return Err(err("节表越界"));
            }
            let vsize = rd_u32(&bytes, o + 8)?;
            let va = rd_u32(&bytes, o + 12)?;
            let raw_size = rd_u32(&bytes, o + 16)?;
            let raw = rd_u32(&bytes, o + 20)?;
            let characteristics = rd_u32(&bytes, o + 36)?;
            sections.push(Section {
                va,
                vsize,
                raw,
                raw_size,
                characteristics,
            });
        }
        if size_of_image == 0 || size_of_image > 256 * 1024 * 1024 {
            return Err(err(format!("SizeOfImage 异常: {size_of_image}")));
        }
        Ok(Self {
            bytes,
            image_base,
            size_of_image,
            size_of_headers,
            entry_rva,
            sections,
            reloc_rva,
            reloc_size,
            import_rva,
            import_size,
            tls_rva,
            export_rva,
            export_size,
        })
    }

    /// 构造内存镜像：头 + 各节按 VirtualAddress 摆放（节间空洞与未初始化尾部为 0）。
    pub fn map_image(&self) -> Result<Vec<u8>, LoadError> {
        let mut img = vec![0u8; self.size_of_image];
        if self.size_of_headers > self.size_of_image {
            return Err(err(format!(
                "SizeOfHeaders({:#x}) 大于 SizeOfImage({:#x})",
                self.size_of_headers, self.size_of_image
            )));
        }
        let hdr = self.size_of_headers.min(self.bytes.len());
        img[..hdr].copy_from_slice(&self.bytes[..hdr]);
        for s in &self.sections {
            if s.raw_size == 0 || s.raw == 0 {
                continue;
            }
            let src = s.raw as usize;
            let n = s.raw_size as usize;
            if src + n > self.bytes.len() {
                return Err(err(format!("节原始数据越界: raw={src:#x} n={n:#x}")));
            }
            let dst = s.va as usize;
            let copy_n = n.min(s.vsize as usize);
            if dst + copy_n > img.len() {
                return Err(err(format!("节虚拟地址越界: va={dst:#x} n={copy_n:#x}")));
            }
            img[dst..dst + copy_n].copy_from_slice(&self.bytes[src..src + copy_n]);
        }
        Ok(img)
    }

    /// 导出表查找：按名字返回 RVA（跳过指向导出目录内的 forwarded export）。
    pub fn export_rva_of(&self, img: &[u8], name: &str) -> Option<u32> {
        if self.export_rva == 0 || self.export_size == 0 {
            return None;
        }
        let e = self.export_rva as usize;
        let esz = self.export_size as usize;
        let e_end = e.checked_add(esz)?;
        if esz < 40 || e_end > img.len() {
            return None;
        }
        let n_names = rd_u32(img, e + 24).ok()? as usize;
        let addr_funcs = rd_u32(img, e + 28).ok()? as usize;
        let addr_names = rd_u32(img, e + 32).ok()? as usize;
        let addr_ords = rd_u32(img, e + 36).ok()? as usize;
        for i in 0..n_names {
            let nr = rd_u32(img, addr_names + i * 4).ok()? as usize;
            if nr >= img.len() {
                continue;
            }
            let end = img[nr..]
                .iter()
                .position(|&c| c == 0)
                .map(|p| nr + p)
                .unwrap_or(img.len());
            if &img[nr..end] == name.as_bytes() {
                let ord = rd_u16(img, addr_ords + i * 2).ok()? as usize;
                let fr = rd_u32(img, addr_funcs + ord * 4).ok()?;
                let fr_u = fr as usize;
                if fr_u >= e && fr_u < e_end {
                    // 转发导出不是镜像内函数/数据 RVA，不能直接当入口点用。
                    return None;
                }
                return Some(fr);
            }
        }
        None
    }

    /// 应用 DIR64 重定位（`delta = remote_base - image_base`）。
    pub fn apply_relocations(&self, img: &mut [u8], delta: i64) -> Result<(), LoadError> {
        if delta == 0 || self.reloc_rva == 0 || self.reloc_size == 0 {
            return Ok(());
        }
        let mut p = self.reloc_rva as usize;
        let end = p.saturating_add(self.reloc_size as usize).min(img.len());
        while p + 8 <= end {
            let page = rd_u32(img, p)? as usize;
            let blk = rd_u32(img, p + 4)? as usize;
            if blk < 8 || blk > end - p {
                return Err(err(format!("重定位块大小异常: {blk}（剩余 {}）", end - p)));
            }
            let n = (blk - 8) / 2;
            for i in 0..n {
                let e = rd_u16(img, p + 8 + i * 2)?;
                let typ = e >> 12;
                let off = (e & 0xfff) as usize;
                match typ {
                    0 => {} // IMAGE_REL_BASED_ABSOLUTE：对齐填充
                    10 => {
                        let at = page + off;
                        if at + 8 > img.len() {
                            return Err(err(format!("重定位目标越界: {at:#x}")));
                        }
                        let v = rd_u64(img, at)?;
                        let nv = v.wrapping_add(delta as u64);
                        img[at..at + 8].copy_from_slice(&nv.to_le_bytes());
                    }
                    other => {
                        return Err(err(format!("不支持的重定位类型 {other}")));
                    }
                }
            }
            p += blk;
        }
        Ok(())
    }

    /// 解析导入表，把每个函数地址写进镜像 IAT。
    ///
    /// 用本进程 `LoadLibraryA` + `GetProcAddress`：系统 DLL 与 api-set 目标在
    /// 各进程基址一致（跨进程共享 ASLR），解析结果在目标进程同样有效。
    /// 若提供 `target_ranges`（目标进程已映射模块 `[base, base + size)` 区间），
    /// 则逐项校验解析出的函数地址确实落在目标进程已映射模块内，避免调用未加载 DLL 崩进程。
    pub fn resolve_imports(
        &self,
        img: &mut [u8],
        target_ranges: Option<&[(usize, usize)]>,
    ) -> Result<(), LoadError> {
        if self.import_rva == 0 || self.import_size == 0 {
            return Ok(());
        }
        let mut p = self.import_rva as usize;
        loop {
            if p + 20 > img.len() {
                return Err(err("导入描述符越界"));
            }
            let orig_first = rd_u32(img, p)? as usize;
            let name_rva = rd_u32(img, p + 12)? as usize;
            let first = rd_u32(img, p + 16)? as usize;
            if orig_first == 0 && name_rva == 0 && first == 0 {
                break;
            }
            let dll_name = cstr_at_nul(img, name_rva)?;
            let hmod = unsafe { LoadLibraryA(PCSTR(img[name_rva..].as_ptr())) }
                .map_err(|e| err(format!("LoadLibraryA({dll_name}) 失败: {e}")))?;
            let mut t = if orig_first != 0 { orig_first } else { first };
            let mut i = 0usize;
            loop {
                let thunk = rd_u64(img, t)?;
                if thunk == 0 {
                    break;
                }
                let slot = first
                    .checked_add(i.saturating_mul(8))
                    .ok_or_else(|| err("IAT 槽溢出"))?;
                if slot + 8 > img.len() {
                    return Err(err("IAT 槽越界"));
                }
                let (label, addr): (String, u64) = if (thunk >> 63) != 0 {
                    // 按序号导入：GetProcAddress 的 lpProcName 低 16 位是序号、高位为 0
                    let ord = (thunk & 0xffff) as usize;
                    let p = unsafe { GetProcAddress(hmod, PCSTR(ord as *const u8)) };
                    match p {
                        Some(f) => (format!("{dll_name}#{ord}"), f as usize as u64),
                        None => {
                            return Err(err(format!("找不到 {dll_name} 序号 {ord}")));
                        }
                    }
                } else {
                    // IMAGE_IMPORT_BY_NAME 布局：2 字节 Hint 后跟 NUL 结尾函数名
                    let thunk_u = usize::try_from(thunk).map_err(|_| err("导入名称 thunk 越界"))?;
                    let name_off = thunk_u
                        .checked_add(2)
                        .ok_or_else(|| err("导入名称偏移溢出"))?;
                    let nm = cstr_at_nul(img, name_off)?;
                    let p = unsafe { GetProcAddress(hmod, PCSTR(img[name_off..].as_ptr())) };
                    match p {
                        Some(f) => (format!("{dll_name}!{nm}"), f as usize as u64),
                        None => {
                            return Err(err(format!("找不到 {dll_name}!{nm}")));
                        }
                    }
                };
                if let Some(ranges) = target_ranges {
                    let a = addr as usize;
                    if !contains_addr_sorted(ranges, a) {
                        return Err(err(format!(
                            "导入 {label} 的地址 {addr:#x} 不在目标进程已映射模块范围内（目标未加载对应 DLL）"
                        )));
                    }
                }
                img[slot..slot + 8].copy_from_slice(&addr.to_le_bytes());
                i += 1;
                t = t.checked_add(8).ok_or_else(|| err("导入 thunk 偏移溢出"))?;
            }
            p += 20;
        }
        Ok(())
    }

    /// 文件内 RVA → 文件偏移（按节表换算；不在任何节内返回 None）。
    pub fn rva_to_file_off(&self, rva: usize) -> Option<usize> {
        if rva < self.size_of_headers {
            return Some(rva);
        }
        for s in &self.sections {
            let va = s.va as usize;
            let span = (s.vsize.max(s.raw_size)) as usize;
            if rva >= va && rva < va + span {
                let delta = rva - va;
                if delta < s.raw_size as usize {
                    return Some(s.raw as usize + delta);
                }
                return None; // 落在未初始化尾部
            }
        }
        None
    }

    /// 读出文件里 TLS 目录的 `AddressOfIndex` 相对地址（RVA）与模板长度。
    ///
    /// 必须在重定位应用之前读（此时目录里存的是首选基址 + RVA 的 VA）；
    /// 我们只做「VA - ImageBase = RVA」换算，所以要求目录里的指针已按首选基址写好，
    /// 这在链接器产物里恒成立。
    pub fn tls_index_field_rva(&self) -> Option<u32> {
        if self.tls_rva == 0 {
            return None;
        }
        let off = self.rva_to_file_off(self.tls_rva as usize)?;
        let addr_index = rd_u64(&self.bytes, off + 16).ok()?;
        let rva = addr_index.checked_sub(self.image_base)?;
        u32::try_from(rva).ok()
    }

    pub fn tls_template_len(&self) -> usize {
        if self.tls_rva == 0 {
            return 0;
        }
        let Some(off) = self.rva_to_file_off(self.tls_rva as usize) else {
            return 0;
        };
        let (Ok(start), Ok(end)) = (rd_u64(&self.bytes, off), rd_u64(&self.bytes, off + 8)) else {
            return 0;
        };
        end.saturating_sub(start) as usize
    }
}

fn cstr_at_nul(img: &[u8], rva: usize) -> Result<String, LoadError> {
    let rest = img
        .get(rva..)
        .ok_or_else(|| err(format!("字符串 RVA 越界: {rva:#x}")))?;
    let end = rest
        .iter()
        .position(|&c| c == 0)
        .ok_or_else(|| err(format!("字符串 RVA {rva:#x} 缺少 NUL 终止符")))?;
    Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
}

// ───────────── 目标进程侧操作 ─────────────

/// 枚举目标进程所有模块（按 `need` 自动扩容，避免超过 4096 时静默截断）。
fn enum_target_modules(hproc: HANDLE) -> Result<Vec<HMODULE>, LoadError> {
    let mut cap = MAX_MODULES;
    loop {
        let mut mods = vec![HMODULE::default(); cap];
        let mut need = 0u32;
        let bytes = (mods.len() * std::mem::size_of::<HMODULE>()) as u32;
        unsafe {
            EnumProcessModules(hproc, mods.as_mut_ptr(), bytes, &mut need)
                .map_err(|e| err(format!("EnumProcessModules 失败: {e}")))?;
        }
        let need_cnt = need as usize / std::mem::size_of::<HMODULE>();
        if need_cnt <= mods.len() || cap >= 65536 {
            mods.truncate(need_cnt.min(mods.len()));
            return Ok(mods);
        }
        cap = need_cnt.next_power_of_two().min(65536);
    }
}

/// 在已按起始地址升序排列的 `[start, end)` 区间内二分判断地址是否落入已映射模块。
#[inline]
fn contains_addr_sorted(ranges: &[(usize, usize)], addr: usize) -> bool {
    let idx = ranges.partition_point(|&(b, _)| b <= addr);
    idx > 0 && addr < ranges[idx - 1].1
}

/// 枚举目标进程现有静态 TLS 索引最大值及所有已映射模块的地址区间 `[base, base + size)`（按起始地址排序）。
fn inspect_target_modules(hproc: HANDLE) -> Result<(u32, Vec<(usize, usize)>), LoadError> {
    let mods = enum_target_modules(hproc)?;
    let mut max_idx: u32 = 0;
    let mut tls_mods = 0u32;
    let mut ranges = Vec::with_capacity(mods.len());
    for m in &mods {
        let base = m.0 as usize;
        if base == 0 {
            continue;
        }
        let mut info = MODULEINFO::default();
        if unsafe {
            GetModuleInformation(
                hproc,
                *m,
                &mut info,
                std::mem::size_of::<MODULEINFO>() as u32,
            )
        }
        .is_ok()
            && info.SizeOfImage > 0
        {
            let b = info.lpBaseOfDll as usize;
            if let Some(end) = b.checked_add(info.SizeOfImage as usize) {
                ranges.push((b, end));
            }
        }
        let Some(idx) = read_module_tls_index(hproc, base) else {
            continue;
        };
        if idx > MAX_REASONABLE_TLS_INDEX {
            return Err(err(format!(
                "目标模块 0x{base:X} 的静态 TLS 索引异常大: {idx}（上限 {MAX_REASONABLE_TLS_INDEX}）"
            )));
        }
        tls_mods += 1;
        if idx > max_idx {
            max_idx = idx;
        }
    }
    ranges.sort_unstable_by_key(|&(b, _)| b);
    Ok((if tls_mods == 0 { 0 } else { max_idx }, ranges))
}

/// 枚举目标进程现有静态 TLS 索引最大值。
#[allow(dead_code)]
pub fn target_max_static_tls_index(hproc: HANDLE) -> Result<u32, LoadError> {
    inspect_target_modules(hproc).map(|(max_idx, _)| max_idx)
}

fn rpm(hproc: HANDLE, addr: usize, buf: &mut [u8]) -> bool {
    let mut got = 0usize;
    let ok = unsafe {
        ReadProcessMemory(
            hproc,
            addr as *const c_void,
            buf.as_mut_ptr().cast(),
            buf.len(),
            Some(&mut got),
        )
        .is_ok()
    };
    ok && got == buf.len()
}

fn read_module_tls_index(hproc: HANDLE, base: usize) -> Option<u32> {
    let mut hdr = [0u8; 0x400];
    if !rpm(hproc, base, &mut hdr) {
        return None;
    }
    if u16::from_le_bytes([hdr[0], hdr[1]]) != 0x5A4D {
        return None;
    }
    let e_lfanew = u32::from_le_bytes([hdr[0x3c], hdr[0x3d], hdr[0x3e], hdr[0x3f]]) as usize;
    const NT_LEN: usize = 0x120;
    let mut nt = [0u8; NT_LEN];
    if e_lfanew.checked_add(NT_LEN).is_some_and(|e| e <= hdr.len()) {
        nt.copy_from_slice(&hdr[e_lfanew..e_lfanew + NT_LEN]);
    } else if !rpm(hproc, base.checked_add(e_lfanew)?, &mut nt) {
        return None;
    }
    if &nt[0..4] != b"PE\0\0" {
        return None;
    }
    if u16::from_le_bytes([nt[24], nt[25]]) != 0x20B {
        return None;
    }
    let num_dirs = u32::from_le_bytes([nt[24 + 108], nt[24 + 109], nt[24 + 110], nt[24 + 111]]);
    if num_dirs <= 9 {
        return None;
    }
    let tls_rva = u32::from_le_bytes([
        nt[24 + 112 + 9 * 8],
        nt[25 + 112 + 9 * 8],
        nt[26 + 112 + 9 * 8],
        nt[27 + 112 + 9 * 8],
    ]) as usize;
    if tls_rva == 0 {
        return None;
    }
    let mut dir = [0u8; 40];
    if !rpm(hproc, base + tls_rva, &mut dir) {
        return None;
    }
    let addr_index = u64::from_le_bytes([
        dir[16], dir[17], dir[18], dir[19], dir[20], dir[21], dir[22], dir[23],
    ]) as usize;
    if addr_index == 0 {
        return None;
    }
    let mut idx = [0u8; 4];
    if !rpm(hproc, addr_index, &mut idx) {
        return None;
    }
    Some(u32::from_le_bytes(idx))
}

fn section_protection(ch: u32) -> PAGE_PROTECTION_FLAGS {
    let exec = ch & IMAGE_SCN_MEM_EXECUTE != 0;
    let read = ch & IMAGE_SCN_MEM_READ != 0;
    let write = ch & IMAGE_SCN_MEM_WRITE != 0;
    match (exec, read, write) {
        (true, true, true) => PAGE_EXECUTE_READWRITE,
        (true, true, false) => PAGE_EXECUTE_READ,
        (true, false, _) => PAGE_EXECUTE,
        (false, true, true) => PAGE_READWRITE,
        (false, true, false) => PAGE_READONLY,
        _ => PAGE_NOACCESS,
    }
}

/// 远端镜像内存 RAII 守卫：在入口线程确认接管镜像前，任何错误返回都自动 `VirtualFreeEx`。
struct RemoteImageGuard {
    hproc: HANDLE,
    base: *mut c_void,
}

impl RemoteImageGuard {
    fn disarm(&mut self) {
        self.base = std::ptr::null_mut();
    }
}

impl Drop for RemoteImageGuard {
    fn drop(&mut self) {
        if !self.base.is_null() {
            unsafe {
                let _ = VirtualFreeEx(self.hproc, self.base, 0, MEM_RELEASE);
            }
            self.base = std::ptr::null_mut();
        }
    }
}

/// 反射注入主流程：映射、重定位、导入、TLS 配置、保护位、启动入口。
///
/// 成功返回远端镜像基址。
pub fn reflective_inject(hproc: HANDLE, dll_path: &Path) -> Result<usize, LoadError> {
    let bytes = std::fs::read(dll_path)
        .map_err(|e| err(format!("读取 DLL 失败 {}: {e}", dll_path.display())))?;
    let pe = PeFile::parse(bytes)?;
    let mut img = pe.map_image()?;

    // 导出名检查：没有这些导出说明不是支持反射加载的 payload 构建
    let boot_rva = pe.export_rva_of(&img, BOOT_EXPORT_NAME).ok_or_else(|| {
        err(format!(
            "DLL 缺少导出 {BOOT_EXPORT_NAME}（不是反射适配版 payload）"
        ))
    })?;
    let cfg_rva = pe
        .export_rva_of(&img, CONFIG_EXPORT_NAME)
        .ok_or_else(|| err(format!("DLL 缺少导出 {CONFIG_EXPORT_NAME}")))?;
    let tls_field = pe
        .tls_index_field_rva()
        .ok_or_else(|| err("DLL 没有 TLS 目录（反射加载需要静态 TLS）"))?;
    if pe.entry_rva == 0 || pe.entry_rva as usize >= pe.size_of_image {
        return Err(err(format!("入口点 RVA 异常: {:#x}", pe.entry_rva)));
    }
    for s in &pe.sections {
        let end = (s.va as usize)
            .checked_add(s.vsize as usize)
            .ok_or_else(|| err(format!("节范围溢出: va={:#x} vsize={:#x}", s.va, s.vsize)))?;
        if end > pe.size_of_image {
            return Err(err(format!(
                "节范围超出 SizeOfImage: va={:#x} vsize={:#x} size_of_image={:#x}",
                s.va, s.vsize, pe.size_of_image
            )));
        }
    }
    // 模板非空说明 payload 依赖 TLS 模板初始化；当前实现只拷贝模板字节，
    // 若某天模板变长到异常值直接拒绝，避免在目标进程里按错误长度拷贝。
    if pe.tls_template_len() > 0x10000 {
        return Err(err(format!("TLS 模板异常大: {}", pe.tls_template_len())));
    }

    // 1) 分配远端内存，优先首选基址
    let mut remote = unsafe {
        VirtualAllocEx(
            hproc,
            Some(pe.image_base as *const c_void),
            pe.size_of_image,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote.is_null() {
        remote = unsafe {
            VirtualAllocEx(
                hproc,
                None,
                pe.size_of_image,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
    }
    if remote.is_null() {
        return Err(err(format!("VirtualAllocEx 失败 GLE={}", unsafe {
            windows::Win32::Foundation::GetLastError().0
        })));
    }
    let mut guard = RemoteImageGuard {
        hproc,
        base: remote,
    };
    let remote_base = remote as usize;
    let delta = remote_base.wrapping_sub(pe.image_base as usize) as i64;

    // 2) 检查目标模块（TLS 最大索引 + 已映射地址范围）
    let (max_idx, target_ranges) = inspect_target_modules(hproc)?;

    // 3) 重定位 + 导入解析（本地镜像上完成，并校验每个 IAT 地址都在目标已映射模块内）
    pe.apply_relocations(&mut img, delta)?;
    pe.resolve_imports(&mut img, Some(&target_ranges))?;

    // 4) TLS 索引：K = 目标现有最大静态 TLS 索引 + 间隙；写到 _tls_index 与配置块
    let k = max_idx.saturating_add(TLS_INDEX_GAP);
    let copy_count = max_idx.saturating_add(1);
    let tf = tls_field as usize;
    if tf + 4 > img.len() {
        return Err(err("_tls_index 字段越界"));
    }
    img[tf..tf + 4].copy_from_slice(&k.to_le_bytes());
    let cr = cfg_rva as usize;
    if cr + 32 > img.len() {
        return Err(err("配置导出越界"));
    }
    for (i, v) in [REFLECTIVE_MAGIC, k as u64, copy_count as u64, 0u64]
        .into_iter()
        .enumerate()
    {
        img[cr + i * 8..cr + i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }

    // 5) 整块写入远端
    let mut wrote = 0usize;
    unsafe {
        WriteProcessMemory(
            hproc,
            remote,
            img.as_ptr().cast(),
            img.len(),
            Some(&mut wrote),
        )
    }
    .map_err(|e| err(format!("WriteProcessMemory 失败: {e}")))?;
    if wrote != img.len() {
        return Err(err(format!(
            "WriteProcessMemory 不完整 {wrote}/{}",
            img.len()
        )));
    }

    // 6) 按节设置保护位（头只读；节按 E/R/W 特性）
    {
        let mut old = PAGE_PROTECTION_FLAGS(0);
        let hdr_len = pe.size_of_headers.min(pe.size_of_image);
        if hdr_len > 0 {
            unsafe { VirtualProtectEx(hproc, remote, hdr_len, PAGE_READONLY, &mut old) }
                .map_err(|e| err(format!("VirtualProtectEx(头) 失败: {e}")))?;
        }
        for s in &pe.sections {
            if s.vsize == 0 {
                continue;
            }
            let p = unsafe {
                VirtualProtectEx(
                    hproc,
                    (remote_base + s.va as usize) as *const c_void,
                    s.vsize as usize,
                    section_protection(s.characteristics),
                    &mut old,
                )
            };
            if let Err(e) = p {
                return Err(err(format!("VirtualProtectEx(节 {:#x}) 失败: {e}", s.va)));
            }
        }
    }

    // 7) 启动远端线程：aux_rt_boot(base) 返回 0 表示成功
    let start = remote_base + boot_rva as usize;
    let th = unsafe {
        CreateRemoteThread(
            hproc,
            None,
            0,
            Some(std::mem::transmute::<
                usize,
                unsafe extern "system" fn(*mut c_void) -> u32,
            >(start)),
            Some(remote_base as *const c_void),
            0,
            None,
        )
    }
    .map_err(|e| err(format!("CreateRemoteThread 失败: {e}")))?;

    let wr = unsafe { WaitForSingleObject(th, 60_000) };
    let mut exit_code = 0u32;
    let exit_ok = unsafe { GetExitCodeThread(th, &mut exit_code).is_ok() };
    unsafe {
        let _ = CloseHandle(th);
    }
    if wr != WAIT_OBJECT_0 {
        // 超时时远程线程可能仍在执行镜像代码，绝不能释放远端镜像。
        guard.disarm();
        return Err(err(format!("等待反射入口线程超时 wr={}", wr.0)));
    }
    if !exit_ok {
        // GetExitCodeThread 失败时 exit_code 仍是初始 0（BOOT_OK），绝不能误判成功；
        // 保守解除 guard 不释放远端镜像（worker 可能已经启动）。
        guard.disarm();
        return Err(err(format!(
            "读取反射入口线程退出码失败（镜像基址=0x{remote_base:X}）"
        )));
    }
    if exit_code != BOOT_OK {
        // 2/3/4/5 保证没有启动 worker 线程，由 guard 在函数返回时自动 VirtualFreeEx。
        // 1 可能是已进入 DllMain 后返回 false（worker 可能在跑），保守不释放。
        if !matches!(
            exit_code,
            BOOT_ERR_PDATA | BOOT_ERR_PE_HEADER | BOOT_ERR_CONTROL_ALLOC | BOOT_ERR_TLS_INIT
        ) {
            guard.disarm();
        }
        return Err(err(format!(
            "反射入口返回失败 exitCode={exit_code}（1=入口返回 false，2=RtlAddFunctionTable 失败，3=PE 头无效，4=控制页分配失败，5=TLS 初始化失败；镜像基址=0x{remote_base:X} delta={delta:#x}）"
        )));
    }
    // 入口成功：镜像生命周期已移交给 payload 自己（worker 退出时由共享 stub 释放）。
    guard.disarm();
    Ok(remote_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个最小可用的 PE32+ 文件（文件布局 = 虚拟布局，单节 .text：
    /// va=0x1000, raw=0x400, vsize=raw_size=0x3000）。只填解析器关心的字段。
    ///
    /// 节内偏移 `off`（相对 .text 起始）与文件偏移 `0x400 + off` 一一对应，
    /// 所以 `body` 里直接按节内偏移写测试数据。
    struct PeBuilder {
        image_base: u64,
        size_of_image: u32,
        entry_rva: u32,
        characteristics: u32,
    }

    impl PeBuilder {
        fn new() -> Self {
            Self {
                image_base: 0x1_8000_0000,
                size_of_image: 0x5000,
                entry_rva: 0x1234,
                characteristics: super::IMAGE_SCN_MEM_EXECUTE
                    | super::IMAGE_SCN_MEM_READ
                    | super::IMAGE_SCN_MEM_WRITE,
            }
        }

        fn build(&self, body: &[u8]) -> Vec<u8> {
            let mut b = vec![0u8; 0x400 + 0x3000];
            b[0..2].copy_from_slice(b"MZ");
            let e_lfanew = 0x80usize;
            b[0x3c..0x40].copy_from_slice(&(e_lfanew as u32).to_le_bytes());
            b[e_lfanew..e_lfanew + 4].copy_from_slice(b"PE\0\0");
            let fh = e_lfanew + 4;
            b[fh + 2..fh + 4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
            b[fh + 16..fh + 18].copy_from_slice(&240u16.to_le_bytes()); // SizeOfOptionalHeader
            let opt = fh + 20;
            b[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes()); // PE32+
            b[opt + 16..opt + 20].copy_from_slice(&self.entry_rva.to_le_bytes());
            b[opt + 24..opt + 32].copy_from_slice(&self.image_base.to_le_bytes());
            b[opt + 56..opt + 60].copy_from_slice(&self.size_of_image.to_le_bytes());
            b[opt + 60..opt + 64].copy_from_slice(&0x400u32.to_le_bytes()); // SizeOfHeaders
            let sec = opt + 240;
            b[sec..sec + 5].copy_from_slice(b".text");
            b[sec + 8..sec + 12].copy_from_slice(&0x3000u32.to_le_bytes()); // VirtualSize
            b[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
            b[sec + 16..sec + 20].copy_from_slice(&0x3000u32.to_le_bytes()); // SizeOfRawData
            b[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
            b[sec + 36..sec + 40].copy_from_slice(&self.characteristics.to_le_bytes());
            b[0x400..0x400 + body.len()].copy_from_slice(body);
            b
        }
    }

    /// 设置某个数据目录（index 见 PE 规范：0 导出 / 1 导入 / 5 重定位 / 9 TLS）。
    fn set_data_dir(bytes: &mut [u8], index: usize, rva: u32, size: u32) {
        let e_lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
        let opt = e_lfanew + 4 + 20;
        let dd = opt + 112 + index * 8;
        bytes[dd..dd + 4].copy_from_slice(&rva.to_le_bytes());
        bytes[dd + 4..dd + 8].copy_from_slice(&size.to_le_bytes());
    }

    fn parse_built(bytes: Vec<u8>) -> PeFile {
        PeFile::parse(bytes).unwrap()
    }

    #[test]
    fn parses_header_fields_and_sections() {
        let pe = parse_built(PeBuilder::new().build(&[0u8; 8]));
        assert_eq!(pe.image_base, 0x1_8000_0000);
        assert_eq!(pe.size_of_image, 0x5000);
        assert_eq!(pe.entry_rva, 0x1234);
        assert_eq!(pe.size_of_headers, 0x400);
        assert_eq!(pe.sections.len(), 1);
        assert_eq!(pe.sections[0].va, 0x1000);
        assert_eq!(pe.sections[0].raw, 0x400);
        assert_eq!(pe.sections[0].vsize, 0x3000);
    }

    #[test]
    fn rejects_non_mz_truncated_and_pe32() {
        assert!(PeFile::parse(vec![0u8; 0x100]).is_err(), "非 MZ");
        assert!(PeFile::parse(vec![0u8; 2]).is_err(), "太短");
        let mut bytes = PeBuilder::new().build(&[0u8; 8]);
        let e_lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
        let opt = e_lfanew + 4 + 20;
        bytes[opt..opt + 2].copy_from_slice(&0x10Bu16.to_le_bytes());
        assert!(PeFile::parse(bytes).is_err(), "PE32 应被拒绝");
        let mut bytes = PeBuilder::new().build(&[0u8; 8]);
        let e_lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
        let opt = e_lfanew + 4 + 20;
        bytes[opt + 56..opt + 60].copy_from_slice(&0u32.to_le_bytes());
        assert!(PeFile::parse(bytes).is_err(), "SizeOfImage=0 应被拒绝");
    }

    #[test]
    fn map_image_places_sections_and_keeps_holes_zero() {
        let mut body = vec![0xABu8; 0x100];
        body[0] = 0x90;
        let pe = parse_built(PeBuilder::new().build(&body));
        let img = pe.map_image().unwrap();
        assert_eq!(img.len(), 0x5000);
        assert_eq!(img[0x1000], 0x90, "节首字节必须落在 VirtualAddress");
        assert_eq!(img[0x1001], 0xAB);
        assert_eq!(img[0x1100], 0, "节内未写部分为 0");
        assert_eq!(img[0x4000], 0, "SizeOfImage 内节外为 0");
        assert_eq!(&img[0..2], b"MZ", "头必须复制");
    }

    #[test]
    fn relocates_dir64_and_skips_absolute_padding() {
        // 节内偏移 0x10 处一个 8 字节指针；节内偏移 0x20 处放一个重定位块：
        // page RVA=0x1000，块大小 12（两个条目：DIR64@0x10 + ABSOLUTE 丢弃）。
        let mut body = vec![0u8; 0x40];
        body[0x10..0x18].copy_from_slice(&0x1_8000_2000u64.to_le_bytes());
        // 条目 0xA010（type=10 DIR64, offset=0x10）
        let blk: [u8; 12] = [
            0x00, 0x10, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x10, 0xA0, 0x00, 0x00,
        ];
        body[0x20..0x2C].copy_from_slice(&blk);
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 5, 0x1020, 12);
        let pe = parse_built(bytes);
        let mut img = pe.map_image().unwrap();
        pe.apply_relocations(&mut img, 0x20000).unwrap();
        let v = u64::from_le_bytes(img[0x1010..0x1018].try_into().unwrap());
        assert_eq!(v, 0x1_8002_2000, "DIR64 必须加上 delta");
        let untouched = u64::from_le_bytes(img[0x1008..0x1010].try_into().unwrap());
        assert_eq!(untouched, 0, "ABSOLUTE 条目不能改任何字节");
    }

    #[test]
    fn relocations_are_noop_when_delta_zero_or_directory_empty() {
        let mut body = vec![0u8; 0x40];
        body[0x10..0x18].copy_from_slice(&0x1_8000_2000u64.to_le_bytes());
        let pe = parse_built(PeBuilder::new().build(&body));
        let mut img = pe.map_image().unwrap();
        pe.apply_relocations(&mut img, 0).unwrap();
        let v = u64::from_le_bytes(img[0x1010..0x1018].try_into().unwrap());
        assert_eq!(v, 0x1_8000_2000, "delta=0 时不重定位");
    }

    #[test]
    fn rejects_unsupported_relocation_type() {
        let mut body = vec![0u8; 0x40];
        body[0x20..0x2C].copy_from_slice(&[0, 0x10, 0, 0, 0x0C, 0, 0, 0, 0x30, 0x10, 0, 0]);
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 5, 0x1020, 12);
        let pe = parse_built(bytes);
        let mut img = pe.map_image().unwrap();
        let e = pe.apply_relocations(&mut img, 0x1000).unwrap_err();
        assert!(e.0.contains("不支持的重定位类型"), "{}", e.0);
    }

    #[test]
    fn export_lookup_by_name_and_miss() {
        // 导出表放节内偏移 0x100；一个导出名 "Foo" → 函数 RVA 0x2345。
        let mut body = vec![0u8; 0x200];
        let e = 0x100usize;
        body[e + 24..e + 28].copy_from_slice(&1u32.to_le_bytes()); // NumberOfNames
        body[e + 28..e + 32].copy_from_slice(&0x1150u32.to_le_bytes()); // AddressOfFunctions (RVA)
        body[e + 32..e + 36].copy_from_slice(&0x1160u32.to_le_bytes()); // AddressOfNames
        body[e + 36..e + 40].copy_from_slice(&0x1170u32.to_le_bytes()); // AddressOfNameOrdinals
        body[0x150..0x154].copy_from_slice(&0x2345u32.to_le_bytes()); // 函数 RVA
        body[0x160..0x164].copy_from_slice(&0x1180u32.to_le_bytes()); // 名字 RVA
        body[0x170..0x172].copy_from_slice(&0u16.to_le_bytes()); // 序号 0
        body[0x180..0x185].copy_from_slice(b"Foo\0\0");
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 0, 0x1100, 0x100);
        let pe = parse_built(bytes);
        let img = pe.map_image().unwrap();
        assert_eq!(pe.export_rva_of(&img, "Foo"), Some(0x2345));
        assert_eq!(pe.export_rva_of(&img, "Bar"), None);
        assert_eq!(pe.export_rva_of(&img, "Fo"), None, "不能前缀匹配");
    }

    #[test]
    fn export_lookup_returns_none_when_directory_missing() {
        let pe = parse_built(PeBuilder::new().build(&[0u8; 8]));
        let img = pe.map_image().unwrap();
        assert_eq!(pe.export_rva_of(&img, "anything"), None);
    }

    #[test]
    fn rva_to_file_off_maps_headers_and_sections() {
        let pe = parse_built(PeBuilder::new().build(&[0u8; 8]));
        assert_eq!(pe.rva_to_file_off(0x10), Some(0x10), "头内 RVA 恒等映射");
        assert_eq!(pe.rva_to_file_off(0x1000), Some(0x400));
        assert_eq!(pe.rva_to_file_off(0x1004), Some(0x404));
        assert_eq!(pe.rva_to_file_off(0x3FFF), Some(0x400 + 0x2FFF));
        assert_eq!(pe.rva_to_file_off(0x4000), None, "节外 RVA 不在映射内");
    }

    #[test]
    fn tls_index_field_and_template_len_are_read_from_tls_directory() {
        // TLS 目录在 RVA 0x1400（节内偏移 0x400）：
        // Start=base+0x2100, End=base+0x2138（长 0x38），AddressOfIndex=base+0x2200。
        let base = 0x1_8000_0000u64;
        let mut body = vec![0u8; 0x3000];
        let off = 0x400usize;
        body[off..off + 8].copy_from_slice(&(base + 0x2100).to_le_bytes());
        body[off + 8..off + 16].copy_from_slice(&(base + 0x2138).to_le_bytes());
        body[off + 16..off + 24].copy_from_slice(&(base + 0x2200).to_le_bytes());
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 9, 0x1400, 0x28);
        let pe = parse_built(bytes);
        assert_eq!(pe.tls_index_field_rva(), Some(0x2200));
        assert_eq!(pe.tls_template_len(), 0x38);
    }

    #[test]
    fn tls_missing_directory_returns_none() {
        let pe = parse_built(PeBuilder::new().build(&[0u8; 8]));
        assert_eq!(pe.tls_index_field_rva(), None);
        assert_eq!(pe.tls_template_len(), 0);
    }

    #[test]
    fn section_protection_maps_rwx_flags() {
        use super::{
            IMAGE_SCN_MEM_EXECUTE as X, IMAGE_SCN_MEM_READ as R, IMAGE_SCN_MEM_WRITE as W,
        };
        assert_eq!(section_protection(X | R), PAGE_EXECUTE_READ);
        assert_eq!(section_protection(X | R | W), PAGE_EXECUTE_READWRITE);
        assert_eq!(section_protection(R), PAGE_READONLY);
        assert_eq!(section_protection(R | W), PAGE_READWRITE);
        assert_eq!(section_protection(0), PAGE_NOACCESS);
        assert_eq!(section_protection(X), PAGE_EXECUTE);
    }

    #[test]
    fn reflective_abi_constants_come_from_shared_crate() {
        assert_eq!(REFLECTIVE_MAGIC, 0x5758_4C52_464C_0001);
        assert_eq!(BOOT_EXPORT_NAME, "aux_rt_boot");
        assert_eq!(CONFIG_EXPORT_NAME, "AUX_RT_CONFIG");
        assert!(!BOOT_EXPORT_NAME.to_ascii_lowercase().contains("wxlink"));
        assert!(!CONFIG_EXPORT_NAME.to_ascii_lowercase().contains("wxlink"));
    }

    #[test]
    fn rejects_malformed_headers_reloc_block_exports_and_imports() {
        // 1) SizeOfHeaders > SizeOfImage：必须返回 Err 而不是 panic
        let mut bytes = PeBuilder::new().build(&[0u8; 8]);
        let e_lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
        let opt = e_lfanew + 4 + 20;
        bytes[opt + 60..opt + 64].copy_from_slice(&0x9000u32.to_le_bytes());
        assert!(PeFile::parse(bytes).unwrap().map_image().is_err());

        // 2) 重定位块声明长度超过 reloc_size：必须拒绝
        let mut body = vec![0u8; 0x40];
        body[0x20..0x28].copy_from_slice(&[0, 0x10, 0, 0, 0x20, 0, 0, 0]);
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 5, 0x1020, 12);
        let pe = parse_built(bytes);
        let mut img = pe.map_image().unwrap();
        assert!(pe.apply_relocations(&mut img, 0x1000).is_err());

        // 3) 转发导出（函数 RVA 落在导出目录内）：必须返回 None
        let mut body = vec![0u8; 0x200];
        let e = 0x100usize;
        body[e + 24..e + 28].copy_from_slice(&1u32.to_le_bytes());
        body[e + 28..e + 32].copy_from_slice(&0x1150u32.to_le_bytes());
        body[e + 32..e + 36].copy_from_slice(&0x1160u32.to_le_bytes());
        body[e + 36..e + 40].copy_from_slice(&0x1170u32.to_le_bytes());
        body[0x150..0x154].copy_from_slice(&0x1180u32.to_le_bytes()); // 落在 [0x1100, 0x1200) 内
        body[0x160..0x164].copy_from_slice(&0x1180u32.to_le_bytes());
        body[0x170..0x172].copy_from_slice(&0u16.to_le_bytes());
        body[0x180..0x184].copy_from_slice(b"Fwd\0");
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 0, 0x1100, 0x100);
        let pe = parse_built(bytes);
        let img = pe.map_image().unwrap();
        assert_eq!(pe.export_rva_of(&img, "Fwd"), None);

        // 4) 缺少 NUL 终止符的 C 字符串：必须拒绝
        assert!(cstr_at_nul(b"KERNEL32.DLL", 0).is_err());
        assert_eq!(cstr_at_nul(b"OK\0tail", 0).unwrap(), "OK");

        // 5) 导入 thunk = 0x7FFF_FFFF_FFFF_FFFF：checked_add 拦截溢出
        let mut body = vec![0u8; 0x200];
        body[0x10..0x14].copy_from_slice(&0x1040u32.to_le_bytes()); // OriginalFirstThunk
        body[0x1C..0x20].copy_from_slice(&0x1060u32.to_le_bytes()); // Name -> "kernel32.dll\0"
        body[0x20..0x24].copy_from_slice(&0x1050u32.to_le_bytes()); // FirstThunk
        body[0x40..0x48].copy_from_slice(&0x7FFF_FFFF_FFFF_FFFFu64.to_le_bytes());
        body[0x60..0x6D].copy_from_slice(b"kernel32.dll\0");
        let mut bytes = PeBuilder::new().build(&body);
        set_data_dir(&mut bytes, 1, 0x1010, 0x28);
        let pe = parse_built(bytes);
        let mut img = pe.map_image().unwrap();
        assert!(pe.resolve_imports(&mut img, None).is_err());

        // 6) 二分查找模块区间边界
        let ranges = [(0x1000, 0x2000), (0x4000, 0x5500), (0x9000, 0x9100)];
        assert!(!contains_addr_sorted(&ranges, 0x0FFF));
        assert!(contains_addr_sorted(&ranges, 0x1000));
        assert!(contains_addr_sorted(&ranges, 0x1FFF));
        assert!(!contains_addr_sorted(&ranges, 0x2000));
        assert!(contains_addr_sorted(&ranges, 0x4234));
        assert!(!contains_addr_sorted(&ranges, 0x5500));
        assert!(contains_addr_sorted(&ranges, 0x90FF));
        assert!(!contains_addr_sorted(&ranges, 0x9100));
    }
}
