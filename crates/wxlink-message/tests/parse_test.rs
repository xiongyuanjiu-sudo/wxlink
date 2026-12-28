//! 解析器单测 —— 用真实抓到的微信消息形态。
//!
//! 这些用例的输入来自实测 dump，不是编造的；末尾附确定性伪随机变异冒烟，
//! 确保外部输入不会把运行在微信进程里的解析器撞出 panic（`WXLINK_FUZZ_ITERS` 可调迭代数）。

use wxlink_message::group::parse_room_ext_buffer_nicks;
use wxlink_message::parse::{
    self, debug_dump, parse_atuserlist, parse_message, parse_message_with_sender,
};
use wxlink_message::xml;

/// 构造 zstd 压缩后的字节（模拟微信里的存储形态）。
fn zstd(raw: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(raw, 3).expect("zstd compress")
}

#[test]
fn text_message_is_plain_utf8() {
    let p = parse_message(1, "你好，世界".as_bytes());
    assert_eq!(p.kind, "text");
    assert_eq!(p.text, "你好，世界");
    assert!(p.error.is_none());
}

/// ★ 文本消息也可能是 zstd 压缩的 —— 必须解压，不能当明文。
///
/// # 回归背景（2026-11-11 用户看到 bot 发出乱码）
///
/// 微信的 WCDB 会把**较长的文本**压缩后存进 `message_content`，
/// 此时列类型变成 BLOB、内容是 zstd 流。
///
/// 旧代码 `if local_type == 1 { 直接 UTF-8 解码 }`，于是魔数
/// `28 B5 2F FD` 被 lossy 解码成 `(�/� `（两个 U+FFFD），
/// 后面全是二进制噪音。用户看到的就是 bot 在群里发乱码。
///
/// 实测：三个群 1235 条文本消息里 62 条是压缩存储。
#[test]
fn text_message_may_be_zstd_compressed() {
    let p = parse_message(1, &zstd("这条消息被微信压缩过".as_bytes()));
    assert_eq!(p.kind, "text");
    assert_eq!(p.text, "这条消息被微信压缩过");
    assert!(
        !p.text.contains('\u{FFFD}'),
        "不能有替换字符（那说明没解压就做 UTF-8 解码）: {:?}",
        p.text
    );
}

/// 压缩过的**群消息**：要先解压，再剥 `wxid:\n` 前缀。
///
/// 顺序反了会怎样：压缩流里找不到可读前缀 -> 前缀留在正文里，
/// 而且整条内容是二进制噪音。
#[test]
fn zstd_text_with_group_prefix_is_decompressed_then_stripped() {
    let raw = "wxid_abc123:\n今天几点集合";
    let p = parse_message(1, &zstd(raw.as_bytes()));
    assert_eq!(p.text, "今天几点集合");
    assert_eq!(p.group_sender.as_deref(), Some("wxid_abc123"));
}
#[test]
fn emoji_message_is_zstd_xml() {
    // 实测原样：id=4 type=47
    let xml = r#"<?xml version="1.0"?><msg><emoji md5="ea7be9f5237cb43ebf42b9e1d0e60a14" type="2" len="13908" width="300" height="291"/><gameext type="0" content="0"/></msg>"#;
    let p = parse_message(47, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "emoji");
    assert!(p.text.contains("13.6KB"), "got: {}", p.text);
    assert_eq!(
        p.detail.get("md5").map(|s| s.as_str()),
        Some("ea7be9f5237cb43ebf42b9e1d0e60a14")
    );
}

#[test]
fn image_message() {
    let xml = r#"<?xml version="1.0"?><msg><img hdlength="297390" length="75859" cdnbigimgurl="305f0201" cdnmidimgurl="abcd" aeskey="1234"/></msg>"#;
    let p = parse_message(3, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "image");
    assert!(p.text.contains("74.1KB"), "got: {}", p.text);
}

