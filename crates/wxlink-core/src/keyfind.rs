//! 从微信进程内存里搜 SQLCipher 主密钥。
//!
//! # 原理
//!
//! 微信打开加密库后，SQLCipher 必须把**派生好的主密钥**留在内存里
//! （每次解密页面都要用）。所以进程堆里一定有那 32 字节。
//!
//! 我们不知道它在哪，但可以**逐个候选验证**：
//!
//! - 取任意一个加密库文件的前 48 字节（16 salt + 32 密文）
//! - 把内存里每个 4KB 块切成 32 字节滑窗，当密钥试
//! - 解出来的前 16 字节等于 `"SQLite format 3\0"` → 找到了
//!
//! 验证一次只要几十微秒（AES 解 16 字节），所以扫几百万个候选也能接受。
//!
//! # 为什么不能只按「32 字节随机值」找
//!
//! 微信 800MB 内存里 32 字节的随机值有几百万个，没法人工挑。
//! **必须靠解密验证筛**。这是本模块的核心思路。
//!
//! # 安全约束
//!
//! - 只读 `PROCESS_VM_READ`，不写微信内存
//! - 每个区域读失败就跳过（内存随时在变，读失败是正常的）
//! - 不注入，不改微信状态
//! - 全程只读文件头和内存，不碰数据库文件
//!
//! # 4.2.1.57 实测：密钥在内存里是掩码后的
//!
//! `codec_ctx -> read_ctx/write_ctx -> key/hmac_key/keyspec` 指针链仍在，
//! 但三份缓冲区不是明文：它们用同一个 32 字节循环 XOR 掩码保护，明文密钥只在
//! 页加解密期间短暂出现，所以全堆盲扫（`find_key_in_process`）找不到它。
//! `keyspec` 的明文布局固定（`x'` + enc_key 十六进制 + salt 十六进制 + `'`），
//! salt 又来自库文件头，因此可以反推出掩码，再解出 `key`/`hmac_key`。

use std::path::Path;

use crate::cipher::{self, KeyCheck};
use crate::error::{Result, WxError};

/// 扫描统计。
#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    /// 扫过的内存区域数
    pub regions: usize,
    /// 扫过的字节数
    pub bytes: u64,
    /// 试过的候选密钥数（通过预筛的）
    pub candidates: u64,
    /// 看过的 32 字节窗口总数
    pub scanned: u64,
    /// 读失败的区域数（正常现象）
    pub read_failures: usize,
}

/// 扫描结果。
#[derive(Debug, Clone)]
pub struct FoundKey {
    pub check: KeyCheck,
    /// 命中的参数组合（如果走了穷举路径）
    pub combo: Option<cipher::Combo>,
    /// 是否通过标准 SQLCipher 4（每页独立 IV + HMAC-SHA512）校验
    pub sqlcipher4: bool,
    /// 在哪个地址找到的（调试用）
    pub address: usize,
    pub stats: ScanStats,
}

/// 扫描一个进程的**可读且已提交**内存，找能解密 `sample_head` 的 32 字节密钥。
///
/// `sample_head` 是任意一个加密库文件的前至少 48 字节。
///
/// `max_candidates` 限制尝试次数（防止扫太久），0 表示不限制。
pub fn find_key_in_process(
    pid: u32,
    sample_head: &[u8],
    max_candidates: u64,
) -> Result<Option<FoundKey>> {
    find_key_with_progress(pid, sample_head, max_candidates, &mut |_| {})
}

/// 带进度回调的版本。
///
/// 回调参数：(已扫字节, 总字节, 已试候选)。
pub fn find_key_with_progress(
    pid: u32,
    sample_head: &[u8],
    max_candidates: u64,
    progress: &mut dyn FnMut(&ScanStats),
) -> Result<Option<FoundKey>> {
    if sample_head.len() < 32 {
        return Err(WxError::Other("样本头至少需要 32 字节".into()));
    }

    let mut stats = ScanStats::default();
    let mut handle = ProcessMem::open(pid)?;
    let mut regions = handle.regions()?;

    // ★ 排序：先扫**私有堆**，再扫其他。
    //
    // 密钥在堆上（sqlite3 结构体里）。先扫堆能大幅缩短找到的时间。
    // 排序而不是过滤：万一不在堆上也能扫到。
    regions.sort_by_key(|r| {
        (
            r.kind_rank(),
            std::cmp::Reverse(r.size.min(64 * 1024 * 1024)),
        )
    });

    // 总字节数（估进度用）
    // ★ 只扫私有内存（堆）。理由：
    //
    // - 密钥存在 sqlite3 结构体/堆块里，一定是 MEM_PRIVATE
    // - MEM_IMAGE 是 DLL/EXE 的映射（518MB！），扫它纯浪费
    // - MEM_MAPPED 是文件映射，也不会有密钥
    //
    // 实测：947MB 里 518MB 是 IMAGE，285MB 是 MAPPED，实际堆只有 ~314MB。
    // 过滤后候选数降到 1/3，再配合变体排序，总时间能压进一两分钟。
    regions.retain(|r| r.kind == 0x20000);
    let total: u64 = regions.iter().map(|r| r.size as u64).sum();
    let mut done: u64 = 0;

    // 区域统计（调试用，看扫了多少）
    {
        let mut by_kind: std::collections::BTreeMap<u32, (usize, u64)> = Default::default();
        for r in &regions {
            let e = by_kind.entry(r.kind).or_insert((0, 0));
            e.0 += 1;
            e.1 += r.size as u64;
        }
        crate::dbgout!(
            crate::debug::debug(),
            "待扫区域 {} 个, 共 {:.1} MB: {:?}",
            regions.len(),
            total as f64 / (1024.0 * 1024.0),
            by_kind
                .iter()
                .map(|(k, (n, b))| (k, *n, *b / (1024 * 1024)))
                .collect::<Vec<_>>()
        );
    }

    let mut scratch = Vec::new();
    for r in &regions {
        if r.size == 0 || r.size > 256 * 1024 * 1024 {
            continue;
        }
        let Some(got) = handle.read_into(r.base, r.size, &mut scratch) else {
            stats.read_failures += 1;
            done += r.size as u64;
            continue;
        };
        stats.regions += 1;
        stats.bytes += got as u64;

        if let Some(found) = scan_buffer_for_key(
            &scratch[..got],
            r.base,
            sample_head,
            8,
            false,
            max_candidates,
            &mut stats,
        ) {
            return Ok(Some(found));
        }
        if max_candidates > 0 && stats.candidates >= max_candidates {
            return Ok(None);
        }

        done += r.size as u64;
        if stats.regions % 8 == 0 {
            let _ = total;
            let _ = done;
            progress(&stats);
        }
    }

    Ok(None)
}

