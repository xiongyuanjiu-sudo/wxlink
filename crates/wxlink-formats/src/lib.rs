//! 可读聊天记录格式化与增量提取（HTML / Markdown / JSON / CSV）。
//!
//! 所有格式均可离线使用：
//! - **HTML**：单文件离线可交互页面（WeChat 风格气泡、全文检索、发送者/类型筛选、日期跳转、
//!   图片灯箱、引用回复卡片、音视频/文件挂载、嵌套合并转发折叠卡片、浅色/深色主题、XSS 严格转义），
//!   同时内嵌 `<script type="application/json" id="wxlink-data">` 供无损增量同步复用。
//! - **Markdown**：按日期分组，支持引用、附件相对链接与嵌套聊天记录缩进，尾部带水印注释支持增量追加。
//! - **JSON**：结构化 Schema v2，含元信息、水印与完整消息/媒体/转发细节。
//! - **CSV**：UTF-8 BOM (`\u{FEFF}`) + RFC-4180 转义，Excel 直接双击无乱码。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

mod snapshot;
pub use snapshot::{merge_snapshot, write_html_snapshot, write_json_snapshot};

pub use wxlink_message::{MediaResolution, RecordItem};

const MD_WATERMARK_PREFIX: &str = "<!-- wxlink-watermark:";
const MD_WATERMARK_SUFFIX: &str = " -->";

/// 导出单条规范化消息记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRecord {
    pub shard: String,
    pub local_id: String,
    pub sort_seq: i64,
    pub create_time: i64,
    pub time_text: String,
    pub local_type: i64,
    pub kind: String,
    pub is_self: bool,
    pub sender_id: String,
    pub sender_wxid: String,
    pub sender_display: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_text: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub detail: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<ExportRecord> for wxlink_message::MessageRow {
    /// 快照已经保存了解析结果。离线回放直接使用摘要，无需原始消息或附件。
    fn from(record: ExportRecord) -> Self {
        Self {
            db: record.shard,
            local_id: record.local_id,
            sender_id: record.sender_id,
            sender_name: record.sender_display.clone(),
            is_self: record.is_self,
            local_type: record.local_type,
            create_time: record.create_time,
            body: String::new(),
            group_sender: None,
            kind: record.kind,
            text: record.text,
            error: record.error,
            sender_display: record.sender_display,
            sender_wxid: record.sender_wxid,
            quote_text: record.quote_text,
        }
    }
}

impl ExportRecord {
    /// 用于跨次导出与跨分片合并的稳定去重键。
    pub fn dedup_key(&self) -> String {
        if !self.local_id.is_empty() && !self.shard.is_empty() {
            format!("{}:{}:{}", self.shard, self.local_id, self.sort_seq)
        } else {
            format!(
                "{}:{}:{}:{}:{}",
                self.create_time, self.sort_seq, self.kind, self.sender_wxid, self.text
            )
        }
    }
}

/// 导出元信息快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportBundleMeta {
    pub schema_version: u32,
    pub session_wxid: String,
    pub session_display: String,
    pub own_wxid: String,
    pub table_name: String,
    pub shards: Vec<String>,
    pub exported_at: String,
    pub exported_ts: i64,
    pub max_create_time: i64,
    pub max_sort_seq: i64,
    pub total_messages: usize,
    #[serde(default)]
    pub filters: serde_json::Value,
}

/// JSON 与 HTML 内嵌数据的完整数据结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportBundle {
    pub schema_version: u32,
    pub meta: ExportBundleMeta,
    pub messages: Vec<ExportRecord>,
}

/// 轻量增量水印（用于 Markdown / CSV）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IncrementalWatermark {
    pub max_create_time: i64,
    pub seen_keys: Vec<String>,
    // 旧水印只存键；保留时间后可逐条淘汰过期键，连续小批次不会丢掉前一批。
    #[serde(default)]
    pub seen_times: Vec<i64>,
}

/// 重复键沿用输入中的首条记录，再按时间、序号、本地 ID 和分库升序排列。
pub fn dedup_and_sort_records(mut records: Vec<ExportRecord>) -> Vec<ExportRecord> {
    let mut seen = HashSet::with_capacity(records.len());
    records.retain(|r| seen.insert(r.dedup_key()));
    drop(seen);
    sort_records(&mut records);
    records
}

fn sort_records(records: &mut [ExportRecord]) {
    // key 顺序与方向与原比较器逐项一致（create_time、sort_seq、local_id 解析失败归 0、shard 全升序）。
    // sort_by_cached_key 本身是稳定排序，同时把 parse 和 shard 克隆压到每条记录各一次，
    // 避免原比较器在 O(N log N) 次比较里反复 parse 同一批 local_id。
    records.sort_by_cached_key(|r| {
        (
            r.create_time,
            r.sort_seq,
            r.local_id.parse::<i64>().unwrap_or(0),
            r.shard.clone(),
        )
    });
}

