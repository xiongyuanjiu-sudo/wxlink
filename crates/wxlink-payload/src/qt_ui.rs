//! 微QT（Qt 5.15.14 Widgets + mmui）进程内只读检查与原生角标标记。
//!
//! # 机制（零 hook：只调用已有 Qt 函数，不改代码字节、不改虚表）
//!
//! - worker 线程调用 `QMetaObject::invokeMethod` 闭包底层入口（`qt.invoke_method_fn`），
//!   以 `Qt::BlockingQueuedConnection`（3）向 `qApp` 投递一个 24B `QSlotObjectBase`。
//!   Qt 在 GUI 线程执行 `_impl(call=1)`，返回后由 Qt 在 worker 线程执行 `_impl(call=0)` 释放 `slotObj`。
//! - **GUI 线程内独立 SEH**：worker 外层 SEH 只覆盖 worker 栈帧，包不住 GUI 线程执行段。
//!   因此 `_impl(call=1)` 内部调用 `wxlink_seh_run` 包住 `gui_entry`，把异常码写进 `GuiCtx.seh_code`。
//! - **零 panic 铁律（release `panic="abort"`）**：`gui_entry` 与 `apply`/`collect` 全链路只使用裸指针、
//!   有界 `while` 循环和 Qt C++ 函数指针；不使用 `Vec`/`String`/`Box`、不格式化、不加锁、不切片索引、不 `unwrap`。
//!   所有树匹配、字符串解码与角标策略计算都放在 worker 正常 Rust 线程完成。
//! - **标准 LoadLibrary 限定**：反射加载替换 `_tls_index` 后微信原生 GUI 线程无 payload 私有 TLS 块，
//!   入口统一拒绝在 `crate::reflective::is_reflective()` 下运行。
//! - **卸载无回调残留**：自定义 `QLabel` 虚表在 `Weixin.dll` 内，不连信号、不装 filter、不持 payload 函数指针；
//!   删除走 Qt 原生 `QDeferredDeleteEvent`（`operator new(0x20)` + ctor + `postEvent`）由 Qt 自然析构。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic,
    IsWindowVisible,
};
use wxlink_probe::profile::QtProfile;
use wxlink_probe::{seh, Result, WxError};

const CLS_CAP: usize = 64;
const OBJNAME_CAP: usize = 96;
const TITLE_CAP_U16: usize = 96;
const TEXT_CAP_U16: usize = 192;
const MAX_CMDS: usize = 96;

const MODE_INSPECT: u32 = 0;
const MODE_APPLY: u32 = 3;
const MODE_APPLY_ENHANCE: u32 = 4;

const CMD_DELETE: u32 = 0;
const CMD_CREATE: u32 = 1;
const CMD_UPDATE: u32 = 2;

// objectName 前缀不带品牌明文；内嵌固定高熵段保证特异度，避免误匹配微信自身 QLabel。
const BADGE_OBJ_PREFIX: &str = "lbl_aux_item_b7f3a_";
const ENHANCE_OBJ_PREFIX: &str = "lbl_aux_item_c9e2d_";
const ENHANCE_TAG_STYLE: &str = "QLabel { background-color: rgba(32, 38, 48, 182); color: #f4f6fa; border-radius: 4px; padding: 0px 5px; font-size: 10px; }";
const MAX_ENHANCE_CMDS: usize = 192;
const TRAVERSAL_WORK_CAP: usize = 32768;
const TRAVERSAL_SET_CAP: usize = 65536; // 2^16，最大节点预算下负载因子不超过 50%
const DEFAULT_BADGE_TEXT: &str = "已防撤回";
const DEFAULT_BADGE_STYLE: &str =
    "QLabel { background-color: rgba(255, 206, 60, 225); color: #2b2500; border-radius: 6px; padding: 0px 5px; font-size: 11px; font-weight: bold; }";

extern "C" {
    fn wxlink_seh_run(cb: extern "C" fn(*mut c_void), ctx: *mut c_void) -> u32;
}

static OPERATOR_DELETE_ADDR: AtomicUsize = AtomicUsize::new(0);
static LAST_QT: std::sync::Mutex<Option<QtProfile>> = std::sync::Mutex::new(None);
/// 泵线程记录已下发到各 QLabel 地址的最后文本（GUI 闭包绝不触碰此锁）。
/// 宿主目前每拍全量下发 spec 且没有文本 diff，跳过 CMD_UPDATE 前必须用本缓存确认文本也未变。
static LAST_ENHANCE_TEXTS: std::sync::Mutex<Option<HashMap<u64, (String, String)>>> =
    std::sync::Mutex::new(None);

type OpNewFn = unsafe extern "system" fn(usize) -> *mut c_void;
type OpDeleteFn = unsafe extern "system" fn(*mut c_void);
type InvokeFnFn = unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut c_void) -> u8;
type MetaObjectFn = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
type SmcFn = unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void);
type QArrayDataAllocFn = unsafe extern "system" fn(i32, i32, usize, u32) -> *mut c_void;
type QStringDeallocFn = unsafe extern "system" fn(*mut c_void, i32, i32);
type VecDeallocFn = unsafe extern "system" fn(*mut c_void);
type QSetObjNameFn = unsafe extern "system" fn(*mut c_void, *const u64);
type QLabelCtorFn = unsafe extern "system" fn(*mut c_void, *mut c_void, u32);
type QLabelSetTextFn = unsafe extern "system" fn(*mut c_void, *const u64);
type QSetGeometryFn = unsafe extern "system" fn(*mut c_void, *const i32);
type QSetVisibleFn = unsafe extern "system" fn(*mut c_void, bool);
type DeferredCtorFn = unsafe extern "system" fn(*mut c_void);
type PostEventFn = unsafe extern "system" fn(*mut c_void, *mut c_void, i32);
type EnumWidgetsFn = unsafe extern "system" fn(*mut u64) -> usize;

/// 已解析为进程内绝对地址的 Qt 函数表 + 直接整数参数（只在 `cb` 内使用，避免混淆 RVA 与 VA）。
#[repr(C)]
#[derive(Clone, Copy)]
struct ResolvedQt {
    operator_new: usize,
    operator_delete: usize,
    qlabel_ctor: usize,
    qarray_data_alloc: usize,
    qstring_dealloc: usize,
    vec_dealloc: usize,
    qwidget_smc: usize,
    qobject_smc: usize,
    qlabel_set_text: usize,
    qobject_set_object_name: usize,
    qwidget_set_geometry: usize,
    qwidget_set_visible: usize,
    xtextview_smc: usize,
    deferred_event_ctor: usize,
    post_event: usize,
    null_qstr_d: u64,
    qwidget_prop_geometry: i32,
    qwidget_prop_window_title: i32,
    qwidget_prop_visible: i32,
    qwidget_prop_style_sheet: i32,
    parent_dptr_offset: usize,
    widgets_enum_a: usize,
}

/// 从已加载模块 PE 头动态解析 `.text` 与 `.rdata`（及整镜像）RVA 区间，避免硬编码单版本偏移导致微信小版本升级失效。
/// 若 `base` 不是可读 PE 镜像（如单元测试中的合成基址），返回 `None` 供调用方回退到默认区间。
struct PeBounds {
    text_lo: u64,
    text_hi: u64,
    rdata_lo: u64,
    rdata_hi: u64,
    image_size: u64,
}

fn read_pe_bounds(base: usize) -> Option<PeBounds> {
    let dos0 = seh::safe_read(base)?;
    if (dos0 & 0xFFFF) != 0x5A4D {
        return None;
    }
    let e_lfanew = (seh::safe_read(base.checked_add(0x3C)?)? & 0xFFFF_FFFF) as usize;
    if !(0x40..=0x2000).contains(&e_lfanew) {
        return None;
    }
    let nt = base.checked_add(e_lfanew)?;
    let nt0 = seh::safe_read(nt)?;
    if (nt0 & 0xFFFF_FFFF) != 0x0000_4550 {
        return None;
    }
    let num_sections = ((nt0 >> 48) & 0xFFFF) as usize;
    if num_sections == 0 || num_sections > 64 {
        return None;
    }
    let fh_tail = seh::safe_read(nt.checked_add(16)?)?;
    let opt_size = ((fh_tail >> 32) & 0xFFFF) as usize;
    if !(0x70..=0x1000).contains(&opt_size) {
        return None;
    }
    let opt = nt.checked_add(24)?;
    let size_of_image = (seh::safe_read(opt.checked_add(56)?)? & 0xFFFF_FFFF) as u64;
    if size_of_image < 0x2000 {
        return None;
    }
    let sec_table = opt.checked_add(opt_size)?;
    let mut text_range: Option<(u64, u64)> = None;
    let mut rdata_range: Option<(u64, u64)> = None;
    for i in 0..num_sections {
        let sh = sec_table.checked_add(i * 40)?;
        let name_u64 = seh::safe_read(sh)?;
        let name_bytes = name_u64.to_le_bytes();
        let vs_va = seh::safe_read(sh.checked_add(8)?)?;
        let vsize = vs_va & 0xFFFF_FFFF;
        let va = (vs_va >> 32) & 0xFFFF_FFFF;
        if vsize == 0 || va == 0 {
            continue;
        }
        let end = va.saturating_add(vsize).min(size_of_image);
        if &name_bytes[..5] == b".text" && name_bytes[5] == 0 {
            text_range = Some((va, end));
        } else if &name_bytes[..6] == b".rdata" && name_bytes[6] == 0 {
            rdata_range = Some((va, end));
        }
    }
    let (text_lo, text_hi) = text_range?;
    let (rdata_lo, rdata_hi) = rdata_range.unwrap_or((text_hi, size_of_image));
    Some(PeBounds {
        text_lo,
        text_hi,
        rdata_lo,
        rdata_hi,
        image_size: size_of_image,
    })
}

fn effective_pe_bounds(base: usize) -> PeBounds {
    read_pe_bounds(base).unwrap_or(PeBounds {
        text_lo: 0x1000,
        text_hi: 0x7bf5000,
        rdata_lo: 0x7bf5000,
        rdata_hi: 0xba8f000,
        image_size: 0x1000_0000,
    })
}

