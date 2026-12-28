//! RVA 适配流水线 —— 把「人工对比新旧 Weixin.dll」中可自动化的部分固化下来。
//!
//! # 背景
//!
//! `work/adapt-4257/*.py` 是 4.2.1.52 → 4.2.1.57 适配时写的一次性脚本。实测结论
//! （见 `RVA-ADAPTATION.md`）：裸字节特征码跨版本不可靠，但下面几类线索很稳：
//!
//! 1. **数据段可完全自动化**：`sqlite3_api_routines` 函数序言指针指纹 +
//!    `sqlite3_vfs` 结构特征；
//! 2. **代码段单函数**：完整函数体、唯一序言、对齐相似度把候选缩到个位数；
//! 3. **调用链**（E8 rel32 调用点偏移）与 **虚表** 交叉验证能区分模板实例；
//! 4. **全局 dispatcher 指针必须人工实测**，工具只保留旧值并强制 `verified = false`。
//!
//! 这个模块只做只读 PE 分析，不注入、不碰微信进程；文件读写由 CLI `wxlink adapt` 负责。
//!
//! # 为什么这里没有「全自动通过」
//!
//! 错一个字节就崩微信。自动定位只是把「40 分钟手工找地址」压缩成「几分钟复核」，
//! 草稿永远 `verified = false`，必须按分阶段验证实测后才允许打开。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::error::WxError;
use crate::profile::{Meta, Profile};
use crate::scan::PeImage;

/// `sqlite3_api_routines` 结构体槽位数（SQLite 3.27 时代，profile 里一直沿用 241）。
pub const API_TABLE_SLOTS: usize = 241;
/// API 表槽位函数序言取多少字节做指纹。
const API_PROLEN: usize = 24;
/// 序言指纹最少字节数；太短的函数不参与唯一序言匹配，直接用完整函数体。
const MIN_PROLEN: usize = 12;
/// 唯一序言长度。
const PROLOGUE_LEN: usize = 24;
/// 对齐相似度最低阈值。
const SIM_MIN: f64 = 0.80;
/// 第一名领先第二名多少才算「不歧义」。
const SIM_MARGIN: f64 = 0.05;

/// 字段定位结果的置信度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// 强证据（唯一命中 / 结构特征唯一 / 虚表与调用链一致）。
    High,
    /// 中等证据（相似度最佳、由稳定偏移推导、模板实例按虚表评分区分）——需要复核。
    Medium,
    /// 工具不猜：沿用旧值或留空，必须人工实测。
    Manual,
}

/// 单个字段的定位结果。
#[derive(Debug, Clone, Serialize)]
pub struct FieldResult {
    /// 如 `rva.factory_a`、`sqlite.api_table`。
    pub field: String,
    pub old: u64,
    /// 自动定位到的新值；`None` 表示没找到/多候选冲突（渲染为 0）。
    pub new: Option<u64>,
    pub confidence: Confidence,
    pub method: String,
    pub evidence: String,
    /// 遇到多候选但无法自动裁决时的候选地址（供 `wxlink scan` 手工确认）。
    pub alternatives: Vec<u64>,
}

impl FieldResult {
    /// 草稿里实际写出的值。
    pub fn value(&self) -> u64 {
        self.new.unwrap_or(0)
    }

    /// 是否有自动定位结果（高/中置信）。
    pub fn resolved(&self) -> bool {
        self.new.is_some() && self.confidence != Confidence::Manual
    }
}

/// 一次适配的完整报告。
#[derive(Debug, Clone, Serialize)]
pub struct AdaptReport {
    pub old_version: String,
    pub new_version: String,
    pub fields: Vec<FieldResult>,
    pub warnings: Vec<String>,
}

const RVA_FIELDS: [&str; 8] = [
    "factory_a",
    "wxmalloc",
    "build_param1",
    "dispatch_52f0",
    "prep_5060",
    "send_message",
    "create_param2",
    "copy_param2",
];
const VTABLE_FIELDS: [&str; 3] = ["param1", "message_c", "block_c"];
const GLOBAL_FIELDS: [&str; 2] = ["dispatcher_root", "sender_offset"];
const SQLITE_FIELDS: [&str; 2] = ["api_table", "sqlite3_vfs"];
const STRUCT_FIELDS: [&str; 4] = ["msg_receiver", "msg_content", "msg_type", "msg_flag_1c8"];

impl AdaptReport {
    pub fn field(&self, name: &str) -> Option<&FieldResult> {
        self.fields.iter().find(|f| f.field == name)
    }

    /// 高/中置信自动定位的字段数。
    pub fn auto_located(&self) -> usize {
        self.fields.iter().filter(|f| f.resolved()).count()
    }

    /// 没定位到（`new == None`）的字段。
    pub fn unresolved(&self) -> Vec<&FieldResult> {
        self.fields.iter().filter(|f| f.new.is_none()).collect()
    }

    /// 仍需要人工实测的字段（`Manual`）。
    pub fn manual(&self) -> Vec<&FieldResult> {
        self.fields
            .iter()
            .filter(|f| f.confidence == Confidence::Manual)
            .collect()
    }

    /// 渲染成可直接落到 `profiles/<版本>.toml` 的候选草稿。
    ///
    /// 为什么手写渲染而不是 `toml::to_string`：草稿需要把每个字段的定位依据、
    /// 未定位警告写进注释给用户看。序列化器会把注释丢光，人拿到一堆数字没法复核。
    pub fn render_toml(&self, meta: &Meta) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# 微信 {} 的 Weixin.dll RVA / 虚表 / SQLite / 结构体 profile（候选草稿）\n",
            meta.weixin_version
        ));
        out.push_str(&format!(
            "# 由 `wxlink adapt` 基于 {} profile 自动生成 —— 尚未实测验证\n",
            self.old_version
        ));
        out.push_str(
            "# 自动定位结果仅供参考：必须完成分阶段验证后才可把 [global].verified 改为 true\n",
        );
        out.push_str("# 未定位字段写为 0；不要用未验证的 profile 开启自动回复或发送\n\n");

        out.push_str("[meta]\n");
        out.push_str(&format!("weixin_version = \"{}\"\n", meta.weixin_version));
        out.push_str(&format!("dll_size       = {}\n", meta.dll_size));
        out.push_str(&format!("dll_sha256     = \"{}\"\n\n", meta.dll_sha256));

        for (section, keys) in [
            ("rva", &RVA_FIELDS[..]),
            ("vtable", &VTABLE_FIELDS[..]),
            ("global", &GLOBAL_FIELDS[..]),
            ("sqlite", &SQLITE_FIELDS[..]),
            ("struct", &STRUCT_FIELDS[..]),
        ] {
            out.push_str(&format!("[{section}]\n"));
            for key in keys {
                let full = format!("{section}.{key}");
                let Some(fr) = self.field(&full) else {
                    continue;
                };
                let marker = match (fr.confidence, fr.new) {
                    (Confidence::High, _) => "高置信",
                    (Confidence::Medium, _) => "中置信，需复核",
                    (Confidence::Manual, Some(_)) => "待实测（当前沿用旧值）",
                    (Confidence::Manual, None) => "未定位",
                };
                let evidence = fr.evidence.replace(['\n', '\r'], " ");
                out.push_str(&format!("# [{marker}] {}\n", fr.method));
                if !evidence.is_empty() {
                    out.push_str(&format!("#   {evidence}\n"));
                }
                if fr.new.is_none() && fr.old != 0 {
                    out.push_str(&format!("#   旧版值 0x{:X} 仅作参考，未通过验证\n", fr.old));
                }
                if !fr.alternatives.is_empty() {
                    let alts = fr
                        .alternatives
                        .iter()
                        .map(|v| format!("0x{v:X}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!("#   候选: {alts}\n"));
                }
                let value = if section == "global" || section == "struct" {
                    // 全局指针与结构体偏移沿用旧值占位，但 [global].verified 固定 false。
                    fr.new.unwrap_or(fr.old)
                } else {
                    fr.value()
                };
                out.push_str(&format!("{key:<15} = 0x{value:X}\n"));
            }
            if section == "global" {
                out.push_str("# 自动生成草稿永远是 false：全局指针未经实测不得解引用\n");
                out.push_str("verified        = false\n");
            }
            out.push('\n');
        }
        out
    }
}

/// 一次自动解析结果。
#[derive(Debug, Clone)]
struct Resolved {
    value: u64,
    confidence: Confidence,
    method: String,
    evidence: String,
    alternatives: Vec<u64>,
}

#[derive(Debug, Clone)]
struct FuncIndex {
    funcs: Vec<(u32, u32)>,
    by_len: HashMap<u32, Vec<u32>>,
    prologue_first: HashMap<[u8; PROLOGUE_LEN], u32>,
    prologue_dup: HashSet<[u8; PROLOGUE_LEN]>,
}

impl FuncIndex {
    fn build(pe: &PeImage, funcs: Vec<(u32, u32)>) -> Self {
        let mut by_len: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut prologue_first: HashMap<[u8; PROLOGUE_LEN], u32> = HashMap::new();
        let mut prologue_dup: HashSet<[u8; PROLOGUE_LEN]> = HashSet::new();
        for &(b, e) in &funcs {
            let len = e.saturating_sub(b);
            by_len.entry(len).or_default().push(b);
            if len as usize >= PROLOGUE_LEN {
                if let Some(bytes) = pe.bytes_at(b, PROLOGUE_LEN) {
                    let mut key = [0u8; PROLOGUE_LEN];
                    key.copy_from_slice(bytes);
                    if let std::collections::hash_map::Entry::Vacant(e) = prologue_first.entry(key)
                    {
                        e.insert(b);
                    } else {
                        prologue_dup.insert(key);
                    }
                }
            }
        }
        Self {
            funcs,
            by_len,
            prologue_first,
            prologue_dup,
        }
    }

    /// 在新 DLL 里找与旧函数体逐字节完全一致的函数起点。
    fn exact_matches(&self, pe: &PeImage, body: &[u8]) -> Vec<u32> {
        let len = body.len() as u32;
        let Some(cands) = self.by_len.get(&len) else {
            return Vec::new();
        };
        cands
            .iter()
            .copied()
            .filter(|&b| pe.bytes_at(b, body.len()) == Some(body))
            .collect()
    }

