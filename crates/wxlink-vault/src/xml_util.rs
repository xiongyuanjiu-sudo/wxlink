//! 微信 XML 的按名查找辅助。复用 `wxlink-message` 的容错 DOM，不引入重型解析器。

use wxlink_message::xml::Node;

pub(crate) fn child_text(node: &Node, name: &str) -> String {
    node.child(name)
        .map(|child| child.text.trim().to_string())
        .unwrap_or_default()
}

pub(crate) fn first_descendant<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    if node.name == name {
        return Some(node);
    }
    for child in &node.children {
        if let Some(found) = first_descendant(child, name) {
            return Some(found);
        }
    }
    None
}

pub(crate) fn descendants<'a>(node: &'a Node, name: &str, out: &mut Vec<&'a Node>) {
    if node.name == name {
        out.push(node);
    }
    for child in &node.children {
        descendants(child, name, out);
    }
}

pub(crate) fn parse_xml_prefix(raw: &str) -> Option<Node> {
    let raw = raw.trim_start_matches('\u{feff}').trim();
    if raw.starts_with('<') {
        return wxlink_message::xml::parse(raw).ok();
    }
    // 个别旧库会在 XML 前附带“wxid:”前缀，前缀不是正文。
    let idx = raw.find('<')?;
    if raw[..idx].trim_end().ends_with(':') {
        wxlink_message::xml::parse(&raw[idx..]).ok()
    } else {
        None
    }
}

/// 严格版 XML 前缀解析：朋友圈/收藏夹正文绝不能把截断 XML 的半截字段当完整内容返回。
pub(crate) fn parse_xml_prefix_strict(raw: &str) -> Option<Node> {
    let raw = raw.trim_start_matches('\u{feff}').trim();
    if raw.starts_with('<') {
        return wxlink_message::xml::parse_strict(raw).ok();
    }
    let idx = raw.find('<')?;
    if raw[..idx].trim_end().ends_with(':') {
        wxlink_message::xml::parse_strict(&raw[idx..]).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_xml_prefix_handles_bom_followed_by_whitespace() {
        let n = parse_xml_prefix("\u{feff}  <root><item>ok</item></root>");
        assert!(n.is_some());
    }
}
