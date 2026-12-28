//! 进程内主动发送（v7 配方的 Rust 移植）。
//!
//! # 配方来源
//!
//! `wechat-hook-re/work/13-active-send/src/ilink_v7.cpp` —— 已实测送达。
//! 这里只做语言移植，**不重新逆向**。
//!
//! # 调用序列
//!
//! ```text
//! 1. 工厂 0x709160(&out16)        -> out16[0]=obj, out16[1]=blk
//! 2. 填 obj+0xB0 = receiver, obj+0x758 = content
//! 3. vec = [{obj, blk}]           16 字节/元素
//! 4. build_param1 0x19B9D10(0, A, &vec3)  -> A+0x38 = param1
//! 5. 三个 0x40 全零 holder + res + aux + src32
//! 6. 0x19E52F0(A, res, h0, h1, h2, aux, src32, 0)  -> 造 param2 + 派发 send_message
//! ```
//!
//! # 安全要点
//!
//! - 三步都要 SEH 保护：工厂、build_param1、派发。任何一步抛异常就中止。
//! - **每一步都校验结果**（vtable、元素数、vec 内容），不通过就不发。
//! - 不 hook 任何函数。

use crate::error::{Result, WxError};
use crate::profile::Profile;

/// 回读校验的长度上限（64KB 足以覆盖微信所有正常文本回复，避免长消息被 0x400 误截断）
const WXSTR_MAX_LEN: usize = 0x1_0000;

type FnMalloc = unsafe extern "system" fn(usize) -> *mut u8;
type FnFactory = unsafe extern "system" fn(*mut usize);
type FnBuildParam1 = unsafe extern "system" fn(usize, usize, usize) -> usize;
type FnDispatch =
    unsafe extern "system" fn(usize, usize, usize, usize, usize, usize, usize, usize) -> usize;

/// param1 vector 单元素固定为 {obj, blk} 两个指针（x64 下 2 * 8 = 16 字节）的跨度校验。
///
/// 写死 16 字节而不拿 profile.vec_elem_size 去除，是为了避免错误配置把自己的跨度
/// 换算成“恰好 1 个元素”（自欺）；checked_sub 同时拒绝 vb 大于/等于 ve 及减法下溢。
fn is_single_vec_elem_span(vb: usize, ve: usize) -> bool {
    ve.checked_sub(vb) == Some(16)
}

/// 一次发送的完整过程。
pub struct Sender {
    base: usize,
    profile: Profile,
}

impl Sender {
    pub fn new(base: usize, profile: Profile) -> Self {
        Self { base, profile }
    }

    /// 微信风格字符串容量公式。
    ///
    /// 实测：len=36 -> cap=0x2F=47。
    fn wx_cap(len: usize) -> u64 {
        (((len as u64) + 1 + 0xF) & !0xF) - 1
    }

    /// 在微信自己的堆上分配并清零内存（与 ilink_v7.cpp 的 WxAlloc 对齐）。
    ///
    /// 不能用 Rust `std::alloc::alloc` + `mem::forget`：长串或参数缓冲如果被微信侧释放
    /// 会触发跨堆破坏，且常驻模式下每次发送都会永久泄漏宿主堆栈。
    unsafe fn wx_alloc(&self, size: usize) -> Result<usize> {
        let rva = self.profile.rva.wxmalloc;
        if rva == 0 {
            return Err(WxError::SendFailed(
                "profile.rva.wxmalloc 为 0，无法在微信堆上分配发送缓冲".into(),
            ));
        }
        let f: FnMalloc = std::mem::transmute(self.base + rva as usize);
        let p = f(size);
        if p.is_null() {
            return Err(WxError::SendFailed(format!("wxmalloc({size}) 返回空指针")));
        }
        std::ptr::write_bytes(p, 0, size);
        Ok(p as usize)
    }