#[test]
fn quote_message() {
    // 实测原样：id=1，注意 XML 头后面有换行 —— 这是踩过的坑
    let xml = "<?xml version=\"1.0\"?>\n<msg>\n\t<appmsg appid=\"\" sdkver=\"0\">\n\t\t<title>k3.1你好像忘记开了</title>\n\t\t<type>57</type>\n\t\t<appattach>\n\t\t\t<totallen>0</totallen>\n\t\t\t<filename />\n\t\t</appattach>\n\t\t<refermsg>\n\t\t\t<content>原始内容</content>\n\t\t\t<displayname>小岚</displayname>\n\t\t\t<type>1</type>\n\t\t</refermsg>\n\t</appmsg>\n</msg>";
    let p = parse_message(244813135921, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "quote");
    assert!(p.text.contains("小岚"), "got: {}", p.text);
    assert!(p.text.contains("k3.1你好像忘记开了"), "got: {}", p.text);
    // appattach 是空的，不能被误判成文件
    assert_ne!(p.kind, "file");
}

#[test]
fn real_file_is_not_mistaken_for_quote() {
    let xml = r#"<msg><appmsg><title>团队日志.xlsx</title><type>6</type><appattach><totallen>27340</totallen><filename>团队日志.xlsx</filename></appattach></appmsg></msg>"#;
    let p = parse_message(49, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "file");
    assert!(p.text.contains("团队日志.xlsx"), "got: {}", p.text);
    assert!(p.text.contains("26.7KB"), "got: {}", p.text);
}

#[test]
fn link_message() {
    let xml = r#"<msg><appmsg><title>某个网页</title><type>5</type><url>https://example.com</url></appmsg></msg>"#;
    let p = parse_message(49, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "link");
    assert!(p.text.contains("某个网页"), "got: {}", p.text);
}

#[test]
fn broken_zstd_reports_error_not_empty() {
    // magic 对但内容是坏的
    let mut bad = vec![0x28, 0xB5, 0x2F, 0xFD];
    bad.extend_from_slice(&[0xFF; 32]);
    let p = parse_message(47, &bad);
    assert!(p.error.is_some(), "应该报告错误而不是静默返回空");
    assert!(!p.text.is_empty(), "text 不应为空");
}

#[test]
fn unknown_type_still_gives_something() {
    let xml = r#"<msg><weird>一些内容</weird></msg>"#;
    let p = parse_message(9999, &zstd(xml.as_bytes()));
    assert!(p.error.is_some());
    assert!(!p.text.is_empty());
}

#[test]
fn xml_with_newline_after_declaration() {
    // 这个 bug 曾让一条引用消息解析不出来
    let xml = "<?xml version=\"1.0\"?>\n\n  <msg><appmsg><title>T</title></appmsg></msg>";
    let p = parse_message(49, &zstd(xml.as_bytes()));
    assert!(p.error.is_none(), "换行不该导致解析失败: {:?}", p.error);
}
// ==================== 群前缀 ====================

/// 实测原样：群聊里的图片（message_3.db 抓到的真实字节解压形态）。
#[test]
fn group_prefix_is_stripped_from_image() {
    let xml = "wxid_fixturepeer:\n<msg><img aeskey=\"9538b33c\" length=\"12345\"/></msg>";
    let p = parse_message(3, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "image", "群前缀不该让图片解析失败: {:?}", p.error);
    assert_eq!(p.group_sender.as_deref(), Some("wxid_fixturepeer"));
    assert!(p.error.is_none());
}

#[test]
fn group_prefix_with_chatroom_id() {
    let xml = "90000000005@chatroom:\n<msg><img length=\"100\"/></msg>";
    let p = parse_message(3, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "image");
    assert_eq!(p.group_sender.as_deref(), Some("90000000005@chatroom"));
}

#[test]
fn group_prefix_without_newline() {
    // 实测少数情况冒号后直接跟 <?xml
    let xml = "wxid_abc123:<msg><img length=\"100\"/></msg>";
    let p = parse_message(3, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "image", "无换行前缀也要能剥: {:?}", p.error);
}

