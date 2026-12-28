//! 消息解析器 —— zstd + 群前缀 + XML 自适应解析。
//!
//! ## 实测的消息形态（Weixin 4.1.15.56）
//!
//! | local_type 低 32 位 | message_content |
//! |---|---|
//! | 1（文本） | 明文 UTF-8（群消息也带 sender 前缀）|
//! | 其他 | zstd 压缩，解压后可能先带 ```sender:\n``` 前缀 |
//!
//! zstd magic = `28 B5 2F FD`。解压后是 XML，不同类型结构不同：
//!
//! ```xml
//! <msg><emoji md5="..." len="13908" width="300" height="291"/></msg>
//! <msg><img length="75859" cdnbigimgurl="..."/></msg>
//! <msg><appmsg><refermsg><content>...</content></refermsg></appmsg></msg>
//! ```
//!
//! ## 这里踩过的坑（**每一个都是实测验证过的**）
//!
//! 1. **不能按根节点 `<msg>` 分派** —— 所有消息根都是 `<msg>`，
//!    必须看**子节点**（emoji / img / appmsg）。
//! 2. **`appattach` 在所有 appmsg 里都有**（哪怕空），
//!    不能拿它当「是文件」的判据，必须判它是否真有内容。
//! 3. **剥 XML 头后要再去空白** —— 否则 `<` 判断失败。
//! 4. **群消息有 `sender:\n` 前缀** —— 见下面专门一节。
//! 5. **`local_type` 是复合值** —— 见 `crate::msgtype`。
//!
//! ## 坑 4 详解：群消息的 sender 前缀
//!
//! 实测（message_3.db，66 条非文本消息）：**42 条**的 message_content
//! 解压后是这样的：
//!
//! ```text
//! wxid_fixturepeer:
//! <?xml version="1.0"?>
//! <msg><img aeskey="..." /></msg>
//! ```
//!
//! 前两版解析器直接判断 `raw[0] != '<'` 就当成「二进制」放弃了，
//! 导致**群聊里的图片/表情/链接全部解析失败**。
//! 加上剥离前缀后，剩下 0 条非 XML —— 说明剥离是完整的。
//!
//! 前缀格式：`<wxid 或 gh_xxx 或 xxx@chatroom>:` 然后换行。
//! 也可能没有换行（实测少数情况直接跟 `<?xml`）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::msgtype::{app_sub_name, decode};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// 单条消息解压后的上限（16 MiB）。
///
/// `decode_all` 会按压缩流声明的长度无限分配内存，而输入来自外部消息内容、
/// 又跑在微信进程里 —— 一个几十 KB 的 zstd 炸弹就能把微信的内存/地址空间打满。
/// 实测正常消息（含合并转发）远小于 1 MiB，16 MiB 只拦异常输入。
pub const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

thread_local! {
    static ZSTD_DECODE_DCTX: std::cell::RefCell<zstd::zstd_safe::DCtx<'static>> =
        std::cell::RefCell::new(zstd::zstd_safe::DCtx::create());
}

mod cards;

/// 解析结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedMessage {
    /// 语义类型：text / image / emoji / quote / file / link / system / ...
    ///
    /// 应用消息用子类型名（quote / file / link / miniprogram_h5 ...），
    /// 不再是笼统的 "app"。
    pub kind: String,
    /// **给人看的一句话摘要**（通常这是唯一需要的）
    pub text: String,
    /// 结构化详情
    #[serde(default)]
    pub detail: BTreeMap<String, String>,
    /// 引用消息的原文（仅 kind=quote）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// 群消息的发送者（从 ```sender:\n``` 前缀里剥出来的 wxid）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_sender: Option<String>,
    /// 解析失败原因（**不静默返回空**）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ParsedMessage {
    fn new(kind: &str, text: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            text: text.into(),
            detail: BTreeMap::new(),
            quote: None,
            group_sender: None,
            error: None,
        }
    }

    fn with_error(mut self, e: impl Into<String>) -> Self {
        self.error = Some(e.into());
        self
    }
}

/// 微信消息类型名（只看 local_type 低 32 位）。
pub fn type_name(local_type: i64) -> String {
    let t = decode(local_type);
    t.name()
}

/// 解码小写/大写十六进制字符串为原始字节（全 crate 共用）。
pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = match pair[0] {
            b'0'..=b'9' => pair[0] - b'0',
            b'a'..=b'f' => pair[0] - b'a' + 10,
            b'A'..=b'F' => pair[0] - b'A' + 10,
            _ => return None,
        };
        let lo = match pair[1] {
            b'0'..=b'9' => pair[1] - b'0',
            b'a'..=b'f' => pair[1] - b'a' + 10,
            b'A'..=b'F' => pair[1] - b'A' + 10,
            _ => return None,
        };
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// 主入口：解析一条消息。
pub fn parse_message(local_type: i64, content: &[u8]) -> ParsedMessage {
    parse_message_with_sender(local_type, content, None)
}

/// 带已知发送者 username（来自该分库 `Name2Id`）解析消息。
///
/// # 为什么要多这一个参数（2026-12-24 真机互通群前缀问题，示例 ID 已脱敏）
///
/// 群消息内容前缀的真实格式是 `<发言者 username>:` + 正文（冒号后**没有**换行或空格）。
/// 发言者 username 不只是 `wxid_xxx`：
/// - 企业微信互通群成员是 `数字@openim`（示例：`90000000000000001@openim`）；
/// - 改过微信号的普通用户是自定义微信号，如 `demo_qq_0012`、`demo_user_wx1`。
///
/// 只靠 `looks_like_wxid` 白名单会把这些前缀整段留在正文里：文本带着 `id:` 头，
/// 图片/链接/位置等非文本消息因为正文不以 `<` 开头直接退化成几千字节的原始 XML。
///
/// 反过来若为了认自定义微信号而盲目按第一个冒号切，用户正文 `"banana: apple"`
/// 又会被切掉前半截。`Name2Id` 查出的 `known_sender` 正好就是发言者 username，
/// 先拿它做精确前缀匹配（零误切），匹配不上再走收紧过的启发式兜底。
pub fn parse_message_with_sender(
    local_type: i64,
    content: &[u8],
    known_sender: Option<&str>,
) -> ParsedMessage {
    // 文本：**可能**是明文，也**可能**是 zstd 压缩的。
    //
    // # 为什么现在要先试解压（这是个真 bug，2026-11-11 查出）
    //
    // 原来这里假设「local_type==1 => 明文」，直接把字节做 UTF-8 解码。
    // 但微信的 WCDB 会把**较长的文本**压缩后存进同一列，
    // 此时列类型是 BLOB、内容是 zstd 流。
    //
    // 不解压的后果：zstd 魔数 `28 B5 2F FD` 被 UTF-8 lossy 解码成
    // `(�/� `（两个 U+FFFD 替换字符），后面全是二进制噪音。
    // 用户看到的就是 bot 发出乱码 —— 实测三个群 1235 条文本消息里
    // 62 条是压缩存储，其中被读到的都成了乱码。
    //
    // 判据用魔数而不是「SQL 里那个列是 blob 还是 text」：
    // 上层已经把字节统一取成 hex 了（service.rs / watch.rs），
    // 到这里只有字节，没有列类型。而 zstd 魔数是唯一可靠的判据。
    //
    // # 群消息前缀
    //
    // 明文和压缩后的内容**都可能**带 `wxid_xxx:\n` 前缀，所以先解压
    // 再剥前缀（顺序不能反 —— 压缩流里找不到可读的前缀）。
    if crate::msgtype::decode(local_type).base == 1 {
        // 解压失败（损坏或超过上限）时不能退回原始压缩字节做 UTF-8 lossy ——
        // 那会把二进制噪音当正文发出去（历史上 bot 发乱码就是这个形态的变种）。
        let content = match decompress_if_zstd(content) {
            Some(v) => v,
            None => {
                return ParsedMessage::new(
                    "text",
                    format!("[文本（zstd 解压失败，{} 字节）]", content.len()),
                )
                .with_error("zstd_decompress_failed");
            }
        };
        let content = content.as_ref();

        let (raw, mut group_sender) = strip_group_prefix_impl(content, true, known_sender);
        let raw = if group_sender.is_none() {
            let (r, gs) = strip_group_prefix_impl(content, false, known_sender);
            group_sender = gs;
            r
        } else {
            raw
        };
        let s = String::from_utf8_lossy(raw).into_owned();
        let mut m = ParsedMessage::new("text", s);
        m.group_sender = group_sender;
        if m.text.starts_with("#接龙") {
            cards::mark_text_chain(&mut m);
        }
        return m;
    }

    // 非文本：zstd（可能本来就是明文）
    let raw = match decompress_if_zstd(content) {
        Some(v) => v,
        None => {
            return ParsedMessage::new(
                &type_name(local_type),
                format!(
                    "[{}（zstd 解压失败，{} 字节）]",
                    type_name(local_type),
                    content.len()
                ),
            )
            .with_error("zstd_decompress_failed");
        }
    };

    // ★ 剥掉群消息的 `sender:\n` 前缀 —— 不剥就整条解析失败
    let (raw, group_sender) = strip_group_prefix_impl(xml_start(raw.as_ref()), true, known_sender);

    if raw.first() != Some(&b'<') {
        let s = String::from_utf8_lossy(raw);
        let printable = s
            .chars()
            .all(|c| !c.is_control() || c == '\n' || c == '\r' || c == '\t');
        let mut m = if printable && !s.trim().is_empty() {
            // 纯文本：直接给内容
            ParsedMessage::new(&type_name(local_type), s.trim().to_string())
        } else {
            ParsedMessage::new(
                &type_name(local_type),
                format!("[{} {} 字节]", type_name(local_type), raw.len()),
            )
        };
        m.group_sender = group_sender;
        return m;
    }

    let xml = String::from_utf8_lossy(raw);
    let mut parsed = match parse_xml(&xml) {
        Ok(v) => dispatch(local_type, &v),
        Err(e) => ParsedMessage::new(
            &type_name(local_type),
            format!("[{} XML 解析失败]", type_name(local_type)),
        )
        .with_error(e),
    };
    if parsed.group_sender.is_none() {
        parsed.group_sender = group_sender;
    }
    parsed
}

fn xml_start(raw: &[u8]) -> &[u8] {
    let raw = raw.trim_ascii_start();
    raw.strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(raw)
        .trim_ascii_start()
}

/// 剥掉群消息的 `<sender_id>:` 前缀（微信 4.x 实测冒号后**直接跟正文**，不带换行）。
///
/// # 为什么会有这个前缀
///
/// 群聊消息存进单张消息表（按**群**分表），但发送者是群成员。
/// 微信为了不额外查表，把发送者直接写在消息内容最前面。
///
/// # 判据（精确证据优先，启发式收紧）
///
/// 1. 首选 `Name2Id` 给出的 `known_sender` 精确匹配 `<id>:`：自定义微信号
///    （`demo_qq_0012`）、企业微信 `@openim`、未知新形态 id 都能零误切剥掉。
/// 2. `known_sender` 缺失或与内容前缀不符时走启发式：非文本只认「id 字符 + `:` +
///    `<XML>`」；文本只认 `looks_like_wxid`（含 `@openim`）或收紧的微信号 alias 形态。
fn strip_group_prefix_impl<'a>(
    raw: &'a [u8],
    require_xml: bool,
    known_sender: Option<&str>,
) -> (&'a [u8], Option<String>) {
    // 1) Name2Id 已知发送者精确匹配（最强证据）。
    if let Some(sender) = known_sender.map(str::trim).filter(|s| !s.is_empty()) {
        let sb = sender.as_bytes();
        if raw.len() > sb.len() && raw.starts_with(sb) && raw[sb.len()] == b':' {
            let after_colon = &raw[sb.len() + 1..];
            if require_xml {
                let body = xml_start(after_colon);
                if body.starts_with(b"<") {
                    return (body, Some(sender.to_string()));
                }
            } else {
                // 前缀本身不加分隔空格；只兼容极个别 `:\r\n` / `:\n` 变体，
                // 不吞正文自带的空格（例如 `id:  大家上午好` 正文就是两个空格开头）。
                let body = if let Some(rest) = after_colon.strip_prefix(b"\r\n") {
                    rest
                } else if let Some(rest) = after_colon.strip_prefix(b"\n") {
                    rest
                } else {
                    after_colon
                };
                return (body, Some(sender.to_string()));
            }
        }
    }

    // 2) 启发式兜底。
    let probe_len = raw.len().min(160);
    let probe = &raw[..probe_len];

    let Some(colon) = probe.iter().position(|b| *b == b':') else {
        return (raw, None);
    };
    if colon == 0 || colon > 96 {
        return (raw, None);
    }

    let id_bytes = &probe[..colon];
    let id_ok = id_bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'@' || *b == b'.');
    if !id_ok {
        return (raw, None);
    }
    let id = String::from_utf8_lossy(id_bytes).into_owned();

    if require_xml {
        // 非文本正文本来就是 XML：冒号前是合法 id 字符、冒号后紧跟 `<` 就不会是正文里的冒号，
        // 因此无需再卡 `looks_like_wxid`（自定义微信号发的图片/引用也走这里）。
        let body = xml_start(&raw[colon + 1..]);
        return if body.starts_with(b"<") {
            (body, Some(id))
        } else {
            (raw, None)
        };
    }

    if crate::looks_like_wxid(&id) {
        return strip_after_colon_loose(raw, colon, id);
    }

    // 自定义微信号 alias 兜底（仅当 known_sender 未知/未匹配时到达这里）：
    // 微信个人微信号以字母开头、6~32 位字母数字/下划线/减号；
    // 冒号后不能紧跟空格/制表符（避免误切 `"Title: xxx"`），允许换行或直接跟正文。
    //
    // 但当 known_sender 已明确给出某位成员 id（非群 id）而正文不以它开头时，
    // 说明这条正文没有该前缀（例如对方在正文里手打 `banana:你好`），不再用
    // alias 猜测去切正文、更不能把发言者认错成前缀里的单词。
    let alias_allowed = known_sender
        .map(str::trim)
        .map(|s| s.is_empty() || s.ends_with("@chatroom"))
        .unwrap_or(true);
    let looks_alias = (6..=32).contains(&id.len())
        && alias_allowed
        && id_bytes[0].is_ascii_alphabetic()
        && id_bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
    if looks_alias {
        let after = &raw[colon + 1..];
        if let Some(rest) = after.strip_prefix(b"\r\n") {
            return (rest, Some(id));
        }
        if let Some(rest) = after.strip_prefix(b"\n") {
            return (rest, Some(id));
        }
        if after.first().is_some_and(|b| !b.is_ascii_whitespace()) {
            return (after, Some(id));
        }
    }

    (raw, None)
}

