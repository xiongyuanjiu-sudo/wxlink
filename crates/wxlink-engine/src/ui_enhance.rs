//! 微信本体增强绘制：把可见消息行与零注入只读快照消息做确定性对齐后下发 Qt 原生 `QLabel` 标签。
//!
//! 数据与安全边界：
//! - 可见行摘要由 payload `QtQueryChatRows` 只读返回（行地址、局部几何、气泡框、可见正文、时间分隔条文本）；
//! - 消息时间（Unix 秒）、正文、发送者 wxid 全部来自 `Service::read_messages`（`readonly_snapshot`，零注入、不碰 `SessionTable`）；
//! - 群主/群管理员来自 `wxlink_core::group::resolve_room_roles`（`chat_room.owner` + `ext_buffer` field 5）；
//! - 对齐采用单调子序列动态规划 + 严格文本/时间分隔条匹配；无文本的非文本气泡行只有在被两个强锚点
//!   无间隙连续夹住（索引跨度恰好相等）时才画，**宁可少画绝不猜错**；
//! - 标签应用走 `QtSyncEnhance`（payload 内只建/原地更新/删本工具专用前缀的原生 `QLabel`，带父指针与行 y 复核）。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wxlink_core::group::RoomRoles;
use wxlink_core::payload_ipc::QtEnhanceTagSpec;
use wxlink_core::profile::UiEnhanceProfile;
use wxlink_core::recall_guard as bridge;
use wxlink_core::service::{MessageRow, Service};

const MSG_WINDOW: usize = 450;
const ALIGN_WINDOW_MAX: usize = 600;
const ROW_SKIP_PENALTY: i32 = 35;
const DISCOVER_TTL_SECS: u64 = 180;
const ROLES_TTL_SECS: u64 = 300;
const ROLES_FAIL_RETRY_SECS: u64 = 3;
const MATCH_CACHE_MAX: usize = 4096;
const CONTACT_SEARCH_TTL_SECS: u64 = 30;
const CONTACT_SEARCH_CACHE_MAX: usize = 128;
const FP_FULL_RECALC_SECS: u64 = 5;
const TAGS_RESEND_SECS: u64 = 5;

#[derive(Debug, Clone, Default)]
pub struct ChatRowInfo {
    pub row_ptr: u64,
    pub row_class: String,
    pub y: i32,
    pub h: i32,
    pub w: i32,
    pub has_bubble: bool,
    pub bubble_dx: i32,
    pub bubble_dy: i32,
    pub bubble_w: i32,
    pub bubble_h: i32,
    pub text: String,
    pub divider_text: String,
    pub recall_badge: Option<[i32; 4]>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRowsSnapshot {
    pub found: bool,
    pub minimized: bool,
    pub rows: Vec<ChatRowInfo>,
    pub session_cells: Vec<Vec<String>>,
}

impl ChatRowsSnapshot {
    pub fn from_value(v: &Value) -> Self {
        let mut out = Self {
            found: v.get("found").and_then(Value::as_bool).unwrap_or(false),
            minimized: v.get("minimized").and_then(Value::as_bool).unwrap_or(false),
            ..Default::default()
        };
        if let Some(arr) = v.get("rows").and_then(Value::as_array) {
            for r in arr.iter().take(80) {
                let ptr_s = r.get("row_ptr").and_then(Value::as_str).unwrap_or("");
                let row_ptr = u64::from_str_radix(
                    ptr_s
                        .trim()
                        .trim_start_matches("0x")
                        .trim_start_matches("0X"),
                    16,
                )
                .unwrap_or(0);
                if row_ptr == 0 {
                    continue;
                }
                let recall_badge = r
                    .get("recall_badge")
                    .and_then(Value::as_array)
                    .and_then(|a| {
                        if a.len() >= 4 {
                            Some([
                                a[0].as_i64().unwrap_or(0) as i32,
                                a[1].as_i64().unwrap_or(0) as i32,
                                a[2].as_i64().unwrap_or(0) as i32,
                                a[3].as_i64().unwrap_or(0) as i32,
                            ])
                        } else {
                            None
                        }
                    });
                let gi = |k: &str| r.get(k).and_then(Value::as_i64).unwrap_or(0) as i32;
                out.rows.push(ChatRowInfo {
                    row_ptr,
                    row_class: r
                        .get("row_class")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    y: gi("y"),
                    h: gi("h"),
                    w: gi("w"),
                    has_bubble: r
                        .get("has_bubble")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    bubble_dx: gi("bubble_dx"),
                    bubble_dy: gi("bubble_dy"),
                    bubble_w: gi("bubble_w"),
                    bubble_h: gi("bubble_h"),
                    text: r
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    divider_text: r
                        .get("divider_text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    recall_badge,
                });
            }
        }
        if let Some(arr) = v.get("session_cells").and_then(Value::as_array) {
            for c in arr.iter().take(24) {
                let texts: Vec<String> = c
                    .get("texts")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                out.session_cells.push(texts);
            }
        }
        out
    }
}

#[cfg(windows)]
pub fn local_offset_secs() -> i64 {
    use std::sync::Mutex;
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    // DP 对齐内层循环会高频调用 `local_hm` -> `local_offset_secs()`；
    // 60s TTL 缓存消除单拍数万次 Win32 `GetTimeZoneInformation` 系统调用。
    static TZ_CACHE: Mutex<Option<(Instant, i64)>> = Mutex::new(None);
    let now = Instant::now();
    if let Ok(guard) = TZ_CACHE.lock() {
        if let Some((at, cached)) = *guard {
            if now.duration_since(at) < Duration::from_secs(60) {
                return cached;
            }
        }
    }
    let mut tz = TIME_ZONE_INFORMATION::default();
    let mode = unsafe { GetTimeZoneInformation(&mut tz) };
    let bias = tz.Bias
        + if mode == 2 {
            tz.DaylightBias
        } else {
            tz.StandardBias
        };
    let offset = -(bias as i64) * 60;
    if let Ok(mut guard) = TZ_CACHE.lock() {
        *guard = Some((now, offset));
    }
    offset
}

#[cfg(not(windows))]
pub fn local_offset_secs() -> i64 {
    0
}

/// 本地 `HH:MM:SS`（精确到秒）。
pub fn format_hms(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let local = ts + local_offset_secs();
    let rem = local.rem_euclid(86400);
    format!("{:02}:{:02}:{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn local_hm(ts: i64) -> (i64, i64) {
    let rem = (ts + local_offset_secs()).rem_euclid(86400);
    (rem / 3600, (rem % 3600) / 60)
}

pub fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn strip_ellipsis(s: &str) -> &str {
    s.strip_suffix('…')
        .or_else(|| s.strip_suffix("..."))
        .map(str::trim_end)
        .unwrap_or(s)
}

/// 可见气泡文本与数据库解析正文的匹配分：0 = 不兼容（禁止配对）。
fn score_norm(nt: &str, mt: &str) -> i32 {
    if nt.is_empty() || mt.is_empty() {
        return 0;
    }
    if nt == mt {
        return 100;
    }
    let nt_s = strip_ellipsis(nt);
    let mt_s = strip_ellipsis(mt);
    if nt_s.chars().count() >= 6 && mt.starts_with(nt_s) {
        return 92;
    }
    let nt_len = nt.chars().count();
    let mt_len = mt.chars().count();
    if nt_len >= 50 && nt.chars().take(50).eq(mt.chars().take(50)) {
        return 90;
    }
    if mt_s.chars().count() >= 6 && nt.starts_with(mt_s) {
        return 85;
    }
    // 卡片正文首行（标题）是气泡多行拼接文本的前缀时给强匹配分
    if mt_len >= 6 && nt.starts_with(mt) {
        return 94;
    }
    if nt_len >= 4 && mt.contains(nt) {
        return 75;
    }
    if mt_len >= 4 && nt.contains(mt) {
        return 70;
    }
    0
}

/// 可见气泡文本与数据库解析正文的匹配分：0 = 不兼容（禁止配对）。
pub fn text_match_score(row_text: &str, msg_text: &str) -> i32 {
    let nt = normalize_ws(row_text);
    let mt = normalize_ws(msg_text);
    score_norm(&nt, &mt)
}

/// 时间分隔条文本（如 `00:54`、`昨天 00:54`）与消息 `create_time` 的本地时分是否一致。
pub fn divider_matches_ts(ts: i64, div_text: &str) -> bool {
    if ts <= 0 {
        return false;
    }
    let (th, tm) = local_hm(ts);
    // 时间标签每拍都要比对：用字符迭代器与回溯窗口代替 Vec 收集和临时子串分配。
    let mut it = div_text.chars();
    let mut prev2: Option<char> = None;
    let mut prev1: Option<char> = None;
    let mut i = 0usize;
    while let Some(ch) = it.next() {
        if ch == ':' && i >= 1 {
            let mut look = it.clone();
            if let (Some(m1), Some(m2)) = (look.next(), look.next()) {
                let n3 = look.next();
                if prev1.is_some_and(|c| c.is_ascii_digit())
                    && m1.is_ascii_digit()
                    && m2.is_ascii_digit()
                    && n3.is_none_or(|c| !c.is_ascii_digit())
                {
                    let two_digit_h = i >= 2 && prev2.is_some_and(|c| c.is_ascii_digit());
                    if let Some(p1) = prev1 {
                        let h = if two_digit_h {
                            prev2.map(|p2| (p2 as u8 - b'0') as i64 * 10 + (p1 as u8 - b'0') as i64)
                        } else {
                            Some((p1 as u8 - b'0') as i64)
                        };
                        let m = (m1 as u8 - b'0') as i64 * 10 + (m2 as u8 - b'0') as i64;
                        if h == Some(th) && m == tm {
                            return true;
                        }
                    }
                }
            }
        }
        prev2 = prev1;
        prev1 = Some(ch);
        i += 1;
    }
    false
}

fn is_emoticon_msg(msg: &MessageRow) -> bool {
    msg.kind.contains("emot")
        || msg.kind == "emoji"
        || msg.kind == "sticker"
        || msg.text == "[表情]"
        || msg.text == "[动画表情]"
}

#[derive(Clone)]
struct MsgMatchCache {
    /// `m.text` 的规范化文本（普通文本消息只认这个，绝不用卡片标题去贴文本消息）。
    primary: String,
    /// 非文本卡片消息的候选标题/摘要文本集（去 `[类型]` 前缀、`detail` title/des/file_name、笔记首条记录 title/desc 及拼接预览）。
    titles: Vec<String>,
}

fn push_unique_title(out: &mut Vec<String>, raw: &str) {
    let n = normalize_ws(raw);
    let n = if n.chars().count() > 160 {
        n.chars().take(160).collect::<String>()
    } else {
        n
    };
    if !n.is_empty() && !out.iter().any(|t| t == &n) && out.len() < 16 {
        out.push(n);
    }
}

fn strip_bracket_prefix(s: &str) -> Option<&str> {
    if !s.starts_with('[') {
        return None;
    }
    let end = s.find(']')?;
    let rest = s[end + 1..].trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest)
    }
}

fn build_msg_cache(m: &MessageRow) -> MsgMatchCache {
    let primary = normalize_ws(&m.text);
    let mut titles: Vec<String> = Vec::new();
    if m.kind != "text" {
        if let Some(rest) = strip_bracket_prefix(&primary) {
            push_unique_title(&mut titles, rest);
            if rest.ends_with(')') {
                if let Some(pos) = rest.rfind(" (") {
                    if rest[pos + 2..].contains("条") {
                        push_unique_title(&mut titles, &rest[..pos]);
                    }
                }
            }
        }
        if let Some(q) = m
            .quote_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            push_unique_title(&mut titles, q);
        }
        if !matches!(m.kind.as_str(), "image" | "video" | "emoji" | "voice") {
            if let Some(bytes) = wxlink_core::parse::decode_hex(&m.body).filter(|b| !b.is_empty()) {
                let known_sender = if m.sender_name.trim().is_empty() {
                    None
                } else {
                    Some(m.sender_name.as_str())
                };
                let parsed = wxlink_core::parse::parse_message_with_sender(
                    m.local_type,
                    &bytes,
                    known_sender,
                );
                for key in ["title", "des", "file_name"] {
                    if let Some(v) = parsed.detail.get(key) {
                        push_unique_title(&mut titles, v);
                    }
                }
                if let Some(j) = parsed.detail.get("record_items_json") {
                    if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(j) {
                        let mut pieces: Vec<String> = Vec::new();
                        for it in items.iter().take(4) {
                            for key in ["title", "desc"] {
                                if let Some(s) = it
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    push_unique_title(&mut titles, s);
                                    pieces.push(s.to_string());
                                }
                            }
                            if pieces.len() >= 6 {
                                break;
                            }
                        }
                        if pieces.len() >= 2 {
                            push_unique_title(&mut titles, &pieces.join(" "));
                        }
                    }
                }
            }
        }
    }
    MsgMatchCache { primary, titles }
}