/// 快速预筛：这段 32 字节**像不像随机密钥**（单遍同时统计字节多样性，零额外数组扫描）。
#[inline]
fn looks_like_key(b: &[u8]) -> bool {
    debug_assert_eq!(b.len(), 32);
    let mut seen = [false; 256];
    let mut distinct = 0usize;
    let mut zeros = 0;
    let mut ff = 0;
    for &x in b {
        if !seen[x as usize] {
            seen[x as usize] = true;
            distinct += 1;
        }
        if x == 0x00 {
            zeros += 1;
        } else if x == 0xFF {
            ff += 1;
        }
    }
    distinct >= 20 && zeros <= 4 && ff <= 4
}

/// 用标准 SQLCipher 4（优先，需完整第 1 页）或旧变体扫描一段内存缓冲，
/// 先过低熵筛选避免全量做密码学校验。
fn scan_buffer_for_key(
    buf: &[u8],
    base_addr: usize,
    sample_head: &[u8],
    step: usize,
    skip_aligned4: bool,
    max_candidates: u64,
    stats: &mut ScanStats,
) -> Option<FoundKey> {
    const FAST: cipher::Combo = cipher::Combo {
        salt_mask: true,
        iv_src: cipher::IvSrc::Mac,
        sep: Some(0x01),
        tail: false,
    };
    let sc4 = cipher::SqlCipher4Params::default();
    let use_sc4 = sample_head.len() >= sc4.page_size;
    let mut off = 0usize;
    while off + 32 <= buf.len() {
        if skip_aligned4 && off.is_multiple_of(4) {
            off += step;
            continue;
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&buf[off..off + 32]);
        stats.scanned += 1;
        if !looks_like_key(&key) {
            off += step;
            continue;
        }
        stats.candidates += 1;
        if use_sc4
            && cipher::fast_check_sqlcipher4_header(&key, sample_head, &sc4)
            && cipher::verify_sqlcipher4_page1(&key, sample_head, &sc4)
        {
            return Some(FoundKey {
                check: cipher::KeyCheck {
                    key,
                    page_size: sc4.page_size,
                    reserve: sc4.reserve,
                    variant: cipher::KdfVariant::MacKeyIv,
                },
                combo: None,
                sqlcipher4: true,
                address: base_addr + off,
                stats: stats.clone(),
            });
        }
        // 兼容旧的 48 字节样本头扫描路径
        if !use_sc4 && cipher::verify_combo(&key, sample_head, FAST) {
            return Some(FoundKey {
                check: cipher::KeyCheck {
                    key,
                    page_size: cipher::DEFAULT_PAGE_SIZE,
                    reserve: 16,
                    variant: cipher::KdfVariant::MacKeyIv,
                },
                combo: Some(FAST),
                sqlcipher4: false,
                address: base_addr + off,
                stats: stats.clone(),
            });
        }
        if max_candidates > 0 && stats.candidates >= max_candidates {
            return None;
        }
        off += step;
    }
    None
}
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Region {
    pub(crate) base: usize,
    pub(crate) size: usize,
    /// MEM_PRIVATE / MEM_MAPPED / MEM_IMAGE
    pub(crate) kind: u32,
}

impl Region {
    /// 越小越先扫。**私有内存（堆）优先** —— 密钥在堆上。
    pub(crate) fn kind_rank(&self) -> u8 {
        match self.kind {
            0x20000 => 0,   // MEM_PRIVATE —— 堆，最可能
            0x40000 => 1,   // MEM_MAPPED
            0x1000000 => 2, // MEM_IMAGE —— DLL/EXE，最不可能
            _ => 3,
        }
    }
}

