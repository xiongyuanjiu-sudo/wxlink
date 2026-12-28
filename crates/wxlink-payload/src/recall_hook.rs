//! 下行 `revokemsg` Call-site `E8` 目标改写（防撤回通道2 拦截层）。
//!
//! # 为什么不改目标函数入口
//!
//! 只改 profile `[recall].call_site_rva` 指定的那一条 5 字节 `E8` 调用指令（`call 0x17aaf90`）的
//! 4 字节 `rel32` 偏移（4.2.1.57 当前验证 `0x17aaf3a`；另一候选 `0x2425ff7` 实测 `detour_calls=0`），
//! 目标函数 `0x17aaf90` 序言保持原样：
//! - 反汇编仍是标准 `call`（opcode `E8` 不变），无函数头 `E9` 特征；
//! - `E8` 是直接相对调用，不触发 Windows CFG 间接调用目标检查；
//! - 被拦截时不调原函数、直接返回与原生一致的 `al = 1`；放行时直接函数指针调用原 `0x17aaf90`
//!   （原函数入口未改，不会形成自递归 trampoline）；
//! - 覆盖范围只锁死 profile 指定的一处调用点（4.2.1.57 真机已验证 `0x17aaf3a` 为下行撤回必经点）。
//!
//! # 会话与原消息编号来源
//!
//! 当 `[recall].xml_ptr_offset` 非 0（4.2.1.57 为 `0x150`）时，从参数对象该偏移读出原始
//! `<sysmsg type="revokemsg">` XML 的 `char*` 指针，用 `ReadProcessMemory` 分块读入固定栈数组（上限 1024B），
//! 在栈内扫描 `<session>` 与 `<newmsgid>`（兼容 `oldmsgid`/`msgid`）提取真实会话 username 与原消息 64 位 `server_id`；
//! 真拦截时若 `filter_session` 非空则仅当 `session` 等于它才跳过原函数返回 `al=1` 保留原行；
//! `filter_session` 为空（profile `[recall].all_sessions=true` 全量模式）时对所有会话保留原行。
//!
//! # 进程安全红线
//!
//! 1. detour 跑在微信同步线程上：只用 `ReadProcessMemory` 对自身读内存（坏地址只返回 false 不抛异常）、
//!    纯原子无锁环队列、定长栈缓冲与有上限指针读写；严禁 `unwrap`/越界索引/堆分配/锁 guard/文件 I/O。
//! 2. release 为 `panic = "abort"`：任何 panic 都会直接杀死微信，SEH 和 `catch_unwind` 都救不了。
//! 3. 只要 `E8` 还可能跳到我们的代码，DLL 绝不允许卸载。桥页（4KB）永不 `VirtualFree`；
//!    卸载时先还原原 `E8` 字节并校验，再把桥页跳转移回原生目标函数，双保险防残留线程 UAF。

use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};

use serde_json::{json, Value};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::Diagnostics::Debug::{FlushInstructionCache, ReadProcessMemory};
use windows::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use wxlink_probe::profile::RecallProfile;
use wxlink_probe::{Result, WxError};

const RING_CAP: usize = 1024;
const SESSION_BUF_CAP: usize = 96;
const FILTER_CAP: usize = 64;

const ST_EMPTY: usize = 0;
const ST_WRITING: usize = 1;
const ST_READY: usize = 2;
const ST_READING: usize = 3;

struct RingSlot {
    state: AtomicUsize,
    intercepted: AtomicU64,
    newmsgid: AtomicU64,
    ts_sec: AtomicU64,
    session_len: AtomicU64,
    session: [AtomicU8; SESSION_BUF_CAP],
}

impl RingSlot {
    const fn new() -> Self {
        Self {
            state: AtomicUsize::new(ST_EMPTY),
            intercepted: AtomicU64::new(0),
            newmsgid: AtomicU64::new(0),
            ts_sec: AtomicU64::new(0),
            session_len: AtomicU64::new(0),
            session: [const { AtomicU8::new(0) }; SESSION_BUF_CAP],
        }
    }
}

static RING: [RingSlot; RING_CAP] = [const { RingSlot::new() }; RING_CAP];
static WRITE_CURSOR: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

static ACTIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static DETOUR_CALLS: AtomicU64 = AtomicU64::new(0);
static CNT_SID_FAIL: AtomicU64 = AtomicU64::new(0);
static CNT_HDR_FAIL: AtomicU64 = AtomicU64::new(0);
static CNT_NID_ZERO: AtomicU64 = AtomicU64::new(0);
static CNT_LEN_BAD: AtomicU64 = AtomicU64::new(0);
static CNT_SESS_READ_FAIL: AtomicU64 = AtomicU64::new(0);
static CNT_FILTER_SKIP: AtomicU64 = AtomicU64::new(0);
static CNT_PUSHED: AtomicU64 = AtomicU64::new(0);

static GUARD_ENABLED: AtomicBool = AtomicBool::new(false);
static DRY_RUN: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// E8 当前未确认等于原 `rel32`（未还原或字节状态不确定）时为 true；回读确认等于原字节时清 false。
/// 卸载闸门在 `INSTALLED=false` 之外额外看它，防止半途中断留下悬空 E8 仍走 `FreeLibrary`。
static E8_UNVERIFIED: AtomicBool = AtomicBool::new(false);

static LAST_HOST_BEAT_MS: AtomicU64 = AtomicU64::new(0);
static HEARTBEAT_TIMEOUT_MS: AtomicU64 = AtomicU64::new(5_000);
/// 桥接心跳武装标志：桥接每次 `drain` 续心跳即置真（含本体增强绘制单独开启、E8 未装的场景）。
static BRIDGE_HEARTBEAT_ARMED: AtomicBool = AtomicBool::new(false);

/// 双缓冲过滤串：热更新 `filter_session` 时先写非活动槽位再 `Release` 切索引，
/// 避免微信同步线程 `session_matches_filter` 并发读到半旧半新的过滤串。
static FILTER_BYTES: [[AtomicU8; FILTER_CAP]; 2] = [
    [const { AtomicU8::new(0) }; FILTER_CAP],
    [const { AtomicU8::new(0) }; FILTER_CAP],
];
static FILTER_LEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static FILTER_ACTIVE: AtomicUsize = AtomicUsize::new(0);

static ORIG_TARGET_ADDR: AtomicUsize = AtomicUsize::new(0);
static CALL_SITE_ADDR: AtomicUsize = AtomicUsize::new(0);
static NEWMSGID_OFF: AtomicUsize = AtomicUsize::new(0);
static SESSION_OFF: AtomicUsize = AtomicUsize::new(0);
static XML_PTR_OFF: AtomicUsize = AtomicUsize::new(0);
static RET_VALUE: AtomicU32 = AtomicU32::new(1);
static ORIG_REL32: AtomicI32 = AtomicI32::new(0);
static STUB_PAGE: AtomicUsize = AtomicUsize::new(0);

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemTimeAsFileTime(ft: *mut u64);
    fn GetTickCount64() -> u64;
}

#[derive(Debug, Clone)]
pub struct DrainedEvent {
    pub server_id: String,
    pub session: String,
    pub ts: i64,
    pub intercepted: bool,
}

fn now_tick_ms() -> u64 {
    unsafe { GetTickCount64() }
}

