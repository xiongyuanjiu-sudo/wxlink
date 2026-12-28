//! 从离线消息卡片中提取摘要，只保留展示字段，避免复制整段 XML。
use super::{app_display, app_sub_name, child_or_attr_ref, ParsedMessage};
use crate::xml::Node;

pub(super) fn summary(prefix: &str, name: &str, body: &str) -> String {
    match (name, body) {
        ("", "") => prefix.into(),
        ("", body) => format!("{prefix} {body}"),
        (name, "") => format!("{prefix} {name}"),
        _ if name == body => format!("{prefix} {name}"),
        _ => format!("{prefix} {name}：{body}"),
    }
}

pub(super) fn friend_request(root: &Node) -> ParsedMessage {
    let nick = child_or_attr_ref(root, "fromnickname");
    let greeting = child_or_attr_ref(root, "content");
    let mut msg = ParsedMessage::new("friend_request", summary("[好友申请]", nick, greeting));
    if !nick.is_empty() {
        msg.detail.insert("nickname".into(), nick.to_string());
    }
    msg
}

fn field<'a>(node: &'a Node, key: &str) -> &'a str {
    node.child_trimmed(key)
}

// 文本接龙仍是普通文本，保留原文和 kind，避免改变现有文本过滤行为。
pub(super) fn mark_text_chain(msg: &mut ParsedMessage) {
    let mut lines = msg.text.lines();
    if lines.next().map(str::trim_end) != Some("#接龙") {
        return;
    }
    let mut count = 0usize;
    for line in lines {
        let Some((number, entry)) = line.trim().split_once(['.', '、', '．']) else {
            continue;
        };
        if number.parse::<usize>() == Ok(count + 1) && !entry.trim().is_empty() {
            count += 1;
        }
    }
    if count > 0 {
        msg.detail.insert("chain_count".into(), count.to_string());
    }
}

pub(super) fn articles(reader: &Node) -> Option<ParsedMessage> {
    let source = reader.child("category")?.attr_ref("name").unwrap_or("");
    let mut titles = Vec::new();
    let mut articles = Vec::new();
    for item in reader
        .children
        .iter()
        .filter(|n| n.name == "category")
        .flat_map(|category| &category.children)
        .filter(|n| n.name == "item")
    {
        let title = field(item, "title");
        if title.is_empty() {
            continue;
        }
        titles.push(title);
        articles.push(serde_json::json!({"title":title, "digest":field(item,"digest"), "url":field(item,"url")}));
    }
    if titles.is_empty() {
        return None;
    }
    // 归档检索只看正文与引用，后续文章的标题也要能命中。
    let mut msg = ParsedMessage::new("articles", summary("[公众号]", source, &titles.join("；")));
    msg.detail
        .insert("item_count".into(), titles.len().to_string());
    msg.detail.insert(
        "articles_json".into(),
        serde_json::Value::Array(articles).to_string(),
    );
    if !source.is_empty() {
        msg.detail.insert("appname".into(), source.to_string());
    }
    Some(msg)
}

pub(super) fn announcement(node: &Node) -> Option<ParsedMessage> {
    let body = if node.text.trim().is_empty() {
        field(node, "content")
    } else {
        node.text.trim()
    };
    if body.is_empty() {
        return None;
    }
    Some(ParsedMessage::new(
        "announcement",
        summary("[群公告]", field(node, "title"), body),
    ))
}

pub(super) fn structured_card(app: &Node, root: &Node) -> Option<ParsedMessage> {
    if let Some(mut msg) = app
        .child("mmreader")
        .or_else(|| root.child("mmreader"))
        .and_then(articles)
    {
        let url = field(app, "url");
        if !url.is_empty() {
            msg.detail.insert("url".into(), url.into());
        }
        return Some(msg);
    }
    if let Some(card) = app
        .child("finderNameCard")
        .or_else(|| app.child("findernamecard"))
    {
        let nick = field(card, "nickname");
        if !nick.is_empty() {
            let mut msg = ParsedMessage::new(
                "finder_card",
                summary("[视频号名片]", nick, field(card, "signature")),
            );
            msg.detail.insert("nickname".into(), nick.into());
            return Some(msg);
        }
    }
    if let Some(msg) = app.child("announcement").and_then(announcement) {
        return Some(msg);
    }
    if let Some(vote) = app.child("vote") {
        let title = field(vote, "title");
        let options: Vec<_> = vote
            .children
            .iter()
            .filter(|n| n.name == "option")
            .map(|n| n.text.trim())
            .filter(|v| !v.is_empty())
            .collect();
        if !title.is_empty() && !options.is_empty() {
            let mut msg =
                ParsedMessage::new("poll", summary("[群投票]", title, &options.join("、")));
            msg.detail.insert(
                "options_json".into(),
                serde_json::json!(options).to_string(),
            );
            return Some(msg);
        }
    }
    None
}