/// 文本消息的群前缀（**宽松版**）。
#[test]
fn group_prefix_is_stripped_from_text() {
    // 实测：群里的文本就是 "wxid_xxx:\n666"
    let p = parse_message(1, b"wxid_demosender:\n666");
    assert_eq!(p.kind, "text");
    assert_eq!(p.text, "666");
    assert_eq!(p.group_sender.as_deref(), Some("wxid_demosender"));
}

#[test]
fn ordinary_text_is_not_mistaken_for_prefix() {
    // 普通聊天内容不能被误切
    for s in ["你好", "abc: hi", "https://example.com", "12:30 开会"] {
        let p = parse_message(1, s.as_bytes());
        assert_eq!(p.text, s, "不该剥掉: {s}");
        assert!(p.group_sender.is_none(), "不该识别出前缀: {s}");
    }
}

/// 真机互通群场景（2026-12-24，群名/坐标/ID 已脱敏为合成值）：企业微信互通成员 id 是 `数字@openim`，
/// 不在旧 `looks_like_wxid` 白名单里，导致 4000 多张图片全显示成原始 XML。
#[test]
fn openim_group_prefix_is_stripped_without_known_sender() {
    let text = "90000000000000001@openim:大家上午好，今日客服在线时间：11:00-21:00";
    let p = parse_message(1, text.as_bytes());
    assert_eq!(p.kind, "text");
    assert_eq!(p.text, "大家上午好，今日客服在线时间：11:00-21:00");
    assert_eq!(
        p.group_sender.as_deref(),
        Some("90000000000000001@openim"),
        "openim 前缀要剥出 group_sender"
    );

    // 图片 XML 冒号后直接跟 `<?xml`
    let img = r#"90000000000000001@openim:<?xml version="1.0"?><msg><img aeskey="abc" length="99500" md5="6a57"/></msg>"#;
    let p = parse_message(3, &zstd(img.as_bytes()));
    assert_eq!(p.kind, "image");
    assert!(
        p.text.starts_with("[图片"),
        "图片必须解析成摘要而不是 XML: {}",
        p.text
    );
    assert_eq!(p.group_sender.as_deref(), Some("90000000000000001@openim"));

    // 位置消息 `id:<msg>`（无 <?xml 头）
    let loc = r#"90000000000000001@openim:<msg><location x="30.00" y="120.00" label="示例公园东门" poiname="示例公园"/></msg>"#;
    let p = parse_message(48, loc.as_bytes());
    assert_eq!(p.kind, "location");
    assert!(
        p.text.contains("示例") || p.text.contains("公园"),
        "位置摘要: {}",
        p.text
    );
    assert_eq!(p.group_sender.as_deref(), Some("90000000000000001@openim"));
}

/// 自定义微信号（非 `wxid_` 开头）前缀：有 Name2Id `known_sender` 时精确剥，
/// 无 `known_sender` 时也能在收紧的 alias 规则下剥；正文本身像 `单词:` 时不能误切。
#[test]
fn custom_alias_group_prefix_uses_known_sender_and_stays_safe() {
    let raw = "demo_user_wx1:不懂就问：t是t7吗[疑问]";
    let p = parse_message_with_sender(1, raw.as_bytes(), Some("demo_user_wx1"));
    assert_eq!(p.text, "不懂就问：t是t7吗[疑问]");
    assert_eq!(p.group_sender.as_deref(), Some("demo_user_wx1"));

    // 无 known_sender 时的启发式兜底
    let p2 = parse_message(1, raw.as_bytes());
    assert_eq!(p2.text, "不懂就问：t是t7吗[疑问]");
    assert_eq!(p2.group_sender.as_deref(), Some("demo_user_wx1"));

    // 自定义微信号发的引用 XML（local_type 高 32 位 = 57）
    let quote = r#"demo_user_wx1:<?xml version="1.0"?><msg><appmsg><title>666</title><type>57</type><refermsg><content>原话</content><fromusername>wxid_a</fromusername></refermsg></appmsg></msg>"#;
    let p3 = parse_message_with_sender(244_813_135_921, quote.as_bytes(), Some("demo_user_wx1"));
    assert_eq!(p3.group_sender.as_deref(), Some("demo_user_wx1"));
    assert!(p3.text.contains("666"), "引用要解析成标题摘要: {}", p3.text);
    assert!(p3.error.is_none());

    // 已知发送者是 wxid_bob，正文却手打 `banana:你好` 或提及别人微信号：不许切正文，也不许认错人
    for body in ["banana:你好", "demo_qq_0012: 这个吗", "Title: 说明"] {
        let p4 = parse_message_with_sender(1, body.as_bytes(), Some("wxid_bob"));
        assert_eq!(p4.text, body, "known_sender 不匹配时不能切正文: {body}");
        assert!(p4.group_sender.is_none());
    }

    // known_sender 是群 id（real_sender_id 指向群本身）时，允许 alias 兜底挖出真实发言成员
    let p5 = parse_message_with_sender(1, raw.as_bytes(), Some("90000000011@chatroom"));
    assert_eq!(p5.text, "不懂就问：t是t7吗[疑问]");
    assert_eq!(p5.group_sender.as_deref(), Some("demo_user_wx1"));

    // 正文自带前导空格时只剥前缀，保留正文空格
    let p6 = parse_message_with_sender(
        1,
        "90000000000000001@openim:  大家上午好".as_bytes(),
        Some("90000000000000001@openim"),
    );
    assert_eq!(p6.text, "  大家上午好");
}

