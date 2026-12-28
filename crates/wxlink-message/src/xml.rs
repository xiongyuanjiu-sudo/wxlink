//! 消息解析使用的极简 XML DOM。
//!
//! 不用第三方 DOM 库的理由：微信的 XML 不规范（属性里带空格、
//! 有未转义字符、嵌套 XML 以文本形式存在），重型库反而难处理。
//! 这里只保留「按标签名找子节点」「取属性」「取文本」。

use std::collections::BTreeMap;

/// 一个 XML 节点。
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub name: String,
    pub attrs: BTreeMap<String, String>,
    pub children: Vec<Node>,
    pub text: String,
}

impl Node {
    /// 按名字找第一个直接子节点。
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// 按名字找子节点文本（去空白）。
    pub fn child_text(&self, name: &str) -> String {
        self.child(name)
            .map(|c| c.text.trim().to_string())
            .unwrap_or_default()
    }

    /// 借用子节点去空白后的文本（不分配），缺失或全空白时返回空串。
    pub(crate) fn child_trimmed(&self, name: &str) -> &str {
        self.child(name).map_or("", |c| c.text.trim())
    }

    /// 取属性。
    pub fn attr(&self, name: &str) -> String {
        self.attrs.get(name).cloned().unwrap_or_default()
    }

