//! 在微信进程里发现 SQLite 句柄。
//!
//! 这是**唯一需要 unsafe 且直接读写别的进程内存**的模块。
//! 每个内存访问都必须包在保护里，否则读到一个刚被释放的页面就崩微信。

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

use crate::error::{Result, WxError};
use crate::profile::Profile;

/// 一个真实的 SQLite 句柄。
#[derive(Debug, Clone)]
pub struct DbHandle {
    /// 句柄地址（在微信进程内存里）
    pub ptr: usize,
    /// 库文件路径（从 PRAGMA database_list 拿到）
    pub path: String,
}

impl DbHandle {
    /// 库文件的基名（如 `message_3.db`）。
    pub fn basename(&self) -> &str {
        self.path.rsplit(['\\', '/']).next().unwrap_or(&self.path)
    }
}

/// 一次发现的结果。
#[derive(Debug, Default)]
pub struct Discovery {
    /// 扫过的内存区域数
    pub regions_scanned: usize,
    /// 候选地址数（值等于 vfs 指针的）
    pub candidates: usize,
    /// 通过三重验证的真句柄
    pub dbs: Vec<DbHandle>,
}

impl Discovery {
    pub fn by_basename(&self, name: &str) -> Option<&DbHandle> {
        self.dbs.iter().find(|d| d.basename() == name)
    }

    /// 找所有 `message_*.db`。
    pub fn message_dbs(&self) -> Vec<&DbHandle> {
        self.dbs
            .iter()
            .filter(|d| {
                let b = d.basename();
                b.starts_with("message_") && b.ends_with(".db")
            })
            .collect()
    }

    pub fn contact_db(&self) -> Option<&DbHandle> {
        self.by_basename("contact.db")
    }

    pub fn session_db(&self) -> Option<&DbHandle> {
        self.by_basename("session.db")
    }
}

// ---- sqlite3 API 索引（由 profile.sqlite.slots 驱动，默认对应 SQLite 3.27.2 标准布局）----

const SQLITE_OK: c_int = 0;
const SQLITE_MISUSE: c_int = 21;
const SQLITE_ROW: c_int = 100;
/// 内存扫描每次用 RPM 读取的块大小：64 KiB，整除 qword 宽度。
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const WORD_SIZE: usize = std::mem::size_of::<usize>();

/// 块内可完整容纳的 qword 字节数，保证任何候选偏移都满足 q + WORD_SIZE <= 块尾。
fn full_word_bytes(span: usize) -> usize {
    span & !(WORD_SIZE - 1)
}

/// 微信 sqlite3 API 表（从 Weixin.dll 静态读取，一份）。
#[derive(Debug, Clone, Copy)]
pub struct SqliteApi {
    pub errcode: usize,
    pub errmsg: usize,
    pub prepare: usize,
    pub step: usize,
    pub finalize: usize,
    pub blob: usize,
    pub bytes: usize,
    pub column_type: usize,
    pub column_double: usize,
    pub column_int64: usize,
    pub column_text: usize,
    pub column_name: usize,
    pub column_count: usize,
}

impl SqliteApi {
    /// 从 Weixin.dll 的 `sqlite3_api_routines` 表读函数指针（槽位取自 `profile.sqlite.slots`）。
    pub fn load(base: usize, profile: &Profile) -> Result<Self> {
        let table = base + profile.sqlite.api_table as usize;
        let s = &profile.sqlite.slots;
        let read = |idx: usize| -> usize {
            unsafe { std::ptr::read_volatile((table + idx * 8) as *const usize) }
        };
        let api = Self {
            errcode: read(s.errcode),
            errmsg: read(s.errmsg),
            prepare: read(s.prepare),
            step: read(s.step),
            finalize: read(s.finalize),
            blob: read(s.blob),
            bytes: read(s.bytes),
            column_type: read(s.column_type),
            column_double: read(s.column_double),
            column_int64: read(s.column_int64),
            column_text: read(s.column_text),
            column_name: read(s.column_name),
            column_count: read(s.column_count),
        };
        if api.errcode == 0
            || api.prepare == 0
            || api.step == 0
            || api.finalize == 0
            || api.blob == 0
            || api.bytes == 0
            || api.column_type == 0
            || api.column_count == 0
            || api.column_name == 0
        {
            return Err(WxError::Other(
                "sqlite3 API 表未完全初始化（微信可能还没打开数据库）".into(),
            ));
        }
        Ok(api)
    }