/// 跨进程内存读取句柄。
pub(crate) struct ProcessMem {
    handle: windows::Win32::Foundation::HANDLE,
    pid: u32,
}

impl ProcessMem {
    pub(crate) fn open(pid: u32) -> Result<Self> {
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
        };
        // SAFETY: 只申请读权限，不申请写
        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) };
        let handle = handle
            .map_err(|e| WxError::Other(format!("打开进程 {pid} 失败（需要管理员权限）: {e}")))?;
        Ok(Self { handle, pid })
    }

    /// 枚举所有可读且已提交的区域。
    pub(crate) fn regions(&mut self) -> Result<Vec<Region>> {
        use windows::Win32::System::Memory::{
            VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS,
            PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
        };

        let mut out = Vec::new();
        let mut addr = 0usize;
        let mut mbi = MEMORY_BASIC_INFORMATION::default();

        loop {
            // SAFETY: nullptr 作为查询地址合法，mbi 大小正确
            let n = unsafe {
                VirtualQueryEx(
                    self.handle,
                    Some(addr as *const _),
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if n == 0 {
                break;
            }

            let base = mbi.BaseAddress as usize;
            let size = mbi.RegionSize;
            if size == 0 {
                break;
            }

            // 只要可读、已提交、不是 guard 页
            let prot = mbi.Protect;
            let readable = (prot & PAGE_NOACCESS).0 == 0 && (prot & PAGE_GUARD).0 == 0;
            let is_readable_kind = prot.0
                & (PAGE_READONLY.0
                    | PAGE_READWRITE.0
                    | PAGE_WRITECOPY.0
                    | PAGE_EXECUTE_READ.0
                    | PAGE_EXECUTE_READWRITE.0
                    | PAGE_EXECUTE_WRITECOPY.0)
                != 0;
            let committed = mbi.State == MEM_COMMIT;

            if readable && is_readable_kind && committed {
                out.push(Region {
                    base,
                    size,
                    kind: mbi.Type.0,
                });
            }

            let next = base.saturating_add(size);
            if next <= addr {
                break;
            }
            addr = next;
            if addr == 0 || addr >= 0x7FFF_FFFF_FFFF {
                break;
            }
        }
        let _ = self.pid;
        Ok(out)
    }

    /// 读一段内存进可复用缓冲，返回实际读取字节数。
    pub(crate) fn read_into(
        &mut self,
        base: usize,
        size: usize,
        buf: &mut Vec<u8>,
    ) -> Option<usize> {
        use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        if buf.len() < size {
            buf.resize(size, 0);
        }
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                base as *const _,
                buf.as_mut_ptr() as *mut _,
                size,
                Some(&mut got),
            )
        };
        if ok.is_err() || got == 0 {
            return None;
        }
        Some(got)
    }
}