fn msg_caches_for(msgs: &[MessageRow]) -> Vec<MsgMatchCache> {
    msgs.iter().map(build_msg_cache).collect()
}

type MatchCacheStore = HashMap<(String, String, i64), (String, MsgMatchCache)>;

// 拍内一次构建 + 跨拍按 (db, local_id, create_time) 复用消息匹配缓存。
// value 额外保存 body 原文做全等复核，避免哈希碰撞或正文更新后误用旧解析结果。
fn msg_caches_cached(msgs: &[MessageRow], store: &mut MatchCacheStore) -> Vec<MsgMatchCache> {
    let mut used = HashSet::with_capacity(msgs.len());
    let mut out = Vec::with_capacity(msgs.len());
    for m in msgs {
        let key = (m.db.clone(), m.local_id.clone(), m.create_time);
        used.insert(key.clone());
        let hit = store.get(&key).and_then(|(body, cache)| {
            if body.as_str() == m.body.as_str() {
                Some(cache.clone())
            } else {
                None
            }
        });
        let cache = match hit {
            Some(c) => c,
            None => {
                let c = build_msg_cache(m);
                store.insert(key, (m.body.clone(), c.clone()));
                c
            }
        };
        out.push(cache);
    }
    store.retain(|k, _| used.contains(k));
    if store.len() > MATCH_CACHE_MAX {
        store.clear();
    }
    out
}

fn row_key_parts(row: &ChatRowInfo) -> (String, String) {
    let full = normalize_ws(&row.text);
    let first_line = row
        .text
        .lines()
        .next()
        .map(normalize_ws)
        .unwrap_or_default();
    (full, first_line)
}

fn text_score_for_row(
    full_nt: &str,
    first_nt: &str,
    msg: &MessageRow,
    cache: &MsgMatchCache,
) -> i32 {
    if msg.kind == "text" {
        return score_norm(full_nt, &cache.primary);
    }
    let mut best = score_norm(full_nt, &cache.primary);
    // score_norm 非分隔条路径最高返回 100（110 只来自分隔条时间分），满分后无需再算其余 title。
    for t in &cache.titles {
        if best >= 100 {
            break;
        }
        best = best
            .max(score_norm(full_nt, t))
            .max(score_norm(first_nt, t));
    }
    best
}

fn media_class_kind_score(row: &ChatRowInfo, msg: &MessageRow) -> Option<i32> {
    let c = row.row_class.as_str();
    if c.contains("Image") {
        return Some(if msg.kind == "image" { 50 } else { 0 });
    }
    if c.contains("Video") {
        return Some(if msg.kind == "video" { 50 } else { 0 });
    }
    if c.contains("Voice") || c.contains("Audio") {
        return Some(if msg.kind == "voice" { 50 } else { 0 });
    }
    None
}

fn pair_score_prepared(
    row: &ChatRowInfo,
    full_nt: &str,
    first_nt: &str,
    msg: &MessageRow,
    cache: &MsgMatchCache,
) -> i32 {
    if !row.divider_text.trim().is_empty() {
        return if divider_matches_ts(msg.create_time, &row.divider_text) {
            110
        } else {
            0
        };
    }
    // 图片/视频/语音行优先按媒体类型配对，不被时长等角标文字干扰
    if let Some(sc) = media_class_kind_score(row, msg) {
        return sc;
    }
    if !row.text.trim().is_empty() {
        let s = text_score_for_row(full_nt, first_nt, msg, cache);
        if s > 0 {
            return s;
        }
        // 纯文本消息的正文没匹配上时绝不放行；非文本卡片消息允许落到下方的类型相容弱分
        if msg.kind == "text" {
            return 0;
        }
    }
    if msg.kind == "text" {
        return 0;
    }
    if !row.has_bubble {
        return if msg.kind == "system" { 40 } else { 0 };
    }
    let c = row.row_class.as_str();
    if c.contains("Emoticon") || c.contains("Sticker") {
        return if is_emoticon_msg(msg) { 45 } else { 15 };
    }
    if c.contains("Refer") {
        return if msg.kind == "quote" || msg.quote_text.is_some() {
            45
        } else {
            15
        };
    }
    15
}

fn is_strong_pair_with(
    row: &ChatRowInfo,
    msg: &MessageRow,
    full_nt: &str,
    first_nt: &str,
    cache: &MsgMatchCache,
) -> bool {
    if !row.divider_text.trim().is_empty() {
        return divider_matches_ts(msg.create_time, &row.divider_text);
    }
    text_score_for_row(full_nt, first_nt, msg, cache) >= 70
}

fn is_strong_text_exact(
    row: &ChatRowInfo,
    full_nt: &str,
    first_nt: &str,
    msg: &MessageRow,
    cache: &MsgMatchCache,
) -> bool {
    row.divider_text.trim().is_empty()
        && !row.text.trim().is_empty()
        && text_score_for_row(full_nt, first_nt, msg, cache) >= 88
}

/// 单调子序列对齐：把可见行（已按屏幕 y 升序）按序映射到最近消息子序列。
/// 状态 `p` 表示后续行允许匹配的下一个 0-based 消息下标（`>= p`）；
/// 普通消息行匹配 `k` 后推进到 `k+1`（严格递增），时间分隔条匹配 `k` 后保持在 `k`
/// （分隔条与其下方首条同分钟消息共享同一条 DB 消息下标，且分隔条只作锚点本身不画标签）。
/// 返回 `Vec<Option<usize>>`，索引指向 `msgs` 原切片位置；`None` 表示该行未匹配（留空不画）。
pub fn align_rows_to_messages(rows: &[ChatRowInfo], msgs: &[MessageRow]) -> Vec<Option<usize>> {
    if rows.is_empty() || msgs.is_empty() {
        return vec![None; rows.len()];
    }
    let caches = msg_caches_for(msgs);
    let rkeys: Vec<(String, String)> = rows.iter().map(row_key_parts).collect();
    align_rows_prepared(rows, msgs, &caches, &rkeys)
}

fn align_rows_prepared(
    rows: &[ChatRowInfo],
    msgs: &[MessageRow],
    caches: &[MsgMatchCache],
    row_keys: &[(String, String)],
) -> Vec<Option<usize>> {
    let n = rows.len().min(80);
    if n == 0 || msgs.is_empty() {
        return vec![None; rows.len()];
    }
    let start_m = msgs.len().saturating_sub(ALIGN_WINDOW_MAX);
    let ms = &msgs[start_m..];
    let m = ms.len();
    let neg = i32::MIN / 4;

    let mut cur = vec![0i32; m + 1];
    let mut next = vec![neg; m + 1];
    let mut back_prev_p = vec![0u32; n * (m + 1)];
    let mut back_k = vec![u32::MAX; n * (m + 1)];

    for i in 0..n {
        // 双缓冲原地复用，避免 80 行 DP 每行一次 vec! 堆分配；换下的旧 cur 下一拍先 fill(neg)。
        next.fill(neg);
        let is_div = !rows[i].divider_text.trim().is_empty();

        // 1) 跳过当前行（不改变下一条允许匹配的位置 p）
        for p in 0..=m {
            if cur[p] <= neg / 2 {
                continue;
            }
            let val = cur[p].saturating_sub(ROW_SKIP_PENALTY);
            if val > next[p] {
                next[p] = val;
                back_prev_p[i * (m + 1) + p] = p as u32;
                back_k[i * (m + 1) + p] = u32::MAX;
            }
        }

        // 2) 匹配到消息 k >= p：前缀最大值优化（只统计 p <= k 的可达状态）
        let mut pref_max = neg;
        let mut pref_arg = 0usize;
        for (k, msg_k) in ms.iter().enumerate() {
            let p = k;
            // 平局优先取更大的 p（更靠近最新消息），单调约束 p <= k 仍严格成立
            if cur[p] >= pref_max {
                pref_max = cur[p];
                pref_arg = p;
            }
            if pref_max <= neg / 2 {
                continue;
            }
            let ps = pair_score_prepared(
                &rows[i],
                &row_keys[i].0,
                &row_keys[i].1,
                msg_k,
                &caches[start_m + k],
            );
            if ps <= 0 {
                continue;
            }
            let dest = if is_div { k } else { k + 1 };
            let val = pref_max + ps;
            if val >= next[dest] {
                next[dest] = val;
                back_prev_p[i * (m + 1) + dest] = pref_arg as u32;
                back_k[i * (m + 1) + dest] = k as u32;
            }
        }
        std::mem::swap(&mut cur, &mut next);
    }

    let mut best_p = 0usize;
    // 总分平局时取最大的可允许起点 best_p（剩余消息最少），让可见底部气泡对齐到最新那组消息而非历史同文旧消息
    for p in 1..=m {
        if cur[p] >= cur[best_p] {
            best_p = p;
        }
    }
    let mut assigned = vec![None; rows.len()];
    let mut p_col = best_p;
    for i in (0..n).rev() {
        let prev_p = back_prev_p[i * (m + 1) + p_col] as usize;
        let bk = back_k[i * (m + 1) + p_col];
        if bk != u32::MAX {
            assigned[i] = Some(start_m + bk as usize);
        }
        p_col = prev_p;
    }
    assigned
}

/// 置信门控：强文本/分隔条匹配恒可信；无文本非文本行必须被前后两个**强匹配锚点**夹住，
/// 且锚点之间的 DB 消息数（`qj - pj - 1`）恰好等于两行之间未跨过的非分隔条可见行数，
/// 同时本行在左侧非分隔条序列中的步数与消息下标步数一致。不满足就留空，绝不猜画。
pub fn confident_mask(
    rows: &[ChatRowInfo],
    msgs: &[MessageRow],
    assigned: &[Option<usize>],
) -> Vec<bool> {
    let caches = msg_caches_for(msgs);
    let rkeys: Vec<(String, String)> = rows.iter().map(row_key_parts).collect();
    confident_mask_prepared(rows, msgs, assigned, &caches, &rkeys)
}

fn confident_mask_prepared(
    rows: &[ChatRowInfo],
    msgs: &[MessageRow],
    assigned: &[Option<usize>],
    caches: &[MsgMatchCache],
    rkeys: &[(String, String)],
) -> Vec<bool> {
    let non_div = |r: &ChatRowInfo| r.divider_text.trim().is_empty();
    let strong_at = |r_idx: usize, m_idx: usize| -> bool {
        match (
            rows.get(r_idx),
            msgs.get(m_idx),
            caches.get(m_idx),
            rkeys.get(r_idx),
        ) {
            (Some(r), Some(m), Some(c), Some((rf, rl))) => is_strong_pair_with(r, m, rf, rl, c),
            _ => false,
        }
    };
    // 强锚点只算一次并预建左右最近锚点表，把原来逐行 O(N) 双向扫描降到 O(N)。
    let mut anchor_msg: Vec<Option<usize>> = vec![None; rows.len()];
    for (i, slot) in anchor_msg.iter_mut().enumerate() {
        if let Some(j) = assigned.get(i).and_then(|x| *x) {
            if j < msgs.len() && strong_at(i, j) {
                *slot = Some(j);
            }
        }
    }
    let mut prev_anchor: Vec<Option<(usize, usize)>> = vec![None; rows.len()];
    let mut last_anchor: Option<(usize, usize)> = None;
    for (i, slot) in prev_anchor.iter_mut().enumerate() {
        *slot = last_anchor;
        if let Some(Some(j)) = anchor_msg.get(i) {
            last_anchor = Some((i, *j));
        }
    }
    let mut next_anchor: Vec<Option<(usize, usize)>> = vec![None; rows.len()];
    let mut after_anchor: Option<(usize, usize)> = None;
    for (i, slot) in next_anchor.iter_mut().enumerate().rev() {
        *slot = after_anchor;
        if let Some(Some(j)) = anchor_msg.get(i) {
            after_anchor = Some((i, *j));
        }
    }

    let mut out = vec![false; rows.len()];
    for (i, slot) in out.iter_mut().enumerate() {
        let Some(j) = assigned.get(i).and_then(|x| *x) else {
            continue;
        };
        if j >= msgs.len() {
            continue;
        }
        if matches!(anchor_msg.get(i), Some(Some(_))) {
            *slot = true;
            continue;
        }
        if let (Some((pi, pj)), Some((qi, qj))) = (prev_anchor[i], next_anchor[i]) {
            let mid_non_div = rows[(pi + 1)..qi].iter().filter(|r| non_div(r)).count() as i32;
            let nd_left = rows[(pi + 1)..=i].iter().filter(|r| non_div(r)).count() as i32;
            if qj > pj && (qj - pj - 1) as i32 == mid_non_div && (j as i32 - pj as i32) == nd_left {
                *slot = true;
            }
        }
    }
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn sender_wxid_of(msg: &MessageRow) -> String {
    if msg.is_self && !msg.sender_wxid.trim().is_empty() {
        return msg.sender_wxid.trim().to_string();
    }
    if !msg.sender_wxid.trim().is_empty() {
        return msg.sender_wxid.trim().to_string();
    }
    if let Some(g) = msg
        .group_sender
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return g.to_string();
    }
    msg.sender_name.trim().to_string()
}