impl ResolvedQt {
    fn build(base: usize, q: &QtProfile) -> Result<Self> {
        q.validate_fields()?;
        // 确认所有函数 RVA 落在真实 PE `.text` 区间（防御手滑写成 VA 或越界值，兼容后续微信版本升级）
        let bounds = effective_pe_bounds(base);
        let fns = [
            q.invoke_method_fn,
            q.operator_new,
            q.operator_delete,
            q.qstring_from_utf8,
            q.qstring_dealloc,
            q.vec_dealloc,
            q.qwidget_smc,
            q.qobject_smc,
            q.widgets_enum_a,
            q.widgets_enum_b,
            q.qlabel_ctor,
            q.qlabel_set_text,
            q.qobject_set_object_name,
            q.qwidget_set_geometry,
            q.qwidget_set_visible,
            q.xtextview_smc,
            q.deferred_event_ctor,
            q.post_event,
        ];
        for rva in fns {
            if !(bounds.text_lo..bounds.text_hi).contains(&rva) {
                return Err(WxError::Other(format!(
                    "profile [qt] 函数 RVA 0x{:X} 不在预期 .text 区间 [0x{:X}, 0x{:X})",
                    rva, bounds.text_lo, bounds.text_hi
                )));
            }
        }
        if q.qarray_null_header < bounds.text_hi || q.qarray_null_header >= bounds.image_size {
            return Err(WxError::Other(
                "profile [qt].qarray_null_header 不在 .rdata/.data 区间".to_string(),
            ));
        }
        if q.qarray_data_alloc != 0
            && !(bounds.text_lo..bounds.text_hi).contains(&q.qarray_data_alloc)
        {
            return Err(WxError::Other(
                "profile [qt].qarray_data_alloc 不在 .text 区间".to_string(),
            ));
        }
        Ok(Self {
            operator_new: base + q.operator_new as usize,
            operator_delete: base + q.operator_delete as usize,
            qlabel_ctor: base + q.qlabel_ctor as usize,
            qarray_data_alloc: base + q.qarray_data_alloc as usize,
            qstring_dealloc: base + q.qstring_dealloc as usize,
            vec_dealloc: base + q.vec_dealloc as usize,
            qwidget_smc: base + q.qwidget_smc as usize,
            qobject_smc: base + q.qobject_smc as usize,
            qlabel_set_text: base + q.qlabel_set_text as usize,
            qobject_set_object_name: base + q.qobject_set_object_name as usize,
            qwidget_set_geometry: base + q.qwidget_set_geometry as usize,
            qwidget_set_visible: base + q.qwidget_set_visible as usize,
            xtextview_smc: base + q.xtextview_smc as usize,
            deferred_event_ctor: base + q.deferred_event_ctor as usize,
            post_event: base + q.post_event as usize,
            null_qstr_d: (base + q.qarray_null_header as usize) as u64,
            qwidget_prop_geometry: q.qwidget_prop_geometry as i32,
            qwidget_prop_window_title: q.qwidget_prop_window_title as i32,
            qwidget_prop_visible: q.qwidget_prop_visible as i32,
            qwidget_prop_style_sheet: q.qwidget_prop_style_sheet as i32,
            parent_dptr_offset: q.parent_dptr_offset as usize,
            widgets_enum_a: base + q.widgets_enum_a as usize,
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WidgetOut {
    self_ptr: u64,
    parent_ptr: u64,
    geo: [i32; 4],
    class_len: u32,
    objname_len: u32,
    title_len: u32,
    text_len: u32,
    flags: u32, // bit0=is_qwidget, bit1=is_xtextview, bit2=is_qlabel
    class_buf: [u8; CLS_CAP],
    objname_buf: [u16; 64],
    title_buf: [u16; TITLE_CAP_U16],
    text_buf: [u16; TEXT_CAP_U16],
}

impl WidgetOut {
    const fn zeroed() -> Self {
        Self {
            self_ptr: 0,
            parent_ptr: 0,
            geo: [0; 4],
            class_len: 0,
            objname_len: 0,
            title_len: 0,
            text_len: 0,
            flags: 0,
            class_buf: [0; CLS_CAP],
            objname_buf: [0; 64],
            title_buf: [0; TITLE_CAP_U16],
            text_buf: [0; TEXT_CAP_U16],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BadgeCmd {
    action: u32,
    _pad: u32,
    target_ptr: u64,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    objname_len: u32,
    text_len: u32,
    style_len: u32,
    _pad2: u32,
    objname_buf: [u8; OBJNAME_CAP],
    text_buf: [u8; 96],
    style_buf: [u8; 224],
}

impl BadgeCmd {
    const fn zeroed() -> Self {
        Self {
            action: 0,
            _pad: 0,
            target_ptr: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            objname_len: 0,
            text_len: 0,
            style_len: 0,
            _pad2: 0,
            objname_buf: [0; OBJNAME_CAP],
            text_buf: [0; 96],
            style_buf: [0; 224],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EnhanceCmd {
    action: u32,
    _pad: u32,
    /// DELETE/UPDATE 时为现有 QLabel 指针；CREATE 时为目标消息行 QWidget 指针。
    target_ptr: u64,
    /// UPDATE 时校验该 QLabel 的当前父控件必须等于此消息行指针（防指针复用贴错行）。
    parent_row_ptr: u64,
    expected_row_y: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    objname_len: u32,
    text_len: u32,
    style_len: u32,
    _pad2: u32,
    objname_buf: [u8; OBJNAME_CAP],
    text_buf: [u8; 256],
    style_buf: [u8; 256],
}

impl EnhanceCmd {
    const fn zeroed() -> Self {
        Self {
            action: 0,
            _pad: 0,
            target_ptr: 0,
            parent_row_ptr: 0,
            expected_row_y: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            objname_len: 0,
            text_len: 0,
            style_len: 0,
            _pad2: 0,
            objname_buf: [0; OBJNAME_CAP],
            text_buf: [0; 256],
            style_buf: [0; 256],
        }
    }
}

#[repr(C)]
struct GuiCtx {
    mode: u32,
    include_text: bool,
    objname_mode: u32, // 0=不读, 1=全读, 2=仅 QLabel 读
    include_title: bool,
    enum_addr: usize, // 顶层根枚举函数地址（widgets_enum_a）
    seh_code: u32,
    stage: u32,
    cur_ptr: u64,
    roots_count: usize,        // 种子顶层根数量
    items_ptr: *mut WidgetOut, // details 模式输出缓冲
    cap: usize,
    items_count: usize, // details 写出条数或 ptrs 写出个数
    ptrs_ptr: *mut u64, // 可选线性存活地址输出（当前 Apply 传 null；现场成员查询走 set_ptr）
    ptrs_cap: usize,
    work_ptr: *mut u64, // 遍历 LIFO 栈（worker 分配）
    work_cap: usize,
    set_ptr: *mut u64, // 开放寻址去重哈希表（2 的幂长度，worker 预清零）
    set_cap: usize,
    cmds_ptr: *const BadgeCmd,
    cmds_len: usize,
    enhance_cmds_ptr: *const EnhanceCmd,
    enhance_cmds_len: usize,
    updated: u32,
    created: u32,
    deleted: u32,
    skipped: u32,
    qapp: usize,
    qt: ResolvedQt,
}

// ═════════════════════ GUI 线程内执行：只准裸指针 + 有界 while + Qt FFI ═════════════════════

#[inline(always)]
unsafe fn r64(p: usize) -> u64 {
    std::ptr::read((p) as *const u64)
}

#[inline(always)]
unsafe fn ri32(p: usize) -> i32 {
    std::ptr::read((p) as *const i32)
}

#[inline(always)]
unsafe fn ri64(p: usize) -> i64 {
    std::ptr::read((p) as *const i64)
}

unsafe fn class_name_from_mo(mo: usize, dst: *mut u8, cap: usize) -> usize {
    if mo == 0 || dst.is_null() || cap == 0 {
        return 0;
    }
    let stringdata = r64(mo + 8) as usize;
    if stringdata == 0 {
        return 0;
    }
    let size = ri32(stringdata + 4);
    let off = ri64(stringdata + 16);
    if size <= 0 || !(0..=0x100000).contains(&off) {
        return 0;
    }
    let n = if (size as usize) > cap {
        cap
    } else {
        size as usize
    };
    let src = (stringdata as *const u8).offset(off as isize);
    let mut i = 0usize;
    while i < n {
        std::ptr::write(dst.add(i), std::ptr::read(src.add(i)));
        i += 1;
    }
    n
}

unsafe fn widget_class_name(widget: usize, dst: *mut u8, cap: usize) -> usize {
    if widget == 0 {
        return 0;
    }
    let vptr = r64(widget) as usize;
    if vptr == 0 {
        return 0;
    }
    let mo_fn = r64(vptr) as usize;
    if mo_fn == 0 {
        return 0;
    }
    let f: MetaObjectFn = std::mem::transmute(mo_fn);
    let mo = f(widget as *mut c_void) as usize;
    class_name_from_mo(mo, dst, cap)
}

type MetaCastFn = unsafe extern "system" fn(*mut c_void, *const u8) -> *mut c_void;

const CLASS_QWIDGET: &[u8] = b"QWidget\0";
const CLASS_XTEXTVIEW: &[u8] = b"mmui::XTextView\0";
const CLASS_QLABEL: &[u8] = b"QLabel\0";

/// qobject_cast 等价：调用对象自身虚表第 1 槽 qt_metacast，返回非 0 即保证是该类（或其子类）实例。
unsafe fn qt_metacast_ptr(obj: usize, clazz: &[u8]) -> usize {
    if obj == 0 {
        return 0;
    }
    let vptr = r64(obj) as usize;
    if vptr == 0 {
        return 0;
    }
    let fptr = r64(vptr.wrapping_add(8)) as usize;
    if fptr == 0 {
        return 0;
    }
    let f: MetaCastFn = std::mem::transmute(fptr);
    f(obj as *mut c_void, clazz.as_ptr()) as usize
}

unsafe fn read_qstring_u16(qstr_d: u64, dst: *mut u16, cap: usize) -> usize {
    if qstr_d == 0 || dst.is_null() {
        return 0;
    }
    let d = qstr_d as usize;
    let size = ri32(d + 4);
    let off = ri64(d + 16);
    if size <= 0 || !(0..=0x100000).contains(&off) {
        return 0;
    }
    let n = if (size as usize) > cap {
        cap
    } else {
        size as usize
    };
    let src = (d as *const u8).offset(off as isize) as *const u16;
    let mut i = 0usize;
    while i < n {
        std::ptr::write_unaligned(dst.add(i), std::ptr::read_unaligned(src.add(i)));
        i += 1;
    }
    n
}

/// 在 GUI 线程内直接通过 Qt 的 QArrayData::allocate 构造标准 UTF-16 QString（返回 QString.d）。
///
/// 不用之前误配的 0x52EA0（反汇编 punpcklbw 证实它是 fromLatin1 helper，会把 UTF-8 逐字节零扩展成乱码）。
/// 全程固定栈数组 + 有界 while，不做 Rust 堆分配、不 panic。
unsafe fn make_qstring_from_utf8(qt: &ResolvedQt, src: *const u8, src_len: usize) -> u64 {
    if qt.qarray_data_alloc == 0 || src.is_null() || src_len == 0 {
        return 0;
    }
    // 保证不在多字节 UTF-8 字符中间截断，避免尾部产生 U+FFFD。
    let mut n_in = if src_len > 180 { 180 } else { src_len };
    if src_len > 180 {
        while n_in > 0 && (std::ptr::read(src.add(n_in)) & 0xC0) == 0x80 {
            n_in -= 1;
        }
    }
    let mut u16s = [0u16; 192];
    let mut i = 0usize;
    let mut out_n = 0usize;
    while i < n_in && out_n + 2 < 192 {
        let b0 = std::ptr::read(src.add(i)) as u32;
        if b0 < 0x80 {
            if let Some(slot) = u16s.get_mut(out_n) {
                *slot = b0 as u16;
            }
            out_n += 1;
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 && i + 1 < n_in {
            let b1 = std::ptr::read(src.add(i + 1)) as u32;
            if (b1 & 0xC0) != 0x80 {
                if let Some(slot) = u16s.get_mut(out_n) {
                    *slot = 0xFFFD;
                }
                out_n += 1;
                i += 1;
                continue;
            }
            let cp = ((b0 & 0x1F) << 6) | (b1 & 0x3F);
            if let Some(slot) = u16s.get_mut(out_n) {
                *slot = if cp < 0x80 { 0xFFFD } else { cp as u16 };
            }
            out_n += 1;
            i += 2;
        } else if (b0 & 0xF0) == 0xE0 && i + 2 < n_in {
            let b1 = std::ptr::read(src.add(i + 1)) as u32;
            let b2 = std::ptr::read(src.add(i + 2)) as u32;
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 {
                if let Some(slot) = u16s.get_mut(out_n) {
                    *slot = 0xFFFD;
                }
                out_n += 1;
                i += 1;
                continue;
            }
            let cp = ((b0 & 0x0F) << 12) | ((b1 & 0x3F) << 6) | (b2 & 0x3F);
            if let Some(slot) = u16s.get_mut(out_n) {
                *slot = if cp < 0x800 || (0xD800..=0xDFFF).contains(&cp) {
                    0xFFFD
                } else {
                    cp as u16
                };
            }
            out_n += 1;
            i += 3;
        } else if (b0 & 0xF8) == 0xF0 && i + 3 < n_in {
            let b1 = std::ptr::read(src.add(i + 1)) as u32;
            let b2 = std::ptr::read(src.add(i + 2)) as u32;
            let b3 = std::ptr::read(src.add(i + 3)) as u32;
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80 {
                if let Some(slot) = u16s.get_mut(out_n) {
                    *slot = 0xFFFD;
                }
                out_n += 1;
                i += 1;
                continue;
            }
            let cp = ((b0 & 0x07) << 18) | ((b1 & 0x3F) << 12) | ((b2 & 0x3F) << 6) | (b3 & 0x3F);
            if !(0x10000..=0x10FFFF).contains(&cp) {
                if let Some(slot) = u16s.get_mut(out_n) {
                    *slot = 0xFFFD;
                }
                out_n += 1;
            } else {
                let v = cp - 0x10000;
                if let Some(slot) = u16s.get_mut(out_n) {
                    *slot = (0xD800 + (v >> 10)) as u16;
                }
                if let Some(slot2) = u16s.get_mut(out_n + 1) {
                    *slot2 = (0xDC00 + (v & 0x3FF)) as u16;
                }
                out_n += 2;
            }
            i += 4;
        } else {
            if let Some(slot) = u16s.get_mut(out_n) {
                *slot = 0xFFFD;
            }
            out_n += 1;
            i += 1;
        }
    }
    let cap = out_n.saturating_add(1);
    let alloc: QArrayDataAllocFn = std::mem::transmute(qt.qarray_data_alloc);
    let d = alloc(2, 8, cap, 0) as usize;
    if d == 0 {
        return 0;
    }
    std::ptr::write((d + 4) as *mut i32, out_n as i32);
    let off = ri64(d.wrapping_add(0x10));
    if !(16..=4096).contains(&off) {
        release_qstring(qt, d as u64);
        return 0;
    }
    let dst = d.wrapping_add(off as usize) as *mut u16;
    let mut k = 0usize;
    while k < out_n {
        let ch = u16s.get(k).copied().unwrap_or(0);
        std::ptr::write_unaligned(dst.add(k), ch);
        k += 1;
    }
    std::ptr::write_unaligned(dst.add(out_n), 0u16);
    d as u64
}

unsafe fn release_qstring(qt: &ResolvedQt, qstr_d: u64) {
    if qstr_d == 0 {
        return;
    }
    let refp = (qstr_d as usize) as *const std::sync::atomic::AtomicI32;
    let r = (*refp).load(Ordering::Relaxed);
    // Qt5 中 ref < 0 为静态常量，ref == 0 为不可共享/未持有对象；两者都不应 decrement 或 dealloc。
    if r <= 0 {
        return;
    }
    let prev = (*refp).fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        let f: QStringDeallocFn = std::mem::transmute(qt.qstring_dealloc);
        f(qstr_d as usize as *mut c_void, 2, 8);
    }
}

unsafe fn release_qvector(qt: &ResolvedQt, d: u64) {
    if d == 0 {
        return;
    }
    let refp = (d as usize) as *const std::sync::atomic::AtomicI32;
    let r = (*refp).load(Ordering::Relaxed);
    if r <= 0 {
        return;
    }
    let prev = (*refp).fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        let f: VecDeallocFn = std::mem::transmute(qt.vec_dealloc);
        f(d as usize as *mut c_void);
    }
}

unsafe fn read_prop_qstring(
    qt: &ResolvedQt,
    smc_addr: usize,
    obj: usize,
    prop_id: i32,
    dst: *mut u16,
    cap: usize,
) -> usize {
    let smc: SmcFn = std::mem::transmute(smc_addr);
    let mut qd: u64 = qt.null_qstr_d;
    let a0: *mut c_void = &mut qd as *mut u64 as *mut c_void;
    let argv = [a0];
    smc(
        obj as *mut c_void,
        1,
        prop_id,
        argv.as_ptr() as *mut *mut c_void,
    );
    let n = read_qstring_u16(qd, dst, cap);
    release_qstring(qt, qd);
    n
}

unsafe fn read_prop_geo(qt: &ResolvedQt, widget: usize, rect_ptr: *mut i32) {
    let smc: SmcFn = std::mem::transmute(qt.qwidget_smc);
    let a0: *mut c_void = rect_ptr as *mut c_void;
    let argv = [a0];
    smc(
        widget as *mut c_void,
        1,
        qt.qwidget_prop_geometry,
        argv.as_ptr() as *mut *mut c_void,
    );
}

unsafe fn read_prop_bool(qt: &ResolvedQt, obj: usize, prop_id: i32) -> bool {
    let smc: SmcFn = std::mem::transmute(qt.qwidget_smc);
    let mut val: [u8; 8] = [0; 8];
    let a0 = val.as_mut_ptr() as *mut c_void;
    let argv = [a0];
    smc(
        obj as *mut c_void,
        1,
        prop_id,
        argv.as_ptr() as *mut *mut c_void,
    );
    val[0] != 0
}

#[inline(always)]
fn hash_slot(val: u64, mask: usize) -> usize {
    ((val >> 4).wrapping_mul(11_400_714_819_323_198_485u64) as usize) & mask
}

/// 开放寻址线性探测插入核心：纯切片、零堆分配、零 panic。
/// 返回 true 仅表示本次新插入；已存在、表满或参数非法（非 2 的幂长度、0 哨兵值）返回 false。
/// 探测上限固定为 `table.len()`，即使表被填满也不会死循环或越界。
fn hash_table_insert(table: &mut [u64], val: u64) -> bool {
    if val == 0 || table.is_empty() || (table.len() & (table.len() - 1)) != 0 {
        return false;
    }
    let mask = table.len() - 1;
    let mut idx = hash_slot(val, mask);
    let mut probes = 0usize;
    while probes < table.len() {
        let Some(slot) = table.get_mut(idx) else {
            return false;
        };
        if *slot == 0 {
            *slot = val;
            return true;
        }
        if *slot == val {
            return false;
        }
        idx = (idx + 1) & mask;
        probes += 1;
    }
    false
}

/// 开放寻址线性探测成员查询核心：与 `hash_table_insert` 共用哈希、步进与 0 空槽哨兵。
fn hash_table_contains(table: &[u64], val: u64) -> bool {
    if val == 0 || table.is_empty() || (table.len() & (table.len() - 1)) != 0 {
        return false;
    }
    let mask = table.len() - 1;
    let mut idx = hash_slot(val, mask);
    let mut probes = 0usize;
    while probes < table.len() {
        let Some(&cur) = table.get(idx) else {
            return false;
        };
        if cur == 0 {
            return false;
        }
        if cur == val {
            return true;
        }
        idx = (idx + 1) & mask;
        probes += 1;
    }
    false
}

unsafe fn set_insert(set_ptr: *mut u64, set_cap: usize, val: u64) -> bool {
    if set_ptr.is_null() || set_cap == 0 || (set_cap & (set_cap - 1)) != 0 {
        return false;
    }
    // SAFETY: 调用方保证 set_ptr 指向长度 >= set_cap 的可写 u64 缓冲，且 set_cap 为非零 2 的幂；切片只在调用栈内临时使用，不分配。
    hash_table_insert(
        unsafe { std::slice::from_raw_parts_mut(set_ptr, set_cap) },
        val,
    )
}

/// SAFETY: `set_ptr` 非空时必须指向至少 `set_cap` 个可读 `u64` 元素，且 `set_cap` 为 2 的幂。
/// 只读查询，不在 GUI 线程分配内存或加锁。
unsafe fn set_contains(set_ptr: *mut u64, set_cap: usize, val: u64) -> bool {
    if set_ptr.is_null() || val == 0 || set_cap == 0 || (set_cap & (set_cap - 1)) != 0 {
        return false;
    }
    // SAFETY: 上方已校验非空与容量约束，指针有效性由 GUI 任务上下文（worker 持有的预分配 set 缓冲）保证。
    hash_table_contains(unsafe { std::slice::from_raw_parts(set_ptr, set_cap) }, val)
}

/// 以顶层根为种子沿 QObject children（d_ptr+0x18）遍历整棵 QWidget 树。
///
/// children 列表 Data 布局已由 `QObject` setParent 辅助函数（0x269D10）反汇编交叉验证：
/// begin 索引在 Data+8、end 索引在 Data+0xC、元素在 Data+0x10 + 索引*8（与 QVector 布局一致）。
/// fill_details=true 写 `ctx.items_ptr`（WidgetOut）；
/// fill_details=false 统计本次遍历节点数并填充 `ctx.set_ptr` 活动树开放寻址索引（供现场复核 O(1) 查询）。
/// `ctx.set_ptr` 由 worker 每趟预清零；GUI 闭包内只插入不扩容。
unsafe fn collect_all(ctx: &mut GuiCtx, fill_details: bool) -> usize {
    let qt = ctx.qt;
    ctx.items_count = 0;
    ctx.roots_count = 0;
    if ctx.work_ptr.is_null() || ctx.set_ptr.is_null() || ctx.work_cap == 0 || ctx.set_cap == 0 {
        return 0;
    }

    let f: EnumWidgetsFn = std::mem::transmute(ctx.enum_addr);
    let mut out_d: u64 = qt.null_qstr_d;
    let _ = f(&mut out_d as *mut u64);
    let d = out_d as usize;
    if d == 0 {
        return 0;
    }
    let begin = ri32(d + 8);
    let end = ri32(d + 12);
    if begin < 0 || end < begin || (end - begin) > 8192 {
        release_qvector(&qt, out_d);
        return 0;
    }
    let root_cnt = (end - begin) as usize;
    let base_elem = d
        .wrapping_add(0x10)
        .wrapping_add((begin as usize).wrapping_mul(8));

    let mut stack_len = 0usize;
    let mut k = 0usize;
    while k < root_cnt && stack_len < ctx.work_cap {
        let w = r64(base_elem.wrapping_add(k.wrapping_mul(8))) as usize;
        k += 1;
        if w != 0 && set_insert(ctx.set_ptr, ctx.set_cap, w as u64) {
            std::ptr::write(ctx.work_ptr.add(stack_len), w as u64);
            stack_len += 1;
        }
    }
    release_qvector(&qt, out_d);
    ctx.roots_count = root_cnt;

    let mut written = 0usize;
    let mut iterations = 0usize;
    while stack_len > 0 && iterations < ctx.set_cap {
        stack_len -= 1;
        let w = std::ptr::read(ctx.work_ptr.add(stack_len)) as usize;
        iterations += 1;
        if w == 0 {
            continue;
        }

        if fill_details {
            if ctx.items_ptr.is_null() || written >= ctx.cap {
                break;
            }
            ctx.stage = 10;
            ctx.cur_ptr = w as u64;
            let mut out = WidgetOut::zeroed();
            out.self_ptr = w as u64;

            let dp = r64(w.wrapping_add(8)) as usize;
            if dp != 0 {
                out.parent_ptr = r64(dp.wrapping_add(qt.parent_dptr_offset));
            }

            ctx.stage = 11;
            let mut cls = [0u8; CLS_CAP];
            let cn = widget_class_name(w, cls.as_mut_ptr(), CLS_CAP);
            out.class_len = cn as u32;
            std::ptr::copy_nonoverlapping(cls.as_ptr(), out.class_buf.as_mut_ptr(), CLS_CAP);

            ctx.stage = 12;
            let wp = qt_metacast_ptr(w, CLASS_QWIDGET);
            if wp != 0 {
                out.flags |= 1;
                let mut rect = [0i32; 4];
                read_prop_geo(&qt, wp, rect.as_mut_ptr());
                out.geo = rect;
                if qt.qwidget_prop_visible <= 0 || read_prop_bool(&qt, wp, qt.qwidget_prop_visible)
                {
                    out.flags |= 8;
                }
            }
            if qt_metacast_ptr(w, CLASS_XTEXTVIEW) != 0 {
                out.flags |= 2;
            }
            if qt_metacast_ptr(w, CLASS_QLABEL) != 0 {
                out.flags |= 4;
            }

            ctx.stage = 13;
            let is_label = (out.flags & 4) != 0;
            let want_obj = ctx.objname_mode == 1 || (ctx.objname_mode == 2 && is_label);
            if want_obj {
                out.objname_len =
                    read_prop_qstring(&qt, qt.qobject_smc, w, 0, out.objname_buf.as_mut_ptr(), 64)
                        as u32;
            }

            if ctx.include_title && wp != 0 {
                ctx.stage = 14;
                out.title_len = read_prop_qstring(
                    &qt,
                    qt.qwidget_smc,
                    wp,
                    qt.qwidget_prop_window_title,
                    out.title_buf.as_mut_ptr(),
                    TITLE_CAP_U16,
                ) as u32;
            }

            if ctx.include_text && (out.flags & 2) != 0 {
                ctx.stage = 15;
                out.text_len = read_prop_qstring(
                    &qt,
                    qt.xtextview_smc,
                    w,
                    0,
                    out.text_buf.as_mut_ptr(),
                    TEXT_CAP_U16,
                ) as u32;
            }

            ctx.stage = 16;
            std::ptr::write(ctx.items_ptr.add(written), out);
            written += 1;
        } else {
            // 沿用原 32768 节点遍历预算；成员复核统一查 set_ptr，不再依赖会被容量截断的线性 ptrs 数组。
            // ptrs_ptr 仅在调用方显式提供非空缓冲时兼容写出（写出下标始终 < ptrs_cap）。
            if written >= ctx.work_cap {
                break;
            }
            if !ctx.ptrs_ptr.is_null() && written < ctx.ptrs_cap {
                std::ptr::write(ctx.ptrs_ptr.add(written), w as u64);
            }
            written += 1;
        }

        // 沿 QObject::children 压入未访问子节点
        ctx.stage = 20;
        ctx.cur_ptr = w as u64;
        let dp = r64(w.wrapping_add(8)) as usize;
        if dp != 0 {
            let cd = r64(dp.wrapping_add(0x18)) as usize;
            if cd != 0 {
                let cb = ri32(cd + 8);
                let ce = ri32(cd + 12);
                if cb >= 0 && ce >= cb && (ce - cb) <= 4096 {
                    let ccnt = (ce - cb) as usize;
                    let cbase = cd
                        .wrapping_add(0x10)
                        .wrapping_add((cb as usize).wrapping_mul(8));
                    let mut ci = 0usize;
                    while ci < ccnt && stack_len < ctx.work_cap {
                        let child = r64(cbase.wrapping_add(ci.wrapping_mul(8))) as usize;
                        if child != 0 && set_insert(ctx.set_ptr, ctx.set_cap, child as u64) {
                            std::ptr::write(ctx.work_ptr.add(stack_len), child as u64);
                            stack_len += 1;
                        }
                        ci += 1;
                    }
                }
            }
        }
    }
    ctx.items_count = written;
    written
}

unsafe fn ptrs_contains(ctx: &GuiCtx, target: usize) -> bool {
    if target == 0 {
        return false;
    }
    // set_ptr 收集本次 GUI 同步遍历压栈的全部非空节点：包含原 ptrs_ptr 全部元素（无假阴性），
    // 额外只多「已压栈但预算耗尽未弹出」的当前活动树节点；同步闭包执行期间 Qt 对象树不会变动，
    // 这些地址同样是现场存活 QObject。live_qwidget_of_type 随后仍 qt_metacast 验类型，CMD_UPDATE 也验父行 QWidget。
    // SAFETY: ctx.set_ptr 指向 worker 为本趟任务预分配并清零的 set_cap 长度缓冲。
    unsafe { set_contains(ctx.set_ptr, ctx.set_cap, target as u64) }
}

unsafe fn live_qwidget_of_type(ctx: &GuiCtx, target: usize, clazz: &[u8]) -> bool {
    if !ptrs_contains(ctx, target) {
        return false;
    }
    qt_metacast_ptr(target, clazz) != 0
}

unsafe fn do_deferred_delete(qt: &ResolvedQt, obj: usize) {
    if obj == 0 {
        return;
    }
    let new_fn: OpNewFn = std::mem::transmute(qt.operator_new);
    let ctor: DeferredCtorFn = std::mem::transmute(qt.deferred_event_ctor);
    let post: PostEventFn = std::mem::transmute(qt.post_event);
    let ev = new_fn(0x20) as usize;
    if ev == 0 {
        return;
    }
    ctor(ev as *mut c_void);
    post(obj as *mut c_void, ev as *mut c_void, 0);
}

unsafe fn apply_badge_cmds(ctx: &mut GuiCtx) {
    let qt = ctx.qt;
    // 在 GUI 线程现场遍历当前控件树生成存活地址集合（避免两次 GUI 任务之间指针失效/复用）
    let _ = collect_all(ctx, false);
    if ctx.items_count == 0 {
        ctx.skipped = ctx.cmds_len as u32;
        return;
    }
    let new_fn: OpNewFn = std::mem::transmute(qt.operator_new);
    let label_ctor: QLabelCtorFn = std::mem::transmute(qt.qlabel_ctor);
    let label_text: QLabelSetTextFn = std::mem::transmute(qt.qlabel_set_text);
    let set_objname: QSetObjNameFn = std::mem::transmute(qt.qobject_set_object_name);
    let smc: SmcFn = std::mem::transmute(qt.qwidget_smc);
    let set_geo: QSetGeometryFn = std::mem::transmute(qt.qwidget_set_geometry);
    let set_vis: QSetVisibleFn = std::mem::transmute(qt.qwidget_set_visible);

    let n = if ctx.cmds_len > MAX_CMDS {
        MAX_CMDS
    } else {
        ctx.cmds_len
    };
    let mut i = 0usize;
    while i < n {
        let cmd = std::ptr::read(ctx.cmds_ptr.add(i));
        i += 1;
        let target = cmd.target_ptr as usize;

        if cmd.action == CMD_DELETE {
            if live_qwidget_of_type(ctx, target, CLASS_QLABEL) {
                do_deferred_delete(&qt, target);
                ctx.deleted += 1;
            } else {
                ctx.skipped += 1;
            }
        } else if cmd.action == CMD_CREATE {
            if !live_qwidget_of_type(ctx, target, CLASS_QWIDGET) {
                ctx.skipped += 1;
                continue;
            }
            let mem = new_fn(0x30) as usize;
            if mem == 0 {
                ctx.skipped += 1;
                continue;
            }
            label_ctor(mem as *mut c_void, target as *mut c_void, 0);

            if cmd.objname_len > 0 && (cmd.objname_len as usize) <= OBJNAME_CAP {
                let qd =
                    make_qstring_from_utf8(&qt, cmd.objname_buf.as_ptr(), cmd.objname_len as usize);
                if qd != 0 {
                    set_objname(mem as *mut c_void, &qd as *const u64);
                    release_qstring(&qt, qd);
                }
            }

            if cmd.text_len > 0 && (cmd.text_len as usize) <= 96 {
                let qd = make_qstring_from_utf8(&qt, cmd.text_buf.as_ptr(), cmd.text_len as usize);
                if qd != 0 {
                    label_text(mem as *mut c_void, &qd as *const u64);
                    release_qstring(&qt, qd);
                }
            }

            if cmd.style_len > 0 && (cmd.style_len as usize) <= 224 {
                let qd =
                    make_qstring_from_utf8(&qt, cmd.style_buf.as_ptr(), cmd.style_len as usize);
                if qd != 0 {
                    let a0: *mut c_void = &qd as *const u64 as *mut c_void;
                    let argv = [a0];
                    smc(
                        mem as *mut c_void,
                        2,
                        qt.qwidget_prop_style_sheet,
                        argv.as_ptr() as *mut *mut c_void,
                    );
                    release_qstring(&qt, qd);
                }
            }

            let w = if cmd.w < 1 { 1 } else { cmd.w };
            let h = if cmd.h < 1 { 1 } else { cmd.h };
            let rect: [i32; 4] = [
                cmd.x,
                cmd.y,
                cmd.x.saturating_add(w).saturating_sub(1),
                cmd.y.saturating_add(h).saturating_sub(1),
            ];
            set_geo(mem as *mut c_void, rect.as_ptr());
            set_vis(mem as *mut c_void, true);
            ctx.created += 1;
        } else {
            ctx.skipped += 1;
        }
    }
}

extern "C" fn gui_entry(ctx_ptr: *mut c_void) {
    if ctx_ptr.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(ctx_ptr as *mut GuiCtx) };
    if ctx.qapp == 0 {
        return;
    }
    if ctx.mode == MODE_INSPECT {
        unsafe { collect_all(ctx, true) };
    } else if ctx.mode == MODE_APPLY {
        unsafe { apply_badge_cmds(ctx) };
    } else if ctx.mode == MODE_APPLY_ENHANCE {
        unsafe { apply_enhance_cmds(ctx) };
    }
}

extern "system" fn ui_slot_impl(
    call: i32,
    slot_obj: *mut c_void,
    _obj: *mut c_void,
    _a4: *mut c_void,
    _a5: *mut c_void,
) {
    if slot_obj.is_null() {
        return;
    }
    if call == 0 {
        // 销毁分支：Qt 用完 slotObj 后调用，必须只释放 slotObj 自身（不碰 user_ctx 栈指针）。
        let addr = OPERATOR_DELETE_ADDR.load(Ordering::Relaxed);
        if addr != 0 {
            let f: OpDeleteFn = unsafe { std::mem::transmute(addr) };
            unsafe { f(slot_obj) };
        }
        return;
    }
    if call == 1 {
        let ctx_ptr =
            unsafe { std::ptr::read((slot_obj as *const u8).add(16) as *const *mut c_void) };
        if ctx_ptr.is_null() {
            return;
        }
        let code = unsafe { wxlink_seh_run(gui_entry, ctx_ptr) };
        unsafe { (*(ctx_ptr as *mut GuiCtx)).seh_code = code };
    }
}

// ═════════════════════ worker 线程正常 Rust：调度、校验、JSON、树匹配 ═════════════════════

fn wide_ascii_prefix_eq(buf: &[u16], prefix_ascii: &[u8]) -> bool {
    if buf.len() < prefix_ascii.len() {
        return false;
    }
    buf.iter()
        .take(prefix_ascii.len())
        .zip(prefix_ascii.iter())
        .all(|(&c, &p)| c == p as u16)
}

fn find_main_qt_hwnd() -> Option<HWND> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid: u32 = 0;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != std::process::id() {
                return BOOL(1);
            }
            let mut buf = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut buf);
            if n > 0 {
                let len = (n as usize).min(buf.len());
                if wide_ascii_prefix_eq(&buf[..len], b"Qt51514QWindow") {
                    // 原逻辑返回 found.first()：命中首个匹配窗口即停止枚举，结果不变且省去每窗口 String 与 Vec 分配。
                    let out = &mut *(lp.0 as *mut usize);
                    *out = hwnd.0 as usize;
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut found: usize = 0;
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut found as *mut usize as isize));
    }
    if found == 0 {
        None
    } else {
        Some(HWND(found as *mut c_void))
    }
}

fn check_gui_not_hung(known_hwnd: Option<HWND>) -> Result<()> {
    if let Some(hwnd) = known_hwnd.or_else(find_main_qt_hwnd) {
        let hung = unsafe { IsHungAppWindow(hwnd) }.as_bool();
        if hung {
            return Err(WxError::Other(
                "微信主窗口当前 IsHungAppWindow=true（GUI 线程无响应），拒绝投递 Qt 任务以防阻塞常驻泵"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

fn read_qapp_and_verify(base: usize, qt: &QtProfile) -> Result<usize> {
    let ptr_addr = base + qt.qcore_self_global as usize;
    let qapp = seh::safe_read(ptr_addr).unwrap_or(0) as usize;
    if qapp == 0 {
        return Err(WxError::Other(format!(
            "qApp 全局指针为空（[0x{:X}]）",
            ptr_addr
        )));
    }
    let vptr = seh::safe_read(qapp).unwrap_or(0);
    let expect_vt = (base + qt.qapp_vtable as usize) as u64;
    let extra_vt = (base + qt.qapp_extra_vtable as usize) as u64;
    let vt_in_rdata = {
        let bounds = effective_pe_bounds(base);
        let rdata_lo = (base as u64).saturating_add(bounds.rdata_lo);
        let rdata_hi = (base as u64).saturating_add(bounds.rdata_hi);
        vptr >= rdata_lo && vptr < rdata_hi
    };
    if !vt_in_rdata || (vptr != expect_vt && !(qt.qapp_extra_vtable != 0 && vptr == extra_vt)) {
        return Err(WxError::Other(format!(
            "qApp 虚表校验失败：实际 0x{:X}，预期基类 0x{:X} 或派生白名单 0x{:X} —— 拒绝调用 Qt 函数",
            vptr, expect_vt, extra_vt
        )));
    }
    Ok(qapp)
}

fn run_gui_task(
    base: usize,
    qt: &QtProfile,
    qapp: usize,
    build_ctx: impl FnOnce(ResolvedQt) -> GuiCtx,
) -> Result<GuiCtx> {
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "Qt UI 操作拒绝在反射加载模式下执行（GUI 线程 TLS 限制），请使用标准 LoadLibrary"
                .to_string(),
        ));
    }
    let resolved = ResolvedQt::build(base, qt)?;
    OPERATOR_DELETE_ADDR.store(resolved.operator_delete, Ordering::Relaxed);

    let mut ctx = build_ctx(resolved);
    ctx.qapp = qapp;

    // 使用 Qt 的 operator new 分配 24B slotObj（必须与 _impl(0) 中的 operator_delete 配对），
    // 并与 invokeMethod 一起包进 SEH，避免退出竞态或 qApp 半析构时把异常扩散进 Weixin.exe。
    let new_fn: OpNewFn = unsafe { std::mem::transmute(base + qt.operator_new as usize) };
    let slot = wxlink_probe::seh::protect(|| unsafe { new_fn(24) } as usize).map_err(|code| {
        WxError::Other(format!(
            "Qt operator_new(24) 触发 SEH 异常 0x{code:08X}（已拦截，未扩散）"
        ))
    })?;
    if slot == 0 {
        return Err(WxError::Other("Qt operator_new(24) 返回空指针".to_string()));
    }
    unsafe {
        std::ptr::write(slot as *mut u32, 1u32);
        std::ptr::write((slot + 4) as *mut u32, 0u32);
        std::ptr::write((slot + 8) as *mut usize, ui_slot_impl as *const () as usize);
        std::ptr::write(
            (slot + 16) as *mut *mut c_void,
            &mut ctx as *mut GuiCtx as *mut c_void,
        );
    }

    let invoke_fn: InvokeFnFn = unsafe { std::mem::transmute(base + qt.invoke_method_fn as usize) };
    // type = 3（Qt::BlockingQueuedConnection），r9 = retVal = 0；由 Qt 内部信号量同步等待执行完
    let ret = wxlink_probe::seh::protect(|| unsafe {
        invoke_fn(
            qapp as *mut c_void,
            slot as *mut c_void,
            3,
            std::ptr::null_mut(),
        )
    })
    .map_err(|code| {
        WxError::Other(format!(
            "QMetaObject::invokeMethod 触发 SEH 异常 0x{code:08X}（已拦截，未扩散）"
        ))
    })?;

    if ret == 0 {
        return Err(WxError::Other(
            "QMetaObject::invokeMethod(functor, BlockingQueued) 返回 false，任务未成功投递/执行"
                .to_string(),
        ));
    }
    if ctx.seh_code != 0 {
        return Err(WxError::Other(format!(
            "Qt GUI 闭包内触发 SEH 异常 0x{:08X}（已被 wxlink_seh_run 捕获，未扩散；stage={} cur_ptr=0x{:X} items_count={}）",
            ctx.seh_code, ctx.stage, ctx.cur_ptr, ctx.items_count
        )));
    }
    Ok(ctx)
}

fn u16_buf_to_string(buf: &[u16], len: usize) -> String {
    let n = if len > buf.len() { buf.len() } else { len };
    String::from_utf16_lossy(&buf[..n])
}

fn widget_class_str(w: &WidgetOut) -> String {
    let n = (w.class_len as usize).min(CLS_CAP);
    String::from_utf8_lossy(&w.class_buf[..n]).into_owned()
}

/// 泵线程循环内零分配类名比较（与 `widget_class_str(w) == s` 判定等价，但不为每个节点分配 String）。
fn class_eq(w: &WidgetOut, s: &str) -> bool {
    let n = (w.class_len as usize).min(w.class_buf.len());
    w.class_buf.get(..n).is_some_and(|b| b == s.as_bytes())
}

/// 零分配 `objectName` ASCII 前缀判断（按 `objname_len` 逐 u16 比对，防超长长度字段越界）。
fn objname_has_prefix(w: &WidgetOut, prefix_ascii: &str) -> bool {
    let n = (w.objname_len as usize).min(w.objname_buf.len());
    wide_ascii_prefix_eq(&w.objname_buf[..n], prefix_ascii.as_bytes())
}

fn widget_objname_str(w: &WidgetOut) -> String {
    u16_buf_to_string(&w.objname_buf, w.objname_len as usize)
}

fn widget_title_str(w: &WidgetOut) -> String {
    u16_buf_to_string(&w.title_buf, w.title_len as usize)
}

fn widget_text_str(w: &WidgetOut) -> String {
    u16_buf_to_string(&w.text_buf, w.text_len as usize)
}

#[derive(Clone, Copy)]
struct CollectOpts {
    include_text: bool,
    include_title: bool,
    objname_mode: u32,
}

/// worker 线程持有的树遍历栈与去重哈希表缓冲；一次同步内快照与 Apply 复用，避免反复申请/释放大页。
/// 只在泵线程分配；传入 GUI 闭包的只是裸指针与容量。
struct TraversalScratch {
    work: Vec<u64>,
    set: Vec<u64>,
}

impl TraversalScratch {
    fn new() -> Self {
        Self {
            work: vec![0u64; TRAVERSAL_WORK_CAP],
            set: vec![0u64; TRAVERSAL_SET_CAP],
        }
    }

    /// 每趟任务前清空开放寻址表（0 为空槽哨兵）。`work` 是 LIFO 栈只读本次刚写入的槽位，无需逐趟清零。
    fn reset_set(&mut self) {
        self.set.fill(0);
    }
}

/// 常驻泵复用的大块遍历与快照缓冲：避免每次 1Hz `query_chat_rows` / `sync_enhance` / `sync_badges`
/// 在微信进程内反复申请并释放 ~14.3 MiB 堆内存（Windows 堆对 >512 KiB 直走内核 VirtualAlloc/VirtualFree）。
/// 泵退出卸载前由 `release_pump_buffers()` 主动释放。
struct PumpBuffers {
    scratch: TraversalScratch,
    items: Vec<WidgetOut>,
}

static PUMP_BUFFERS: std::sync::Mutex<Option<PumpBuffers>> = std::sync::Mutex::new(None);

/// 泵退出或卸载前释放复用的大块遍历缓冲。
pub fn release_pump_buffers() {
    if let Ok(mut g) = PUMP_BUFFERS.lock() {
        *g = None;
    }
}

fn with_pump_buffers<T>(f: impl FnOnce(&mut TraversalScratch, &mut Vec<WidgetOut>) -> T) -> T {
    // 若外层已有借用（异常重入），退化为局部临时分配，不阻塞不死锁。
    if let Ok(mut guard) = PUMP_BUFFERS.try_lock() {
        let bufs = guard.get_or_insert_with(|| PumpBuffers {
            scratch: TraversalScratch::new(),
            items: Vec::new(),
        });
        f(&mut bufs.scratch, &mut bufs.items)
    } else {
        let mut scratch = TraversalScratch::new();
        let mut items = Vec::new();
        f(&mut scratch, &mut items)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_tree_into(
    base: usize,
    qt: &QtProfile,
    qapp: usize,
    limit: usize,
    opts: CollectOpts,
    known_hwnd: Option<HWND>,
    scratch: &mut TraversalScratch,
    items: &mut Vec<WidgetOut>,
) -> Result<(usize, usize)> {
    check_gui_not_hung(known_hwnd)?;
    let CollectOpts {
        include_text,
        include_title,
        objname_mode,
    } = opts;
    let items_cap = limit.clamp(64, 32768);
    // WidgetOut 是无 Drop 的 Copy POD；collect_all 成功路径严格先完整写入槽位再递增 items_count，
    // 任何 invoke/SEH 失败都会在 set_len 之前经 `?` 返回（此时 len 仍为 0），因此复用未初始化尾部容量安全。
    items.clear();
    if items.capacity() < items_cap {
        items.reserve(items_cap - items.len());
    }
    scratch.reset_set();
    let items_ptr = items.as_mut_ptr();
    let work_ptr = scratch.work.as_mut_ptr();
    let work_cap = scratch.work.len();
    let set_ptr = scratch.set.as_mut_ptr();
    let set_cap = scratch.set.len();
    let ctx = run_gui_task(base, qt, qapp, |rqt| GuiCtx {
        mode: MODE_INSPECT,
        include_text,
        objname_mode,
        include_title,
        enum_addr: rqt.widgets_enum_a,
        seh_code: 0,
        stage: 0,
        cur_ptr: 0,
        roots_count: 0,
        items_ptr,
        cap: items_cap,
        items_count: 0,
        ptrs_ptr: std::ptr::null_mut(),
        ptrs_cap: 0,
        work_ptr,
        work_cap,
        set_ptr,
        set_cap,
        cmds_ptr: std::ptr::null(),
        cmds_len: 0,
        enhance_cmds_ptr: std::ptr::null(),
        enhance_cmds_len: 0,
        updated: 0,
        created: 0,
        deleted: 0,
        skipped: 0,
        qapp: 0,
        qt: rqt,
    })?;
    let n = ctx.items_count.min(items_cap);
    // SAFETY: run_gui_task 已确认闭包正常完成且 SEH 码为 0；collect_all 仅在 `written < ctx.cap`（即 items_cap）时
    // 于 `items_ptr.add(written)` 完整 `ptr::write` 一个 WidgetOut 后立刻 `written += 1`，结束时 `ctx.items_count = written`，
    // 故 `0..n` 每个槽位均已完整初始化且 `n <= items.capacity()`，WidgetOut 无 Drop 不读未初始化尾部填充。
    unsafe { items.set_len(n) };
    let count = items.len();
    let roots = ctx.roots_count;
    Ok((count, roots))
}

pub fn inspect(
    base: usize,
    qt: &QtProfile,
    allow_unverified: bool,
    limit: usize,
    include_text: bool,
) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "Qt 只读检查拒绝在反射加载模式下执行，请使用标准 LoadLibrary".to_string(),
        ));
    }
    qt.validate_fields()?;
    if !qt.verified && !allow_unverified {
        return Err(WxError::Other(
            "profile [qt].verified=false 且未显式开启 allow_unverified（仅限只读探针允许）"
                .to_string(),
        ));
    }
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    let qapp = read_qapp_and_verify(base, qt)?;

    with_pump_buffers(|scratch, chosen| {
        let (returned, roots) = collect_tree_into(
            base,
            qt,
            qapp,
            limit,
            CollectOpts {
                include_text,
                include_title: true,
                objname_mode: 2,
            },
            None,
            scratch,
            chosen,
        )?;

        let mut items_json = Vec::with_capacity(chosen.len());
        for w in chosen.iter() {
            let cls = widget_class_str(w);
            let mut entry = json!({
                "ptr": format!("0x{:X}", w.self_ptr),
                "parent": format!("0x{:X}", w.parent_ptr),
                "class": cls,
                "flags": w.flags,
                "is_qwidget": (w.flags & 1) != 0,
                "object_name": widget_objname_str(w),
                "title": widget_title_str(w),
                "rect": [w.geo[0], w.geo[1], w.geo[2].saturating_sub(w.geo[0]).saturating_add(1).max(0), w.geo[3].saturating_sub(w.geo[1]).saturating_add(1).max(0)],
            });
            if include_text {
                if let Some(m) = entry.as_object_mut() {
                    m.insert("text".into(), Value::String(widget_text_str(w)));
                }
            }
            items_json.push(entry);
        }

        Ok(json!({
            "ok": true,
            "qapp": format!("0x{:X}", qapp),
            "top_level_roots": roots,
            "returned": returned,
            "roots_enum_rva": format!("0x{:X}", qt.widgets_enum_a),
            "items": items_json,
        }))
    })
}

fn has_ancestor_class(
    items: &[WidgetOut],
    by_ptr: &HashMap<u64, usize>,
    start_idx: usize,
    cls: &str,
) -> bool {
    let mut cur = items.get(start_idx).map(|w| w.parent_ptr).unwrap_or(0);
    let mut hops = 0usize;
    while cur != 0 && hops < 30 {
        hops += 1;
        let Some(&pidx) = by_ptr.get(&cur) else {
            return false;
        };
        let Some(pw) = items.get(pidx) else {
            return false;
        };
        if class_eq(pw, cls) {
            return true;
        }
        cur = pw.parent_ptr;
    }
    false
}

/// 沿 parent 链把节点相对消息行（viewport 直接子行）累加局部坐标偏移。
fn offset_relative_to_row(
    items: &[WidgetOut],
    by_ptr: &HashMap<u64, usize>,
    from_idx: usize,
    row_idx: usize,
) -> Option<(i32, i32)> {
    let mut cur = from_idx;
    let mut dx = 0i32;
    let mut dy = 0i32;
    let mut hops = 0usize;
    while cur != row_idx && hops < 30 {
        hops += 1;
        let w = items.get(cur)?;
        dx = dx.saturating_add(w.geo[0]);
        dy = dy.saturating_add(w.geo[1]);
        cur = *by_ptr.get(&w.parent_ptr)?;
    }
    if cur == row_idx {
        Some((dx, dy))
    } else {
        None
    }
}

fn bw_sane(bdx: i32, row_w: i32) -> bool {
    bdx > -20 && bdx < row_w
}

/// 定位锚点 XTextView 所在的当前可见消息行（RecyclerListView 视口直接子节点），
/// 并计算该行内气泡框（ChatBubbleFrame）的偏移与尺寸。
/// 返回 `(row_idx, bubble_dx, bubble_dy, bubble_w, bubble_h)`。
fn message_row_and_bubble(
    items: &[WidgetOut],
    by_ptr: &HashMap<u64, usize>,
    widx: usize,
) -> Option<(usize, i32, i32, i32, i32)> {
    if !has_ancestor_class(items, by_ptr, widx, "mmui::MessageView")
        || !has_ancestor_class(items, by_ptr, widx, "mmui::RecyclerListView")
    {
        return None;
    }
    let mut chain: Vec<usize> = Vec::with_capacity(24);
    let mut cur_ptr = items.get(widx)?.self_ptr;
    let mut hops = 0usize;
    while cur_ptr != 0 && hops < 30 {
        hops += 1;
        let idx = *by_ptr.get(&cur_ptr)?;
        chain.push(idx);
        cur_ptr = items.get(idx)?.parent_ptr;
    }
    let rec_pos = chain
        .iter()
        .position(|&i| class_eq(&items[i], "mmui::RecyclerListView"))?;
    if rec_pos < 2 {
        return None;
    }
    let vp_idx = chain[rec_pos - 1];
    let row_idx = chain[rec_pos - 2];
    let vp = items.get(vp_idx)?;
    let row = items.get(row_idx)?;
    if (row.flags & 1) == 0 || (row.flags & 8) == 0 {
        return None;
    }
    let vp_w = vp.geo[2].saturating_sub(vp.geo[0]).saturating_add(1);
    let vp_h = vp.geo[3].saturating_sub(vp.geo[1]).saturating_add(1);
    let row_w = row.geo[2].saturating_sub(row.geo[0]).saturating_add(1);
    let row_y1 = row.geo[1];
    let row_y2 = row.geo[3];
    if vp_w < 400 || vp_h < 250 || row_w < 400 {
        return None;
    }
    if row_y2 < 0 || row_y1 > vp_h {
        return None;
    }
    for &anc_idx in chain.iter() {
        let aw = items.get(anc_idx)?;
        if (aw.flags & 1) != 0 && (aw.flags & 8) == 0 {
            return None;
        }
    }

    let mut frame_idx: Option<usize> = None;
    for &idx in chain.iter() {
        if idx == row_idx {
            break;
        }
        if class_eq(&items[idx], "mmui::ChatBubbleFrame") {
            frame_idx = Some(idx);
            break;
        }
    }
    if let Some(fidx) = frame_idx {
        let (bdx, bdy) = offset_relative_to_row(items, by_ptr, fidx, row_idx)?;
        let fw = items[fidx].geo[2]
            .saturating_sub(items[fidx].geo[0])
            .saturating_add(1);
        let fh = items[fidx].geo[3]
            .saturating_sub(items[fidx].geo[1])
            .saturating_add(1);
        if fw >= 12 && bw_sane(bdx, row_w) {
            return Some((row_idx, bdx, bdy, fw, fh));
        }
    }
    Some((row_idx, 64, 8, 120, 36))
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect()
}

pub fn sync_badges(
    base: usize,
    qt: &QtProfile,
    specs: &[wxlink_probe::payload_ipc::QtBadgeSpec],
) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "Qt 角标同步拒绝在反射加载模式下执行".to_string(),
        ));
    }
    qt.ensure_verified()?;
    if let Ok(mut g) = LAST_QT.lock() {
        *g = Some(qt.clone());
    }
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    let qapp = read_qapp_and_verify(base, qt)?;
    with_pump_buffers(|scratch, items| {
        // 快照整棵控件树（包含 XTextView.Text 与 QLabel objectName）用于 worker 侧树分组与锚点匹配
        let _ = collect_tree_into(
            base,
            qt,
            qapp,
            16384,
            CollectOpts {
                include_text: true,
                include_title: false,
                objname_mode: 2,
            },
            None,
            scratch,
            items,
        )?;
        sync_badges_with_items(base, qt, qapp, items, scratch, specs)
    })
}

/// 在已采集的 `items` 快照上计算并下发防撤回角标差异（泵线程执行）。
/// `include_text=false` 采集的快照仅匹配不到锚点，但仍能凭 `flags` 与 `objectName` 找全并清理已有角标。
fn sync_badges_with_items(
    base: usize,
    qt: &QtProfile,
    qapp: usize,
    items: &[WidgetOut],
    scratch: &mut TraversalScratch,
    specs: &[wxlink_probe::payload_ipc::QtBadgeSpec],
) -> Result<Value> {
    let snap_count = items.len();
    let mut by_ptr: HashMap<u64, usize> = HashMap::with_capacity(items.len());
    for (idx, w) in items.iter().enumerate() {
        by_ptr.insert(w.self_ptr, idx);
    }

    // 把每个 spec 映射到唯一可见消息行（限定 MessageView 消息列表，排除左侧会话列表预览）
    // (row_idx, sidx, bubble_dx, bubble_dy, bubble_w)
    let mut matched_item_to_spec: Vec<(usize, usize, i32, i32, i32)> = Vec::new();
    let mut matched_debug: Vec<Value> = Vec::new();
    let mut used_items: HashSet<usize> = HashSet::new();
    let spec_cap = specs.len().min(20);
    for (sidx, spec) in specs.iter().take(spec_cap).enumerate() {
        let anchor = spec.match_text.trim();
        if anchor.is_empty() {
            continue;
        }
        let anchor_short: String = anchor.chars().take(80).collect();
        for (widx, w) in items.iter().enumerate() {
            if used_items.contains(&widx) {
                continue;
            }
            if (w.flags & 2) == 0 {
                continue;
            }
            let t = widget_text_str(w);
            if t.trim().is_empty() {
                continue;
            }
            let hit = if spec.exact_match {
                t.trim() == anchor
            } else {
                t.contains(&anchor_short)
            };
            if !hit {
                continue;
            }
            if let Some((row_idx, bdx, bdy, bwf, _bhf)) =
                message_row_and_bubble(items, &by_ptr, widx)
            {
                if used_items.contains(&row_idx) {
                    continue;
                }
                used_items.insert(row_idx);
                used_items.insert(widx);
                matched_debug.push(json!({
                    "row_ptr": format!("0x{:X}", items[row_idx].self_ptr),
                    "row_class": widget_class_str(&items[row_idx]),
                    "bubble_offset": [bdx, bdy],
                    "bubble_size": bwf,
                    "text_preview": t.chars().take(30).collect::<String>(),
                }));
                matched_item_to_spec.push((row_idx, sidx, bdx, bdy, bwf));
                break;
            }
        }
    }

    // 计算每个角标的期望位置：贴在气泡外侧（左气泡放右侧、右气泡放左侧），不遮挡气泡文字
    struct Desired {
        item_ptr: u64,
        objname: String,
        text: String,
        w: i32,
        h: i32,
        x: i32,
        y: i32,
    }
    let mut desired_by_id: HashMap<String, (usize, Desired)> = HashMap::new();
    for (item_idx, sidx, bdx, bdy, bwf) in matched_item_to_spec.iter() {
        let spec = &specs[*sidx];
        let Some(iw) = items.get(*item_idx) else {
            continue;
        };
        let item_w = iw.geo[2]
            .saturating_sub(iw.geo[0])
            .saturating_add(1)
            .max(80);
        let text = if spec.badge_text.trim().is_empty() {
            DEFAULT_BADGE_TEXT.to_string()
        } else {
            spec.badge_text.clone()
        };
        let char_cnt = text.chars().count().max(1) as i32;
        let bw = (char_cnt * 13 + 22).clamp(72, 200);
        let bh = 22i32;
        let is_left_bubble = bdx.saturating_add(bwf / 2).saturating_mul(2) < item_w;
        let x = if is_left_bubble {
            (bdx + bwf + 10).min((item_w - bw - 8).max(4))
        } else {
            (bdx - bw - 10).max(8)
        };
        let y = (*bdy).max(2);
        let id_clean = sanitize_id(&spec.id);
        if id_clean.is_empty() {
            continue;
        }
        let objname = format!("{}{}", BADGE_OBJ_PREFIX, id_clean);
        desired_by_id.insert(
            id_clean.clone(),
            (
                *item_idx,
                Desired {
                    item_ptr: iw.self_ptr,
                    objname,
                    text,
                    w: bw,
                    h: bh,
                    x,
                    y,
                },
            ),
        );
    }

    // 现有角标去留：仅当父 ItemView 指针与期望完全一致且几何位置未漂移才保留，否则删除
    let mut satisfied_ids: HashSet<String> = HashSet::new();
    let mut cmds: Vec<BadgeCmd> = Vec::new();

    for w in items.iter() {
        if (w.flags & 4) == 0 {
            continue;
        }
        if !objname_has_prefix(w, BADGE_OBJ_PREFIX) {
            continue;
        }
        // 先零分配筛掉非本工具 QLabel，只有极少数真角标才解码 String 以切出 id_part。
        let oname = widget_objname_str(w);
        let id_part = &oname[BADGE_OBJ_PREFIX.len()..];
        let keep = if let Some((_, d)) = desired_by_id.get(id_part) {
            let bw_actual = w.geo[2].saturating_sub(w.geo[0]).saturating_add(1);
            w.parent_ptr == d.item_ptr
                && bw_actual.saturating_sub(d.w).saturating_abs() <= 4
                && w.geo[1].saturating_sub(d.y).saturating_abs() <= 3
                && w.geo[0].saturating_sub(d.x).saturating_abs() <= 4
        } else {
            false
        };
        if keep {
            satisfied_ids.insert(id_part.to_string());
        } else if cmds.len() < MAX_CMDS {
            let mut c = BadgeCmd::zeroed();
            c.action = CMD_DELETE;
            c.target_ptr = w.self_ptr;
            cmds.push(c);
        }
    }

    for (id_part, (_, d)) in desired_by_id.iter() {
        if satisfied_ids.contains(id_part) {
            continue;
        }
        if cmds.len() >= MAX_CMDS {
            break;
        }
        let mut c = BadgeCmd::zeroed();
        c.action = CMD_CREATE;
        c.target_ptr = d.item_ptr;
        c.x = d.x;
        c.y = d.y;
        c.w = d.w;
        c.h = d.h;
        let ob = d.objname.as_bytes();
        let ol = ob.len().min(OBJNAME_CAP);
        c.objname_buf[..ol].copy_from_slice(&ob[..ol]);
        c.objname_len = ol as u32;
        let tb = truncate_utf8_bytes(&d.text, 96).as_bytes();
        let tl = tb.len();
        c.text_buf[..tl].copy_from_slice(tb);
        c.text_len = tl as u32;
        let sb = DEFAULT_BADGE_STYLE.as_bytes();
        let sl = sb.len().min(224);
        c.style_buf[..sl].copy_from_slice(&sb[..sl]);
        c.style_len = sl as u32;
        cmds.push(c);
    }

    let cmds_count = cmds.len();
    if cmds_count == 0 {
        return Ok(json!({
            "ok": true,
            "created": 0,
            "deleted": 0,
            "skipped": 0,
            "cmds_submitted": 0,
            "specs_total": specs.len(),
            "specs_matched_now": matched_item_to_spec.len(),
            "matched": matched_debug,
            "snapshot_widgets": snap_count,
        }));
    }
    let cmds_ptr = cmds.as_ptr();
    let enum_abs = base + qt.widgets_enum_a as usize;
    // 复用 collect_tree 留下的 work/set 大缓冲（set 重新清零供 GUI 现场建树），不再另分配大 Vec。
    scratch.reset_set();
    let work_ptr = scratch.work.as_mut_ptr();
    let work_cap = scratch.work.len();
    let set_ptr = scratch.set.as_mut_ptr();
    let set_cap = scratch.set.len();
    let ctx = run_gui_task(base, qt, qapp, |rqt| GuiCtx {
        mode: MODE_APPLY,
        include_text: false,
        objname_mode: 0,
        include_title: false,
        enum_addr: enum_abs,
        seh_code: 0,
        stage: 0,
        cur_ptr: 0,
        roots_count: 0,
        items_ptr: std::ptr::null_mut(),
        cap: 0,
        items_count: 0,
        ptrs_ptr: std::ptr::null_mut(),
        ptrs_cap: 0,
        work_ptr,
        work_cap,
        set_ptr,
        set_cap,
        cmds_ptr,
        cmds_len: cmds_count,
        enhance_cmds_ptr: std::ptr::null(),
        enhance_cmds_len: 0,
        updated: 0,
        created: 0,
        deleted: 0,
        skipped: 0,
        qapp: 0,
        qt: rqt,
    })?;

    Ok(json!({
        "ok": true,
        "created": ctx.created,
        "deleted": ctx.deleted,
        "skipped": ctx.skipped,
        "cmds_submitted": cmds_count,
        "specs_total": specs.len(),
        "specs_matched_now": matched_item_to_spec.len(),
        "matched": matched_debug,
        "snapshot_widgets": snap_count,
    }))
}

unsafe fn cur_parent_of(qt: &ResolvedQt, obj: usize) -> usize {
    if obj == 0 {
        return 0;
    }
    let dp = r64(obj.wrapping_add(8)) as usize;
    if dp == 0 {
        return 0;
    }
    r64(dp.wrapping_add(qt.parent_dptr_offset)) as usize
}

/// GUI 线程内执行增强标签的创建/原地更新/删除（零分配、零锁、有界循环、纯裸指针）。
/// 只处理地址仍在现场活动 QObject 树中的对象，创建与更新前复核目标行几何 y 未大幅漂移。
unsafe fn apply_enhance_cmds(ctx: &mut GuiCtx) {
    let qt = ctx.qt;
    let _ = collect_all(ctx, false);
    if ctx.items_count == 0 {
        ctx.skipped = ctx.enhance_cmds_len as u32;
        return;
    }
    let new_fn: OpNewFn = std::mem::transmute(qt.operator_new);
    let label_ctor: QLabelCtorFn = std::mem::transmute(qt.qlabel_ctor);
    let label_text: QLabelSetTextFn = std::mem::transmute(qt.qlabel_set_text);
    let set_objname: QSetObjNameFn = std::mem::transmute(qt.qobject_set_object_name);
    let smc: SmcFn = std::mem::transmute(qt.qwidget_smc);
    let set_geo: QSetGeometryFn = std::mem::transmute(qt.qwidget_set_geometry);
    let set_vis: QSetVisibleFn = std::mem::transmute(qt.qwidget_set_visible);

    let n = if ctx.enhance_cmds_len > MAX_ENHANCE_CMDS {
        MAX_ENHANCE_CMDS
    } else {
        ctx.enhance_cmds_len
    };
    let mut i = 0usize;
    while i < n {
        let cmd = std::ptr::read(ctx.enhance_cmds_ptr.add(i));
        i += 1;
        let target = cmd.target_ptr as usize;

        if cmd.action == CMD_DELETE {
            if live_qwidget_of_type(ctx, target, CLASS_QLABEL) {
                do_deferred_delete(&qt, target);
                ctx.deleted += 1;
            } else {
                ctx.skipped += 1;
            }
        } else if cmd.action == CMD_UPDATE {
            if !live_qwidget_of_type(ctx, target, CLASS_QLABEL) {
                ctx.skipped += 1;
                continue;
            }
            let prow = cmd.parent_row_ptr as usize;
            let mut rect = [0i32; 4];
            // prow 必须在现场活动树哈希集合中且经 qt_metacast 确认是 QWidget，防非控件 QObject 进 qwidget_smc 读几何。
            if prow == 0
                || !ptrs_contains(ctx, prow)
                || qt_metacast_ptr(prow, CLASS_QWIDGET) == 0
                || cur_parent_of(&qt, target) != prow
            {
                do_deferred_delete(&qt, target);
                ctx.deleted += 1;
                continue;
            }
            read_prop_geo(&qt, prow, rect.as_mut_ptr());
            if (rect[1] - cmd.expected_row_y).abs() > 12 {
                // 行已滚动换位：删除旧标签，下一轮按新位置重建，绝不留错位标签
                do_deferred_delete(&qt, target);
                ctx.deleted += 1;
                continue;
            }
            if cmd.text_len > 0 && (cmd.text_len as usize) <= 256 {
                let qd = make_qstring_from_utf8(&qt, cmd.text_buf.as_ptr(), cmd.text_len as usize);
                if qd != 0 {
                    label_text(target as *mut c_void, &qd as *const u64);
                    release_qstring(&qt, qd);
                }
            }
            let w = if cmd.w < 1 { 1 } else { cmd.w };
            let h = if cmd.h < 1 { 1 } else { cmd.h };
            let r: [i32; 4] = [
                cmd.x,
                cmd.y,
                cmd.x.saturating_add(w).saturating_sub(1),
                cmd.y.saturating_add(h).saturating_sub(1),
            ];
            set_geo(target as *mut c_void, r.as_ptr());
            set_vis(target as *mut c_void, true);
            ctx.updated += 1;
        } else if cmd.action == CMD_CREATE {
            if !live_qwidget_of_type(ctx, target, CLASS_QWIDGET) {
                ctx.skipped += 1;
                continue;
            }
            let mut rect = [0i32; 4];
            read_prop_geo(&qt, target, rect.as_mut_ptr());
            if (rect[1] - cmd.expected_row_y).abs() > 12 {
                ctx.skipped += 1;
                continue;
            }
            let mem = new_fn(0x30) as usize;
            if mem == 0 {
                ctx.skipped += 1;
                continue;
            }
            label_ctor(mem as *mut c_void, target as *mut c_void, 0);

            if cmd.objname_len > 0 && (cmd.objname_len as usize) <= OBJNAME_CAP {
                let qd =
                    make_qstring_from_utf8(&qt, cmd.objname_buf.as_ptr(), cmd.objname_len as usize);
                if qd != 0 {
                    set_objname(mem as *mut c_void, &qd as *const u64);
                    release_qstring(&qt, qd);
                }
            }

            if cmd.text_len > 0 && (cmd.text_len as usize) <= 256 {
                let qd = make_qstring_from_utf8(&qt, cmd.text_buf.as_ptr(), cmd.text_len as usize);
                if qd != 0 {
                    label_text(mem as *mut c_void, &qd as *const u64);
                    release_qstring(&qt, qd);
                }
            }

            if cmd.style_len > 0 && (cmd.style_len as usize) <= 256 {
                let qd =
                    make_qstring_from_utf8(&qt, cmd.style_buf.as_ptr(), cmd.style_len as usize);
                if qd != 0 {
                    let a0: *mut c_void = &qd as *const u64 as *mut c_void;
                    let argv = [a0];
                    smc(
                        mem as *mut c_void,
                        2,
                        qt.qwidget_prop_style_sheet,
                        argv.as_ptr() as *mut *mut c_void,
                    );
                    release_qstring(&qt, qd);
                }
            }

            let w = if cmd.w < 1 { 1 } else { cmd.w };
            let h = if cmd.h < 1 { 1 } else { cmd.h };
            let r: [i32; 4] = [
                cmd.x,
                cmd.y,
                cmd.x.saturating_add(w).saturating_sub(1),
                cmd.y.saturating_add(h).saturating_sub(1),
            ];
            set_geo(mem as *mut c_void, r.as_ptr());
            set_vis(mem as *mut c_void, true);
            ctx.created += 1;
        } else {
            ctx.skipped += 1;
        }
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// QLabel 以消息行为父控件创建（`label_ctor(..., row, ...)`），其 `geometry` 是相对父行的 QRect `[x1,y1,x2,y2]`。
/// 右下坐标与 GUI `set_geo` 完全一致按 `x + w - 1` / `y + h - 1` 计算，`w/h < 1` 与 GUI 一样钳为 1。
fn enhance_target_rect(x: i32, y: i32, w: i32, h: i32) -> [i32; 4] {
    let w = if w < 1 { 1 } else { w };
    let h = if h < 1 { 1 } else { h };
    [
        x,
        y,
        x.saturating_add(w).saturating_sub(1),
        y.saturating_add(h).saturating_sub(1),
    ]
}

/// 判断现有标签几何是否与目标下发几何不同（不同才需要因几何下发 CMD_UPDATE）。
fn enhance_update_needed(w_geo: [i32; 4], d_x: i32, d_y: i32, d_w: i32, d_h: i32) -> bool {
    w_geo != enhance_target_rect(d_x, d_y, d_w, d_h)
}

/// 同步微信本体增强标签：按稳定 id 复用已有 QLabel 原地更新（避免滚动闪烁），清理不再期望的标签。
/// 所有标签均为原生 `QLabel`（无 payload 回调/虚表），统一 `ENHANCE_OBJ_PREFIX` 前缀，清理不依赖模块存活。
pub fn sync_enhance(
    base: usize,
    qt: &QtProfile,
    tags: &[wxlink_probe::payload_ipc::QtEnhanceTagSpec],
) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "Qt 本体增强同步拒绝在反射加载模式下执行".to_string(),
        ));
    }
    qt.ensure_verified()?;
    if let Ok(mut g) = LAST_QT.lock() {
        *g = Some(qt.clone());
    }
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    let qapp = read_qapp_and_verify(base, qt)?;
    with_pump_buffers(|scratch, items| {
        let _ = collect_tree_into(
            base,
            qt,
            qapp,
            16384,
            CollectOpts {
                include_text: false,
                include_title: false,
                objname_mode: 2,
            },
            None,
            scratch,
            items,
        )?;
        sync_enhance_with_items(base, qt, qapp, items, scratch, tags)
    })
}