    pub fn vfs_ptr(&self, base: usize, profile: &Profile) -> usize {
        base + profile.sqlite.sqlite3_vfs as usize
    }
}

// ---- 函数指针类型 ----
type FnErrcode = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnErrmsg = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnPrepare = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type FnStep = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnFinalize = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnBlob = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_void;
type FnBytes = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnColumnType = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnColumnInt64 = unsafe extern "C" fn(*mut c_void, c_int) -> i64;
type FnColumnDouble = unsafe extern "C" fn(*mut c_void, c_int) -> f64;
type FnColumnCount = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnColumnName = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

impl SqliteApi {
    /// 读取最近一次 SQLite 错误码。
    ///
    /// # Safety
    /// `db` 必须是当前 SQLite 实例仍持有的有效连接，调用期间不得关闭它。
    pub unsafe fn call_errcode(&self, db: usize) -> c_int {
        let f: FnErrcode = std::mem::transmute(self.errcode);
        f(db as *mut c_void)
    }

    /// 取错误文本。**这是排查 ATTACH/写操作失败的关键。**
    ///
    /// 失败时返回空串（不 panic）。
    ///
    /// # Safety
    /// `db` 必须是有效连接，复制错误文本前不得并发修改连接的错误状态或关闭连接。
    pub unsafe fn call_errmsg(&self, db: usize) -> String {
        if self.errmsg == 0 {
            return String::new();
        }
        let f: FnErrmsg = std::mem::transmute(self.errmsg);
        let p = f(db as *mut c_void);
        if p.is_null() {
            return String::new();
        }
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }

    pub(crate) unsafe fn call_prepare(
        &self,
        db: usize,
        sql: &CStr,
        stmt: *mut *mut c_void,
    ) -> c_int {
        let f: FnPrepare = std::mem::transmute(self.prepare);
        f(
            db as *mut c_void,
            sql.as_ptr(),
            -1,
            stmt,
            std::ptr::null_mut(),
        )
    }

    pub(crate) unsafe fn call_step(&self, stmt: usize) -> c_int {
        let f: FnStep = std::mem::transmute(self.step);
        f(stmt as *mut c_void)
    }

    pub(crate) unsafe fn call_finalize(&self, stmt: usize) {
        let f: FnFinalize = std::mem::transmute(self.finalize);
        f(stmt as *mut c_void);
    }

    pub(crate) unsafe fn call_blob(&self, stmt: usize, col: c_int) -> *const c_void {
        let f: FnBlob = std::mem::transmute(self.blob);
        f(stmt as *mut c_void, col)
    }

    pub(crate) unsafe fn call_bytes(&self, stmt: usize, col: c_int) -> c_int {
        let f: FnBytes = std::mem::transmute(self.bytes);
        f(stmt as *mut c_void, col)
    }

    pub(crate) unsafe fn call_column_type(&self, stmt: usize, col: c_int) -> c_int {
        let f: FnColumnType = std::mem::transmute(self.column_type);
        f(stmt as *mut c_void, col)
    }

    pub(crate) unsafe fn call_column_int64(&self, stmt: usize, col: c_int) -> i64 {
        if self.column_int64 == 0 {
            return 0;
        }
        let f: FnColumnInt64 = std::mem::transmute(self.column_int64);
        f(stmt as *mut c_void, col)
    }

    /// 读 REAL/FLOAT 列。若表槽位为空返回 0.0（避免调用 0 地址）。
    pub(crate) unsafe fn call_column_double(&self, stmt: usize, col: c_int) -> f64 {
        if self.column_double == 0 {
            return 0.0;
        }
        let f: FnColumnDouble = std::mem::transmute(self.column_double);
        f(stmt as *mut c_void, col)
    }

    pub(crate) unsafe fn call_column_count(&self, stmt: usize) -> c_int {
        let f: FnColumnCount = std::mem::transmute(self.column_count);
        f(stmt as *mut c_void)
    }

    pub(crate) unsafe fn call_column_name(&self, stmt: usize, col: c_int) -> *const c_char {
        let f: FnColumnName = std::mem::transmute(self.column_name);
        f(stmt as *mut c_void, col)
    }
}