fn tag_line_width(line: &str) -> i32 {
    line.chars()
        .map(|c| if c.is_ascii() { 7 } else { 12 })
        .sum::<i32>()
        + 12
}

/// 计算单条标签的文本与相对目标行的 `(x, y, w, h)`。分隔条行不画（只用作对齐锚点）。
pub fn build_tag(
    row: &ChatRowInfo,
    msg: &MessageRow,
    is_group: bool,
    roles: Option<&RoomRoles>,
    settings: &UiEnhanceProfile,
) -> Option<(String, i32, i32, i32, i32)> {
    if !row.divider_text.trim().is_empty() {
        return None;
    }
    let sw = sender_wxid_of(msg);
    let mut lines: Vec<String> = Vec::new();
    if settings.show_seconds {
        let t = format_hms(msg.create_time);
        if !t.is_empty() {
            lines.push(t);
        }
    }
    if settings.show_group_role && is_group {
        if let Some(r) = roles {
            if let Some(role) = r.role_label(&sw) {
                lines.push(role.to_string());
            }
        }
    }
    if settings.show_sender_wxid && !sw.is_empty() {
        lines.push(truncate_utf8(&sw, 48));
    }
    if settings.show_sender_name {
        let name = msg.sender_display.trim();
        if !name.is_empty() && name != "我" && !lines.iter().any(|l| l == name) {
            lines.push(name.chars().take(18).collect());
        }
    }
    if lines.is_empty() {
        return None;
    }
    // 行高内优先保留排在前面的关键信息（时间 > 群身份 > wxid > 昵称），确保不被 Qt 父控件裁切
    let max_lines = (((row.h - 4).max(18)) / 14).clamp(1, 4) as usize;
    if lines.len() > max_lines {
        lines.truncate(max_lines);
    }
    let text = truncate_utf8(&lines.join("\n"), 168);
    let w = lines
        .iter()
        .map(|l| tag_line_width(l))
        .max()
        .unwrap_or(80)
        .clamp(56, 340);
    let h = (lines.len() as i32 * 14 + 4).clamp(18, 80);

    let row_w = row.w.max(120);
    let row_h = row.h.max(18);
    let is_left = !row.has_bubble || (row.bubble_dx + row.bubble_w / 2) < (row_w / 2);

    let beside = || -> (i32, i32) {
        let (bx, by) = if row.has_bubble {
            let xx = if is_left {
                row.bubble_dx + row.bubble_w + 8
            } else {
                row.bubble_dx - w - 8
            };
            (xx, row.bubble_dy.max(0))
        } else {
            (12, row.y.clamp(0, 8))
        };
        (bx, by)
    };

    let (mut x, mut y) = if settings.placement == "below_bubble" && row.has_bubble {
        let below_y = row.bubble_dy + row.bubble_h + 4;
        if below_y + h <= row_h + 2 {
            let bx = if is_left {
                row.bubble_dx
            } else {
                row.bubble_dx + row.bubble_w - w
            };
            (bx, below_y)
        } else {
            beside()
        }
    } else {
        beside()
    };

    x = x.clamp(4, (row_w - w - 4).max(4));
    y = y.clamp(0, (row_h - h).max(0));

    if let Some(rb) = row.recall_badge {
        let (rx, ry, rw, rh) = (rb[0], rb[1], rb[2], rb[3]);
        let overlap = x < rx + rw && rx < x + w && y < ry + rh && ry < y + h;
        if overlap {
            let below_rb = ry + rh + 4;
            if below_rb + h <= row_h {
                y = below_rb;
            } else if ry - h - 4 >= 0 {
                y = ry - h - 4;
            }
        }
    }

    Some((text, x, y, w, h))
}

struct CandidateEval {
    username: String,
    score: i32,
    strong_cnt: usize,
    text_exact_cnt: usize,
    long_exact_cnt: usize,
    matched_conf_count: usize,
    msgs: Vec<MessageRow>,
    assigned: Vec<Option<usize>>,
    conf: Vec<bool>,
}

fn evaluate_session_prepared(
    username: &str,
    cand_rows: &[ChatRowInfo],
    msgs: Vec<MessageRow>,
    caches: &[MsgMatchCache],
    rkeys: &[(String, String)],
) -> Option<CandidateEval> {
    if msgs.is_empty() {
        return None;
    }
    // 对齐、置信门控与会话打分共享同一组已备好的 caches / rkeys，避免一拍重复构建三份。
    let assigned = align_rows_prepared(cand_rows, &msgs, caches, rkeys);
    let conf = confident_mask_prepared(cand_rows, &msgs, &assigned, caches, rkeys);
    let mut score = 0i32;
    let mut strong_cnt = 0usize;
    let mut text_exact_cnt = 0usize;
    let mut long_exact_cnt = 0usize;
    let mut matched_conf_count = 0usize;
    for (i, r) in cand_rows.iter().enumerate() {
        if !conf[i] {
            continue;
        }
        let Some(j) = assigned[i] else {
            continue;
        };
        let Some(m) = msgs.get(j) else {
            continue;
        };
        let Some(cache) = caches.get(j) else {
            continue;
        };
        matched_conf_count += 1;
        let (rf, rl) = &rkeys[i];
        if is_strong_pair_with(r, m, rf, rl, cache) {
            strong_cnt += 1;
            let ts = text_score_for_row(rf, rl, m, cache).min(110);
            score += if ts > 0 { ts } else { 20 };
        } else {
            score += 20;
        }
        if is_strong_text_exact(r, rf, rl, m, cache) {
            text_exact_cnt += 1;
            if rf.chars().count() >= 10 || rl.chars().count() >= 10 {
                long_exact_cnt += 1;
            }
        }
    }
    Some(CandidateEval {
        username: username.to_string(),
        score,
        strong_cnt,
        text_exact_cnt,
        long_exact_cnt,
        matched_conf_count,
        msgs,
        assigned,
        conf,
    })
}

#[cfg(test)]
fn evaluate_session(
    username: &str,
    cand_rows: &[ChatRowInfo],
    msgs: Vec<MessageRow>,
) -> Option<CandidateEval> {
    let caches = msg_caches_for(&msgs);
    let rkeys: Vec<(String, String)> = cand_rows.iter().map(row_key_parts).collect();
    evaluate_session_prepared(username, cand_rows, msgs, &caches, &rkeys)
}

fn fnv1a64_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn fnv1a64_str(h: u64, s: &str) -> u64 {
    let h = fnv1a64_update(h, &(s.len() as u64).to_le_bytes());
    fnv1a64_update(h, s.as_bytes())
}

fn hash_rows_for_fp(mut h: u64, rows: &[ChatRowInfo]) -> u64 {
    for r in rows {
        h = fnv1a64_update(h, &r.row_ptr.to_le_bytes());
        for v in [
            r.y,
            r.h,
            r.w,
            r.bubble_dx,
            r.bubble_dy,
            r.bubble_w,
            r.bubble_h,
        ] {
            h = fnv1a64_update(h, &v.to_le_bytes());
        }
        h = fnv1a64_update(h, &[u8::from(r.has_bubble)]);
        h = fnv1a64_str(h, &r.row_class);
        h = fnv1a64_str(h, &r.text);
        h = fnv1a64_str(h, &r.divider_text);
        match r.recall_badge {
            Some(rb) => {
                h = fnv1a64_update(h, &[1]);
                for v in rb {
                    h = fnv1a64_update(h, &v.to_le_bytes());
                }
            }
            None => h = fnv1a64_update(h, &[0]),
        }
    }
    h
}

fn hash_cells_for_fp(mut h: u64, cells: &[Vec<String>]) -> u64 {
    for cell in cells {
        for t in cell {
            h = fnv1a64_str(h, t);
        }
    }
    h
}

/// 稳态跳过重算指纹：6 个绘制策略键 + 可见候选行几何/文本/角标 + 左栏摘要，纯流式哈希零 String 分配。
fn enhance_tick_fingerprint(
    settings: &UiEnhanceProfile,
    rows: &[ChatRowInfo],
    cells: &[Vec<String>],
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in [
        settings.enabled,
        settings.show_seconds,
        settings.show_sender_wxid,
        settings.show_group_role,
        settings.show_sender_name,
    ] {
        h = fnv1a64_update(h, &[u8::from(b)]);
    }
    h = fnv1a64_str(h, &settings.placement);
    h = hash_rows_for_fp(h, rows);
    hash_cells_for_fp(h, cells)
}

fn identify_rows_fingerprint(rows: &[ChatRowInfo], cells: &[Vec<String>]) -> u64 {
    let h = hash_rows_for_fp(0xcbf2_9ce4_8422_2325, rows);
    hash_cells_for_fp(h, cells)
}

fn tags_eq(a: &[QtEnhanceTagSpec], b: &[QtEnhanceTagSpec]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.id == y.id
                && x.row_ptr == y.row_ptr
                && x.expected_row_y == y.expected_row_y
                && x.x == y.x
                && x.y == y.y
                && x.w == y.w
                && x.h == y.h
                && x.text == y.text
        })
}

/// 查询群身份并在 SQL 层出错时返回 None（与「查询成功但确实无角色」区分，避免把瞬时故障空结果缓存 5 分钟）。
fn query_room_roles(svc: &Service, session: &str) -> Option<RoomRoles> {
    let room = session.trim();
    if room.is_empty() || !room.ends_with("@chatroom") {
        return Some(RoomRoles::default());
    }
    let esc = room.replace('\'', "''");
    let sql =
        format!("SELECT owner, hex(ext_buffer) FROM chat_room WHERE username = '{esc}' LIMIT 1");
    let res = svc.sql("contact.db", &sql).ok()?;
    if res.iter().any(|r| r.error.is_some()) {
        return None;
    }
    let mut out = RoomRoles::default();
    for r in &res {
        if let Some(row) = r.rows.first() {
            if let Some(owner) = row.first() {
                out.owner = owner.trim().to_string();
            }
            if let Some(ext_hex) = row.get(1) {
                for a in wxlink_core::group::parse_room_admin_wxids_hex(ext_hex) {
                    if a != out.owner {
                        out.admins.insert(a);
                    }
                }
            }
            break;
        }
    }
    Some(out)
}

/// 缓存会话仍可信：至少 1 个精确文本/标题匹配，或至少 2 个强文本/时间锚点。
fn cached_session_valid(ev: &CandidateEval) -> bool {
    ev.text_exact_cnt >= 1 || ev.strong_cnt >= 2
}

/// 新识别会话可接受：要么至少 2 个强锚点且含精确文本，要么有 1 个足够长（≥10 字）的精确文本匹配。
fn best_session_acceptable(ev: &CandidateEval) -> bool {
    (ev.strong_cnt >= 2 && ev.text_exact_cnt >= 1) || ev.long_exact_cnt >= 1
}

fn looks_like_time_or_date_label(s: &str) -> bool {
    let has_time_colon = s.contains(':') && s.chars().any(|c| c.is_ascii_digit());
    let has_date_word =
        s.contains('月') || s.contains("昨天") || s.contains("今天") || s.contains("星期");
    has_time_colon || has_date_word
}

fn looks_like_contact_name(s: &str) -> bool {
    let s = s.trim();
    let n = s.chars().count();
    (1..=22).contains(&n)
        && !s.starts_with('[')
        && !s.contains(": ")
        && !looks_like_time_or_date_label(s)
        && s != "公众号"
        && s != "服务号"
}

#[derive(Default)]
pub struct EnhanceWorkerState {
    pub session: Option<String>,
    roles_cache: HashMap<String, (RoomRoles, Instant)>,
    roles_retry_after: HashMap<String, Instant>,
    discover_usernames: Vec<String>,
    discover_at: Option<Instant>,
    pub prev_drawn: usize,
    match_cache: MatchCacheStore,
    last_fp: Option<u64>,
    last_full_calc_at: Option<Instant>,
    last_sync_had_skips: bool,
    last_matched_conf: usize,
    last_owner: String,
    last_admin_count: usize,
    last_sync_summary: Value,
    last_sent_tags: Vec<QtEnhanceTagSpec>,
    last_tags_sync_clean: bool,
    last_tags_sent_at: Option<Instant>,
    identify_fail_count: u32,
    next_identify_at: Option<Instant>,
    last_identify_fp: u64,
    contact_search_cache: HashMap<String, (Instant, Vec<String>)>,
}