// ==================== 系统消息 ====================

/// 实测原样：撤回消息。之前 6 条全解析失败。
#[test]
fn revoke_message() {
    let xml = r#"<?xml version="1.0"?><sysmsg type="revokemsg"><revokemsg><content>"天行健" 撤回了一条消息</content><revoketime>0</revoketime></revokemsg></sysmsg>"#;
    let p = parse_message(10000, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "revoke");
    assert!(p.text.contains("撤回了一条消息"), "got: {}", p.text);
    assert!(p.error.is_none(), "撤回消息不该失败: {:?}", p.error);
    // 不该有多余的 [revoke] 标签
    assert!(
        !p.text.contains("[revoke]"),
        "文本里不该有方括号标签: {}",
        p.text
    );
}

/// 实测原样：入群提示（模板型）。之前解析成"未知结构"。
#[test]
fn group_invite_system_message_uses_template() {
    let xml = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$"邀请"$names$"加入了群聊]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_demoinviter]]></username><nickname><![CDATA[6]]></nickname></member></memberlist></link><link name="names" type="link_profile"><memberlist><member><username><![CDATA[wxid_other]]></username><nickname><![CDATA[好困]]></nickname></member></memberlist></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    let p = parse_message(10000, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "system");
    assert!(p.text.contains("6"), "模板参数没替换: {}", p.text);
    assert!(p.text.contains("好困"), "模板参数没替换: {}", p.text);
    assert!(p.text.contains("加入了群聊"), "模板文本丢了: {}", p.text);
}

// ==================== 复合 local_type ====================

/// **这是最容易搞错的一类**：引用消息的 local_type 是 244813135921，
/// 不是 49。老代码按 49 判断就永远走不到引用分支。
#[test]
fn quote_with_composite_local_type() {
    let xml = r#"<msg><appmsg><title>标题</title><type>57</type><refermsg><content>原始内容</content><displayname>小岚</displayname><type>1</type></refermsg></appmsg></msg>"#;
    let p = parse_message(244813135921, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "quote");
    assert!(p.text.contains("小岚"));
    assert!(p.quote.as_deref().unwrap_or("").contains("原始内容"));
}

/// 文件消息：local_type = (6 << 32) | 49
#[test]
fn file_with_composite_local_type() {
    let xml = r#"<msg><appmsg><title>Android团队名单.xlsx</title><type>6</type><appattach><totallen>13803</totallen><filename>Android团队名单.xlsx</filename><fileext>xlsx</fileext></appattach></appmsg></msg>"#;
    let p = parse_message(25769803825, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "file");
    assert!(p.text.contains("Android团队名单.xlsx"), "got: {}", p.text);
    assert_eq!(p.detail.get("file_ext").map(|s| s.as_str()), Some("xlsx"));
}