    /// 用旧函数体的前 24 字节做序言指纹，只有在新 DLL 函数起点中唯一命中才返回。
    ///
    /// 注意指纹必须取自**旧 DLL 的函数体**（`body` 来自 `old_pe`），不能拿旧 RVA
    /// 去新 PE 里读——那样读到的只是新 DLL 同一位置的别的函数。
    fn unique_prologue(&self, body: &[u8]) -> Option<u32> {
        if body.len() < PROLOGUE_LEN {
            // 短函数（<24 字节）直接用完整函数体匹配（exact_matches 已覆盖）。
            return None;
        }
        let mut key = [0u8; PROLOGUE_LEN];
        key.copy_from_slice(&body[..PROLOGUE_LEN]);
        match (
            self.prologue_first.get(&key),
            self.prologue_dup.contains(&key),
        ) {
            (Some(&b), false) => Some(b),
            _ => None,
        }
    }

    /// 在新函数起点里按「同长度/近长度 + 对齐字节相等比例」排前几名。
    fn similar_candidates(&self, pe: &PeImage, old_body: &[u8]) -> Vec<(u32, f64)> {
        let old_len = old_body.len();
        if old_len < 16 {
            return Vec::new();
        }
        let lo = (old_len * 8 / 10).max(16);
        let hi = old_len * 12 / 10;
        let mut top: Vec<(u32, f64)> = Vec::new();
        for &(b, e) in &self.funcs {
            let len = e.saturating_sub(b) as usize;
            if len < lo || len > hi {
                continue;
            }
            let Some(cand) = pe.bytes_at(b, len) else {
                continue;
            };
            let sim = aligned_similarity(old_body, cand);
            if sim < 0.5 {
                continue;
            }
            if top.len() < 5 {
                top.push((b, sim));
                top.sort_by(|a, b| b.1.total_cmp(&a.1));
            } else if sim > top.last().map(|x| x.1).unwrap_or(0.0) {
                top.pop();
                top.push((b, sim));
                top.sort_by(|a, b| b.1.total_cmp(&a.1));
            }
        }
        top
    }
}

/// 按对齐偏移比较两个函数体：相同位置字节相等比例 × 长度贴近系数。
///
/// 为什么这样够用：跨小版本的同一函数指令布局基本一致，变的只有 RIP 相对位移和
/// rel32 调用目标的那几个字节，对齐后相等比例仍有 0.9 以上；不同函数随机字节
/// 相等比例约 0.1~0.3，区分度足够。
fn aligned_similarity(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let eq = a[..n].iter().zip(&b[..n]).filter(|(x, y)| x == y).count();
    let eq_ratio = eq as f64 / n as f64;
    let len_ratio = n as f64 / a.len().max(b.len()) as f64;
    eq_ratio * (0.7 + 0.3 * len_ratio)
}

fn func_at(funcs: &[(u32, u32)], rva: u32) -> Option<(u32, u32)> {
    let idx = funcs.partition_point(|f| f.0 <= rva);
    if idx == 0 {
        return None;
    }
    let f = funcs[idx - 1];
    (rva < f.1).then_some(f)
}

/// 取旧/新 DLL 中某函数从 `rva` 到 `.pdata` 记录结尾的字节。
fn body_from<'a>(pe: &'a PeImage, funcs: &[(u32, u32)], rva: u32) -> Option<&'a [u8]> {
    let (_, end) = func_at(funcs, rva)?;
    if end <= rva {
        return None;
    }
    let len = (end - rva) as usize;
    if len > 4 * 1024 * 1024 {
        return None;
    }
    pe.bytes_at(rva, len)
}

fn text_bounds(pe: &PeImage) -> Option<(u32, u32)> {
    let t = pe.section(".text")?;
    Some((t.va, t.va.saturating_add(t.size)))
}

fn in_text(pe: &PeImage, rva: u32) -> bool {
    text_bounds(pe).is_some_and(|(a, b)| rva >= a && rva < b)
}

/// 非 `.text` 的数据区（虚表通常位于 `.rdata`/`.data`）。
fn is_data_rva(pe: &PeImage, rva: u32) -> bool {
    pe.region_of(rva).is_some_and(|r| r.name != ".text")
}

/// 读取虚表前 `count` 槽，只保留落在 `.text` 内的合法函数指针（转成 RVA）。
fn read_vtable_slots(pe: &PeImage, vt_rva: u32, count: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let slot = vt_rva.saturating_add((i * 8) as u32);
        let Some(ptr) = pe.read_u64(slot) else {
            out.push(0);
            continue;
        };
        if ptr > pe.image_base {
            let rva = ptr - pe.image_base;
            if rva <= u32::MAX as u64 && in_text(pe, rva as u32) {
                out.push(rva as u32);
                continue;
            }
        }
        out.push(0);
    }
    out
}

/// 扫描函数体里所有 RIP 相对 `lea`（REX.W + 8D /r，modrm mod=00 rm=101）。
///
/// 不引入反汇编器：适配只需要「旧函数里某条 lea 的偏移 K → 新函数同偏移 K 的 lea」，
/// 扫描整段会有假阳性，但按同偏移对齐并校验目标段为数据段后足够可靠。
fn rip_lea_refs(body: &[u8], func_rva: u32) -> Vec<(usize, u32)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 7 <= body.len() {
        if (body[i] & 0xF8) == 0x48 && body[i + 1] == 0x8D && (body[i + 2] & 0xC7) == 0x05 {
            let disp =
                i32::from_le_bytes([body[i + 3], body[i + 4], body[i + 5], body[i + 6]]) as i64;
            let target = func_rva as i64 + i as i64 + 7 + disp;
            if (0..=u32::MAX as i64).contains(&target) {
                out.push((i, target as u32));
            }
            i += 7;
        } else {
            i += 1;
        }
    }
    out
}

/// 在函数体指定偏移 `off` 处解析一条 RIP 相对 `lea` 的目标 RVA。
fn rip_lea_target_at(body: &[u8], off: usize, func_rva: u32) -> Option<u32> {
    if off + 7 > body.len() {
        return None;
    }
    let b = &body[off..off + 7];
    if (b[0] & 0xF8) != 0x48 || b[1] != 0x8D || (b[2] & 0xC7) != 0x05 {
        return None;
    }
    let disp = i32::from_le_bytes([b[3], b[4], b[5], b[6]]) as i64;
    let target = func_rva as i64 + off as i64 + 7 + disp;
    (0..=u32::MAX as i64)
        .contains(&target)
        .then_some(target as u32)
}

fn find_lea_offset_for_target(body: &[u8], func_rva: u32, target: u32) -> Option<usize> {
    rip_lea_refs(body, func_rva)
        .into_iter()
        .find(|(_, t)| *t == target)
        .map(|(off, _)| off)
}

/// 虚表候选评分：逐槽对比新旧虚表槽位函数的体相似度，取平均。
fn score_vtable(
    old_pe: &PeImage,
    old_funcs: &[(u32, u32)],
    old_vt: u32,
    new_pe: &PeImage,
    new_funcs: &[(u32, u32)],
    new_vt: u32,
    slots: usize,
) -> f64 {
    let old_slots = read_vtable_slots(old_pe, old_vt, slots);
    let new_slots = read_vtable_slots(new_pe, new_vt, slots);
    let mut sum = 0.0f64;
    let mut n = 0usize;
    for i in 0..slots {
        let (o, nw) = (old_slots[i], new_slots[i]);
        if o == 0 || nw == 0 {
            continue;
        }
        let (Some(ob), Some(nb)) = (
            body_from(old_pe, old_funcs, o),
            body_from(new_pe, new_funcs, nw),
        ) else {
            continue;
        };
        sum += aligned_similarity(ob, nb);
        n += 1;
    }
    if n == 0 {
        0.0
    } else {
        sum / n as f64
    }
}

/// 函数体里所有直接 `call rel32`（E8）的目标，返回 `(距函数起点的偏移, 目标 RVA)`。
///
/// 只保留目标落在 `.text` 且是 `.pdata` 函数起点的调用，过滤掉立即数里偶然出现的 0xE8。
fn direct_calls(pe: &PeImage, funcs: &[(u32, u32)], func_rva: u32) -> Vec<(usize, u32)> {
    let Some((_, end)) = func_at(funcs, func_rva) else {
        return Vec::new();
    };
    if end <= func_rva {
        return Vec::new();
    }
    let Some(body) = pe.bytes_at(func_rva, (end - func_rva) as usize) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for idx in memchr::memchr_iter(0xE8, body) {
        if idx + 5 > body.len() {
            break;
        }
        let rel =
            i32::from_le_bytes([body[idx + 1], body[idx + 2], body[idx + 3], body[idx + 4]]) as i64;
        let site = func_rva as i64 + idx as i64;
        let target = site + 5 + rel;
        if !(0..=u32::MAX as i64).contains(&target) {
            continue;
        }
        let target = target as u32;
        if in_text(pe, target) && funcs.binary_search_by_key(&target, |f| f.0).is_ok() {
            out.push((idx, target));
        }
    }
    out
}

/// 全 `.text` 扫描：找出调用 `target_rva` 的 `(调用点 RVA, 所在函数起点)`。
///
/// 这是 `work/adapt-4257/callers.py` 的 Rust 版：用 memchr 跳着找 0xE8，
/// 200MB 的 DLL 也只要几十毫秒。
fn callers_of(pe: &PeImage, funcs: &[(u32, u32)], target_rva: u32) -> Vec<(u32, u32)> {
    let Some(text) = pe.section_bytes(".text") else {
        return Vec::new();
    };
    let text_va = pe.section(".text").map(|s| s.va).unwrap_or(0);
    let mut out = Vec::new();
    for idx in memchr::memchr_iter(0xE8, text) {
        if idx + 5 > text.len() {
            break;
        }
        let rel =
            i32::from_le_bytes([text[idx + 1], text[idx + 2], text[idx + 3], text[idx + 4]]) as i64;
        let site = text_va as i64 + idx as i64;
        if site + 5 + rel != target_rva as i64 {
            continue;
        }
        let site_rva = site as u32;
        if let Some((start, _)) = func_at(funcs, site_rva) {
            out.push((site_rva, start));
        }
    }
    out
}