/// 需要在持有泵活性的主桥接线程里执行的 Qt 标签同步请求。
///
/// `QtSyncEnhance` 是全量期望集合语义：tags 为空即清空增强标签，非空即全量替换。
/// 主桥接线程执行完 `qt_sync_enhance` 后把整个结构连同 `Result` 回传给
/// `complete_tick` 收尾状态，保证后台计算线程绝不直接发起 payload IPC（绝不注入）。
pub(crate) struct PendingEnhanceSync {
    pub(crate) tags: Vec<QtEnhanceTagSpec>,
    ctx: EnhanceSyncCtx,
}

enum EnhanceSyncCtx {
    Clear { status: Value },
    Normal(EnhanceNormalMeta),
}

struct EnhanceNormalMeta {
    fp: u64,
    session: String,
    is_group: bool,
    visible_rows: usize,
    tag_count: usize,
    matched_conf: usize,
    owner: String,
    admin_count: usize,
    placement: String,
    enabled: bool,
    started_at: Instant,
}

pub(crate) enum EnhancePrepare {
    Done(Value),
    Sync(PendingEnhanceSync),
}

impl EnhanceWorkerState {
    fn cached_roles(&self, session: &str) -> RoomRoles {
        match self.roles_cache.get(session) {
            Some((r, _)) => r.clone(),
            None => RoomRoles::default(),
        }
    }

    fn roles_for(&mut self, svc: &Service, session: &str) -> RoomRoles {
        if !session.ends_with("@chatroom") {
            return RoomRoles::default();
        }
        if let Some((r, at)) = self.roles_cache.get(session) {
            if at.elapsed().as_secs() < ROLES_TTL_SECS {
                return r.clone();
            }
        }
        // 故障库失败退避 3s：期间沿用该群旧值兜底（无旧值返回空），绝不每拍重打 SQL。
        if self
            .roles_retry_after
            .get(session)
            .is_some_and(|at| Instant::now() < *at)
        {
            return self.cached_roles(session);
        }
        match query_room_roles(svc, session) {
            Some(r) => {
                self.roles_retry_after.remove(session);
                if self.roles_cache.len() >= 8 {
                    let oldest = self
                        .roles_cache
                        .iter()
                        .min_by_key(|(_, (_, at))| *at)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        self.roles_cache.remove(&k);
                    }
                }
                self.roles_cache
                    .insert(session.to_string(), (r.clone(), Instant::now()));
                r
            }
            None => {
                self.roles_retry_after.retain(|_, at| *at > Instant::now());
                self.roles_retry_after.insert(
                    session.to_string(),
                    Instant::now() + Duration::from_secs(ROLES_FAIL_RETRY_SECS),
                );
                self.cached_roles(session)
            }
        }
    }

    fn evaluate_with_cache(
        &mut self,
        username: &str,
        cand_rows: &[ChatRowInfo],
        msgs: Vec<MessageRow>,
    ) -> Option<CandidateEval> {
        if msgs.is_empty() {
            return None;
        }
        let caches = msg_caches_cached(&msgs, &mut self.match_cache);
        let rkeys: Vec<(String, String)> = cand_rows.iter().map(row_key_parts).collect();
        evaluate_session_prepared(username, cand_rows, msgs, &caches, &rkeys)
    }

    fn invalidate_fp_cache(&mut self) {
        self.last_fp = None;
        self.last_full_calc_at = None;
    }

    /// 清空分支前半段（纯状态，零 IPC）：统一使指纹/同步缓存失效；
    /// 需要真正下发空期望集合同步时返回 `PendingEnhanceSync` 交由主桥接线程执行，
    /// 本来就没有已画标签时直接返回 None（与原 `clear_tags` 早退条件一致）。
    fn prepare_clear_tags(&mut self, status: Value) -> Option<PendingEnhanceSync> {
        self.invalidate_fp_cache();
        self.last_sync_had_skips = true;
        if self.prev_drawn == 0 && self.last_sent_tags.is_empty() {
            return None;
        }
        Some(PendingEnhanceSync {
            tags: Vec::new(),
            ctx: EnhanceSyncCtx::Clear { status },
        })
    }

    /// 清空分支后半段：按主线程回传的 IPC `Result` 推进同步字段（与原 `clear_tags` 分支逐行一致）。
    fn complete_clear_tags(&mut self, sync_res: &wxlink_core::Result<Value>) {
        match sync_res {
            Ok(res) => {
                if res.get("skipped").and_then(Value::as_u64) == Some(0) {
                    self.last_sent_tags.clear();
                    self.last_tags_sync_clean = true;
                    self.last_tags_sent_at = Some(Instant::now());
                    self.prev_drawn = 0;
                } else {
                    self.last_tags_sync_clean = false;
                }
            }
            Err(e) => {
                self.last_tags_sync_clean = false;
                tracing::debug!("清空微信本体增强标签失败（下拍重试）: {e}");
            }
        }
    }

    fn ensure_discover_usernames(&mut self, svc: &Service) {
        let fresh = self
            .discover_at
            .is_some_and(|at| at.elapsed().as_secs() < DISCOVER_TTL_SECS);
        if fresh && !self.discover_usernames.is_empty() {
            return;
        }
        // 只读快照扫描（wxlink_core::discover 明确不查 SessionTable、零注入），仅用于会话切换后的候选补充。
        if let Ok(d) = wxlink_core::discover::discover_sessions(svc, 40, false) {
            let list: Vec<String> = d
                .sessions
                .into_iter()
                .map(|s| s.username)
                .filter(|u| !u.trim().is_empty())
                .collect();
            if !list.is_empty() {
                self.discover_usernames = list;
                self.discover_at = Some(Instant::now());
            }
        }
    }

    fn try_candidate_usernames(
        &mut self,
        svc: &Service,
        cand_rows: &[ChatRowInfo],
        usernames: &[String],
        seen_tried: &mut HashSet<String>,
    ) -> Option<CandidateEval> {
        let mut best: Option<CandidateEval> = None;
        let mut tried = 0usize;
        for u in usernames {
            if tried >= 28 {
                break;
            }
            // 跨轮共享 seen_tried：第二轮只读尚未试过的候选，不重复读库重评 contact_cands。
            if !seen_tried.insert(u.clone()) {
                continue;
            }
            tried += 1;
            // 候选初评只需最近 200 条消息的正文/时间/wxid，跳过昵称解析查询。
            let Ok(msgs) = svc.read_messages_skip_display(u, 200) else {
                continue;
            };
            let Some(ev) = self.evaluate_with_cache(u, cand_rows, msgs) else {
                continue;
            };
            // 所有可见文本行都被强匹配解释且至少 2 行时即为唯一确定会话，立即返回（绝不提前停在不完整匹配上）
            if ev.text_exact_cnt >= 3 || (ev.text_exact_cnt >= 2 && ev.strong_cnt >= 4) {
                return Some(ev);
            }
            let better = match &best {
                None => true,
                Some(b) => {
                    (ev.text_exact_cnt, ev.strong_cnt, ev.score)
                        > (b.text_exact_cnt, b.strong_cnt, b.score)
                }
            };
            if better {
                best = Some(ev);
            }
        }
        best.filter(best_session_acceptable)
    }

    fn search_contact_usernames(&mut self, svc: &Service, query: &str) -> Vec<String> {
        if let Some((at, us)) = self.contact_search_cache.get(query) {
            if at.elapsed().as_secs() < CONTACT_SEARCH_TTL_SECS {
                return us.clone();
            }
        }
        match svc.search_contacts(query, 6) {
            Ok(cs) => {
                let us: Vec<String> = cs
                    .into_iter()
                    .map(|c| c.username.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .collect();
                self.contact_search_cache
                    .retain(|_, (at, _)| at.elapsed().as_secs() < CONTACT_SEARCH_TTL_SECS);
                if self.contact_search_cache.len() >= CONTACT_SEARCH_CACHE_MAX {
                    let oldest = self
                        .contact_search_cache
                        .iter()
                        .min_by_key(|(_, (at, _))| *at)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        self.contact_search_cache.remove(&k);
                    }
                }
                self.contact_search_cache
                    .insert(query.to_string(), (Instant::now(), us.clone()));
                us
            }
            // 查询错误不缓存为空列表：本轮退避到期后可重新检索。
            Err(_) => Vec::new(),
        }
    }

    fn identify_session(
        &mut self,
        svc: &Service,
        cand_rows: &[ChatRowInfo],
        cells: &[Vec<String>],
    ) -> Option<CandidateEval> {
        let fp = identify_rows_fingerprint(cand_rows, cells);
        if self.last_identify_fp != fp {
            // 用户切会话或滚动出新文字时指纹立即变化：清零退避当场重试。
            self.last_identify_fp = fp;
            self.identify_fail_count = 0;
            self.next_identify_at = None;
        } else if self.next_identify_at.is_some_and(|at| Instant::now() < at) {
            return None;
        }

        let found = self.identify_session_inner(svc, cand_rows, cells);
        if found.is_some() {
            self.identify_fail_count = 0;
            self.next_identify_at = None;
        } else {
            self.identify_fail_count = self.identify_fail_count.saturating_add(1);
            // 连续失败按 min(10s, 2s * 2^min(fail-1,2)) 退避，窗口内不查 SQL 直接返回 None 走未识别清空。
            let shift = self.identify_fail_count.saturating_sub(1).min(2);
            let secs = (2u64 << shift).min(10);
            self.next_identify_at = Some(Instant::now() + Duration::from_secs(secs));
        }
        found
    }

    fn identify_session_inner(
        &mut self,
        svc: &Service,
        cand_rows: &[ChatRowInfo],
        cells: &[Vec<String>],
    ) -> Option<CandidateEval> {
        let mut contact_cands: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut queries: Vec<String> = Vec::new();
        let mut seen_q: HashSet<String> = HashSet::new();
        // 1) 快速路径：只用左栏单元首个文本（标题）检索，避免预览摘要误中；单轮检索次数硬上限 6。
        for cell in cells.iter().take(14) {
            let Some(first) = cell.first() else {
                continue;
            };
            let q = first.trim();
            if looks_like_contact_name(q) && seen_q.insert(q.to_string()) {
                queries.push(q.to_string());
                if queries.len() >= 6 {
                    break;
                }
            }
        }
        for q in &queries {
            for u in self.search_contact_usernames(svc, q) {
                if seen.insert(u.clone()) {
                    contact_cands.push(u);
                }
            }
        }
        let mut seen_tried: HashSet<String> = HashSet::new();
        if let Some(ev) =
            self.try_candidate_usernames(svc, cand_rows, &contact_cands, &mut seen_tried)
        {
            return Some(ev);
        }

        // 2) 慢速兜底（仅联系人候选未命中才调用）：discover 列表与原合并顺序保持优先级，去重后读未试候选。
        self.ensure_discover_usernames(svc);
        let mut combined = self.discover_usernames.clone();
        for u in contact_cands {
            if !combined.iter().any(|x| x == &u) {
                combined.push(u);
            }
        }
        self.try_candidate_usernames(svc, cand_rows, &combined, &mut seen_tried)
    }

    /// 同步入口（供外部同步调用方与兼容保留）：一次性 Qt 查询与标签 IPC 全在当前调用线程执行。
    pub fn run_tick(&mut self, svc: &Service, settings: &UiEnhanceProfile) -> Value {
        let t_start = Instant::now();
        let raw = match bridge::qt_query_chat_rows(svc) {
            Ok(v) => v,
            Err(e) => {
                return json!({
                    "running": true,
                    "enabled": settings.active(),
                    "phase": "query_error",
                    "drawn_tags": self.prev_drawn,
                    "last_error": e.to_string(),
                });
            }
        };
        let snap = ChatRowsSnapshot::from_value(&raw);
        match self.prepare_tick(svc, settings, &snap, t_start) {
            EnhancePrepare::Done(status) => status,
            EnhancePrepare::Sync(pending) => {
                let res = bridge::qt_sync_enhance(svc, &pending.tags);
                self.complete_tick(pending, res)
            }
        }
    }

    /// 后台纯宿主计算前半段：消费已取好的可见行快照 `snap`（不调用任何 `bridge` Qt IPC），
    /// 只在宿主侧完成 `read_messages`/会话识别/角色与 DP 对齐，产出 `EnhancePrepare`。
    /// 所有 `qt_sync_enhance` 标签下发都拆给主桥接线程执行，慢快照重解密不再阻塞心跳 `drain`。
    pub(crate) fn prepare_tick(
        &mut self,
        svc: &Service,
        settings: &UiEnhanceProfile,
        snap: &ChatRowsSnapshot,
        t_start: Instant,
    ) -> EnhancePrepare {
        if !snap.found || snap.rows.is_empty() {
            let status = json!({
                "running": true,
                "enabled": settings.active(),
                "phase": if snap.minimized { "window_minimized" } else { "no_visible_chat" },
                "minimized": snap.minimized,
                "visible_rows": 0,
                "drawn_tags": 0,
            });
            return match self.prepare_clear_tags(status.clone()) {
                Some(p) => EnhancePrepare::Sync(p),
                None => EnhancePrepare::Done(status),
            };
        }

        let cand_rows: Vec<ChatRowInfo> = snap
            .rows
            .iter()
            .filter(|r| r.has_bubble || !r.divider_text.trim().is_empty())
            .cloned()
            .collect();
        if cand_rows.is_empty() {
            let status = json!({
                "running": true,
                "enabled": settings.active(),
                "phase": "no_candidate_rows",
                "visible_rows": snap.rows.len(),
                "drawn_tags": 0,
            });
            return match self.prepare_clear_tags(status.clone()) {
                Some(p) => EnhancePrepare::Sync(p),
                None => EnhancePrepare::Done(status),
            };
        }

        // 未变化指纹稳态跳过整拍 read_messages / DP / qt_sync_enhance：每 5s 或上次有 skipped 仍强制全算兜底。
        let fp = enhance_tick_fingerprint(settings, &cand_rows, &snap.session_cells);
        if self.last_fp == Some(fp)
            && self
                .last_full_calc_at
                .is_some_and(|at| at.elapsed().as_secs() < FP_FULL_RECALC_SECS)
            && !self.last_sync_had_skips
            && self.last_tags_sync_clean
        {
            if let Some(session) = self.session.clone() {
                let is_group = session.ends_with("@chatroom");
                return EnhancePrepare::Done(json!({
                    "running": true,
                    "enabled": settings.active(),
                    "phase": "ok",
                    "session": session,
                    "is_group": is_group,
                    "visible_rows": snap.rows.len(),
                    "matched_rows": self.last_matched_conf,
                    "drawn_tags": self.prev_drawn,
                    "owner": self.last_owner.clone(),
                    "admin_count": self.last_admin_count,
                    "placement": settings.placement,
                    "tick_cost_ms": t_start.elapsed().as_millis() as u64,
                    "last_sync_result": self.last_sync_summary.clone(),
                    "last_error": Value::Null,
                }));
            }
        }

        // 1) 先用缓存会话快路径验证（一次只读快照 SQL）
        let mut chosen: Option<CandidateEval> = None;
        let mut had_cached = false;
        if let Some(cur) = self.session.clone() {
            had_cached = true;
            let read_res = if settings.show_sender_name {
                svc.read_messages(&cur, MSG_WINDOW)
            } else {
                svc.read_messages_skip_display(&cur, MSG_WINDOW)
            };
            if let Ok(msgs) = read_res {
                if let Some(ev) = self.evaluate_with_cache(&cur, &cand_rows, msgs) {
                    if cached_session_valid(&ev) {
                        chosen = Some(ev);
                    }
                }
            }
        }

        // 2) 缓存会话不匹配（切了会话/大幅滚动）→ 全量候选识别
        if chosen.is_none() {
            chosen = self.identify_session(svc, &cand_rows, &snap.session_cells);
            if let Some(ev) = &chosen {
                self.session = Some(ev.username.clone());
            } else if had_cached {
                self.session = None;
            }
        }

        let Some(ev) = chosen else {
            // 切到了无法确认的会话或纯图片无锚点屏幕：清掉旧标签，绝不把上一会话的时间/wxid 画在新气泡旁
            let status = json!({
                "running": true,
                "enabled": settings.active(),
                "phase": "session_unresolved",
                "visible_rows": snap.rows.len(),
                "drawn_tags": 0,
                "note": "当前可见内容无足够文本/时间锚点确认会话，已清空标签（不猜测绘制）",
            });
            return match self.prepare_clear_tags(status.clone()) {
                Some(p) => EnhancePrepare::Sync(p),
                None => EnhancePrepare::Done(status),
            };
        };

        let session = ev.username.clone();
        let is_group = session.ends_with("@chatroom");
        let roles = if is_group && settings.show_group_role {
            self.roles_for(svc, &session)
        } else {
            RoomRoles::default()
        };

        let sess_hash = fnv1a_hex8(session.as_bytes());
        let mut tags: Vec<QtEnhanceTagSpec> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for (i, row) in cand_rows.iter().enumerate() {
            if !ev.conf.get(i).copied().unwrap_or(false) {
                continue;
            }
            let Some(msg) = ev
                .assigned
                .get(i)
                .and_then(|j| *j)
                .and_then(|j| ev.msgs.get(j))
            else {
                continue;
            };
            let Some((text, x, y, w, h)) = build_tag(row, msg, is_group, Some(&roles), settings)
            else {
                continue;
            };
            let lid: String = msg
                .local_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(24)
                .collect();
            let id = format!("{sess_hash}_{lid}");
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            tags.push(QtEnhanceTagSpec {
                id,
                row_ptr: row.row_ptr,
                expected_row_y: row.y,
                x,
                y,
                w,
                h,
                text,
            });
        }

        let tag_count = tags.len();
        let diff_skip = self.last_tags_sync_clean
            && self
                .last_tags_sent_at
                .is_some_and(|at| at.elapsed().as_secs() < TAGS_RESEND_SECS)
            && tags_eq(&tags, &self.last_sent_tags);
        let meta = EnhanceNormalMeta {
            fp,
            session,
            is_group,
            visible_rows: snap.rows.len(),
            tag_count,
            matched_conf: ev.matched_conf_count,
            owner: if is_group { roles.owner } else { String::new() },
            admin_count: roles.admins.len(),
            placement: settings.placement.clone(),
            enabled: settings.active(),
            started_at: t_start,
        };
        if diff_skip {
            // 标签与上次干净下发的结果完全一致：跳过本次 qt_sync_enhance IPC（双保险，和指纹跳过并存）。
            self.prev_drawn = tag_count;
            self.last_sync_had_skips = false;
            return EnhancePrepare::Done(self.finish_normal_status(meta));
        }
        EnhancePrepare::Sync(PendingEnhanceSync {
            tags,
            ctx: EnhanceSyncCtx::Normal(meta),
        })
    }

    /// 后半段：主桥接线程执行完 `qt_sync_enhance` 后把 `Result` 连同请求回传，在本方法内推进同步状态。
    pub(crate) fn complete_tick(
        &mut self,
        pending: PendingEnhanceSync,
        sync_res: wxlink_core::Result<Value>,
    ) -> Value {
        let PendingEnhanceSync { tags, ctx } = pending;
        match ctx {
            EnhanceSyncCtx::Clear { status } => {
                self.complete_clear_tags(&sync_res);
                status
            }
            EnhanceSyncCtx::Normal(meta) => match sync_res {
                Ok(res) => {
                    let skipped = res.get("skipped").and_then(Value::as_u64).unwrap_or(0);
                    let clean = res.get("skipped").and_then(Value::as_u64) == Some(0);
                    self.prev_drawn = meta.tag_count;
                    self.last_sync_had_skips = !clean;
                    if clean {
                        self.last_sent_tags = tags;
                        self.last_tags_sync_clean = true;
                        self.last_tags_sent_at = Some(Instant::now());
                    } else {
                        // 有行 y 漂移等导致未贴全：下拍必须重发，不能当成已同步成功。
                        self.last_tags_sync_clean = false;
                    }
                    self.last_sync_summary = json!({
                        "created": res.get("created").and_then(Value::as_u64).unwrap_or(0),
                        "updated": res.get("updated").and_then(Value::as_u64).unwrap_or(0),
                        "deleted": res.get("deleted").and_then(Value::as_u64).unwrap_or(0),
                        "skipped": skipped,
                        "tags_wanted": res.get("tags_wanted").and_then(Value::as_u64).unwrap_or(0),
                    });
                    self.finish_normal_status(meta)
                }
                Err(e) => {
                    self.last_tags_sync_clean = false;
                    self.last_sync_had_skips = true;
                    self.invalidate_fp_cache();
                    json!({
                        "running": true,
                        "enabled": meta.enabled,
                        "phase": "sync_error",
                        "session": meta.session,
                        "drawn_tags": self.prev_drawn,
                        "last_error": e.to_string(),
                    })
                }
            },
        }
    }

    /// 正常路径公共收尾字段与状态 JSON（顺序与原 `run_tick` 1635-1660 行完全一致）。
    fn finish_normal_status(&mut self, meta: EnhanceNormalMeta) -> Value {
        self.last_matched_conf = meta.matched_conf;
        self.last_owner = if meta.is_group {
            meta.owner.clone()
        } else {
            String::new()
        };
        self.last_admin_count = meta.admin_count;
        self.last_fp = Some(meta.fp);
        self.last_full_calc_at = Some(Instant::now());

        json!({
            "running": true,
            "enabled": meta.enabled,
            "phase": "ok",
            "session": meta.session,
            "is_group": meta.is_group,
            "visible_rows": meta.visible_rows,
            "matched_rows": meta.matched_conf,
            "drawn_tags": meta.tag_count,
            "owner": self.last_owner.clone(),
            "admin_count": self.last_admin_count,
            "placement": meta.placement,
            "tick_cost_ms": meta.started_at.elapsed().as_millis() as u64,
            "last_sync_result": self.last_sync_summary.clone(),
            "last_error": Value::Null,
        })
    }
}