/// 宿主桥接轮询 `RecallGuardDrain` 时续保活心跳，并同步 profile 最新超时阈值。
pub fn note_host_beat(timeout_ms: u64) {
    BRIDGE_HEARTBEAT_ARMED.store(true, Ordering::Release);
    HEARTBEAT_TIMEOUT_MS.store(timeout_ms, Ordering::Relaxed);
    LAST_HOST_BEAT_MS.store(now_tick_ms(), Ordering::Relaxed);
}

/// 泵自卸收尾后解除桥接心跳武装（模块即将卸载，状态仅用于收尾一致性）。
pub fn disarm_bridge_heartbeat_for_exit() {
    BRIDGE_HEARTBEAT_ARMED.store(false, Ordering::Release);
}

/// 当 E8 仍挂着（`INSTALLED`）或桥接心跳已武装（如本体增强绘制值守）且配置了非 0 超时时才判超时；
/// 与是否发生撤回事件完全无关。普通非托管常驻泵从未武装心跳，不受影响。
pub fn heartbeat_timeout_expired() -> bool {
    if !INSTALLED.load(Ordering::Acquire) && !BRIDGE_HEARTBEAT_ARMED.load(Ordering::Acquire) {
        return false;
    }
    let t = HEARTBEAT_TIMEOUT_MS.load(Ordering::Relaxed);
    if t == 0 {
        return false;
    }
    let last = LAST_HOST_BEAT_MS.load(Ordering::Relaxed);
    last != 0 && now_tick_ms().saturating_sub(last) >= t
}

fn now_unix_secs() -> u64 {
    let mut ticks: u64 = 0;
    unsafe { GetSystemTimeAsFileTime(&mut ticks) };
    ticks.saturating_sub(116_444_736_000_000_000) / 10_000_000
}

fn rpm_read(addr: usize, out: *mut u8, len: usize) -> bool {
    if addr == 0 || out.is_null() || len == 0 {
        return false;
    }
    let mut got: usize = 0;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            addr as *const c_void,
            out as *mut c_void,
            len,
            Some(&mut got),
        )
    }
    .is_ok();
    ok && got == len
}