/// HTML 转义，防止 XSS。
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 将对象序列化为适合放进 `<script type="application/json">` 的安全 JSON（避免 `</script>` 注入）。
pub fn safe_json_for_script(val: &impl Serialize) -> Result<String, String> {
    let mut bytes = Vec::new();
    write_script_json(&mut bytes, val).map_err(|e| format!("序列化 JSON 失败：{e}"))?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

// 在 serde 输出字符串时转义，避免对几百 MB 的完整内嵌数据连续做五次替换。
struct ScriptJson;

impl serde_json::ser::Formatter for ScriptJson {
    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> std::io::Result<()> {
        let mut start = 0;
        for (i, ch) in fragment.char_indices() {
            let escape = match ch {
                '<' => b"\\u003c",
                '>' => b"\\u003e",
                '&' => b"\\u0026",
                '\u{2028}' => b"\\u2028",
                '\u{2029}' => b"\\u2029",
                _ => continue,
            };
            writer.write_all(&fragment.as_bytes()[start..i])?;
            writer.write_all(escape)?;
            start = i + ch.len_utf8();
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }
}

fn write_script_json(out: impl Write, val: &impl Serialize) -> std::io::Result<()> {
    Ok(val.serialize(&mut serde_json::Serializer::with_formatter(out, ScriptJson))?)
}

// ==================== JSON ====================

pub fn render_json(bundle: &ExportBundle) -> Result<String, String> {
    serde_json::to_string_pretty(bundle).map_err(|e| format!("serialize json: {e}"))
}

pub fn read_json_bundle(path: &Path) -> Result<ExportBundle, String> {
    let txt = fs::read_to_string(path).map_err(|e| format!("read json {}: {e}", path.display()))?;
    serde_json::from_str::<ExportBundle>(&txt)
        .map_err(|e| format!("parse json {}: {e}", path.display()))
}

mod csv;
pub use csv::{
    append_csv_rows, append_unique_csv, csv_max_time, read_csv_watermark, write_csv_snapshot,
};

fn push_csv_cell(out: &mut String, s: &str) {
    if !s.contains([',', '"', '\n', '\r']) {
        out.push_str(s);
        return;
    }
    // 直接写引号并用 split('"') 逐段拼接双引号转义，替代 replace + format! 产生的两份临时 String。
    out.push('"');
    for (idx, part) in s.split('"').enumerate() {
        if idx > 0 {
            out.push_str("\"\"");
        }
        out.push_str(part);
    }
    out.push('"');
}

fn push_csv_row(out: &mut String, r: &ExportRecord) {
    use std::fmt::Write as _;

    let (media_path, media_status) = match &r.media {
        Some(m) => (m.rel_path.as_str(), m.status.as_str()),
        None => ("", ""),
    };
    // create_time 是整数，绝不含 CSV 特殊字符，直接格式化进缓冲，省掉 to_string 临时分配。
    push_csv_cell(out, &r.time_text);
    out.push(',');
    write!(out, "{}", r.create_time).expect("写入 String 不会失败");
    let fields = [
        r.sender_display.as_str(),
        r.sender_wxid.as_str(),
        if r.is_self { "1" } else { "0" },
        r.kind.as_str(),
        r.text.as_str(),
        r.quote_text.as_deref().unwrap_or(""),
        media_path,
        media_status,
        r.shard.as_str(),
        r.local_id.as_str(),
    ];
    for cell in fields {
        out.push(',');
        push_csv_cell(out, cell);
    }
    out.push('\n');
}

pub fn render_csv(records: &[ExportRecord]) -> String {
    let mut out = String::from(csv::HEADER);
    for r in records {
        push_csv_row(&mut out, r);
    }
    out
}

pub fn render_csv_rows_only(records: &[ExportRecord]) -> String {
    let mut out = String::new();
    for r in records {
        push_csv_row(&mut out, r);
    }
    out
}

// ==================== Markdown ====================

/// 单遍写出 Markdown 链接路径的 6 个百分号编码字符，其余切片原样拼接（中文等非 ASCII 不编码）。
///
/// 原链先替换 `%`，后续引入的 `%20`/`%23` 等百分号不会再被二次转义，且这 6 个目标字符互不出现在
/// 彼此编码结果里，因此逐字符映射与旧 6 连 replace 严格逐字节相等。
fn push_md_link_path(out: &mut String, path: &str) {
    let bytes = path.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let encoded = match bytes[i] {
            b'%' => "%25",
            b' ' => "%20",
            b'#' => "%23",
            b'?' => "%3F",
            b'(' => "%28",
            b')' => "%29",
            _ => {
                i += 1;
                continue;
            }
        };
        // 目标字节全是 ASCII，UTF-8 多字节序列内部不会出现小于 0x80 的字节，切片边界必为字符边界。
        out.push_str(&path[start..i]);
        out.push_str(encoded);
        i += 1;
        start = i;
    }
    out.push_str(&path[start..]);
}

fn format_md_record(out: &mut String, r: &ExportRecord) {
    let time_hms = r
        .time_text
        .split_once(' ')
        .map(|(_, t)| t)
        .unwrap_or(&r.time_text);
    if r.kind == "system" {
        out.push_str(&format!(
            "- *[{time_hms}] [系统] {}*\n",
            r.text.replace('\n', " ")
        ));
        return;
    }
    let sender = if r.sender_display.is_empty() {
        if r.is_self {
            "我"
        } else {
            &r.sender_wxid
        }
    } else {
        &r.sender_display
    };
    out.push_str(&format!(
        "- **[{time_hms}] {sender}**: {}\n",
        escape_md_inline(&r.text)
    ));
    if let Some(q) = &r.quote_text {
        out.push_str(&format!("  > 引用: {}\n", q.replace('\n', " ")));
    }
    if let Some(extra) = match r.kind.as_str() {
        "voice" => r.detail.get("trans"),
        "finder_feed" => r.detail.get("des").filter(|s| !r.text.contains(*s)),
        _ => None,
    } {
        let label = if r.kind == "voice" {
            "语音转写"
        } else {
            "视频号全文"
        };
        out.push_str(&format!("  > {label}: "));
        out.push_str(&escape_html(extra).replace('\r', "").replace('\n', "\n  > "));
        out.push('\n');
    }
    if let Some(m) = &r.media {
        if !m.rel_path.is_empty()
            && matches!(
                m.status.as_str(),
                "decrypted" | "copied" | "ok_copied" | "thumb_only" | "extracted_silk"
            )
        {
            if m.mime.starts_with("image/") {
                out.push_str("  ![image](");
                push_md_link_path(out, &m.rel_path);
                out.push_str(")\n");
            } else {
                let label = r
                    .detail
                    .get("file_name")
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| m.rel_path.rsplit('/').next().unwrap_or_default());
                let label = label
                    .replace('\\', "\\\\")
                    .replace('[', "\\[")
                    .replace(']', "\\]")
                    .replace(['\n', '\r'], " ");
                out.push_str("  [");
                out.push_str(&label);
                out.push_str("](");
                push_md_link_path(out, &m.rel_path);
                out.push(')');
                if m.size > 0 {
                    out.push_str(&format!(" · {} 字节", m.size));
                }
                out.push('\n');
            }
        } else if !m.status.is_empty() && m.status != "none" {
            out.push_str(&format!("  *（媒体状态: {}）*\n", m.status));
        }
    }
    if let Some(json) = r.detail.get("record_items_json") {
        if let Ok(items) = serde_json::from_str::<Vec<RecordItem>>(json) {
            append_md_record_items(out, &items, 1);
        }
    }
}

fn append_md_record_items(out: &mut String, items: &[RecordItem], depth: usize) {
    let indent = "  ".repeat(depth);
    for it in items {
        let who = if it.speaker.is_empty() {
            "成员"
        } else {
            &it.speaker
        };
        let body = match (it.title.as_str(), it.desc.as_str()) {
            ("", "") => match it.datatype.as_str() {
                "2" => "[图片]",
                "3" => "[语音]",
                "4" => "[视频]",
                "5" => "[链接]",
                "6" => "[位置]",
                "8" => "[文件]",
                "17" => "[聊天记录]",
                _ => "[未命名条目]",
            }
            .to_owned(),
            ("", desc) => desc.into(),
            (title, desc) if desc.is_empty() || title == desc => title.into(),
            (title, desc) => format!("{title} — {desc}"),
        };
        let tm = if it.time.is_empty() {
            String::new()
        } else {
            format!(" ({})", it.time)
        };
        out.push_str(&format!(
            "{indent}- **{who}**{tm}: {}",
            body.replace('\n', " ")
        ));
        if !it.fmt.is_empty() {
            out.push_str(&format!(" · {}", it.fmt));
        }
        if let Ok(bytes) = it.size.parse::<u64>() {
            out.push_str(&format!(" · {bytes} 字节"));
        }
        out.push('\n');
        if !it.items.is_empty() {
            append_md_record_items(out, &it.items, depth + 1);
        }
    }
}

fn escape_md_inline(s: &str) -> String {
    s.replace('\r', "").replace('\n', "\n  ")
}