/// 链接：local_type = (5 << 32) | 49
#[test]
fn link_with_composite_local_type() {
    let xml = r#"<msg><appmsg><title>由你做主 | 闭馆音乐投票结果公布</title><type>5</type><url>https://mp.weixin.qq.com/s?__biz=abc</url></appmsg></msg>"#;
    let p = parse_message(21474836529, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "link");
    assert!(p.text.contains("闭馆音乐投票结果公布"), "got: {}", p.text);
    assert!(p.detail.get("url").unwrap().contains("mp.weixin.qq.com"));
}

/// 小程序：local_type = (33 << 32) | 49
#[test]
fn miniprogram_h5_with_composite_local_type() {
    let xml = r#"<msg><appmsg><title>我正在抢券，请求助力！</title><type>33</type><url>https://mp.weixin.qq.com/mp/waerrpage</url></appmsg></msg>"#;
    let p = parse_message(141733920817, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "miniprogram_h5");
    // 用户看到的是中文前缀，不是 kind 名
    assert!(p.text.contains("[小程序]"), "文本必须是人话: {}", p.text);
    assert!(
        !p.text.contains("miniprogram_h5"),
        "不该出现机器名: {}",
        p.text
    );
}

/// 拍一拍：local_type = (62 << 32) | 49
#[test]
fn pat_message() {
    let xml = r#"<msg><appmsg><title>我拍了拍"张三"</title><type>62</type></appmsg></msg>"#;
    let p = parse_message(266287972401, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "pat");
    assert!(p.text.contains("[拍一拍]"), "got: {}", p.text);
}

/// 群里的非文本消息同时带前缀 + 复合类型 —— 两个坑叠加。
#[test]
fn group_prefix_plus_composite_type() {
    let xml = "wxid_abc:\n<msg><appmsg><title>某链接</title><type>5</type><url>https://x.com</url></appmsg></msg>";
    let p = parse_message(21474836529, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "link");
    assert!(p.text.contains("某链接"));
    assert_eq!(p.group_sender.as_deref(), Some("wxid_abc"));
}
// ==================== 更多真实类型 ====================

/// 实测原样：通话记录。之前解析成「未知」。
#[test]
fn voip_message() {
    let xml = r#"<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg><msg><![CDATA[对方无应答]]></msg><room_type>0</room_type><msg_type>100</msg_type><duration>0</duration></VoIPBubbleMsg></voipmsg>"#;
    let p = parse_message(50, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "voip");
    assert!(p.text.contains("对方无应答"), "got: {}", p.text);
    assert!(p.error.is_none(), "{:?}", p.error);
}

/// 实测原样：名片。信息全在**根节点属性**上，不在子节点里。
#[test]
fn card_message_uses_root_attributes() {
    let xml = r#"<?xml version="1.0"?><msg bigheadimgurl="http://x/0" smallheadimgurl="http://x/1" nickname="示例名片³" username="wxid_card" alias="toolman" province="示例省" city="示例市"/>"#;
    let p = parse_message(42, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "card");
    assert!(p.text.contains("示例名片³"), "got: {}", p.text);
    assert_eq!(
        p.detail.get("username").map(|s| s.as_str()),
        Some("wxid_card")
    );
}

/// 实测原样：QQ 邮箱推送。
#[test]
fn pushmail_message() {
    let xml = r#"<msg><pushmail><content><subject><![CDATA[浔阳 卡密购买提醒 ]]></subject><sender><![CDATA[浔阳]]></sender><digest><![CDATA[商品名称： 天卡 购买时间：2026-07-02 17:07:16]]></digest><date>2026-07-02 17:07:17</date><fromlist count="1"><item><addr>2681971691@qq.com</addr></item></fromlist></content></pushmail></msg>"#;
    let p = parse_message(35, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "mail");
    assert!(p.text.contains("卡密购买提醒"), "got: {}", p.text);
    assert_eq!(
        p.detail.get("from_addr").map(|s| s.as_str()),
        Some("2681971691@qq.com")
    );
}