/// 取库文件路径（内部用）。
unsafe fn db_path(api: &SqliteApi, db: usize) -> Option<String> {
    let sql = CString::new("PRAGMA database_list").ok()?;
    let mut stmt: *mut c_void = std::ptr::null_mut();
    let stmt_ptr: *mut *mut c_void = &mut stmt;
    let mut out: Option<String> = None;
    let out_ptr: *mut Option<String> = &mut out;

    // stmt 与结果字符串槽放在内层 protect 之外：一旦 step/blob 读取 AV 被内层 SEH 截住，
    // 外层仍持有句柄与字符串所有权，能 finalize 并释放内存，不把游标或缓冲泄进微信。
    let res = crate::seh::protect(|| {
        let out_ref = unsafe { &mut *out_ptr };
        let rc = unsafe { api.call_prepare(db, &sql, stmt_ptr) };
        if rc != SQLITE_OK {
            return;
        }
        let s = unsafe { *stmt_ptr };
        if s.is_null() {
            return;
        }
        if unsafe { api.call_step(s as usize) } == SQLITE_ROW {
            let p = unsafe { api.call_blob(s as usize, 2) };
            let n = unsafe { api.call_bytes(s as usize, 2) };
            if !p.is_null() && n > 0 && n < 4096 {
                let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n as usize) };
                *out_ref = Some(String::from_utf8_lossy(bytes).into_owned());
            }
        }
    });

    // 外层唯一收尾点：best-effort finalize 恰好一次（含 prepare 后异常/Err 分支）。
    let h = std::mem::replace(&mut stmt, std::ptr::null_mut());
    if !h.is_null() {
        let s = h as usize;
        let _ = crate::seh::protect(|| unsafe { api.call_finalize(s) });
    }

    if res.is_ok() {
        out.filter(|s| !s.is_empty())
    } else {
        None
    }
}

/// 从内存缓冲读取 off 处的原生字节序 qword（纯切片复制，不做未对齐指针解引用）。
fn read_qword_from_buf(buf: &[u8], off: usize) -> Option<usize> {
    let raw = buf.get(off..off.checked_add(WORD_SIZE)?)?;
    let mut word = [0u8; WORD_SIZE];
    word.copy_from_slice(raw);
    Some(usize::from_ne_bytes(word))
}

