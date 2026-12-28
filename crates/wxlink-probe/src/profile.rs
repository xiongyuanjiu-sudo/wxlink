//! RVA profile —— 版本适配的唯一入口。
//!
//! ## 为什么要有这个文件
//!
//! 旧代码把 RVA 常量抄在 5 个 .cpp 里：
//!
//! ```text
//! ilink_v7.cpp                 RVA_FACTORY_A = 0x709160;
//! 06-send-v3-objectfactory.cpp RVA_FACTORY_A = 0x709160;
//! ilink_v6.cpp                 RVA_FACTORY_A = 0x709160;
//! ```
//!
//! 适配新版本要改 5 处，漏一处就静默出错。现在收敛成一个 toml。
//!
//! ## 实测：RVA 跨版本不稳定
//!
//! | 函数 | 4.1.15.56 | 4.1.15.53 | 4.1.10.27 |
//! |---|---|---|---|
//! | send_message | 0x19E5F00 | 偏移 | 偏移 |
//! | factory_a | 0x709160 | 偏移 | 偏移 |
//! | create_param2 | 0xF910 | **相同** | 偏移 |
//!
//! 连 26KB 的补丁版都会偏移，所以**必须按版本给 profile**，不能自动推断。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::{Result, WxError};

/// 一个版本的完整 RVA 表。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Profile {
    pub meta: Meta,
    pub rva: Rva,
    #[serde(default)]
    pub vtable: Vtable,
    #[serde(default)]
    pub global: Global,
    #[serde(default)]
    pub sqlite: Sqlite,
    #[serde(default)]
    pub r#struct: StructOffsets,
    #[serde(default)]
    pub send_layout: SendLayout,
    #[serde(default)]
    pub qt: QtProfile,
    #[serde(default)]
    pub recall: RecallProfile,
    #[serde(default)]
    pub ui_enhance: UiEnhanceProfile,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Meta {
    pub weixin_version: String,
    pub dll_size: u64,
    pub dll_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Rva {
    pub factory_a: u64,
    pub wxmalloc: u64,
    pub build_param1: u64,
    pub dispatch_52f0: u64,
    #[serde(default)]
    pub prep_5060: u64,
    #[serde(default)]
    pub send_message: u64,
    #[serde(default)]
    pub create_param2: u64,
    #[serde(default)]
    pub copy_param2: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Vtable {
    #[serde(default)]
    pub param1: u64,
    #[serde(default)]
    pub message_c: u64,
    #[serde(default)]
    pub block_c: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Global {
    #[serde(default)]
    pub dispatcher_root: u64,
    #[serde(default)]
    pub sender_offset: u64,
    /// 该全局偏移是否已实测验证（未验证的版本禁止解引用未校验的旧版全局指针）
    #[serde(default)]
    pub verified: bool,
}

/// `sqlite3_api_routines` 表内各函数槽位索引（默认对应 SQLite 3.27.2 标准布局）。
/// 若未来微信升级 SQLite 大版本导致槽位变化，可直接在 profile 的 `[sqlite.slots]` 中覆写。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SqliteApiSlots {
    pub errcode: usize,
    pub errmsg: usize,
    pub prepare: usize,
    pub step: usize,
    pub finalize: usize,
    pub blob: usize,
    pub bytes: usize,
    pub column_type: usize,
    pub column_int64: usize,
    pub column_text: usize,
    pub column_name: usize,
    pub column_count: usize,
    pub column_double: usize,
}

impl Default for SqliteApiSlots {
    fn default() -> Self {
        Self {
            errcode: 52,
            errmsg: 53,
            prepare: 72,
            step: 94,
            finalize: 57,
            blob: 19,
            bytes: 20,
            column_type: 38,
            column_int64: 29,
            column_text: 33,
            column_name: 30,
            column_count: 22,
            column_double: 27,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Sqlite {
    #[serde(default)]
    pub api_table: u64,
    #[serde(default)]
    pub sqlite3_vfs: u64,
    #[serde(default)]
    pub slots: SqliteApiSlots,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StructOffsets {
    #[serde(default)]
    pub msg_receiver: u64,
    #[serde(default)]
    pub msg_content: u64,
    #[serde(default)]
    pub msg_type: u64,
    #[serde(default)]
    pub msg_flag_1c8: u64,
}

/// 发送链路内部对象尺寸、SSO 字符串布局与容器偏移（可选 `[send_layout]` 段）。
/// 现有 profile 不写此段时沿用已实测的微信 4.x 布局默认值；未来版本变动时仅需改 TOML。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SendLayout {
    pub wxstr_size: usize,
    pub wxstr_sso_cap: u64,
    pub wxstr_sso_threshold: usize,
    pub vec_alloc_size: usize,
    pub vec_elem_size: usize,
    pub a_alloc_size: usize,
    pub a_param1_offset: usize,
    pub param1_vec_begin_offset: usize,
    pub param1_vec_end_offset: usize,
    pub holder_alloc_size: usize,
    pub res_alloc_size: usize,
    pub aux_alloc_size: usize,
    pub src32_alloc_size: usize,
    pub msg_type_value: usize,
    pub msg_flag_1c8_value: usize,
}

impl Default for SendLayout {
    fn default() -> Self {
        Self {
            wxstr_size: 0x20,
            wxstr_sso_cap: 0xF,
            wxstr_sso_threshold: 16,
            vec_alloc_size: 0x20,
            vec_elem_size: 16,
            a_alloc_size: 0x80,
            a_param1_offset: 0x38,
            param1_vec_begin_offset: 0x08,
            param1_vec_end_offset: 0x10,
            holder_alloc_size: 0x40,
            res_alloc_size: 0x40,
            aux_alloc_size: 0x20,
            src32_alloc_size: 0x40,
            msg_type_value: 1,
            msg_flag_1c8_value: 1,
        }
    }
}

/// Qt 5.15 元对象与控件调用地址（独立 `[qt]` 段，独立 `verified` 门禁）。
///
/// 仅允许标准 `LoadLibrary` 模式下投递到 GUI 线程调用；所有偏移均由 moc 元数据、
/// 虚表与字符串交叉引用离线交叉验证，不依赖已被擦除类名的 RTTI。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct QtProfile {
    pub verified: bool,
    pub qcore_self_global: u64,
    pub qapp_vtable: u64,
    /// 可选的派生应用类虚表（如微信 `mmui::WeChatApplication` 覆写后的主虚表）；0 表示无额外值。
    pub qapp_extra_vtable: u64,
    pub invoke_method_fn: u64,
    pub operator_new: u64,
    pub operator_delete: u64,
    pub qstring_from_utf8: u64,
    /// QArrayData::allocate(objectSize, alignment, capacity, options) -> Data*（用于直接构造 UTF-16 QString）。
    pub qarray_data_alloc: u64,
    pub qstring_dealloc: u64,
    pub qarray_null_header: u64,
    pub vec_dealloc: u64,
    pub qwidget_smc: u64,
    pub qobject_smc: u64,
    pub qwidget_prop_geometry: u64,
    pub qwidget_prop_window_title: u64,
    pub qwidget_prop_visible: u64,
    pub qwidget_prop_style_sheet: u64,
    pub widgets_enum_a: u64,
    pub widgets_enum_b: u64,
    pub qlabel_ctor: u64,
    pub qlabel_set_text: u64,
    pub qobject_set_object_name: u64,
    pub qwidget_set_parent: u64,
    pub qwidget_set_geometry: u64,
    pub qwidget_set_visible: u64,
    pub xtextview_smc: u64,
    pub deferred_event_ctor: u64,
    pub post_event: u64,
    pub parent_dptr_offset: u64,
}

/// 防撤回下行 Call-site `E8` 目标改写参数（独立 `[recall]` 段，独立 `verified` 门禁）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct RecallProfile {
    pub verified: bool,
    pub call_site_rva: u64,
    pub target_fn_rva: u64,
    pub expected_call_hex: String,
    pub newmsgid_offset: u64,
    pub session_offset: u64,
    pub ret_value: u64,
    /// 可选：结构体内指向原始 revokemsg XML（NUL 结尾 C 字符串）的 char* 字段偏移；0 表示走 newmsgid/session 直接偏移模式。
    pub xml_ptr_offset: u64,
    /// 通道2 主动拦截总开关（默认 false 守住默认零 hook；开启才由桥接拉起标准常驻并安装单点 E8 拦截）。
    pub enabled: bool,
    /// 全量拦截所有会话（默认 true）；false 时仅用非空 `filter_session` 收窄到单个会话。
    pub all_sessions: bool,
    /// 可选单会话过滤（仅 `all_sessions=false` 时生效）；全量模式下忽略。
    pub filter_session: String,
    /// dry-run 探针演练（只记录不真拦）；默认 false。
    pub dry_run: bool,
    pub badge_enabled: bool,
    pub badge_text: String,
    /// 桥接心跳超时毫秒数（默认 5000；0 = 禁用心跳超时自卸，仍保留 owner 进程句柄自卸）。
    /// 桥接轮询 `drain` 即续心跳；只要宿主活着心跳不断，无人撤回也一直值守。
    /// 超时未收到心跳且（E8 已安装或本体增强桥接心跳已武装）时，payload 泵自动清标签、还原 E8 并自卸 DLL。与「有没有撤回事件」无关。
    pub heartbeat_timeout_ms: u64,
}

impl Default for RecallProfile {
    fn default() -> Self {
        Self {
            verified: false,
            call_site_rva: 0,
            target_fn_rva: 0,
            expected_call_hex: String::new(),
            newmsgid_offset: 0,
            session_offset: 0,
            ret_value: 1,
            xml_ptr_offset: 0,
            enabled: false,
            all_sessions: true,
            filter_session: String::new(),
            dry_run: false,
            badge_enabled: true,
            badge_text: "已防撤回".to_string(),
            heartbeat_timeout_ms: 5000,
        }
    }
}

/// 微信本体增强绘制策略（profile `[ui_enhance]`，全部纯策略键、无任何 RVA/偏移）。
///
/// 复用 `[qt]` 已验证的标准 Qt 函数表在消息行旁贴原生 `QLabel`（零 hook、纯 Qt 对象）；
/// 标签内容（精确到秒的发送时间、发送者 wxid、群主/群管理员身份、可选昵称）由宿主
/// 用零注入只读快照计算后经 `QtSyncEnhance` 下发，payload 不读数据库。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct UiEnhanceProfile {
    /// 本体增强绘制总开关（默认 false：开启后才绘制叠加标签）。
    pub enabled: bool,
    /// 绘制精确到秒的发送时间 `HH:MM:SS`（默认 true）。
    pub show_seconds: bool,
    /// 绘制发送者 wxid（默认 true；自己发的显示本机 wxid）。
    pub show_sender_wxid: bool,
    /// 绘制群聊身份标签（`群主` / `群管理`，私聊不画此项，默认 true）。
    pub show_group_role: bool,
    /// 额外绘制发送者显示昵称/备注（默认 false，避免群聊与自带昵称重复）。
    pub show_sender_name: bool,
    /// 标签位置：`beside_bubble`（气泡外侧并排，默认）或 `below_bubble`（气泡正下方，空间不足自动回退并排）。
    pub placement: String,
}

impl Default for UiEnhanceProfile {
    fn default() -> Self {
        Self {
            enabled: false,
            show_seconds: true,
            show_sender_wxid: true,
            show_group_role: true,
            show_sender_name: false,
            placement: "beside_bubble".to_string(),
        }
    }
}

impl UiEnhanceProfile {
    /// 是否实际需要绘制任何内容（总开关开且至少一项内容开启）。
    pub fn active(&self) -> bool {
        self.enabled
            && (self.show_seconds
                || self.show_sender_wxid
                || self.show_group_role
                || self.show_sender_name)
    }

    pub fn validate_fields(&self) -> Result<()> {
        if self.placement != "beside_bubble" && self.placement != "below_bubble" {
            return Err(WxError::Other(
                "profile [ui_enhance].placement 只能是 beside_bubble 或 below_bubble".to_string(),
            ));
        }
        Ok(())
    }
}

impl QtProfile {
    pub fn validate_fields(&self) -> Result<()> {
        let missing = [
            ("qt.qcore_self_global", self.qcore_self_global),
            ("qt.qapp_vtable", self.qapp_vtable),
            ("qt.invoke_method_fn", self.invoke_method_fn),
            ("qt.operator_new", self.operator_new),
            ("qt.operator_delete", self.operator_delete),
            ("qt.qstring_from_utf8", self.qstring_from_utf8),
            ("qt.qstring_dealloc", self.qstring_dealloc),
            ("qt.qarray_null_header", self.qarray_null_header),
            ("qt.vec_dealloc", self.vec_dealloc),
            ("qt.qwidget_smc", self.qwidget_smc),
            ("qt.qobject_smc", self.qobject_smc),
            ("qt.widgets_enum_a", self.widgets_enum_a),
            ("qt.widgets_enum_b", self.widgets_enum_b),
            ("qt.qlabel_ctor", self.qlabel_ctor),
            ("qt.qlabel_set_text", self.qlabel_set_text),
            ("qt.qobject_set_object_name", self.qobject_set_object_name),
            ("qt.qwidget_set_parent", self.qwidget_set_parent),
            ("qt.qwidget_set_geometry", self.qwidget_set_geometry),
            ("qt.qwidget_set_visible", self.qwidget_set_visible),
            ("qt.xtextview_smc", self.xtextview_smc),
            ("qt.deferred_event_ctor", self.deferred_event_ctor),
            ("qt.post_event", self.post_event),
        ]
        .into_iter()
        .filter(|(_, v)| *v == 0)
        .map(|(k, _)| k)
        .collect::<Vec<_>>();
        if !missing.is_empty() || self.parent_dptr_offset == 0 {
            let mut m = missing;
            if self.parent_dptr_offset == 0 {
                m.push("qt.parent_dptr_offset");
            }
            return Err(WxError::Other(format!(
                "profile [qt] 缺少 Qt 调用的非零偏移: {} —— 当前微信版本未完成 Qt 适配",
                m.join(", ")
            )));
        }
        Ok(())
    }

    pub fn ensure_verified(&self) -> Result<()> {
        self.validate_fields()?;
        if !self.verified {
            return Err(WxError::Other(
                "profile [qt].verified = false（Qt UI 调用未经真机验证），已拒绝执行 —— 需先完成 M1 只读验证并置 verified = true"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

impl RecallProfile {
    pub fn expected_call_bytes(&self) -> Result<[u8; 5]> {
        let mut out = [0u8; 5];
        let mut n = 0usize;
        // 畸形 profile 可能塞入几十 MB 字符串；错误只带字节数与 32 字符预览（不用 Debug 转义，
        // 避免控制字符转义放大），保证单条错误稳定在 300 字节以内，不再经 JSON 多层复制膨胀。
        let preview = self.expected_call_hex.chars().take(32).collect::<String>();
        for tok in self.expected_call_hex.split_whitespace() {
            if n >= 5 {
                return Err(WxError::Other(format!(
                    "profile [recall].expected_call_hex 超 5 字节（长 {} 字节，预览「{preview}」）",
                    self.expected_call_hex.len()
                )));
            }
            out[n] = u8::from_str_radix(tok.trim(), 16).map_err(|e| {
                let tok_preview = tok.chars().take(16).collect::<String>();
                WxError::Other(format!(
                    "profile [recall].expected_call_hex 非法 hex token「{tok_preview}」: {e}"
                ))
            })?;
            n += 1;
        }
        if n != 5 || out[0] != 0xE8 {
            return Err(WxError::Other(format!(
                "profile [recall].expected_call_hex 须为 5 字节 E8 指令（长 {} 字节，预览「{preview}」）",
                self.expected_call_hex.len()
            )));
        }
        Ok(out)
    }

    pub fn validate_fields(&self) -> Result<()> {
        if self.call_site_rva < 0x1000
            || self.target_fn_rva < 0x1000
            || self.call_site_rva >= 0x7bf5000
            || self.target_fn_rva >= 0x7bf5000
            || self.newmsgid_offset == 0
            || self.session_offset == 0
            || self.newmsgid_offset >= 0x1000
            || self.session_offset >= 0x1000
        {
            return Err(WxError::Other(
                "profile [recall] RVA 或结构体偏移不合法（超出预期 .text/结构范围）".to_string(),
            ));
        }
        if self.filter_session.trim().len() > 64 {
            return Err(WxError::Other(
                "profile [recall].filter_session 超过 64 字节上限".to_string(),
            ));
        }
        if self.badge_enabled && self.badge_text.trim().is_empty() {
            return Err(WxError::Other(
                "profile [recall].badge_enabled=true 时 badge_text 不能为空".to_string(),
            ));
        }
        if self.badge_text.chars().count() > 64 {
            return Err(WxError::Other(
                "profile [recall].badge_text 超过 64 字上限".to_string(),
            ));
        }
        if self.heartbeat_timeout_ms != 0 && !(2_000..=60_000).contains(&self.heartbeat_timeout_ms)
        {
            return Err(WxError::Other(
                "profile [recall].heartbeat_timeout_ms 必须为 0（禁用心跳超时自卸）或 2000..=60000 毫秒"
                    .to_string(),
            ));
        }
        let exp = self.expected_call_bytes()?;
        let rel = i32::from_le_bytes([exp[1], exp[2], exp[3], exp[4]]) as i64;
        let computed = self.call_site_rva as i64 + 5 + rel;
        if computed != self.target_fn_rva as i64 {
            return Err(WxError::Other(format!(
                "profile [recall] expected_call_hex 的 rel32 指向 0x{:X}，与 target_fn_rva 0x{:X} 不一致",
                computed, self.target_fn_rva
            )));
        }
        Ok(())
    }

    pub fn ensure_verified(&self) -> Result<()> {
        self.validate_fields()?;
        if !self.verified {
            return Err(WxError::Other(
                "profile [recall].verified = false（Call-site 防撤回改写未经真机验证），已拒绝安装"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

impl Profile {
    /// 校验基础元数据与 SQLite 相关 RVA 非零（注入后执行 SQL 的最低前提）。
    pub fn validate_sqlite(&self) -> Result<()> {
        if self.meta.dll_size == 0 || self.sqlite.api_table == 0 || self.sqlite.sqlite3_vfs == 0 {
            return Err(WxError::Other(format!(
                "profile {} 缺少必要的 SQLite RVA（dll_size/api_table/sqlite3_vfs 为 0）",
                self.meta.weixin_version
            )));
        }
        // api_table（.rdata 函数指针表）与 sqlite3_vfs（.data 结构体）都是直接加到模块基址上的 RVA，
        // 必须落在 Weixin.dll 映像内（< dll_size）。现有 4 个真实 profile 中 api_table 最大
        // 0xA0E3260（约 168.7MB）、sqlite3_vfs 最大 0xC0DE060（约 202.4MB），均小于 dll_size
        // （4 个真实值最小约 204.2MB）；超出映像即说明 RVA 张冠李戴，读表必越界。
        if self.sqlite.api_table >= self.meta.dll_size
            || self.sqlite.sqlite3_vfs >= self.meta.dll_size
        {
            return Err(WxError::Other(format!(
                "profile {} 的 sqlite.api_table/sqlite3_vfs 超出 Weixin.dll 映像范围（须 < dll_size {}）",
                self.meta.weixin_version, self.meta.dll_size
            )));
        }
        // data/conn.rs 用 (table + idx * 8) 读函数指针：槽位限 < 512 保证 idx*8 不回绕且落在表头 4KB 内。
        // SQLite 3.27.2 默认 13 个槽位最大为 step=94（现有 profile 未覆写 slots，全用默认值），
        // 0 槽位原代码未拒且偏移 0 不回绕，这里同样允许，不乱拒合法配置。
        let s = &self.sqlite.slots;
        let slots_ok = [
            s.errcode,
            s.errmsg,
            s.prepare,
            s.step,
            s.finalize,
            s.blob,
            s.bytes,
            s.column_type,
            s.column_int64,
            s.column_text,
            s.column_name,
            s.column_count,
            s.column_double,
        ]
        .into_iter()
        .all(|idx| idx < 512);
        if !slots_ok {
            return Err(WxError::Other(format!(
                "profile {} 的 sqlite.slots 槽位越界（须全部 < 512）",
                self.meta.weixin_version
            )));
        }
        Ok(())
    }

    /// 校验发送链路需要的 RVA、虚表、结构体偏移及内部布局是否齐全合法，防止空指针/越界踩坏微信内存。
    pub fn validate_send(&self) -> Result<()> {
        let missing = [
            ("rva.factory_a", self.rva.factory_a),
            ("rva.wxmalloc", self.rva.wxmalloc),
            ("rva.build_param1", self.rva.build_param1),
            ("rva.dispatch_52f0", self.rva.dispatch_52f0),
            ("vtable.message_c", self.vtable.message_c),
            ("vtable.block_c", self.vtable.block_c),
            ("vtable.param1", self.vtable.param1),
            ("struct.msg_receiver", self.r#struct.msg_receiver),
            ("struct.msg_content", self.r#struct.msg_content),
            ("struct.msg_type", self.r#struct.msg_type),
            ("struct.msg_flag_1c8", self.r#struct.msg_flag_1c8),
        ]
        .into_iter()
        .filter(|(_, v)| *v == 0)
        .map(|(k, _)| k)
        .collect::<Vec<_>>();

        if !missing.is_empty() {
            return Err(WxError::SendFailed(format!(
                "profile {} 缺少发送所需的非零偏移: {} —— 请先完成当前微信版本的 RVA 适配",
                self.meta.weixin_version,
                missing.join(", ")
            )));
        }

        let l = &self.send_layout;
        // send.rs 写死了原生 WeixinString ABI（0x20 字节、cap < 16 走内联 SSO）：
        // set_wxstr 按 wxstr_size 调 write_bytes 清零，误配大于 0x20 会抹掉消息对象相邻字段；
        // 若 wxstr_sso_cap >= 16，原生析构会把内联字符串前 8 字节当堆指针 free，触发
        // fast-fail 0xC0000374（int 0x29 不经 SEH，直接杀掉微信进程）。
        // build_a 每元素固定写 {obj, blk} 两个 usize 共 16 字节，vec_alloc_size 至少容得下它。
        let ptr_size = std::mem::size_of::<usize>();
        if l.wxstr_size != 0x20
            || l.wxstr_sso_cap >= 16
            || l.wxstr_sso_threshold == 0
            || l.wxstr_sso_threshold > 16
            || l.vec_elem_size != 16
            || l.vec_alloc_size < 16
            || l.a_param1_offset
                .checked_add(ptr_size)
                .is_none_or(|end| end > l.a_alloc_size)
            || l.param1_vec_begin_offset >= 0x1000
            || l.param1_vec_end_offset >= 0x1000
            || l.param1_vec_end_offset.checked_add(ptr_size).is_none()
            || l.param1_vec_begin_offset
                .checked_add(ptr_size)
                .is_none_or(|min_end| l.param1_vec_end_offset < min_end)
            || l.holder_alloc_size == 0
            || l.res_alloc_size < std::mem::size_of::<u64>()
            || l.aux_alloc_size == 0
            || l.src32_alloc_size == 0
        {
            return Err(WxError::SendFailed(format!(
                "profile {} 的 [send_layout] 布局参数不合法，已拒绝发送",
                self.meta.weixin_version
            )));
        }

        // fill() 对消息对象按固定宽度写 4 个字段：两个 WeixinString（0x20/0x20 字节）与
        // 两个 usize（8/8 字节）。限制偏移 < 0x1000（4 个真实 profile 均在 0xB0..=0x778 之间）
        // 且写入区间两两不重叠，防止误配 msg_type 覆盖字符串头导致原生析构崩溃。
        let p = &self.r#struct;
        let fields = [
            (p.msg_receiver, 0x20u64),
            (p.msg_content, 0x20u64),
            (p.msg_type, 8u64),
            (p.msg_flag_1c8, 8u64),
        ];
        let mut ranges = [(0u64, 0u64); 4];
        for (slot, (off, width)) in ranges.iter_mut().zip(fields) {
            let Some(end) = off
                .checked_add(width)
                .filter(|end| off < 0x1000 && *end <= 0x1000)
            else {
                return Err(WxError::SendFailed(format!(
                    "profile {} 的 [struct] 字段偏移超出 0x1000 可读范围或加法溢出",
                    self.meta.weixin_version
                )));
            };
            *slot = (off, end);
        }
        for (idx, &(a_start, a_end)) in ranges.iter().enumerate() {
            for &(b_start, b_end) in &ranges[idx + 1..] {
                if a_start < b_end && b_start < a_end {
                    return Err(WxError::SendFailed(format!(
                        "profile {} 的 [struct] 消息字段写入区间重叠，已拒绝发送",
                        self.meta.weixin_version
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 所有已加载的 profile，按版本索引。
#[derive(Debug, Clone, Default)]
pub struct ProfileSet {
    by_version: BTreeMap<String, Profile>,
}

impl ProfileSet {
    /// 从目录加载所有 `*.toml`。单个文件解析失败只告警，不影响其他。
    pub fn load_dir(dir: &Path) -> Result<Self> {
        let mut set = ProfileSet::default();
        if !dir.is_dir() {
            return Err(WxError::Other(format!(
                "profile 目录不存在: {}（应该包含 4.1.15.56.toml 这类文件）",
                dir.display()
            )));
        }
        let rd = std::fs::read_dir(dir).map_err(|e| WxError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?;
        // read_dir 顺序随文件系统与目录碎片状态变化；先按路径排序再插入，重复版本固定保留
        // 字典序第一份，避免两次 load_dir 因遍历顺序不同而随机选中不同文件。
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        paths.sort();

        for p in paths {
            match Self::load_file(&p) {
                Ok(prof) => {
                    // 文件名 <version>.toml 必须与内部 meta.weixin_version 一致，防止改名文件
                    // 张冠李戴（例如把旧版 RVA 改名成新版文件名后按版本号命中）。
                    if p.file_stem().and_then(|s| s.to_str())
                        != Some(prof.meta.weixin_version.as_str())
                    {
                        tracing::warn!(profile = %p.display(),
                                       version = %prof.meta.weixin_version,
                                       "跳过文件名与 meta.weixin_version 不一致的 profile");
                        continue;
                    }
                    if set.by_version.contains_key(&prof.meta.weixin_version) {
                        tracing::warn!(profile = %p.display(),
                                       version = %prof.meta.weixin_version,
                                       "跳过重复 weixin_version 的 profile（保留路径排序靠前者）");
                        continue;
                    }
                    tracing::debug!(profile = %p.display(),
                                    version = %prof.meta.weixin_version,
                                    "loaded profile");
                    set.by_version
                        .insert(prof.meta.weixin_version.clone(), prof);
                }
                Err(e) => {
                    tracing::warn!(profile = %p.display(), error = %e,
                                   "跳过无法解析的 profile");
                }
            }
        }
        if set.by_version.is_empty() {
            return Err(WxError::Other(format!(
                "{} 里没有任何可用的 profile",
                dir.display()
            )));
        }
        Ok(set)
    }

    pub fn load_file(path: &Path) -> Result<Profile> {
        // 先查文件大小再读全文：伪造的超大 .toml 若在注入后被 read_to_string 一次性读入，
        // 会在微信进程内分配巨型 String 撑爆内存；空文件也不可能是合法 profile，提前拒绝。
        let md = std::fs::metadata(path).map_err(|e| WxError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        let size = md.len();
        const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;
        if size == 0 || size > MAX_PROFILE_BYTES {
            return Err(WxError::Other(format!(
                "profile 文件大小 {size} 字节不合法（应为 1..={MAX_PROFILE_BYTES} 字节，空文件或超过 4 MiB 已拒绝）: {}",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(path).map_err(|e| WxError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        toml::from_str(&text)
            .map_err(|e| WxError::Other(format!("profile 解析失败 {}: {e}", path.display())))
    }

    /// 按 DLL 大小 + SHA256 精确匹配。
    ///
    /// **不做"差不多"的匹配** —— RVA 错一个字节就会崩微信，
    /// 宁可明确报错让用户去适配，也不猜。
    pub fn find(&self, dll_size: u64, dll_sha256: &str) -> Option<&Profile> {
        self.by_version.values().find(|p| {
            p.meta.dll_size == dll_size && p.meta.dll_sha256.eq_ignore_ascii_case(dll_sha256)
        })
    }

    /// 只按 DLL 大小匹配（不算 SHA256）。
    ///
    /// # 为什么需要这个
    ///
    /// payload 跑在微信进程里，为了不拖慢注入刻意跳过 200MB 的 SHA256。
    /// 但 `only()` 在装了多个版本 profile 后会直接失败 ——
    /// 明明大小已经能区分，却因为"不唯一"而拒绝工作。
    ///
    /// 这里只比大小，且要求**唯一命中**：两个版本碰巧同样大就返回 None，
    /// 让上层明确报错，而不是赌一个。
    pub fn find_by_size(&self, dll_size: u64) -> Option<Profile> {
        let mut it = self
            .by_version
            .values()
            .filter(|p| p.meta.dll_size == dll_size);
        let first = it.next()?;
        if it.next().is_some() {
            return None; // 大小撞车，无法区分
        }
        Some(first.clone())
    }

    /// 按版本号精确读取（供 payload 按宿主已校验版本提取）。
    pub fn find_by_version(&self, version: &str) -> Option<Profile> {
        self.by_version.get(version).cloned()
    }

    /// 只有一个 profile 时返回它。多个时返回 None（避免歧义）。
    pub fn only(&self) -> Option<Profile> {
        if self.by_version.len() == 1 {
            self.by_version.values().next().cloned()
        } else {
            None
        }
    }

    pub fn known_versions(&self) -> Vec<String> {
        self.by_version.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.by_version.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_version.is_empty()
    }
}

/// 基于 `(path, size, modified)` 的轻量 SHA-256 摘要缓存（`profile.rs` 与 `wechat.rs` 共用）。
#[derive(Debug, Default)]
pub struct FileDigestCache {
    inner: Mutex<Option<CachedFileDigest>>,
}

#[derive(Debug, Clone)]
struct CachedFileDigest {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    sha256: String,
}

impl FileDigestCache {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// 获取文件的 `(len, uppercase_sha256)`，文件元信息未变时复用缓存。
    pub fn get_or_hash(&self, path: &Path) -> Result<(u64, String)> {
        let md = std::fs::metadata(path).map_err(|e| WxError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        let size = md.len();
        let modified = md.modified().ok();
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .filter(|c| c.path == path && c.size == size && c.modified == modified)
            .map(|c| c.sha256.clone())
        {
            return Ok((size, hit));
        }

        let sha256 = sha256_of_file(path)?;
        *self.inner.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedFileDigest {
            path: path.to_path_buf(),
            size,
            modified,
            sha256: sha256.clone(),
        });
        Ok((size, sha256))
    }
}

static DLL_DIGEST_CACHE: OnceLock<FileDigestCache> = OnceLock::new();

#[derive(Clone)]
struct CachedProfileDir {
    dir: PathBuf,
    dir_modified: Option<SystemTime>,
    max_file_mtime: Option<SystemTime>,
    count: usize,
    set: ProfileSet,
}

static PROFILE_SET_CACHE: OnceLock<Mutex<Option<CachedProfileDir>>> = OnceLock::new();

fn dir_toml_stamp(dir: &Path) -> Result<(Option<SystemTime>, Option<SystemTime>, usize)> {
    let dir_modified = std::fs::metadata(dir).ok().and_then(|m| m.modified().ok());
    let rd = std::fs::read_dir(dir).map_err(|e| WxError::Io {
        path: dir.to_path_buf(),
        source: e,
    })?;
    let mut max_mtime: Option<SystemTime> = None;
    let mut count = 0usize;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("toml") {
            continue;
        }
        count += 1;
        if let Ok(md) = e.metadata() {
            if let Ok(mt) = md.modified() {
                if max_mtime.map(|cur| mt > cur).unwrap_or(true) {
                    max_mtime = Some(mt);
                }
            }
        }
    }
    Ok((dir_modified, max_mtime, count))
}

fn load_dir_cached(profiles_dir: &Path) -> Result<ProfileSet> {
    let (dir_modified, max_file_mtime, count) = dir_toml_stamp(profiles_dir)?;
    let cache = PROFILE_SET_CACHE.get_or_init(|| Mutex::new(None));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .filter(|c| {
            c.dir == profiles_dir
                && c.dir_modified == dir_modified
                && c.max_file_mtime == max_file_mtime
                && c.count == count
        })
        .map(|c| c.set.clone())
    {
        return Ok(hit);
    }

    let set = ProfileSet::load_dir(profiles_dir)?;
    *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedProfileDir {
        dir: profiles_dir.to_path_buf(),
        dir_modified,
        max_file_mtime,
        count,
        set: set.clone(),
    });
    Ok(set)
}

/// 在宿主侧对运行中的 `Weixin.dll` 做「文件大小 + SHA256」精确校验，命中后返回对应 profile。
pub fn verify_dll_profile(dll_path: &Path, profiles_dir: &Path) -> Result<Profile> {
    let set = load_dir_cached(profiles_dir)?;
    let cache = DLL_DIGEST_CACHE.get_or_init(FileDigestCache::new);
    let (size, sha256) = cache.get_or_hash(dll_path)?;

    set.find(size, &sha256)
        .cloned()
        .ok_or_else(|| WxError::VersionMismatch {
            actual: format!(
                "{} (size={}, sha256={}...)",
                dll_path.display(),
                size,
                sha256.get(..12).unwrap_or(&sha256)
            ),
            known: set.known_versions(),
        })
}

/// 计算文件 SHA256（大写十六进制，与 `profiles/*.toml` 中 `dll_sha256` 约定一致）。
pub fn sha256_of_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::io::Read;

    let mut f = std::fs::File::open(path).map_err(|e| WxError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| WxError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02X}");
    }
    Ok(out)
}

#[cfg(test)]
mod sha_tests {
    use super::sha256_of_file;

    #[test]
    fn sha256_known_vectors() {
        let dir = std::env::temp_dir().join(format!("wxlink-sha-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_of_file(&empty).unwrap(),
            "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
        );

        let abc = dir.join("abc.bin");
        std::fs::write(&abc, b"abc").unwrap();
        assert_eq!(
            sha256_of_file(&abc).unwrap(),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod verify_tests {
    use super::*;

    #[test]
    fn verify_dll_profile_rejects_mismatch_and_matches_exact() {
        let dir = std::env::temp_dir().join(format!("wxlink-prof-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let profs = dir.join("profiles");
        std::fs::create_dir_all(&profs).unwrap();

        let dll = dir.join("Weixin.dll");
        // 用 64KB 假 DLL 以便 dll_size 能容纳合法的模块内 SQLite RVA，字段偏移也取互不重叠的真实量级。
        std::fs::write(&dll, vec![0u8; 0x10000]).unwrap();
        let sha = sha256_of_file(&dll).unwrap();
        let toml_text = format!(
            r#"
[meta]
weixin_version = "4.9.9.9"
dll_size = 65536
dll_sha256 = "{sha}"

[rva]
factory_a = 1
wxmalloc = 2
build_param1 = 3
dispatch_52f0 = 4

[vtable]
message_c = 1
param1 = 2
block_c = 3

[sqlite]
api_table = 0x5000
sqlite3_vfs = 0x8000

[struct]
msg_receiver = 0xB0
msg_content = 0x758
msg_type = 0x118
msg_flag_1c8 = 0x1C8
"#
        );
        std::fs::write(profs.join("4.9.9.9.toml"), toml_text).unwrap();

        let matched = verify_dll_profile(&dll, &profs).unwrap();
        assert_eq!(matched.meta.weixin_version, "4.9.9.9");
        assert!(matched.validate_sqlite().is_ok());
        assert!(matched.validate_send().is_ok());

        // 同大小但不同内容（SHA256 不匹配）必须报 VersionMismatch，绝不能误放行
        //
        // 等一下再写：verify_dll_profile 会按 (路径, 大小, mtime) 缓存 SHA256，
        // Windows 的文件时间戳粒度约 15ms；同一时间片内改写同大小文件会命中旧缓存，
        // 让这个测试偶发失败（与产品逻辑无关）。
        std::thread::sleep(std::time::Duration::from_millis(40));
        std::fs::write(&dll, vec![1u8; 0x10000]).unwrap();
        let err = verify_dll_profile(&dll, &profs).unwrap_err();
        assert!(
            matches!(err, WxError::VersionMismatch { .. }),
            "got {err:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_send_rejects_zero_offsets() {
        let p = Profile {
            meta: Meta {
                weixin_version: "0.0.0.0".into(),
                dll_size: 1,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 1,
                wxmalloc: 0,
                build_param1: 0,
                dispatch_52f0: 1,
                prep_5060: 0,
                send_message: 0,
                create_param2: 0,
                copy_param2: 0,
            },
            vtable: Vtable::default(),
            global: Global::default(),
            sqlite: Sqlite::default(),
            r#struct: StructOffsets::default(),
            send_layout: SendLayout::default(),
            qt: QtProfile::default(),
            recall: RecallProfile::default(),
            ui_enhance: Default::default(),
        };
        assert!(p.validate_send().is_err());
        assert!(p.validate_sqlite().is_err());
    }

    #[test]
    fn validate_send_rejects_missing_block_c_and_invalid_layout() {
        let mut p = Profile {
            meta: Meta {
                weixin_version: "4.9.9.9".into(),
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
                block_c: 0,
            },
            global: Global::default(),
            sqlite: Sqlite::default(),
            r#struct: StructOffsets {
                msg_receiver: 0xB0,
                msg_content: 0x758,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: SendLayout::default(),
            qt: QtProfile::default(),
            recall: RecallProfile::default(),
            ui_enhance: Default::default(),
        };
        assert!(p.validate_send().is_err(), "缺少 vtable.block_c 必须拒绝");
        p.vtable.block_c = 3;
        assert!(p.validate_send().is_ok());
        p.send_layout.a_param1_offset = p.send_layout.a_alloc_size;
        assert!(
            p.validate_send().is_err(),
            "a_param1_offset 越出 a_alloc_size 必须拒绝"
        );
    }
}

#[cfg(test)]
mod recall_qt_profile_tests {
    use super::*;

    fn sample_recall() -> RecallProfile {
        RecallProfile {
            verified: false,
            call_site_rva: 0x17AAF3A,
            target_fn_rva: 0x17AAF90,
            expected_call_hex: "e8 51 00 00 00".into(),
            newmsgid_offset: 0x248,
            session_offset: 0x270,
            ret_value: 1,
            xml_ptr_offset: 0,
            ..Default::default()
        }
    }

    #[test]
    fn recall_profile_hex_and_target_cross_check() {
        let r = sample_recall();
        assert!(r.validate_fields().is_ok());
        assert_eq!(r.expected_call_bytes().unwrap(), [0xE8, 0x51, 0, 0, 0]);
        assert!(r.ensure_verified().is_err(), "verified=false 必须拒绝");

        let mut p_def = r.clone();
        assert!(p_def.all_sessions && !p_def.enabled && p_def.heartbeat_timeout_ms == 5000);
        assert_eq!(p_def.filter_session, "");
        p_def.heartbeat_timeout_ms = 1000;
        assert!(
            p_def.validate_fields().is_err(),
            "小于 2000ms 超时过短易抖动，必须拒绝"
        );
        p_def.heartbeat_timeout_ms = 0;
        assert!(
            p_def.validate_fields().is_ok(),
            "0 表示禁用心跳超时自卸，合法"
        );
        p_def.badge_enabled = true;
        p_def.badge_text = "  ".into();
        assert!(
            p_def.validate_fields().is_err(),
            "启用角标但文字为空必须拒绝"
        );

        let mut bad_target = r.clone();
        bad_target.target_fn_rva += 1;
        assert!(
            bad_target.validate_fields().is_err(),
            "rel32 与 target 不一致必须拒绝"
        );

        let mut bad_hex = r.clone();
        bad_hex.expected_call_hex = "e9 51 00 00 00".into();
        assert!(bad_hex.expected_call_bytes().is_err(), "非 E8 指令必须拒绝");
    }

    #[test]
    fn toml_optional_sections_default_and_parse() {
        let toml = r#"
[meta]
weixin_version = "4.2.1.57"
dll_size = 211900976
dll_sha256 = "ABC"
[rva]
factory_a = 1
wxmalloc = 2
build_param1 = 3
dispatch_52f0 = 4
"#;
        let p: Profile = toml::from_str(toml).expect("旧 profile 缺省 [qt]/[recall] 也应能解析");
        assert!(!p.qt.verified && !p.recall.verified);
        assert!(p.qt.ensure_verified().is_err());
    }

    #[test]
    fn shipped_4257_profile_has_valid_recall_and_qt_drafts() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/4.2.1.57.toml");
        let p = ProfileSet::load_file(&path).expect("加载 4.2.1.57 profile");
        assert!(
            p.recall.validate_fields().is_ok(),
            "recall 草稿字段必须自洽: {:?}",
            p.recall.validate_fields()
        );
        assert!(
            p.qt.validate_fields().is_ok(),
            "qt 草稿字段必须自洽: {:?}",
            p.qt.validate_fields()
        );
    }
}

#[cfg(test)]
mod wave2_profile_guard_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-prof-w2-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_toml(version: &str, dll_size: u64) -> String {
        format!(
            r#"
[meta]
weixin_version = "{version}"
dll_size = {dll_size}
dll_sha256 = "00"

[rva]
factory_a = 1
wxmalloc = 2
build_param1 = 3
dispatch_52f0 = 4
"#
        )
    }

    fn valid_profile() -> Profile {
        Profile {
            meta: Meta {
                weixin_version: "4.2.1.52".into(),
                dll_size: 211_798_576,
                dll_sha256: "00".into(),
            },
            rva: Rva {
                factory_a: 0x6D01C0,
                wxmalloc: 0x7B417E8,
                build_param1: 0x18FBD70,
                dispatch_52f0: 0x1926C40,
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
            global: Global::default(),
            sqlite: Sqlite {
                api_table: 0xA0D04D0,
                sqlite3_vfs: 0xC0C7400,
                slots: SqliteApiSlots::default(),
            },
            r#struct: StructOffsets {
                msg_receiver: 0xB0,
                msg_content: 0x710,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: SendLayout::default(),
            qt: QtProfile::default(),
            recall: RecallProfile::default(),
            ui_enhance: UiEnhanceProfile::default(),
        }
    }

    #[test]
    fn shipped_four_profiles_pass_all_validators() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles");
        let versions = ["4.1.15.56", "4.2.0.52", "4.2.1.52", "4.2.1.57"];
        for ver in versions {
            let path = dir.join(format!("{ver}.toml"));
            let p = ProfileSet::load_file(&path)
                .unwrap_or_else(|e| panic!("加载真实 profile {ver} 失败: {e}"));
            assert_eq!(p.meta.weixin_version, ver);
            assert!(
                p.validate_sqlite().is_ok(),
                "{ver} validate_sqlite 不应误伤: {:?}",
                p.validate_sqlite()
            );
            assert!(
                p.validate_send().is_ok(),
                "{ver} validate_send 不应误伤: {:?}",
                p.validate_send()
            );
        }

        let set = ProfileSet::load_dir(&dir).expect("真实 profiles 目录 load_dir 必须成功");
        for ver in versions {
            assert!(
                set.find_by_version(ver).is_some(),
                "load_dir 必须加载正常命名的 {ver}.toml"
            );
        }
    }

    #[test]
    fn expected_call_bytes_truncates_huge_errors_under_300_bytes() {
        let megabyte_cases = [
            "e8 00 00 00 00 ".repeat(150_000), // >5 字节分支（约 2MB 多空格 token）
            "zz".repeat(500_000),              // 1MB 单个非法 token（走 from_str_radix 报错）
            "🦀".repeat(262_144),              // 约 1MB 四字节 UTF-8 字符预览
            "\u{1}".repeat(1_048_576),         // 1MB 控制字符（Debug 转义会放大数倍）
        ];
        for raw in megabyte_cases {
            let r = RecallProfile {
                expected_call_hex: raw,
                ..Default::default()
            };
            let err = r.expected_call_bytes().unwrap_err();
            let msg = err.to_string();
            let head: String = msg.chars().take(40).collect();
            assert!(
                msg.len() < 300,
                "错误消息超长（{} 字节）: {head}",
                msg.len()
            );

            let mut p = valid_profile();
            p.recall = r;
            p.recall.call_site_rva = 0x17AAF3A;
            p.recall.target_fn_rva = 0x17AAF90;
            p.recall.newmsgid_offset = 0x248;
            p.recall.session_offset = 0x270;
            let e2 = p.recall.validate_fields().unwrap_err().to_string();
            assert!(e2.len() < 300, "validate_fields 错误消息超长: {}", e2.len());
        }
    }

    #[test]
    fn load_file_rejects_empty_and_over_4mib() {
        let dir = unique_dir("size");
        let empty = dir.join("empty.toml");
        std::fs::write(&empty, b"").unwrap();
        let err = ProfileSet::load_file(&empty).unwrap_err().to_string();
        assert!(err.contains("0") && err.contains("empty.toml"), "got {err}");

        let huge = dir.join("huge.toml");
        std::fs::write(&huge, vec![b'a'; 4 * 1024 * 1024 + 1]).unwrap();
        let err = ProfileSet::load_file(&huge).unwrap_err().to_string();
        assert!(
            err.contains(&(4 * 1024 * 1024 + 1).to_string()) && err.contains("huge.toml"),
            "错误须带大小与路径: {err}"
        );

        let ok = dir.join("4.9.9.9.toml");
        std::fs::write(&ok, minimal_toml("4.9.9.9", 65536)).unwrap();
        assert!(ProfileSet::load_file(&ok).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_dir_skips_stem_mismatch_and_selects_deterministically() {
        let dir = unique_dir("dir");
        std::fs::write(dir.join("4.9.9.1.toml"), minimal_toml("4.9.9.1", 111)).unwrap();
        std::fs::write(dir.join("4.9.9.2.toml"), minimal_toml("4.9.9.2", 222)).unwrap();
        // 文件名与内部版本不符：即使版本号撞车或想顶替正式文件也必须跳过
        std::fs::write(dir.join("renamed.toml"), minimal_toml("4.9.9.9", 999)).unwrap();
        std::fs::write(dir.join("zz-dup.toml"), minimal_toml("4.9.9.1", 999)).unwrap();
        std::fs::write(dir.join("broken.toml"), "[[[ not toml").unwrap();
        // 非 .toml 文件（如备份）不应被加载
        std::fs::write(dir.join("4.9.9.3.toml.bak"), minimal_toml("4.9.9.3", 333)).unwrap();

        for _ in 0..5 {
            let set = ProfileSet::load_dir(&dir).unwrap();
            assert_eq!(set.known_versions(), vec!["4.9.9.1", "4.9.9.2"]);
            assert_eq!(
                set.find_by_version("4.9.9.1").map(|p| p.meta.dll_size),
                Some(111),
                "多次 load_dir 必须稳定选中正式文件而非改名副本"
            );
            assert!(set.find_by_version("4.9.9.9").is_none());
            assert!(set.find_by_version("4.9.9.3").is_none());
        }

        // 目录里全是无法使用的文件时保持报错语义
        let bad_dir = dir.join("all-bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("renamed.toml"), minimal_toml("4.9.9.9", 1)).unwrap();
        std::fs::write(bad_dir.join("empty.toml"), "").unwrap();
        assert!(ProfileSet::load_dir(&bad_dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_send_rejects_abi_mutations_without_panic() {
        let base = valid_profile();
        assert!(base.validate_send().is_ok(), "合法基线必须 Ok");

        let mutations: [fn(&mut Profile); 6] = [
            |p| p.send_layout.wxstr_size = 0x40,
            |p| p.send_layout.wxstr_sso_cap = 31,
            |p| p.send_layout.vec_elem_size = 32,
            |p| p.send_layout.param1_vec_begin_offset = usize::MAX,
            |p| p.r#struct.msg_type = p.r#struct.msg_receiver,
            |p| p.r#struct.msg_content = 0x100000,
        ];
        for (i, mutate) in mutations.into_iter().enumerate() {
            let mut p = base.clone();
            mutate(&mut p);
            assert!(p.validate_send().is_err(), "第 {i} 个 ABI 变异必须拒绝");
        }

        // 额外边界：内联 cap=16 边界值、vec_alloc 小于 16、end 偏移 usize::MAX、flag 覆盖字符串尾部
        let mut p = base.clone();
        p.send_layout.wxstr_sso_cap = 16;
        assert!(p.validate_send().is_err());
        let mut p = base.clone();
        p.send_layout.vec_alloc_size = 8;
        assert!(p.validate_send().is_err());
        let mut p = base.clone();
        p.send_layout.param1_vec_end_offset = usize::MAX;
        assert!(p.validate_send().is_err());
        let mut p = base.clone();
        p.r#struct.msg_flag_1c8 = 0x720; // content 0x710..0x730 与 flag 0x720..0x728 重叠
        assert!(p.validate_send().is_err());
    }

    #[test]
    fn validate_sqlite_rejects_out_of_image_and_huge_slots() {
        let mut p = valid_profile();
        assert!(p.validate_sqlite().is_ok());

        p.sqlite.api_table = u64::MAX;
        assert!(p.validate_sqlite().is_err());
        p.sqlite.api_table = 0xA0D04D0;
        p.sqlite.sqlite3_vfs = u64::MAX;
        assert!(p.validate_sqlite().is_err());
        p.sqlite.sqlite3_vfs = 0xC0C7400;
        p.sqlite.slots.step = 512;
        assert!(p.validate_sqlite().is_err());
        p.sqlite.slots.step = usize::MAX;
        assert!(p.validate_sqlite().is_err());
    }
}