pub fn render_markdown(bundle: &ExportBundle) -> String {
    let title = if bundle.meta.session_display.is_empty() {
        &bundle.meta.session_wxid
    } else {
        &bundle.meta.session_display
    };
    let mut out = format!(
        "# 聊天记录：{title}\n\n- **会话 ID**: `{}`\n- **导出时间**: {}\n- **消息总数**: {}\n- **数据分片**: `{}`\n\n---\n\n",
        bundle.meta.session_wxid,
        bundle.meta.exported_at,
        bundle.messages.len(),
        bundle.meta.shards.join(", ")
    );
    let mut last_date = String::new();
    for r in &bundle.messages {
        let date = r.time_text.split(' ').next().unwrap_or("");
        if !date.is_empty() && date != last_date {
            out.push_str(&format!("## {date}\n\n"));
            last_date = date.to_string();
        }
        format_md_record(&mut out, r);
    }
    let tail_wm = build_watermark_comment(IncrementalWatermark::default(), &bundle.messages);
    out.push('\n');
    out.push_str(&tail_wm);
    out.push('\n');
    out
}

fn build_watermark_comment(old: IncrementalWatermark, records: &[ExportRecord]) -> String {
    let max_create_time = records
        .iter()
        .map(|r| r.create_time)
        .fold(old.max_create_time, i64::max);
    let cutoff = max_create_time.saturating_sub(60);
    let previous = old
        .seen_keys
        .into_iter()
        .zip(
            old.seen_times
                .into_iter()
                .chain(std::iter::repeat(old.max_create_time)),
        )
        .filter(|(_, ts)| *ts >= cutoff);
    let incoming = records
        .iter()
        .filter(|r| r.create_time >= cutoff)
        .map(|r| (r.dedup_key(), r.create_time));
    let (seen_keys, seen_times) = previous.chain(incoming).unzip();
    let wm = IncrementalWatermark {
        max_create_time,
        seen_keys,
        seen_times,
    };
    let json = serde_json::to_string(&wm).unwrap_or_default();
    format!("{MD_WATERMARK_PREFIX}{json}{MD_WATERMARK_SUFFIX}")
}

fn markdown_tail(raw: &str) -> Result<(&str, IncrementalWatermark), String> {
    let Some((body, tail)) = raw.trim_end().rsplit_once(MD_WATERMARK_PREFIX) else {
        return Ok((raw.trim_end(), IncrementalWatermark::default()));
    };
    let json = tail
        .strip_suffix(MD_WATERMARK_SUFFIX)
        .ok_or("Markdown 水印后存在额外内容或水印不完整，请检查文件末尾")?;
    let wm = serde_json::from_str(json).map_err(|e| format!("Markdown 增量水印损坏：{e}"))?;
    Ok((body.trim_end(), wm))
}

pub fn read_markdown_watermark(path: &Path) -> Result<(i64, HashSet<String>), String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("读取 Markdown {} 失败：{e}", path.display()))?;
    let (_, wm) = markdown_tail(&raw)?;
    Ok((wm.max_create_time, wm.seen_keys.into_iter().collect()))
}

pub fn append_markdown(
    path: &Path,
    meta: &ExportBundleMeta,
    new_records: &[ExportRecord],
) -> Result<(), String> {
    if new_records.is_empty() {
        return Ok(());
    }
    let mut existing = fs::read_to_string(path).map_err(|e| {
        format!(
            "无法读取原 Markdown 文件 {}，已停止追加：{e}",
            path.display()
        )
    })?;
    let (body, wm) = markdown_tail(&existing)?;
    existing.truncate(body.len());
    let mut out = existing;
    out.push_str(&format!("\n\n## 增量同步 ({})\n\n", meta.exported_at));
    let mut last_date = String::new();
    for r in new_records {
        let date = r.time_text.split(' ').next().unwrap_or("");
        if !date.is_empty() && date != last_date {
            out.push_str(&format!("### {date}\n\n"));
            last_date = date.to_string();
        }
        format_md_record(&mut out, r);
    }
    out.push('\n');
    out.push_str(&build_watermark_comment(wm, new_records));
    out.push('\n');
    snapshot::replace(path, |file| file.write_all(out.as_bytes()))
}

// ==================== Standalone Interactive HTML ====================