/// 实测原样：系统提示是**纯文本**，不是 XML。
#[test]
fn plain_text_system_message() {
    let p = parse_message(10000, "你已添加了喵禾X，以上是打招呼的消息。".as_bytes());
    assert_eq!(p.text, "你已添加了喵禾X，以上是打招呼的消息。");
    assert!(
        !p.text.contains("字节"),
        "纯文本不该显示成字节数: {}",
        p.text
    );
}

/// 真二进制才显示字节数。
#[test]
fn binary_content_shows_size() {
    let bad = vec![0x00, 0x01, 0x02, 0x03, 0xFF, 0xFE];
    let p = parse_message(3, &bad);
    assert!(p.text.contains("字节"), "got: {}", p.text);
}

#[test]
fn chat_record_parses_nested_dataitems() {
    let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><type>19</type><des>张三: 你好</des><recorditem><![CDATA[<recordinfo><datalist count="2"><dataitem datatype="1" dataid="id1"><sourcename>张三</sourcename><sourcetime>2026-12-01 10:00</sourcetime><datadesc>第一条文本</datadesc></dataitem><dataitem datatype="17" dataid="id2"><sourcename>李四</sourcename><sourcetime>2026-12-01 10:01</sourcetime><datatitle>嵌套聊天记录</datatitle><recordxml><recordinfo><datalist count="1"><dataitem datatype="8" dataid="id3"><sourcename>王五</sourcename><datatitle>方案.pdf</datatitle><datafmt>pdf</datafmt><datasize>4096</datasize></dataitem></datalist></recordinfo></recordxml></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
    let p = parse_message(49, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "chat_record");
    assert_eq!(p.detail.get("item_count").map(String::as_str), Some("2"));
    let json = p
        .detail
        .get("record_items_json")
        .expect("should parse record items");
    let items: Vec<parse::RecordItem> = serde_json::from_str(json).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].speaker, "张三");
    assert_eq!(items[0].desc, "第一条文本");
    assert_eq!(items[1].items.len(), 1);
    assert_eq!(items[1].items[0].title, "方案.pdf");
    assert_eq!(items[1].items[0].fmt, "pdf");
}

/// 恶意输入防护：zstd 炸弹必须在解压上限处被截停，而不是把微信内存打满。
///
/// 构造方式：16 MiB + 1 的零字节压缩后只有几十 KB，是典型的压缩炸弹形态。
#[test]
fn zstd_bomb_is_rejected_at_decompression_limit() {
    let raw = vec![b'A'; parse::MAX_DECOMPRESSED_BYTES + 1];
    let bomb = zstd(&raw);
    assert!(
        bomb.len() < 1024 * 1024,
        "测试前提：压缩后的炸弹应远小于解压后的大小，实际 {} 字节",
        bomb.len()
    );

    for local_type in [1i64, 47, 49, (57i64 << 32) | 49] {
        let p = parse_message(local_type, &bomb);
        assert!(
            p.error.is_some(),
            "local_type={local_type} 的超限压缩流必须报告错误，而不是尝试解析: {:?}",
            p.text
        );
        assert!(
            p.text.len() < 1024,
            "失败信息不能把解压内容带出来（否则等于没限制）"
        );
    }

    let dumped = parse::debug_dump(49, &bomb, 200).expect("debug_dump 应有输出");
    assert!(
        dumped.contains("解压失败"),
        "debug_dump 也要受同一上限约束: {dumped}"
    );
}

/// 恰好等于上限的合法输入不能被误杀（边界要分清 == 和 >）。
#[test]
fn zstd_at_exact_limit_still_parses() {
    let mut raw = vec![b'A'; parse::MAX_DECOMPRESSED_BYTES];
    // 把开头改成可辨认的文本，确认真的解出来并进入了文本路径
    raw[..5].copy_from_slice(b"hello");
    let p = parse_message(1, &zstd(&raw));
    assert!(p.error.is_none(), "恰好到上限应正常解析: {:?}", p.error);
    assert!(p.text.starts_with("hello"));
    assert_eq!(p.text.len(), parse::MAX_DECOMPRESSED_BYTES);
}