fn strip_after_colon_loose(raw: &[u8], colon: usize, id: String) -> (&[u8], Option<String>) {
    let mut i = colon + 1;
    if i < raw.len() {
        // 兼容历史 `:\r\n` / `:\n` / `: ` / `:\t` 样本
        if raw[i] == b'\r' && raw.get(i + 1) == Some(&b'\n') {
            i += 2;
        } else if matches!(raw[i], b'\n' | b' ' | b'\t') {
            i += 1;
        }
    }

    (&raw[i..], Some(id))
}

fn decompress_if_zstd(data: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
    if !data.starts_with(&ZSTD_MAGIC) {
        return Some(std::borrow::Cow::Borrowed(data));
    }
    // 初始容量只按压缩输入字节数保守估算（256B~64KiB），不信帧头声明以免伪造头骗大分配；
    // 16 MiB 硬上限仍由下方循环逐次拦截。
    let initial_cap = data.len().saturating_mul(2).clamp(256, 64 * 1024);
    ZSTD_DECODE_DCTX.with(|cell| match cell.try_borrow_mut() {
        Ok(mut dctx) => {
            // with_context 内部先 reset(SessionOnly) 清掉上一帧失败留下的 Poison 标记；
            // data: &[u8] 自身实现 BufRead，不再套 131KB 的 BufReader。本上下文绝不设字典或改参数。
            let decoder = zstd::stream::read::Decoder::with_context(data, &mut dctx);
            read_zstd_bounded(decoder, initial_cap).map(std::borrow::Cow::Owned)
        }
        // 同线程重入导致借用冲突时退回一次性上下文，绝不 panic。
        Err(_) => {
            let decoder = zstd::stream::read::Decoder::new(data).ok()?;
            read_zstd_bounded(decoder, initial_cap).map(std::borrow::Cow::Owned)
        }
    })
}

fn read_zstd_bounded<R: std::io::Read>(mut reader: R, initial_cap: usize) -> Option<Vec<u8>> {
    // 流式读出而不是 decode_all：一旦超过上限立刻停止，绝不先分配完再判断。
    // 注意多读 1 字节用来区分「恰好等于上限」和「超过上限」——
    // 恰好等于上限是合法输入，不能误判为炸弹。
    let mut out = Vec::with_capacity(initial_cap);
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if out.len() + n > MAX_DECOMPRESSED_BYTES {
            return None;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn parse_xml(xml: &str) -> std::result::Result<crate::xml::Node, String> {
    crate::xml::parse(xml)
}

/// 按**子节点**分派。
///
/// 注意：不能按根节点 `<msg>` 分派 —— 所有消息根都是 msg，必须看子节点。
///
/// 应用消息（base=49）用**子类型**再分派一次，
/// 因为 quote / file / link / miniprogram 的 XML 结构完全不同。
fn dispatch(local_type: i64, root: &crate::xml::Node) -> ParsedMessage {
    let mt = decode(local_type);

    // 应用消息优先按子类型分派（更准确）
    if mt.is_app() {
        return parse_appmsg(local_type, root);
    }
    if mt.base == 37 && root.name == "msg" {
        return cards::friend_request(root);
    }

    // 名片：根节点是 <msg>，信息全在属性上（不在子节点）
    //
    // sns_video（base=66）结构完全一样 —— 都是「根节点带一大堆属性、
    // 没有有意义的子节点」。实测那条 872 字节的消息就是这样。
    if mt.base == 42 || mt.base == 66 {
        return parse_card(root);
    }

    // 系统消息：根节点是 `<sysmsg>`，不是 `<msg>`
    if root.name == "sysmsg" || root.child("sysmsg").is_some() {
        return parse_sysmsg(root);
    }

    // 离线导出可能只保存消息节点，省略外层 <msg>。
    for c in std::iter::once(root).chain(&root.children) {
        let r = match c.name.as_str() {
            "emoji" => Some(parse_emoji(c)),
            "img" => Some(parse_image(c)),
            "voicemsg" => Some(parse_voice(c)),
            "videomsg" => Some(parse_video(c)),
            "location" => Some(parse_location(c)),
            "voipmsg" => Some(parse_voip(root)),
            "pushmail" => Some(parse_pushmail(root)),
            "mmreader" => cards::articles(c),
            "appmsg" => Some(parse_appmsg(local_type, root)),
            _ => None,
        };
        if let Some(v) = r {
            return v;
        }
    }

    // 未识别的结构只展示可读字段，避免把编号和内部字段拼成正文。
    unknown_xml(local_type, root, "unknown_structure")
}

fn unknown_xml(local_type: i64, root: &crate::xml::Node, error: &str) -> ParsedMessage {
    let label = ["title", "des", "description", "content"]
        .into_iter()
        .filter_map(|key| find_deep(root, key))
        .map(|node| node.text.trim())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| root.text.trim());
    let mut text = format!("[未识别消息 {local_type}]");
    if !label.is_empty() {
        text.push(' ');
        text.extend(label.chars().take(80));
    }
    let mut m = ParsedMessage::new(&type_name(local_type), text);
    m.detail.insert("root".into(), root.name.clone());
    m.detail
        .insert("children".into(), root.child_names().join(","));
    m.with_error(error)
}

fn human_size(n: u64) -> String {
    if n == 0 {
        return String::new();
    }
    const K: f64 = 1024.0;
    let v = n as f64;
    if v < K {
        format!("{n}B")
    } else if v < K * K {
        format!("{:.1}KB", v / K)
    } else if v < K * K * K {
        format!("{:.1}MB", v / (K * K))
    } else {
        format!("{:.1}GB", v / (K * K * K))
    }
}

fn attr_u64(node: &crate::xml::Node, key: &str) -> u64 {
    node.attr_ref(key)
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
fn parse_u64(s: &str) -> u64 {
    s.trim().parse::<u64>().unwrap_or(0)
}

fn parse_emoji(e: &crate::xml::Node) -> ParsedMessage {
    let size = human_size(attr_u64(e, "len"));
    let mut m = ParsedMessage::new(
        "emoji",
        if size.is_empty() {
            "[动画表情]".to_string()
        } else {
            format!("[动画表情 {size}]")
        },
    );
    for k in ["md5", "len", "width", "height", "fromusername"] {
        if let Some(v) = e.attr_ref(k).filter(|s| !s.is_empty()) {
            m.detail.insert(k.to_string(), v.to_string());
        }
    }
    m
}

fn parse_image(img: &crate::xml::Node) -> ParsedMessage {
    let size = human_size(attr_u64(img, "length"));
    let mut m = ParsedMessage::new(
        "image",
        if size.is_empty() {
            "[图片]".to_string()
        } else {
            format!("[图片 {size}]")
        },
    );
    for k in ["md5", "length", "hdlength", "cdnbigimgurl", "aeskey"] {
        if let Some(v) = img.attr_ref(k).filter(|s| !s.is_empty()) {
            m.detail.insert(k.to_string(), v.to_string());
        }
    }
    m
}

fn parse_voice(v: &crate::xml::Node) -> ParsedMessage {
    let ms = attr_u64(v, "voicelength");
    let secs = if ms > 0 {
        format!("{}\"", ms / 1000)
    } else {
        String::new()
    };
    let mut m = ParsedMessage::new(
        "voice",
        if secs.is_empty() {
            "[语音]".to_string()
        } else {
            format!("[语音 {secs}]")
        },
    );
    // 转写可能含英文、空格和换行，保留完整句子。
    let trans = child_or_attr_ref(v, "voicetrans");
    if !trans.is_empty() {
        m.detail.insert("trans".into(), trans.to_string());
    }
    for k in ["voiceformat", "aeskey", "bufid"] {
        if let Some(a) = v.attr_ref(k).filter(|s| !s.is_empty()) {
            m.detail.insert(k.to_string(), a.to_string());
        }
    }
    m
}

fn parse_video(v: &crate::xml::Node) -> ParsedMessage {
    let secs_n = attr_u64(v, "playlength");
    let secs = if secs_n > 0 {
        format!("{secs_n}\"")
    } else {
        String::new()
    };
    let mut m = ParsedMessage::new(
        "video",
        if secs.is_empty() {
            "[视频]".to_string()
        } else {
            format!("[视频 {secs}]")
        },
    );
    for k in ["playlength", "length", "md5", "aeskey"] {
        if let Some(a) = v.attr_ref(k).filter(|s| !s.is_empty()) {
            m.detail.insert(k.to_string(), a.to_string());
        }
    }
    m
}

fn parse_location(loc: &crate::xml::Node) -> ParsedMessage {
    let label = {
        let a = loc.attr("label");
        if a.is_empty() {
            loc.attr("poiname")
        } else {
            a
        }
    };
    let mut m = ParsedMessage::new(
        "location",
        if label.is_empty() {
            "[位置]".to_string()
        } else {
            format!("[位置 {label}]")
        },
    );
    for k in ["x", "y", "scale", "poiname", "label"] {
        let a = loc.attr(k);
        if !a.is_empty() {
            m.detail.insert(k.to_string(), a);
        }
    }
    m
}

/// appmsg —— 应用消息：链接 / 文件 / 小程序 / **引用** / 转账 / 拍一拍 等。
///
/// # 分派顺序（踩过的坑，不能改）
///
/// 1. **先按 local_type 的子类型分派**（高 32 位）——
///    这是最可靠的信号，实测 100% 对得上 XML 里的 `<type>`。
/// 2. 子类型缺失时才回退到 XML 结构判断。
///
/// 老代码只看 XML 结构，用 `appattach` 判断是不是文件 —— 但
/// `appattach` 在**所有** appmsg 里都存在（哪怕空的），
/// 导致引用消息被误判成文件。
fn parse_appmsg(local_type: i64, root: &crate::xml::Node) -> ParsedMessage {
    let app = match (root.name == "appmsg")
        .then_some(root)
        .or_else(|| root.child("appmsg"))
        .or_else(|| root.child("msg").and_then(|m| m.child("appmsg")))
    {
        Some(a) => a,
        None => {
            let reader = if root.name == "mmreader" {
                Some(root)
            } else {
                root.child("mmreader")
            };
            if let Some(msg) = reader.and_then(cards::articles) {
                return msg;
            }
            return unknown_xml(local_type, root, "appmsg_missing");
        }
    };

    let mt = decode(local_type);
    // 优先用 local_type 的子类型；没有就用 XML 里的 type
    let sub: i64 = if mt.sub != 0 {
        mt.sub
    } else {
        app.child_trimmed("type").parse().unwrap_or(0)
    };

    // 引用消息：无论子类型如何，refermsg 存在就是引用
    if let Some(refer) = app.child("refermsg") {
        return build_quote(app, refer, sub);
    }

    if let Some(mut msg) = cards::structured_card(app, root) {
        if sub != 0 {
            msg.detail.insert("sub_type".into(), sub.to_string());
        }
        return msg;
    }

    match cards::effective_subtype(app, sub) {
        3 => build_music(app),
        4 => build_link(app, "video_link", "[视频链接]"),
        5 => build_link(app, "link", "[链接]"),
        6 => build_file(app),
        16 | 19 => build_record(app, root, sub),
        20 | 24 if app.child("recorditem").is_some() => build_record(app, root, sub),
        17 => build_redpacket(app, sub),
        124 => cards::transfer(app, sub),
        62 => build_pat(app, root),
        51 => build_finder_feed(app),
        57 => build_quote_placeholder(app),
        _ => cards::app_card(app, root, sub),
    }
}

fn child_or_attr_ref<'a>(node: &'a crate::xml::Node, name: &str) -> &'a str {
    let t = node.child_trimmed(name);
    if t.is_empty() {
        node.attr_ref(name).unwrap_or("")
    } else {
        t
    }
}

#[cfg(test)]
fn child_or_attr(node: &crate::xml::Node, name: &str) -> String {
    let t = node.child_text(name);
    if t.is_empty() {
        node.attr(name)
    } else {
        t
    }
}

fn build_quote(app: &crate::xml::Node, refer: &crate::xml::Node, sub: i64) -> ParsedMessage {
    let refer_type = refer.child_text("type");
    let q_content = cards::quote_summary(&refer_type, refer);
    let q_name = refer.child_text("displayname");
    let title = app.child_text("title");
    let label = if title.is_empty() {
        q_content.chars().take(40).collect::<String>()
    } else {
        title
    };

    let text = if q_name.is_empty() {
        format!("[引用] {label}")
    } else {
        format!("[引用 {q_name}] {label}")
    };

    let mut m = ParsedMessage::new("quote", text.trim().to_string());
    m.quote = Some(if q_name.is_empty() {
        q_content
    } else {
        format!("{q_name}: {q_content}")
    });
    let q_user = {
        let u = refer.child_text("chatusr");
        if u.is_empty() {
            refer.child_text("fromusr")
        } else {
            u
        }
    };
    m.detail.insert("refer_from".into(), q_name);
    if !q_user.is_empty() {
        m.detail.insert("refer_user".into(), q_user);
    }
    m.detail.insert("refer_type".into(), refer_type);
    m.detail.insert("sub_type".into(), sub.to_string());
    let ct = refer.child_text("createtime");
    if !ct.is_empty() {
        m.detail.insert("refer_time".into(), ct);
    }
    m
}