fn push_event_inner(newmsgid: u64, sess: &[u8; SESSION_BUF_CAP], slen: usize, intercepted: bool) {
    let slen = if slen > SESSION_BUF_CAP {
        SESSION_BUF_CAP
    } else {
        slen
    };
    let ts = now_unix_secs();
    let mut n = 0usize;
    while n < RING_CAP {
        let pos = WRITE_CURSOR.fetch_add(1, Ordering::Relaxed);
        let idx = pos & (RING_CAP - 1);
        n += 1;
        let Some(slot) = RING.get(idx) else { continue };
        if slot
            .state
            .compare_exchange(ST_EMPTY, ST_WRITING, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            slot.intercepted
                .store(if intercepted { 1 } else { 0 }, Ordering::Relaxed);
            slot.newmsgid.store(newmsgid, Ordering::Relaxed);
            slot.ts_sec.store(ts, Ordering::Relaxed);
            slot.session_len.store(slen as u64, Ordering::Relaxed);
            let mut j = 0usize;
            while j < slen {
                let b = slot.session.get(j);
                if let Some(cell) = b {
                    let val = if j < slen {
                        unsafe { sess.as_ptr().add(j).read() }
                    } else {
                        0
                    };
                    cell.store(val, Ordering::Relaxed);
                }
                j += 1;
            }
            slot.state.store(ST_READY, Ordering::Release);
            return;
        }
    }
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

fn session_matches_filter(sess_ptr: *const u8, slen: usize) -> bool {
    let slot = FILTER_ACTIVE.load(Ordering::Acquire) & 1;
    let flt = FILTER_LEN[slot].load(Ordering::Acquire);
    if flt == 0 {
        return true;
    }
    if flt > FILTER_CAP || slen != flt || sess_ptr.is_null() {
        return false;
    }
    let bytes = &FILTER_BYTES[slot];
    let mut i = 0usize;
    while i < flt {
        let want = bytes.get(i).map(|c| c.load(Ordering::Relaxed)).unwrap_or(0);
        let got = unsafe { sess_ptr.add(i).read() };
        if got != want {
            return false;
        }
        i += 1;
    }
    true
}

fn set_filter_inner(filter_session: &str) -> std::result::Result<(), String> {
    let b = filter_session.trim().as_bytes();
    if b.len() > FILTER_CAP {
        return Err(format!(
            "filter_session 长度 {} 超过上限 {}",
            b.len(),
            FILTER_CAP
        ));
    }
    let next = (FILTER_ACTIVE.load(Ordering::Acquire) & 1) ^ 1;
    for (i, cell) in FILTER_BYTES[next].iter().enumerate() {
        let v = if i < b.len() { b[i] } else { 0 };
        cell.store(v, Ordering::Relaxed);
    }
    FILTER_LEN[next].store(b.len(), Ordering::Release);
    FILTER_ACTIVE.store(next, Ordering::Release);
    Ok(())
}

/// 安装/启用的卸载临界回调计数必须包住整个 detour 执行期，包括读原目标地址。
const XML_BUF_CAP: usize = 1024;

fn xb_at(buf: &[u8; XML_BUF_CAP], i: usize) -> u8 {
    buf.get(i).copied().unwrap_or(0)
}

/// 在 `hay_end` 有界范围内匹配 `tag_name` 的 `<tag>` 与 `</tag>` 位置（支持纯字节比较，零堆分配）。
fn find_xml_tag_span(
    buf: &[u8; XML_BUF_CAP],
    hay_end: usize,
    tag: &[u8],
) -> Option<(usize, usize)> {
    if tag.is_empty() || hay_end > XML_BUF_CAP {
        return None;
    }
    let tlen = tag.len();
    // open tag len = 1 + tlen + 1; close tag len = 2 + tlen + 1
    if tlen + 2 > hay_end {
        return None;
    }
    let mut i = 0usize;
    while i + tlen + 2 <= hay_end {
        if xb_at(buf, i) == b'<' {
            let mut j = 0usize;
            let mut eq = true;
            while j < tlen {
                if xb_at(buf, i + 1 + j) != tag.get(j).copied().unwrap_or(0) {
                    eq = false;
                    break;
                }
                j += 1;
            }
            if eq && xb_at(buf, i + 1 + tlen) == b'>' {
                let vstart = i + tlen + 2;
                // find closing tag </tag>
                let mut k = vstart;
                while k + tlen + 3 <= hay_end {
                    if xb_at(buf, k) == b'<' && xb_at(buf, k + 1) == b'/' {
                        let mut m = 0usize;
                        let mut ceq = true;
                        while m < tlen {
                            if xb_at(buf, k + 2 + m) != tag.get(m).copied().unwrap_or(0) {
                                ceq = false;
                                break;
                            }
                            m += 1;
                        }
                        if ceq && xb_at(buf, k + 2 + tlen) == b'>' {
                            if k >= vstart {
                                return Some((vstart, k - vstart));
                            }
                            return None;
                        }
                    }
                    k += 1;
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

/// 从指向原始 revokemsg XML 的 C 字符串指针读取 <session> 与 <newmsgid>（兼容 oldmsgid/msgid 兜底）。
/// 全程固定栈数组 + ReadProcessMemory，禁止堆分配与 panic。
fn read_revoke_xml_fields(
    xml_ptr: usize,
    sess_out: &mut [u8; SESSION_BUF_CAP],
) -> Option<(u64, usize)> {
    if !(0x10000..0x7FFF_FFFF_FFFF).contains(&xml_ptr) {
        return None;
    }
    let mut buf = [0u8; XML_BUF_CAP];
    let mut xml_len = 0usize;
    let mut found_nul = false;
    while xml_len < XML_BUF_CAP && !found_nul {
        let cur_addr = xml_ptr.wrapping_add(xml_len);
        // 按 4KB 页内剩余字节截断单次 ReadProcessMemory 长度，避免 XML 结尾 `\0` 紧贴未映射页边界时
        // 定长 64B 读取返回 ERROR_PARTIAL_COPY 而静默放行撤回。
        let page_rem = 0x1000usize - (cur_addr & 0xfff);
        let max_step = (XML_BUF_CAP - xml_len).min(64).min(page_rem);
        let dst = buf.as_mut_ptr().wrapping_add(xml_len);
        let mut step = max_step;
        if !rpm_read(cur_addr, dst, step) {
            // 退化为逐字节安全探测，直到遇到 `\0` 或真正不可读页边界。
            let mut single_ok = false;
            while xml_len < XML_BUF_CAP {
                let mut byte = 0u8;
                if !rpm_read(xml_ptr.wrapping_add(xml_len), &mut byte as *mut u8, 1) {
                    break;
                }
                single_ok = true;
                if byte == 0 {
                    break;
                }
                if let Some(slot) = buf.get_mut(xml_len) {
                    *slot = byte;
                }
                xml_len += 1;
            }
            if !single_ok && xml_len == 0 {
                return None;
            }
            break;
        }
        let mut k = 0usize;
        while k < step {
            if xb_at(&buf, xml_len + k) == 0 {
                xml_len += k;
                found_nul = true;
                break;
            }
            k += 1;
        }
        if !found_nul {
            xml_len += step;
        }
        let _ = &mut step;
    }
    if xml_len == 0 {
        return None;
    }

    let (sstart, slen_raw) = find_xml_tag_span(&buf, xml_len, b"session")?;
    let mut vstart = sstart;
    let mut slen = slen_raw;
    // 兼容 CDATA 包裹（若有）
    if slen >= 12 && xb_at(&buf, vstart) == b'<' {
        let mut cd = true;
        for (j, c) in b"<![CDATA[".iter().enumerate() {
            if xb_at(&buf, vstart + j) != *c {
                cd = false;
                break;
            }
        }
        if cd {
            vstart += 9;
            slen -= 9;
            if slen >= 3
                && xb_at(&buf, vstart + slen - 3) == b']'
                && xb_at(&buf, vstart + slen - 2) == b']'
                && xb_at(&buf, vstart + slen - 1) == b'>'
            {
                slen -= 3;
            }
        }
    }
    if slen == 0 || slen > SESSION_BUF_CAP {
        return None;
    }
    let mut k = 0usize;
    while k < slen {
        if let Some(o) = sess_out.get_mut(k) {
            *o = xb_at(&buf, vstart + k);
        }
        k += 1;
    }

    for tag in [
        b"newmsgid".as_slice(),
        b"oldmsgid".as_slice(),
        b"msgid".as_slice(),
    ] {
        if let Some((nstart, nlen)) = find_xml_tag_span(&buf, xml_len, tag) {
            if nlen > 0 && nlen <= 20 {
                let mut val = 0u64;
                let mut all_digits = true;
                let mut d = 0usize;
                while d < nlen {
                    let ch = xb_at(&buf, nstart + d);
                    if !ch.is_ascii_digit() {
                        all_digits = false;
                        break;
                    }
                    val = val.saturating_mul(10).saturating_add((ch - b'0') as u64);
                    d += 1;
                }
                if all_digits && val != 0 {
                    return Some((val, slen));
                }
            }
        }
    }
    None
}

extern "system" fn recall_detour(rcx: usize, rdx: usize, r8: usize) -> u8 {
    ACTIVE_CALLS.fetch_add(1, Ordering::SeqCst);
    DETOUR_CALLS.fetch_add(1, Ordering::Relaxed);

    let enabled = GUARD_ENABLED.load(Ordering::Acquire);
    if enabled && rdx != 0 {
        let is_dry = DRY_RUN.load(Ordering::Relaxed);
        let xml_off = XML_PTR_OFF.load(Ordering::Relaxed);
        let mut handled_fields = false;
        let mut nid = 0u64;
        let mut sess = [0u8; SESSION_BUF_CAP];
        let mut slen = 0usize;

        if xml_off != 0 {
            let mut ptr_b = [0u8; 8];
            if rpm_read(rdx.wrapping_add(xml_off), ptr_b.as_mut_ptr(), 8) {
                let xp = u64::from_le_bytes(ptr_b) as usize;
                if let Some((v_nid, v_slen)) = read_revoke_xml_fields(xp, &mut sess) {
                    nid = v_nid;
                    slen = v_slen;
                    handled_fields = true;
                }
            }
            if !handled_fields {
                CNT_LEN_BAD.fetch_add(1, Ordering::Relaxed);
                CNT_FILTER_SKIP.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            let n_off = NEWMSGID_OFF.load(Ordering::Relaxed);
            let s_off = SESSION_OFF.load(Ordering::Relaxed);
            let mut sid_bytes = [0u8; 8];
            if rpm_read(rdx.wrapping_add(n_off), sid_bytes.as_mut_ptr(), 8) {
                nid = u64::from_le_bytes(sid_bytes);
                let mut hdr = [0u8; 32];
                if rpm_read(rdx.wrapping_add(s_off), hdr.as_mut_ptr(), 32) {
                    let len = u64::from_le_bytes([
                        hdr[16], hdr[17], hdr[18], hdr[19], hdr[20], hdr[21], hdr[22], hdr[23],
                    ]) as usize;
                    let cap = u64::from_le_bytes([
                        hdr[24], hdr[25], hdr[26], hdr[27], hdr[28], hdr[29], hdr[30], hdr[31],
                    ]) as usize;
                    if len > 0 && len <= SESSION_BUF_CAP && (cap < 16 || cap >= len) {
                        let heap_ptr = u64::from_le_bytes([
                            hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
                        ]) as usize;
                        let data_addr = if cap < 16 {
                            rdx.wrapping_add(s_off)
                        } else {
                            heap_ptr
                        };
                        if data_addr != 0 && rpm_read(data_addr, sess.as_mut_ptr(), len) {
                            slen = len;
                            handled_fields = true;
                        }
                    }
                }
            }
            if !handled_fields {
                CNT_LEN_BAD.fetch_add(1, Ordering::Relaxed);
            }
        }

        if handled_fields {
            let filter_ok = slen > 0 && session_matches_filter(sess.as_ptr(), slen);
            if filter_ok {
                CNT_PUSHED.fetch_add(1, Ordering::Relaxed);
                push_event_inner(nid, &sess, slen, !is_dry);
                if !is_dry {
                    let rv = RET_VALUE.load(Ordering::Relaxed);
                    ACTIVE_CALLS.fetch_sub(1, Ordering::SeqCst);
                    return rv as u8;
                }
            } else {
                CNT_FILTER_SKIP.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // 按 x64 Windows ABI 原样转发前 3 个寄存器参数（r8 为易失寄存器，不转发可能被 detour 内指令改写）：
    // 对 2 参目标（0x17aaf90）多余 r8 会被被调方忽略，对 3 参目标（如解析函数 0x2324870）则原样传递。
    let orig = ORIG_TARGET_ADDR.load(Ordering::Relaxed);
    let ret = if orig != 0 {
        let f: extern "system" fn(usize, usize, usize) -> u8 = unsafe { std::mem::transmute(orig) };
        f(rcx, rdx, r8)
    } else {
        1
    };
    ACTIVE_CALLS.fetch_sub(1, Ordering::SeqCst);
    ret
}

/// 桥页机器码布局（16 字节）：
/// - `page+0..6`: `FF 25 02 00 00 00` = `jmp qword ptr [rip + 2]`（纯尾跳，不压新栈帧、不破坏任何寄存器）
/// - `page+6..8`: `90 90` = `nop; nop`（填充使目标地址槽严格 8 字节对齐到 `page+8`）
/// - `page+8..16`: `<u64 target>`（8 字节对齐，热切目标时单条 `AtomicU64::store` 原子生效，无指令覆写撕裂窗口）
const BRIDGE_PROLOGUE: [u8; 8] = [0xFF, 0x25, 0x02, 0x00, 0x00, 0x00, 0x90, 0x90];

fn write_bridge_code(page: usize, jump_target: usize) -> std::result::Result<(), String> {
    if page == 0 || jump_target == 0 {
        return Err("桥页地址或跳转目标为空".to_string());
    }
    if (page & 7) != 0 {
        return Err(format!("桥页地址 0x{page:X} 未 8 字节对齐"));
    }
    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    // 改写窗口内可能已有在途线程跳进桥页取指，若临时改成纯 RW 失去执行权限会直接 AV，故保持 RWX。
    let ok = unsafe {
        VirtualProtect(
            page as *const c_void,
            0x1000,
            PAGE_EXECUTE_READWRITE,
            &mut old_prot,
        )
    }
    .is_ok();
    if !ok {
        return Err(format!("桥页 VirtualProtect RWX 失败 (err={:?})", unsafe {
            GetLastError()
        }));
    }

    // 若前 8 字节已是固定间接跳指令则绝不重覆指令字节，只对 8 字节对齐的 `page+8` 做原子 64 位写，
    // 彻底消除卸载回写时在途线程取指撕裂 64 位地址的崩溃风险。
    let mut cur_hdr = [0u8; 8];
    let already_init = rpm_read(page, cur_hdr.as_mut_ptr(), 8) && cur_hdr == BRIDGE_PROLOGUE;
    unsafe {
        let target_slot = &*((page + 8) as *const AtomicU64);
        target_slot.store(jump_target as u64, Ordering::Release);
        if !already_init {
            std::ptr::copy_nonoverlapping(BRIDGE_PROLOGUE.as_ptr(), page as *mut u8, 8);
        }
    }
    std::sync::atomic::fence(Ordering::SeqCst);

    let mut tmp_prot = PAGE_PROTECTION_FLAGS(0);
    let restore_ok = unsafe {
        VirtualProtect(
            page as *const c_void,
            0x1000,
            PAGE_EXECUTE_READ,
            &mut tmp_prot,
        )
    }
    .is_ok();
    unsafe {
        let _ = FlushInstructionCache(GetCurrentProcess(), Some(page as *const c_void), 16);
    }
    if !restore_ok {
        return Err("桥页恢复 PAGE_EXECUTE_READ 失败（调用方不得按已回写成功卸载）".to_string());
    }
    Ok(())
}

/// 回读桥页机器码，确认它是 `jmp qword ptr [rip+2] ; nop; nop ; dq target` 且目标严格等于 `target`。
fn bridge_points_to(page: usize, target: usize) -> bool {
    if page == 0 || target == 0 {
        return false;
    }
    let mut buf = [0u8; 16];
    if !rpm_read(page, buf.as_mut_ptr(), 16) {
        return false;
    }
    if buf[..8] != BRIDGE_PROLOGUE {
        return false;
    }
    let imm = u64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    imm == target as u64
}

fn alloc_near_bridge(call_site: usize) -> std::result::Result<usize, String> {
    let existing = STUB_PAGE.load(Ordering::Relaxed);
    if existing != 0 {
        return Ok(existing);
    }
    // 在 call_site 前后各 ±2GB rel32 可达范围内，从 2MB 外按 64KB 对齐步长线性探测：
    // 大模块（Weixin.dll 本身超 200MB）附近 2 的幂次稀疏点容易全落在已映射区，64KB 细扫命中率高。
    let call_site = call_site as i64;
    let mut delta = 0x20_0000i64;
    let mut attempt = 0usize;
    while delta < 0x7F00_0000i64 && attempt < 24000 {
        for sign in [1i64, -1i64] {
            attempt += 1;
            let hint_i = call_site.saturating_add(delta * sign) & !0xFFFFi64;
            if hint_i <= 0x10_0000 || hint_i >= 0x7FFF_0000_0000i64 {
                continue;
            }
            let p = unsafe {
                VirtualAlloc(
                    Some(hint_i as *const c_void),
                    0x1000,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            let addr = p as usize;
            if p.is_null() {
                continue;
            }
            let diff = (addr as i64).saturating_sub(call_site).abs();
            if diff < 0x7FFF_0000i64 {
                STUB_PAGE.store(addr, Ordering::Relaxed);
                return Ok(addr);
            }
            // 落在 rel32 可达范围外（hint 被系统挪走）必须立刻释放，防止泄漏远地址页
            unsafe {
                let _ = windows::Win32::System::Memory::VirtualFree(
                    p,
                    0,
                    windows::Win32::System::Memory::MEM_RELEASE,
                );
            }
        }
        delta = delta.saturating_add(0x1_0000i64);
    }
    Err("在目标 E8 ±2GB 内申请不到 4KB 桥页内存".to_string())
}

/// rel32 的 4 字节必须落在同一条 64B 缓存行内（64 整除 4KB，同缓存行必然同页），
/// 单条 dword store 才不会被硬件拆成跨行两次总线事务。
fn rel32_cacheline_safe(call_site_plus_1: usize) -> bool {
    (call_site_plus_1 & 63) <= 60
}

/// 单次硬件 dword store 写 `rel32`。
///
/// # 为什么不用 `write_volatile(*mut i32)`
/// `call_site+1` 常不满足 4 字节对齐（如线上 RVA `0x17aaf3a+1 = 0x17aaf3b` 模 4 = 3），
/// 对未对齐指针调 `write_volatile` 在 Rust 语义里是 UB，LLVM 可假定对齐而拆分/重排写序。
/// 这里用单条 `mov dword ptr [addr], reg32`，在同缓存行 WB 内存上由硬件保证原子写入不撕裂。
unsafe fn write_rel32_dword(target: usize, value: i32) {
    core::arch::asm!(
        "mov dword ptr [{}], {:e}",
        in(reg) target,
        in(reg) value,
        options(nostack, preserves_flags)
    );
}

/// 回读 5 字节确认 `0xE8` opcode 未变且后 4 字节 `rel32` 与预期逐字节一致。
fn rel32_bytes_match(call_site: usize, rel32: i32) -> bool {
    if call_site == 0 {
        return false;
    }
    let mut cur = [0u8; 5];
    if !rpm_read(call_site, cur.as_mut_ptr(), 5) {
        return false;
    }
    let rb = rel32.to_le_bytes();
    cur[0] == 0xE8 && cur[1] == rb[0] && cur[2] == rb[1] && cur[3] == rb[2] && cur[4] == rb[3]
}

/// 只改 `call_site` 处 5 字节 `E8` 指令的后 4 字节 `rel32`。
///
/// 失败回滚契约（防「报未安装但 E8 残留指向桥页」导致卸载 UAF）：
/// - 尚未写入 dword 就失败（跨缓存行或首次 `VirtualProtect` 失败）：原样返回 `Err`，E8 未动；
/// - 已写入 `new_rel32` 后页保护恢复失败或回读不一致：先在本函数内回滚写回 `orig_rel32` 并回读确认，
///   只有确认回到 `orig_rel32` 才返回普通 `Err`；回滚也未确认时置 `E8_UNVERIFIED=true`，
///   卸载闸门见此标志一律拒绝 `FreeLibrary`。
fn patch_call_rel32(
    call_site: usize,
    orig_rel32: i32,
    new_rel32: i32,
) -> std::result::Result<(), String> {
    if call_site == 0 {
        return Err("call_site 为空，拒绝改写".to_string());
    }
    let target = call_site
        .checked_add(1)
        .ok_or_else(|| "call_site 地址溢出".to_string())?;
    if !rel32_cacheline_safe(target) {
        return Err(format!(
            "call_site+1 (0x{target:X}) 跨 64B 缓存行边界，拒绝非原子改写 rel32"
        ));
    }

    let mut old_prot = PAGE_PROTECTION_FLAGS(0);
    let vp_ok = unsafe {
        VirtualProtect(
            target as *const c_void,
            4,
            PAGE_EXECUTE_READWRITE,
            &mut old_prot,
        )
    }
    .is_ok();
    if !vp_ok {
        return Err(format!(
            "call_site+1 VirtualProtect RWX 失败 (err={:?})",
            unsafe { GetLastError() }
        ));
    }

    unsafe { write_rel32_dword(target, new_rel32) };
    std::sync::atomic::fence(Ordering::SeqCst);
    unsafe {
        let _ = FlushInstructionCache(GetCurrentProcess(), Some(call_site as *const c_void), 5);
    }

    let mut restore_prot = PAGE_PROTECTION_FLAGS(0);
    let restore_ok =
        unsafe { VirtualProtect(target as *const c_void, 4, old_prot, &mut restore_prot) }.is_ok();
    let readback_ok = rel32_bytes_match(call_site, new_rel32);

    if restore_ok && readback_ok {
        E8_UNVERIFIED.store(!rel32_bytes_match(call_site, orig_rel32), Ordering::Release);
        return Ok(());
    }

    // 已写入后失败：重新确保页可写再回滚（首次 VirtualProtect 已成功，old_prot 必为真实原保护属性）。
    let mut rb_prot = PAGE_PROTECTION_FLAGS(0);
    let rb_vp_ok = unsafe {
        VirtualProtect(
            target as *const c_void,
            4,
            PAGE_EXECUTE_READWRITE,
            &mut rb_prot,
        )
    }
    .is_ok();
    if rb_vp_ok {
        unsafe { write_rel32_dword(target, orig_rel32) };
        std::sync::atomic::fence(Ordering::SeqCst);
        unsafe {
            let _ = FlushInstructionCache(GetCurrentProcess(), Some(call_site as *const c_void), 5);
        }
        let mut rb_tmp = PAGE_PROTECTION_FLAGS(0);
        let _ = unsafe { VirtualProtect(target as *const c_void, 4, old_prot, &mut rb_tmp) };
    }
    let rollback_ok = rel32_bytes_match(call_site, orig_rel32);
    E8_UNVERIFIED.store(!rollback_ok, Ordering::Release);

    if rollback_ok {
        Err(format!(
            "改写 E8 后收尾校验失败（restore_ok={restore_ok}, readback_ok={readback_ok}），已回滚并确认原 rel32"
        ))
    } else {
        crate::log("[recall-guard] E8 改写与回滚均未确认原字节，已置 E8_UNVERIFIED 禁止卸载 DLL");
        Err("改写 E8 失败且回滚原 rel32 未确认（E8_UNVERIFIED 已置位，禁止卸载模块）".to_string())
    }
}
pub fn install(
    base: usize,
    p: &RecallProfile,
    filter_session: &str,
    dry_run: bool,
) -> Result<Value> {
    // 空 filter_session 表示全量拦截（2026-12-27 用户授权全量模式）；非空时按会话精确过滤。
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "防撤回拦截拒绝在反射加载模式下安装（原生同步线程无 payload 私有 TLS 块），请用标准 LoadLibrary 常驻模式"
                .to_string(),
        ));
    }
    p.ensure_verified()
        .map_err(|e| WxError::Other(e.to_string()))?;
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    set_filter_inner(filter_session).map_err(WxError::Other)?;
    DRY_RUN.store(dry_run, Ordering::Relaxed);
    HEARTBEAT_TIMEOUT_MS.store(p.heartbeat_timeout_ms, Ordering::Relaxed);
    LAST_HOST_BEAT_MS.store(now_tick_ms(), Ordering::Relaxed);

    if INSTALLED.load(Ordering::Acquire) {
        GUARD_ENABLED.store(true, Ordering::Release);
        return Ok(status_value("updated_filter"));
    }

    let call_site = base + p.call_site_rva as usize;
    let orig_target = base + p.target_fn_rva as usize;
    let exp = p
        .expected_call_bytes()
        .map_err(|e| WxError::Other(e.to_string()))?;

    let mut cur = [0u8; 5];
    if !rpm_read(call_site, cur.as_mut_ptr(), 5) {
        return Err(WxError::Other(format!(
            "无法读取 call_site 0x{:X} 机器码",
            call_site
        )));
    }
    if cur != exp {
        return Err(WxError::Other(format!(
            "call_site 0x{:X} 机器码与 profile 预期不符（{:02X?} != {:02X?}），拒绝改写",
            call_site, cur, exp
        )));
    }

    let bridge_page = alloc_near_bridge(call_site).map_err(WxError::Other)?;
    let detour_addr = recall_detour as *const () as usize;
    write_bridge_code(bridge_page, detour_addr).map_err(WxError::Other)?;

    let rel_i64 = (bridge_page as i64) - (call_site as i64 + 5);
    let new_rel32 = i32::try_from(rel_i64)
        .map_err(|_| WxError::Other(format!("桥页距离超出 rel32 范围（diff={}）", rel_i64)))?;
    let orig_rel32 = i32::from_le_bytes([exp[1], exp[2], exp[3], exp[4]]);

    ORIG_TARGET_ADDR.store(orig_target, Ordering::Relaxed);
    CALL_SITE_ADDR.store(call_site, Ordering::Relaxed);
    NEWMSGID_OFF.store(p.newmsgid_offset as usize, Ordering::Relaxed);
    SESSION_OFF.store(p.session_offset as usize, Ordering::Relaxed);
    XML_PTR_OFF.store(p.xml_ptr_offset as usize, Ordering::Relaxed);
    ORIG_REL32.store(orig_rel32, Ordering::Relaxed);
    let ret_v = if p.ret_value == 0 {
        1u32
    } else {
        p.ret_value as u32
    };
    RET_VALUE.store(ret_v, Ordering::Relaxed);

    // 先置好参数再打开开关，最后才改 E8 目标偏移
    GUARD_ENABLED.store(true, Ordering::Release);
    if let Err(e) = patch_call_rel32(call_site, orig_rel32, new_rel32) {
        GUARD_ENABLED.store(false, Ordering::Release);
        // 按 E8 真实回读结果同步 INSTALLED / E8_UNVERIFIED，绝不把残留指向桥页的 E8 谎报成未安装。
        let still_patched = rel32_bytes_match(call_site, new_rel32);
        let orig_ok = rel32_bytes_match(call_site, orig_rel32);
        if still_patched {
            INSTALLED.store(true, Ordering::Release);
        }
        E8_UNVERIFIED.store(!orig_ok, Ordering::Release);
        return Err(WxError::Other(if still_patched {
            format!(
                "写入 E8 后异常且回滚未确认，E8 仍指向桥页（已关开关纯放行并标记 installed，拒绝卸载模块）: {e}"
            )
        } else if orig_ok {
            format!("写入 E8 目标失败，已确认原字节未改动/已回滚: {e}")
        } else {
            format!("写入 E8 目标失败且字节状态未确认（已关开关纯放行，禁止卸载模块）: {e}")
        }));
    }

    let mut verify = [0u8; 5];
    let ok_read = rpm_read(call_site, verify.as_mut_ptr(), 5);
    let mut expect_new = [0u8; 5];
    expect_new[0] = 0xE8;
    expect_new[1..].copy_from_slice(&new_rel32.to_le_bytes());
    if !ok_read || verify != expect_new {
        let rb_ok = patch_call_rel32(call_site, orig_rel32, orig_rel32).is_ok()
            && rel32_bytes_match(call_site, orig_rel32);
        GUARD_ENABLED.store(false, Ordering::Release);
        E8_UNVERIFIED.store(!rb_ok, Ordering::Release);
        INSTALLED.store(
            !rb_ok && rel32_bytes_match(call_site, new_rel32),
            Ordering::Release,
        );
        return Err(WxError::Other(if rb_ok {
            "E8 改写后回读校验失败，已回滚并关闭开关".to_string()
        } else {
            "E8 改写后回读校验失败且回滚未确认，已关闭开关并禁止卸载模块".to_string()
        }));
    }

    INSTALLED.store(true, Ordering::Release);
    crate::log(&format!(
        "[recall-guard] 已安装 Call-site E8 拦截 call_site=0x{:X} bridge=0x{:X} filter={:?}",
        call_site, bridge_page, filter_session
    ));
    Ok(status_value("installed"))
}

pub fn uninstall() -> Result<Value> {
    let ok = uninstall_inner();
    Ok(status_value(if ok {
        "uninstalled"
    } else {
        "uninstall_failed"
    }))
}

/// 直接回读当前内存里的 E8 字节，确认等于 `0xE8 + orig_rel32`（不信缓存状态位）。
/// `CALL_SITE_ADDR == 0` 表示本模块实例从未尝试过改写 E8，E8 必为原生状态。
fn e8_currently_matches_orig() -> bool {
    let call_site = CALL_SITE_ADDR.load(Ordering::Relaxed);
    if call_site == 0 {
        return true;
    }
    rel32_bytes_match(call_site, ORIG_REL32.load(Ordering::Relaxed))
}

/// 桥页卸载安全判据：从未进入 E8 改写流程（`CALL_SITE_ADDR == 0`，桥页地址外部无引用）或桥页不存在时安全；
/// 否则必须确认桥页已尾跳到微信原生目标函数而非本 DLL 的 detour。
fn bridge_safe_for_unload() -> bool {
    let call_site = CALL_SITE_ADDR.load(Ordering::Relaxed);
    let bridge = STUB_PAGE.load(Ordering::Relaxed);
    if call_site == 0 || bridge == 0 {
        return true;
    }
    let orig = ORIG_TARGET_ADDR.load(Ordering::Relaxed);
    orig != 0 && bridge_points_to(bridge, orig)
}

/// 卸载就绪纯裁决：宽限完成、E8 已确认还原、桥页安全且在途调用归零才放行。
/// 刻意不依赖 `installed`：`INSTALLED=false` 也可能只是 `Op::Shutdown` 先清过或安装中途失败。
fn unload_gate_decision(
    _installed: bool,
    e8_restored: bool,
    bridge_ok: bool,
    active_calls: usize,
    grace_done: bool,
) -> bool {
    e8_restored && bridge_ok && active_calls == 0 && grace_done
}

fn uninstall_inner() -> bool {
    // 先关开关：即使字节还没还原，后续进入 detour 的线程也只会调原函数放行。
    GUARD_ENABLED.store(false, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);

    // 幂等统一还原：即使入口 INSTALLED==false（如 Op::Shutdown 已先调过一次、或上次安装中途失败），
    // 只要 E8 还没回到原字节就继续写回，绝不盲报成功。
    let call_site = CALL_SITE_ADDR.load(Ordering::Relaxed);
    let orig_rel32 = ORIG_REL32.load(Ordering::Relaxed);
    if call_site != 0 && !rel32_bytes_match(call_site, orig_rel32) {
        if let Err(e) = patch_call_rel32(call_site, orig_rel32, orig_rel32) {
            crate::log(&format!(
                "[recall-guard] 卸载还原 E8 写入失败（保持 DLL 驻留纯放行）: {e}"
            ));
        }
    }

    let e8_ok = e8_currently_matches_orig();
    E8_UNVERIFIED.store(!e8_ok, Ordering::Release);

    // 桥页绝不释放，只把桥页跳转目标改回原函数并回读确认：
    // 1) E8 还原成功后，万一有极慢线程在还原前已取指桥页但还没进 detour（尚未计入 ACTIVE_CALLS），
    //    它也会直接尾跳到微信原生函数，绝不跳回已卸载的本 DLL 代码页；
    // 2) E8 暂未还原成功时同样尝试回写，使残留 E8 → 桥页 → 原函数纯尾跳绕开本 DLL 的 detour。
    let bridge_ok = if bridge_safe_for_unload() {
        true
    } else {
        let bridge = STUB_PAGE.load(Ordering::Relaxed);
        let orig = ORIG_TARGET_ADDR.load(Ordering::Relaxed);
        if orig == 0 {
            crate::log("[recall-guard] 桥页存在但原函数目标地址为 0，拒绝卸载模块");
            false
        } else {
            match write_bridge_code(bridge, orig) {
                Ok(()) => bridge_points_to(bridge, orig),
                Err(e) => {
                    crate::log(&format!(
                        "[recall-guard] 桥页回写原函数跳转失败（保持 DLL 驻留）: {e}"
                    ));
                    false
                }
            }
        }
    };

    if !e8_ok || !bridge_ok {
        crate::log("[recall-guard] E8 或桥页未确认还原（保持 DLL 驻留纯放行，拒绝卸载模块）");
        return false;
    }

    INSTALLED.store(false, Ordering::Release);
    crate::log("[recall-guard] 已卸载 Call-site 拦截并还原原 E8 字节");
    true
}

/// DLL 即将 `FreeLibrary` 前的最后闸门：只有确认原 `E8` 已还原且无在途 detour 才返回 true。
/// 返回 false 时调用方必须放弃卸载模块，让进程带着纯放行空转 DLL 继续运行（绝不产生悬空代码页跳转）。
pub fn shutdown_uninstall_report() -> bool {
    uninstall_inner()
}

pub fn prepare_dll_unload() -> bool {
    GUARD_ENABLED.store(false, Ordering::SeqCst);

    // 删除 !INSTALLED 早返回：Op::Shutdown 已先调 uninstall 清了 INSTALLED 时，若此刻直接放行会跳过
    // 桥页兜底与在途 ACTIVE_CALLS 等待，把仍在 detour/桥页里运行的线程留在随后 FreeLibrary 的镜像上。
    // uninstall_inner 幂等安全：失败不致命，下方还会直接回读真实字节做最终裁决。
    let _ = uninstall_inner();

    // 无论本次是否第一次执行、INSTALLED 先前是否为 false，宽限期与在途归零等待都必须完整执行。
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut rounds = 0usize;
    while ACTIVE_CALLS.load(Ordering::Acquire) != 0 && rounds < 20 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        rounds += 1;
    }
    let active_calls = ACTIVE_CALLS.load(Ordering::Acquire);

    // 最终放行前直接回读 E8 原始字节比对并同时要求 !E8_UNVERIFIED；超时未归零返回 false，
    // 由 lib.rs 外层循环保持纯放行驻留并每秒重试，绝不 FreeLibrary。
    let e8_bytes_ok = e8_currently_matches_orig();
    if !e8_bytes_ok {
        E8_UNVERIFIED.store(true, Ordering::Release);
    }
    let e8_restored = !E8_UNVERIFIED.load(Ordering::Acquire) && e8_bytes_ok;
    let bridge_ok = bridge_safe_for_unload();
    unload_gate_decision(
        INSTALLED.load(Ordering::Acquire),
        e8_restored,
        bridge_ok,
        active_calls,
        true,
    )
}

pub fn drain_events() -> Vec<DrainedEvent> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < RING_CAP {
        if let Some(slot) = RING.get(i) {
            if slot
                .state
                .compare_exchange(ST_READY, ST_READING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let sid = slot.newmsgid.load(Ordering::Relaxed);
                let ts = slot.ts_sec.load(Ordering::Relaxed) as i64;
                let intercepted = slot.intercepted.load(Ordering::Relaxed) != 0;
                let raw_len = slot.session_len.load(Ordering::Relaxed) as usize;
                let len = if raw_len > SESSION_BUF_CAP {
                    SESSION_BUF_CAP
                } else {
                    raw_len
                };
                let mut bytes = [0u8; SESSION_BUF_CAP];
                let mut j = 0usize;
                while j < len {
                    if let Some(cell) = slot.session.get(j) {
                        bytes[j] = cell.load(Ordering::Relaxed);
                    }
                    j += 1;
                }
                slot.state.store(ST_EMPTY, Ordering::Release);
                let s = String::from_utf8_lossy(&bytes[..len]).into_owned();
                out.push(DrainedEvent {
                    server_id: sid.to_string(),
                    session: s,
                    ts,
                    intercepted,
                });
            }
        }
        i += 1;
    }
    out
}

pub fn status_value(reason: &str) -> Value {
    json!({
        "installed": INSTALLED.load(Ordering::Acquire),
        "enabled": GUARD_ENABLED.load(Ordering::Acquire),
        "filter_session": current_filter_string(),
        "dry_run": DRY_RUN.load(Ordering::Relaxed),
        "active_calls": ACTIVE_CALLS.load(Ordering::Relaxed),
        "dropped": DROPPED.load(Ordering::Relaxed),
        "detour_calls": DETOUR_CALLS.load(Ordering::Relaxed),
        "cnt_sid_fail": CNT_SID_FAIL.load(Ordering::Relaxed),
        "cnt_hdr_fail": CNT_HDR_FAIL.load(Ordering::Relaxed),
        "cnt_nid_zero": CNT_NID_ZERO.load(Ordering::Relaxed),
        "cnt_len_bad": CNT_LEN_BAD.load(Ordering::Relaxed),
        "cnt_sess_read_fail": CNT_SESS_READ_FAIL.load(Ordering::Relaxed),
        "cnt_filter_skip": CNT_FILTER_SKIP.load(Ordering::Relaxed),
        "cnt_pushed": CNT_PUSHED.load(Ordering::Relaxed),
        "heartbeat_timeout_ms": HEARTBEAT_TIMEOUT_MS.load(Ordering::Relaxed),
        "heartbeat_timeout_expired": heartbeat_timeout_expired(),
        "bridge_page": format!("0x{:X}", STUB_PAGE.load(Ordering::Relaxed)),
        "call_site": format!("0x{:X}", CALL_SITE_ADDR.load(Ordering::Relaxed)),
        "reason": reason,
    })
}

fn current_filter_string() -> String {
    let slot = FILTER_ACTIVE.load(Ordering::Acquire) & 1;
    let len = FILTER_LEN[slot].load(Ordering::Acquire);
    if len == 0 || len > FILTER_CAP {
        return String::new();
    }
    let mut b = [0u8; FILTER_CAP];
    for i in 0..len {
        b[i] = FILTER_BYTES[slot][i].load(Ordering::Relaxed);
    }
    String::from_utf8_lossy(&b[..len]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_push_drain_and_filter_roundtrip() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        while !drain_events().is_empty() {}
        set_filter_inner("wxid_test_session").unwrap();
        let name = b"wxid_test_session";
        let mut sbuf = [0u8; SESSION_BUF_CAP];
        sbuf[..name.len()].copy_from_slice(name);
        assert!(session_matches_filter(sbuf.as_ptr(), name.len()));
        let other = b"wxid_other_xyz";
        assert!(!session_matches_filter(other.as_ptr(), other.len()));

        push_event_inner(9001, &sbuf, name.len(), true);
        push_event_inner(9002, &sbuf, name.len(), false);
        let ev = drain_events();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].server_id, "9001");
        assert!(ev[0].intercepted);
        assert!(!ev[1].intercepted);
        assert_eq!(ev[0].session, "wxid_test_session");
        assert!(drain_events().is_empty());
        set_filter_inner("").unwrap();
    }

    #[test]
    fn empty_filter_matches_all_sessions_in_full_mode() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_filter_inner("").unwrap();
        let s1 = b"wxid_demo_peer_a";
        let s2 = b"12345678@chatroom";
        assert!(session_matches_filter(s1.as_ptr(), s1.len()));
        assert!(session_matches_filter(s2.as_ptr(), s2.len()));
        set_filter_inner("wxid_demo_peer_a").unwrap();
        assert!(session_matches_filter(s1.as_ptr(), s1.len()));
        assert!(!session_matches_filter(s2.as_ptr(), s2.len()));
        set_filter_inner("").unwrap();
    }

    #[test]
    fn heartbeat_timeout_fires_for_e8_or_armed_bridge_and_respects_zero() {
        static HB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = HB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_inst = INSTALLED.load(Ordering::SeqCst);
        let prev_arm = BRIDGE_HEARTBEAT_ARMED.load(Ordering::SeqCst);

        INSTALLED.store(false, Ordering::SeqCst);
        BRIDGE_HEARTBEAT_ARMED.store(false, Ordering::SeqCst);
        HEARTBEAT_TIMEOUT_MS.store(2000, Ordering::Relaxed);
        LAST_HOST_BEAT_MS.store(now_tick_ms().saturating_sub(10_000), Ordering::Relaxed);
        assert!(
            !heartbeat_timeout_expired(),
            "未托管普通泵（E8 未装且桥接心跳未武装）即便超时也不触发自卸"
        );

        note_host_beat(2000);
        assert!(!heartbeat_timeout_expired(), "刚收到桥接心跳不应超时");
        LAST_HOST_BEAT_MS.store(now_tick_ms().saturating_sub(10_000), Ordering::Relaxed);
        assert!(
            heartbeat_timeout_expired(),
            "本体增强值守（E8 未装但桥接心跳已武装）超时未续心跳也必须自卸"
        );

        BRIDGE_HEARTBEAT_ARMED.store(false, Ordering::SeqCst);
        INSTALLED.store(true, Ordering::SeqCst);
        assert!(
            heartbeat_timeout_expired(),
            "E8 已安装且超过阈值未续心跳必须超时"
        );
        note_host_beat(2000);
        assert!(!heartbeat_timeout_expired(), "刚收到宿主心跳不应超时");
        HEARTBEAT_TIMEOUT_MS.store(0, Ordering::Relaxed);
        LAST_HOST_BEAT_MS.store(now_tick_ms().saturating_sub(100_000), Ordering::Relaxed);
        assert!(
            !heartbeat_timeout_expired(),
            "heartbeat_timeout_ms=0 禁用心跳超时自卸"
        );

        INSTALLED.store(prev_inst, Ordering::SeqCst);
        BRIDGE_HEARTBEAT_ARMED.store(prev_arm, Ordering::SeqCst);
        note_host_beat(5000);
    }

    #[test]
    fn filter_length_limit_rejected() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let long_s = "a".repeat(FILTER_CAP + 1);
        assert!(set_filter_inner(&long_s).is_err());
        set_filter_inner("").unwrap();
    }

    #[test]
    fn unload_gate_requires_e8_bridge_grace_and_zero_inflight_even_if_not_installed() {
        assert!(
            !unload_gate_decision(false, true, true, 1, true),
            "installed=false 但仍有 1 个在途调用时必须拒绝卸载（防 INSTALLED 早返回 UAF 回归）"
        );
        assert!(!unload_gate_decision(true, true, false, 0, true));
        assert!(!unload_gate_decision(false, true, false, 0, true));
        assert!(!unload_gate_decision(false, false, true, 0, true));
        assert!(!unload_gate_decision(false, true, true, 0, false));
        assert!(unload_gate_decision(true, true, true, 0, true));
        assert!(unload_gate_decision(false, true, true, 0, true));
    }

    #[test]
    fn rel32_cacheline_safe_accepts_offset_59_60_and_rejects_61() {
        let line_base = 0x1_0000usize & !63usize;
        assert!(rel32_cacheline_safe(line_base + 59));
        assert!(rel32_cacheline_safe(line_base + 60));
        assert!(!rel32_cacheline_safe(line_base + 61));
        assert!(!rel32_cacheline_safe(line_base + 63));
        assert!(rel32_cacheline_safe(line_base + 64));
        // 线上 profile RVA 0x17aaf3a 的 call_site+1 偏移应为 59。
        let rva: usize = 0x17aaf3a;
        assert_eq!((rva + 1) & 63, 59);
        assert!(rel32_cacheline_safe(rva + 1));
    }

    #[test]
    fn patch_call_rel32_rewrites_only_rel32_bytes_on_virtualalloc_page() {
        use windows::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        let prev_unverified = E8_UNVERIFIED.load(Ordering::SeqCst);
        unsafe {
            let page = VirtualAlloc(None, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!page.is_null(), "测试用 VirtualAlloc 分配一页内存失败");
            let base = page as usize;

            // 选 call_site 偏移 58 → call_site+1 偏移 59（与线上同类非 4 字节对齐布局）。
            let call_site = base + 58;
            let orig_rel32: i32 = 0x0102_0304;
            let new_rel32: i32 = 0x1122_3344;

            let mut orig_page = [0xAAu8; 0x1000];
            orig_page[58] = 0xE8;
            orig_page[59..63].copy_from_slice(&orig_rel32.to_le_bytes());
            std::ptr::copy_nonoverlapping(orig_page.as_ptr(), base as *mut u8, 0x1000);

            let r_new = patch_call_rel32(call_site, orig_rel32, new_rel32);
            assert!(r_new.is_ok(), "合成页写入新 rel32 失败: {r_new:?}");

            let mut expect_new = orig_page;
            expect_new[59..63].copy_from_slice(&new_rel32.to_le_bytes());
            let mut actual = [0u8; 0x1000];
            std::ptr::copy_nonoverlapping(base as *const u8, actual.as_mut_ptr(), 0x1000);
            assert_eq!(
                actual, expect_new,
                "仅 call_site+1..call_site+5 四字节可变，0xE8 与其它字节不变"
            );

            // 跨缓存行（call_site+1 偏移 61）必须拒绝且不写任何字节。
            let r_cross = patch_call_rel32(base + 60, orig_rel32, new_rel32);
            assert!(r_cross.is_err(), "跨 64B 缓存行的 rel32 必须拒绝写入");
            std::ptr::copy_nonoverlapping(base as *const u8, actual.as_mut_ptr(), 0x1000);
            assert_eq!(actual, expect_new, "拒绝跨缓存行后页面字节不得变化");

            let r_restore = patch_call_rel32(call_site, orig_rel32, orig_rel32);
            assert!(r_restore.is_ok(), "还原原 rel32 失败: {r_restore:?}");
            std::ptr::copy_nonoverlapping(base as *const u8, actual.as_mut_ptr(), 0x1000);
            assert_eq!(actual, orig_page, "还原后整页字节必须与初始完全一致");

            let _ = VirtualFree(page, 0, MEM_RELEASE);
        }
        E8_UNVERIFIED.store(prev_unverified, Ordering::SeqCst);
    }

    #[test]
    fn bridge_code_uses_aligned_rip_indirect_jump_and_atomic_update() {
        use windows::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        unsafe {
            let page = VirtualAlloc(None, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!page.is_null());
            let base = page as usize;
            let t1: usize = 0x0000_7FF6_1234_5678;
            let t2: usize = 0x0000_7FF6_8765_4321;

            write_bridge_code(base, t1).unwrap();
            assert!(bridge_points_to(base, t1));
            assert!(!bridge_points_to(base, t2));

            write_bridge_code(base, t2).unwrap();
            assert!(bridge_points_to(base, t2));
            assert!(!bridge_points_to(base, t1));

            let _ = VirtualFree(page, 0, MEM_RELEASE);
        }
    }
}