/// 在已采集的 `items` 快照上计算并下发本体增强标签差异（泵线程执行）。
/// 空 `tags` 只按 `flags` 与 `objectName` 清理已有增强标签，不依赖 `text_buf`。
fn sync_enhance_with_items(
    base: usize,
    qt: &QtProfile,
    qapp: usize,
    items: &[WidgetOut],
    scratch: &mut TraversalScratch,
    tags: &[wxlink_probe::payload_ipc::QtEnhanceTagSpec],
) -> Result<Value> {
    let snap_count = items.len();
    let mut by_ptr: HashMap<u64, usize> = HashMap::with_capacity(items.len());
    for (idx, w) in items.iter().enumerate() {
        by_ptr.insert(w.self_ptr, idx);
    }

    struct DesiredEnhance {
        item_ptr: u64,
        objname: String,
        text: String,
        w: i32,
        h: i32,
        x: i32,
        y: i32,
        expected_row_y: i32,
    }

    let mut desired_by_id: HashMap<String, DesiredEnhance> = HashMap::new();
    for spec in tags.iter().take(80) {
        let id_clean = sanitize_id(&spec.id);
        if id_clean.is_empty() || desired_by_id.contains_key(&id_clean) {
            continue;
        }
        let Some(&row_idx) = by_ptr.get(&spec.row_ptr) else {
            continue;
        };
        let Some(row) = items.get(row_idx) else {
            continue;
        };
        if (row.flags & 1) == 0
            || row.geo[1]
                .saturating_sub(spec.expected_row_y)
                .saturating_abs()
                > 6
        {
            continue;
        }
        let text_trim = spec.text.trim();
        if text_trim.is_empty() {
            continue;
        }
        let text = truncate_utf8_bytes(text_trim, 170).to_string();
        let row_w = row.geo[2]
            .saturating_sub(row.geo[0])
            .saturating_add(1)
            .max(80);
        let w = spec.w.clamp(20, 380).min((row_w + 160).max(40));
        let h = spec.h.clamp(16, 90);
        let objname = format!("{}{}", ENHANCE_OBJ_PREFIX, id_clean);
        desired_by_id.insert(
            id_clean,
            DesiredEnhance {
                item_ptr: row.self_ptr,
                objname,
                text,
                w,
                h,
                x: spec.x,
                y: spec.y,
                expected_row_y: row.geo[1],
            },
        );
    }

    let mut satisfied_ids: HashSet<String> = HashSet::new();
    let mut cmds: Vec<EnhanceCmd> = Vec::new();
    let mut next_sent: HashMap<u64, (String, String)> = HashMap::new();

    {
        // 只在泵线程读上一次成功下发的文本缓存，块结束立即释放锁 guard，绝不跨后面的 Qt FFI / SEH 投递。
        let prev_cache_guard = LAST_ENHANCE_TEXTS.lock().ok();
        let prev_cache = prev_cache_guard.as_ref().and_then(|g| g.as_ref());
        for w in items.iter() {
            if (w.flags & 4) == 0 || !objname_has_prefix(w, ENHANCE_OBJ_PREFIX) {
                continue;
            }
            if cmds.len() >= MAX_ENHANCE_CMDS {
                break;
            }
            let oname = widget_objname_str(w);
            let id_part = &oname[ENHANCE_OBJ_PREFIX.len()..];
            let updatable = match desired_by_id.get(id_part) {
                Some(d) if w.parent_ptr == d.item_ptr && !satisfied_ids.contains(id_part) => {
                    Some(d)
                }
                _ => None,
            };
            if let Some(d) = updatable {
                satisfied_ids.insert(id_part.to_string());
                // 文本缓存只认「同一标签地址 + 同一业务 id + 上次下发文本逐字节相等」，防行复用/同宽不同文漏更新。
                let prev_text =
                    prev_cache
                        .and_then(|m| m.get(&w.self_ptr))
                        .and_then(|(pid, text)| {
                            if pid.as_str() == id_part {
                                Some(text.as_str())
                            } else {
                                None
                            }
                        });
                if !enhance_update_needed(w.geo, d.x, d.y, d.w, d.h)
                    && prev_text == Some(d.text.as_str())
                {
                    // 几何与文本均未变：只记入 satisfied_ids 防止误删重建，不下发 CMD_UPDATE 刷 GUI。
                    next_sent.insert(w.self_ptr, (id_part.to_string(), d.text.clone()));
                    continue;
                }
                let mut c = EnhanceCmd::zeroed();
                c.target_ptr = w.self_ptr;
                c.action = CMD_UPDATE;
                c.parent_row_ptr = d.item_ptr;
                c.expected_row_y = d.expected_row_y;
                c.x = d.x;
                c.y = d.y;
                c.w = d.w;
                c.h = d.h;
                let tb = d.text.as_bytes();
                let tl = tb.len().min(256);
                c.text_buf[..tl].copy_from_slice(&tb[..tl]);
                c.text_len = tl as u32;
                cmds.push(c);
                next_sent.insert(w.self_ptr, (id_part.to_string(), d.text.clone()));
            } else {
                let mut c = EnhanceCmd::zeroed();
                c.target_ptr = w.self_ptr;
                c.action = CMD_DELETE;
                cmds.push(c);
            }
        }
    }

    for (id_part, d) in desired_by_id.iter() {
        if satisfied_ids.contains(id_part) {
            continue;
        }
        if cmds.len() >= MAX_ENHANCE_CMDS {
            break;
        }
        let mut c = EnhanceCmd::zeroed();
        c.action = CMD_CREATE;
        c.target_ptr = d.item_ptr;
        c.parent_row_ptr = d.item_ptr;
        c.expected_row_y = d.expected_row_y;
        c.x = d.x;
        c.y = d.y;
        c.w = d.w;
        c.h = d.h;
        let ob = d.objname.as_bytes();
        let ol = ob.len().min(OBJNAME_CAP);
        c.objname_buf[..ol].copy_from_slice(&ob[..ol]);
        c.objname_len = ol as u32;
        let tb = d.text.as_bytes();
        let tl = tb.len().min(256);
        c.text_buf[..tl].copy_from_slice(&tb[..tl]);
        c.text_len = tl as u32;
        let sb = ENHANCE_TAG_STYLE.as_bytes();
        let sl = sb.len().min(256);
        c.style_buf[..sl].copy_from_slice(&sb[..sl]);
        c.style_len = sl as u32;
        cmds.push(c);
    }

    let cmds_count = cmds.len();
    if cmds_count == 0 {
        // 无任何增删改命令时直接早退，省去一次 BlockingQueuedConnection 阻塞微信 GUI 线程空跑整树遍历。
        if let Ok(mut g) = LAST_ENHANCE_TEXTS.lock() {
            *g = Some(next_sent);
        }
        return Ok(json!({
            "ok": true,
            "created": 0,
            "updated": 0,
            "deleted": 0,
            "skipped": 0,
            "cmds_submitted": 0,
            "tags_total": tags.len(),
            "snapshot_widgets": snap_count,
        }));
    }
    let cmds_ptr = cmds.as_ptr();
    let enum_abs = base + qt.widgets_enum_a as usize;
    // 复用 collect_tree 的 work/set 缓冲；set 重新清零供 GUI 现场建树，apply 成员查询走 set_ptr 无需 ptrs 数组。
    scratch.reset_set();
    let work_ptr = scratch.work.as_mut_ptr();
    let work_cap = scratch.work.len();
    let set_ptr = scratch.set.as_mut_ptr();
    let set_cap = scratch.set.len();
    let ctx = run_gui_task(base, qt, qapp, |rqt| GuiCtx {
        mode: MODE_APPLY_ENHANCE,
        include_text: false,
        objname_mode: 0,
        include_title: false,
        enum_addr: enum_abs,
        seh_code: 0,
        stage: 0,
        cur_ptr: 0,
        roots_count: 0,
        items_ptr: std::ptr::null_mut(),
        cap: 0,
        items_count: 0,
        ptrs_ptr: std::ptr::null_mut(),
        ptrs_cap: 0,
        work_ptr,
        work_cap,
        set_ptr,
        set_cap,
        cmds_ptr: std::ptr::null(),
        cmds_len: 0,
        enhance_cmds_ptr: cmds_ptr,
        enhance_cmds_len: cmds_count,
        updated: 0,
        created: 0,
        deleted: 0,
        skipped: 0,
        qapp: 0,
        qt: rqt,
    })?;
    // 仅当 GUI 投递与闭包执行整体成功（无 SEH、invoke 返回真）后才提交文本缓存；失败保留旧缓存下拍重发 UPDATE。
    if let Ok(mut g) = LAST_ENHANCE_TEXTS.lock() {
        *g = Some(next_sent);
    }

    Ok(json!({
        "ok": true,
        "created": ctx.created,
        "updated": ctx.updated,
        "deleted": ctx.deleted,
        "skipped": ctx.skipped,
        "cmds_submitted": cmds_count,
        "tags_total": tags.len(),
        "tags_wanted": desired_by_id.len(),
        "snapshot_widgets": snap_count,
    }))
}