/// 查找 `sqlite3_api_routines` 表的新位置。
///
/// 两步（与 `api_table.py` 相同）：
/// 1. 旧表每个槽位函数取前 24 字节在新 `.text` 找唯一命中 → 得到一批新函数地址；
/// 2. 在新 `.rdata` 找连续 241 个 qword 的槽位数组，使 >=90% 命中槽位恰好等于 `ImageBase + 新地址`。
fn relocate_api_table(
    new_pe: &PeImage,
    old_pe: &PeImage,
    old_funcs: &[(u32, u32)],
    old_table_rva: u32,
) -> ApiTableOutcome {
    let old_starts: HashSet<u32> = old_funcs.iter().map(|f| f.0).collect();

    let Some(new_text) = new_pe.section_bytes(".text") else {
        return ApiTableOutcome::default();
    };
    let new_text_va = new_pe.section(".text").map(|s| s.va).unwrap_or(0);

    let mut new_addrs: BTreeMap<usize, u32> = BTreeMap::new();
    for i in 0..API_TABLE_SLOTS {
        let Some(ptr) = old_pe.read_u64(old_table_rva + (i * 8) as u32) else {
            continue;
        };
        if ptr <= old_pe.image_base {
            continue;
        }
        let rva64 = ptr - old_pe.image_base;
        if rva64 > u32::MAX as u64 {
            continue;
        }
        let rva = rva64 as u32;
        if !old_starts.contains(&rva) {
            continue;
        }
        let Some((_, end)) = func_at(old_funcs, rva) else {
            continue;
        };
        let len = (end - rva) as usize;
        if len < MIN_PROLEN {
            continue;
        }
        let sig_len = len.min(API_PROLEN);
        let Some(sig) = old_pe.bytes_at(rva, sig_len) else {
            continue;
        };
        if sig.iter().all(|&b| b == 0) {
            continue;
        }
        if let Some(pos) = unique_find(new_text, sig) {
            new_addrs.insert(i, new_text_va + pos as u32);
        }
    }

    let total = new_addrs.len();
    if total < 8 {
        return ApiTableOutcome {
            unique_prologues: total,
            ..Default::default()
        };
    }

    let mut candidates: Vec<(u32, usize)> = Vec::new();
    for sec_name in [".rdata", ".data"] {
        let Some(sec) = new_pe.section(sec_name) else {
            continue;
        };
        let Some(bytes) = new_pe.section_bytes(sec_name) else {
            continue;
        };
        // 先挑一个最不容易撞车的种子槽位：取匹配结果里最后一个（SQLite 表靠后槽位
        // 更有辨识度；等价于脚本用第一个非空槽位，扫对齐 qword 已经足够快）。
        let Some((&seed_slot, &seed_addr)) = new_addrs.iter().last() else {
            continue;
        };
        let seed_val = new_pe.image_base + seed_addr as u64;
        let seed_bytes = seed_val.to_le_bytes();
        let mut pos = 0usize;
        while let Some(found) = memchr::memchr(seed_bytes[0], &bytes[pos..]) {
            let off = pos + found;
            pos = off + 1;
            if !off.is_multiple_of(8) || off + 8 > bytes.len() {
                continue;
            }
            if bytes[off..off + 8] != seed_bytes {
                continue;
            }
            let Some(base_off) = off.checked_sub(seed_slot * 8) else {
                continue;
            };
            if base_off % 8 != 0 || base_off + API_TABLE_SLOTS * 8 > bytes.len() {
                continue;
            }
            let mut hits = 0usize;
            for (&slot, &addr) in &new_addrs {
                let o = base_off + slot * 8;
                let v = u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
                if v == new_pe.image_base + addr as u64 {
                    hits += 1;
                }
            }
            if hits * 10 >= total * 9 {
                let rva = sec.va + base_off as u32;
                if !candidates.iter().any(|(r, _)| *r == rva) {
                    candidates.push((rva, hits));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let best = candidates.first().copied();
    ApiTableOutcome {
        best,
        candidates: candidates.into_iter().map(|(r, _)| r).collect(),
        unique_prologues: total,
    }
}

/// 在 `haystack` 里找 `needle`：恰好出现一次返回位置，0 次或多次返回 None。
fn unique_find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let mut pos = 0usize;
    let mut found = None;
    while pos + needle.len() <= haystack.len() {
        let Some(rel) = memchr::memchr(first, &haystack[pos..haystack.len() - needle.len() + 1])
        else {
            break;
        };
        let at = pos + rel;
        if &haystack[at..at + needle.len()] == needle {
            if found.is_some() {
                return None;
            }
            found = Some(at);
        }
        pos = at + 1;
    }
    found
}

#[derive(Debug, Clone, Default)]
struct ApiTableOutcome {
    best: Option<(u32, usize)>,
    candidates: Vec<u32>,
    unique_prologues: usize,
}

/// 扫描 `.data` 里符合 `sqlite3_vfs` 结构特征的候选（见 `RVA-ADAPTATION.md` 路线一）。
///
/// 特征：iVersion=3、szOsFile=96、mxPathname=1040、pNext=NULL、zName 指向 `"win32\0"`、
/// xOpen 指向 `.text`。名字必须精确等于 `"win32"`，排除 `win32-none`/`win32-longpath`。
fn find_sqlite3_vfs(pe: &PeImage) -> Vec<u32> {
    let mut out = Vec::new();
    for sec_name in [".data", ".rdata"] {
        let Some(sec) = pe.section(sec_name) else {
            continue;
        };
        let Some(bytes) = pe.section_bytes(sec_name) else {
            continue;
        };
        let mut off = 0usize;
        while off + 0x30 <= bytes.len() {
            let rva = sec.va + off as u32;
            let ok = pe.read_u32(rva) == Some(3)
                && pe.read_u32(rva + 4) == Some(96)
                && pe.read_u64(rva + 8) == Some(1040)
                && pe.read_u64(rva + 0x10) == Some(0)
                && pe.read_u64(rva + 0x28).is_some_and(|p| {
                    p > pe.image_base
                        && (p - pe.image_base) <= u32::MAX as u64
                        && in_text(pe, (p - pe.image_base) as u32)
                })
                && pe.read_u64(rva + 0x18).is_some_and(|p| {
                    if p <= pe.image_base || p - pe.image_base > u32::MAX as u64 {
                        return false;
                    }
                    let zrva = (p - pe.image_base) as u32;
                    pe.bytes_at(zrva, 6) == Some(&b"win32\0"[..])
                });
            if ok {
                out.push(rva);
            }
            off += 8;
        }
    }
    out
}

fn push_warning(warnings: &mut Vec<String>, msg: String) {
    if !warnings.contains(&msg) {
        warnings.push(msg);
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve(
    res: &mut BTreeMap<&'static str, Resolved>,
    warnings: &mut Vec<String>,
    key: &'static str,
    value: u64,
    confidence: Confidence,
    method: impl Into<String>,
    evidence: impl Into<String>,
    alternatives: Vec<u64>,
) {
    let method = method.into();
    let evidence = evidence.into();
    if let Some(prev) = res.get(key) {
        if prev.value != value {
            push_warning(
                warnings,
                format!(
                    "{key} 出现两个不一致的自动结果：0x{:X}（{}） vs 0x{:X}（{}），保留前者",
                    prev.value, prev.method, value, method
                ),
            );
        } else {
            // 已有结果一致：如果新证据置信度更高可以覆盖。
            let rank = |c: Confidence| match c {
                Confidence::High => 2,
                Confidence::Medium => 1,
                Confidence::Manual => 0,
            };
            if rank(confidence) > rank(prev.confidence) {
                res.insert(
                    key,
                    Resolved {
                        value,
                        confidence,
                        method,
                        evidence,
                        alternatives,
                    },
                );
            }
        }
        return;
    }
    res.insert(
        key,
        Resolved {
            value,
            confidence,
            method,
            evidence,
            alternatives,
        },
    );
}

/// 生成从 `old` 模板适配到新 DLL 的结果报告。
///
/// `new_pe` 是新版 `Weixin.dll`；`old_pe` 必须是与 `old` profile 对应的旧版 DLL
/// （用于读取旧函数体/旧表/旧虚表）。`new_meta` 是新 DLL 的版本号、大小与 SHA256。
pub fn adapt_profile(
    new_pe: &PeImage,
    old_pe: &PeImage,
    old: &Profile,
    new_meta: &Meta,
) -> AdaptReport {
    let old_funcs = old_pe.pdata_functions();
    let new_funcs = new_pe.pdata_functions();
    let index = FuncIndex::build(new_pe, new_funcs.clone());
    let mut warnings: Vec<String> = Vec::new();
    let mut res: BTreeMap<&'static str, Resolved> = BTreeMap::new();
    let mut candidates: BTreeMap<&'static str, Vec<u32>> = BTreeMap::new();

    let old_syms: [(&'static str, u32); 8] = [
        ("rva.factory_a", old.rva.factory_a as u32),
        ("rva.wxmalloc", old.rva.wxmalloc as u32),
        ("rva.build_param1", old.rva.build_param1 as u32),
        ("rva.dispatch_52f0", old.rva.dispatch_52f0 as u32),
        ("rva.prep_5060", old.rva.prep_5060 as u32),
        ("rva.send_message", old.rva.send_message as u32),
        ("rva.create_param2", old.rva.create_param2 as u32),
        ("rva.copy_param2", old.rva.copy_param2 as u32),
    ];
    let old_rva_of: BTreeMap<&'static str, u32> =
        old_syms.iter().copied().filter(|(_, r)| *r != 0).collect();
    let sym_of_old_rva: BTreeMap<u32, &'static str> =
        old_rva_of.iter().map(|(k, v)| (*v, *k)).collect();

    if new_funcs.is_empty() {
        push_warning(
            &mut warnings,
            "新 DLL 没有 .pdata 函数表，无法做函数级定位；请确认不是加壳/裁剪过的文件".into(),
        );
    }

    // ---------- 阶段 A：代码段单函数（完整函数体 / 唯一序言 / 对齐相似度） ----------
    for &(key, old_rva) in &old_syms {
        if old_rva == 0 {
            continue;
        }
        if !in_text(old_pe, old_rva) {
            push_warning(
                &mut warnings,
                format!("旧 profile 的 {key}=0x{old_rva:X} 不在旧 DLL .text 内，跳过自动定位"),
            );
            continue;
        }
        let Some(old_body) = body_from(old_pe, &old_funcs, old_rva) else {
            push_warning(
                &mut warnings,
                format!("旧 DLL .pdata 里找不到 {key}=0x{old_rva:X}，跳过自动定位"),
            );
            continue;
        };

        let exact = index.exact_matches(new_pe, old_body);
        if exact.len() == 1 {
            resolve(
                &mut res,
                &mut warnings,
                key,
                exact[0] as u64,
                Confidence::High,
                "字节完全一致（唯一）",
                format!(
                    "函数体 {} 字节在新 DLL 中只命中 1 个函数起点",
                    old_body.len()
                ),
                vec![],
            );
            continue;
        }
        if exact.len() > 1 {
            push_warning(
                &mut warnings,
                format!(
                    "{key} 函数体完全一致但有 {} 个候选（模板实例？），尝试用虚表/调用链区分",
                    exact.len()
                ),
            );
            candidates.insert(key, exact);
            continue;
        }

        if let Some(unique) = index.unique_prologue(old_body) {
            let new_len = func_at(&new_funcs, unique)
                .map(|(b, e)| (e - b) as usize)
                .unwrap_or(0);
            let ratio = new_len as f64 / old_body.len() as f64;
            let conf = if (0.5..=2.0).contains(&ratio) {
                Confidence::High
            } else {
                Confidence::Medium
            };
            resolve(
                &mut res,
                &mut warnings,
                key,
                unique as u64,
                conf,
                "前 24 字节序言唯一命中",
                format!(
                    "序言指纹在 .pdata 函数起点中唯一；旧长度 {} → 新长度 {new_len}",
                    old_body.len()
                ),
                vec![],
            );
            continue;
        }

        let sims = index.similar_candidates(new_pe, old_body);
        let best = sims.first().copied();
        let second = sims.get(1).copied();
        if let Some((addr, score)) = best {
            let margin = score - second.map(|(_, s)| s).unwrap_or(0.0);
            if score >= SIM_MIN && margin >= SIM_MARGIN {
                let alts: Vec<u64> = sims.iter().skip(1).map(|(a, _)| *a as u64).collect();
                resolve(
                    &mut res,
                    &mut warnings,
                    key,
                    addr as u64,
                    Confidence::Medium,
                    "对齐相似度最佳",
                    format!(
                        "相似度 {score:.2}，次优 {:.2}（领先 {margin:.2}）；建议用 wxlink scan 复核",
                        second.map(|(_, s)| s).unwrap_or(0.0)
                    ),
                    alts,
                );
                continue;
            }
        }
        if !sims.is_empty() {
            candidates.insert(key, sims.iter().map(|(a, _)| *a).collect());
            let alts: Vec<u64> = sims.iter().map(|(a, _)| *a as u64).collect();
            push_warning(
                &mut warnings,
                format!(
                    "{key} 相似候选 {} 个（最高 {:.2}），等待虚表/调用链交叉验证",
                    sims.len(),
                    sims.first().map(|x| x.1).unwrap_or(0.0)
                ),
            );
            res.insert(
                key,
                Resolved {
                    value: 0,
                    confidence: Confidence::Manual,
                    method: "多候选未裁决".into(),
                    evidence: format!("最高相似度候选 {} 个，待交叉验证", sims.len()),
                    alternatives: alts,
                },
            );
        }
    }

    // 清理阶段 A 留下的「多候选占位」（resolved()==false 且 new 无意义），
    // 后续若被虚表/调用链定下来会直接覆盖；这里先清掉占位记录避免干扰。
    res.retain(|_, r| r.confidence != Confidence::Manual);

    // ---------- 阶段 B：数据段（可完全自动化） ----------
    if old.sqlite.api_table != 0 {
        let out = relocate_api_table(new_pe, old_pe, &old_funcs, old.sqlite.api_table as u32);
        if let Some((rva, hits)) = out.best {
            let total = out.unique_prologues;
            let tied: Vec<u32> = out
                .candidates
                .iter()
                .copied()
                .filter(|&c| c != rva)
                .collect();
            if tied.is_empty() || out.candidates.len() == 1 {
                resolve(
                    &mut res,
                    &mut warnings,
                    "sqlite.api_table",
                    rva as u64,
                    Confidence::High,
                    "API 表指针指纹唯一命中",
                    format!(
                        "旧表 {total} 个槽位函数序言在新 .text 唯一命中，新表 {hits}/{total} 个槽位指针吻合"
                    ),
                    vec![],
                );
            } else {
                resolve(
                    &mut res,
                    &mut warnings,
                    "sqlite.api_table",
                    rva as u64,
                    Confidence::Medium,
                    "API 表指针指纹最佳候选",
                    format!(
                        "多个表候选，最佳 {hits}/{total} 命中；其余候选见 alternatives，请人工确认"
                    ),
                    tied.into_iter().map(|v| v as u64).collect(),
                );
            }
        } else {
            push_warning(
                &mut warnings,
                format!(
                    "sqlite.api_table 定位失败：旧表 {} 个函数序言在新 .text 唯一命中（需要 >=8 且新 .rdata 里 >=90% 指针吻合）",
                    out.unique_prologues
                ),
            );
        }
    }

    if old.sqlite.sqlite3_vfs != 0 {
        let vfs = find_sqlite3_vfs(new_pe);
        match vfs.as_slice() {
            [one] => resolve(
                &mut res,
                &mut warnings,
                "sqlite.sqlite3_vfs",
                *one as u64,
                Confidence::High,
                "sqlite3_vfs 结构特征唯一命中",
                "iVersion=3, szOsFile=96, mxPathname=1040, pNext=NULL, zName=\"win32\", xOpen 在 .text",
                vec![],
            ),
            many if !many.is_empty() => resolve(
                &mut res,
                &mut warnings,
                "sqlite.sqlite3_vfs",
                many[0] as u64,
                Confidence::Medium,
                "sqlite3_vfs 结构特征多个候选",
                format!("命中 {} 个结构相同/名字为 win32 的候选，需人工确认", many.len()),
                many.iter().skip(1).map(|&v| v as u64).collect(),
            ),
            _ => push_warning(
                &mut warnings,
                "sqlite.sqlite3_vfs 定位失败：.data/.rdata 里没有 zName=\"win32\" 且字段匹配的结构".into(),
            ),
        }
    }

    // ---------- 阶段 C：虚表与模板实例区分 ----------
    // C1: build_param1 若因模板实例多候选，用 param1 虚表槽位指纹区分。
    if let Some(cands) = candidates.get("rva.build_param1").cloned() {
        if old.rva.build_param1 != 0 && old.vtable.param1 != 0 {
            let old_rva = old.rva.build_param1 as u32;
            let old_vt = old.vtable.param1 as u32;
            if let Some(old_body) = body_from(old_pe, &old_funcs, old_rva) {
                if let Some(lea_off) = find_lea_offset_for_target(old_body, old_rva, old_vt) {
                    let mut scored: Vec<(u32, u32, f64)> = Vec::new();
                    for &cand in &cands {
                        let Some(body) = body_from(new_pe, &new_funcs, cand) else {
                            continue;
                        };
                        let Some(vt) = rip_lea_target_at(body, lea_off, cand) else {
                            continue;
                        };
                        if !is_data_rva(new_pe, vt) {
                            continue;
                        }
                        let score =
                            score_vtable(old_pe, &old_funcs, old_vt, new_pe, &new_funcs, vt, 3);
                        scored.push((cand, vt, score));
                    }
                    scored.sort_by(|a, b| b.2.total_cmp(&a.2));
                    let best = scored.first().copied();
                    let second = scored.get(1).copied();
                    if let Some((cand, vt, score)) = best {
                        let margin = score - second.map(|x| x.2).unwrap_or(0.0);
                        if score >= 0.55 && (scored.len() == 1 || margin >= 0.02) {
                            let conf = if score >= 0.90 && margin >= 0.10 {
                                Confidence::High
                            } else {
                                Confidence::Medium
                            };
                            resolve(
                                &mut res,
                                &mut warnings,
                                "rva.build_param1",
                                cand as u64,
                                conf,
                                "模板候选按 param1 虚表评分区分",
                                format!(
                                    "{} 个同/近体候选中该候选虚表 3 槽平均相似度 {score:.2}，次优 {:.2}（lea 偏移 +0x{lea_off:X}）",
                                    scored.len(),
                                    second.map(|x| x.2).unwrap_or(0.0)
                                ),
                                scored
                                    .iter()
                                    .skip(1)
                                    .map(|x| x.0 as u64)
                                    .collect(),
                            );
                            resolve_vtable_param1_from(
                                &mut res,
                                &mut warnings,
                                old,
                                new_pe,
                                &new_funcs,
                                old_pe,
                                &old_funcs,
                                cand,
                                body_from(new_pe, &new_funcs, cand),
                                Some(vt),
                                lea_off,
                                conf,
                            );
                        } else {
                            push_warning(
                                &mut warnings,
                                format!(
                                    "rva.build_param1 的 {} 个模板候选虚表评分无法区分（最高 {score:.2}，次优 {:.2}）",
                                    scored.len(),
                                    second.map(|x| x.2).unwrap_or(0.0)
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    // C2: 已定位的 build_param1 → 顺着旧版里指向 param1 虚表的 lea 偏移找新虚表。
    if !res.contains_key("vtable.param1") {
        if let Some(bp) = res.get("rva.build_param1").cloned() {
            if old.rva.build_param1 != 0 {
                let old_rva = old.rva.build_param1 as u32;
                let bp_rva = bp.value as u32;
                if let (Some(old_body), Some(new_body)) = (
                    body_from(old_pe, &old_funcs, old_rva),
                    body_from(new_pe, &new_funcs, bp_rva),
                ) {
                    if let Some(lea_off) =
                        find_lea_offset_for_target(old_body, old_rva, old.vtable.param1 as u32)
                    {
                        resolve_vtable_param1_from(
                            &mut res,
                            &mut warnings,
                            old,
                            new_pe,
                            &new_funcs,
                            old_pe,
                            &old_funcs,
                            bp_rva,
                            Some(new_body),
                            None,
                            lea_off,
                            bp.confidence,
                        );
                    }
                }
            }
        }
    }

    // C3: factory_a 内指向 block_c 虚表的 lea → block_c；message_c 沿用旧版相对偏移。
    if let Some(fa) = res.get("rva.factory_a").cloned() {
        if old.rva.factory_a != 0 && old.vtable.block_c != 0 {
            let old_rva = old.rva.factory_a as u32;
            let fa_rva = fa.value as u32;
            if let (Some(old_body), Some(new_body)) = (
                body_from(old_pe, &old_funcs, old_rva),
                body_from(new_pe, &new_funcs, fa_rva),
            ) {
                if let Some(lea_off) =
                    find_lea_offset_for_target(old_body, old_rva, old.vtable.block_c as u32)
                {
                    if let Some(vt) = rip_lea_target_at(new_body, lea_off, fa_rva) {
                        if is_data_rva(new_pe, vt) {
                            resolve(
                                &mut res,
                                &mut warnings,
                                "vtable.block_c",
                                vt as u64,
                                Confidence::High,
                                "factory_a 内 lea 偏移一致",
                                format!(
                                    "旧 factory_a 在 +0x{lea_off:X} 用 lea 引用 block_c 虚表，新函数同偏移指向 0x{vt:X}"
                                ),
                                vec![],
                            );
                        }
                    }
                }
            }
        }
    }
    if let Some(bc) = res.get("vtable.block_c").cloned() {
        if old.vtable.block_c != 0 && old.vtable.message_c > old.vtable.block_c {
            let delta = old.vtable.message_c - old.vtable.block_c;
            let new_mc = bc.value + delta;
            if is_data_rva(new_pe, new_mc as u32) {
                resolve(
                    &mut res,
                    &mut warnings,
                    "vtable.message_c",
                    new_mc,
                    Confidence::Medium,
                    "由 block_c + 旧版偏移推导",
                    format!(
                        "旧版 message_c 位于 block_c + 0x{delta:X}；新 block_c 为 0x{:X}，推出 0x{new_mc:X}，需用 ctor 复核",
                        bc.value
                    ),
                    vec![],
                );
            }
        }
    }

    // C4: send_message 是旧版 param1 虚表 slot[2] 指向的函数。
    resolve_send_message_from_vtable(&mut res, &mut warnings, old, old_pe, new_pe);

    // ---------- 阶段 D：调用链交叉验证（E8 调用点偏移 / 唯一调用者反查） ----------
    for _round in 0..8 {
        let mut changed = false;

        // D1 正向：已定位调用者 Y 的旧函数体在偏移 K 调用了未定位的 X →
        // 新 Y 在偏移 K 的 E8 目标就是新 X。
        let resolved_snapshot: Vec<(&'static str, u32)> = res
            .iter()
            .filter(|(k, r)| r.confidence != Confidence::Manual && old_rva_of.contains_key(*k))
            .map(|(k, r)| (*k, r.value as u32))
            .collect();
        for &(key, old_rva) in &old_syms {
            if res.contains_key(key) {
                continue;
            }
            let mut mapped: Vec<(u32, &'static str)> = Vec::new();
            for &(yk, y_new) in &resolved_snapshot {
                let y_old = old_rva_of[yk];
                let old_calls = direct_calls(old_pe, &old_funcs, y_old);
                let sites: Vec<usize> = old_calls
                    .iter()
                    .filter(|(_, t)| *t == old_rva)
                    .map(|(off, _)| *off)
                    .collect();
                if sites.is_empty() {
                    continue;
                }
                let new_calls = direct_calls(new_pe, &new_funcs, y_new);
                for off in sites {
                    if let Some((_, t)) = new_calls.iter().find(|(o, _)| *o == off) {
                        mapped.push((*t, yk));
                    }
                }
            }
            if mapped.is_empty() {
                continue;
            }
            let first = mapped[0].0;
            if mapped.iter().all(|(t, _)| *t == first) {
                let srcs = mapped
                    .iter()
                    .map(|(_, yk)| *yk)
                    .collect::<Vec<_>>()
                    .join(", ");
                resolve(
                    &mut res,
                    &mut warnings,
                    key,
                    first as u64,
                    Confidence::High,
                    "调用点偏移映射",
                    format!("已定位函数 {srcs} 在新旧 DLL 的同偏移 E8 调用指向 0x{first:X}"),
                    vec![],
                );
                changed = true;
            } else {
                let alts: Vec<u64> = mapped.iter().map(|(t, _)| *t as u64).collect();
                push_warning(
                    &mut warnings,
                    format!("{key} 的调用链出现不一致候选: {alts:?}，未自动采用"),
                );
            }
        }

        // D2 反向：已定位被调用者 X 在旧版只有一个调用者函数 C，且 C 对应某个未定位符号 S →
        // 新 X 的唯一调用者就是新 S（并核对调用点相对偏移一致）。
        let resolved_now: Vec<(&'static str, u32)> = res
            .iter()
            .filter(|(k, r)| r.confidence != Confidence::Manual && old_rva_of.contains_key(*k))
            .map(|(k, r)| (*k, r.value as u32))
            .collect();
        for &(xk, x_new) in &resolved_now {
            let x_old = old_rva_of[xk];
            let old_callers = callers_of(old_pe, &old_funcs, x_old);
            let unique_old: HashSet<u32> = old_callers.iter().map(|(_, c)| *c).collect();
            if unique_old.len() != 1 {
                continue;
            }
            let old_caller = *unique_old.iter().next().unwrap();
            let Some(&sk) = sym_of_old_rva.get(&old_caller) else {
                continue;
            };
            if res.contains_key(sk) || sk == xk {
                continue;
            }
            let new_callers = callers_of(new_pe, &new_funcs, x_new);
            let unique_new: HashSet<u32> = new_callers.iter().map(|(_, c)| *c).collect();
            if unique_new.len() != 1 {
                continue;
            }
            let new_caller = *unique_new.iter().next().unwrap();
            // 核对调用点相对调用者起点的偏移一致（旧版 prep→dispatch 的 +0x158 就靠这个）。
            let old_offs: HashSet<u32> = old_callers
                .iter()
                .filter(|(_, c)| *c == old_caller)
                .map(|(s, c)| s - c)
                .collect();
            let new_offs: HashSet<u32> = new_callers
                .iter()
                .filter(|(_, c)| *c == new_caller)
                .map(|(s, c)| s - c)
                .collect();
            if old_offs != new_offs {
                push_warning(
                    &mut warnings,
                    format!(
                        "{sk} 唯一调用者反查偏移不一致：旧 {old_offs:?} vs 新 {new_offs:?}，未自动采用"
                    ),
                );
                continue;
            }
            resolve(
                &mut res,
                &mut warnings,
                sk,
                new_caller as u64,
                Confidence::High,
                "唯一调用者反查",
                format!(
                    "旧版 {xk} 只有调用者 {old_caller:X}（即 {sk}），新版唯一调用者 0x{new_caller:X}，调用点偏移 {old_offs:?} 一致"
                ),
                vec![],
            );
            changed = true;
        }

        if !changed {
            break;
        }
    }

    // 虚表再次兜底：param1 可能在调用链之后才确定（目前不会，但保持顺序无关）。
    resolve_send_message_from_vtable(&mut res, &mut warnings, old, old_pe, new_pe);

    // 阶段 A 记下的「多候选」警告，如果后续已被虚表/调用链高置信解决，
    // 就不再作为警告展示（否则用户会以为该字段仍待裁决，方法/依据里已写明来源）。
    warnings.retain(|w| {
        !res.iter()
            .any(|(key, r)| w.starts_with(&format!("{key} ")) && r.confidence == Confidence::High)
    });

    // ---------- 汇总字段 ----------
    let mut fields: Vec<FieldResult> = Vec::new();
    let old_values: [(&str, u64); 19] = [
        ("rva.factory_a", old.rva.factory_a),
        ("rva.wxmalloc", old.rva.wxmalloc),
        ("rva.build_param1", old.rva.build_param1),
        ("rva.dispatch_52f0", old.rva.dispatch_52f0),
        ("rva.prep_5060", old.rva.prep_5060),
        ("rva.send_message", old.rva.send_message),
        ("rva.create_param2", old.rva.create_param2),
        ("rva.copy_param2", old.rva.copy_param2),
        ("vtable.param1", old.vtable.param1),
        ("vtable.message_c", old.vtable.message_c),
        ("vtable.block_c", old.vtable.block_c),
        ("global.dispatcher_root", old.global.dispatcher_root),
        ("global.sender_offset", old.global.sender_offset),
        ("sqlite.api_table", old.sqlite.api_table),
        ("sqlite.sqlite3_vfs", old.sqlite.sqlite3_vfs),
        ("struct.msg_receiver", old.r#struct.msg_receiver),
        ("struct.msg_content", old.r#struct.msg_content),
        ("struct.msg_type", old.r#struct.msg_type),
        ("struct.msg_flag_1c8", old.r#struct.msg_flag_1c8),
    ];
    for (name, old_val) in old_values {
        let alts = candidates
            .get(name)
            .map(|v| v.iter().map(|&x| x as u64).collect())
            .unwrap_or_default();
        let (field, confidence, method, evidence, new, alternatives) = if name
            .starts_with("global.")
        {
            let (method, evidence) = if name == "global.sender_offset" {
                (
                    "需实测（沿用旧值）",
                    "结构内偏移通常稳定，但必须用已验证版本的 dispatcher 指针实测确认",
                )
            } else {
                (
                    "需实测（沿用旧值）",
                    "全局 dispatcher 指针跨版本必变；草稿保留旧值仅作占位，verified=false 时不会解引用",
                )
            };
            (
                name.to_string(),
                Confidence::Manual,
                method.to_string(),
                evidence.to_string(),
                Some(old_val),
                vec![],
            )
        } else if name.starts_with("struct.") {
            (
                name.to_string(),
                Confidence::Manual,
                "沿用旧版".to_string(),
                "消息对象字段偏移跨版本通常稳定；请用 message_c 构造函数复核".to_string(),
                Some(old_val),
                vec![],
            )
        } else if let Some(r) = res.get(name) {
            (
                name.to_string(),
                r.confidence,
                r.method.clone(),
                r.evidence.clone(),
                Some(r.value),
                r.alternatives.clone(),
            )
        } else {
            (
                name.to_string(),
                Confidence::Manual,
                "未定位".to_string(),
                if old_val == 0 {
                    "旧 profile 此项为 0，无需/无法自动定位".to_string()
                } else {
                    "自动定位没有找到可靠结果；未定位字段写 0，请用 wxlink scan 手工定位"
                        .to_string()
                },
                None,
                alts,
            )
        };
        fields.push(FieldResult {
            field,
            old: old_val,
            new: new.filter(|v| *v != 0 || old_val == 0),
            confidence,
            method,
            evidence,
            alternatives,
        });
    }

    AdaptReport {
        old_version: old.meta.weixin_version.clone(),
        new_version: new_meta.weixin_version.clone(),
        fields,
        warnings,
    }
}

/// 由已定位的 build_param1 在旧版 lea 偏移处取新 `param1` 虚表。
#[allow(clippy::too_many_arguments)]
fn resolve_vtable_param1_from(
    res: &mut BTreeMap<&'static str, Resolved>,
    warnings: &mut Vec<String>,
    old: &Profile,
    new_pe: &PeImage,
    new_funcs: &[(u32, u32)],
    old_pe: &PeImage,
    old_funcs: &[(u32, u32)],
    bp_rva: u32,
    new_body: Option<&[u8]>,
    known_vt: Option<u32>,
    lea_off: usize,
    parent_conf: Confidence,
) {
    if res.contains_key("vtable.param1") {
        return;
    }
    let Some(new_body) = new_body else { return };
    let Some(vt) = known_vt.or_else(|| rip_lea_target_at(new_body, lea_off, bp_rva)) else {
        return;
    };
    if !is_data_rva(new_pe, vt) {
        push_warning(
            warnings,
            format!("vtable.param1 推导结果 0x{vt:X} 不在数据段，忽略"),
        );
        return;
    }
    let score = score_vtable(
        old_pe,
        old_funcs,
        old.vtable.param1 as u32,
        new_pe,
        new_funcs,
        vt,
        3,
    );
    let conf = if parent_conf == Confidence::High && score >= 0.80 {
        Confidence::High
    } else {
        Confidence::Medium
    };
    resolve(
        res,
        warnings,
        "vtable.param1",
        vt as u64,
        conf,
        "build_param1 内 lea 偏移指向虚表",
        format!(
            "旧版 build_param1 在 +0x{lea_off:X} 用 lea 引用 param1 虚表，新函数同偏移指向 0x{vt:X}；3 槽平均相似度 {score:.2}"
        ),
        vec![],
    );
}

/// 如果旧版 `param1` 虚表 slot[2] 正好是 `send_message`，则新 `send_message` 就是新虚表 slot[2]。
fn resolve_send_message_from_vtable(
    res: &mut BTreeMap<&'static str, Resolved>,
    warnings: &mut Vec<String>,
    old: &Profile,
    old_pe: &PeImage,
    new_pe: &PeImage,
) {
    // 已有高置信结果就不重复推导；只有「对齐相似度」这类中置信结果时，
    // 虚表 slot[2] 的强证据应当覆盖（resolve 同值且更高置信会升级 method）。
    if res
        .get("rva.send_message")
        .is_some_and(|r| r.confidence == Confidence::High)
    {
        return;
    }
    let Some(vt) = res.get("vtable.param1") else {
        return;
    };
    if old.vtable.param1 == 0 || old.rva.send_message == 0 {
        return;
    }
    let Some(old_slot2) = old_pe.read_u64((old.vtable.param1 + 2 * 8) as u32) else {
        return;
    };
    let old_slot2_rva = old_slot2.wrapping_sub(old_pe.image_base);
    if old_slot2_rva != old.rva.send_message {
        return;
    }
    let Some(new_slot2) = new_pe.read_u64(vt.value as u32 + 2 * 8) else {
        return;
    };
    if new_slot2 <= new_pe.image_base {
        return;
    }
    let new_rva64 = new_slot2 - new_pe.image_base;
    if new_rva64 > u32::MAX as u64 {
        return;
    }
    let new_rva = new_rva64 as u32;
    if !in_text(new_pe, new_rva) {
        push_warning(
            warnings,
            format!("新 param1 虚表 slot[2]=0x{new_slot2:X} 不在 .text，忽略"),
        );
        return;
    }
    resolve(
        res,
        warnings,
        "rva.send_message",
        new_rva as u64,
        Confidence::High,
        "param1 虚表 slot[2]",
        format!(
            "旧版 {} 的 param1 虚表 slot[2] 指向 send_message 0x{:X}；新虚表 slot[2] 解得 0x{new_rva:X}",
            old.meta.weixin_version, old.rva.send_message
        ),
        vec![],
    );
}

/// 命令行入口用：从 DLL 路径猜版本号（父目录名形如 `4.2.1.57`）。
pub fn infer_version_from_path(path: &std::path::Path) -> Option<String> {
    let parent = path.parent()?.file_name()?.to_str()?;
    let parts: Vec<&str> = parent.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        Some(parent.to_string())
    } else {
        None
    }
}

/// CLI 用：校验适配输入的基本前提（错误信息直接告诉用户下一步）。
pub fn check_old_dll(old: &Profile, old_dll: &std::path::Path) -> crate::Result<()> {
    if !old_dll.is_file() {
        return Err(WxError::Other(format!(
            "找不到旧版 Weixin.dll: {}。请用 --old-dll 指定与 profile {} 对应的 DLL（适配需要读旧函数体/旧虚表/旧 API 表）",
            old_dll.display(),
            old.meta.weixin_version
        )));
    }
    let (size, sha) = crate::profile::FileDigestCache::new().get_or_hash(old_dll)?;
    if size != old.meta.dll_size || !sha.eq_ignore_ascii_case(&old.meta.dll_sha256) {
        return Err(WxError::Other(format!(
            "--old-dll 与 profile {} 的 meta 不匹配（期望 size={} sha256={}...，实际 size={} sha256={}...）；请确认 --from 选对了模板",
            old.meta.weixin_version,
            old.meta.dll_size,
            old.meta.dll_sha256.get(..12).unwrap_or(&old.meta.dll_sha256),
            size,
            sha.get(..12).unwrap_or(&sha)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 极简合成 PE 构造器：只生成适配分析需要的头 + `.text`/`.pdata`/`.rdata`/`.data`。
    struct PeBuilder {
        image_base: u64,
        text: Vec<u8>,
        pdata: Vec<(u32, u32)>,
        rdata: Vec<u8>,
        data: Vec<u8>,
    }

    const TEXT_VA: u32 = 0x1000;
    const PDATA_VA: u32 = 0x4000;
    const RDATA_VA: u32 = 0x5000;
    const DATA_VA: u32 = 0x8000;

    impl PeBuilder {
        fn new() -> Self {
            Self {
                image_base: 0x1800_0000,
                text: vec![0xCC; 0x3000],
                pdata: Vec::new(),
                rdata: vec![0; 0x1000],
                data: vec![0; 0x1000],
            }
        }

        fn put_func(&mut self, rva: u32, body: &[u8]) {
            let off = (rva - TEXT_VA) as usize;
            self.text[off..off + body.len()].copy_from_slice(body);
            self.pdata.push((rva, rva + body.len() as u32));
        }

        fn put_rdata(&mut self, rva: u32, bytes: &[u8]) {
            let off = (rva - RDATA_VA) as usize;
            self.rdata[off..off + bytes.len()].copy_from_slice(bytes);
        }

        fn put_data(&mut self, rva: u32, bytes: &[u8]) {
            let off = (rva - DATA_VA) as usize;
            self.data[off..off + bytes.len()].copy_from_slice(bytes);
        }

        fn put_ptr(&mut self, section: &str, rva: u32, target_rva: u32) {
            let v = (self.image_base + target_rva as u64).to_le_bytes();
            match section {
                "rdata" => self.put_rdata(rva, &v),
                "data" => self.put_data(rva, &v),
                _ => panic!("unsupported section"),
            }
        }

        fn build(&self) -> Vec<u8> {
            // 布局: [text 0x3000][pdata raw][rdata 0x1000][data 0x1000]
            let mut pdata_bytes = Vec::new();
            for &(b, e) in &self.pdata {
                pdata_bytes.extend_from_slice(&b.to_le_bytes());
                pdata_bytes.extend_from_slice(&e.to_le_bytes());
                pdata_bytes.extend_from_slice(&0u32.to_le_bytes());
            }
            let pdata_len = pdata_bytes.len().max(12);
            let padded_pdata = pdata_len.div_ceil(12) * 12;

            let mut out = vec![0u8; 0x7800];
            out[0..2].copy_from_slice(b"MZ");
            out[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            let coff = 0x80usize;
            out[coff..coff + 4].copy_from_slice(b"PE\0\0");
            out[coff + 4..coff + 6].copy_from_slice(&0x8664u16.to_le_bytes());
            out[coff + 6..coff + 8].copy_from_slice(&4u16.to_le_bytes());
            out[coff + 20..coff + 22].copy_from_slice(&0xF0u16.to_le_bytes());
            let opt = coff + 24;
            out[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
            out[opt + 24..opt + 32].copy_from_slice(&self.image_base.to_le_bytes());
            out[opt + 56..opt + 60].copy_from_slice(&0x10000u32.to_le_bytes());
            out[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
            let sec_off = opt + 0xF0;
            let write_sec =
                |out: &mut Vec<u8>, i: usize, name: &str, va: u32, size: u32, raw_off: u32| {
                    let s = sec_off + i * 40;
                    let nb = name.as_bytes();
                    out[s..s + nb.len()].copy_from_slice(nb);
                    out[s + 8..s + 12].copy_from_slice(&size.to_le_bytes());
                    out[s + 12..s + 16].copy_from_slice(&va.to_le_bytes());
                    out[s + 16..s + 20].copy_from_slice(&size.to_le_bytes());
                    out[s + 20..s + 24].copy_from_slice(&raw_off.to_le_bytes());
                };
            write_sec(&mut out, 0, ".text", TEXT_VA, 0x3000, 0xC00);
            write_sec(&mut out, 1, ".pdata", PDATA_VA, padded_pdata as u32, 0x3C00);
            let rdata_off = (0x3C00 + padded_pdata).div_ceil(0x200) * 0x200;
            let data_off = rdata_off + 0x1000;
            write_sec(&mut out, 2, ".rdata", RDATA_VA, 0x1000, rdata_off as u32);
            write_sec(&mut out, 3, ".data", DATA_VA, 0x1000, data_off as u32);
            out.resize(data_off + 0x1000, 0);
            out[0xC00..0xC00 + self.text.len()].copy_from_slice(&self.text);
            out[0x3C00..0x3C00 + pdata_bytes.len()].copy_from_slice(&pdata_bytes);
            out[rdata_off..rdata_off + 0x1000].copy_from_slice(&self.rdata);
            out[data_off..data_off + 0x1000].copy_from_slice(&self.data);
            out
        }
    }

    fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wxlink-adapt-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn infer_version_from_path_works() {
        let p = std::path::Path::new(r"C:\Program Files\Tencent\Weixin\4.2.1.57\Weixin.dll");
        assert_eq!(infer_version_from_path(p).as_deref(), Some("4.2.1.57"));
        let p = std::path::Path::new(r"C:\tmp\Weixin.dll");
        assert_eq!(infer_version_from_path(p), None);
    }

    #[test]
    fn aligned_similarity_prefers_shifted_copy() {
        let a = vec![
            0x55u8, 0x48, 0x89, 0xE5, 0xE8, 1, 2, 3, 4, 0xC3, 0, 0, 0, 0, 0, 0,
        ];
        let mut b = a.clone();
        b[5] = 9;
        let mut c = vec![0xAAu8; 16];
        c[0] = 0x55;
        assert!(aligned_similarity(&a, &b) > 0.9);
        assert!(aligned_similarity(&a, &c) < 0.3);
    }

    #[test]
    fn rip_lea_helpers_roundtrip() {
        // lea rcx, [rip+disp] 位于偏移 4，目标 0x5000
        let func_rva = 0x1000u32;
        let mut body = vec![0x90u8; 16];
        let insn_rva = func_rva + 4;
        let disp = 0x5000i64 - (insn_rva as i64 + 7);
        body[4] = 0x48;
        body[5] = 0x8D;
        body[6] = 0x0D;
        body[7..11].copy_from_slice(&(disp as i32).to_le_bytes());
        let refs = rip_lea_refs(&body, func_rva);
        assert_eq!(refs, vec![(4, 0x5000)]);
        assert_eq!(rip_lea_target_at(&body, 4, func_rva), Some(0x5000));
        assert_eq!(find_lea_offset_for_target(&body, func_rva, 0x5000), Some(4));
    }

    #[test]
    fn unique_find_requires_exactly_one() {
        assert_eq!(unique_find(b"xxABxx", b"AB"), Some(2));
        assert_eq!(unique_find(b"ABxxAB", b"AB"), None);
        assert_eq!(unique_find(b"xxxx", b"AB"), None);
    }

    impl PeBuilder {
        fn put_api_table(&mut self, table_rva: u32, slot_base: usize, fn_rvas: &[u32]) {
            for (k, &fn_rva) in fn_rvas.iter().enumerate() {
                self.put_ptr("rdata", table_rva + ((slot_base + k) * 8) as u32, fn_rva);
            }
        }

        fn put_vfs(&mut self, rva: u32, zname_rva: u32, xopen_rva: u32) {
            let mut b = vec![0u8; 0x30];
            b[0..4].copy_from_slice(&3u32.to_le_bytes());
            b[4..8].copy_from_slice(&96u32.to_le_bytes());
            b[8..16].copy_from_slice(&1040u64.to_le_bytes());
            b[0x18..0x20].copy_from_slice(&(self.image_base + zname_rva as u64).to_le_bytes());
            b[0x28..0x30].copy_from_slice(&(self.image_base + xopen_rva as u64).to_le_bytes());
            self.put_data(rva, &b);
        }
    }

    /// 可重复但彼此不同的填充字节，避开 0xE8（call）和 0xCC（int3）。
    fn filler(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| 0x50u8.wrapping_add(((i as u32 * 13 + seed as u32 * 29) % 0x30) as u8))
            .collect()
    }

    fn lea_riprel(body: &mut [u8], off: usize, func_rva: u32, target_rva: u32) {
        let disp = target_rva as i64 - (func_rva as i64 + off as i64 + 7);
        body[off] = 0x48;
        body[off + 1] = 0x8D;
        body[off + 2] = 0x0D;
        body[off + 3..off + 7].copy_from_slice(&(disp as i32).to_le_bytes());
    }

    fn call_rel(body: &mut [u8], off: usize, func_rva: u32, target_rva: u32) {
        let disp = target_rva as i64 - (func_rva as i64 + off as i64 + 5);
        body[off] = 0xE8;
        body[off + 1..off + 5].copy_from_slice(&(disp as i32).to_le_bytes());
    }

    fn func_body(len: usize, seed: u8) -> Vec<u8> {
        filler(len, seed)
    }

    fn api_fn_body(k: u8) -> Vec<u8> {
        let mut b = vec![0x48, 0x83, 0xEC, 0x28, 0xB8];
        b.push(k);
        b.extend_from_slice(&[0x00, 0x00, 0x00]);
        b.extend_from_slice(&filler(15, 200 + k));
        b
    }

    fn old_profile() -> Profile {
        Profile {
            meta: Meta {
                weixin_version: "1.0.0.0".into(),
                dll_size: 123,
                dll_sha256: "AA".repeat(32),
            },
            rva: crate::profile::Rva {
                factory_a: 0x1000,
                wxmalloc: 0x1100,
                build_param1: 0x1200,
                dispatch_52f0: 0x1560,
                prep_5060: 0x1500,
                send_message: 0x1620,
                create_param2: 0x1700,
                copy_param2: 0x1780,
            },
            vtable: crate::profile::Vtable {
                param1: 0x5800,
                message_c: 0x58D0,
                block_c: 0x5840,
            },
            global: crate::profile::Global {
                dispatcher_root: 0x9000,
                sender_offset: 0x310,
                verified: true,
            },
            sqlite: crate::profile::Sqlite {
                api_table: 0x5000,
                sqlite3_vfs: 0x8100,
                slots: crate::profile::SqliteApiSlots::default(),
            },
            r#struct: crate::profile::StructOffsets {
                msg_receiver: 0x0B0,
                msg_content: 0x758,
                msg_type: 0x118,
                msg_flag_1c8: 0x1C8,
            },
            send_layout: crate::profile::SendLayout::default(),
            qt: Default::default(),
            recall: Default::default(),
            ui_enhance: Default::default(),
        }
    }

    fn build_old_image() -> PeBuilder {
        let mut b = PeBuilder::new();
        // 0x1000 factory_a：lea @8 -> block_c 虚表 0x5840
        let mut factory = func_body(64, 1);
        lea_riprel(&mut factory, 8, 0x1000, 0x5840);
        b.put_func(0x1000, &factory);
        // 0x1100 wxmalloc：逐字节不变
        b.put_func(0x1100, &func_body(32, 2));
        // 0x1200 build_param1：lea @16 -> param1 虚表 0x5800
        let mut bp = func_body(128, 3);
        lea_riprel(&mut bp, 16, 0x1200, 0x5800);
        b.put_func(0x1200, &bp);
        // 0x1500 prep：call @32 -> dispatch 0x1560
        let mut prep = func_body(64, 4);
        call_rel(&mut prep, 32, 0x1500, 0x1560);
        b.put_func(0x1500, &prep);
        // 0x1560 dispatch：call @8 -> create_param2 0x1700
        let mut dispatch = func_body(64, 5);
        call_rel(&mut dispatch, 8, 0x1560, 0x1700);
        b.put_func(0x1560, &dispatch);
        // param1 虚表三个槽位函数
        b.put_func(0x1600, &func_body(16, 10));
        b.put_func(0x1610, &func_body(16, 11));
        b.put_func(0x1620, &func_body(16, 12));
        // create / copy
        b.put_func(0x1700, &func_body(32, 13));
        b.put_func(0x1780, &func_body(40, 14));
        for k in 0..8u8 {
            b.put_func(0x2000 + k as u32 * 0x20, &api_fn_body(k));
        }
        // 数据段
        let old_api_fns: Vec<u32> = (0..8u8).map(|k| 0x2000 + k as u32 * 0x20).collect();
        b.put_api_table(0x5000, 20, &old_api_fns);
        b.put_ptr("rdata", 0x5800, 0x1600);
        b.put_ptr("rdata", 0x5808, 0x1610);
        b.put_ptr("rdata", 0x5810, 0x1620);
        b.put_ptr("rdata", 0x5840, 0x1100);
        b.put_ptr("rdata", 0x5848, 0x1000);
        b.put_ptr("rdata", 0x5850, 0x1780);
        b.put_ptr("rdata", 0x58D0, 0x1500);
        b.put_rdata(0x5F00, b"win32\0");
        b.put_vfs(0x8100, 0x5F00, 0x1100);
        b
    }

    fn build_new_image() -> PeBuilder {
        let mut b = PeBuilder::new();
        let old = build_old_image();

        // wxmalloc：0x1100 -> 0x1200，逐字节不变
        let wx = old.text[(0x1100 - TEXT_VA) as usize..(0x1120 - TEXT_VA) as usize].to_vec();
        b.put_func(0x1200, &wx);
        // build_param1 两个模板候选：body 相同，只有 lea 的目标虚表不同
        let old_bp = &old.text[(0x1200 - TEXT_VA) as usize..(0x1280 - TEXT_VA) as usize];
        let mut bp_wrong = old_bp.to_vec();
        lea_riprel(&mut bp_wrong, 16, 0x1300, 0x5C00);
        b.put_func(0x1300, &bp_wrong);
        let mut bp_right = old_bp.to_vec();
        // 新 param1 虚表放在 0x5B00（与旧 0x5800 不同，因此候选 body 与旧 body 不是逐字节相等）
        lea_riprel(&mut bp_right, 16, 0x1400, 0x5B00);
        b.put_func(0x1400, &bp_right);
        // prep：0x1500 -> 0x1600（prep 与 dispatch 同步 +0x100，rel32 不变 → 逐字节相同）
        let prep = old.text[(0x1500 - TEXT_VA) as usize..(0x1540 - TEXT_VA) as usize].to_vec();
        b.put_func(0x1600, &prep);
        // dispatch：0x1560 -> 0x1660，函数体大幅改动（无法靠前序/相似度定位），
        // 只剩调用点偏移（prep +0x20）和内部 call @8 -> create 可识别。
        let mut dispatch = func_body(64, 90);
        call_rel(&mut dispatch, 8, 0x1660, 0x1800);
        b.put_func(0x1660, &dispatch);
        // create_param2：0x1700 -> 0x1800，函数体大幅改动，只能靠 dispatch 的调用点定位
        b.put_func(0x1800, &func_body(32, 91));
        // copy_param2：0x1780 -> 0x1880，逐字节不变
        let copy = old.text[(0x1780 - TEXT_VA) as usize..(0x17A8 - TEXT_VA) as usize].to_vec();
        b.put_func(0x1880, &copy);
        // 新的 param1 虚表槽位函数：前两个逐字节不变，send_message 改 1 字节
        let sib = old.text[(0x1600 - TEXT_VA) as usize..(0x1610 - TEXT_VA) as usize].to_vec();
        b.put_func(0x1900, &sib);
        let logic = old.text[(0x1610 - TEXT_VA) as usize..(0x1620 - TEXT_VA) as usize].to_vec();
        b.put_func(0x1910, &logic);
        let mut send = old.text[(0x1620 - TEXT_VA) as usize..(0x1630 - TEXT_VA) as usize].to_vec();
        send[15] = send[15].wrapping_add(1);
        b.put_func(0x1920, &send);
        // 错误模板虚表指向的诱饵函数（体不同，评分会低）
        for (i, rva) in [0x1A00u32, 0x1A20, 0x1A40].into_iter().enumerate() {
            let mut decoy = vec![0x90u8; 15];
            decoy.push(0xC3);
            decoy[0] = 0xB8;
            decoy[1] = i as u8 + 0x40;
            b.put_func(rva, &decoy);
        }
        // factory_a：0x1000 -> 0x1B00，lea @8 目标改为新 block_c 虚表 0x5A40
        let old_fa = &old.text[(0x1000 - TEXT_VA) as usize..(0x1040 - TEXT_VA) as usize];
        let mut fa = old_fa.to_vec();
        lea_riprel(&mut fa, 8, 0x1B00, 0x5A40);
        b.put_func(0x1B00, &fa);
        // API 表用的函数：0x2000+k*0x20 -> 0x2200+k*0x20，序言逐字节不变
        for k in 0..8u8 {
            b.put_func(0x2200 + k as u32 * 0x20, &api_fn_body(k));
        }
        // 数据段
        let new_api_fns: Vec<u32> = (0..8u8).map(|k| 0x2200 + k as u32 * 0x20).collect();
        b.put_api_table(0x5200, 20, &new_api_fns);
        // 新 param1 虚表 0x5B00
        b.put_ptr("rdata", 0x5B00, 0x1900);
        b.put_ptr("rdata", 0x5B08, 0x1910);
        b.put_ptr("rdata", 0x5B10, 0x1920);
        // 错误模板虚表 0x5C00
        b.put_ptr("rdata", 0x5C00, 0x1A00);
        b.put_ptr("rdata", 0x5C08, 0x1A20);
        b.put_ptr("rdata", 0x5C10, 0x1A40);
        // 新 block_c 虚表 0x5A40，message_c = +0x90 = 0x5AD0
        b.put_ptr("rdata", 0x5A40, 0x1200);
        b.put_ptr("rdata", 0x5A48, 0x1B00);
        b.put_ptr("rdata", 0x5A50, 0x1880);
        b.put_ptr("rdata", 0x5AD0, 0x1600);
        b.put_rdata(0x5F00, b"win32\0");
        b.put_vfs(0x8200, 0x5F00, 0x1200);
        b
    }

    #[test]
    fn synthetic_adapt_locates_everything_and_writes_unverified_draft() {
        let old_bytes = build_old_image().build();
        let new_bytes = build_new_image().build();
        let old_path = write_temp("old.dll", &old_bytes);
        let new_path = write_temp("new.dll", &new_bytes);
        let old_pe = PeImage::load(&old_path).unwrap();
        let new_pe = PeImage::load(&new_path).unwrap();
        let old = old_profile();
        let new_meta = Meta {
            weixin_version: "1.0.0.1".into(),
            dll_size: new_bytes.len() as u64,
            dll_sha256: "BB".repeat(32),
        };

        let report = adapt_profile(&new_pe, &old_pe, &old, &new_meta);

        let expect: [(&str, u64); 15] = [
            ("rva.factory_a", 0x1B00),
            ("rva.wxmalloc", 0x1200),
            ("rva.build_param1", 0x1400),
            ("rva.dispatch_52f0", 0x1660),
            ("rva.prep_5060", 0x1600),
            ("rva.send_message", 0x1920),
            ("rva.create_param2", 0x1800),
            ("rva.copy_param2", 0x1880),
            ("vtable.param1", 0x5B00),
            ("vtable.message_c", 0x5AD0),
            ("vtable.block_c", 0x5A40),
            ("sqlite.api_table", 0x5200),
            ("sqlite.sqlite3_vfs", 0x8200),
            ("global.dispatcher_root", 0x9000),
            ("global.sender_offset", 0x310),
        ];
        for (field, want) in expect {
            let fr = report
                .field(field)
                .unwrap_or_else(|| panic!("缺字段 {field}"));
            assert_eq!(
                fr.new,
                Some(want),
                "{field}: method={} evidence={} warnings={:?}",
                fr.method,
                fr.evidence,
                report.warnings
            );
        }

        // 关键定位依据的断言（回归时能直接看出哪条线索断了）
        assert_eq!(
            report.field("rva.prep_5060").unwrap().method,
            "字节完全一致（唯一）"
        );
        assert_eq!(
            report.field("rva.wxmalloc").unwrap().method,
            "字节完全一致（唯一）"
        );
        assert_eq!(
            report.field("rva.copy_param2").unwrap().method,
            "字节完全一致（唯一）"
        );
        assert!(report
            .field("rva.factory_a")
            .unwrap()
            .method
            .contains("对齐相似度"));
        assert!(report
            .field("rva.build_param1")
            .unwrap()
            .method
            .contains("虚表评分"));
        assert_eq!(
            report.field("rva.dispatch_52f0").unwrap().method,
            "调用点偏移映射"
        );
        assert_eq!(
            report.field("rva.create_param2").unwrap().method,
            "调用点偏移映射"
        );
        assert_eq!(
            report.field("vtable.param1").unwrap().method,
            "build_param1 内 lea 偏移指向虚表"
        );
        assert_eq!(
            report.field("vtable.block_c").unwrap().method,
            "factory_a 内 lea 偏移一致"
        );
        assert_eq!(
            report.field("vtable.message_c").unwrap().method,
            "由 block_c + 旧版偏移推导"
        );
        assert_eq!(
            report.field("rva.send_message").unwrap().method,
            "param1 虚表 slot[2]"
        );
        assert_eq!(
            report.field("rva.send_message").unwrap().confidence,
            Confidence::High
        );
        assert_eq!(
            report.field("sqlite.api_table").unwrap().method,
            "API 表指针指纹唯一命中"
        );
        assert_eq!(
            report.field("sqlite.sqlite3_vfs").unwrap().method,
            "sqlite3_vfs 结构特征唯一命中"
        );

        // 全局指针永远不能自动验证；草稿必须 verified=false 且能被 Profile 解析。
        let toml_text = report.render_toml(&new_meta);
        let parsed: Profile = toml::from_str(&toml_text)
            .unwrap_or_else(|e| panic!("草稿 TOML 解析失败: {e}\n{toml_text}"));
        assert_eq!(parsed.meta.weixin_version, "1.0.0.1");
        assert!(
            !parsed.global.verified,
            "自动生成的草稿绝不能 verified=true"
        );
        assert_eq!(parsed.rva.factory_a, 0x1B00);
        assert_eq!(parsed.rva.build_param1, 0x1400);
        assert_eq!(parsed.rva.send_message, 0x1920);
        assert_eq!(parsed.vtable.param1, 0x5B00);
        assert_eq!(parsed.sqlite.api_table, 0x5200);
        assert_eq!(parsed.sqlite.sqlite3_vfs, 0x8200);
        assert!(toml_text.contains("verified        = false"));
        assert!(toml_text.contains("# [高置信]"));
        assert!(toml_text.contains("# [待实测（当前沿用旧值）]"));
        assert_eq!(
            report.unresolved().len(),
            0,
            "这个合成样本里所有字段都应能被定位: {:?}",
            report.unresolved()
        );
        assert_eq!(
            report.manual().len(),
            6,
            "2 个全局 + 4 个结构体偏移必须人工复核"
        );
    }

    #[test]
    fn unresolved_fields_render_zero_and_keep_old_in_comment() {
        // 用一份和旧 DLL 完全无关的“新 DLL”触发大量未定位，检查草稿写出 0 而不是旧地址。
        let old_bytes = build_old_image().build();
        let old_path = write_temp("old2.dll", &old_bytes);
        let old_pe = PeImage::load(&old_path).unwrap();
        let mut blank = PeBuilder::new();
        blank.put_func(0x1100, &[0x90; 32]);
        let new_bytes = blank.build();
        let new_path = write_temp("new2.dll", &new_bytes);
        let new_pe = PeImage::load(&new_path).unwrap();
        let old = old_profile();
        let meta = Meta {
            weixin_version: "2.0.0.0".into(),
            dll_size: new_bytes.len() as u64,
            dll_sha256: "CC".repeat(32),
        };
        let report = adapt_profile(&new_pe, &old_pe, &old, &meta);
        let fa = report.field("rva.factory_a").unwrap();
        assert_eq!(fa.new, None, "完全不同的 DLL 不应凭空定位 factory_a");
        let draft = report.render_toml(&meta);
        let parsed: Profile = toml::from_str(&draft).unwrap();
        assert_eq!(parsed.rva.factory_a, 0, "未定位字段必须写 0，不能沿旧地址");
        assert!(draft.contains("旧版值 0x1000 仅作参考"));
        assert!(!parsed.global.verified);
        assert_eq!(
            parsed.global.dispatcher_root, 0x9000,
            "globals 只保留旧值占位"
        );
    }

    /// 用本机真实 4.2.1.57 DLL 做「自适配」回归：自动定位结果必须与已验证 profile 完全一致。
    ///
    /// 该测试默认忽略（需要本机安装微信 4.2.1.57，文件约 212 MB，耗时 5~10 秒）：
    /// `cargo test -p wxlink-core --lib adapt -- --ignored`
    #[test]
    #[ignore = "需要本机安装 C:\\Program Files\\Tencent\\Weixin\\4.2.1.57\\Weixin.dll"]
    fn real_dll_self_adapt_matches_verified_profile() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");
        let dll = std::path::Path::new(r"C:\Program Files\Tencent\Weixin\4.2.1.57\Weixin.dll");
        if !dll.is_file() {
            eprintln!("跳过：本机没有 {}（仅开发机可跑）", dll.display());
            return;
        }
        let old = crate::profile::ProfileSet::load_file(&root.join("profiles/4.2.1.57.toml"))
            .expect("加载 4.2.1.57 profile");
        let pe = PeImage::load(dll).expect("加载真实 DLL");
        let meta = Meta {
            weixin_version: "4.2.1.57".into(),
            dll_size: std::fs::metadata(dll).unwrap().len(),
            dll_sha256: old.meta.dll_sha256.clone(),
        };
        let report = adapt_profile(&pe, &pe, &old, &meta);
        let expect: [(&str, u64); 13] = [
            ("rva.factory_a", old.rva.factory_a),
            ("rva.wxmalloc", old.rva.wxmalloc),
            ("rva.build_param1", old.rva.build_param1),
            ("rva.dispatch_52f0", old.rva.dispatch_52f0),
            ("rva.prep_5060", old.rva.prep_5060),
            ("rva.send_message", old.rva.send_message),
            ("rva.create_param2", old.rva.create_param2),
            ("rva.copy_param2", old.rva.copy_param2),
            ("vtable.param1", old.vtable.param1),
            ("vtable.message_c", old.vtable.message_c),
            ("vtable.block_c", old.vtable.block_c),
            ("sqlite.api_table", old.sqlite.api_table),
            ("sqlite.sqlite3_vfs", old.sqlite.sqlite3_vfs),
        ];
        for (name, want) in expect {
            let fr = report
                .field(name)
                .unwrap_or_else(|| panic!("报告缺少字段 {name}"));
            assert_eq!(
                fr.new,
                Some(want),
                "{name} 自适配结果与已验证 profile 不一致: method={} evidence={} warnings={:?}",
                fr.method,
                fr.evidence,
                report.warnings
            );
        }
        assert!(
            report.warnings.is_empty(),
            "自适配不应留下未解决警告: {:?}",
            report.warnings
        );
        let draft = report.render_toml(&meta);
        let parsed: Profile = toml::from_str(&draft).expect("自适配草稿 TOML 应该可解析");
        assert!(!parsed.global.verified);
        assert_eq!(parsed.rva.factory_a, old.rva.factory_a);
        assert_eq!(parsed.sqlite.sqlite3_vfs, old.sqlite.sqlite3_vfs);
    }
}