const HTML_STYLE: &str = r#"
:root {
  --bg: #ededed;
  --panel: #f7f7f7;
  --card: #ffffff;
  --text: #181818;
  --muted: #6e737b;
  --border: #dcdcdc;
  --bubble-self: #95ec69;
  --bubble-other: #ffffff;
  --accent: #07c160;
  --quote-bg: rgba(0,0,0,0.055);
  --sys-bg: rgba(0,0,0,0.075);
}
html[data-theme="dark"] {
  --bg: #111317;
  --panel: #191c22;
  --card: #22262e;
  --text: #eceef2;
  --muted: #9aa2b1;
  --border: #313744;
  --bubble-self: #2a7e4d;
  --bubble-other: #262a33;
  --accent: #07c160;
  --quote-bg: rgba(255,255,255,0.07);
  --sys-bg: rgba(255,255,255,0.08);
}
* { box-sizing: border-box; }
body {
  margin: 0; font-family: "Segoe UI", "Microsoft YaHei", system-ui, sans-serif;
  background: var(--bg); color: var(--text); line-height: 1.5;
}
.topbar {
  position: sticky; top: 0; z-index: 20;
  background: var(--panel); border-bottom: 1px solid var(--border);
  padding: 12px 18px; display: flex; flex-wrap: wrap; gap: 10px; align-items: center;
}
.title-box { margin-right: auto; }
.title-box h1 { margin: 0; font-size: 16px; font-weight: 600; }
.title-box .meta { font-size: 12px; color: var(--muted); }
.controls { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
.controls input, .controls select, .controls button {
  background: var(--card); color: var(--text); border: 1px solid var(--border);
  border-radius: 6px; padding: 6px 10px; font-size: 13px;
}
.controls input { min-width: 210px; }
.controls button { cursor: pointer; }
.controls button:hover { border-color: var(--accent); }
.timeline { max-width: 960px; margin: 16px auto 60px; padding: 0 16px; }
.date-divider {
  text-align: center; margin: 18px 0 12px; font-size: 12px; color: var(--muted);
}
.date-divider span {
  background: var(--sys-bg); padding: 3px 12px; border-radius: 12px;
}
.msg-row { display: flex; margin: 10px 0; }
.msg-row.self { justify-content: flex-end; }
.msg-row.other { justify-content: flex-start; }
.msg-row.system { justify-content: center; }
.sys-pill {
  background: var(--sys-bg); color: var(--muted); font-size: 12px;
  padding: 4px 12px; border-radius: 12px; max-width: 80%; text-align: center;
}
.msg-col { max-width: 72%; display: flex; flex-direction: column; }
.msg-row.self .msg-col { align-items: flex-end; }
.sender-meta { font-size: 11.5px; color: var(--muted); margin: 0 4px 3px; }
.bubble {
  padding: 9px 13px; border-radius: 8px; word-break: break-word; white-space: pre-wrap;
  background: var(--bubble-other); border: 1px solid var(--border); font-size: 14px;
}
.msg-row.self .bubble {
  background: var(--bubble-self); border-color: transparent;
}
.quote-box {
  background: var(--quote-bg); border-left: 3px solid var(--accent);
  padding: 5px 8px; border-radius: 4px; margin-bottom: 6px; font-size: 12px; color: var(--muted);
}
.media-img {
  max-width: 320px; max-height: 320px; border-radius: 6px; cursor: zoom-in; display: block; margin-top: 6px;
}
.media-video { max-width: 360px; max-height: 280px; border-radius: 6px; display: block; margin-top: 6px; }
.file-card {
  display: inline-flex; align-items: center; gap: 8px; margin-top: 6px;
  padding: 7px 11px; border-radius: 6px; background: var(--quote-bg);
  text-decoration: none; color: inherit; border: 1px solid var(--border); font-size: 13px;
}
.record-card {
  margin-top: 6px; background: var(--quote-bg); border-radius: 6px; padding: 6px 10px; font-size: 12.5px;
}
.record-card summary { cursor: pointer; font-weight: 600; }
.record-list { margin: 6px 0 2px; padding-left: 16px; }
.badge {
  display: inline-block; margin-top: 5px; font-size: 11px; padding: 2px 7px;
  border-radius: 4px; background: var(--quote-bg); color: var(--muted);
}
.more-bar { text-align: center; margin: 22px 0; }
.more-bar button {
  padding: 8px 20px; border-radius: 6px; border: 1px solid var(--border);
  background: var(--card); color: var(--text); cursor: pointer;
}
.lightbox {
  position: fixed; inset: 0; background: rgba(0,0,0,0.85);
  display: none; align-items: center; justify-content: center; z-index: 100;
}
.lightbox.open { display: flex; }
.lightbox img { max-width: 92vw; max-height: 92vh; border-radius: 6px; }
"#;

const HTML_SCRIPT: &str = r#"
(function() {
  const data = JSON.parse(document.getElementById('wxlink-data').textContent);
  const all = data.messages || [];
  const timeline = document.getElementById('timeline');
  const qEl = document.getElementById('q');
  const senderEl = document.getElementById('senderFilter');
  const kindEl = document.getElementById('kindFilter');
  const dateEl = document.getElementById('dateJump');
  const countEl = document.getElementById('countInfo');
  const lightbox = document.getElementById('lightbox');
  const lightboxImg = document.getElementById('lightboxImg');
  let renderLimit = 600;

  function esc(s) {
    return String(s == null ? '' : s)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }
  function safeHref(u) {
    if (!u) return '';
    if (/^(https?:\/\/|media\/|[^:\/?#]+(\/[^:?#]+)*)$/i.test(u)) return u;
    return '';
  }

  // Fill filters
  const senders = Array.from(new Set(all.map(m => m.sender_display || (m.is_self ? '我' : m.sender_wxid)).filter(Boolean))).sort();
  senders.forEach(s => {
    const o = document.createElement('option');
    o.value = s; o.textContent = s; senderEl.appendChild(o);
  });
  const kinds = Array.from(new Set(all.map(m => m.kind).filter(Boolean))).sort();
  kinds.forEach(k => {
    const o = document.createElement('option');
    o.value = k; o.textContent = k; kindEl.appendChild(o);
  });
  const dayStart = new Map();

  const itemLabels = {2:'[图片]', 3:'[语音]', 4:'[视频]', 5:'[链接]', 6:'[位置]', 8:'[文件]', 17:'[聊天记录]'};
  function renderRecordTree(items) {
    if (!items || !items.length) return '';
    return '<ul class="record-list">' + items.map(it => {
      const who = esc(it.speaker || '成员');
      const text = it.title && it.desc && it.title !== it.desc ? it.title + ' — ' + it.desc : it.title || it.desc;
      const body = esc(text || itemLabels[it.datatype] || '[未命名条目]')
        + (it.fmt ? ' · ' + esc(it.fmt) : '') + (/^\d+$/.test(it.size) ? ' · ' + esc(it.size) + ' 字节' : '');
      const tm = it.time ? ' (' + esc(it.time) + ')' : '';
      const sub = renderRecordTree(it.items);
      return '<li><b>' + who + '</b>' + tm + ': ' + body + sub + '</li>';
    }).join('') + '</ul>';
  }

  function renderMedia(m) {
    const med = m.media;
    if (!med) return '';
    const st = med.status || '';
    // 本地路径中的 # 和 % 是文件名的一部分。
    const path = med.rel_path || '';
    const href = /^https?:\/\//i.test(path) ? safeHref(path)
      : safeHref(path.replace(/[% #?]/g, encodeURIComponent));
    if (href && (st === 'decrypted' || st === 'copied' || st === 'ok_copied' || st === 'thumb_only')) {
      if ((med.mime || '').startsWith('image/')) {
        return '<img class="media-img" loading="lazy" src="' + esc(href) + '" data-lb="' + esc(href) + '" alt="image">';
      }
      if ((med.mime || '').startsWith('video/')) {
        return '<video class="media-video" controls preload="metadata" src="' + esc(href) + '"></video>';
      }
      const name = (m.detail && m.detail.file_name) || path.split('/').pop();
      const size = med.size > 0 ? ' · ' + esc(med.size) + ' 字节' : '';
      const link = '<a class="file-card" href="' + esc(href) + '" download>📎 ' + esc(name) + size + '</a>';
      if (['audio/mpeg','audio/wav','audio/ogg','audio/mp4'].includes(med.mime)) {
        return '<audio controls preload="none" src="' + esc(href) + '"></audio>' + link;
      }
      return link;
    }
    if (href && st === 'extracted_silk') {
      return '<a class="file-card" href="' + esc(href) + '" download>🔊 语音文件 (.silk)</a>';
    }
    if (st && st !== 'none') {
      const hint = ({remote_only:'仅远程可用', not_downloaded:'附件未下载', db_voice_offline:'离线语音不可用', encrypted_v2_key_missing:'V2加密图片(缺密钥)', encrypted_v2_key_mismatch:'V2加密图片(密钥不匹配)', attachment_missing:'归档附件文件缺失', offline_preview_unavailable:'图片暂不能离线预览'})[st] || st;
      return '<div class="badge">' + esc(hint) + '</div>';
    }
    return '';
  }

  function render(refreshDates = true) {
    const q = (qEl.value || '').trim().toLowerCase();
    const sf = senderEl.value;
    const kf = kindEl.value;
    const matched = all.filter(m => {
      const who = m.sender_display || (m.is_self ? '我' : m.sender_wxid);
      if (sf && who !== sf) return false;
      if (kf && m.kind !== kf) return false;
      if (q) {
        const detail = m.detail || {};
        const hay = [m.text, m.quote_text, who, detail.trans, detail.des, detail.file_name, detail.record_items_json, detail.articles_json].join(' ').toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
    countEl.textContent = matched.length + ' / ' + all.length + ' 条';
    if (refreshDates) {
      dayStart.clear();
      dateEl.length = 1;
      matched.forEach((m,i) => {
        const day = (m.time_text || '').split(' ')[0];
        if (day && !dayStart.has(day)) {
          dayStart.set(day, i);
          dateEl.add(new Option(day, day));
        }
      });
    }
    const slice = matched.slice(0, renderLimit);
    let html = '';
    let lastDate = '';
    for (const m of slice) {
      const parts = (m.time_text || '').split(' ');
      const d = parts[0] || '';
      const t = parts[1] || '';
      if (d && d !== lastDate) {
        html += '<div class="date-divider" id="date-' + esc(d) + '"><span>' + esc(d) + '</span></div>';
        lastDate = d;
      }
      if (m.kind === 'system') {
        html += '<div class="msg-row system"><div class="sys-pill">' + esc(m.text) + ' · ' + esc(t) + '</div></div>';
        continue;
      }
      const cls = m.is_self ? 'self' : 'other';
      const who = m.sender_display || (m.is_self ? '我' : m.sender_wxid);
      let body = '';
      if (m.quote_text) {
        body += '<div class="quote-box">' + esc(m.quote_text) + '</div>';
      }
      body += '<div>' + esc(m.text) + '</div>';
      if (m.kind === 'voice' && m.detail && m.detail.trans) {
        body += '<div class="quote-box" style="white-space:pre-wrap">语音转写：' + esc(m.detail.trans) + '</div>';
      }
      if (m.kind === 'finder_feed' && m.detail && m.detail.des && !m.text.includes(m.detail.des)) {
        body += '<details class="record-card"><summary>视频号全文</summary>' + esc(m.detail.des) + '</details>';
      }
      if (m.detail && m.detail.articles_json) {
        let articles;
        try { articles = JSON.parse(m.detail.articles_json); }
        catch { articles = null; }
        if (Array.isArray(articles) && articles.length) {
          body += '<details class="record-card"><summary>展开图文 (' + articles.length + ' 篇)</summary><ol>';
          for (const item of articles) {
            if (!item || !item.title) continue;
            const url = /^https?:\/\//i.test(item.url || '') ? item.url : '';
            const title = esc(item.title);
            body += '<li>' + (url ? '<a target="_blank" rel="noopener noreferrer" href="' + esc(url) + '">' + title + '</a>' : title)
              + (item.digest ? '<div>' + esc(item.digest) + '</div>' : '') + '</li>';
          }
          body += '</ol></details>';
        }
      }
      if (m.detail && m.detail.url) {
        const u = safeHref(m.detail.url);
        if (u) body += '<a class="file-card" target="_blank" rel="noopener noreferrer" href="' + esc(u) + '">🔗 ' + esc(u) + '</a>';
      }
      if (m.detail && m.detail.record_items_json) {
        try {
          const items = JSON.parse(m.detail.record_items_json);
          if (items && items.length) {
            const label = m.kind === 'note' ? '展开笔记' : m.kind === 'collect' ? '展开收藏' : '展开合并记录';
            body += '<details class="record-card"><summary>' + label + ' (' + items.length + ' 条)</summary>' + renderRecordTree(items) + '</details>';
          }
        } catch (_) {}
      }
      body += renderMedia(m);
      html += '<div class="msg-row ' + cls + '"><div class="msg-col">'
           + '<div class="sender-meta">' + esc(who) + ' · ' + esc(t) + '</div>'
           + '<div class="bubble">' + body + '</div></div></div>';
    }
    if (matched.length > slice.length) {
      html += '<div class="more-bar"><button id="loadMoreBtn">加载更多 (已显示 ' + slice.length + ' / ' + matched.length + ')</button></div>';
    }
    timeline.innerHTML = html || '<div class="date-divider"><span>没有匹配的消息</span></div>';
    const moreBtn = document.getElementById('loadMoreBtn');
    if (moreBtn) {
      moreBtn.onclick = () => { renderLimit += 800; render(false); };
    }
  }

  timeline.addEventListener('click', (e) => {
    const img = e.target.closest('img[data-lb]');
    if (img) {
      lightboxImg.src = img.getAttribute('data-lb');
      lightbox.classList.add('open');
    }
  });
  lightbox.addEventListener('click', () => lightbox.classList.remove('open'));
  document.addEventListener('keydown', (e) => { if (e.key === 'Escape') lightbox.classList.remove('open'); });
  dateEl.addEventListener('change', () => {
    if (!dateEl.value) return;
    const start = dayStart.get(dateEl.value);
    if (start >= renderLimit) {
      renderLimit = start + 600;
      render(false);
    }
    const el = document.getElementById('date-' + dateEl.value);
    if (el) {
      el.style.scrollMarginTop = document.querySelector('.topbar').offsetHeight + 'px';
      el.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }
  });
  document.getElementById('themeBtn').addEventListener('click', () => {
    const html = document.documentElement;
    html.setAttribute('data-theme', html.getAttribute('data-theme') === 'dark' ? 'light' : 'dark');
  });
  qEl.addEventListener('input', () => { renderLimit = 600; render(); });
  senderEl.addEventListener('change', () => { renderLimit = 600; render(); });
  kindEl.addEventListener('change', () => { renderLimit = 600; render(); });
  render();
})();
"#;

pub fn render_html(bundle: &ExportBundle) -> Result<String, String> {
    let mut bytes = Vec::new();
    write_html(&mut bytes, bundle).map_err(|e| format!("生成 HTML 失败：{e}"))?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn write_html(mut writer: impl Write, bundle: &ExportBundle) -> std::io::Result<()> {
    let title = if bundle.meta.session_display.is_empty() {
        &bundle.meta.session_wxid
    } else {
        &bundle.meta.session_display
    };
    let escaped_title = escape_html(title);
    let escaped_wxid = escape_html(&bundle.meta.session_wxid);
    let escaped_exported = escape_html(&bundle.meta.exported_at);
    let escaped_shards = escape_html(&bundle.meta.shards.join(", "));
    let count = bundle.messages.len();

    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!doctype html>\n<html lang=\"zh-CN\" data-theme=\"light\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<title>聊天记录 - ");
    out.push_str(&escaped_title);
    out.push_str("</title>\n<style>");
    out.push_str(HTML_STYLE);
    out.push_str(
        "</style>\n</head>\n<body>\n<header class=\"topbar\">\n<div class=\"title-box\"><h1>",
    );
    out.push_str(&escaped_title);
    out.push_str("</h1><div class=\"meta\">会话: ");
    out.push_str(&escaped_wxid);
    out.push_str(" · 导出: ");
    out.push_str(&escaped_exported);
    out.push_str(" · 分片: ");
    out.push_str(&escaped_shards);
    out.push_str(&format!(
        " · 总计: {count} 条 <span id=\"countInfo\"></span></div></div>\n"
    ));
    out.push_str("<div class=\"controls\"><input id=\"q\" type=\"search\" placeholder=\"搜索消息、发言人、引用...\"><select id=\"senderFilter\"><option value=\"\">全部发言人</option></select><select id=\"kindFilter\"><option value=\"\">全部类型</option></select><select id=\"dateJump\"><option value=\"\">跳转日期...</option></select><button id=\"themeBtn\" type=\"button\">深浅切换</button></div>\n</header>\n<main class=\"timeline\" id=\"timeline\"></main>\n<div class=\"lightbox\" id=\"lightbox\"><img id=\"lightboxImg\" alt=\"preview\"></div>\n<script type=\"application/json\" id=\"wxlink-data\">");
    writer.write_all(out.as_bytes())?;
    write_script_json(&mut writer, bundle)?;
    write!(
        writer,
        "</script>\n<script>{HTML_SCRIPT}</script>\n</body>\n</html>\n"
    )
}

/// 从已导出的 HTML 提取内嵌 JSON 数据包，实现零额外缓存文件的无损增量再导出。
pub fn read_html_bundle(path: &Path) -> Result<ExportBundle, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("read html {}: {e}", path.display()))?;
    const MARKER: &str = "<script type=\"application/json\" id=\"wxlink-data\">";
    let start = raw
        .find(MARKER)
        .ok_or_else(|| "HTML 中不包含 wxlink-data 内嵌数据包".to_string())?;
    let rest = &raw[start + MARKER.len()..];
    let end = rest
        .find("</script>")
        .ok_or_else(|| "wxlink-data 结束标签缺失".to_string())?;
    serde_json::from_str::<ExportBundle>(&rest[..end])
        .map_err(|e| format!("parse embedded json: {e}"))
}

/// 生成按日期分段的集合用于统计/测试。
pub fn distinct_dates(records: &[ExportRecord]) -> Vec<String> {
    let set: BTreeSet<String> = records
        .iter()
        .filter_map(|r| r.time_text.split(' ').next())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn sample_bundle() -> ExportBundle {
        let mut r1 = ExportRecord {
            shard: "message_0.db".into(),
            local_id: "10".into(),
            sort_seq: 1,
            create_time: 1700000000,
            time_text: "2023-11-15 06:13:20".into(),
            local_type: 1,
            kind: "text".into(),
            is_self: false,
            sender_id: "2".into(),
            sender_wxid: "wxid_alice".into(),
            sender_display: "Alice <script>alert(1)</script>".into(),
            text: "Hello </script><img src=x onerror=alert(1)>".into(),
            quote_text: Some("Quoted <tag>".into()),
            detail: BTreeMap::new(),
            media: Some(MediaResolution {
                status: "decrypted".into(),
                rel_path: "media/img_10.jpg".into(),
                mime: "image/jpeg".into(),
                size: 100,
                source_path: String::new(),
            }),
            error: None,
        };
        r1.detail.insert(
            "record_items_json".into(),
            serde_json::to_string(&vec![RecordItem {
                datatype: "1".into(),
                data_id: "1".into(),
                speaker: "Bob".into(),
                time: "10:00".into(),
                title: String::new(),
                desc: "nested <xss>".into(),
                md5: String::new(),
                fmt: String::new(),
                size: String::new(),
                items: vec![],
            }])
            .unwrap(),
        );

        let r2 = ExportRecord {
            shard: "message_0.db".into(),
            local_id: "11".into(),
            sort_seq: 2,
            create_time: 1700000100,
            time_text: "2023-11-15 06:15:00".into(),
            local_type: 1,
            kind: "text".into(),
            is_self: true,
            sender_id: "1".into(),
            sender_wxid: "wxid_me".into(),
            sender_display: "我".into(),
            text: "含逗号, \"引号\" 与换行\n第二行".into(),
            quote_text: None,
            detail: BTreeMap::new(),
            media: None,
            error: None,
        };

        ExportBundle {
            schema_version: 2,
            meta: ExportBundleMeta {
                schema_version: 2,
                session_wxid: "wxid_alice".into(),
                session_display: "Alice <script>".into(),
                own_wxid: "wxid_me".into(),
                table_name: "Msg_deadbeef".into(),
                shards: vec!["message_0.db".into()],
                exported_at: "2026-12-09 08:00:00".into(),
                exported_ts: 1796774400,
                max_create_time: 1700000100,
                max_sort_seq: 2,
                total_messages: 2,
                filters: serde_json::json!({}),
            },
            messages: vec![r1, r2],
        }
    }

    #[test]
    fn streamed_snapshots_match_rendered_bytes_and_roundtrip_special_characters() {
        let mut bundle = sample_bundle();
        let unusual = "中文🙂</script>&>\u{2028}\u{2029}\\\"\n";
        bundle.messages[0]
            .detail
            .insert(unusual.into(), unusual.repeat(2048));
        let dir = std::env::temp_dir().join(format!("wxlink-stream-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let html = dir.join("out.html");
        let json = dir.join("out.json");
        write_html_snapshot(&html, &bundle).unwrap();
        write_json_snapshot(&json, &bundle).unwrap();
        assert_eq!(
            fs::read_to_string(&html).unwrap(),
            render_html(&bundle).unwrap()
        );
        assert_eq!(
            fs::read_to_string(&json).unwrap(),
            render_json(&bundle).unwrap()
        );
        assert_eq!(
            read_html_bundle(&html).unwrap().messages[0].detail,
            bundle.messages[0].detail
        );
        let expected = serde_json::to_string(&bundle)
            .unwrap()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        assert_eq!(safe_json_for_script(&bundle).unwrap(), expected);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_counts_distinct_additions_and_keeps_previous_metadata() {
        let old = sample_bundle();
        let first = old.messages[0].clone();
        let (_, added, skipped) =
            merge_snapshot(None, old.meta.clone(), vec![first.clone(), first.clone()]).unwrap();
        assert_eq!((added, skipped), (1, 1));
        let mut late = first.clone();
        late.create_time -= 5;
        late.shard = "other.db".into();
        let mut meta = old.meta.clone();
        meta.shards = vec![late.shard.clone()];
        meta.own_wxid.clear();
        let (merged, added, skipped) =
            merge_snapshot(Some(old), meta, vec![first, late.clone(), late]).unwrap();
        assert_eq!((merged.meta.total_messages, added, skipped), (3, 1, 2));
        assert_eq!(merged.meta.own_wxid, "wxid_me");
        assert_eq!(merged.meta.shards, ["other.db", "message_0.db"]);
        assert_eq!(merged.meta.max_sort_seq, 2);
        assert_eq!(merged.meta.max_create_time, 1700000100);
        assert_eq!(merged.messages[0].shard, "other.db");
    }

    #[test]
    fn markdown_retains_recent_legacy_keys_and_expires_them_after_a_minute() {
        let b = sample_bundle();
        let path = std::env::temp_dir().join(format!("wxlink-rolling-{}.md", std::process::id()));
        fs::write(&path,"内容\n<!-- wxlink-watermark:{\"max_create_time\":100,\"seen_keys\":[\"legacy\"]} -->\n").unwrap();
        for ts in [105, 103, 161] {
            let mut row = b.messages[0].clone();
            row.create_time = ts;
            row.local_id = ts.to_string();
            append_markdown(&path, &b.meta, &[row]).unwrap();
            let (max, seen) = read_markdown_watermark(&path).unwrap();
            assert_eq!(max, ts.max(105));
            assert_eq!(seen.contains("legacy"), ts != 161);
            assert!(seen.contains("message_0.db:105:1"));
        }
        let edited = fs::read_to_string(&path).unwrap() + "用户手写内容";
        fs::write(&path, &edited).unwrap();
        assert!(append_markdown(&path, &b.meta, &b.messages).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn markdown_read_failure_preserves_original_bytes() {
        let path = std::env::temp_dir().join(format!("invalid-{}.md", std::process::id()));
        let bundle = sample_bundle();
        fs::write(&path, [0xff, 0xfe, 0x41, 0]).unwrap();
        assert!(append_markdown(&path, &bundle.meta, &bundle.messages).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, 0x41, 0]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn duplicate_keys_keep_first_record_and_distinguish_shards() {
        let mut first = sample_bundle().messages.remove(0);
        first.shard = "a".into();
        first.local_id = "1".into();
        let mut duplicate = first.clone();
        duplicate.text = "重复项".into();
        let mut other = first.clone();
        other.shard = "b".into();
        let rows = dedup_and_sort_records(vec![other, first.clone(), duplicate]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, first.text);
        assert_eq!(rows[0].shard, "a");
        assert_eq!(rows[1].shard, "b");
    }

    #[test]
    fn html_escapes_script_injection_and_roundtrips_embedded_json() {
        let b = sample_bundle();
        let html = render_html(&b).expect("render html");
        assert!(!html.contains("alert(1)</script>"));
        assert!(!html.contains("Hello </script>"));
        assert!(html.contains("\\u003c/script\\u003e"));
        assert!(html.contains("&lt;script&gt;"));

        let tmp =
            std::env::temp_dir().join(format!("wxlink_html_test_{}.html", std::process::id()));
        fs::write(&tmp, &html).unwrap();
        let parsed = read_html_bundle(&tmp).expect("read embedded json back");
        let _ = fs::remove_file(&tmp);
        assert_eq!(parsed.messages.len(), 2);
        assert!(parsed.messages[0].text.contains("</script>"));
    }

    #[test]
    fn csv_append_preserves_old_bytes_and_separates_unterminated_last_row() {
        let dir = std::env::temp_dir().join(format!("wxlink-csv-append-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("历史.csv");
        let mut rows = sample_bundle().messages;
        rows[0].text = "🙂,\"第一行\"\n\n第二行".repeat(4096);
        rows[0].shard = "旧,\"分片\"".into();
        write_csv_snapshot(&path, &rows[..1]).unwrap();
        let original = render_csv(&rows[..1]);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let old = original
            .trim_start_matches('\u{feff}')
            .trim_end()
            .replace('\n', "\r\n");
        fs::write(&path, &old).unwrap();
        append_csv_rows(&path, &rows[1..]).unwrap();
        let expected = format!("{old}\n{}", render_csv_rows_only(&rows[1..]));
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        let (max, keys) = read_csv_watermark(&path).unwrap();
        assert_eq!(max, csv_max_time(&path).unwrap());
        assert_eq!(max, rows[1].create_time);
        assert_eq!(keys.len(), 2);
        assert!(keys.contains("旧,\"分片\":10"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn csv_scan_rejects_incomplete_records_without_printing_private_text() {
        let path =
            std::env::temp_dir().join(format!("wxlink-csv-invalid-{}.csv", std::process::id()));
        for tail in [
            "time,123,private-marker",
            "time,123,\"private-marker\n",
            "time,123,\"private-marker\"oops,,,,,,,,,",
            "time,invalid,private-marker,,,,,,,,,",
            "time,123,private-marker,,,,,,,,,,",
        ] {
            let data = format!("{}{tail}", csv::HEADER);
            fs::write(&path, &data).unwrap();
            let error = read_csv_watermark(&path).unwrap_err();
            assert!(append_unique_csv(&path, sample_bundle().messages).is_err());
            assert!(!error.contains("private-marker"));
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        fs::write(&path, "other,header\n").unwrap();
        assert!(csv_max_time(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn csv_increment_replay_after_large_history_is_idempotent() {
        let path =
            std::env::temp_dir().join(format!("wxlink-csv-replay-{}.csv", std::process::id()));
        let mut row = sample_bundle().messages.remove(0);
        let mut history = render_csv(&[]);
        for id in 0..100_000 {
            row.local_id = id.to_string();
            push_csv_row(&mut history, &row);
        }
        fs::write(&path, &history).unwrap();
        let mut next = row.clone();
        next.shard = "message_1.db".into();
        let batch = vec![row, next.clone(), next.clone()];
        assert_eq!(append_unique_csv(&path, batch.clone()).unwrap(), 1);
        assert_eq!(append_unique_csv(&path, batch).unwrap(), 0);
        push_csv_row(&mut history, &next);
        assert_eq!(fs::read_to_string(&path).unwrap(), history);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn csv_writes_utf8_bom_and_reads_watermark() {
        let b = sample_bundle();
        let csv = render_csv(&b.messages);
        assert!(csv.starts_with('\u{FEFF}'));
        assert!(csv.contains("\"含逗号, \"\"引号\"\" 与换行\n第二行\""));

        let tmp = std::env::temp_dir().join(format!("wxlink_csv_test_{}.csv", std::process::id()));
        fs::write(&tmp, &csv).unwrap();
        let (wm_ts, seen) = read_csv_watermark(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        assert_eq!(wm_ts, 1700000100);
        assert!(seen.contains("message_0.db:10"));
        assert!(seen.contains("message_0.db:11"));
    }

    #[test]
    fn markdown_and_json_roundtrip_and_watermark() {
        let b = sample_bundle();
        let md = render_markdown(&b);
        assert!(md.contains("# 聊天记录：Alice <script>"));
        assert!(md.contains("![image](media/img_10.jpg)"));
        assert!(md.contains("nested <xss>"));

        let tmp_md = std::env::temp_dir().join(format!("wxlink_md_test_{}.md", std::process::id()));
        fs::write(&tmp_md, &md).unwrap();
        let (wm_ts, seen) = read_markdown_watermark(&tmp_md).unwrap();
        assert_eq!(wm_ts, 1700000100);
        assert!(seen.contains(&b.messages[1].dedup_key()));
        let _ = fs::remove_file(&tmp_md);

        let json_str = render_json(&b).unwrap();
        let tmp_js =
            std::env::temp_dir().join(format!("wxlink_js_test_{}.json", std::process::id()));
        fs::write(&tmp_js, &json_str).unwrap();
        let loaded = read_json_bundle(&tmp_js).unwrap();
        let _ = fs::remove_file(&tmp_js);
        assert_eq!(loaded.schema_version, 2);
        assert_eq!(loaded.messages.len(), 2);
    }

    fn legacy_csv_cell(s: &str) -> String {
        if s.contains([',', '"', '\n', '\r']) {
            let escaped = s.replace('"', "\"\"");
            format!("\"{escaped}\"")
        } else {
            s.to_string()
        }
    }

    fn legacy_push_csv_row(out: &mut String, r: &ExportRecord) {
        let (media_path, media_status) = match &r.media {
            Some(m) => (m.rel_path.as_str(), m.status.as_str()),
            None => ("", ""),
        };
        let fields = [
            r.time_text.as_str(),
            &r.create_time.to_string(),
            r.sender_display.as_str(),
            r.sender_wxid.as_str(),
            if r.is_self { "1" } else { "0" },
            r.kind.as_str(),
            r.text.as_str(),
            r.quote_text.as_deref().unwrap_or(""),
            media_path,
            media_status,
            r.shard.as_str(),
            r.local_id.as_str(),
        ];
        for (idx, cell) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(&legacy_csv_cell(cell));
        }
        out.push('\n');
    }

    fn legacy_md_link_path(rel_path: &str) -> String {
        rel_path
            .replace('%', "%25")
            .replace(' ', "%20")
            .replace('#', "%23")
            .replace('?', "%3F")
            .replace('(', "%28")
            .replace(')', "%29")
    }

    struct FmtRng(u64);

    impl FmtRng {
        fn below(&mut self, bound: usize) -> usize {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            (x % bound as u64) as usize
        }
    }

    #[test]
    fn csv_direct_write_matches_legacy_cell_and_row_bytes() {
        let pool: &[&str] = &[",", "\"", "\n", "\r", "a", " ", "中", "🦀", "\"\"", ",,"];
        let mut rng = FmtRng(0x1234_5678_9ABC_DEF1);

        for _ in 0..10_000 {
            let mut s = String::new();
            for _ in 0..rng.below(30) {
                s.push_str(pool[rng.below(pool.len())]);
            }
            let mut got = String::new();
            push_csv_cell(&mut got, &s);
            assert_eq!(got, legacy_csv_cell(&s), "csv_cell 不等价: {s:?}");
        }

        let base = sample_bundle().messages.remove(0);
        let create_times = [0_i64, -1, i64::MAX, -123_456_789];
        let mut rows = Vec::with_capacity(300);
        for i in 0..300 {
            let mut r = base.clone();
            r.create_time = create_times[i % create_times.len()];
            r.time_text = pool[i % pool.len()].to_string();
            r.sender_display = format!("名字,\"{i}\"\n");
            r.text = pool[(i * 7) % pool.len()].repeat(3);
            r.quote_text = if i % 3 == 0 {
                None
            } else {
                Some("\"q\"".into())
            };
            r.shard = format!("shard,{i}.db");
            r.local_id = i.to_string();
            if i % 2 == 0 {
                r.media = Some(MediaResolution {
                    status: "ok,\"copied\"".into(),
                    rel_path: format!("media/图 {i},x.jpg"),
                    mime: "image/jpeg".into(),
                    size: i as u64,
                    source_path: String::new(),
                });
            }
            rows.push(r);
        }

        let mut expected_rows = String::new();
        let mut got_rows = String::new();
        for r in &rows {
            legacy_push_csv_row(&mut expected_rows, r);
            push_csv_row(&mut got_rows, r);
        }
        assert_eq!(
            got_rows, expected_rows,
            "CSV 行直写必须与旧 csv_cell 逐字节一致"
        );
        let mut expected_full = String::from(csv::HEADER);
        expected_full.push_str(&expected_rows);
        assert_eq!(render_csv(&rows), expected_full);
        assert_eq!(render_csv_rows_only(&rows), expected_rows);
    }

    #[test]
    fn markdown_link_path_single_pass_matches_legacy() {
        for edge in [
            "",
            "%%",
            "a  b",
            "#?()%",
            "中文 文件(1)%#?.jpg",
            "%20%25",
            "media/100% 真实(测试)?#图.png",
        ] {
            let mut got = String::new();
            push_md_link_path(&mut got, edge);
            assert_eq!(
                got,
                legacy_md_link_path(edge),
                "Markdown 路径编码不一致: {edge:?}"
            );
        }

        let tokens: &[&str] = &[
            "%", "%%", " ", "  ", "#", "?", "(", ")", "中", "文", "a", "/", ".jpg", "%20",
        ];
        let mut rng = FmtRng(0xCAFE_F00D_1234_5678);
        for _ in 0..10_000 {
            let mut input = String::new();
            for _ in 0..rng.below(30) {
                input.push_str(tokens[rng.below(tokens.len())]);
            }
            let mut got = String::new();
            push_md_link_path(&mut got, &input);
            assert_eq!(
                got,
                legacy_md_link_path(&input),
                "路径 fuzz 不一致: {input:?}"
            );
        }

        // 端到端核对 format_md_record 的图片与普通文件两个分支。
        for mime in ["image/jpeg", "application/pdf"] {
            for rel_path in ["media/%% 多  空格#?中(1).jpg", "a%20(b)%2Fc.png"] {
                for with_name in [false, true] {
                    let mut r = sample_bundle().messages.remove(0);
                    r.media = Some(MediaResolution {
                        status: "decrypted".into(),
                        rel_path: rel_path.into(),
                        mime: mime.into(),
                        size: 2048,
                        source_path: String::new(),
                    });
                    if with_name {
                        r.detail
                            .insert("file_name".into(), "报告[1](终)\n稿.pdf".into());
                    } else {
                        r.detail.remove("file_name");
                    }
                    let encoded = legacy_md_link_path(rel_path);
                    let expected_tail = if mime.starts_with("image/") {
                        format!("  ![image]({encoded})\n")
                    } else {
                        let raw_label = if with_name {
                            "报告[1](终)\n稿.pdf"
                        } else {
                            rel_path.rsplit('/').next().unwrap_or_default()
                        };
                        let label = raw_label
                            .replace('\\', "\\\\")
                            .replace('[', "\\[")
                            .replace(']', "\\]")
                            .replace(['\n', '\r'], " ");
                        format!("  [{label}]({encoded}) · 2048 字节\n")
                    };
                    let mut out = String::new();
                    format_md_record(&mut out, &r);
                    assert!(
                        out.contains(&expected_tail),
                        "媒体块文本与期望不一致:\n{out}\n期望媒体行: {expected_tail}"
                    );
                }
            }
        }
    }

    #[test]
    fn sort_records_cached_key_matches_legacy_on_5k_ties() {
        let base = sample_bundle().messages.remove(0);
        let local_pool = [
            "0",
            "1",
            "2",
            "-1",
            "007",
            "7",
            "abc",
            "",
            " 5",
            "+7",
            "10",
            "99999999999999999999",
            "-0",
            "42",
        ];
        let shards = ["a.db", "b.db", "message_0.db", "message_10.db"];
        let mut rng = FmtRng(0xABCD_EF01_2345_6789);
        let mut records = Vec::with_capacity(5_000);
        for i in 0..5_000 {
            let mut r = base.clone();
            r.create_time = rng.below(17) as i64 - 8;
            r.sort_seq = rng.below(11) as i64;
            r.local_id = local_pool[rng.below(local_pool.len())].to_string();
            r.shard = shards[rng.below(shards.len())].to_string();
            // text 放唯一序号，逐元素比对即可同时验证键顺序和完全同键时的稳定性。
            r.text = format!("unique-{i}");
            records.push(r);
        }
        // Fisher-Yates 打乱，保证输入顺序与目标顺序无关。
        for i in (1..records.len()).rev() {
            let j = rng.below(i + 1);
            records.swap(i, j);
        }

        let mut legacy = records.clone();
        legacy.sort_by(|a, b| {
            a.create_time
                .cmp(&b.create_time)
                .then_with(|| a.sort_seq.cmp(&b.sort_seq))
                .then_with(|| {
                    a.local_id
                        .parse::<i64>()
                        .unwrap_or(0)
                        .cmp(&b.local_id.parse::<i64>().unwrap_or(0))
                })
                .then_with(|| a.shard.cmp(&b.shard))
        });

        sort_records(&mut records);
        assert_eq!(records.len(), legacy.len());
        for (idx, (got, exp)) in records.iter().zip(legacy.iter()).enumerate() {
            assert_eq!(
                got.text, exp.text,
                "第 {idx} 个位置排序结果与旧比较器不一致（含同键稳定性）"
            );
        }
    }
}