fn build_quote_placeholder(app: &crate::xml::Node) -> ParsedMessage {
    let title = app.child_text("title");
    let mut m = ParsedMessage::new(
        "quote",
        if title.is_empty() {
            "[引用]".to_string()
        } else {
            format!("[引用] {title}")
        },
    );
    m.detail.insert("sub_type".into(), "57".into());
    m
}

fn build_file(app: &crate::xml::Node) -> ParsedMessage {
    let att = app.child("appattach");
    let name = att
        .map(|a| child_or_attr_ref(a, "filename"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| app.child_trimmed("title"));
    let mut m = ParsedMessage::new("file", "[文件]");
    if !name.is_empty() {
        m.text.push(' ');
        m.text.push_str(name);
    }
    let mut ext = att.map(|a| child_or_attr_ref(a, "fileext")).unwrap_or("");
    if ext.is_empty() {
        if let Some(suffix) = std::path::Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
        {
            if suffix.chars().all(char::is_alphanumeric) {
                ext = suffix;
            }
        }
    }
    if !ext.is_empty() {
        m.detail.insert("file_ext".into(), ext.to_string());
    }
    m.detail.insert("file_name".into(), name.to_string());
    if let Some(a) = att {
        if let Ok(bytes) = child_or_attr_ref(a, "totallen").trim().parse::<u64>() {
            m.detail.insert("file_size_bytes".into(), bytes.to_string());
            if bytes > 0 {
                let size = human_size(bytes);
                m.text.push(' ');
                m.text.push_str(&size);
                m.detail.insert("file_size".into(), size);
            }
        }
        let md5 = child_or_attr_ref(a, "md5");
        if !md5.is_empty() {
            m.detail.insert("file_md5".into(), md5.to_string());
        }
    }
    m
}

fn build_link(app: &crate::xml::Node, kind: &str, prefix: &str) -> ParsedMessage {
    let title = app.child_trimmed("title");
    let des = app.child_trimmed("des");
    let url = app.child_trimmed("url");
    let label = if title.is_empty() { des } else { title };
    let mut m = ParsedMessage::new(
        kind,
        if label.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix} {label}")
        },
    );
    if !url.is_empty() {
        m.detail.insert("url".into(), url.to_string());
    }
    if !des.is_empty() {
        m.detail
            .insert("des".into(), des.chars().take(200).collect());
    }
    m
}

fn build_music(app: &crate::xml::Node) -> ParsedMessage {
    let title = app.child_text("title");
    let des = app.child_text("des");
    let url = app.child_text("url");
    let mut m = ParsedMessage::new("music", cards::summary("[音乐]", &title, &des));
    if !title.is_empty() {
        m.detail.insert("title".into(), title);
    }
    if !des.is_empty() {
        m.detail.insert("des".into(), des);
    }
    if !url.is_empty() {
        m.detail.insert("url".into(), url);
    }
    m
}

fn record_items(node: &crate::xml::Node, depth: usize) -> Vec<RecordItem> {
    match node
        .child("recordinfo")
        .or_else(|| node.child("favitem"))
        .or_else(|| node.child("datalist"))
    {
        Some(inner) => collect_record_items(inner, depth),
        None => parse_record_items(&node.text, depth),
    }
}

fn build_record(app: &crate::xml::Node, root: &crate::xml::Node, sub: i64) -> ParsedMessage {
    let title = app.child_text("title");
    let des = app.child_text("des");
    let record = if sub == 16 {
        app.child("favitem").or_else(|| app.child("recorditem"))
    } else {
        app.child("recorditem")
    };
    let items = record.map(|r| record_items(r, 0)).unwrap_or_default();
    // 兜底：若 XML 片段不完整未能 DOM 解析，仍保留 <dataitem 出现次数计数
    let count = if !items.is_empty() {
        items.len()
    } else {
        record.map_or(0, |r| r.text.matches("<dataitem").count())
    };
    // 24 也用于商品。只有读到了结构化条目，才按笔记展示。
    if sub != 19 && items.is_empty() {
        return cards::app_card(app, root, sub);
    }
    let mut m = match sub {
        16 => ParsedMessage::new("collect", "[收藏]"),
        19 => ParsedMessage::new("chat_record", "[聊天记录]"),
        _ => ParsedMessage::new("note", "[笔记]"),
    };
    m.detail.insert("sub_type".into(), sub.to_string());
    if !title.is_empty() {
        m.text.push(' ');
        m.text.push_str(&title);
        m.detail.insert("title".into(), title);
    }
    if !des.is_empty() {
        m.detail
            .insert("des".into(), des.chars().take(300).collect());
    }
    if count > 0 {
        m.text.push_str(&format!(" ({count} 条)"));
        m.detail.insert("item_count".into(), count.to_string());
    }
    if !items.is_empty() {
        if let Ok(json) = serde_json::to_string(&items) {
            m.detail.insert("record_items_json".into(), json);
        }
    }
    m
}

pub use crate::RecordItem;

const MAX_RECORD_NEST_DEPTH: usize = 4;

fn parse_record_items(raw: &str, depth: usize) -> Vec<RecordItem> {
    if depth >= MAX_RECORD_NEST_DEPTH || raw.trim().is_empty() {
        return Vec::new();
    }
    let normalized = normalize_embedded_xml(raw);
    let Ok(root) = crate::xml::parse(&normalized) else {
        return Vec::new();
    };
    collect_record_items(&root, depth)
}

fn normalize_embedded_xml(raw: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = raw.trim();
    // 保留原判定门槛：非裸 XML 且含 `&lt;` 才按整体转义的嵌入 XML 解码；
    // 普通正文里零星出现的 `&amp;`/`&gt;` 原样保留，避免误改正文。
    if trimmed.starts_with('<') || !trimmed.contains("&lt;") {
        return trimmed.into();
    }
    // 门槛已保证含 `&lt;`，且 6 个实体与顺序与 xml 模块完全一致，单遍直写省去 6 连 replace 的约 7 次分配。
    crate::xml::unescape_cow(trimmed)
}

fn collect_record_items(node: &crate::xml::Node, depth: usize) -> Vec<RecordItem> {
    // 这里也会递归：嵌套路径有一条直接调 collect_record_items（见下面 recordinfo 分支），
    // 不能只在 parse_record_items 入口判深度，否则那条路径会一直钻下去。
    if depth >= MAX_RECORD_NEST_DEPTH {
        return Vec::new();
    }
    let list_node = if node.name == "datalist" {
        Some(node)
    } else {
        node.child("datalist")
    };
    let Some(datalist) = list_node else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in datalist.children.iter().filter(|c| c.name == "dataitem") {
        let mut rec = RecordItem {
            datatype: child_or_attr_ref(item, "datatype").to_string(),
            data_id: child_or_attr_ref(item, "dataid").to_string(),
            speaker: item.child_text("sourcename"),
            time: item.child_text("sourcetime"),
            title: item.child_text("datatitle"),
            desc: item.child_text("datadesc"),
            md5: item.child_text("fullmd5"),
            fmt: item.child_text("datafmt"),
            size: item.child_text("datasize"),
            items: Vec::new(),
        };
        if let Some(nested) = item.child("recordxml") {
            rec.items = record_items(nested, depth + 1);
        }
        out.push(rec);
    }
    out
}

fn build_redpacket(app: &crate::xml::Node, sub: i64) -> ParsedMessage {
    let mut m = ParsedMessage::new("redpacket", "[微信红包]");
    m.detail.insert("sub_type".into(), sub.to_string());
    let mut title = app.child_text("title");
    if let Some(wc) = app.child("wcpayinfo") {
        for (tag, key) in [
            ("receivertitle", "recv_title"),
            ("sendertitle", "send_title"),
        ] {
            let value = wc.child_text(tag);
            if !value.is_empty() {
                if title.is_empty() {
                    title.clone_from(&value);
                }
                m.detail.insert(key.into(), value);
            }
        }
    }
    if !title.is_empty() {
        m.text = format!("[微信红包] {title}");
    }
    m
}

/// 拍一拍：XML 里是 `<pat>` 的变体，也可能只有模板文本。
fn build_pat(app: &crate::xml::Node, root: &crate::xml::Node) -> ParsedMessage {
    let title = app.child_text("title");
    // 拍一拍的模板在 <template> 里
    let tmpl = app.child_text("template");
    let label = if !title.is_empty() { title } else { tmpl };
    let mut m = ParsedMessage::new(
        "pat",
        if label.is_empty() {
            // 有些拍一拍没有任何可读字段，从全文里找
            let all = root.all_text();
            let s: String = all.trim().chars().take(40).collect();
            if s.is_empty() {
                "[拍一拍]".to_string()
            } else {
                format!("[拍一拍] {s}")
            }
        } else {
            format!("[拍一拍] {label}")
        },
    );
    m.detail.insert("sub_type".into(), "62".into());
    m
}

fn build_finder_feed(app: &crate::xml::Node) -> ParsedMessage {
    let feed = app.child("finderFeed");
    let nick = feed.map(|f| f.child_text("nickname")).unwrap_or_default();
    let desc = feed
        .map(|f| f.child_text("desc"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| app.child_text("title"));
    let preview: String = desc.chars().take(60).collect();
    let mut m = ParsedMessage::new("finder_feed", cards::summary("[视频号]", &nick, &preview));
    if !nick.is_empty() {
        m.detail.insert("nickname".into(), nick);
    }
    if !desc.is_empty() {
        m.detail.insert("des".into(), desc);
    }
    if let Some(f) = feed {
        let mc = f.child_text("mediaCount");
        if !mc.is_empty() {
            m.detail.insert("media_count".into(), mc);
        }
    }
    m
}

/// 应用消息的中文显示前缀。
///
/// 展示前缀与程序使用的 kind 分开，避免直接显示 miniprogram_h5 等内部名称。
fn app_display(sub: i64) -> &'static str {
    match sub {
        3 => "[音乐]",
        4 => "[视频链接]",
        5 => "[链接]",
        6 => "[文件]",
        10 | 14 | 24 | 27 => "[商品]",
        16 => "[收藏]",
        17 | 44 | 46 => "[微信红包]",
        19 => "[聊天记录]",
        20 => "[笔记]",
        21 | 33 | 36 | 2000 | 2001 => "[小程序]",
        40 | 51 => "[视频号]",
        53 => "[小程序通知]",
        57 => "[引用]",
        62 => "[拍一拍]",
        63 => "[直播]",
        87 => "[群邀请]",
        92 => "[表情包]",
        124 => "[转账]",
        _ => "[应用]",
    }
}

/// 系统消息 —— 撤回 / 入群 / 群公告 / 拍一拍提示 等。
///
/// # 结构
///
/// 根节点直接是 `<sysmsg type="...">`，不是 `<msg>`。
/// 之前的 dispatch 按子节点找 emoji/img/appmsg，全找不到，
/// 于是掉进「未知结构」分支 —— 实测 6 条撤回消息全部解析失败。
///
/// 两类结构：
///
/// ```xml
/// <!-- 简单型：文本直接给 -->
/// <sysmsg type="revokemsg"><revokemsg><content>"某人" 撤回了一条消息</content></revokemsg></sysmsg>
///
/// <!-- 模板型：文本由 template + 参数拼出来 -->
/// <sysmsg type="sysmsgtemplate"><sysmsgtemplate>
///   <content_template type="tmpl_type_profile">
///     <plain></plain>
///     <template><![CDATA["$username$"邀请"$names$"加入了群聊]]></template>
///     <link_list><link name="username"><memberlist><member>
///       <username><![CDATA[wxid_xxx]]></username>
///       <nickname><![CDATA[张三]]></nickname>
///     </member></memberlist></link></link_list>
///   </content_template>
/// </sysmsgtemplate></sysmsg>
/// ```
///
/// 模板型要**用参数替换占位符**才能得到人话。参数从 `<link_list>` 里取：
/// 每个 `<link name="xxx">` 对应模板里的 $xxx$，
/// 值取 member 的 nickname 或 username。
fn parse_sysmsg(root: &crate::xml::Node) -> ParsedMessage {
    let sys = root.child("sysmsg").unwrap_or(root);
    let sys_type = sys.attr("type");

    // 撤回通知的其他字段常为消息编号，不混入可读提示，但保留到 detail 供撤回留档精确反查。
    if sys_type == "revokemsg" {
        let revoke = sys.child("revokemsg").unwrap_or(sys);
        for field in ["replacemsg", "content"] {
            let value = revoke.child_text(field);
            if !value.is_empty() {
                let mut msg = sys_with_text(&sys_type, &value);
                for id_field in ["newmsgid", "oldmsgid", "revoketime"] {
                    let v = revoke.child_text(id_field);
                    if !v.trim().is_empty() {
                        msg.detail.insert(id_field.into(), v.trim().to_string());
                    }
                }
                return msg;
            }
        }
    }
    if matches!(sys_type.as_str(), "roomannouncement" | "announcement") {
        let holder = sys.child(&sys_type).unwrap_or(sys);
        if let Some(mut msg) = cards::announcement(holder) {
            msg.detail.insert("sys_type".into(), sys_type);
            return msg;
        }
    }

    // 1) 简单型：找 <content> 直接给文本
    //    注意 revokemsg 的 content 挂在 sysmsg 的**子节点**下
    for holder in [sys, root] {
        for child in &holder.children {
            if let Some(c) = child.child("content") {
                let t = c.text.trim();
                if !t.is_empty() {
                    return sys_with_text(&sys_type, t);
                }
            }
        }
    }

    // 2) 模板型：替换占位符
    if let Some(ct) = find_deep(sys, "content_template") {
        // plain 是微信预拼好的版本，优先用
        if let Some(plain) = ct.child("plain") {
            let t = plain.text.trim();
            if !t.is_empty() {
                return sys_with_text(&sys_type, t);
            }
        }
        if let Some(tmpl) = ct.child("template") {
            let raw = tmpl.text.trim();
            if !raw.is_empty() {
                let filled = fill_template(raw, ct);
                return sys_with_text(&sys_type, &filled);
            }
        }
    }

    // 2b) 非模板的 sysmsg：直接找任意 <content>
    if let Some(c) = find_deep(sys, "content") {
        let t = c.text.trim();
        if !t.is_empty() {
            return sys_with_text(&sys_type, t);
        }
    }

    // 3) 兜底：全文
    let all = sys.all_text();
    let all = all.trim();
    let short: String = all.chars().take(100).collect();
    let kind = sys_kind(&sys_type);
    let mut m = ParsedMessage::new(
        &kind,
        if short.is_empty() {
            "（无文本内容）".to_string()
        } else {
            short
        },
    );
    if !sys_type.is_empty() {
        m.detail.insert("sys_type".into(), sys_type);
    }
    m
}