/// 深层嵌套 XML 必须在栈溢出之前被拒绝（payload 跑在微信线程里，栈溢出 = 微信崩）。
#[test]
fn deeply_nested_xml_is_rejected_without_panic() {
    let depth = 100_000;
    let xml = format!(
        "<msg><appmsg><title>x</title><type>5</type>{}{}</appmsg></msg>",
        "<a>".repeat(depth),
        "</a>".repeat(depth)
    );
    let p = parse_message(49, xml.as_bytes());
    assert!(p.error.is_some(), "超深嵌套应返回解析错误");
    assert!(p.text.contains("XML 解析失败"), "got: {}", p.text);
}

/// 嵌套合并记录深度超过上限时停止向下钻，但外层条目仍然保留。
#[test]
fn deeply_nested_chat_record_is_bounded() {
    // 构造 8 层嵌套的 recordxml/recordinfo，每层一个 dataitem
    fn wrap(depth: usize) -> String {
        if depth == 0 {
            return "<datalist><dataitem><datadesc>最内层</datadesc></dataitem></datalist>".into();
        }
        format!(
            "<datalist><dataitem><datadesc>第{depth}层</datadesc><recordxml><recordinfo>{}</recordinfo></recordxml></dataitem></datalist>",
            wrap(depth - 1)
        )
    }
    let inner = format!("<recordinfo>{}</recordinfo>", wrap(8));
    let escaped = inner
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let xml = format!(
        "<msg><appmsg><title>深嵌套</title><type>19</type><recorditem>{escaped}</recorditem></appmsg></msg>"
    );
    let p = parse_message(49, &zstd(xml.as_bytes()));
    assert_eq!(p.kind, "chat_record");
    let json = p.detail.get("record_items_json").expect("外层条目应保留");
    assert!(
        json.len() < 4096,
        "嵌套必须被深度上限截断，实际 JSON {} 字节",
        json.len()
    );
}

/// xorshift64* —— 不引依赖，跨平台可复现。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// 一组贴近真实微信消息的种子（压缩前 / 明文两种形态）。
fn seeds() -> Vec<(i64, Vec<u8>)> {
    let xmls: &[&str] = &[
        r#"<msg><appmsg><type>5</type><mmreader><category name="周刊"><item><title>第一篇</title></item></category></mmreader></appmsg></msg>"#,
        r#"<sysmsg type="sysmsgtemplate"><content_template><template>$names$入群</template><link_list><link name="names"><memberlist><member><nickname>甲</nickname></member></memberlist></link></link_list></content_template></sysmsg>"#,
        r#"<msg><appmsg appid="" sdkver="0"><title>标题</title><type>57</type><refermsg><content>原文</content><displayname>甲</displayname><type>1</type></refermsg></appmsg></msg>"#,
        r#"<msg><appmsg><title>合并</title><type>19</type><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype="1"><sourcename>张三</sourcename><datadesc>内容</datadesc><recordxml><recordinfo><datalist><dataitem><datatitle>子项</datatitle></dataitem></datalist></recordinfo></recordxml></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#,
        r#"<msg><emoji md5="abc" len="13908" width="300" height="291"/></msg>"#,
        r#"<msg><img length="75859" cdnbigimgurl="x" aeskey="1234"/></msg>"#,
        r#"<sysmsg type="revokemsg"><revokemsg><oldmsgid>1</oldmsgid><replacemsg><![CDATA["甲" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>"#,
        r#"<msg><appmsg><title>文件</title><type>6</type><appattach><totallen>100</totallen><filename>a.pdf</filename></appattach></appmsg></msg>"#,
        r#"<msg><voicemsg voicelength="2000" bufid="1"/></msg>"#,
        r#"<msgsource><atuserlist><![CDATA[wxid_a,wxid_b]]></atuserlist></msgsource>"#,
    ];
    let mut out = Vec::new();
    for x in xmls {
        let types = [1i64, 3, 34, 43, 47, 49, 62, 10000, (57i64 << 32) | 49];
        for t in types {
            out.push((t, zstd(x.as_bytes())));
            out.push((t, x.as_bytes().to_vec()));
            out.push((t, format!("wxid_abc123:\n{x}").into_bytes()));
        }
    }
    out.push((1, Vec::new()));
    out.push((49, vec![0x28, 0xB5, 0x2F, 0xFD, 0xFF, 0xFF]));
    out
}