    /// 检查全局 dispatcher 与 sender 是否已初始化（仅在 profile.global.verified 为 true 时执行）。
    unsafe fn check_global(&self) -> Result<()> {
        let g = &self.profile.global;
        if !g.verified || g.dispatcher_root == 0 || g.sender_offset == 0 {
            return Ok(());
        }
        let root = *((self.base + g.dispatcher_root as usize) as *const usize);
        if root == 0 {
            return Err(WxError::SendFailed(
                "全局 dispatcher 未初始化（可能微信尚未登录）".into(),
            ));
        }
        let sender = *((root + g.sender_offset as usize) as *const usize);
        if sender == 0 {
            return Err(WxError::SendFailed(
                "全局 sender 为空（微信发信模块未就绪）".into(),
            ));
        }
        let _first_qword = *(sender as *const usize);
        Ok(())
    }

    /// 往 WeixinString 里写字符串（尺寸与 SSO 参数取自 `profile.send_layout`）。
    ///
    /// 短串（< `wxstr_sso_threshold` 字节）直接内联，长串走微信 `wxmalloc` 分配堆缓冲。
    unsafe fn set_wxstr(&self, dst: usize, s: &str) -> Result<()> {
        let l = &self.profile.send_layout;
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len > WXSTR_MAX_LEN {
            return Err(WxError::SendFailed(format!(
                "字符串长度 {len} 超过上限 {WXSTR_MAX_LEN}"
            )));
        }
        std::ptr::write_bytes(dst as *mut u8, 0, l.wxstr_size);

        if len < l.wxstr_sso_threshold {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, len);
            *(dst as *mut u64).add(3) = l.wxstr_sso_cap; // +0x18
        } else {
            let cap = Self::wx_cap(len);
            let buf = self.wx_alloc((cap as usize) + 1)? as *mut u8;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, len);
            *buf.add(len) = 0;
            *(dst as *mut usize) = buf as usize;
            *(dst as *mut u64).add(3) = cap;
        }
        *(dst as *mut u64).add(2) = len as u64; // +0x10
        Ok(())
    }

    /// 读 WeixinString（校验用）。
    unsafe fn get_wxstr(&self, src: usize) -> String {
        let l = &self.profile.send_layout;
        let len = *(src as *const u64).add(2) as usize;
        let cap = *(src as *const u64).add(3);
        if len == 0 || len > WXSTR_MAX_LEN {
            return String::new();
        }
        let ptr = if cap == l.wxstr_sso_cap && len < l.wxstr_sso_threshold {
            src as *const u8
        } else if cap >= len as u64 {
            *(src as *const usize) as *const u8
        } else {
            return String::new();
        };
        if ptr.is_null() {
            return String::new();
        }
        let bytes = std::slice::from_raw_parts(ptr, len);
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// 第 1 步：调工厂造消息对象。
    unsafe fn build_object(&self) -> Result<(usize, usize)> {
        let mut out16: [usize; 2] = [0, 0];
        let f: FnFactory = std::mem::transmute(self.base + self.profile.rva.factory_a as usize);
        f(out16.as_mut_ptr());

        let (obj, blk) = (out16[0], out16[1]);
        if obj == 0 || blk == 0 {
            return Err(WxError::SendFailed("工厂返回空对象".into()));
        }

        // 校验 obj 与 block 两个虚表，双保险确认工厂返回对象布局与 profile 一致。
        let vt = *(obj as *const usize);
        let want = self.base + self.profile.vtable.message_c as usize;
        if vt != want {
            return Err(WxError::SendFailed(format!(
                "消息对象 vtable 不符: 0x{vt:X} != 0x{want:X}"
            )));
        }
        let bvt = *(blk as *const usize);
        let want_b = self.base + self.profile.vtable.block_c as usize;
        if bvt != want_b {
            return Err(WxError::SendFailed(format!(
                "消息控制块 block_c vtable 不符: 0x{bvt:X} != 0x{want_b:X}"
            )));
        }
        Ok((obj, blk))
    }

    /// 第 2 步：填收件人和正文。
    unsafe fn fill(&self, obj: usize, target: &str, text: &str) -> Result<()> {
        let p = &self.profile.r#struct;
        let l = &self.profile.send_layout;
        self.set_wxstr(obj + p.msg_receiver as usize, target)?;
        self.set_wxstr(obj + p.msg_content as usize, text)?;
        ((obj + p.msg_type as usize) as *mut usize).write(l.msg_type_value);
        ((obj + p.msg_flag_1c8 as usize) as *mut usize).write(l.msg_flag_1c8_value);

        // 回读校验
        let r = self.get_wxstr(obj + p.msg_receiver as usize);
        let c = self.get_wxstr(obj + p.msg_content as usize);
        if r != target {
            return Err(WxError::SendFailed(format!(
                "receiver 校验失败: {r:?} != {target:?}"
            )));
        }
        if c != text {
            return Err(WxError::SendFailed(format!(
                "content 校验失败: {c:?} != {text:?}"
            )));
        }
        Ok(())
    }

    /// 第 3 步：build_param1 造 A（偏移与尺寸取自 `profile.send_layout`）。
    unsafe fn build_a(&self, obj: usize, blk: usize) -> Result<usize> {
        let l = &self.profile.send_layout;
        // vec：元素 {obj, blk}，在微信堆上分配（与 ilink_v7.cpp 对齐）
        let vec_ptr = self.wx_alloc(l.vec_alloc_size)?;
        *(vec_ptr as *mut usize) = obj;
        *((vec_ptr as *mut usize).add(1)) = blk;

        // std::vector 三元组 {begin, end, cap}
        let mut vec3: [usize; 3] = [
            vec_ptr,
            vec_ptr + l.vec_elem_size,
            vec_ptr + l.vec_elem_size,
        ];

        // A 容器：尺寸与 param1 字段偏移取自 profile.send_layout
        let a_ptr = self.wx_alloc(l.a_alloc_size)?;

        let f: FnBuildParam1 =
            std::mem::transmute(self.base + self.profile.rva.build_param1 as usize);
        f(0, a_ptr, vec3.as_mut_ptr() as usize);

        // 校验 A+a_param1_offset = param1
        let p1 = *((a_ptr + l.a_param1_offset) as *const usize);
        if p1 == 0 {
            return Err(WxError::SendFailed(format!(
                "A+{:#x} 为空",
                l.a_param1_offset
            )));
        }
        let p1vt = *(p1 as *const usize);
        let want = self.base + self.profile.vtable.param1 as usize;
        if p1vt != want {
            return Err(WxError::SendFailed(format!(
                "param1 vtable 不符: 0x{p1vt:X} != 0x{want:X}"
            )));
        }

        // 校验 vector 内容：build_a 写入的就是两个指针宽度的单个元素，按固定 16 字节核对
        let vb = *((p1 + l.param1_vec_begin_offset) as *const usize);
        let ve = *((p1 + l.param1_vec_end_offset) as *const usize);
        if !is_single_vec_elem_span(vb, ve) {
            return Err(WxError::SendFailed(format!(
                "param1 vector 元素数异常: {vb:#x}..{ve:#x}"
            )));
        }
        let vobj = *(vb as *const usize);
        let vblk = *((vb as *const usize).add(1));
        if vobj != obj || vblk != blk {
            return Err(WxError::SendFailed("param1 vector 内容不符".into()));
        }

        Ok(a_ptr)
    }

    /// 第 4 步：派发。
    unsafe fn dispatch(&self, a_ptr: usize) -> Result<u64> {
        let l = &self.profile.send_layout;
        // 三个全零 holder，以及 res / aux / src32 均走微信 wxmalloc，避免跨堆释放或常驻泄漏。
        let h0 = self.wx_alloc(l.holder_alloc_size)?;
        let h1 = self.wx_alloc(l.holder_alloc_size)?;
        let h2 = self.wx_alloc(l.holder_alloc_size)?;
        let res = self.wx_alloc(l.res_alloc_size)?;
        let aux = self.wx_alloc(l.aux_alloc_size)?;
        let src32 = self.wx_alloc(l.src32_alloc_size)?;

        let f: FnDispatch =
            std::mem::transmute(self.base + self.profile.rva.dispatch_52f0 as usize);
        let ret = f(a_ptr, res, h0, h1, h2, aux, src32, 0);

        let seq = *(res as *const u64);
        let _ = ret;
        Ok(seq)
    }

    /// 完整发送流程。
    pub fn send(&self, target: &str, text: &str) -> Result<u64> {
        if target.is_empty() {
            return Err(WxError::SendFailed("target 为空".into()));
        }
        if text.is_empty() {
            return Err(WxError::SendFailed("text 为空".into()));
        }
        if target.len() > WXSTR_MAX_LEN {
            return Err(WxError::SendFailed(format!(
                "target 长度 {} 超过上限 {WXSTR_MAX_LEN}",
                target.len()
            )));
        }
        if text.len() > WXSTR_MAX_LEN {
            return Err(WxError::SendFailed(format!(
                "text 长度 {} 超过上限 {WXSTR_MAX_LEN}",
                text.len()
            )));
        }
        if !self.profile.global.verified {
            return Err(WxError::SendFailed(format!(
                "profile {} 的 [global].verified = false（发送链路未经真机验证），已拒绝发送",
                self.profile.meta.weixin_version
            )));
        }
        self.profile.validate_send()?;

        unsafe {
            self.check_global()?;
            let (obj, blk) = self.build_object()?;
            self.fill(obj, target, text)?;
            let a = self.build_a(obj, blk)?;
            self.dispatch(a)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Global, Meta, Rva, SendLayout, Sqlite, StructOffsets, Vtable};

    #[test]
    fn wx_cap_matches_msvc_string_growth() {
        assert_eq!(Sender::wx_cap(16), 31);
        assert_eq!(Sender::wx_cap(36), 47);
    }

    #[test]
    fn send_rejects_unverified_global_before_deref() {
        let profile = Profile {
            meta: Meta {
                weixin_version: "4.2.0.52".into(),
                dll_size: 1,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 1,
                wxmalloc: 2,
                build_param1: 3,
                dispatch_52f0: 4,
                prep_5060: 0,
                send_message: 0,
                create_param2: 0,
                copy_param2: 0,
            },
            vtable: Vtable {
                param1: 1,
                message_c: 2,
                block_c: 3,
            },
            global: Global {
                dispatcher_root: 0x100,
                sender_offset: 0x310,
                verified: false,
            },
            sqlite: Sqlite::default(),
            r#struct: StructOffsets {
                msg_receiver: 0xB0,
                msg_content: 0x710,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: SendLayout::default(),
            qt: Default::default(),
            recall: Default::default(),
            ui_enhance: Default::default(),
        };
        let s = Sender::new(0, profile);
        let err = s.send("filehelper", "hi").unwrap_err();
        assert!(
            matches!(err, WxError::SendFailed(ref m) if m.contains("verified")),
            "got {err:?}"
        );
    }

    #[test]
    fn send_rejects_oversized_text_before_deref() {
        let profile = Profile {
            meta: Meta {
                weixin_version: "4.1.15.56".into(),
                dll_size: 1,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 1,
                wxmalloc: 2,
                build_param1: 3,
                dispatch_52f0: 4,
                prep_5060: 0,
                send_message: 0,
                create_param2: 0,
                copy_param2: 0,
            },
            vtable: Vtable {
                param1: 1,
                message_c: 2,
                block_c: 3,
            },
            global: Global {
                dispatcher_root: 0x100,
                sender_offset: 0x310,
                verified: true,
            },
            sqlite: Sqlite::default(),
            r#struct: StructOffsets {
                msg_receiver: 0xB0,
                msg_content: 0x710,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: SendLayout::default(),
            qt: Default::default(),
            recall: Default::default(),
            ui_enhance: Default::default(),
        };
        let s = Sender::new(0, profile);
        let big = "a".repeat(WXSTR_MAX_LEN + 1);
        let err = s.send("filehelper", &big).unwrap_err();
        assert!(
            matches!(err, WxError::SendFailed(ref m) if m.contains("超过上限")),
            "got {err:?}"
        );
    }

    #[test]
    fn send_rejects_unconfigured_zero_offsets_before_deref() {
        let profile = Profile {
            meta: Meta {
                weixin_version: "test".into(),
                dll_size: 1,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 0,
                wxmalloc: 0,
                build_param1: 0,
                dispatch_52f0: 0,
                prep_5060: 0,
                send_message: 0,
                create_param2: 0,
                copy_param2: 0,
            },
            vtable: Vtable::default(),
            global: Global {
                verified: true,
                ..Global::default()
            },
            sqlite: Sqlite::default(),
            r#struct: StructOffsets::default(),
            send_layout: SendLayout::default(),
            qt: Default::default(),
            recall: Default::default(),
            ui_enhance: Default::default(),
        };
        let s = Sender::new(0, profile);
        let err = s.send("filehelper", "hi").unwrap_err();
        assert!(matches!(err, WxError::SendFailed(_)), "got {err:?}");
    }

    #[test]
    fn single_vec_elem_span_is_fixed_16_bytes() {
        assert!(is_single_vec_elem_span(0x1000, 0x1010));
        assert!(
            !is_single_vec_elem_span(0x1000, 0x1000),
            "空区间不是 1 个元素"
        );
        assert!(
            !is_single_vec_elem_span(0x1010, 0x1000),
            "反向区间不能下溢通过"
        );
        assert!(
            !is_single_vec_elem_span(0x1000, 0x1020),
            "32 字节是 2 个元素"
        );
        assert!(!is_single_vec_elem_span(0, usize::MAX));
    }

    #[test]
    fn send_rejects_abi_mutations_before_any_pointer_deref() {
        let base = Profile {
            meta: Meta {
                weixin_version: "4.2.1.57".into(),
                dll_size: 211_900_976,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 1,
                wxmalloc: 2,
                build_param1: 3,
                dispatch_52f0: 4,
                prep_5060: 0,
                send_message: 0,
                create_param2: 0,
                copy_param2: 0,
            },
            vtable: Vtable {
                param1: 1,
                message_c: 2,
                block_c: 3,
            },
            global: Global {
                dispatcher_root: 0x100,
                sender_offset: 0x310,
                verified: true,
            },
            sqlite: Sqlite::default(),
            r#struct: StructOffsets {
                msg_receiver: 0xB0,
                msg_content: 0x710,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: SendLayout::default(),
            qt: Default::default(),
            recall: Default::default(),
            ui_enhance: Default::default(),
        };
        assert!(base.validate_send().is_ok(), "基线 profile 必须合法");

        let mutations: [fn(&mut Profile); 6] = [
            |p| p.send_layout.wxstr_size = 0x40,
            |p| p.send_layout.wxstr_sso_cap = 31,
            |p| p.send_layout.vec_elem_size = 32,
            |p| p.send_layout.param1_vec_begin_offset = usize::MAX,
            |p| p.r#struct.msg_type = p.r#struct.msg_receiver,
            |p| p.r#struct.msg_content = 0x100000,
        ];

        for (i, mutate) in mutations.into_iter().enumerate() {
            let mut m = base.clone();
            mutate(&mut m);
            // base 指针故意传 0：validate_send 若漏拦就会在 unsafe 段解引用崩溃，
            // 能返回 Err 即证明在触碰任何宿主/微信内存前完成拦截。
            let err = Sender::new(0, m).send("filehelper", "hi").unwrap_err();
            assert!(
                matches!(err, WxError::SendFailed(_)),
                "第 {i} 个变异 got {err:?}"
            );
        }
    }
}