#[cfg(test)]
mod heartbeat_split_tests {
    use super::*;

    fn test_service() -> Service {
        Service::new(wxlink_core::service::Config::default())
    }

    fn test_settings() -> UiEnhanceProfile {
        UiEnhanceProfile {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn prepare_clear_and_complete_clear_match_legacy_clear_semantics() {
        let svc = test_service();
        let settings = test_settings();
        let mut st = EnhanceWorkerState::default();
        let snap = ChatRowsSnapshot {
            found: false,
            minimized: true,
            rows: Vec::new(),
            session_cells: Vec::new(),
        };
        // 原本就没画过标签：纯 Done 返回 window_minimized，不需要任何标签 IPC。
        let p0 = st.prepare_tick(&svc, &settings, &snap, Instant::now());
        match p0 {
            EnhancePrepare::Done(v) => {
                assert_eq!(v["phase"], "window_minimized");
                assert_eq!(v["drawn_tags"], 0);
                assert_eq!(v["minimized"], true);
            }
            EnhancePrepare::Sync(_) => panic!("无旧标签时不应触发清空 IPC"),
        }

        // 模拟画过标签（prev_drawn > 0）：必须发空 Vec（QtSyncEnhance 全清语义）且按回执推进状态。
        st.prev_drawn = 3;
        let p1 = st.prepare_tick(&svc, &settings, &snap, Instant::now());
        let pend = match p1 {
            EnhancePrepare::Sync(p) => p,
            EnhancePrepare::Done(_) => panic!("有旧标签时必须触发清空"),
        };
        assert!(pend.tags.is_empty(), "清空必须是空期望集合");
        let done1 = st.complete_tick(pend, Ok(json!({ "skipped": 0 })));
        assert_eq!(done1["drawn_tags"], 0);
        assert_eq!(done1["phase"], "window_minimized");
        assert_eq!(st.prev_drawn, 0, "skipped==0 清空成功后 prev_drawn 清零");
        assert!(st.last_sent_tags.is_empty());
        assert!(st.last_tags_sync_clean);

        // 清空后再次同输入：回到零 IPC 的 Done。
        assert!(matches!(
            st.prepare_tick(&svc, &settings, &snap, Instant::now()),
            EnhancePrepare::Done(_)
        ));

        // skipped>0：prev_drawn 不归零，下拍继续重发清空（与原 clear_tags 一致）。
        st.prev_drawn = 2;
        let pend2 = match st.prepare_tick(&svc, &settings, &snap, Instant::now()) {
            EnhancePrepare::Sync(p) => p,
            _ => panic!("prev_drawn>0 必须请求同步"),
        };
        let _ = st.complete_tick(pend2, Ok(json!({ "skipped": 2 })));
        assert_eq!(st.prev_drawn, 2);
        assert!(!st.last_tags_sync_clean);

        // 清空 IPC Err：保持 prev_drawn 且 last_tags_sync_clean=false。
        let pend3 = match st.prepare_tick(&svc, &settings, &snap, Instant::now()) {
            EnhancePrepare::Sync(p) => p,
            _ => panic!("prev_drawn>0 必须请求同步"),
        };
        let _ = st.complete_tick(
            pend3,
            Err(wxlink_core::WxError::Other("模拟IPC失败".into())),
        );
        assert_eq!(st.prev_drawn, 2);
        assert!(!st.last_tags_sync_clean);
    }

    #[test]
    fn complete_normal_tick_state_transitions_match_legacy_match_block() {
        let mut st = EnhanceWorkerState::default();
        let mk_pend = || PendingEnhanceSync {
            tags: vec![QtEnhanceTagSpec {
                id: "k1".into(),
                row_ptr: 1,
                expected_row_y: 10,
                x: 1,
                y: 2,
                w: 30,
                h: 10,
                text: "12:00:00".into(),
            }],
            ctx: EnhanceSyncCtx::Normal(EnhanceNormalMeta {
                fp: 42,
                session: "wxid_a".into(),
                is_group: false,
                visible_rows: 5,
                tag_count: 1,
                matched_conf: 3,
                owner: String::new(),
                admin_count: 0,
                placement: "beside_bubble".into(),
                enabled: true,
                started_at: Instant::now(),
            }),
        };

        // Ok skipped==0：clean=true，保存 last_sent_tags、last_fp 更新。
        let s1 = st.complete_tick(
            mk_pend(),
            Ok(json!({ "created": 1, "updated": 0, "deleted": 0, "skipped": 0, "tags_wanted": 1 })),
        );
        assert_eq!(s1["phase"], "ok");
        assert_eq!(s1["drawn_tags"], 1);
        assert_eq!(s1["matched_rows"], 3);
        assert_eq!(s1["enabled"], true);
        assert_eq!(st.last_sent_tags.len(), 1);
        assert!(st.last_tags_sync_clean && !st.last_sync_had_skips);

        // Ok skipped>0：未贴全，下拍必须重发。
        let _ = st.complete_tick(mk_pend(), Ok(json!({ "skipped": 1 })));
        assert!(st.last_sync_had_skips && !st.last_tags_sync_clean);

        // Err：返回 sync_error 并失效指纹缓存（last_fp 清空），错误文本透传。
        let s_err = st.complete_tick(
            mk_pend(),
            Err(wxlink_core::WxError::Other("模拟同步错误".into())),
        );
        assert_eq!(s_err["phase"], "sync_error");
        assert_eq!(s_err["session"], "wxid_a");
        assert!(s_err["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("模拟同步错误"));
        assert_eq!(st.last_fp, None);
        assert!(st.last_sync_had_skips && !st.last_tags_sync_clean);
    }
}

fn fnv1a_hex8(bytes: &[u8]) -> String {
    let mut h: u32 = 0x811c9dc5;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    format!("{h:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        local_id: i64,
        ts: i64,
        kind: &str,
        text: &str,
        wxid: &str,
        is_self: bool,
    ) -> MessageRow {
        MessageRow {
            db: "message_3.db".into(),
            local_id: local_id.to_string(),
            sender_id: "2".into(),
            sender_name: wxid.to_string(),
            is_self,
            local_type: 1,
            create_time: ts,
            body: String::new(),
            group_sender: None,
            kind: kind.to_string(),
            text: text.to_string(),
            error: None,
            sender_display: wxid.to_string(),
            sender_wxid: wxid.to_string(),
            quote_text: None,
        }
    }

    fn text_row(y: i32, text: &str) -> ChatRowInfo {
        ChatRowInfo {
            row_ptr: (0x1000 + y) as u64,
            row_class: "mmui::ChatTextItemView".into(),
            y,
            h: 56,
            w: 772,
            has_bubble: true,
            bubble_dx: 80,
            bubble_dy: 8,
            bubble_w: 180,
            bubble_h: 36,
            text: text.to_string(),
            divider_text: String::new(),
            recall_badge: None,
        }
    }

    fn div_row(y: i32, text: &str) -> ChatRowInfo {
        ChatRowInfo {
            row_ptr: (0x1000 + y) as u64,
            row_class: "mmui::ChatItemView".into(),
            y,
            h: 41,
            w: 772,
            has_bubble: true,
            bubble_dx: 362,
            bubble_dy: 0,
            bubble_w: 48,
            bubble_h: 41,
            text: text.to_string(),
            divider_text: text.to_string(),
            recall_badge: None,
        }
    }

    fn image_row(y: i32) -> ChatRowInfo {
        ChatRowInfo {
            row_class: "mmui::ChatImageItemView".into(),
            ..text_row(y, "")
        }
    }

    #[test]
    fn text_match_and_divider_time_rules() {
        assert_eq!(text_match_score("你好", "你好"), 100);
        assert_eq!(text_match_score("a\u{a0}b", "a b"), 100);
        assert_eq!(text_match_score("完全不相关的内容", "你好呀"), 0);
        let long_msg = "这是一段很长很长的消息内容，用来验证省略号前缀匹配是否正常工作。".repeat(4);
        assert!(text_match_score(&format!("{}…", &long_msg[..60]), &long_msg) >= 88);
        // 10:20 本地时区转换后 HH:MM 提取：直接构造与 local_hm 相同的 ts 保证测试与机器时区无关
        let base_ts = 1_800_000_000i64;
        let (h, m) = local_hm(base_ts);
        assert!(divider_matches_ts(base_ts, &format!("{h:02}:{m:02}")));
        assert!(divider_matches_ts(base_ts, &format!("昨天 {h:02}:{m:02}")));
        assert!(!divider_matches_ts(
            base_ts,
            &format!("{:02}:{:02}", (h + 3) % 24, (m + 17) % 60)
        ));
    }

    #[test]
    fn monotonic_alignment_disambiguates_duplicates_and_skips() {
        let base = 1_800_000_000i64;
        let (h, m) = local_hm(base + 600);
        let div_t = format!("{h:02}:{m:02}");
        let msgs = vec![
            msg(0, base - 120, "text", "开场（屏幕外）", "wxid_x", false),
            msg(1, base, "text", "好的", "wxid_a", false),
            msg(2, base + 10, "image", "[图片]", "wxid_b", false),
            msg(3, base + 600, "text", "好的", "wxid_b", false),
            msg(4, base + 650, "text", "尾句", "wxid_a", false),
        ];
        let rows = vec![
            text_row(10, "好的"),
            image_row(66),
            div_row(122, &div_t),
            text_row(170, "好的"),
            text_row(230, "尾句"),
        ];
        let assigned = align_rows_to_messages(&rows, &msgs);
        let conf = confident_mask(&rows, &msgs, &assigned);
        assert_eq!(assigned[0], Some(1));
        assert_eq!(
            assigned[1],
            Some(2),
            "图片行被锚点夹住且无中间库消息时应精确对齐"
        );
        assert_eq!(
            assigned[2],
            Some(3),
            "分隔条可与其下方同分钟消息共享 DB 下标作锚点"
        );
        assert_eq!(assigned[3], Some(3));
        assert_eq!(assigned[4], Some(4));
        assert!(conf[0] && conf[1] && conf[3] && conf[4]);
        assert!(conf[2], "分隔条自身是强锚点");

        // 中间多出一条未显示的库消息导致跨度不吻合时，非文本图片行绝不能猜测绘制
        let msgs_gap = vec![
            msg(1, base, "text", "好的", "wxid_a", false),
            msg(2, base + 10, "image", "[图片]", "wxid_b", false),
            msg(
                3,
                base + 30,
                "text",
                "另一条不在屏上的消息",
                "wxid_c",
                false,
            ),
            msg(4, base + 40, "image", "[图片2]", "wxid_d", false),
            msg(5, base + 60, "text", "尾句", "wxid_a", false),
        ];
        let rows_gap = vec![text_row(10, "好的"), image_row(66), text_row(230, "尾句")];
        let a2 = align_rows_to_messages(&rows_gap, &msgs_gap);
        let c2 = confident_mask(&rows_gap, &msgs_gap, &a2);
        assert_eq!(a2[0], Some(0));
        assert_eq!(a2[2], Some(4));
        assert!(c2[0] && c2[2]);
        assert!(!c2[1], "锚点间 DB 消息多于可见非分隔行时绝不猜画非文本行");
    }

    #[test]
    fn tag_contains_seconds_wxid_and_role_and_avoids_recall_badge() {
        let base = 1_800_000_000i64;
        let m_admin = msg(9, base, "text", "hello world", "wxid_admin1", false);
        let mut roles = RoomRoles {
            owner: "wxid_boss".into(),
            admins: HashSet::new(),
        };
        roles.admins.insert("wxid_admin1".into());
        let settings = UiEnhanceProfile {
            enabled: true,
            ..Default::default()
        };
        let mut row = text_row(10, "hello world");
        row.recall_badge = Some([268, 8, 90, 22]); // 默认气泡右外侧正好撞上角标位置
        let (text, x, y, w, h) = build_tag(&row, &m_admin, true, Some(&roles), &settings).unwrap();
        assert!(
            text.contains(&format_hms(base)),
            "标签必须含精确秒数时间: {text}"
        );
        assert!(text.contains("群管理"), "标签必须含群管理员身份: {text}");
        assert!(text.contains("wxid_admin1"), "标签必须含 wxid: {text}");
        assert!(x >= 4 && y >= 0 && w >= 50 && h >= 30);

        // 群主判定优先于普通成员
        let m_owner = msg(10, base, "text", "hi", "wxid_boss", false);
        let (t2, ..) =
            build_tag(&text_row(10, "hi"), &m_owner, true, Some(&roles), &settings).unwrap();
        assert!(t2.contains("群主"), "{t2}");

        // 分隔条不画标签
        assert!(build_tag(&div_row(0, "00:54"), &m_owner, false, None, &settings).is_none());
    }

    #[test]
    fn note_card_items_and_video_overlay_match_real_world_shapes() {
        // 1) 真实笔记（sub_type=24、无 <title>）：m.text 是 "[笔记] (2 条)"，正文标题在 record_items_json 的 datatitle/datadesc
        let xml = "<msg><appmsg><type>24</type><title></title><recorditem><recordinfo><datalist>            <dataitem datatype=\"1\"><datatitle>淘宝闪购15免单卡 2💰</datatitle><datadesc>1.先淘宝的闪购改地址再点开活动</datadesc></dataitem>            <dataitem datatype=\"1\"><datatitle>美团部分不常用号会给16无门槛</datatitle><datadesc>①http://dpurl.cn/abc</datadesc></dataitem>        </datalist></recordinfo></recorditem></appmsg></msg>";
        let body_hex: String = xml.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let mut note_msg = msg(
            171,
            1_800_000_000,
            "note",
            "[笔记] (2 条)",
            "wxid_owner_note",
            false,
        );
        note_msg.local_type = 103079215153;
        note_msg.body = body_hex;

        let cache = build_msg_cache(&note_msg);
        let row_text = "淘宝闪购15免单卡 2💰\n1.先淘宝的闪购改地址再点开活动\n笔记";
        let (rf, rl) = row_key_parts(&ChatRowInfo {
            text: row_text.to_string(),
            ..Default::default()
        });
        let sc = text_score_for_row(&rf, &rl, &note_msg, &cache);
        assert!(
            sc >= 88,
            "笔记卡片首行标题必须精确匹配 record_items 标题: score={sc} titles={:?}",
            cache.titles
        );

        // 2) 小程序 [小程序] 标题 → 气泡只显示标题
        let mut mp_msg = msg(
            172,
            1_800_000_100,
            "miniprogram_h5",
            "[小程序] 布谷维宠：萌宠幸运抽奖",
            "wxid_f85",
            false,
        );
        mp_msg.local_type = 49;
        let mp_cache = build_msg_cache(&mp_msg);
        let (mrf, mrl) = row_key_parts(&ChatRowInfo {
            text: "布谷维宠：萌宠幸运抽奖".to_string(),
            ..Default::default()
        });
        assert!(
            text_score_for_row(&mrf, &mrl, &mp_msg, &mp_cache) >= 95,
            "小程序去前缀标题应匹配"
        );

        // 3) 视频气泡带时长角标文字 row.text='27"' 仍按 kind=video 配对（弱分 50，不当作文本不匹配而判 0）
        let mut vrow = image_row(10);
        vrow.row_class = "mmui::ChatVideoItemView".into();
        vrow.text = "27\"".to_string();
        let vmsg = msg(173, 1_800_000_200, "video", "[视频 27\"]", "wxid_v", false);
        let vcache = build_msg_cache(&vmsg);
        let (vrf, vrl) = row_key_parts(&vrow);
        let ps = pair_score_prepared(&vrow, &vrf, &vrl, &vmsg, &vcache);
        assert!(ps >= 50, "视频行带时长角标必须仍按视频类型配对: {ps}");
        assert!(
            !is_strong_pair_with(&vrow, &vmsg, &vrf, &vrl, &vcache),
            "纯媒体类型匹配不应算文本强锚点"
        );

        // 4) 混合一屏（文本 + 笔记卡片 + 文本）端到端对齐：卡片有精确标题分、文本有精确正文分
        let m1 = msg(
            10,
            1_800_000_000,
            "text",
            "今天下午三点开会",
            "wxid_demo_owner",
            false,
        );
        let m2 = note_msg;
        let m3 = msg(
            12,
            1_800_000_060,
            "text",
            "记得提交链接",
            "wxid_demo_owner",
            false,
        );
        let msgs = vec![m1, m2, m3];
        let rows = vec![
            text_row(10, "今天下午三点开会"),
            text_row(66, row_text),
            text_row(122, "记得提交链接"),
        ];
        let a = align_rows_to_messages(&rows, &msgs);
        let c = confident_mask(&rows, &msgs, &a);
        assert_eq!(
            a,
            vec![Some(0), Some(1), Some(2)],
            "文本+笔记卡片混合行应按序精确对齐: {a:?}"
        );
        assert!(c[0] && c[1] && c[2], "三者都应通过置信门控: {c:?}");
        let ev = evaluate_session("123@chatroom", &rows, msgs).unwrap();
        assert!(
            best_session_acceptable(&ev),
            "混合卡片屏会话应可识别: strong={} exact={}",
            ev.strong_cnt,
            ev.text_exact_cnt
        );
    }

    #[test]
    fn repeated_identical_pairs_resolve_to_latest_bottom_occurrence() {
        // 历史里有两组完全同文同标题的 (text, note) 对，屏幕底部可见的是最新一组
        let base_ts = 1_800_000_000i64;
        let old_text = msg(
            134,
            base_ts,
            "text",
            "闪购优惠今天2元",
            "wxid_owner1",
            false,
        );
        let mut old_note = msg(
            135,
            base_ts + 6,
            "note",
            "[笔记] (2 条)",
            "wxid_owner1",
            false,
        );
        old_note.body = {
            let x = "<msg><appmsg><type>24</type><recorditem><recordinfo><datalist><dataitem datatype=\"1\"><datatitle>免单卡 2💰</datatitle></dataitem></datalist></recordinfo></recorditem></appmsg></msg>";
            x.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
        };
        let new_text = msg(
            170,
            base_ts + 400,
            "text",
            "闪购优惠今天2元",
            "wxid_owner1",
            false,
        );
        let mut new_note = msg(
            171,
            base_ts + 406,
            "note",
            "[笔记] (2 条)",
            "wxid_owner1",
            false,
        );
        new_note.body = old_note.body.clone();
        let msgs = vec![old_text, old_note, new_text, new_note];

        let rows = vec![
            text_row(10, "闪购优惠今天2元"),
            ChatRowInfo {
                row_class: "mmui::ChatNoteCardItemView".into(),
                text: "免单卡 2💰".to_string(),
                row_ptr: 0x9999,
                y: 66,
                ..text_row(66, "免单卡 2💰")
            },
        ];
        let a = align_rows_to_messages(&rows, &msgs);
        assert_eq!(
            a,
            vec![Some(2), Some(3)],
            "同分平局必须对齐到底部最新一组 (170,171) 而非旧组 (134,135): {a:?}"
        );
        assert_eq!(
            format_hms(msgs[a[1].unwrap()].create_time),
            format_hms(base_ts + 406)
        );
    }

    fn to_hex(s: &str) -> String {
        s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    // ---- 改动前原版参考实现（黄金对照专用，勿与生产代码共享优化逻辑）----

    fn ref_score_norm(nt: &str, mt: &str) -> i32 {
        if nt.is_empty() || mt.is_empty() {
            return 0;
        }
        if nt == mt {
            return 100;
        }
        let nt_s = strip_ellipsis(nt);
        let mt_s = strip_ellipsis(mt);
        if nt_s.chars().count() >= 6 && mt.starts_with(nt_s) {
            return 92;
        }
        if nt.chars().count() >= 50 {
            let a: Vec<char> = nt.chars().take(50).collect();
            let b: Vec<char> = mt.chars().take(50).collect();
            if a == b {
                return 90;
            }
        }
        if mt_s.chars().count() >= 6 && nt.starts_with(mt_s) {
            return 85;
        }
        if mt.chars().count() >= 6 && nt.starts_with(mt) {
            return 94;
        }
        if nt.chars().count() >= 4 && mt.contains(nt) {
            return 75;
        }
        if mt.chars().count() >= 4 && nt.contains(mt) {
            return 70;
        }
        0
    }

    fn ref_divider_matches_ts(ts: i64, div_text: &str) -> bool {
        if ts <= 0 {
            return false;
        }
        let (th, tm) = local_hm(ts);
        let chars: Vec<char> = div_text.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if chars[i] == ':' && i >= 1 && i + 3 <= chars.len() {
                let h_start = if i >= 2 && chars[i - 2].is_ascii_digit() {
                    i - 2
                } else {
                    i - 1
                };
                if chars[i - 1].is_ascii_digit()
                    && chars[i + 1].is_ascii_digit()
                    && chars[i + 2].is_ascii_digit()
                    && (i + 3 >= chars.len() || !chars[i + 3].is_ascii_digit())
                {
                    let hs: String = chars[h_start..i].iter().collect();
                    let ms: String = chars[i + 1..i + 3].iter().collect();
                    if let (Ok(h), Ok(m)) = (hs.parse::<i64>(), ms.parse::<i64>()) {
                        if h == th && m == tm {
                            return true;
                        }
                    }
                }
            }
            i += 1;
        }
        false
    }

    fn ref_text_score_for_row(
        full_nt: &str,
        first_nt: &str,
        msg: &MessageRow,
        cache: &MsgMatchCache,
    ) -> i32 {
        if msg.kind == "text" {
            return score_norm(full_nt, &cache.primary);
        }
        let mut best = score_norm(full_nt, &cache.primary);
        for t in &cache.titles {
            best = best
                .max(score_norm(full_nt, t))
                .max(score_norm(first_nt, t));
        }
        best
    }

    fn ref_align(rows: &[ChatRowInfo], msgs: &[MessageRow]) -> Vec<Option<usize>> {
        let n = rows.len().min(80);
        if n == 0 || msgs.is_empty() {
            return vec![None; rows.len()];
        }
        let start_m = msgs.len().saturating_sub(ALIGN_WINDOW_MAX);
        let ms = &msgs[start_m..];
        let caches_all = msg_caches_for(msgs);
        let row_keys: Vec<(String, String)> = rows.iter().take(n).map(row_key_parts).collect();
        let m = ms.len();
        let neg = i32::MIN / 4;

        let mut cur = vec![0i32; m + 1];
        let mut back_prev_p = vec![0u32; n * (m + 1)];
        let mut back_k = vec![u32::MAX; n * (m + 1)];

        for i in 0..n {
            let mut next = vec![neg; m + 1];
            let is_div = !rows[i].divider_text.trim().is_empty();

            for p in 0..=m {
                if cur[p] <= neg / 2 {
                    continue;
                }
                let val = cur[p].saturating_sub(ROW_SKIP_PENALTY);
                if val > next[p] {
                    next[p] = val;
                    back_prev_p[i * (m + 1) + p] = p as u32;
                    back_k[i * (m + 1) + p] = u32::MAX;
                }
            }

            let mut pref_max = neg;
            let mut pref_arg = 0usize;
            for (k, msg_k) in ms.iter().enumerate() {
                let p = k;
                if cur[p] >= pref_max {
                    pref_max = cur[p];
                    pref_arg = p;
                }
                if pref_max <= neg / 2 {
                    continue;
                }
                let ps = pair_score_prepared(
                    &rows[i],
                    &row_keys[i].0,
                    &row_keys[i].1,
                    msg_k,
                    &caches_all[start_m + k],
                );
                if ps <= 0 {
                    continue;
                }
                let dest = if is_div { k } else { k + 1 };
                let val = pref_max + ps;
                if val >= next[dest] {
                    next[dest] = val;
                    back_prev_p[i * (m + 1) + dest] = pref_arg as u32;
                    back_k[i * (m + 1) + dest] = k as u32;
                }
            }
            cur = next;
        }

        let mut best_p = 0usize;
        for p in 1..=m {
            if cur[p] >= cur[best_p] {
                best_p = p;
            }
        }
        let mut assigned = vec![None; rows.len()];
        let mut p_col = best_p;
        for i in (0..n).rev() {
            let prev_p = back_prev_p[i * (m + 1) + p_col] as usize;
            let bk = back_k[i * (m + 1) + p_col];
            if bk != u32::MAX {
                assigned[i] = Some(start_m + bk as usize);
            }
            p_col = prev_p;
        }
        assigned
    }

    fn ref_conf(
        rows: &[ChatRowInfo],
        msgs: &[MessageRow],
        assigned: &[Option<usize>],
    ) -> Vec<bool> {
        let non_div = |r: &ChatRowInfo| r.divider_text.trim().is_empty();
        let caches = msg_caches_for(msgs);
        let rkeys: Vec<(String, String)> = rows.iter().map(row_key_parts).collect();
        let strong_at = |r_idx: usize, m_idx: usize| -> bool {
            match (
                rows.get(r_idx),
                msgs.get(m_idx),
                caches.get(m_idx),
                rkeys.get(r_idx),
            ) {
                (Some(r), Some(m), Some(c), Some((rf, rl))) => is_strong_pair_with(r, m, rf, rl, c),
                _ => false,
            }
        };
        let mut out = vec![false; rows.len()];
        for i in 0..rows.len() {
            let Some(j) = assigned.get(i).and_then(|x| *x) else {
                continue;
            };
            if j >= msgs.len() {
                continue;
            }
            if strong_at(i, j) {
                out[i] = true;
                continue;
            }
            let mut prev_anchor: Option<(usize, usize)> = None;
            for p in (0..i).rev() {
                if let Some(pj) = assigned.get(p).and_then(|x| *x) {
                    if pj < msgs.len() && strong_at(p, pj) {
                        prev_anchor = Some((p, pj));
                        break;
                    }
                }
            }
            let mut next_anchor: Option<(usize, usize)> = None;
            for (q, _) in rows.iter().enumerate().skip(i + 1) {
                if let Some(qj) = assigned.get(q).and_then(|x| *x) {
                    if qj < msgs.len() && strong_at(q, qj) {
                        next_anchor = Some((q, qj));
                        break;
                    }
                }
            }
            if let (Some((pi, pj)), Some((qi, qj))) = (prev_anchor, next_anchor) {
                let mid_non_div = rows[(pi + 1)..qi].iter().filter(|r| non_div(r)).count() as i32;
                let nd_left = rows[(pi + 1)..=i].iter().filter(|r| non_div(r)).count() as i32;
                if qj > pj
                    && (qj - pj - 1) as i32 == mid_non_div
                    && (j as i32 - pj as i32) == nd_left
                {
                    out[i] = true;
                }
            }
        }
        out
    }

    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            if n == 0 {
                0
            } else {
                (self.next_u64() % (n as u64)) as usize
            }
        }

        fn pick<'a, T>(&mut self, arr: &'a [T]) -> &'a T {
            &arr[self.below(arr.len())]
        }
    }