fn is_descendant_index(
    items: &[WidgetOut],
    by_ptr: &HashMap<u64, usize>,
    idx: usize,
    anc_idx: usize,
) -> bool {
    let Some(target_ptr) = items.get(anc_idx).map(|w| w.self_ptr) else {
        return false;
    };
    let mut cur = items.get(idx).map(|w| w.parent_ptr).unwrap_or(0);
    let mut hops = 0usize;
    while cur != 0 && hops < 40 {
        if cur == target_ptr {
            return true;
        }
        let Some(&pidx) = by_ptr.get(&cur) else {
            return false;
        };
        let Some(pw) = items.get(pidx) else {
            return false;
        };
        cur = pw.parent_ptr;
        hops += 1;
    }
    false
}

fn build_kids_map(items: &[WidgetOut]) -> HashMap<u64, Vec<usize>> {
    let mut kids: HashMap<u64, Vec<usize>> = HashMap::with_capacity(items.len());
    for (i, w) in items.iter().enumerate() {
        if w.parent_ptr != 0 {
            kids.entry(w.parent_ptr).or_default().push(i);
        }
    }
    kids
}

fn descendant_indices(
    items: &[WidgetOut],
    kids: &HashMap<u64, Vec<usize>>,
    root_idx: usize,
) -> Vec<usize> {
    let Some(root_ptr) = items.get(root_idx).map(|w| w.self_ptr) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![root_ptr];
    let mut seen: HashSet<u64> = HashSet::new();
    seen.insert(root_ptr);
    while let Some(cur_ptr) = stack.pop() {
        if out.len() > 4096 {
            break;
        }
        if let Some(chs) = kids.get(&cur_ptr) {
            for &ci in chs {
                if let Some(cw) = items.get(ci) {
                    if seen.insert(cw.self_ptr) {
                        out.push(ci);
                        stack.push(cw.self_ptr);
                    }
                }
            }
        }
    }
    out
}