/// 扫描当前进程内存，找出所有 SQLite 句柄。
///
/// **必须在微信进程内部执行**（即运行在 wxlink-payload 里）。
pub fn discover(api: &SqliteApi, vfs: usize, max_dbs: usize) -> Result<Discovery> {
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows::Win32::System::Memory::{
        VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut d = Discovery::default();
    let mut seen_paths: Vec<String> = Vec::new();
    // 循环外预分配一次 64 KiB 缓冲反复复用：用 ReadProcessMemory 读自身进程替代裸 read_volatile，
    // 消除 VirtualQuery 与读取之间微信其它线程释放/改权限页的 TOCTOU AV 窗口。
    let mut scan_buf = vec![0u8; SCAN_CHUNK_BYTES];
    let mut addr: usize = 0x10000;
    let max_addr = 0x0000_7FFF_FFFF_FFFFusize;

    let mut mbi = MEMORY_BASIC_INFORMATION::default();

    while addr < max_addr && d.dbs.len() < max_dbs {
        let got = unsafe {
            VirtualQuery(
                Some(addr as *const c_void),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 {
            break;
        }

        let base = mbi.BaseAddress as usize;
        let size = mbi.RegionSize;
        if size == 0 {
            break;
        }
        d.regions_scanned += 1;

        let prot = mbi.Protect.0 & 0xFF;
        let readable = mbi.State == MEM_COMMIT
            && (mbi.Protect.0 & PAGE_GUARD.0) == 0
            && prot != PAGE_NOACCESS.0
            && prot != PAGE_EXECUTE.0
            && prot != PAGE_EXECUTE_READ.0
            && prot != PAGE_EXECUTE_READWRITE.0
            && prot != PAGE_EXECUTE_WRITECOPY.0;

        if readable && (8..0x4000_0000).contains(&size) {
            let start = (base + 7) & !7usize;
            let end = base + size;
            let mut chunk_addr = start;
            while chunk_addr < end && d.dbs.len() < max_dbs {
                let span = (end - chunk_addr).min(SCAN_CHUNK_BYTES);
                let cur_chunk = chunk_addr;
                // 先推进块游标再读：后面任何 continue 都保证跳到下一个 64 KiB 块，绝不死循环。
                chunk_addr = chunk_addr.saturating_add(SCAN_CHUNK_BYTES);
                let full = full_word_bytes(span);
                if full < WORD_SIZE {
                    continue;
                }
                let mut got = 0usize;
                let ok = unsafe {
                    ReadProcessMemory(
                        GetCurrentProcess(),
                        cur_chunk as *const c_void,
                        scan_buf.as_mut_ptr() as *mut c_void,
                        full,
                        Some(&mut got),
                    )
                }
                .is_ok();
                if !ok || got != full {
                    // 页在本块中途被释放/去保护时 RPM 只返回失败或部分字节而不抛 SEH，整块跳过即可。
                    continue;
                }
                for off in (0..full).step_by(WORD_SIZE) {
                    if d.dbs.len() >= max_dbs {
                        break;
                    }
                    let Some(v) = read_qword_from_buf(&scan_buf, off) else {
                        break;
                    };
                    if v != vfs {
                        continue;
                    }
                    let q = cur_chunk + off;
                    d.candidates += 1;

                    // 候选地址本身做连接验证仍保留 SEH 单候选隔离（q 指向的对象可能是已释放的其它结构）。
                    if let Ok(Some(path)) = crate::seh::protect(|| unsafe {
                        let ec = api.call_errcode(q);
                        if ec != SQLITE_OK && ec != SQLITE_MISUSE {
                            return None;
                        }
                        db_path(api, q)
                    }) {
                        if !seen_paths.iter().any(|p| p == &path) {
                            seen_paths.push(path.clone());
                            d.dbs.push(DbHandle { ptr: q, path });
                        }
                    }
                }
            }
        }

        let Some(next) = base.checked_add(size) else {
            break;
        };
        addr = next;
    }

    if d.dbs.is_empty() {
        return Err(WxError::Database(format!(
            "没找到任何 SQLite 句柄（扫了 {} 个区域，{} 个候选）—— 微信可能还没登录或还没打开数据库",
            d.regions_scanned, d.candidates
        )));
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_extraction() {
        let h = DbHandle {
            ptr: 0,
            path: "C:\\Users\\x\\xwechat_files\\wxid_x_da91\\db_storage\\contact\\contact.db"
                .into(),
        };
        assert_eq!(h.basename(), "contact.db");
    }

    #[test]
    fn qword_buffer_scan_matches_volatile_stride_and_endianness() {
        assert_eq!(SCAN_CHUNK_BYTES % WORD_SIZE, 0);
        assert_eq!(full_word_bytes(0), 0);
        assert_eq!(full_word_bytes(WORD_SIZE - 1), 0);
        assert_eq!(full_word_bytes(WORD_SIZE), WORD_SIZE);
        assert_eq!(full_word_bytes(WORD_SIZE + 3), WORD_SIZE);
        assert_eq!(full_word_bytes(SCAN_CHUNK_BYTES), SCAN_CHUNK_BYTES);

        // 非 8 倍数偏移放一个干扰值，对齐偏移放目标 vfs：确认只按 8 字节原生字节序对齐步进命中。
        let vfs: usize = 0x1122_3344_5566_7788;
        let mut buf = vec![0u8; SCAN_CHUNK_BYTES];
        let expected_hits = [16usize, 24, 64 * 1024 - 8];
        for &off in &expected_hits {
            buf[off..off + WORD_SIZE].copy_from_slice(&vfs.to_ne_bytes());
        }
        // 在 20 偏移（非 8 对齐）也写同样的字节序列，若步进错成 4 或字节序错会误命中/漏命中。
        buf[44..44 + WORD_SIZE].copy_from_slice(&vfs.to_ne_bytes());

        let full = full_word_bytes(buf.len());
        let mut hits = Vec::new();
        for off in (0..full).step_by(WORD_SIZE) {
            if read_qword_from_buf(&buf, off) == Some(vfs) {
                hits.push(off);
            }
        }
        assert_eq!(hits, expected_hits);
        assert_eq!(read_qword_from_buf(&buf, buf.len()), None);
        assert_eq!(read_qword_from_buf(&buf, usize::MAX), None);
    }
}