pub(super) fn app_card(app: &Node, root: &Node, sub: i64) -> ParsedMessage {
    let mut body = field(app, "title");
    if body.is_empty() {
        body = field(app, "des");
    }
    let mut appname = app
        .child("appinfo")
        .or_else(|| root.child("appinfo"))
        .map_or("", |info| field(info, "appname"));
    let mut name = "";
    let mini_program = matches!(sub, 21 | 33 | 36 | 53 | 2000 | 2001);
    if mini_program {
        let source = field(app, "sourcedisplayname");
        if !source.is_empty() {
            appname = source;
        }
        name = appname;
    } else if sub == 63 {
        if let Some(live) = app.child("finderLive") {
            name = field(live, "nickname");
            if body.is_empty() {
                body = field(live, "desc");
            }
        }
    }
    if body.is_empty() && name.is_empty() {
        body = appname;
    }
    let mut msg = ParsedMessage::new(app_sub_name(sub), summary(app_display(sub), name, body));
    if sub == 63 && !name.is_empty() {
        msg.detail.insert("nickname".into(), name.into());
    }
    if !appname.is_empty() {
        // 小程序承载的投票与接龙保留原 kind；来源名称只作分类提示。
        if mini_program {
            let category = match appname {
                "群投票" | "微信投票" => Some("poll"),
                "群接龙" | "接龙管家" => Some("chain"),
                _ => None,
            };
            if let Some(value) = category {
                msg.detail.insert("card_category".into(), value.into());
            }
        }
        msg.detail.insert("appname".into(), appname.into());
    }
    let url = field(app, "url");
    if !url.is_empty() {
        msg.detail.insert("url".into(), url.into());
    }
    if sub != 0 {
        msg.detail.insert("sub_type".into(), sub.to_string());
    }
    msg
}

// 2000/2001 在旧快照中也表示小程序，单靠数字不能判断是支付卡片。
pub(super) fn effective_subtype(app: &Node, sub: i64) -> i64 {
    let Some(pay) = app.child("wcpayinfo") else {
        return sub;
    };
    match sub {
        2000 if !field(pay, "feedesc").is_empty() => 124,
        2001 if !field(pay, "receivertitle").is_empty()
            || !field(pay, "sendertitle").is_empty() =>
        {
            17
        }
        _ => sub,
    }
}

pub(super) fn transfer(app: &Node, sub: i64) -> ParsedMessage {
    let Some(pay) = app.child("wcpayinfo") else {
        return app_card(app, app, sub);
    };
    let amount = field(pay, "feedesc");
    let memo = field(pay, "pay_memo");
    let label = if amount.is_empty() {
        field(app, "title")
    } else {
        amount
    };
    let mut msg = ParsedMessage::new("funds", summary("[转账]", label, memo));
    msg.detail.insert("sub_type".into(), sub.to_string());
    if !amount.is_empty() {
        msg.detail.insert("amount_text".into(), amount.into());
    }
    if !memo.is_empty() {
        msg.detail.insert("memo".into(), memo.into());
    }
    msg
}

// 只展开一层，避免嵌套引用再次调用整套解析器。文字引用即便长得像 XML 也保留原文。
pub(super) fn quote_summary(kind: &str, refer: &Node) -> String {
    let node = refer.child("content");
    let content = node.map_or("", |n| n.text.trim());
    if !content.is_empty() && !content.starts_with('<') {
        return content.into();
    }
    if content.is_empty() && node.is_none_or(|n| n.children.is_empty()) {
        let title = field(refer, "title");
        if !title.is_empty() {
            return title.into();
        }
    }
    let parsed = if matches!(kind, "42" | "48" | "49") && !content.is_empty() {
        crate::xml::parse(content).ok()
    } else {
        None
    };
    let inner = parsed
        .as_ref()
        .or_else(|| node.and_then(|n| n.children.first()));
    match kind {
        "3" => "[图片]".into(),
        "34" => "[语音]".into(),
        "42" => inner.map_or_else(|| "[名片]".into(), |card| super::parse_card(card).text),
        "43" => "[视频]".into(),
        "47" => "[动画表情]".into(),
        "48" => inner.map_or_else(
            || "[位置]".into(),
            |root| super::parse_location(root.child("location").unwrap_or(root)).text,
        ),
        "49" => {
            let Some(root) = inner else {
                return "[应用]".into();
            };
            let app = root.child("appmsg").unwrap_or(root);
            let sub = field(app, "type").parse().unwrap_or(0);
            if let Some(card) = structured_card(app, root) {
                return card.text;
            }
            // 不能递归进入 parse_appmsg：引用里的引用只展示这一层标题。
            match effective_subtype(app, sub) {
                3 => super::build_music(app).text,
                6 => super::build_file(app).text,
                24 if app
                    .child("recorditem")
                    .is_some_and(|r| !super::record_items(r, 0).is_empty()) =>
                {
                    summary("[笔记]", "", field(app, "title"))
                }
                payment @ (17 | 124) => summary(app_display(payment), "", field(app, "title")),
                51 if app.child("finderFeed").is_some() => super::build_finder_feed(app).text,
                _ => app_card(app, root, sub).text,
            }
        }
        _ => content.into(),
    }
}