fn widget_w(w: &WidgetOut) -> i32 {
    w.geo[2].saturating_sub(w.geo[0]).saturating_add(1).max(0)
}

fn widget_h(w: &WidgetOut) -> i32 {
    w.geo[3].saturating_sub(w.geo[1]).saturating_add(1).max(0)
}

fn is_default_helper_geo(w: &WidgetOut) -> bool {
    w.geo[0] == 0 && w.geo[1] == 0 && w.geo[2] == 639 && w.geo[3] == 479
}

fn looks_like_helper_text(t: &str) -> bool {
    matches!(t, "由微信提供翻译支持" | "收起" | "展开" | "全文" | "发送")
}

/// 只读枚举当前可见消息列表的可见行摘要与左栏会话单元文本摘要（JSON 精简到几十行，不返回全树）。
/// 宿主拿这些摘要去只读快照做对齐后调用 `sync_enhance`；本函数绝不修改任何控件。
pub fn query_chat_rows(base: usize, qt: &QtProfile) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Err(WxError::Other(
            "Qt 消息行只读查询拒绝在反射加载模式下执行".to_string(),
        ));
    }
    qt.ensure_verified()?;
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    // 主窗口最小化时（Win32 IsIconic，Qt 的 visible 属性仍为 true）直接早退：
    // 不做整树遍历、不贴不可见标签，宿主侧只在切换瞬间清一次旧标签。
    let main_hwnd = find_main_qt_hwnd();
    if let Some(hwnd) = main_hwnd {
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return Ok(json!({
                "ok": true,
                "found": false,
                "minimized": true,
                "rows": [],
                "session_cells": [],
            }));
        }
    }
    let qapp = read_qapp_and_verify(base, qt)?;
    with_pump_buffers(|scratch, items| {
        // 复用上方已找到的 main_hwnd 做 IsHungAppWindow 检查，省掉 collect_tree 内第二次 EnumWindows。
        let (snap_count, _roots) = collect_tree_into(
            base,
            qt,
            qapp,
            16384,
            CollectOpts {
                include_text: true,
                include_title: false,
                objname_mode: 2,
            },
            main_hwnd,
            scratch,
            items,
        )?;
        query_chat_rows_from_items(items, snap_count)
    })
}