impl Drop for ProcessMem {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        // SAFETY: 句柄由 OpenProcess 得到，只关一次
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 在已知 sqlite3 句柄**附近**找密钥。
///
/// # 为什么这个思路比全内存扫描好
///
/// SQLCipher 的 `sqlite3` 结构体里存着它自己的密钥材料。
/// 我们已经能通过 vfs 指针找到句柄地址（见 `data::conn`），
/// 所以只要在句柄 ±256KB 范围里扫，候选数从 4100 万降到几万。
///
/// 而且**句柄附近出现的密钥概率最高** —— 它是 SQLCipher 自己用的。
pub fn find_key_near_handles(
    pid: u32,
    sample_head: &[u8],
    handles: &[usize],
    radius: usize,
) -> Result<Option<FoundKey>> {
    let mut handle = ProcessMem::open(pid)?;
    let mut stats = ScanStats::default();
    let mut scratch = Vec::new();

    for &h in handles {
        let start = h.saturating_sub(radius);
        let size = radius * 2;
        let Some(got) = handle.read_into(start, size, &mut scratch) else {
            stats.read_failures += 1;
            continue;
        };
        stats.regions += 1;
        stats.bytes += got as u64;

        // 先扫 4 字节对齐，未命中再扫非 4 字节对齐，避免对 4 字节对齐偏移重复验证两遍
        if let Some(found) =
            scan_buffer_for_key(&scratch[..got], start, sample_head, 4, false, 0, &mut stats)
        {
            return Ok(Some(found));
        }
        if let Some(found) =
            scan_buffer_for_key(&scratch[..got], start, sample_head, 1, true, 0, &mut stats)
        {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

/// 便捷入口：给一个加密库路径，直接搜出密钥。
pub fn recover_key(pid: u32, db_path: &Path, max_candidates: u64) -> Result<FoundKey> {
    let head = cipher::read_head(db_path, cipher::DEFAULT_PAGE_SIZE)?;
    if head.len() < 48 {
        return Err(WxError::Other(format!(
            "{} 太短（{} 字节），不像加密库",
            db_path.display(),
            head.len()
        )));
    }
    if head.len() >= cipher::DEFAULT_PAGE_SIZE {
        if let Some(k) = find_key_via_salt(pid, &head)? {
            return Ok(k);
        }
    }
    match find_key_in_process(pid, &head, max_candidates)? {
        Some(k) => Ok(k),
        None => Err(WxError::Other(format!(
            "{} 个候选里没找到密钥（内存可能已换出，或数据库未打开）",
            max_candidates
        ))),
    }
}

/// 零注入定位单库密钥；等价于批量入口只传一个样本。
pub fn find_key_via_salt(pid: u32, page1: &[u8]) -> Result<Option<FoundKey>> {
    Ok(find_keys_via_salt(pid, &[page1])?
        .into_iter()
        .next()
        .flatten())
}

/// 一次只读扫描同时恢复多个库的密钥。
///
/// # 为什么按库分别扫会慢
///
/// 每把密钥要走两遍私有堆：第一遍找 16 字节 salt，第二遍找指向 salt 的指针。
/// 数据库越多，同样的几百 MB 就被重复读、重复扫越多次；`dbbackup` 有三十多个库，
/// 冷启动时大部分时间花在把同一份堆读三十遍。这里让所有样本共用两遍读取：
/// 第一遍逐把 salt 做 SIMD 子串匹配，第二遍把 salt 地址做成小表、按对齐机器字
/// 查指针；随后才逐个 `codec_ctx` 还原并用第 1 页 HMAC-SHA512 校验。
///
/// 返回顺序与 `samples` 一致；长度不足一页、未在内存里找到或校验失败的项为 `None`。
/// 只扫描 `MEM_PRIVATE`，全程仅 `PROCESS_VM_READ`，不写微信内存。
///
/// # 内存布局
///
/// 微信 4.x（SQLCipher 4.1.0）的 `codec_ctx` 持有 `kdf_salt` 指针（`+0`）、
/// `hmac_kdf_salt = salt ^ 0x3a` 指针（`+8`），以及 `read_ctx`/`write_ctx`（`+32`/`+40`）；
/// 每个 `cipher_ctx` 以指针保存 `key`（`+8`）、`hmac_key`（`+0x10`）、
/// `pass`（`+0x18`）、`keyspec`（`+0x20`）。4.2.1.57 上三份缓冲用 32 字节循环 XOR
/// 掩码保护；掩码由 `keyspec` 的固定明文结构反推，明文密钥也可能在页操作期间短暂出现，
/// 所以两种形态都校验，但只有通过第 1 页 HMAC 的才算数。
pub fn find_keys_via_salt(pid: u32, samples: &[&[u8]]) -> Result<Vec<Option<FoundKey>>> {
    let mut handle = ProcessMem::open(pid)?;
    let mut regions = handle.regions()?;
    regions.retain(|r| r.kind == 0x20000); // 只扫 MEM_PRIVATE
    recover_keys_from_regions(&mut handle, &regions, samples)
}

/// 内存读取抽象：生产环境是 `ReadProcessMemory`，测试用合成缓冲区走同一套索引与还原。
trait MemorySource {
    fn read_into(&mut self, base: usize, size: usize, buf: &mut Vec<u8>) -> Option<usize>;
}

impl MemorySource for ProcessMem {
    fn read_into(&mut self, base: usize, size: usize, buf: &mut Vec<u8>) -> Option<usize> {
        ProcessMem::read_into(self, base, size, buf)
    }
}

struct UniqueSample {
    salt: [u8; 16],
    mac_salt: [u8; 16],
    /// 第一个使用这把 salt 的样本下标，校验时直接取原始页。
    sample: usize,
}

struct CodecCandidate {
    uid: usize,
    addr: usize,
    exact: bool,
}

fn recover_keys_from_regions<M: MemorySource + ?Sized>(
    mem: &mut M,
    regions: &[Region],
    samples: &[&[u8]],
) -> Result<Vec<Option<FoundKey>>> {
    let params = cipher::SqlCipher4Params::default();
    let mut unique: Vec<UniqueSample> = Vec::new();
    let mut sample_uid: Vec<Option<usize>> = Vec::with_capacity(samples.len());
    for (sample_idx, page1) in samples.iter().enumerate() {
        if page1.len() < params.page_size {
            sample_uid.push(None);
            continue;
        }
        let salt: [u8; 16] = page1[..16].try_into().expect("固定 16 字节");
        let uid = match unique.iter().position(|u| u.salt == salt) {
            Some(uid) => uid,
            None => {
                let mut mac_salt = salt;
                for b in &mut mac_salt {
                    *b ^= 0x3a;
                }
                unique.push(UniqueSample {
                    salt,
                    mac_salt,
                    sample: sample_idx,
                });
                unique.len() - 1
            }
        };
        sample_uid.push(Some(uid));
    }
    if sample_uid.iter().all(Option::is_none) {
        return Ok(vec![None; samples.len()]);
    }

    let mut stats = ScanStats::default();
    let mut scratch = Vec::new();
    let mut occurrences: Vec<Vec<usize>> = vec![Vec::new(); unique.len()];

    // 第一遍：定位每个 salt 在内存里的所有副本。memmem 是 SIMD 加速的
    // 子串搜索，哪怕逐把 salt 扫，也比通用多模式自动机在二进制堆上快。
    let salt_finders: Vec<memchr::memmem::Finder<'_>> = unique
        .iter()
        .map(|u| memchr::memmem::Finder::new(&u.salt))
        .collect();
    for r in regions {
        if r.size == 0 || r.size > 256 * 1024 * 1024 {
            continue;
        }
        let Some(got) = mem.read_into(r.base, r.size, &mut scratch) else {
            stats.read_failures += 1;
            continue;
        };
        if got > scratch.len() {
            continue;
        }
        stats.regions += 1;
        stats.bytes += got as u64;
        let data = &scratch[..got];
        for (uid, finder) in salt_finders.iter().enumerate() {
            let mut pos = 0usize;
            while let Some(rel) = finder.find(&data[pos..]) {
                occurrences[uid].push(r.base + pos + rel);
                pos += rel + 1;
            }
        }
    }

    let occurrence_count: usize = occurrences.iter().map(Vec::len).sum();
    if occurrence_count == 0 {
        return Ok(vec![None; samples.len()]);
    }
    // 结构体里的指针在 x64 上按 8 字节对齐，直接按机器字查小哈希表，
    // 不再为每个 salt 副本跑一遍全内存字节搜索。
    let mut addr_to_uid: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::with_capacity(occurrence_count);
    let mut min_addr = usize::MAX;
    let mut max_addr = 0usize;
    for (uid, addrs) in occurrences.iter().enumerate() {
        for &addr in addrs {
            addr_to_uid.insert(addr, uid);
            min_addr = min_addr.min(addr);
            max_addr = max_addr.max(addr);
        }
    }
    let mut candidates: Vec<CodecCandidate> = Vec::new();

    // 第二遍：按对齐机器字找指向 salt 副本的指针。先比较地址范围，
    // 绝大多数普通数据一次比较就排除，不做哈希。+8 又指向对应 mac_salt 的才是
    // 真正的 codec_ctx；其余仍留作兜底，因为不同小版本的结构体可能有偏差。
    for r in regions {
        if r.size == 0 || r.size > 256 * 1024 * 1024 {
            continue;
        }
        let Some(got) = mem.read_into(r.base, r.size, &mut scratch) else {
            continue;
        };
        if got > scratch.len() {
            continue;
        }
        let data = &scratch[..got];
        for (word_idx, raw) in data.as_chunks::<8>().0.iter().enumerate() {
            let word = usize::from_le_bytes(*raw);
            if word < min_addr || word > max_addr {
                continue;
            }
            if let Some(&uid) = addr_to_uid.get(&word) {
                consider_pointer(
                    mem,
                    data,
                    r.base,
                    word_idx * 8,
                    uid,
                    &unique,
                    &mut candidates,
                );
            }
        }
    }
    // 指针命中的位置很多不代表都是结构体。先走 +8 校验通过的候选，
    // 通常第一个就能拿到密钥，不必为每个假命中做远程读。
    candidates.sort_by_key(|c| !c.exact);

    // 第三遍：只针对指针候选读取几十字节结构体，还原候选密钥并用第 1 页 HMAC 确认。
    let mut found: Vec<Option<FoundKey>> = vec![None; unique.len()];
    'candidates: for cand in candidates {
        if found[cand.uid].is_some() {
            continue;
        }
        let entry = &unique[cand.uid];
        let page1 = samples[entry.sample];
        for ctx_off in [32usize, 40usize] {
            let Some(field_va) = cand.addr.checked_add(ctx_off) else {
                continue;
            };
            let Some(cipher_ctx) = read_u64_at(mem, field_va) else {
                continue;
            };
            if !(0x10000..0x7FFF_FFFF_FFFF).contains(&cipher_ctx) {
                continue;
            }
            let (Some(key_va), Some(hmac_va), Some(keyspec_va)) = (
                cipher_ctx.checked_add(8).and_then(|a| read_u64_at(mem, a)),
                cipher_ctx
                    .checked_add(0x10)
                    .and_then(|a| read_u64_at(mem, a)),
                cipher_ctx
                    .checked_add(0x20)
                    .and_then(|a| read_u64_at(mem, a)),
            ) else {
                continue;
            };
            let (Some(masked_key), Some(masked_hmac), Some(masked_keyspec)) = (
                read_array_at::<32, M>(mem, key_va),
                read_array_at::<32, M>(mem, hmac_va),
                read_array_at::<99, M>(mem, keyspec_va),
            ) else {
                continue;
            };
            let mut tries: Vec<[u8; 32]> = Vec::with_capacity(2);
            match unmask_ctx_key(&masked_key, &masked_hmac, &masked_keyspec, &entry.salt) {
                Some((key, hmac))
                    if cipher::derive_sqlcipher4_mac_key(&key, &entry.salt) == hmac =>
                {
                    tries.push(key);
                    if key != masked_key {
                        tries.push(masked_key);
                    }
                }
                Some((key, _)) => {
                    // hmac_key 对不上只说明它不是这一对的派生值；key 仍可能可用，
                    // 但先试未掩码明文，保持旧版无掩码布局的优先顺序。
                    tries.push(masked_key);
                    if key != masked_key {
                        tries.push(key);
                    }
                }
                None => tries.push(masked_key),
            }
            for key in tries {
                stats.candidates += 1;
                if cipher::verify_sqlcipher4_page1(&key, page1, &params) {
                    found[cand.uid] = Some(FoundKey {
                        check: cipher::KeyCheck {
                            key,
                            page_size: params.page_size,
                            reserve: params.reserve,
                            variant: cipher::KdfVariant::MacKeyIv,
                        },
                        combo: None,
                        sqlcipher4: true,
                        address: key_va,
                        stats: stats.clone(),
                    });
                    continue 'candidates;
                }
            }
        }
    }
    Ok(sample_uid
        .iter()
        .map(|uid| uid.and_then(|uid| found[uid].clone()))
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn consider_pointer<M: MemorySource + ?Sized>(
    mem: &mut M,
    data: &[u8],
    base: usize,
    pos: usize,
    uid: usize,
    unique: &[UniqueSample],
    candidates: &mut Vec<CodecCandidate>,
) {
    let Some(entry) = unique.get(uid) else {
        return;
    };
    let next_ptr = match data.get(pos + 8..pos + 16) {
        Some(raw) => u64::from_le_bytes(raw.try_into().expect("固定 8 字节")) as usize,
        None => {
            let Some(va) = base.checked_add(pos).and_then(|a| a.checked_add(8)) else {
                return;
            };
            let Some(next) = read_u64_at(mem, va) else {
                return;
            };
            next
        }
    };
    let exact = read_array_at::<16, M>(mem, next_ptr).is_some_and(|v| v == entry.mac_salt);
    if let Some(addr) = base.checked_add(pos) {
        candidates.push(CodecCandidate { uid, addr, exact });
    }
}

/// 从被掩码保护的 `keyspec` 反推 32 字节循环 XOR 掩码。
///
/// SQLCipher 的 keyspec 明文固定为 `x'` + enc_key 的 64 个十六进制字符 +
/// salt 的 32 个十六进制字符 + `'`，共 99 字节。salt 来自库文件头（已知），
/// 所以第 66..98 字节的明文全部已知；这些位置对 32 取模覆盖 0..31 所有余数，
/// 足以还原整个掩码。开头 `x'` 与结尾 `'` 再作为一致性校验。
pub(crate) fn recover_mask_from_keyspec(
    masked_keyspec: &[u8],
    salt: &[u8; 16],
) -> Option<[u8; 32]> {
    if masked_keyspec.len() < 99 {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut mask = [0u8; 32];
    let mut seen = [false; 32];
    for (byte_idx, &b) in salt.iter().enumerate() {
        for (half, nibble) in [(0usize, b >> 4), (1usize, b & 0x0f)] {
            let idx = 66 + byte_idx * 2 + half;
            let residue = idx % 32;
            mask[residue] = masked_keyspec[idx] ^ HEX[nibble as usize];
            seen[residue] = true;
        }
    }
    if !seen.iter().all(|&s| s) {
        return None;
    }
    if masked_keyspec[0] ^ b'x' != mask[0] {
        return None;
    }
    if masked_keyspec[1] ^ b'\'' != mask[1] {
        return None;
    }
    if masked_keyspec[98] ^ b'\'' != mask[98 % 32] {
        return None;
    }
    Some(mask)
}

/// 用 32 字节循环 XOR 掩码还原缓冲区明文。
pub(crate) fn xor_mask32(data: &[u8], mask: &[u8; 32]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, &b)| b ^ mask[i % 32])
        .collect()
}

/// 从掩码后的 key / hmac_key / keyspec 还原出 `(enc_key, hmac_key)`。
pub(crate) fn unmask_ctx_key(
    masked_key: &[u8],
    masked_hmac: &[u8],
    masked_keyspec: &[u8],
    salt: &[u8; 16],
) -> Option<([u8; 32], [u8; 32])> {
    let mask = recover_mask_from_keyspec(masked_keyspec, salt)?;
    let key: [u8; 32] = xor_mask32(masked_key, &mask).try_into().ok()?;
    let hmac: [u8; 32] = xor_mask32(masked_hmac, &mask).try_into().ok()?;
    Some((key, hmac))
}

fn read_u64_at<M: MemorySource + ?Sized>(mem: &mut M, addr: usize) -> Option<usize> {
    let raw = read_array_at::<8, M>(mem, addr)?;
    Some(u64::from_le_bytes(raw) as usize)
}

fn read_array_at<const N: usize, M: MemorySource + ?Sized>(
    mem: &mut M,
    addr: usize,
) -> Option<[u8; N]> {
    if !(0x10000..0x7FFF_FFFF_FFFF).contains(&addr) {
        return None;
    }
    let mut raw = vec![0u8; N];
    let got = mem.read_into(addr, N, &mut raw)?;
    if got < N {
        return None;
    }
    raw.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_buffer_finds_sqlcipher4_raw_key_and_rejects_noise() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let params = cipher::SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let salt = [0x3Cu8; 16];
        let enc_key: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(13));
        let mac_key = cipher::derive_sqlcipher4_mac_key(&enc_key, &salt);
        let iv = [0x5Au8; 16];

        let mut plain = vec![0u8; params.page_size];
        plain[..16].copy_from_slice(cipher::SQLITE_HEADER);
        plain[16..18].copy_from_slice(&(params.page_size as u16).to_be_bytes());
        plain[18] = 1;
        plain[19] = 1;
        plain[20] = params.reserve as u8;
        plain[21] = 64;
        plain[22] = 32;
        plain[23] = 32;

        let mut page1 = vec![0u8; params.page_size];
        page1[..16].copy_from_slice(&salt);
        page1[16..usable].copy_from_slice(&plain[16..usable]);
        let ct_len = usable - 16;
        Enc::new((&enc_key).into(), (&iv).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                &mut page1[16..usable],
                ct_len,
            )
            .unwrap();
        let tag = cipher::sqlcipher4_page_hmac(&mac_key, &page1[16..usable], &iv, 1);
        page1[usable..usable + 16].copy_from_slice(&iv);
        page1[usable + 16..usable + 80].copy_from_slice(&tag);

        let mut mem = vec![0u8; 1024];
        mem[256..288].copy_from_slice(&enc_key);

        let mut stats = ScanStats::default();
        let found = scan_buffer_for_key(&mem, 0x1000, &page1, 8, false, 0, &mut stats)
            .expect("应从合成缓冲里定位并 HMAC 确认标准 SQLCipher 4 raw key");
        assert!(found.sqlcipher4);
        assert_eq!(found.check.key, enc_key);
        assert_eq!(found.check.reserve, cipher::SQLCIPHER4_RESERVE);
        assert_eq!(found.address, 0x1100);

        let noise = vec![0x42u8; 1024];
        let mut stats2 = ScanStats::default();
        assert!(scan_buffer_for_key(&noise, 0x1000, &page1, 8, false, 0, &mut stats2).is_none());
    }

    /// 合成一份 32 字节循环 XOR 掩码保护的 ctx：keyspec 必须是 `x'` + hex(key) + hex(salt) + `'`。
    fn masked_ctx(
        enc_key: &[u8; 32],
        salt: &[u8; 16],
        mask: &[u8; 32],
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
        let keyspec = format!("x'{}{}\'", hex(enc_key), hex(salt)).into_bytes();
        assert_eq!(keyspec.len(), 99);
        let hmac_key = cipher::derive_sqlcipher4_mac_key(enc_key, salt);
        (
            xor_mask32(enc_key, mask),
            xor_mask32(&hmac_key, mask),
            xor_mask32(&keyspec, mask),
        )
    }

    #[test]
    fn recovers_key_from_repeating_xor_masked_ctx() {
        let enc_key: [u8; 32] =
            std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(11));
        let salt: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(53).wrapping_add(7));
        let mask: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(97).wrapping_add(3));
        let (mk, mh, mks) = masked_ctx(&enc_key, &salt, &mask);
        assert_ne!(mk.as_slice(), enc_key.as_slice(), "合成夹具必须是掩码后的");
        assert_eq!(recover_mask_from_keyspec(&mks, &salt), Some(mask));
        let (key, hmac) = unmask_ctx_key(&mk, &mh, &mks, &salt).expect("应还原密钥");
        assert_eq!(key, enc_key);
        assert_eq!(hmac, cipher::derive_sqlcipher4_mac_key(&enc_key, &salt));
    }

    #[test]
    fn rejects_keyspec_with_broken_fixed_bytes() {
        let enc_key = [0x5Au8; 32];
        let salt = [0x3Cu8; 16];
        let mask = [0x96u8; 32];
        let (_, _, mut mks) = masked_ctx(&enc_key, &salt, &mask);
        mks[0] ^= 0x01; // 开头 x' 不再一致
        assert!(recover_mask_from_keyspec(&mks, &salt).is_none());
        let (_, _, mut mks2) = masked_ctx(&enc_key, &salt, &mask);
        mks2[98] ^= 0x01; // 末尾 ' 不再一致
        assert!(recover_mask_from_keyspec(&mks2, &salt).is_none());
    }

    /// 合成进程内存：按真实指针布局摆放 salt / cipher_ctx / codec_ctx，
    /// 让批量索引、指针筛选和结构体还原走完整生产代码，只替换系统调用。
    struct FakeMem {
        base: usize,
        bytes: Vec<u8>,
    }

    impl FakeMem {
        fn new() -> Self {
            Self {
                base: 0x1000_0000,
                bytes: Vec::new(),
            }
        }

        fn alloc(&mut self, data: &[u8]) -> usize {
            // 真实分配器给结构体和指针字段至少 8 字节对齐；合成内存保持一致。
            while !self.bytes.len().is_multiple_of(8) {
                self.bytes.push(0);
            }
            let off = self.bytes.len();
            self.bytes.extend_from_slice(data);
            self.base + off
        }

        fn write_u64(&mut self, addr: usize, value: usize) {
            let off = addr - self.base;
            self.bytes[off..off + 8].copy_from_slice(&(value as u64).to_le_bytes());
        }
    }

    impl MemorySource for FakeMem {
        fn read_into(&mut self, base: usize, size: usize, buf: &mut Vec<u8>) -> Option<usize> {
            let off = base.checked_sub(self.base)?;
            let src = self.bytes.get(off..off.checked_add(size)?)?;
            if buf.len() < size {
                buf.resize(size, 0);
            }
            buf[..size].copy_from_slice(src);
            Some(size)
        }
    }

    fn synthetic_page1(enc_key: &[u8; 32], salt: &[u8; 16]) -> Vec<u8> {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;

        let params = cipher::SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let mac_key = cipher::derive_sqlcipher4_mac_key(enc_key, salt);
        let mut iv = [0x5Au8; 16];
        iv[..8].copy_from_slice(&enc_key[..8]);

        let mut plain = vec![0u8; params.page_size];
        plain[..16].copy_from_slice(cipher::SQLITE_HEADER);
        plain[16..18].copy_from_slice(&(params.page_size as u16).to_be_bytes());
        plain[18] = 1;
        plain[19] = 1;
        plain[20] = params.reserve as u8;
        plain[21] = 64;
        plain[22] = 32;
        plain[23] = 32;

        let mut page1 = vec![0u8; params.page_size];
        page1[..16].copy_from_slice(salt);
        page1[16..usable].copy_from_slice(&plain[16..usable]);
        let ct_len = usable - 16;
        Enc::new(enc_key.into(), (&iv).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                &mut page1[16..usable],
                ct_len,
            )
            .unwrap();
        let tag = cipher::sqlcipher4_page_hmac(&mac_key, &page1[16..usable], &iv, 1);
        page1[usable..usable + 16].copy_from_slice(&iv);
        page1[usable + 16..usable + 80].copy_from_slice(&tag);
        page1
    }

    /// 按 SQLCipher 4.2.1.57 的指针关系写入一套掩码上下文，返回密钥缓冲区地址。
    fn place_masked_ctx(
        mem: &mut FakeMem,
        enc_key: &[u8; 32],
        salt: &[u8; 16],
        mask: &[u8; 32],
        prefix: &[u8],
    ) -> usize {
        let (masked_key, masked_hmac, masked_keyspec) = masked_ctx(enc_key, salt, mask);
        let mut mac_salt = *salt;
        for b in &mut mac_salt {
            *b ^= 0x3a;
        }
        let _noise = mem.alloc(prefix);
        let salt_va = mem.alloc(salt);
        let mac_va = mem.alloc(&mac_salt);
        let key_va = mem.alloc(&masked_key);
        let hmac_va = mem.alloc(&masked_hmac);
        let keyspec_va = mem.alloc(&masked_keyspec);
        let cipher_ctx = mem.alloc(&[0u8; 0x30]);
        mem.write_u64(cipher_ctx + 8, key_va);
        mem.write_u64(cipher_ctx + 0x10, hmac_va);
        mem.write_u64(cipher_ctx + 0x20, keyspec_va);
        let codec_ctx = mem.alloc(&[0u8; 0x38]);
        mem.write_u64(codec_ctx, salt_va);
        mem.write_u64(codec_ctx + 8, mac_va);
        mem.write_u64(codec_ctx + 32, cipher_ctx);
        let _tail = mem.alloc(prefix);
        key_va
    }

    #[test]
    fn recovers_multiple_keys_in_one_shared_pass() {
        let salt_a = [0x11u8; 16];
        let salt_b: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(29).wrapping_add(5));
        let key_a: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(17).wrapping_add(3));
        let key_b: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(43).wrapping_add(9));
        let mask_a: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(71).wrapping_add(1));
        let mask_b: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(83).wrapping_add(7));

        let page_a = synthetic_page1(&key_a, &salt_a);
        let page_b = synthetic_page1(&key_b, &salt_b);
        let page_missing = synthetic_page1(&key_a, &[0x77u8; 16]);
        let mut mem = FakeMem::new();
        let noise = [0xA5u8; 37];
        let key_a_va = place_masked_ctx(&mut mem, &key_a, &salt_a, &mask_a, &noise);
        let key_b_va = place_masked_ctx(&mut mem, &key_b, &salt_b, &mask_b, &noise);
        let region = Region {
            base: mem.base,
            size: mem.bytes.len(),
            kind: 0x20000,
        };

        let samples: [&[u8]; 4] = [&page_b, &page_missing, &page_a, &page_b];
        let found = recover_keys_from_regions(&mut mem, &[region], &samples).unwrap();
        assert_eq!(found.len(), 4);
        let a = found[2].as_ref().expect("salt_a 的密钥应被还原");
        assert_eq!(a.check.key, key_a);
        assert_eq!(a.address, key_a_va);
        assert!(a.sqlcipher4);
        let b = found[0].as_ref().expect("salt_b 的密钥应被还原");
        assert_eq!(b.check.key, key_b);
        assert_eq!(b.address, key_b_va);
        assert!(found[1].is_none(), "未出现在内存里的库不能伪造结果");
        assert_eq!(found[3].as_ref().unwrap().check.key, key_b);

        // 单样本走 memmem 快捷路径，结果必须和批量一致。
        let single = recover_keys_from_regions(&mut mem, &[region], &[&page_a[..]]).unwrap();
        assert_eq!(single[0].as_ref().unwrap().check.key, key_a);
        assert_eq!(single[0].as_ref().unwrap().address, key_a_va);
    }
}