    #[test]
    fn score_and_divider_zero_alloc_match_reference() {
        let mut rng = Lcg(0x9e3779b97f4a7c15);
        let alphabet = [
            "0", "1", "9", "2", "3", "4", "5", "6", "7", "8", ":", "a", " ", "中", "…", "...",
            "😀", "\u{a0}", "-", "昨天", ".",
        ];
        let long = "这是一段足够长用来测试省略号和五十字截断逻辑的正文内容".repeat(3);
        for case in 0..60000 {
            let len = rng.below(28);
            let mut s = String::new();
            for _ in 0..len {
                s.push_str(rng.pick(&alphabet));
            }
            if case % 4 == 0 {
                let h = rng.below(24);
                let m = rng.below(60);
                s = format!(
                    "{}{h:02}:{m:02}{}",
                    ["", "昨天 ", "x", "123"][case % 4],
                    [":56", "尾", "9", ""][case % 4]
                );
            } else if case % 7 == 0 {
                let prefix: String = long.chars().take(15 + case % 30).collect();
                s = format!("{prefix}…");
            }
            let mt = if case % 3 == 0 {
                long.as_str()
            } else {
                s.as_str()
            };
            let nt_norm = normalize_ws(&s);
            let mt_norm = normalize_ws(mt);
            assert_eq!(
                score_norm(&nt_norm, &mt_norm),
                ref_score_norm(&nt_norm, &mt_norm),
                "score_norm 不一致: nt={nt_norm:?} mt={mt_norm:?}"
            );
            let ts = [
                0i64,
                -3,
                1_800_000_000 + (case as i64 * 37 % 86400),
                1_800_000_000,
            ][case % 4];
            assert_eq!(
                divider_matches_ts(ts, &s),
                ref_divider_matches_ts(ts, &s),
                "divider_matches_ts 不一致: ts={ts} s={s:?}"
            );
        }
    }