fn query_chat_rows_from_items(items: &[WidgetOut], snap_count: usize) -> Result<Value> {
    let mut by_ptr: HashMap<u64, usize> = HashMap::with_capacity(items.len());
    for (idx, w) in items.iter().enumerate() {
        by_ptr.insert(w.self_ptr, idx);
    }
    let kids_map = build_kids_map(items);

    // 选面积最大的可见 mmui::MessageView
    let mut best_mv: Option<usize> = None;
    let mut best_area = 0i64;
    for (i, w) in items.iter().enumerate() {
        if !class_eq(w, "mmui::MessageView") || (w.flags & 8) == 0 {
            continue;
        }
        let ww = widget_w(w);
        let hh = widget_h(w);
        if ww < 400 || hh < 250 {
            continue;
        }
        let area = (ww as i64) * (hh as i64);
        if area > best_area {
            best_area = area;
            best_mv = Some(i);
        }
    }

    let mut session_cells: Vec<Value> = Vec::new();
    let mut cells_idx: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, w)| class_eq(w, "mmui::ChatSessionCell") && (w.flags & 8) != 0)
        .map(|(i, _)| i)
        .collect();
    cells_idx.sort_by_key(|&i| (items[i].geo[1], items[i].self_ptr));
    for ci in cells_idx.into_iter().take(20) {
        let sub = descendant_indices(items, &kids_map, ci);
        let mut texts: Vec<String> = Vec::new();
        for si in sub {
            let sw = &items[si];
            if (sw.flags & 2) == 0 || (sw.flags & 8) == 0 || is_default_helper_geo(sw) {
                continue;
            }
            let t = widget_text_str(sw);
            let ts = t.trim();
            if !ts.is_empty() && !looks_like_helper_text(ts) {
                texts.push(truncate_utf8_bytes(ts, 120).to_string());
            }
        }
        session_cells.push(json!({
            "y": items[ci].geo[1],
            "texts": texts,
        }));
    }

    let Some(mv_idx) = best_mv else {
        return Ok(json!({
            "ok": true,
            "found": false,
            "rows": [],
            "session_cells": session_cells,
            "snapshot_widgets": snap_count,
        }));
    };

    // 在 MessageView 下找面积最大的可见 RecyclerListView
    let mut best_rv: Option<usize> = None;
    let mut best_rv_area = 0i64;
    for (i, w) in items.iter().enumerate() {
        if !class_eq(w, "mmui::RecyclerListView")
            || (w.flags & 8) == 0
            || !is_descendant_index(items, &by_ptr, i, mv_idx)
        {
            continue;
        }
        let ww = widget_w(w);
        let hh = widget_h(w);
        if ww < 400 || hh < 250 {
            continue;
        }
        let area = (ww as i64) * (hh as i64);
        if area > best_rv_area {
            best_rv_area = area;
            best_rv = Some(i);
        }
    }

    let Some(rv_idx) = best_rv else {
        return Ok(json!({
            "ok": true,
            "found": false,
            "rows": [],
            "session_cells": session_cells,
            "snapshot_widgets": snap_count,
        }));
    };

    let rv_ptr = items[rv_idx].self_ptr;
    let mut best_vp: Option<usize> = None;
    let mut best_vp_area = 0i64;
    for (i, w) in items.iter().enumerate() {
        if w.parent_ptr != rv_ptr || (w.flags & 1) == 0 {
            continue;
        }
        let ww = widget_w(w);
        let hh = widget_h(w);
        if ww < 400 || hh < 250 {
            continue;
        }
        let area = (ww as i64) * (hh as i64);
        if area > best_vp_area {
            best_vp_area = area;
            best_vp = Some(i);
        }
    }

    let Some(vp_idx) = best_vp else {
        return Ok(json!({
            "ok": true,
            "found": false,
            "rows": [],
            "session_cells": session_cells,
            "snapshot_widgets": snap_count,
        }));
    };

    let vp = items[vp_idx];
    let vp_w = widget_w(&vp);
    let vp_h = widget_h(&vp);
    let vp_ptr = vp.self_ptr;

    let mut row_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, w)| {
            w.parent_ptr == vp_ptr
                && (w.flags & 1) != 0
                && (w.flags & 8) != 0
                && widget_w(w) >= (vp_w / 2).max(200)
                && widget_h(w) >= 12
                && w.geo[3] >= 0
                && w.geo[1] <= vp_h
        })
        .map(|(i, _)| i)
        .collect();
    row_indices.sort_by_key(|&i| (items[i].geo[1], items[i].self_ptr));

    let mut rows_json: Vec<Value> = Vec::with_capacity(row_indices.len());
    for ridx in row_indices.into_iter().take(80) {
        let row = &items[ridx];
        let row_class = widget_class_str(row);
        let row_w = widget_w(row);
        let row_h = widget_h(row);
        let sub = descendant_indices(items, &kids_map, ridx);

        // 找可见 ChatBubbleFrame（排除 mmui 内部 flags=1 未显示辅助框）
        let mut best_frame: Option<usize> = None;
        for &si in &sub {
            let sw = &items[si];
            if class_eq(sw, "mmui::ChatBubbleFrame")
                && (sw.flags & 8) != 0
                && widget_w(sw) >= 12
                && widget_w(sw) <= row_w + 64
            {
                best_frame = Some(si);
                break;
            }
        }

        let mut has_bubble = false;
        let (mut bdx, mut bdy, mut bw, mut bh) = (0i32, 0i32, 0i32, 0i32);
        if let Some(fi) = best_frame {
            if let Some((dx, dy)) = offset_relative_to_row(items, &by_ptr, fi, ridx) {
                let fw = widget_w(&items[fi]);
                let fh = widget_h(&items[fi]);
                if bw_sane(dx, row_w) {
                    has_bubble = true;
                    bdx = dx;
                    bdy = dy;
                    bw = fw;
                    bh = fh;
                }
            }
        }

        // 收集可见正文 XTextView（在行内任一可见 ChatBubbleFrame 内即可，兼容引用/多气泡框；无气泡框时在整行内）
        let vis_frames: Vec<usize> = sub
            .iter()
            .copied()
            .filter(|&si| {
                class_eq(&items[si], "mmui::ChatBubbleFrame") && (items[si].flags & 8) != 0
            })
            .collect();
        let mut text_cands: Vec<(i32, i32, String)> = Vec::new();
        for &si in &sub {
            let sw = &items[si];
            if (sw.flags & 2) == 0 || (sw.flags & 8) == 0 || is_default_helper_geo(sw) {
                continue;
            }
            if !vis_frames.is_empty()
                && !vis_frames
                    .iter()
                    .any(|&fi| is_descendant_index(items, &by_ptr, si, fi))
            {
                continue;
            }
            let t = widget_text_str(sw);
            let ts = t.trim();
            if ts.is_empty() || looks_like_helper_text(ts) {
                continue;
            }
            if let Some((dx, dy)) = offset_relative_to_row(items, &by_ptr, si, ridx) {
                text_cands.push((dy, dx, ts.to_string()));
            }
        }
        text_cands.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut joined = String::new();
        for (_, _, t) in text_cands.iter() {
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str(t);
        }
        let text_short: String = joined.chars().take(160).collect();

        let mut divider_text = String::new();
        if class_eq(row, "mmui::ChatItemView") {
            // 时间分隔条直接用其可见短文本，宿主按 HH:MM 校验
            divider_text = text_short.trim().to_string();
        }

        let mut recall_badge: Value = Value::Null;
        for &si in &sub {
            let sw = &items[si];
            if (sw.flags & 4) != 0 && objname_has_prefix(sw, BADGE_OBJ_PREFIX) {
                if let Some((rx, ry)) = offset_relative_to_row(items, &by_ptr, si, ridx) {
                    recall_badge = json!([rx, ry, widget_w(sw), widget_h(sw)]);
                    break;
                }
            }
        }

        rows_json.push(json!({
            "row_ptr": format!("0x{:X}", row.self_ptr),
            "row_class": row_class,
            "y": row.geo[1],
            "h": row_h,
            "w": row_w,
            "has_bubble": has_bubble,
            "bubble_dx": bdx,
            "bubble_dy": bdy,
            "bubble_w": bw,
            "bubble_h": bh,
            "text": text_short,
            "divider_text": divider_text,
            "recall_badge": recall_badge,
        }));
    }

    Ok(json!({
        "ok": true,
        "found": true,
        "vp_ptr": format!("0x{:X}", vp_ptr),
        "vp_w": vp_w,
        "vp_h": vp_h,
        "rows": rows_json,
        "session_cells": session_cells,
        "snapshot_widgets": snap_count,
    }))
}