fn mutate(rng: &mut Rng, input: &[u8]) -> Vec<u8> {
    let mut v = input.to_vec();
    let ops = 1 + rng.below(4);
    for _ in 0..ops {
        match rng.below(6) {
            0 if !v.is_empty() => {
                // 随机翻转一位
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            1 if !v.is_empty() => {
                // 随机截断
                let cut = rng.below(v.len());
                v.truncate(cut);
            }
            2 => {
                // 尾部追加随机字节
                let n = rng.below(32);
                let start = rng.next();
                for k in 0..n {
                    v.push((start.rotate_left((k % 64) as u32) & 0xFF) as u8);
                }
            }
            3 if !v.is_empty() => {
                // 局部覆写成类似标签/引号的字节
                let i = rng.below(v.len());
                let pat = b"<>&\"'/\0";
                let b = pat[rng.below(pat.len())];
                v[i] = b;
            }
            4 => {
                // 在随机位置插入一段重复片段（制造深嵌套 / 宽树）
                let rep = *b"<a>";
                let times = 1 + rng.below(200);
                let at = if v.is_empty() { 0 } else { rng.below(v.len()) };
                let ins: Vec<u8> = rep.iter().copied().cycle().take(times * 3).collect();
                v.splice(at..at, ins);
            }
            _ => {
                // 替换成随机字节
                let i = rng.below(v.len().max(1));
                let b = (rng.next() & 0xFF) as u8;
                if v.is_empty() {
                    v.push(b);
                } else {
                    let idx = i % v.len();
                    v[idx] = b;
                }
            }
        }
    }
    v
}

#[test]
fn mutated_messages_never_panic() {
    let iters: usize = std::env::var("WXLINK_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4_000);
    let seeds = seeds();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let types = [
        1i64,
        3,
        34,
        43,
        47,
        49,
        62,
        10000,
        (57i64 << 32) | 49,
        -1,
        i64::MAX,
    ];

    for iter in 0..iters {
        let (base_type, base) = &seeds[rng.below(seeds.len())];
        let local_type = if rng.below(3) == 0 {
            types[rng.below(types.len())]
        } else {
            *base_type
        };
        let payload = mutate(&mut rng, base);
        let info = format!(
            "iter={iter} local_type={local_type} payload={:02x?}",
            &payload[..payload.len().min(160)]
        );
        let result = std::panic::catch_unwind(|| {
            let p = parse_message(local_type, &payload);
            let _ = p.text.len();
            let _ = debug_dump(local_type, &payload, 64);
            let _ = parse_atuserlist(&payload);
            let _ = parse_room_ext_buffer_nicks(&payload);
            let _ = xml::parse(&String::from_utf8_lossy(&payload));
        });
        assert!(result.is_ok(), "解析器 panic —— {info}");
    }
}

#[test]
fn arbitrary_bytes_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for iter in 0..2_000usize {
        let len = rng.below(512);
        let mut payload = Vec::with_capacity(len);
        for _ in 0..len {
            payload.push((rng.next() & 0xFF) as u8);
        }
        // 一部分强制带 zstd 魔数，专门撞解压路径
        if iter % 5 == 0 {
            payload.splice(0..0, [0x28, 0xB5, 0x2F, 0xFD]);
        }
        let local_type = [1i64, 49, 10000, (57i64 << 32) | 49][iter % 4];
        let result = std::panic::catch_unwind(|| {
            let _ = parse_message(local_type, &payload);
            let _ = parse_atuserlist(&payload);
            let _ = parse_room_ext_buffer_nicks(&payload);
        });
        assert!(
            result.is_ok(),
            "随机字节导致 panic —— iter={iter} payload={payload:02x?}"
        );
    }
}