    /// 借用属性原值（不去空白）；属性不存在时返回 None，区别于值为空串的属性。
    pub(crate) fn attr_ref(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    /// 递归收集所有文本（用于兜底摘要）。
    pub fn all_text(&self) -> String {
        let mut s = self.text.clone();
        for c in &self.children {
            s.push_str(&c.all_text());
        }
        s
    }

    /// 子节点标签名列表（调试用）。
    pub fn child_names(&self) -> Vec<String> {
        self.children.iter().map(|c| c.name.clone()).collect()
    }
}

/// 最大嵌套深度。
///
/// 解析器是递归下降，而输入来自**外部消息内容**，且这段代码会跑在微信进程里。
/// 恶意构造的 `<a><a><a>…` 能打穿线程栈 —— 栈溢出是 abort，SEH 兜不住，
/// 结果就是微信进程直接消失。真实微信 XML 嵌套不超过 10 层，64 层足够宽松。
pub const MAX_DEPTH: usize = 64;

/// 单棵树允许的最大节点数（防止宽树 + 大量属性把内存吃光）。
/// 真实的合并转发消息最多几百个 dataitem，2 万节点留了足够余量。
pub const MAX_NODES: usize = 20_000;

/// 解析 XML。容错：忽略 XML 声明、注释、处理指令。
pub fn parse(xml: &str) -> Result<Node, String> {
    let mut p = Parser {
        s: xml.as_bytes(),
        i: 0,
        depth: 0,
        nodes: 0,
        strict: false,
    };
    // 跳过声明/空白
    p.skip_prolog()?;
    let root = p.parse_element()?;
    Ok(root)
}

/// 严格解析 XML：截断、标签错配、未闭合引号/注释/CDATA、根后垃圾一律报错。
///
/// 为什么收藏夹/朋友圈不能用容错 `parse`：容错版在 EOF 遇到半截标签会直接返回
/// 已累积的节点，会把截断 XML 里的片段当完整正文展示；而数据库 BLOB/TEXT 被截断
/// 时还可能残留半截 `<cdn_datakey>` 等字段，必须整条判损坏。
/// 注意正文里裸 `&`（如 `A & B`）在微信文本中常见，strict 仍原样保留而不报错。
pub fn parse_strict(xml: &str) -> Result<Node, String> {
    let bom_len = if xml.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut p = Parser {
        s: &xml.as_bytes()[bom_len..],
        i: 0,
        depth: 0,
        nodes: 0,
        strict: true,
    };
    p.skip_prolog()?;
    let root = p.parse_element()?;
    loop {
        p.skip_ws();
        if p.starts_with(b"<!--") {
            if let Some(end) = find(p.s, p.i, b"-->") {
                p.i = end + 3;
                continue;
            }
            return Err(format!("根元素后的注释未闭合，位置 {}", p.i));
        }
        break;
    }
    if p.i < p.s.len() {
        return Err(format!("根元素结束后存在多余内容，位置 {}", p.i));
    }
    Ok(root)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
    nodes: usize,
    strict: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn starts_with(&self, pat: &[u8]) -> bool {
        self.s[self.i..].starts_with(pat)
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    /// 跳过直到根节点开始（XML 声明、注释、DOCTYPE）。
    fn skip_prolog(&mut self) -> Result<(), String> {
        loop {
            self.skip_ws();
            if self.starts_with(b"<?") {
                if let Some(p) = find(self.s, self.i, b"?>") {
                    self.i = p + 2;
                } else if self.strict {
                    return Err(format!("处理指令 <? 未闭合，位置 {}", self.i));
                } else {
                    return Ok(());
                }
            } else if self.starts_with(b"<!--") {
                if let Some(p) = find(self.s, self.i, b"-->") {
                    self.i = p + 3;
                } else if self.strict {
                    return Err(format!("注释未闭合，位置 {}", self.i));
                } else {
                    return Ok(());
                }
            } else if self.starts_with(b"<!") {
                if let Some(p) = find(self.s, self.i, b">") {
                    self.i = p + 1;
                } else if self.strict {
                    return Err(format!("<! 声明未闭合，位置 {}", self.i));
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }
    }

    fn parse_element(&mut self) -> Result<Node, String> {
        // 两道资源闸门必须在递归之前检查：一旦真的递归下去就晚了。
        if self.depth >= MAX_DEPTH {
            return Err(format!("XML 嵌套超过 {MAX_DEPTH} 层，位置 {}", self.i));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(format!("XML 节点数超过 {MAX_NODES}，位置 {}", self.i));
        }
        if self.peek() != Some(b'<') {
            return Err(format!("期望 <，位置 {}", self.i));
        }
        self.i += 1;
        self.depth += 1;

        let name = self.read_name();
        if name.is_empty() {
            return Err(format!("标签名为空，位置 {}", self.i));
        }

        let mut node = Node {
            name,
            ..Default::default()
        };

        // 属性
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'/') => {
                    // 自闭合
                    if self.starts_with(b"/>") {
                        self.i += 2;
                        self.depth -= 1;
                        return Ok(node);
                    }
                    if self.strict {
                        return Err(format!("属性区 / 后应为 >，位置 {}", self.i));
                    }
                    self.i += 1;
                }
                Some(b'>') => {
                    self.i += 1;
                    break;
                }
                Some(_) => {
                    let k = self.read_name();
                    if k.is_empty() {
                        if self.strict {
                            return Err(format!("属性名位置存在非法字符，位置 {}", self.i));
                        }
                        self.i += 1;
                        continue;
                    }
                    self.skip_ws();
                    let mut v = String::new();
                    if self.peek() == Some(b'=') {
                        self.i += 1;
                        self.skip_ws();
                        v = self.read_attr_value()?;
                    }
                    node.attrs.insert(k, v);
                }
                None => return Err(format!("属性区意外结束，位置 {}", self.i)),
            }
        }

        // 内容
        loop {
            if self.i >= self.s.len() {
                self.depth -= 1;
                if self.strict {
                    return Err(format!(
                        "元素 <{}> 在 EOF 前未闭合，位置 {}",
                        short_name(&node.name),
                        self.i
                    ));
                }
                return Ok(node);
            }
            if self.starts_with(b"</") {
                self.i += 2;
                let close_pos = self.i - 2;
                let close_name = self.read_name();
                if self.strict {
                    if close_name != node.name {
                        return Err(format!(
                            "闭合标签不匹配：期望 </{}>，得到 </{}>，位置 {}",
                            short_name(&node.name),
                            short_name(&close_name),
                            close_pos
                        ));
                    }
                    self.skip_ws();
                    if self.peek() != Some(b'>') {
                        return Err(format!(
                            "闭合标签 </{}> 缺少 >，位置 {}",
                            short_name(&node.name),
                            self.i
                        ));
                    }
                    self.i += 1;
                    self.depth -= 1;
                    return Ok(node);
                }
                if let Some(p) = find(self.s, self.i, b">") {
                    self.i = p + 1;
                }
                self.depth -= 1;
                return Ok(node);
            }
            if self.starts_with(b"<!--") {
                if let Some(p) = find(self.s, self.i, b"-->") {
                    self.i = p + 3;
                    continue;
                }
                self.depth -= 1;
                if self.strict {
                    return Err(format!("注释未闭合，位置 {}", self.i));
                }
                return Ok(node);
            }
            if self.starts_with(b"<![CDATA[") {
                self.i += 9;
                if let Some(p) = find(self.s, self.i, b"]]>") {
                    node.text
                        .push_str(&String::from_utf8_lossy(&self.s[self.i..p]));
                    self.i = p + 3;
                    continue;
                }
                self.depth -= 1;
                if self.strict {
                    return Err(format!("CDATA 未闭合，位置 {}", self.i));
                }
                return Ok(node);
            }
            if self.peek() == Some(b'<') {
                {
                    let c = self.parse_element()?;
                    node.children.push(c)
                }
                continue;
            }
            // 文本
            let start = self.i;
            while let Some(c) = self.peek() {
                if c == b'<' {
                    break;
                }
                self.i += 1;
            }
            // 直接对原始字节单遍解码追加到 node.text：无 `&` 时 lossy 借用结果直接 push_str，
            // 不再先 into_owned 再克隆一份一模一样的中间 String。
            if self.strict {
                unescape_strict_into(&mut node.text, &self.s[start..self.i]);
            } else {
                unescape_into(&mut node.text, &self.s[start..self.i]);
            }
        }
    }

    fn read_name(&mut self) -> String {
        let start = self.i;
        while let Some(c) = self.peek() {
            let ok = c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b':' || c == b'.';
            if ok {
                self.i += 1;
            } else {
                break;
            }
        }
        String::from_utf8_lossy(&self.s[start..self.i]).into_owned()
    }

    fn read_attr_value(&mut self) -> Result<String, String> {
        let quote = match self.peek() {
            Some(q @ (b'"' | b'\'')) => {
                self.i += 1;
                q
            }
            _ => {
                // 无引号
                let start = self.i;
                while let Some(c) = self.peek() {
                    if c.is_ascii_whitespace() || c == b'>' || c == b'/' {
                        break;
                    }
                    self.i += 1;
                }
                return Ok(String::from_utf8_lossy(&self.s[start..self.i]).into_owned());
            }
        };
        let start = self.i;
        while let Some(c) = self.peek() {
            if c == quote {
                // 只分配一次结果 String 直写解码；非 strict 引号未闭合的回退分支保持原行为不解码实体。
                let raw = &self.s[start..self.i];
                let mut v = String::with_capacity(raw.len());
                if self.strict {
                    unescape_strict_into(&mut v, raw);
                } else {
                    unescape_into(&mut v, raw);
                }
                self.i += 1;
                return Ok(v);
            }
            self.i += 1;
        }
        if self.strict {
            return Err(format!("属性值引号未闭合，起始位置 {start}"));
        }
        Ok(String::from_utf8_lossy(&self.s[start..self.i]).into_owned())
    }
}

fn short_name(name: &str) -> String {
    name.chars().take(32).collect()
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// 把 `raw` 中的 XML 实体解码后追加到 `out`。
///
/// 为什么无 `&` 分支不先建 String：合法 UTF-8 下 `from_utf8_lossy` 返回 Borrowed，
/// 直接 `push_str` 零额外分配；字节串不含 `0x26` 时，U+FFFD 替换符（EF BF BD）也不会引入 `&`。
pub(crate) fn unescape_into(out: &mut String, raw: &[u8]) {
    if !raw.contains(&b'&') {
        out.push_str(&String::from_utf8_lossy(raw));
        return;
    }
    let s = String::from_utf8_lossy(raw);
    unescape_str_into(out, &s);
}

/// 借用优先的 `&str` 解码入口：无 `&` 直接返回原借用，有 `&` 只分配一次结果 String。
pub(crate) fn unescape_cow(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('&') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    unescape_str_into(&mut out, s);
    std::borrow::Cow::Owned(out)
}

/// 单遍从左到右消费原文，与「`&lt;`..`&#39;` 依次替换、`&amp;` 最后替换」的 6 连链等价。
///
/// 为什么单遍不会漏配也不会二次展开：前 5 个实体替换出的字符只有 `<`、`>`、`"`、`'`，
/// 既不含 `&`，也不出现在任何实体 token 内部（token 主体只有字母、`#`、`;`），所以替换点
/// 两侧拼不出新实体；而 `&amp;` 在原链最后才替换，单遍把它输出的 `&` 留在已写出区不回扫，
/// `&amp;lt;` 在两边都解成字面 `&lt;` 而不是 `<`。游标只跨 ASCII 字节推进，`rest` 始终是合法 UTF-8 切片。
fn unescape_str_into(out: &mut String, s: &str) {
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some((consumed, rep)) = entity_at(tail.as_bytes()) {
            out.push_str(rep);
            rest = &tail[consumed..];
        } else {
            // 未命中任何已知实体时只原样输出 `&` 并前进 1 字节，后续字节继续参与扫描。
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
}

/// 6 个实体两两互不为前缀，按固定顺序匹配 `starts_with` 得到唯一结果。
fn entity_at(b: &[u8]) -> Option<(usize, &'static str)> {
    if b.starts_with(b"&lt;") {
        Some((4, "<"))
    } else if b.starts_with(b"&gt;") {
        Some((4, ">"))
    } else if b.starts_with(b"&quot;") {
        Some((6, "\""))
    } else if b.starts_with(b"&apos;") {
        Some((6, "'"))
    } else if b.starts_with(b"&#39;") {
        Some((5, "'"))
    } else if b.starts_with(b"&amp;") {
        Some((5, "&"))
    } else {
        None
    }
}

/// strict 模式专用实体解码：在 6 个原有实体之外补十/十六进制数字字符引用。
/// 不改 `unescape_into`/`unescape_cow`，避免影响消息解析的既有字节级 fuzz 契约。
fn unescape_strict_into(out: &mut String, raw: &[u8]) {
    if !raw.contains(&b'&') {
        out.push_str(&String::from_utf8_lossy(raw));
        return;
    }
    let s = String::from_utf8_lossy(raw);
    let mut rest = s.as_ref();
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some((consumed, rep)) = entity_at(tail.as_bytes()) {
            out.push_str(rep);
            rest = &tail[consumed..];
        } else if let Some((consumed, ch)) = numeric_entity_at(tail.as_bytes()) {
            out.push(ch);
            rest = &tail[consumed..];
        } else {
            // 未闭合、未知或非法码点只原样输出 `&` 并前进 1 字节，剩余 `#...;` 无 `&` 自然原样保留；
            // 游标按 ASCII `&` 的 1 字节推进，始终是合法 UTF-8 边界，也不会反复全串找 `;` 造成 O(n²)。
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
}

fn numeric_entity_at(b: &[u8]) -> Option<(usize, char)> {
    if !b.starts_with(b"&#") {
        return None;
    }
    let mut idx = 2;
    let radix: u32 = match b.get(idx) {
        Some(b'x' | b'X') => {
            idx += 1;
            16
        }
        _ => 10,
    };
    let digits_start = idx;
    let mut value: u32 = 0;
    let mut overflow = false;
    while let Some(&c) = b.get(idx) {
        let d = match (radix, c) {
            (16, b'0'..=b'9') => (c - b'0') as u32,
            (16, b'a'..=b'f') => (c - b'a' + 10) as u32,
            (16, b'A'..=b'F') => (c - b'A' + 10) as u32,
            (10, b'0'..=b'9') => (c - b'0') as u32,
            _ => break,
        };
        match value.checked_mul(radix).and_then(|v| v.checked_add(d)) {
            Some(v) => value = v,
            None => overflow = true,
        }
        idx += 1;
    }
    // 排除 NUL(0)：C 字符串/Windows 文本接口遇到内嵌 NUL 会截断后续内容。
    if idx == digits_start || b.get(idx) != Some(&b';') || overflow || value == 0 {
        return None;
    }
    char::from_u32(value).map(|ch| (idx + 1, ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prolog_attrs_cdata_and_nested_children() {
        let raw = r#"<?xml version="1.0" encoding="utf-8"?>
<!-- comment -->
<msg from='alice' count="2">
  <title>A &amp; B &lt;test&gt;</title>
  <appmsg appid="wx123">
    <des><![CDATA[第一行<不是标签> & 保留原文]]></des>
    <selfclose flag="1" />
  </appmsg>
</msg>"#;
        let root = parse(raw).expect("有效微信 XML 应当解析成功");
        assert_eq!(root.name, "msg");
        assert_eq!(root.attr("from"), "alice");
        assert_eq!(root.attr("count"), "2");
        assert_eq!(root.child_text("title"), "A & B <test>");
        let app = root.child("appmsg").expect("应包含 appmsg");
        assert_eq!(app.attr("appid"), "wx123");
        assert_eq!(app.child_text("des"), "第一行<不是标签> & 保留原文");
        assert_eq!(app.child("selfclose").unwrap().attr("flag"), "1");
    }

    #[test]
    fn rejects_empty_or_non_xml_input() {
        assert!(parse("").is_err());
        assert!(parse("plain text without root").is_err());
    }

    #[test]
    fn rejects_deep_nesting_before_stack_overflow() {
        // 20 万层如果直接递归会打穿线程栈；必须在 MAX_DEPTH 处拒绝。
        let deep = format!("{}{}", "<a>".repeat(200_000), "</a>".repeat(200_000));
        let err = parse(&deep).expect_err("深层嵌套必须被拒绝");
        assert!(err.contains("嵌套"), "错误信息要说明是深度限制: {err}");

        // 边界：恰好 MAX_DEPTH 层应当通过
        let ok_depth = format!(
            "{}<leaf/>{}",
            "<a>".repeat(MAX_DEPTH - 1),
            "</a>".repeat(MAX_DEPTH - 1)
        );
        assert!(parse(&ok_depth).is_ok(), "MAX_DEPTH 以内不应误杀正常消息");
    }

    #[test]
    fn rejects_too_many_nodes() {
        let wide = format!("<root>{}</root>", "<i/>".repeat(MAX_NODES + 1));
        let err = parse(&wide).expect_err("节点数超限必须被拒绝");
        assert!(err.contains("节点数"), "错误信息要说明是节点上限: {err}");
    }

    fn legacy_unescape_ref(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
    }

    struct XorShift64(u64);

    impl XorShift64 {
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

    #[test]
    fn unescape_single_pass_matches_legacy_30k_fuzz() {
        let pool: &[&str] = &[
            "&", ";", "&amp;", "&amp;lt;", "&lt", "&lt;", "&gt;", "&gt", "&quot;", "&quot",
            "&apos;", "&apos", "&#39;", "&#39", "&#", "39", "l", "t", "q", "a", "m", "p", "s", "r",
            "o", "u", "e", "#", "3", "9", "<", ">", "'", "\"", " ", "中", "🦀",
        ];
        let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);

        for case_idx in 0..2_000 {
            let n = 1 + rng.below(40);
            let mut input = String::new();
            for _ in 0..n {
                input.push_str(pool[rng.below(pool.len())]);
            }
            let expected = legacy_unescape_ref(&input);

            let mut got = String::new();
            unescape_into(&mut got, input.as_bytes());
            assert_eq!(
                got, expected,
                "第 {case_idx} 组单遍 unescape_into 与旧 6 连链不等价: {input:?}"
            );

            let mut appended = String::from("HEAD|");
            unescape_into(&mut appended, input.as_bytes());
            assert_eq!(
                appended,
                format!("HEAD|{expected}"),
                "第 {case_idx} 组追加到非空缓冲结果不一致"
            );

            let cow = unescape_cow(&input);
            assert_eq!(
                cow.as_ref(),
                expected.as_str(),
                "第 {case_idx} 组 unescape_cow 内容不一致: {input:?}"
            );
            assert_eq!(
                matches!(cow, std::borrow::Cow::Borrowed(_)),
                !input.contains('&'),
                "第 {case_idx} 组无 & 才允许 Borrowed"
            );
        }

        // 覆盖非法 UTF-8 与 & 交错：lossy 替换符插入后会不会拼出新实体必须与旧实现逐字节一致。
        let byte_pool: &[u8] = &[
            0xFF, 0xFE, 0xC3, 0x28, 0xE2, 0x82, b'&', b';', b'l', b't', b'a', b'm', b'p', b'#',
            b'3', b'9', b' ', 0x00,
        ];
        for _ in 0..2_000 {
            let n = 1 + rng.below(30);
            let mut raw = Vec::with_capacity(n);
            for _ in 0..n {
                raw.push(byte_pool[rng.below(byte_pool.len())]);
            }
            let lossy = String::from_utf8_lossy(&raw);
            let expected = legacy_unescape_ref(&lossy);
            let mut got = String::new();
            unescape_into(&mut got, &raw);
            assert_eq!(got, expected, "非法 UTF-8 输入 {raw:?} 解码结果不一致");
        }
    }

    #[test]
    fn parser_text_and_attr_entities_match_legacy_bytes() {
        let raw_xml = "<msg a=\"&amp;lt;&lt;&gt;&quot;&apos;&#39;&amp;\" u=&lt;><t>x&amp;y&lt;z&gt;&amp;lt;</t></msg>";
        let root = parse(raw_xml).expect("测试 XML 应解析成功");
        assert_eq!(
            root.attr("a"),
            legacy_unescape_ref("&amp;lt;&lt;&gt;&quot;&apos;&#39;&amp;")
        );
        // 无引号属性历史上不经过 unescape，保持原行为不变。
        assert_eq!(root.attr("u"), "&lt;");
        let t = root.child("t").expect("应有 t 子节点");
        assert_eq!(t.text, legacy_unescape_ref("x&amp;y&lt;z&gt;&amp;lt;"));
    }

    #[test]
    fn borrowed_getters_match_owned_getters_without_trimming_attrs() {
        let root = parse(
            r#"<msg raw="  42  " empty="" flag><title>  标题  </title><title>第二个</title><blank>   </blank></msg>"#,
        )
        .expect("测试 XML 应解析成功");
        assert_eq!(root.attr_ref("raw"), Some("  42  "));
        assert_eq!(
            root.attr_ref("raw").unwrap_or(""),
            root.attr("raw").as_str()
        );
        assert_eq!(root.attr_ref("empty"), Some(""));
        assert_eq!(root.attr_ref("flag"), Some(""));
        assert_eq!(root.attr_ref("missing"), None);
        assert_eq!(
            root.attr_ref("missing").unwrap_or(""),
            root.attr("missing").as_str()
        );
        assert_eq!(root.child_trimmed("title"), "标题");
        assert_eq!(
            root.child_trimmed("title"),
            root.child_text("title").as_str()
        );
        assert_eq!(root.child_trimmed("blank"), "");
        assert_eq!(root.child_trimmed("missing"), "");
        assert_eq!(
            root.child_trimmed("missing"),
            root.child_text("missing").as_str()
        );
    }

    #[test]
    fn strict_rejects_truncated_and_mismatched_inputs_while_parse_stays_lenient() {
        let cases = [
            "<a>",
            "<a><b></b>",
            "<a><b></a>",
            "<a></b>",
            "<a></a",
            "<a></a extra>",
            "<a></a/>",
            "<a / >",
            "<a><![CDATA[abc</a>",
            "<a><!-- abc</a>",
            "<?xml version=\"1.0\"?><a>",
            "<a/><b/>",
            "<a/>trailing",
            "<a/></a>",
            "<a/><!-- unclosed",
        ];
        for raw in cases {
            let err = parse_strict(raw).expect_err(&format!("strict 应拒绝: {raw:?}"));
            assert!(!err.is_empty(), "错误信息不能为空: {raw:?}");
            assert!(
                parse(raw).is_ok(),
                "容错 parse 必须保持原行为返回 Ok: {raw:?}"
            );
        }
        assert_eq!(parse("<a></b>").map(|n| n.name), Ok("a".to_string()));
        // 属性引号未闭合在容错版同样报属性区意外结束，strict 也必须拒绝。
        assert!(parse_strict("<a x=\"1></a>").is_err());
        assert!(parse_strict("<a x='1></a>").is_err());
        assert!(parse_strict("<a x=\"unterminated").is_err());
        assert!(parse_strict("<a x=1/").is_err());
        // 未闭合 prolog 在容错版同样会落到标签名为空的报错分支，strict 也必须拒绝。
        assert!(parse_strict("<!-- prolog <a/>").is_err());
        assert!(parse_strict("<!DOCTYPE a <a/>").is_err());
    }

    #[test]
    fn strict_accepts_bom_prolog_whitespace_and_trailing_comments() {
        let raw = "\u{feff} \r\n<?xml version=\"1.0\"?>\n<!--c1--><!DOCTYPE favitem>\n<favitem a=\"1\"><x/>文本</favitem >  <!-- tail -->\n";
        let root = parse_strict(raw).expect("BOM + 声明 + 尾部注释应合法");
        assert_eq!(root.name, "favitem");
        assert_eq!(root.child_text("x"), "");
        assert!(root.text.contains("文本"));
        assert!(parse_strict("\u{feff}").is_err());
        assert!(parse_strict("   ").is_err());
        assert!(parse_strict("plain").is_err());
    }

    #[test]
    fn strict_decodes_numeric_entities_and_keeps_invalid_or_bare_ampersand() {
        let raw = r##"<r a="&#10;&#x20;&#X4E2D;&#x1F600;">&#10;&#x4E2D;&#x1F600;|&#39;|&#0;|&#xD800;|&#xDFFF;|&#x110000;|&#99999999999999999999;|&#xZZ;|&#12|&foo;|a & b|&amp;lt;|&#38;#10;</r>"##;
        let root = parse_strict(raw).expect("裸 & 与非法实体不应导致 strict 报错");
        let expected = "\n中😀|'|&#0;|&#xD800;|&#xDFFF;|&#x110000;|&#99999999999999999999;|&#xZZ;|&#12|&foo;|a & b|&lt;|&#10;";
        assert_eq!(root.text, expected);
        assert_eq!(root.attr("a"), "\n 中😀");

        // 非 strict 不额外解码数字实体（除原有 &#39;）。
        let legacy = parse("<r>&#10;&#x4E2D;&amp;lt;</r>").expect("parse 成功");
        assert_eq!(legacy.text, "&#10;&#x4E2D;&lt;");
    }

    #[test]
    fn strict_enforces_depth_and_node_limits_without_leaking_body() {
        let deep = format!(
            "{}{}",
            "<a>".repeat(MAX_DEPTH + 1),
            "</a>".repeat(MAX_DEPTH + 1)
        );
        assert!(parse_strict(&deep).is_err());
        let ok_depth = format!(
            "{}<leaf/>{}",
            "<a>".repeat(MAX_DEPTH - 1),
            "</a>".repeat(MAX_DEPTH - 1)
        );
        assert!(parse_strict(&ok_depth).is_ok());
        let wide = format!("<root>{}</root>", "<i/>".repeat(MAX_NODES + 1));
        assert!(parse_strict(&wide).is_err());

        let secret = "VERY_SECRET_BODY_TEXT_987654";
        let err = parse_strict(&format!("<a>{secret}</b>")).expect_err("错配应报错");
        assert!(!err.contains(secret), "错误信息不得泄露正文: {err}");
        let err2 = parse_strict(&format!("<a><b>{secret}")).expect_err("EOF 截断应报错");
        assert!(!err2.contains(secret), "EOF 错误不得泄露正文: {err2}");
    }
}