/// 泵退出前快速清标签入口：直接复用本实例画标签时已验证并缓存的 `QtProfile`（`LAST_QT`），
/// 不依赖 `Request.profiles_dir` 或临时目录层级推导。未画过任何 Qt 标签时明确返回 `skipped` 标记。
pub fn clear_all_badges_cached(base: usize) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Ok(json!({ "ok": true, "skipped_reflective": true }));
    }
    let qt = LAST_QT.lock().ok().and_then(|g| g.clone());
    match qt {
        Some(q) => clear_all_badges(base, &q),
        None => Ok(json!({ "ok": true, "skipped": "no_qt_profile_cached" })),
    }
}

/// 显式清理所有带本工具前缀的 Qt 叠加标签（防撤回角标 + 本体增强标签；不依赖创建它的那个 payload 实例仍在内存）。
/// 标签 QLabel 是纯 Qt 对象、不含 payload 回调，因此跨 DLL 卸载后依然能在这里被枚举并安全删除。
pub fn clear_all_badges(base: usize, qt: &QtProfile) -> Result<Value> {
    if crate::reflective::is_reflective() {
        return Ok(json!({ "ok": true, "skipped_reflective": true }));
    }
    // 保留原 clear 路径经 sync_badges 的前置校验、LAST_QT 缓存与错误语义，但只做一次全树采集。
    qt.ensure_verified()?;
    if base == 0 {
        return Err(WxError::Other("Weixin.dll 基址为 0".to_string()));
    }
    if let Ok(mut g) = LAST_QT.lock() {
        *g = Some(qt.clone());
    }
    let qapp = read_qapp_and_verify(base, qt)?;
    with_pump_buffers(|scratch, items| {
        // 清理只需 QLabel 的 flags 与 objectName（objname_mode=2 始终读 QLabel objectName），无需 XTextView 文本。
        // 两类前缀互不重叠，且两侧 Apply 在 GUI 线程内各自重查现场活动树后再删，共享只读快照安全。
        let _ = collect_tree_into(
            base,
            qt,
            qapp,
            16384,
            CollectOpts {
                include_text: false,
                include_title: false,
                objname_mode: 2,
            },
            None,
            scratch,
            items,
        )?;
        let b = sync_badges_with_items(base, qt, qapp, items, scratch, &[])?;
        let e = sync_enhance_with_items(base, qt, qapp, items, scratch, &[])?;
        Ok(json!({ "ok": true, "badges": b, "enhance": e }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_id_keeps_ascii_and_caps_length() {
        assert_eq!(sanitize_id("900123_abc-1"), "900123_abc-1");
        let long = "x".repeat(100);
        assert_eq!(sanitize_id(&long).len(), 48);
        assert_eq!(sanitize_id("中文"), "");
    }

    #[test]
    fn resolved_qt_rejects_out_of_range_rva() {
        let mut q = QtProfile::default();
        // 全零字段应在 validate_fields 阶段就被拒绝
        assert!(ResolvedQt::build(0x180000000, &q).is_err());
        q.qcore_self_global = 0xC27D710;
        q.qapp_vtable = 0x9601788;
        q.invoke_method_fn = 0x1000;
        q.operator_new = 0x1000;
        q.operator_delete = 0x1000;
        q.qstring_from_utf8 = 0x1000;
        q.qstring_dealloc = 0x1000;
        q.qarray_null_header = 0xBA94280;
        q.vec_dealloc = 0x1000;
        q.qwidget_smc = 0x1000;
        q.qobject_smc = 0x1000;
        q.widgets_enum_a = 0x1000;
        q.widgets_enum_b = 0x1000;
        q.qlabel_ctor = 0x1000;
        q.qlabel_set_text = 0x1000;
        q.qobject_set_object_name = 0x1000;
        q.qwidget_set_parent = 0x1000;
        q.qwidget_set_geometry = 0x1000;
        q.qwidget_set_visible = 0x1000;
        q.xtextview_smc = 0x1000;
        q.deferred_event_ctor = 0x1000;
        q.post_event = 0x1000;
        q.parent_dptr_offset = 0x10;
        assert!(ResolvedQt::build(0x180000000, &q).is_ok());
        q.post_event = 0x9000000;
        assert!(ResolvedQt::build(0x180000000, &q).is_err());
    }

    fn next_lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state ^ (*state >> 29)
    }

    #[test]
    fn hash_table_matches_std_hashset_on_10k_values() {
        let mut table = vec![0u64; 32768];
        let mut set = HashSet::new();
        let mut state = 0x1234_5678_9abc_def0u64;
        // 顺带覆盖重复插入：hash_table_insert 返回值与 HashSet::insert 的「本次是否新插入」完全一致。
        let mut attempts = 0usize;
        while set.len() < 10_000 && attempts < 50_000 {
            attempts += 1;
            let v = next_lcg(&mut state);
            if v == 0 {
                continue;
            }
            assert_eq!(hash_table_insert(&mut table, v), set.insert(v));
        }
        assert_eq!(set.len(), 10_000);
        for &v in &set {
            assert!(hash_table_contains(&table, v));
        }
        let mut found_absent = 0usize;
        while found_absent < 10_000 {
            let v = next_lcg(&mut state) | 1;
            if set.contains(&v) {
                continue;
            }
            assert!(!hash_table_contains(&table, v));
            found_absent += 1;
        }
        assert!(!hash_table_contains(&table, 0));
    }

    #[test]
    fn set_pointer_wrappers_match_slice_core() {
        let mut buf = vec![0u64; 64];
        let ptr = buf.as_mut_ptr();
        // SAFETY: 测试独占持有 buf，ptr 指向 64 个可读写 u64，容量 64 为非零 2 的幂。
        unsafe {
            assert!(set_insert(ptr, 64, 0x1234));
            assert!(!set_insert(ptr, 64, 0x1234));
            assert!(!set_insert(ptr, 64, 0));
            assert!(set_contains(ptr, 64, 0x1234));
            assert!(!set_contains(ptr, 64, 0x9999));
            assert!(!set_contains(std::ptr::null_mut(), 64, 0x1234));
            assert!(!set_insert(std::ptr::null_mut(), 64, 0x1234));
            assert!(!set_contains(ptr, 63, 0x1234));
            assert!(!set_insert(ptr, 0, 0x1234));
        }
    }

    #[test]
    fn hash_table_full_and_invalid_shapes_terminate() {
        // 构造 16 个初始哈希桶都为 0 的非零值，把 16 槽表沿同一条线性探测链完全填满。
        let mut vals = Vec::new();
        let mut v = 0x1000u64;
        while vals.len() < 16 {
            if v != 0 && hash_slot(v, 15) == 0 {
                vals.push(v);
            }
            v = v.wrapping_add(16);
        }
        let mut table = vec![0u64; 16];
        for &x in &vals {
            assert!(hash_table_insert(&mut table, x));
        }
        for &x in &vals {
            assert!(hash_table_contains(&table, x));
        }
        // 100% 满表：查询缺失键与插入新键都必须在 table.len() 次探测内返回，不死循环不越界。
        assert!(!hash_table_contains(&table, 0xdead_beef_0000));
        assert!(!hash_table_insert(&mut table, 0xdead_beef_0000));

        // 接近满但未填满：存在键全命中、缺失键遇 0 空槽提前停止。
        let mut nearly = vec![0u64; 32];
        for i in 0..31u64 {
            assert!(hash_table_insert(&mut nearly, ((i + 1) << 4) | 7));
        }
        for i in 0..31u64 {
            assert!(hash_table_contains(&nearly, ((i + 1) << 4) | 7));
        }
        assert!(!hash_table_contains(&nearly, 0xffff_ffff));

        let mut non_pow2 = [0u64; 10];
        assert!(!hash_table_insert(&mut non_pow2, 42));
        assert!(!hash_table_contains(&non_pow2, 42));
        let mut empty: [u64; 0] = [];
        assert!(!hash_table_insert(&mut empty, 42));
        assert!(!hash_table_contains(&empty, 42));
    }

    #[test]
    fn enhance_update_needed_covers_equal_and_each_field_change() {
        let (x, y, w, h) = (12, 30, 140, 32);
        let geo = [12, 30, 12 + 140 - 1, 30 + 32 - 1];
        assert!(!enhance_update_needed(geo, x, y, w, h));
        assert!(enhance_update_needed(geo, x + 1, y, w, h));
        assert!(enhance_update_needed(geo, x, y + 1, w, h));
        assert!(enhance_update_needed(geo, x, y, w + 1, h));
        assert!(enhance_update_needed(geo, x, y, w, h + 1));
        assert!(enhance_update_needed(geo, x - 1, y, w, h));
        assert!(enhance_update_needed(geo, x, y - 1, w, h));
        assert!(enhance_update_needed(
            [geo[0], geo[1], geo[2] + 1, geo[3]],
            x,
            y,
            w,
            h
        ));
        assert!(enhance_update_needed(
            [geo[0], geo[1], geo[2], geo[3] + 1],
            x,
            y,
            w,
            h
        ));
        // GUI 下发前对 w/h < 1 钳为 1，纯函数保持同口径。
        let tiny_geo = [5, 6, 5, 6];
        assert!(!enhance_update_needed(tiny_geo, 5, 6, 0, -3));
        assert!(enhance_update_needed([5, 6, 6, 6], 5, 6, 0, 1));
        assert!(!enhance_update_needed(
            enhance_target_rect(i32::MAX, i32::MIN, 100, 20),
            i32::MAX,
            i32::MIN,
            100,
            20
        ));
    }

    #[test]
    fn zero_alloc_class_and_objname_match_str_semantics() {
        let mut w = WidgetOut::zeroed();
        let cls = b"mmui::ChatBubbleFrame";
        w.class_buf[..cls.len()].copy_from_slice(cls);
        w.class_len = cls.len() as u32;
        assert!(class_eq(&w, "mmui::ChatBubbleFrame"));
        assert_eq!(widget_class_str(&w), "mmui::ChatBubbleFrame");
        assert!(!class_eq(&w, "mmui::ChatBubble"));
        assert!(!class_eq(&w, "mmui::ChatBubbleFrames"));
        assert!(!class_eq(&w, ""));
        w.class_len = u32::MAX;
        assert!(!class_eq(&w, "mmui::ChatBubbleFrame"));

        let text = format!("{}abc_1", BADGE_OBJ_PREFIX);
        let oname: Vec<u16> = text.encode_utf16().collect();
        for (i, &c) in oname.iter().enumerate() {
            w.objname_buf[i] = c;
        }
        w.objname_len = oname.len() as u32;
        assert!(objname_has_prefix(&w, BADGE_OBJ_PREFIX));
        assert!(objname_has_prefix(&w, &format!("{}abc", BADGE_OBJ_PREFIX)));
        assert!(!objname_has_prefix(&w, ENHANCE_OBJ_PREFIX));
        assert!(!objname_has_prefix(
            &w,
            &format!("{}abc_1_extra", BADGE_OBJ_PREFIX)
        ));
        // 前缀本身不含品牌字样且互不重叠，避免误匹配宿主自身控件。
        assert!(!BADGE_OBJ_PREFIX.to_ascii_lowercase().contains("wxlink"));
        assert!(!ENHANCE_OBJ_PREFIX.to_ascii_lowercase().contains("wxlink"));
        assert!(!BADGE_OBJ_PREFIX.starts_with(ENHANCE_OBJ_PREFIX));
        assert!(!ENHANCE_OBJ_PREFIX.starts_with(BADGE_OBJ_PREFIX));
        // 含非 ASCII 的 u16（中文/代理项）不可能被误判成 ASCII 前缀字符。
        w.objname_buf[0] = 0x5FAE;
        assert!(!objname_has_prefix(&w, BADGE_OBJ_PREFIX));
        w.objname_buf[0] = u16::from(BADGE_OBJ_PREFIX.as_bytes()[0]);
        w.objname_len = 64;
        assert!(objname_has_prefix(&w, BADGE_OBJ_PREFIX));
        w.objname_len = u32::MAX;
        assert!(objname_has_prefix(&w, BADGE_OBJ_PREFIX));
        w.objname_len = 3;
        assert!(!objname_has_prefix(&w, BADGE_OBJ_PREFIX));
    }
}