    #[test]
    fn align_and_conf_golden_fuzz_matches_reference() {
        let note_xml = "<msg><appmsg><type>24</type><title></title><recorditem><recordinfo><datalist><dataitem datatype=\"1\"><datatitle>淘宝闪购15免单卡 2💰</datatitle><datadesc>1.先淘宝的闪购改地址再点开活动</datadesc></dataitem><dataitem datatype=\"1\"><datatitle>美团部分不常用号会给16无门槛</datatitle><datadesc>②http://example</datadesc></dataitem></datalist></recordinfo></recorditem></appmsg></msg>";
        let card_xml = "<msg><appmsg><type>5</type><title>卡片标题一</title><des>描述二补充内容</des></appmsg></msg>";
        let base_ts = 1_800_000_000i64;
        let long_text = "这是一段很长很长的消息内容用来验证省略号前缀匹配是否正常工作。".repeat(3);
        let mut pool = vec![
            msg(1, base_ts, "text", "好的", "wxid_a", false),
            msg(2, base_ts, "text", "收到", "wxid_b", false),
            msg(3, base_ts, "text", "重复内容同文", "wxid_a", false),
            msg(4, base_ts, "text", "重复内容同文", "wxid_c", true),
            msg(5, base_ts, "text", &long_text, "wxid_b", false),
            msg(6, base_ts, "text", "a  b\u{a0}c", "wxid_a", false),
        ];
        let mut note = msg(7, base_ts, "note", "[笔记] (2 条)", "wxid_n", false);
        note.local_type = 103079215153;
        note.body = to_hex(note_xml);
        pool.push(note);
        let mut link = msg(8, base_ts, "link", "[链接] 卡片标题一", "wxid_l", false);
        link.local_type = 49;
        link.body = to_hex(card_xml);
        link.quote_text = Some("引用摘要内容".to_string());
        pool.push(link);
        pool.push(msg(
            9,
            base_ts,
            "miniprogram_h5",
            "[小程序] 布谷维宠：萌宠幸运抽奖",
            "wxid_m",
            false,
        ));
        pool.push(msg(10, base_ts, "image", "[图片]", "wxid_i", false));
        pool.push(msg(11, base_ts, "video", "[视频 27\"]", "wxid_v", false));
        pool.push(msg(12, base_ts, "voice", "[语音]", "wxid_vo", false));
        pool.push(msg(13, base_ts, "emoji", "[表情]", "wxid_e", false));
        pool.push(msg(14, base_ts, "system", "系统提示消息", "", false));
        pool.push(msg(15, base_ts, "sticker", "[动画表情]", "wxid_s", false));
        pool.push(msg(16, base_ts, "text", "系统提示消息", "wxid_t", false));

        let text_samples = [
            "好的",
            "收到",
            "重复内容同文",
            "完全不相关的内容",
            "淘宝闪购15免单卡 2💰\n1.先淘宝的闪购改地址再点开活动\n笔记",
            "卡片标题一",
            "描述二补充内容",
            "布谷维宠：萌宠幸运抽奖",
            "引用摘要内容",
            "27\"",
            "系统提示消息",
            "",
            "a b c",
        ];

        let mut lcg = Lcg(0x1234_5678_9abc_def1);
        // 跨用例复用同一个 match_cache 存储，顺便验证跨拍命中与窗口外淘汰不影响结果。
        let mut store = MatchCacheStore::new();
        for case in 0..2050usize {
            let bucket_base = base_ts + (case as i64 % 7) * 600;
            let msg_count = if case % 256 == 0 {
                605 + lcg.below(18)
            } else {
                lcg.below(36)
            };
            let mut msgs = Vec::with_capacity(msg_count);
            for idx in 0..msg_count {
                let mut m = lcg.pick(&pool).clone();
                m.local_id = format!("{}", 100 + idx);
                m.db = format!("message_{}.db", idx % 3);
                let bucket = lcg.below(5) as i64 * 60;
                m.create_time = bucket_base + bucket + (lcg.below(5) as i64) - 2;
                if m.kind != "note" && m.kind != "link" {
                    if lcg.below(6) == 0 {
                        m.text = format!("{}{}", m.text, "…");
                    }
                    // 对齐真实库不变量：非 XML 夹具的 body 与 kind/text 同步编码，避免同 key 同 body 却不同 text。
                    m.body = to_hex(&format!("{}|{}|{:?}", m.kind, m.text, m.quote_text));
                }
                msgs.push(m);
            }

            let row_count = if msg_count > 600 {
                6 + lcg.below(6)
            } else if case % 512 == 0 {
                85
            } else {
                lcg.below(32)
            };
            let mut div_pool: Vec<String> = Vec::new();
            for b in 0..5 {
                let (h, m) = local_hm(bucket_base + b * 60);
                div_pool.push(format!("{h:02}:{m:02}"));
                div_pool.push(format!("昨天 {h:02}:{m:02}"));
                div_pool.push(format!("{h}:{m:02}"));
                div_pool.push(format!("{:02}:{:02}", (h + 5) % 24, m));
            }
            div_pool.push("12:34:56".to_string());
            div_pool.push("x9:05尾".to_string());

            let mut rows: Vec<ChatRowInfo> = Vec::with_capacity(row_count);
            for r in 0..row_count {
                let y = (r as i32) * 56;
                let kind_sel = lcg.below(12);
                let row = match kind_sel {
                    0 | 1 => text_row(y, lcg.pick(&text_samples)),
                    2 => {
                        let prefix = match msgs.get(lcg.below(msgs.len().max(1))) {
                            Some(src) => {
                                src.text.chars().take(lcg.below(18) + 1).collect::<String>()
                            }
                            None => "省略号前缀兜底测试文本内容".to_string(),
                        };
                        let suffix = if lcg.below(2) == 0 { "…" } else { "..." };
                        text_row(y, &format!("{prefix}{suffix}"))
                    }
                    3 => div_row(y, lcg.pick(&div_pool)),
                    4 => image_row(y),
                    5 => ChatRowInfo {
                        row_class: "mmui::ChatVideoItemView".into(),
                        ..text_row(y, if lcg.below(2) == 0 { "" } else { "27\"" })
                    },
                    6 => ChatRowInfo {
                        row_class: "mmui::ChatVoiceItemView".into(),
                        ..text_row(y, "")
                    },
                    7 => ChatRowInfo {
                        row_class: "mmui::ChatEmoticonItemView".into(),
                        ..text_row(y, "")
                    },
                    8 => ChatRowInfo {
                        row_class: "mmui::ChatReferItemView".into(),
                        ..text_row(y, lcg.pick(&text_samples))
                    },
                    9 => ChatRowInfo {
                        has_bubble: false,
                        row_class: "mmui::ChatSystemItemView".into(),
                        ..text_row(y, "")
                    },
                    10 => ChatRowInfo {
                        has_bubble: false,
                        ..text_row(y, lcg.pick(&text_samples))
                    },
                    _ => {
                        let short: String = long_text.chars().take(14).collect();
                        text_row(y, &short)
                    }
                };
                rows.push(row);
            }

            let caches = msg_caches_cached(&msgs, &mut store);
            let rkeys: Vec<(String, String)> = rows.iter().map(row_key_parts).collect();
            let new_a = align_rows_prepared(&rows, &msgs, &caches, &rkeys);
            let new_c = confident_mask_prepared(&rows, &msgs, &new_a, &caches, &rkeys);
            let ref_a = ref_align(&rows, &msgs);
            let ref_c = ref_conf(&rows, &msgs, &ref_a);
            assert_eq!(
                new_a, ref_a,
                "case {case}: 新对齐 assigned 与原版参考实现不一致"
            );
            assert_eq!(
                new_c, ref_c,
                "case {case}: 新置信 conf 与原版参考实现不一致"
            );

            // 公开入口委托 prepared 后也必须逐元素一致
            if case % 25 == 0 {
                assert_eq!(align_rows_to_messages(&rows, &msgs), ref_a);
                assert_eq!(confident_mask(&rows, &msgs, &ref_a), ref_c);
            }

            // 额外用非单调/越界/长度不齐的随机 assigned 单独压测置信门控的锚点表逻辑
            if case % 3 == 0 {
                let alen = lcg.below(rows.len() + 5);
                let mut rand_assigned: Vec<Option<usize>> = Vec::with_capacity(alen);
                for _ in 0..alen {
                    if lcg.below(4) == 0 {
                        rand_assigned.push(None);
                    } else {
                        rand_assigned.push(Some(lcg.below(msgs.len() + 5)));
                    }
                }
                assert_eq!(
                    confident_mask_prepared(&rows, &msgs, &rand_assigned, &caches, &rkeys),
                    ref_conf(&rows, &msgs, &rand_assigned),
                    "case {case}: 随机 assigned 下置信门控不一致"
                );
            }

            // 卡片多 title 满分 break 等价抽查
            if !rows.is_empty() {
                for (mi, m) in msgs.iter().take(4).enumerate() {
                    let c = &caches[mi];
                    let (rf, rl) = row_key_parts(&rows[lcg.below(rows.len())]);
                    assert_eq!(
                        text_score_for_row(&rf, &rl, m, c),
                        ref_text_score_for_row(&rf, &rl, m, c)
                    );
                }
            }
        }
    }