fn sys_with_text(sys_type: &str, text: &str) -> ParsedMessage {
    let kind = sys_kind(sys_type);
    // 系统消息的文本本身就是完整的一句话（"某某 撤回了一条消息"），
    // 前面再加 [system] 标签纯属噪音 —— 直接给原文。
    let mut m = ParsedMessage::new(&kind, text.trim().to_string());
    if !sys_type.is_empty() {
        m.detail.insert("sys_type".into(), sys_type.to_string());
    }
    m
}

/// 系统消息的细分类别名。
fn sys_kind(sys_type: &str) -> String {
    match sys_type {
        "revokemsg" => "revoke".to_string(),
        "pat" => "pat".to_string(),
        _ => "system".to_string(),
    }
}

/// 在整棵子树里按名字找第一个节点（深搜）。
fn find_deep<'a>(node: &'a crate::xml::Node, name: &str) -> Option<&'a crate::xml::Node> {
    if node.name == name {
        return Some(node);
    }
    for c in &node.children {
        if let Some(f) = find_deep(c, name) {
            return Some(f);
        }
    }
    None
}

/// 用 <link_list> 里的参数替换模板占位符。
///
/// 占位符形如 $name$（美元符号包住参数名）。
/// 取不到的参数**原样保留** —— 宁可露出 $xxx$ 也不要吞掉信息。
fn fill_template(tmpl: &str, ct: &crate::xml::Node) -> String {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    collect_links(ct, &mut map);
    // 只扫描模板本身，昵称里的 $name$ 必须保持原样。
    let mut out = String::with_capacity(tmpl.len());
    let mut rest = tmpl;
    while let Some((before, tail)) = rest.split_once('$') {
        out.push_str(before);
        if let Some((key, after)) = tail.split_once('$') {
            if let Some(value) = map.get(key) {
                out.push_str(value);
                rest = after;
                continue;
            }
        }
        out.push('$');
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn member_label(member: &crate::xml::Node) -> Option<&str> {
    ["nickname", "displayname", "username"]
        .into_iter()
        .filter_map(|tag| find_deep(member, tag))
        .map(|n| n.text.trim())
        .find(|s| !s.is_empty())
}

/// 递归收集 <link name="x"> 的显示值。
fn collect_links(node: &crate::xml::Node, out: &mut BTreeMap<String, String>) {
    if node.name == "link" {
        let name = node.attr("name");
        if !name.is_empty() {
            let v = if let Some(list) = node.child("memberlist") {
                let separator = node.child_text("separator");
                let separator = match separator.as_str() {
                    "," | "，" | "、" => separator.as_str(),
                    _ => "、",
                };
                list.children
                    .iter()
                    .filter(|n| n.name == "member")
                    .filter_map(member_label)
                    .collect::<Vec<_>>()
                    .join(separator)
            } else {
                member_label(node)
                    .unwrap_or_else(|| node.text.trim())
                    .to_owned()
            };
            if !v.is_empty() {
                out.entry(name).or_insert(v);
            }
        }
    }
    for c in &node.children {
        collect_links(c, out);
    }
}

/// 语音/视频通话记录。
///
/// 结构（实测）：
///
/// ```xml
/// <voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg>
///   <msg><![CDATA[对方无应答]]></msg>
///   <msg_type>100</msg_type>
///   <duration>0</duration>
/// </VoIPBubbleMsg></voipmsg>
/// ```
///
/// 可读文本在 <msg> 的 CDATA 里。
fn parse_voip(root: &crate::xml::Node) -> ParsedMessage {
    let voip = root.child("voipmsg").unwrap_or(root);
    // 内层容器名不一定，深搜找 <msg>
    let text = find_deep(voip, "msg")
        .map(|m| m.text.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    let mut m = ParsedMessage::new(
        "voip",
        if text.is_empty() {
            "[通话]".to_string()
        } else {
            format!("[通话] {text}")
        },
    );
    // 通话时长
    if let Some(d) = find_deep(voip, "duration") {
        let secs: u64 = d.text.trim().parse().unwrap_or(0);
        if secs > 0 {
            m.detail.insert("duration_secs".into(), secs.to_string());
        }
    }
    m
}

/// 名片（好友推荐卡片）。
///
/// 结构（实测）：根节点直接是 <msg ...>，
/// 名片信息全在**根节点的属性**上，不在子节点里 ——
/// 之前按子节点找，所以全部解析失败。
fn parse_card(root: &crate::xml::Node) -> ParsedMessage {
    let nick = root.attr("nickname");
    let alias = root.attr("alias");
    let username = root.attr("username");

    let label = {
        let mut s = nick.clone();
        if s.is_empty() {
            s = alias.clone();
        }
        if s.is_empty() {
            s = username.clone();
        }
        s
    };

    // 名片 / sns_video 同构，都走这里。
    // 信息全在根节点属性上，所以只取属性，不看子节点。
    let mut m = ParsedMessage::new(
        "card",
        if label.is_empty() {
            "[名片]".to_string()
        } else {
            format!("[名片] {label}")
        },
    );
    for (k, v) in [
        ("nickname", nick),
        ("alias", alias),
        ("username", username),
        ("province", root.attr("province")),
        ("city", root.attr("city")),
    ] {
        if !v.is_empty() {
            m.detail.insert(k.to_string(), v);
        }
    }
    m
}

/// 邮件推送（QQ 邮箱提醒）。
///
/// 结构（实测）：
///
/// ```xml
/// <msg><pushmail><content>
///   <subject><![CDATA[浔阳 卡密购买提醒 ]]></subject>
///   <sender><![CDATA[浔阳]]></sender>
///   <digest><![CDATA[商品名称： 天卡 ...]]></digest>
///   <date>2026-07-02 17:07:17</date>
///   <fromlist count="1"><item><addr>xxx@qq.com</addr></item></fromlist>
/// </content></pushmail></msg>
/// ```
///
/// 这是**邮件不是聊天消息**，但对用户仍有价值（能看出是谁发的、主题是什么）。
fn parse_pushmail(root: &crate::xml::Node) -> ParsedMessage {
    let Some(mail) = find_deep(root, "pushmail") else {
        return ParsedMessage::new("mail", "[邮件]");
    };
    let content = mail.child("content").unwrap_or(mail);

    let subject = content.child_text("subject");
    let sender = content.child_text("sender");
    let digest = content.child_text("digest");
    let date = content.child_text("date");

    let head = if sender.is_empty() {
        String::new()
    } else {
        format!("{}: ", sender.trim())
    };
    let mut m = ParsedMessage::new(
        "mail",
        format!("[邮件] {head}{}", subject.trim())
            .trim()
            .to_string(),
    );
    if !digest.is_empty() {
        m.detail
            .insert("digest".into(), digest.chars().take(300).collect());
    }
    if !date.is_empty() {
        m.detail.insert("date".into(), date);
    }
    if let Some(item) = find_deep(content, "item") {
        if let Some(addr) = item.child("addr") {
            let a = addr.text.trim();
            if !a.is_empty() {
                m.detail.insert("from_addr".into(), a.to_string());
            }
        }
    }
    m
}

/// 调试用：把一条消息解压后的**原始内容**转成可读文本。
///
/// 写新分支时先看这个，别靠猜 XML 结构。
///
/// - zstd 压缩的就解压
/// - 看起来是 XML / 文本的直接返回
/// - 二进制返回摘要，避免刷屏
///
/// `max_chars` 限制输出长度（防止一个巨大的 CDATA 把终端刷爆）。
pub fn debug_dump(local_type: i64, content: &[u8], max_chars: usize) -> Option<String> {
    let _ = local_type;
    let raw = match decompress_if_zstd(content) {
        Some(v) => v,
        None => return Some(format!("<zstd 解压失败，原始 {} 字节>", content.len())),
    };
    if raw.is_empty() {
        return Some("<空>".to_string());
    }
    let (raw, prefix) = strip_group_prefix_impl(&raw, true, None);
    let (raw, prefix) = if prefix.is_some() {
        (raw, prefix)
    } else {
        strip_group_prefix_impl(raw, false, None)
    };
    let mut head = String::new();
    if let Some(p) = &prefix {
        head.push_str(&format!("[群前缀 sender={p}]\n"));
    }

    let probe = &raw[..raw.len().min(512)];
    let bad = probe
        .iter()
        .filter(|b| **b < 0x09 || (**b > 0x0D && **b < 0x20))
        .count();
    if bad * 10 > probe.len() {
        return Some(format!(
            "{head}<二进制 {} 字节, 前 32: {}>",
            raw.len(),
            hex32(raw)
        ));
    }
    let s = String::from_utf8_lossy(raw);
    if s.chars().count() <= max_chars {
        Some(format!("{head}{s}"))
    } else {
        Some(format!(
            "{head}{}\n… （截断，共 {} 字符）",
            s.chars().take(max_chars).collect::<String>(),
            s.chars().count()
        ))
    }
}

fn hex32(b: &[u8]) -> String {
    b.iter().take(32).map(|x| format!("{x:02x}")).collect()
}

/// 从 `Msg_*.source` XML（可能经过 WCDB zstd 压缩）提取 `@用户` 列表（`wxid` 或 `notify@all`）。
///
/// 常见形态：
/// - `<msgsource><atuserlist><![CDATA[wxid_a,wxid_b]]></atuserlist>...</msgsource>`
/// - `<msgsource><atuserlist>wxid_a</atuserlist>...</msgsource>`
pub fn parse_atuserlist(raw_source: &[u8]) -> Vec<String> {
    if raw_source.is_empty() {
        return Vec::new();
    }
    let Some(raw) = decompress_if_zstd(raw_source) else {
        return Vec::new();
    };
    let s = String::from_utf8_lossy(&raw);
    let Some(start) = s.find("<atuserlist>") else {
        return Vec::new();
    };
    let after = &s[start + "<atuserlist>".len()..];
    let Some(end) = after.find("</atuserlist>") else {
        return Vec::new();
    };
    let inner = after[..end].trim();
    let body = inner
        .strip_prefix("<![CDATA[")
        .and_then(|x| x.strip_suffix("]]>"))
        .unwrap_or(inner);
    body.split(',')
        .map(|u| u.trim())
        .filter(|u| !u.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    #[test]
    fn parses_cdata_and_plain_atuserlist() {
        let cdata =
            b"<msgsource>\n\t<atuserlist><![CDATA[wxid_abc, wxid_xyz]]></atuserlist>\n</msgsource>";
        assert_eq!(parse_atuserlist(cdata), vec!["wxid_abc", "wxid_xyz"]);

        let plain = b"<msgsource><atuserlist>notify@all</atuserlist></msgsource>";
        assert_eq!(parse_atuserlist(plain), vec!["notify@all"]);

        assert!(parse_atuserlist(b"<msgsource><silence>1</silence></msgsource>").is_empty());
        assert!(parse_atuserlist(b"").is_empty());
    }

    #[test]
    fn build_quote_extracts_refer_user() {
        let xml = r#"<msg><appmsg><title>你好呀</title><type>57</type><refermsg><type>1</type><svrid>123</svrid><fromusr>wxid_group</fromusr><chatusr>wxid_bot</chatusr><displayname>大肥鱼</displayname><content>刚才那句</content></refermsg></appmsg></msg>"#;
        let parsed = parse_message((57i64 << 32) | 49, xml.as_bytes());
        assert_eq!(parsed.kind, "quote");
        assert_eq!(parsed.text, "[引用 大肥鱼] 你好呀");
        assert_eq!(parsed.quote.as_deref(), Some("大肥鱼: 刚才那句"));
        assert_eq!(
            parsed.detail.get("refer_user").map(String::as_str),
            Some("wxid_bot")
        );
    }

    fn legacy_normalize_embedded_xml(raw: &str) -> std::borrow::Cow<'_, str> {
        let trimmed = raw.trim();
        if trimmed.starts_with('<') || !trimmed.contains("&lt;") {
            return trimmed.into();
        }
        trimmed
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
            .into()
    }

    struct NormRng(u64);

    impl NormRng {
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
    fn normalize_embedded_xml_matches_legacy_20k_fuzz() {
        let pool: &[&str] = &[
            "&lt;", "&gt;", "&quot;", "&apos;", "&#39;", "&amp;", "&amp;lt;", "&", ";", "&#", "39",
            "<msg>", "</msg>", "a", " ", "\n", "中", "<",
        ];
        let pads: &[&str] = &["", " ", "\n", "  \t", "\r\n "];
        let mut rng = NormRng(0xD1B5_4A32_D192_ED03);

        for case_idx in 0..2_000 {
            let mut body = String::new();
            for _ in 0..rng.below(36) {
                body.push_str(pool[rng.below(pool.len())]);
            }
            let raw = format!(
                "{}{}{}",
                pads[rng.below(pads.len())],
                body,
                pads[rng.below(pads.len())]
            );
            let got = normalize_embedded_xml(&raw);
            let expected = legacy_normalize_embedded_xml(&raw);
            assert_eq!(
                got, expected,
                "第 {case_idx} 组嵌入 XML 归一化与旧 6 连 replace 不一致: {raw:?}"
            );
            assert_eq!(
                matches!(got, std::borrow::Cow::Borrowed(_)),
                matches!(expected, std::borrow::Cow::Borrowed(_)),
                "第 {case_idx} 组 Cow 借用/拥有分支不一致"
            );
        }

        // 回归门槛边界：不含 &lt; 但含 &amp; 的普通文本绝不能被顺手解码。
        for edge in [
            "  &amp; &gt;  ",
            "<a x=\"&amp;\">",
            "  &lt;a&gt;&amp;lt;&lt;/a&gt;  ",
            "&amp;",
            "",
        ] {
            assert_eq!(
                normalize_embedded_xml(edge),
                legacy_normalize_embedded_xml(edge),
                "边界样例不一致: {edge:?}"
            );
        }
    }

    #[test]
    fn decompress_if_zstd_borrow_and_small_prealloc_roundtrip() {
        let plain = b"not a zstd frame";
        match decompress_if_zstd(plain) {
            Some(std::borrow::Cow::Borrowed(b)) => {
                assert!(
                    std::ptr::eq(b, plain.as_slice()),
                    "非 zstd 必须零拷贝借用原切片"
                );
            }
            _ => panic!("非 zstd 输入应返回 Cow::Borrowed"),
        }

        for payload in [
            b"<msg><title>\xe4\xbd\xa0\xe5\xa5\xbd</title></msg>".repeat(3),
            b"a".repeat(200_000),
        ] {
            let compressed = zstd::stream::encode_all(payload.as_slice(), 3)
                .expect("测试数据 zstd 压缩不应失败");
            let out = decompress_if_zstd(&compressed).expect("合法 zstd 必须解压成功");
            assert_eq!(
                out.as_ref(),
                payload.as_slice(),
                "预分配改动不得改变解压字节"
            );
        }
    }

    type ParsedTuple = (
        String,
        String,
        std::collections::BTreeMap<String, String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    fn six_tuple(m: &ParsedMessage) -> ParsedTuple {
        (
            m.kind.clone(),
            m.text.clone(),
            m.detail.clone(),
            m.quote.clone(),
            m.group_sender.clone(),
            m.error.clone(),
        )
    }

    struct ZstdFuzzRng(u64);

    impl ZstdFuzzRng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }
    }

    fn patterned_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut rng = ZstdFuzzRng(seed | 1);
        let words: &[&[u8]] = &[
            b"<msg><appmsg><title>",
            b"</title><des>hello world</des>",
            b"0123456789abcdef",
            b"wxid_fixture_sender:",
            b"\x00\xff\x28\xb5\x2f\xfd",
        ];
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            if rng.below(4) == 0 {
                out.extend_from_slice(words[rng.below(words.len())]);
            } else {
                out.push((rng.next_u64() & 0xFF) as u8);
            }
        }
        out.truncate(len);
        out
    }

    fn incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut rng = ZstdFuzzRng(seed | 1);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((rng.next_u64() & 0xFF) as u8);
        }
        out
    }

    fn concat_bytes(parts: &[&[u8]]) -> Vec<u8> {
        let total: usize = parts.iter().map(|p| p.len()).sum();
        let mut out = Vec::with_capacity(total);
        for p in parts {
            out.extend_from_slice(p);
        }
        out
    }

    fn skippable_frame(low_nibble: u8, payload: &[u8]) -> Vec<u8> {
        let magic: u32 = 0x184D_2A50 + u32::from(low_nibble & 0x0F);
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&magic.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn decompress_if_zstd_ref(data: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        if !data.starts_with(&ZSTD_MAGIC) {
            return Some(std::borrow::Cow::Borrowed(data));
        }
        use std::io::Read;
        let mut decoder = zstd::stream::read::Decoder::new(data).ok()?;
        let mut out = Vec::with_capacity(data.len().saturating_mul(2).clamp(256, 64 * 1024));
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = decoder.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            if out.len() + n > MAX_DECOMPRESSED_BYTES {
                return None;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Some(std::borrow::Cow::Owned(out))
    }

    fn assert_zstd_eq(input: &[u8], ctx: &str) {
        let expected = decompress_if_zstd_ref(input);
        let got = decompress_if_zstd(input);
        assert_eq!(
            got.is_some(),
            expected.is_some(),
            "{ctx}: Option 分支不一致（input_len={}）",
            input.len()
        );
        if let (Some(g), Some(e)) = (got.as_ref(), expected.as_ref()) {
            assert_eq!(
                matches!(g, std::borrow::Cow::Borrowed(_)),
                matches!(e, std::borrow::Cow::Borrowed(_)),
                "{ctx}: Cow 借用/拥有分支不一致"
            );
            let gb: &[u8] = g.as_ref();
            let eb: &[u8] = e.as_ref();
            assert!(gb == eb, "{ctx}: 解压字节内容不一致");
        }
    }

    fn assert_zstd_owned_bytes(input: &[u8], expected: &[u8], ctx: &str) {
        assert_zstd_eq(input, ctx);
        match decompress_if_zstd(input) {
            Some(std::borrow::Cow::Owned(v)) => {
                assert!(v.as_slice() == expected, "{ctx}: 与期望原始字节不一致");
            }
            _ => panic!("{ctx}: 压缩输入应返回 Some(Cow::Owned)"),
        }
        assert!(
            matches!(
                decompress_if_zstd_ref(input),
                Some(std::borrow::Cow::Owned(_))
            ),
            "{ctx}: 参考实现也应返回 Cow::Owned"
        );
    }

    fn time_round_ns<F: FnMut() -> usize>(f: &mut F, iters: usize) -> f64 {
        let start = std::time::Instant::now();
        let mut sink = 0usize;
        for _ in 0..iters {
            sink += f();
        }
        let ns = start.elapsed().as_secs_f64() * 1e9 / iters as f64;
        std::hint::black_box(sink);
        ns
    }

    fn bench_pair<F, G>(label: &str, iters: usize, mut old_f: F, mut new_f: G)
    where
        F: FnMut() -> usize,
        G: FnMut() -> usize,
    {
        let warm = (iters / 5).max(10);
        let mut warm_sink = 0usize;
        for _ in 0..warm {
            warm_sink += old_f();
            warm_sink += new_f();
        }
        std::hint::black_box(warm_sink);

        let mut old_ns = [0.0_f64; 3];
        let mut new_ns = [0.0_f64; 3];
        for (round, (old_slot, new_slot)) in old_ns.iter_mut().zip(new_ns.iter_mut()).enumerate() {
            if round % 2 == 0 {
                *old_slot = time_round_ns(&mut old_f, iters);
                *new_slot = time_round_ns(&mut new_f, iters);
            } else {
                *new_slot = time_round_ns(&mut new_f, iters);
                *old_slot = time_round_ns(&mut old_f, iters);
            }
        }
        old_ns.sort_by(f64::total_cmp);
        new_ns.sort_by(f64::total_cmp);
        let old_med = old_ns[1];
        let new_med = new_ns[1];
        let ratio = old_med / new_med.max(1e-9);
        println!(
            "[bench] {label} iters={iters}/轮 旧单次={old_med:.1}ns 新单次={new_med:.1}ns 加速比={ratio:.2}x"
        );
    }

    fn field_ref<'a>(node: &'a crate::xml::Node, key: &str) -> &'a str {
        node.child(key).map_or("", |n| n.text.trim())
    }

    fn parse_emoji_ref(e: &crate::xml::Node) -> ParsedMessage {
        let size = human_size(parse_u64(&e.attr("len")));
        let mut m = ParsedMessage::new(
            "emoji",
            if size.is_empty() {
                "[动画表情]".to_string()
            } else {
                format!("[动画表情 {size}]")
            },
        );
        for k in ["md5", "len", "width", "height", "fromusername"] {
            let v = e.attr(k);
            if !v.is_empty() {
                m.detail.insert(k.to_string(), v);
            }
        }
        m
    }

    fn parse_image_ref(img: &crate::xml::Node) -> ParsedMessage {
        let size = human_size(parse_u64(&img.attr("length")));
        let mut m = ParsedMessage::new(
            "image",
            if size.is_empty() {
                "[图片]".to_string()
            } else {
                format!("[图片 {size}]")
            },
        );
        for k in ["md5", "length", "hdlength", "cdnbigimgurl", "aeskey"] {
            let v = img.attr(k);
            if !v.is_empty() {
                m.detail.insert(k.to_string(), v);
            }
        }
        m
    }

    fn parse_voice_ref(v: &crate::xml::Node) -> ParsedMessage {
        let ms = parse_u64(&v.attr("voicelength"));
        let secs = if ms > 0 {
            format!("{}\"", ms / 1000)
        } else {
            String::new()
        };
        let mut m = ParsedMessage::new(
            "voice",
            if secs.is_empty() {
                "[语音]".to_string()
            } else {
                format!("[语音 {secs}]")
            },
        );
        let trans = child_or_attr(v, "voicetrans");
        if !trans.is_empty() {
            m.detail.insert("trans".into(), trans);
        }
        for k in ["voiceformat", "aeskey", "bufid"] {
            let a = v.attr(k);
            if !a.is_empty() {
                m.detail.insert(k.to_string(), a);
            }
        }
        m
    }

    fn parse_video_ref(v: &crate::xml::Node) -> ParsedMessage {
        let secs_n = parse_u64(&v.attr("playlength"));
        let secs = if secs_n > 0 {
            format!("{secs_n}\"")
        } else {
            String::new()
        };
        let mut m = ParsedMessage::new(
            "video",
            if secs.is_empty() {
                "[视频]".to_string()
            } else {
                format!("[视频 {secs}]")
            },
        );
        for k in ["playlength", "length", "md5", "aeskey"] {
            let a = v.attr(k);
            if !a.is_empty() {
                m.detail.insert(k.to_string(), a);
            }
        }
        m
    }

    fn build_file_ref(app: &crate::xml::Node) -> ParsedMessage {
        let att = app.child("appattach");
        let name = att
            .map(|a| child_or_attr(a, "filename"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| app.child_text("title"));
        let mut m = ParsedMessage::new("file", "[文件]");
        if !name.is_empty() {
            m.text.push(' ');
            m.text.push_str(&name);
        }
        let mut ext = att.map(|a| child_or_attr(a, "fileext")).unwrap_or_default();
        if ext.is_empty() {
            if let Some(suffix) = std::path::Path::new(&name)
                .extension()
                .and_then(|s| s.to_str())
            {
                if suffix.chars().all(char::is_alphanumeric) {
                    ext = suffix.into();
                }
            }
        }
        if !ext.is_empty() {
            m.detail.insert("file_ext".into(), ext);
        }
        m.detail.insert("file_name".into(), name);
        if let Some(a) = att {
            if let Ok(bytes) = child_or_attr(a, "totallen").trim().parse::<u64>() {
                m.detail.insert("file_size_bytes".into(), bytes.to_string());
                if bytes > 0 {
                    let size = human_size(bytes);
                    m.text.push(' ');
                    m.text.push_str(&size);
                    m.detail.insert("file_size".into(), size);
                }
            }
            let md5 = child_or_attr(a, "md5");
            if !md5.is_empty() {
                m.detail.insert("file_md5".into(), md5);
            }
        }
        m
    }

    fn build_link_ref(app: &crate::xml::Node, kind: &str, prefix: &str) -> ParsedMessage {
        let title = app.child_text("title");
        let des = app.child_text("des");
        let url = app.child_text("url");
        let label = if title.is_empty() {
            des.clone()
        } else {
            title.clone()
        };
        let mut m = ParsedMessage::new(
            kind,
            if label.is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix} {label}")
            },
        );
        if !url.is_empty() {
            m.detail.insert("url".into(), url);
        }
        if !des.is_empty() {
            m.detail
                .insert("des".into(), des.chars().take(200).collect());
        }
        m
    }

    fn friend_request_ref(root: &crate::xml::Node) -> ParsedMessage {
        let nick = child_or_attr(root, "fromnickname");
        let greeting = child_or_attr(root, "content");
        let mut msg = ParsedMessage::new(
            "friend_request",
            cards::summary("[好友申请]", &nick, &greeting),
        );
        if !nick.is_empty() {
            msg.detail.insert("nickname".into(), nick);
        }
        msg
    }

    fn articles_ref(reader: &crate::xml::Node) -> Option<ParsedMessage> {
        let source = reader.child("category")?.attr("name");
        let mut titles = Vec::new();
        let mut articles = Vec::new();
        for item in reader
            .children
            .iter()
            .filter(|n| n.name == "category")
            .flat_map(|category| &category.children)
            .filter(|n| n.name == "item")
        {
            let title = field_ref(item, "title");
            if title.is_empty() {
                continue;
            }
            titles.push(title);
            articles.push(serde_json::json!({
                "title": title,
                "digest": field_ref(item, "digest"),
                "url": field_ref(item, "url")
            }));
        }
        if titles.is_empty() {
            return None;
        }
        let mut msg = ParsedMessage::new(
            "articles",
            cards::summary("[公众号]", &source, &titles.join("；")),
        );
        msg.detail
            .insert("item_count".into(), titles.len().to_string());
        msg.detail.insert(
            "articles_json".into(),
            serde_json::Value::Array(articles).to_string(),
        );
        if !source.is_empty() {
            msg.detail.insert("appname".into(), source);
        }
        Some(msg)
    }

    fn parse_appmsg_ref(local_type: i64, root: &crate::xml::Node) -> ParsedMessage {
        let app = match (root.name == "appmsg")
            .then_some(root)
            .or_else(|| root.child("appmsg"))
            .or_else(|| root.child("msg").and_then(|m| m.child("appmsg")))
        {
            Some(a) => a,
            None => {
                let reader = if root.name == "mmreader" {
                    Some(root)
                } else {
                    root.child("mmreader")
                };
                if let Some(msg) = reader.and_then(articles_ref) {
                    return msg;
                }
                return unknown_xml(local_type, root, "appmsg_missing");
            }
        };

        let mt = decode(local_type);
        let sub: i64 = if mt.sub != 0 {
            mt.sub
        } else {
            app.child_text("type").parse().unwrap_or(0)
        };

        if let Some(refer) = app.child("refermsg") {
            return build_quote(app, refer, sub);
        }

        if let Some(mut msg) = cards::structured_card(app, root) {
            if sub != 0 {
                msg.detail.insert("sub_type".into(), sub.to_string());
            }
            return msg;
        }

        match cards::effective_subtype(app, sub) {
            3 => build_music(app),
            4 => build_link_ref(app, "video_link", "[视频链接]"),
            5 => build_link_ref(app, "link", "[链接]"),
            6 => build_file_ref(app),
            16 | 19 => build_record(app, root, sub),
            20 | 24 if app.child("recorditem").is_some() => build_record(app, root, sub),
            17 => build_redpacket(app, sub),
            124 => cards::transfer(app, sub),
            62 => build_pat(app, root),
            51 => build_finder_feed(app),
            57 => build_quote_placeholder(app),
            _ => cards::app_card(app, root, sub),
        }
    }

    fn dispatch_ref(local_type: i64, root: &crate::xml::Node) -> ParsedMessage {
        let mt = decode(local_type);
        if mt.is_app() {
            return parse_appmsg_ref(local_type, root);
        }
        if mt.base == 37 && root.name == "msg" {
            return friend_request_ref(root);
        }
        if mt.base == 42 || mt.base == 66 {
            return parse_card(root);
        }
        if root.name == "sysmsg" || root.child("sysmsg").is_some() {
            return parse_sysmsg(root);
        }
        for c in std::iter::once(root).chain(&root.children) {
            let r = match c.name.as_str() {
                "emoji" => Some(parse_emoji_ref(c)),
                "img" => Some(parse_image_ref(c)),
                "voicemsg" => Some(parse_voice_ref(c)),
                "videomsg" => Some(parse_video_ref(c)),
                "location" => Some(parse_location(c)),
                "voipmsg" => Some(parse_voip(root)),
                "pushmail" => Some(parse_pushmail(root)),
                "mmreader" => articles_ref(c),
                "appmsg" => Some(parse_appmsg_ref(local_type, root)),
                _ => None,
            };
            if let Some(v) = r {
                return v;
            }
        }
        unknown_xml(local_type, root, "unknown_structure")
    }

    fn parse_message_ref(local_type: i64, content: &[u8]) -> ParsedMessage {
        if crate::msgtype::decode(local_type).base == 1 {
            let content = match decompress_if_zstd_ref(content) {
                Some(v) => v,
                None => {
                    return ParsedMessage::new(
                        "text",
                        format!("[文本（zstd 解压失败，{} 字节）]", content.len()),
                    )
                    .with_error("zstd_decompress_failed");
                }
            };
            let content = content.as_ref();

            let (raw, mut group_sender) = strip_group_prefix_impl(content, true, None);
            let raw = if group_sender.is_none() {
                let (r, gs) = strip_group_prefix_impl(content, false, None);
                group_sender = gs;
                r
            } else {
                raw
            };
            let s = String::from_utf8_lossy(raw).into_owned();
            let mut m = ParsedMessage::new("text", s);
            m.group_sender = group_sender;
            if m.text.starts_with("#接龙") {
                cards::mark_text_chain(&mut m);
            }
            return m;
        }

        let raw = match decompress_if_zstd_ref(content) {
            Some(v) => v,
            None => {
                return ParsedMessage::new(
                    &type_name(local_type),
                    format!(
                        "[{}（zstd 解压失败，{} 字节）]",
                        type_name(local_type),
                        content.len()
                    ),
                )
                .with_error("zstd_decompress_failed");
            }
        };

        let (raw, group_sender) = strip_group_prefix_impl(xml_start(raw.as_ref()), true, None);
        if raw.first() != Some(&b'<') {
            let s = String::from_utf8_lossy(raw);
            let printable = s
                .chars()
                .all(|c| !c.is_control() || c == '\n' || c == '\r' || c == '\t');
            let mut m = if printable && !s.trim().is_empty() {
                ParsedMessage::new(&type_name(local_type), s.trim().to_string())
            } else {
                ParsedMessage::new(
                    &type_name(local_type),
                    format!("[{} {} 字节]", type_name(local_type), raw.len()),
                )
            };
            m.group_sender = group_sender;
            return m;
        }

        let xml = String::from_utf8_lossy(raw);
        let mut parsed = match parse_xml(&xml) {
            Ok(v) => dispatch_ref(local_type, &v),
            Err(e) => ParsedMessage::new(
                &type_name(local_type),
                format!("[{} XML 解析失败]", type_name(local_type)),
            )
            .with_error(e),
        };
        if parsed.group_sender.is_none() {
            parsed.group_sender = group_sender;
        }
        parsed
    }

    #[test]
    fn decompress_if_zstd_tls_matches_legacy_matrix() {
        // 非 zstd 明文（含空输入与部分魔数）：两边都必须 Borrowed 且借用原切片指针。
        let plain_cases: &[&[u8]] = &[
            b"",
            b"hello plain text",
            b"<msg><title>plain</title></msg>",
            &[0x28, 0xB5, 0x2F],
        ];
        for &plain in plain_cases {
            assert_zstd_eq(plain, "非 zstd 明文");
            assert!(matches!(
                decompress_if_zstd(plain),
                Some(std::borrow::Cow::Borrowed(b)) if std::ptr::eq(b.as_ptr(), plain.as_ptr())
            ));
            assert!(matches!(
                decompress_if_zstd_ref(plain),
                Some(std::borrow::Cow::Borrowed(_))
            ));
        }

        // 200B / 4KB / 64KB / 1MB 单帧与空内容帧：两边都必须 Owned 且逐字节一致。
        for (idx, size) in [200usize, 4 * 1024, 64 * 1024, 1024 * 1024]
            .into_iter()
            .enumerate()
        {
            let payload = patterned_bytes(size, 0x1000 + idx as u64);
            let comp = zstd::stream::encode_all(payload.as_slice(), 3)
                .expect("测试负载 zstd 压缩不应失败");
            assert!(comp.starts_with(&ZSTD_MAGIC));
            assert_zstd_owned_bytes(&comp, &payload, &format!("单帧 {size}B"));
        }
        let empty_frame = zstd::stream::encode_all(&b""[..], 3).expect("空负载 zstd 压缩不应失败");
        assert_zstd_owned_bytes(&empty_frame, b"", "空内容 zstd 帧");

        // 两帧 concat、三帧 concat、帧间 skippable 与前导 skippable。
        let p1 = patterned_bytes(4 * 1024, 11);
        let p2 = patterned_bytes(64 * 1024, 22);
        let p3 = patterned_bytes(200, 33);
        let f1 = zstd::stream::encode_all(p1.as_slice(), 3).expect("压缩 p1");
        let f2 = zstd::stream::encode_all(p2.as_slice(), 3).expect("压缩 p2");
        let f3 = zstd::stream::encode_all(p3.as_slice(), 3).expect("压缩 p3");
        let two_cat = concat_bytes(&[f1.as_slice(), f2.as_slice()]);
        let mut two_raw = p1.clone();
        two_raw.extend_from_slice(&p2);
        assert_zstd_owned_bytes(&two_cat, &two_raw, "两帧 concat");

        let three_cat = concat_bytes(&[f1.as_slice(), f2.as_slice(), f3.as_slice()]);
        let mut three_raw = two_raw.clone();
        three_raw.extend_from_slice(&p3);
        assert_zstd_owned_bytes(&three_cat, &three_raw, "三帧 concat");

        let sk0 = skippable_frame(0, b"skippable payload 0");
        let sk15 = skippable_frame(0x0F, b"skippable payload 15");
        let with_skip = concat_bytes(&[
            f1.as_slice(),
            sk0.as_slice(),
            sk15.as_slice(),
            f2.as_slice(),
        ]);
        assert_zstd_owned_bytes(&with_skip, &two_raw, "帧间 skippable 帧");

        let leading_skip = concat_bytes(&[sk0.as_slice(), f1.as_slice()]);
        assert!(matches!(
            decompress_if_zstd(&leading_skip),
            Some(std::borrow::Cow::Borrowed(_))
        ));
        assert_zstd_eq(&leading_skip, "前导 skippable 不带 ZSTD_MAGIC 走 Borrowed");

        // 多长度截断前缀（覆盖起始魔数边界、帧头、块体与多帧拼接处）。
        let base = concat_bytes(&[f1.as_slice(), sk0.as_slice(), f2.as_slice(), f3.as_slice()]);
        let mut cuts = std::collections::BTreeSet::new();
        for c in [
            0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 16, 20, 24, 31, 32, 48, 64, 128,
        ] {
            if c <= base.len() {
                cuts.insert(c);
            }
        }
        for k in 0..=32usize {
            cuts.insert(base.len() * k / 32);
        }
        for back in 0..16usize {
            cuts.insert(base.len() - back);
        }
        for cut in cuts {
            assert_zstd_eq(&base[..cut], &format!("多帧流截断 {cut}/{}", base.len()));
        }

        // 旧实现 BufReader 容量 131075 字节；压缩后也超过 131075 的不可压缩流专门对拍其附近截断点，
        // 确认 &[u8] 直接作为 BufRead 与 BufReader 包装在 zio::Reader 下逐字节等价。
        let big_raw1 = incompressible_bytes(200 * 1024, 101);
        let big_raw2 = incompressible_bytes(200 * 1024, 202);
        let big_f1 = zstd::stream::encode_all(big_raw1.as_slice(), 3).expect("压缩 big1");
        let big_f2 = zstd::stream::encode_all(big_raw2.as_slice(), 3).expect("压缩 big2");
        let big_cat = concat_bytes(&[big_f1.as_slice(), big_f2.as_slice()]);
        assert!(big_cat.len() > 400_000);
        assert_zstd_owned_bytes(&big_f1, &big_raw1, "超 131KB 压缩输入单帧");
        assert_zstd_owned_bytes(
            &big_cat,
            &concat_bytes(&[big_raw1.as_slice(), big_raw2.as_slice()]),
            "超 131KB 压缩输入双帧",
        );
        for center in [131_075usize, 2 * 131_075, big_cat.len() - 4] {
            for delta in -32isize..=32 {
                let pos = (center as isize + delta).max(0) as usize;
                if pos <= big_cat.len() {
                    assert_zstd_eq(&big_cat[..pos], &format!("131075 边界截断 {pos}"));
                }
            }
        }

        // 随机翻转字节损坏流（含少量魔数翻转与二次截断）：Option 分支、Cow 类型与内容全等。
        let mut rng = ZstdFuzzRng(0xA5A5_1234_5678_9ABC);
        let seed_streams = [&f1, &f2, &three_cat, &with_skip];
        let mut ref_none_hits = 0usize;
        let mut corrupt_pool = Vec::new();
        for iter in 0..300usize {
            let src = seed_streams[rng.below(seed_streams.len())];
            let mut v = src.to_vec();
            let flips = 1 + rng.below(4);
            for _ in 0..flips {
                if v.len() <= 5 {
                    break;
                }
                let start = if iter % 10 == 0 { 0 } else { 4 };
                let pos = start + rng.below(v.len() - start);
                v[pos] ^= 1u8 << rng.below(8);
            }
            if iter % 13 == 0 {
                let cut = rng.below(v.len());
                v.truncate(cut);
            }
            assert_zstd_eq(&v, &format!("随机损坏第 {iter} 轮"));
            if decompress_if_zstd_ref(&v).is_none() {
                ref_none_hits += 1;
                if corrupt_pool.len() < 32 {
                    corrupt_pool.push(v);
                }
            }
        }
        assert!(ref_none_hits > 0, "随机翻转必须覆盖到解压报错分支");

        // 专测 Poison 清理：损坏流（触发 zstd-safe Poison）与合法流在同一 TLS DCtx 上连续交替 50 次。
        let mut bad_pool = vec![
            vec![0x28, 0xB5, 0x2F, 0xFD, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00],
            concat_bytes(&[&ZSTD_MAGIC, &[0xFF; 32]]),
        ];
        for v in corrupt_pool {
            if decompress_if_zstd_ref(&v).is_none() {
                assert!(decompress_if_zstd(&v).is_none());
                bad_pool.push(v);
            }
        }
        for bad in &bad_pool {
            assert!(decompress_if_zstd_ref(bad).is_none());
            assert!(decompress_if_zstd(bad).is_none());
        }

        let vp_raw0 = patterned_bytes(200, 71);
        let vp_raw1 = patterned_bytes(4096, 72);
        let vp_raw2 = patterned_bytes(65_536, 73);
        let vp_comp0 = zstd::stream::encode_all(vp_raw0.as_slice(), 3).expect("压缩 vp0");
        let vp_comp1 = zstd::stream::encode_all(vp_raw1.as_slice(), 3).expect("压缩 vp1");
        let vp_comp2 = zstd::stream::encode_all(vp_raw2.as_slice(), 3).expect("压缩 vp2");
        let valid_pool: [(Vec<u8>, Vec<u8>); 4] = [
            (vp_comp0, vp_raw0),
            (vp_comp1, vp_raw1),
            (vp_comp2, vp_raw2),
            (two_cat.clone(), two_raw.clone()),
        ];
        for round in 0..50usize {
            let bad = &bad_pool[round % bad_pool.len()];
            assert!(
                decompress_if_zstd(bad).is_none(),
                "第 {round} 轮坏流应返回 None"
            );
            let (comp, raw) = &valid_pool[round % valid_pool.len()];
            assert_zstd_owned_bytes(comp, raw, &format!("第 {round} 轮坏流后紧跟合法流"));
        }

        // 恰好 16MiB 通过、16MiB+1 返回 None；超限中途停止未读完帧，下一次合法流也必须正常解码。
        let over_raw = vec![b'A'; MAX_DECOMPRESSED_BYTES + 1];
        let over_comp = zstd::stream::encode_all(over_raw.as_slice(), 3).expect("压缩 16MiB+1");
        assert!(decompress_if_zstd_ref(&over_comp).is_none());
        assert!(decompress_if_zstd(&over_comp).is_none());

        let exact_raw = vec![b'B'; MAX_DECOMPRESSED_BYTES];
        let exact_comp = zstd::stream::encode_all(exact_raw.as_slice(), 3).expect("压缩 16MiB");
        assert_zstd_owned_bytes(&exact_comp, &exact_raw, "恰好 16MiB 必须完整通过");

        for (round, (comp, raw)) in valid_pool.iter().take(3).enumerate() {
            assert!(decompress_if_zstd(&over_comp).is_none());
            assert_zstd_owned_bytes(comp, raw, &format!("第 {round} 次超限截停后立即解压合法流"));
        }
    }

    struct ZstdSharedCase {
        input: Vec<u8>,
        expected: Option<Vec<u8>>,
        borrowed: bool,
    }

    #[test]
    fn decompress_if_zstd_tls_isolated_across_4_threads() {
        let mut raw_inputs: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"plain thread text".to_vec(),
            b"\x28\xb5\x2f\xfd\xff\xff\xff\xff".to_vec(),
        ];
        for (i, size) in [200usize, 4 * 1024, 64 * 1024, 150_000]
            .into_iter()
            .enumerate()
        {
            let raw = patterned_bytes(size, 900 + i as u64);
            let comp = zstd::stream::encode_all(raw.as_slice(), 3).expect("线程测试压缩");
            for cut in [comp.len() / 4, comp.len() / 2, comp.len().saturating_sub(3)] {
                raw_inputs.push(comp[..cut].to_vec());
            }
            let mut corrupted = comp.clone();
            let mid = corrupted.len() / 2;
            corrupted[mid] ^= 0xFF;
            corrupted.push(0xFF);
            raw_inputs.push(corrupted);
            raw_inputs.push(comp.clone());
            let sk = skippable_frame(i as u8, b"thread skip");
            raw_inputs.push(concat_bytes(&[
                comp.as_slice(),
                sk.as_slice(),
                comp.as_slice(),
            ]));
        }

        let cases: Vec<ZstdSharedCase> = raw_inputs
            .into_iter()
            .map(|input| {
                let r = decompress_if_zstd_ref(&input);
                let borrowed = matches!(&r, Some(std::borrow::Cow::Borrowed(_)));
                let expected = r.map(|c| c.as_ref().to_vec());
                ZstdSharedCase {
                    input,
                    expected,
                    borrowed,
                }
            })
            .collect();

        std::thread::scope(|scope| {
            for tid in 0..4usize {
                let cases = &cases;
                scope.spawn(move || {
                    for step in 0..240usize {
                        let c = &cases[(tid * 17 + step * 5 + step / 7) % cases.len()];
                        let got = decompress_if_zstd(&c.input);
                        assert_eq!(
                            got.is_some(),
                            c.expected.is_some(),
                            "线程 {tid} 第 {step} 步 Option 分支不一致"
                        );
                        if let (Some(g), Some(want)) = (got.as_ref(), c.expected.as_ref()) {
                            assert_eq!(
                                matches!(g, std::borrow::Cow::Borrowed(_)),
                                c.borrowed,
                                "线程 {tid} 第 {step} 步 Cow 分支不一致"
                            );
                            let gb: &[u8] = g.as_ref();
                            assert!(
                                gb == want.as_slice(),
                                "线程 {tid} 第 {step} 步解压字节不一致"
                            );
                        }
                    }
                });
            }
        });
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_decompress_if_zstd_tls_reuse() {
        let sizes = [200usize, 4 * 1024, 64 * 1024, 1024 * 1024];
        let iters = [2_000usize, 1_000, 200, 30];
        for (size, iters) in sizes.into_iter().zip(iters) {
            let raw = patterned_bytes(size, size as u64 ^ 0x55AA);
            let comp = zstd::stream::encode_all(raw.as_slice(), 3).expect("基准数据压缩");
            assert_zstd_owned_bytes(&comp, &raw, "基准前正确性校验");
            bench_pair(
                &format!("zstd 解压 {size}B（新=TLS DCtx+&[u8]，旧=Decoder::new）"),
                iters,
                || {
                    decompress_if_zstd_ref(std::hint::black_box(comp.as_slice()))
                        .map_or(0, |c| c.len())
                },
                || decompress_if_zstd(std::hint::black_box(comp.as_slice())).map_or(0, |c| c.len()),
            );
        }
    }

    fn child_text_node(name: &str, text: &str) -> crate::xml::Node {
        crate::xml::Node {
            name: name.to_string(),
            text: text.to_string(),
            ..Default::default()
        }
    }

    fn make_test_node(
        name: &str,
        attrs: &[(&str, &str)],
        children: &[(&str, &str)],
    ) -> crate::xml::Node {
        let attrs_map: std::collections::BTreeMap<String, String> = attrs
            .iter()
            .map(|&(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let children_vec: Vec<crate::xml::Node> = children
            .iter()
            .map(|&(n, t)| child_text_node(n, t))
            .collect();
        crate::xml::Node {
            name: name.to_string(),
            attrs: attrs_map,
            children: children_vec,
            text: String::new(),
        }
    }

    #[test]
    fn attr_u64_and_child_or_attr_ref_match_legacy_50k_nodes() {
        // 定向边界：无值属性、纯空白值、溢出、前导 +、前导空白属性原值不 trim、重复子节点首节点空回退属性。
        let explicit = [
            make_test_node("msg", &[("k", " 42 "), ("len", "\t13908\n")], &[]),
            make_test_node("msg", &[("k", "  raw  ")], &[("k", "   ")]),
            make_test_node(
                "msg",
                &[("k", "  raw  ")],
                &[("k", ""), ("k", "第二子节点")],
            ),
            make_test_node("msg", &[("k", "  raw  ")], &[("k", " 第一个 ")]),
            make_test_node("msg", &[("k", "")], &[]),
            make_test_node("msg", &[], &[]),
            make_test_node("msg", &[("len", "+99")], &[("len", "+88")]),
            make_test_node("msg", &[("len", "18446744073709551615")], &[]),
            make_test_node("msg", &[("len", "18446744073709551616")], &[]),
            make_test_node("msg", &[("len", "-1")], &[]),
            make_test_node("msg", &[("len", "\u{00a0}77\u{00a0}")], &[]),
        ];
        for node in &explicit {
            for key in ["k", "len"] {
                assert_eq!(attr_u64(node, key), parse_u64(&node.attr(key)));
                assert_eq!(
                    child_or_attr_ref(node, key),
                    child_or_attr(node, key).as_str()
                );
            }
        }

        let parsed_val = crate::xml::parse(r#"<msg a b=" 99 " k="  "><k></k><k>55</k></msg>"#)
            .expect("无值属性 XML 应可解析");
        assert_eq!(parsed_val.attr_ref("a"), Some(""));
        assert_eq!(parsed_val.attr("a"), "");
        assert_eq!(attr_u64(&parsed_val, "b"), parse_u64(&parsed_val.attr("b")));
        assert_eq!(
            child_or_attr_ref(&parsed_val, "k"),
            child_or_attr(&parsed_val, "k").as_str()
        );
        assert_eq!(child_or_attr_ref(&parsed_val, "k"), "  ");

        let keys = [
            "k",
            "len",
            "title",
            "type",
            "voicetrans",
            "totallen",
            "filename",
            "raw",
        ];
        let attr_keys = [
            "k",
            "len",
            "title",
            "type",
            "voicetrans",
            "totallen",
            "filename",
            "raw",
            "other",
        ];
        let child_names = [
            "k",
            "title",
            "len",
            "voicetrans",
            "filename",
            "totallen",
            "other",
        ];
        let vals = [
            "",
            " ",
            "   ",
            "\t\n",
            "0",
            " 0 ",
            "42",
            "  42  ",
            "123456",
            "-7",
            " -7 ",
            "+99",
            " 99 ",
            "18446744073709551615",
            "18446744073709551616",
            "abc",
            "12abc",
            "1.5",
            "中 文 ",
            "  foo bar  ",
            "\u{00a0}77\u{00a0}",
        ];

        let check_node = |node: &crate::xml::Node| {
            for &key in &keys {
                assert_eq!(
                    attr_u64(node, key),
                    parse_u64(&node.attr(key)),
                    "attr_u64 不一致 key={key}"
                );
                assert_eq!(
                    child_or_attr_ref(node, key),
                    child_or_attr(node, key).as_str(),
                    "child_or_attr_ref 不一致 key={key}"
                );
                assert_eq!(
                    node.attr_ref(key),
                    node.attrs.get(key).map(String::as_str),
                    "attr_ref 与 attrs.get 不一致 key={key}"
                );
                assert_eq!(
                    node.attr_ref(key).unwrap_or(""),
                    node.attr(key).as_str(),
                    "attr_ref 与 attr 值不一致 key={key}"
                );
                assert_eq!(
                    node.child_trimmed(key),
                    node.child(key).map_or("", |c| c.text.trim()),
                    "child_trimmed 与原 field 规则不一致 key={key}"
                );
                assert_eq!(
                    node.child_trimmed(key),
                    node.child_text(key).as_str(),
                    "child_trimmed 与 child_text 不一致 key={key}"
                );
            }
        };

        for node in &explicit {
            check_node(node);
        }
        let mut rng = ZstdFuzzRng(0x1234_5678_9ABC_DEF1);
        for _ in 0..50_000usize {
            let attr_count = rng.below(7);
            let mut attr_pairs = Vec::with_capacity(attr_count);
            for _ in 0..attr_count {
                attr_pairs.push((
                    attr_keys[rng.below(attr_keys.len())],
                    vals[rng.below(vals.len())],
                ));
            }
            let child_count = rng.below(6);
            let mut child_pairs = Vec::with_capacity(child_count);
            for _ in 0..child_count {
                child_pairs.push((
                    child_names[rng.below(child_names.len())],
                    vals[rng.below(vals.len())],
                ));
            }
            let node = make_test_node("msg", &attr_pairs, &child_pairs);
            assert_eq!(node.children.len(), child_count);
            check_node(&node);
        }
    }

    fn rich_test_node(rng: &mut ZstdFuzzRng) -> crate::xml::Node {
        let root_names = ["msg", "appmsg", "mmreader", "reader", "voicemsg", "emoji"];
        let attr_keys = [
            "len",
            "length",
            "voicelength",
            "playlength",
            "md5",
            "aeskey",
            "width",
            "height",
            "fromusername",
            "hdlength",
            "cdnbigimgurl",
            "voiceformat",
            "bufid",
            "fromnickname",
            "content",
            "voicetrans",
            "name",
        ];
        let vals = [
            "",
            " ",
            "  ",
            "0",
            "13908",
            " 75859 ",
            "abc",
            "12.5",
            "abc123md5",
            "key value",
            "  属性原值  ",
            "昵称A",
            "长度不够-10",
            "999999999999999999999999",
        ];
        let child_names = [
            "title",
            "des",
            "url",
            "type",
            "voicetrans",
            "fromnickname",
            "content",
            "filename",
            "fileext",
            "totallen",
            "md5",
            "len",
        ];
        let texts = [
            "",
            "   ",
            " 标题 ",
            "描述文字",
            "https://example.com/x",
            "  12345  ",
            "txt",
            "报告.pdf",
            "无扩展名",
            "子节点值",
            "长描述用于截断长描述用于截断长描述用于截断长描述用于截断长描述用于截断长描述用于截断",
        ];

        let mut attrs = Vec::new();
        for _ in 0..rng.below(10) {
            attrs.push((
                attr_keys[rng.below(attr_keys.len())],
                vals[rng.below(vals.len())],
            ));
        }
        let mut children = Vec::new();
        for _ in 0..rng.below(8) {
            children.push((
                child_names[rng.below(child_names.len())],
                texts[rng.below(texts.len())],
            ));
        }
        let mut node = make_test_node(root_names[rng.below(root_names.len())], &attrs, &children);

        if rng.below(2) == 0 {
            let att = make_test_node(
                "appattach",
                &[
                    ("filename", vals[rng.below(vals.len())]),
                    ("totallen", vals[rng.below(vals.len())]),
                ],
                &[
                    ("fileext", texts[rng.below(texts.len())]),
                    ("filename", texts[rng.below(texts.len())]),
                    ("md5", texts[rng.below(texts.len())]),
                    ("totallen", texts[rng.below(texts.len())]),
                ],
            );
            node.children.push(att);
        }

        if rng.below(2) == 0 {
            let mut cat_attrs = Vec::new();
            if rng.below(3) != 0 {
                cat_attrs.push(("name", vals[rng.below(vals.len())]));
            }
            let items = vec![
                make_test_node(
                    "item",
                    &[],
                    &[
                        ("title", texts[rng.below(texts.len())]),
                        ("digest", texts[rng.below(texts.len())]),
                        ("url", texts[rng.below(texts.len())]),
                    ],
                ),
                make_test_node("item", &[], &[("title", "")]),
            ];
            let mut cat = make_test_node("category", &cat_attrs, &[]);
            cat.children = items;
            node.children.push(cat);
        }
        node
    }

    #[test]
    fn borrowed_card_helpers_match_legacy_random_nodes() {
        let mut rng = ZstdFuzzRng(0x55AA_BBCC_DDEE_FF01);
        for case_idx in 0..3_000usize {
            let node = rich_test_node(&mut rng);
            let pairs: [(&str, ParsedMessage, ParsedMessage); 7] = [
                ("parse_emoji", parse_emoji(&node), parse_emoji_ref(&node)),
                ("parse_image", parse_image(&node), parse_image_ref(&node)),
                ("parse_voice", parse_voice(&node), parse_voice_ref(&node)),
                ("parse_video", parse_video(&node), parse_video_ref(&node)),
                ("build_file", build_file(&node), build_file_ref(&node)),
                (
                    "build_link",
                    build_link(&node, "link", "[链接]"),
                    build_link_ref(&node, "link", "[链接]"),
                ),
                (
                    "friend_request",
                    cards::friend_request(&node),
                    friend_request_ref(&node),
                ),
            ];
            for (label, got, expected) in pairs {
                assert_eq!(
                    six_tuple(&got),
                    six_tuple(&expected),
                    "第 {case_idx} 个随机节点 {label} 输出不一致"
                );
            }
            let got_art = cards::articles(&node).map(|m| six_tuple(&m));
            let exp_art = articles_ref(&node).map(|m| six_tuple(&m));
            assert_eq!(
                got_art, exp_art,
                "第 {case_idx} 个随机节点 articles 输出不一致"
            );
        }
    }

    fn build_500_template_cases() -> Vec<(i64, Vec<u8>)> {
        let attr_vals = [
            "",
            "0",
            "1",
            "13908",
            "75859",
            " 4096 ",
            "abc",
            "18446744073709551615",
        ];
        let elem_vals = [
            "",
            " ",
            "  标题  ",
            "标题",
            "A &amp; B",
            "wxid_abc",
            "https://example.com/a?b=1&amp;c=2",
            "第二行文字",
            "报告.pdf",
        ];
        let long_des = "长描述用于超过200字符截断测试".repeat(16);
        let mut out = Vec::with_capacity(500);

        for case_idx in 0..500usize {
            let family = case_idx % 12;
            let a0 = attr_vals[case_idx % attr_vals.len()];
            let a1 = attr_vals[(case_idx * 3 + 1) % attr_vals.len()];
            let a2 = attr_vals[(case_idx * 5 + 2) % attr_vals.len()];
            let a3 = attr_vals[(case_idx * 7 + 3) % attr_vals.len()];
            let e0 = elem_vals[(case_idx * 2) % elem_vals.len()];
            let e1 = elem_vals[(case_idx * 3 + 1) % elem_vals.len()];
            let e2 = elem_vals[(case_idx * 5 + 2) % elem_vals.len()];

            let (local_type, xml) = match family {
                0 => (
                    3i64,
                    if case_idx % 2 == 0 {
                        format!(
                            r#"<msg><img length="{a0}" hdlength="{a1}" md5="{a2}" aeskey="{a3}" cdnbigimgurl="{a0}"/></msg>"#
                        )
                    } else {
                        format!(r#"<img length="{a1}" hdlength="{a2}" md5="{a3}" aeskey="{a0}"/>"#)
                    },
                ),
                1 => (
                    47,
                    format!(
                        r#"<msg><emoji md5="{a0}" type="2" len="{a1}" width="{a2}" height="{a3}" fromusername="{a0}"/></msg>"#
                    ),
                ),
                2 => {
                    let xml = match case_idx % 3 {
                        0 => format!(
                            r#"<msg><voicemsg voicelength="{a0}" voiceformat="{a1}" aeskey="{a2}" bufid="{a3}"><voicetrans>{e0}</voicetrans></voicemsg></msg>"#
                        ),
                        1 => format!(
                            r#"<msg><voicemsg voicelength="{a1}" voicetrans="  属性转写  " voiceformat="0"/></msg>"#
                        ),
                        _ => format!(
                            r#"<msg><voicemsg voicelength="{a2}" voicetrans="  属性转写  "><voicetrans>   </voicetrans></voicemsg></msg>"#
                        ),
                    };
                    (34, xml)
                }
                3 => (
                    43,
                    format!(
                        r#"<msg><videomsg playlength="{a0}" length="{a1}" md5="{a2}" aeskey="{a3}"/></msg>"#
                    ),
                ),
                4 => (
                    42,
                    format!(
                        r#"<msg nickname="{e0}" alias="{e1}" username="{a0}" province="{e2}" city="{a1}" bigheadimgurl="http://x/0"/>"#
                    ),
                ),
                5 => {
                    let types = [
                        49i64,
                        (5i64 << 32) | 49,
                        (4i64 << 32) | 49,
                        (33i64 << 32) | 49,
                    ];
                    let lt = types[case_idx % types.len()];
                    let tvals = ["5", "4", " 5 ", "33", "57", "", "abc", "-1"];
                    let t = if case_idx % 3 != 0 {
                        if case_idx % 2 == 0 {
                            "5"
                        } else {
                            " 4 "
                        }
                    } else {
                        tvals[case_idx % tvals.len()]
                    };
                    let title = if case_idx % 7 == 0 {
                        long_des.as_str()
                    } else {
                        e0
                    };
                    let des = if case_idx % 4 == 0 {
                        long_des.as_str()
                    } else {
                        e1
                    };
                    (
                        lt,
                        format!(
                            r#"<msg><appmsg><title>{title}</title><type>{t}</type><des>{des}</des><url>https://example.com/u?a=1&amp;b=2</url></appmsg></msg>"#
                        ),
                    )
                }
                6 => {
                    let lt = if case_idx % 2 == 0 {
                        (57i64 << 32) | 49
                    } else {
                        49
                    };
                    let rtypes = ["1", "3", "43", "47", "42", "48"];
                    let rt = rtypes[case_idx % rtypes.len()];
                    let content = match case_idx % 4 {
                        0 => "刚才那句原文".to_string(),
                        1 => "  带空格的原话  ".to_string(),
                        2 => String::new(),
                        _ => "<![CDATA[<msg><title>内嵌标题</title></msg>]]>".to_string(),
                    };
                    let title = if case_idx % 5 == 0 { "" } else { e0 };
                    (
                        lt,
                        format!(
                            r#"<msg><appmsg><title>{title}</title><type>57</type><refermsg><type>{rt}</type><content>{content}</content><displayname>张三</displayname><chatusr>wxid_a</chatusr><fromusr>wxid_b</fromusr><createtime>1700000000</createtime></refermsg></appmsg></msg>"#
                        ),
                    )
                }
                7 => {
                    let children = match case_idx % 5 {
                        0 => String::new(),
                        1 => "<fromnickname>子节点昵称</fromnickname>".to_string(),
                        2 => "<fromnickname>   </fromnickname>".to_string(),
                        3 => "<fromnickname></fromnickname><fromnickname>第二昵称</fromnickname>"
                            .to_string(),
                        _ => format!("<content>{e1}</content><fromnickname>子昵称</fromnickname>"),
                    };
                    (
                        37,
                        format!(
                            r#"<msg fromnickname="属性昵称 {a0}" content="属性招呼">{children}</msg>"#
                        ),
                    )
                }
                8 => {
                    let lt = if case_idx % 2 == 0 {
                        (6i64 << 32) | 49
                    } else {
                        49
                    };
                    let fnames = [
                        "报告.pdf",
                        "archive.tar.gz",
                        "无后缀",
                        "a.",
                        "  spaced.docx  ",
                    ];
                    let fname = fnames[case_idx % fnames.len()];
                    let att = match case_idx % 4 {
                        0 => format!(
                            r#"<appattach><totallen>{a0}</totallen><filename>{fname}</filename><fileext>{e1}</fileext><md5>{a2}</md5></appattach>"#
                        ),
                        1 => {
                            format!(r#"<appattach totallen="{a1}" filename="{fname}" md5="{a3}"/>"#)
                        }
                        2 => format!(
                            r#"<appattach totallen="{a2}" md5="{a1}"><filename>   </filename></appattach>"#
                        ),
                        _ => String::new(),
                    };
                    let title = if case_idx % 3 == 0 {
                        "兜底标题.xlsx"
                    } else {
                        e2
                    };
                    (
                        lt,
                        format!(
                            r#"<msg><appmsg><title>{title}</title><type>6</type>{att}</appmsg></msg>"#
                        ),
                    )
                }
                9 => {
                    let cat_open = match case_idx % 3 {
                        0 => r#"<category name="公众号周刊">"#,
                        1 => r#"<category name="  公众号  ">"#,
                        _ => "<category>",
                    };
                    (
                        49,
                        format!(
                            r#"<msg><appmsg><type>5</type><mmreader>{cat_open}<item><title>第一篇文章 {a0}</title><digest>{e0}</digest><url>https://example.com/1</url></item><item><title></title><digest>x</digest></item></category></mmreader></appmsg></msg>"#
                        ),
                    )
                }
                10 => {
                    let inner = r#"<recordinfo><datalist count="4"><dataitem datatype="1" dataid="id_a"><sourcename>甲</sourcename><datadesc>内容</datadesc></dataitem><dataitem dataid="id_b"><datatype>8</datatype><datatype>9</datatype><dataid>子id</dataid><datatitle>文件</datatitle></dataitem><dataitem datatype=" 17 " dataid="  id_c  "><datatype> </datatype></dataitem><dataitem datatype="2"></dataitem></datalist></recordinfo>"#.to_string();
                    let record = if case_idx % 2 == 0 {
                        inner
                    } else {
                        format!("<![CDATA[{inner}]]>")
                    };
                    let lt = if case_idx % 4 < 2 {
                        19
                    } else {
                        (19i64 << 32) | 49
                    };
                    (
                        lt,
                        format!(
                            r#"<msg><appmsg><title>合并记录 {e0}</title><type>19</type><des>张三: 你好</des><recorditem>{record}</recorditem></appmsg></msg>"#
                        ),
                    )
                }
                _ => {
                    let mode = case_idx % 3;
                    if mode == 0 {
                        let bodies = [
                            "普通文本消息",
                            "#接龙\n1. 甲\n2. 乙",
                            "banana: apple",
                            "wxid_speaker:群文本",
                            "90000000001@chatroom:\n群文本2",
                            "  前导空格文本  ",
                        ];
                        (1, bodies[case_idx % bodies.len()].to_string())
                    } else if mode == 1 {
                        (
                            (124i64 << 32) | 49,
                            format!(
                                r#"<msg><appmsg><title>转账</title><type>124</type><wcpayinfo><feedesc>{e0}</feedesc><pay_memo>{e1}</pay_memo></wcpayinfo></appmsg></msg>"#
                            ),
                        )
                    } else {
                        (
                            10000,
                            format!(
                                r#"<sysmsg type="revokemsg"><revokemsg><content>"某人" 撤回了一条消息 {a0}</content><newmsgid>123</newmsgid><revoketime>1700000001</revoketime></revokemsg></sysmsg>"#
                            ),
                        )
                    }
                }
            };

            let mut bytes = xml.into_bytes();
            if case_idx % 3 == 0 {
                let mut prefixed = format!("wxid_case{case_idx}:\n").into_bytes();
                prefixed.append(&mut bytes);
                bytes = prefixed;
            }
            let payload = if case_idx % 17 == 0 {
                concat_bytes(&[&ZSTD_MAGIC, &[0xFF; 32]])
            } else if case_idx % 2 == 1 {
                zstd::stream::encode_all(bytes.as_slice(), 3).expect("模板消息压缩")
            } else {
                bytes
            };
            out.push((local_type, payload));
        }
        out
    }

    #[test]
    fn parse_message_matches_legacy_500_templates() {
        use std::collections::BTreeSet;

        let mut cases = build_500_template_cases();
        // 前 3 位固定放入未加群前缀、未压缩的纯文本，确保 kind=text 分支也被六元组对拍覆盖。
        for (idx, txt) in ["普通文本你好", "English text", "多行\n文本第二行"]
            .into_iter()
            .enumerate()
        {
            cases[idx] = (1, txt.as_bytes().to_vec());
        }
        assert_eq!(cases.len(), 500);
        let mut kinds = BTreeSet::new();
        let mut error_hits = 0usize;

        for (idx, (local_type, payload)) in cases.iter().enumerate() {
            let got = parse_message(*local_type, payload.as_slice());
            let expected = parse_message_ref(*local_type, payload.as_slice());
            assert_eq!(
                six_tuple(&got),
                six_tuple(&expected),
                "第 {idx} 个模板样例六元组不一致 local_type={local_type}"
            );
            if got.error.is_some() {
                error_hits += 1;
            }
            kinds.insert(got.kind);
        }

        for expected_kind in [
            "image",
            "emoji",
            "voice",
            "video",
            "card",
            "link",
            "quote",
            "friend_request",
            "file",
            "articles",
            "chat_record",
            "text",
        ] {
            assert!(
                kinds.contains(expected_kind),
                "500 样例应覆盖 kind={expected_kind}，实际 kinds={kinds:?}"
            );
        }
        assert!(error_hits > 0, "500 样例必须覆盖 zstd 解压失败 error 分支");
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_xml_borrowed_getters_100k() {
        let mut rng = ZstdFuzzRng(0x77AA_55CC_11EE_0022);
        let nodes: Vec<crate::xml::Node> = (0..32).map(|_| rich_test_node(&mut rng)).collect();
        for n in &nodes {
            assert_eq!(attr_u64(n, "len"), parse_u64(&n.attr("len")));
        }

        {
            let mut io = 0usize;
            let mut inew = 0usize;
            bench_pair(
                "属性数值 attr_u64(借用) vs parse_u64+attr(克隆)",
                100_000,
                || {
                    let n = &nodes[io % nodes.len()];
                    io += 1;
                    parse_u64(&n.attr("len")) as usize
                },
                || {
                    let n = &nodes[inew % nodes.len()];
                    inew += 1;
                    attr_u64(n, "len") as usize
                },
            );
        }

        {
            let mut io = 0usize;
            let mut inew = 0usize;
            bench_pair(
                "child_or_attr(分配String) vs child_or_attr_ref(借用&str)",
                100_000,
                || {
                    let n = &nodes[io % nodes.len()];
                    io += 1;
                    child_or_attr(n, "voicetrans").len()
                },
                || {
                    let n = &nodes[inew % nodes.len()];
                    inew += 1;
                    child_or_attr_ref(n, "voicetrans").len()
                },
            );
        }

        {
            let mut io = 0usize;
            let mut inew = 0usize;
            bench_pair(
                "attr(克隆String) vs attr_ref(借用Option<&str>)",
                100_000,
                || {
                    let n = &nodes[io % nodes.len()];
                    io += 1;
                    n.attr("title").len()
                },
                || {
                    let n = &nodes[inew % nodes.len()];
                    inew += 1;
                    n.attr_ref("title").map_or(0, str::len)
                },
            );
        }

        {
            let mut io = 0usize;
            let mut inew = 0usize;
            bench_pair(
                "build_link 小函数整体（新 child_trimmed 零克隆 vs 旧 child_text+clone）",
                100_000,
                || {
                    let n = &nodes[io % nodes.len()];
                    io += 1;
                    let m = build_link_ref(n, "link", "[链接]");
                    m.text.len() + m.detail.len()
                },
                || {
                    let n = &nodes[inew % nodes.len()];
                    inew += 1;
                    let m = build_link(n, "link", "[链接]");
                    m.text.len() + m.detail.len()
                },
            );
        }
    }
}