    #[test]
    fn match_cache_store_reuses_and_invalidates_and_prunes() {
        let xml_a = "<msg><appmsg><title>标题甲</title></appmsg></msg>";
        let xml_b = "<msg><appmsg><title>标题乙完全不同</title></appmsg></msg>";
        let mut m1 = msg(50, 1_800_000_000, "link", "[链接] 标题甲", "wxid_a", false);
        m1.local_type = 49;
        m1.body = to_hex(xml_a);
        let mut store = MatchCacheStore::new();
        let c1 = msg_caches_cached(std::slice::from_ref(&m1), &mut store);
        assert_eq!(store.len(), 1);
        assert_eq!(c1[0].primary, normalize_ws(&m1.text));
        let c2 = msg_caches_cached(std::slice::from_ref(&m1), &mut store);
        assert_eq!(c1[0].titles, c2[0].titles);

        // 同 key 但 body/text 改变时必须重建，不能返回旧标题缓存
        m1.text = "[链接] 标题乙完全不同".to_string();
        m1.body = to_hex(xml_b);
        let c3 = msg_caches_cached(std::slice::from_ref(&m1), &mut store);
        assert_ne!(c1[0].titles, c3[0].titles);
        let fresh = msg_caches_for(std::slice::from_ref(&m1));
        assert_eq!(c3[0].titles, fresh[0].titles);

        // 窗口外旧键被淘汰
        let m2 = msg(99, 1_800_000_100, "text", "另一条", "wxid_b", false);
        let _ = msg_caches_cached(std::slice::from_ref(&m2), &mut store);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn tags_eq_compares_all_fields_and_len() {
        let base = QtEnhanceTagSpec {
            id: "abc_1".into(),
            row_ptr: 0x1234,
            expected_row_y: 10,
            x: 20,
            y: 30,
            w: 80,
            h: 24,
            text: "12:00:00".into(),
        };
        let same = base.clone();
        assert!(tags_eq(
            std::slice::from_ref(&base),
            std::slice::from_ref(&same)
        ));
        let mut changed = Vec::new();
        let mut v = base.clone();
        v.id = "abc_2".into();
        changed.push(v);
        let mut v = base.clone();
        v.row_ptr += 1;
        changed.push(v);
        let mut v = base.clone();
        v.expected_row_y += 1;
        changed.push(v);
        let mut v = base.clone();
        v.x += 1;
        changed.push(v);
        let mut v = base.clone();
        v.y += 1;
        changed.push(v);
        let mut v = base.clone();
        v.w += 1;
        changed.push(v);
        let mut v = base.clone();
        v.h += 1;
        changed.push(v);
        let mut v = base.clone();
        v.text.push('x');
        changed.push(v);
        for c in &changed {
            assert!(!tags_eq(
                std::slice::from_ref(&base),
                std::slice::from_ref(c)
            ));
        }
        assert!(!tags_eq(std::slice::from_ref(&base), &[]));
    }

    #[test]
    fn snapshot_parser_reads_hex_ptrs_and_rows() {
        let v = json!({
            "found": true,
            "rows": [
                {"row_ptr": "0x1E50726FBF0", "row_class": "mmui::ChatTextItemView", "y": 10, "h": 56, "w": 772, "has_bubble": true, "bubble_dx": 80, "bubble_dy": 8, "bubble_w": 100, "bubble_h": 36, "text": "abc", "divider_text": "", "recall_badge": null}
            ],
            "session_cells": [{"y": 0, "texts": ["示例好友", "00:55"]}]
        });
        let s = ChatRowsSnapshot::from_value(&v);
        assert!(s.found && s.rows.len() == 1);
        assert_eq!(s.rows[0].row_ptr, 0x1E50726FBF0);
        assert_eq!(s.session_cells[0][0], "示例好友");
    }
}
