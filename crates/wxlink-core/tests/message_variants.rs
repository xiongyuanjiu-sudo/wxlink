//! 合成的离线消息变体，不使用聊天样本或客户端进程。
use wxlink_core::parse::{parse_message, ParsedMessage};

fn app(sub: i64, body: &str) -> ParsedMessage {
    let xml = format!("<appmsg><type>{sub}</type>{body}</appmsg>");
    parse_message(49, xml.as_bytes())
}

#[test]
fn voice_transcript_keeps_lines_in_markdown() {
    let voice = parse_message(
        34,
        "<voicemsg><voicetrans>周末\n开会</voicetrans></voicemsg>".as_bytes(),
    );
    assert_eq!(voice.text, "[语音]");
    assert!(
        wxlink_formats::render_markdown(&bundle_for(voice, 0)).contains("语音转写: 周末\n  > 开会")
    );
}

#[test]
fn music_and_finder_preserve_descriptions_without_repeating_titles() {
    let music = app(3, "<title>月光</title><des>演奏者</des>");
    assert_eq!(music.text, "[音乐] 月光：演奏者");
    assert_eq!(
        app(3, "<title>月光</title><des>月光</des>").text,
        "[音乐] 月光"
    );
    let desc = format!("{}结尾", "长".repeat(60));
    let feed = app(
        51,
        &format!("<finderFeed><nickname>作者</nickname><desc>{desc}</desc></finderFeed>"),
    );
    assert!(!feed.text.contains("结尾"));
    assert_eq!(feed.detail["des"], desc);
    assert!(wxlink_formats::render_markdown(&bundle_for(feed, 51)).contains(&desc));
    assert_eq!(app(51, "<title>备用标题</title>").text, "[视频号] 备用标题");
}

#[test]
fn compressed_group_card_handles_bom_and_prefers_composite_type() {
    let xml = "wxid_fixture:\r\n\u{feff}  <appmsg><type>5</type><title>预约入馆</title><sourcedisplayname>小小图书馆</sourcedisplayname></appmsg>";
    let bytes = zstd::stream::encode_all(xml.as_bytes(), 1).unwrap();
    let m = parse_message((33i64 << 32) | 49, &bytes);
    assert_eq!(m.group_sender.as_deref(), Some("wxid_fixture"));
    assert_eq!(m.kind, "miniprogram_h5");
    assert_eq!(m.text, "[小程序] 小小图书馆：预约入馆");
    assert_eq!(m.detail["appname"], "小小图书馆");
    assert!(m.error.is_none());
}

#[test]
fn mini_program_notices_and_live_cards_include_source() {
    let xml = "<msg><appmsg><type>53</type><des>借阅到期</des></appmsg><appinfo><appname>图书馆</appname></appinfo></msg>";
    assert_eq!(
        parse_message(49, xml.as_bytes()).text,
        "[小程序通知] 图书馆：借阅到期"
    );
    let live = app(
        63,
        "<finderLive><nickname>讲师</nickname><desc>周末公开课</desc></finderLive>",
    );
    assert_eq!(live.kind, "live");
    assert_eq!(live.text, "[直播] 讲师：周末公开课");
    assert_eq!(live.detail["nickname"], "讲师");
}

#[test]
fn payment_fields_disambiguate_reused_subtypes() {
    for sub in [124, 2000] {
        let m = app(sub, "<wcpayinfo><feedesc>¥12.50</feedesc><pay_memo>午餐</pay_memo><transactionid>unused</transactionid></wcpayinfo>");
        assert_eq!(m.kind, "funds");
        assert_eq!(m.text, "[转账] ¥12.50：午餐");
        assert_eq!(m.detail["sub_type"], sub.to_string());
        assert!(!serde_json::to_string(&m).unwrap().contains("unused"));
    }
    for sub in [17, 2001] {
        let m = app(
            sub,
            "<wcpayinfo><receivertitle>节日快乐</receivertitle></wcpayinfo>",
        );
        assert_eq!(m.kind, "redpacket");
        assert_eq!(m.text, "[微信红包] 节日快乐");
        assert_eq!(m.detail["recv_title"], "节日快乐");
    }
    assert_eq!(
        app(2000, "<title>卡片</title><wcpayinfo/>").kind,
        "miniprogram_card"
    );
    assert_eq!(app(2001, "<title>商店</title>").kind, "miniprogram_shop");
}

#[test]
fn friend_request_keeps_only_display_fields() {
    let xml = r#"<msg fromnickname="小方" content="同学你好" ticket="unused"/>"#;
    let m = parse_message(37, xml.as_bytes());
    assert_eq!(m.kind, "friend_request");
    assert_eq!(m.text, "[好友申请] 小方：同学你好");
    assert_eq!(m.detail.len(), 1);
    assert_eq!(m.detail["nickname"], "小方");
}

#[test]
fn quote_summarizes_structured_content_but_keeps_literal_text() {
    for (ty, content, expected) in [
        (1, "<![CDATA[<msg>文字</msg>]]>", "<msg>文字</msg>"),
        (3, "&lt;msg&gt;&lt;img/&gt;&lt;/msg&gt;", "[图片]"),
        (34, "", "[语音]"),
        (43, "", "[视频]"),
        (47, "", "[动画表情]"),
        (48, "", "[位置]"),
        (48, "<msg><location poiname='西湖'/></msg>", "[位置 西湖]"),
        (42, "<![CDATA[<msg nickname='小林'/>]]>", "[名片] 小林"),
        (49, "<appmsg><type>6</type><appattach filename='原件.pdf' totallen='2048'/></appmsg>", "[文件] 原件.pdf 2.0KB"),
        (49, "<appmsg><type>33</type><sourcedisplayname>书店</sourcedisplayname><title>书单</title></appmsg>", "[小程序] 书店：书单"),
        (
            49,
            "<![CDATA[<msg><appmsg><type>6</type><title>报告.pdf</title></appmsg></msg>]]>",
            "[文件] 报告.pdf",
        ),
        (
            49,
            "<appmsg><type>6</type><appattach><filename>报告.pdf</filename></appattach></appmsg>",
            "[文件] 报告.pdf",
        ),
        (
            49,
            "<appmsg><type>5</type><title>文档</title></appmsg>",
            "[链接] 文档",
        ),
        (49, "<appmsg><type>24</type><title>清单</title><recorditem><datalist><dataitem datatype='1'/></datalist></recorditem></appmsg>", "[笔记] 清单"),
        (49, "<appmsg><type>24</type><title>书</title><recorditem/></appmsg>", "[商品] 书"),
    ] {
        let body = format!("<title>收到</title><refermsg><type>{ty}</type><displayname>甲</displayname><content>{content}</content></refermsg>");
        let m = app(33, &body);
        assert_eq!(m.kind, "quote");
        assert_eq!(m.text, "[引用 甲] 收到");
        assert_eq!(m.quote.unwrap(), format!("甲: {expected}"));
    }
}

#[test]
fn direct_media_nodes_match_wrapped_nodes() {
    for (ty, xml, key, expected) in [
        (3, r#"<img length="800"/>"#, "length", "800"),
        (
            34,
            "<voicemsg><voicetrans>会议 at noon\n第二行</voicetrans></voicemsg>",
            "trans",
            "会议 at noon\n第二行",
        ),
        (
            34,
            r#"<voicemsg voicetrans="hello world"/>"#,
            "trans",
            "hello world",
        ),
        (43, r#"<videomsg playlength="17"/>"#, "playlength", "17"),
        (47, r#"<emoji width="128"/>"#, "width", "128"),
        (48, r#"<location poiname="公园"/>"#, "poiname", "公园"),
    ] {
        let direct = parse_message(ty, xml.as_bytes());
        let wrapped = parse_message(ty, format!("<msg>{xml}</msg>").as_bytes());
        assert_eq!(direct.detail[key], expected);
        assert_eq!(direct.text, wrapped.text);
        assert_eq!(direct.detail, wrapped.detail);
    }
}

#[test]
fn attachment_metadata_and_markdown_keep_original_name_and_local_path_separate() {
    let file = app(
        6,
        "<title>占位</title><appattach filename='报告[终稿].pdf' totallen='2049'/>",
    );
    assert_eq!(file.detail["file_size_bytes"], "2049");
    assert_eq!(file.detail["file_ext"], "pdf");
    let mut bundle = bundle_for(file, 6);
    bundle.messages[0].media = Some(wxlink_formats::MediaResolution {
        status: "ok_copied".into(),
        rel_path: "media/a #1(2)%.pdf".into(),
        size: 2048,
        mime: "application/pdf".into(),
        source_path: String::new(),
    });
    assert!(wxlink_formats::render_markdown(&bundle)
        .contains(r"[报告\[终稿\].pdf](media/a%20%231%282%29%25.pdf) · 2048 字节"));
    assert_eq!(
        app(6, "<appattach totallen='0'/>").detail["file_size_bytes"],
        "0"
    );
    assert!(!app(6, "<appattach totallen='?'/> ")
        .detail
        .contains_key("file_size_bytes"));
}

#[test]
fn collection_records_keep_title_description_and_unlabelled_media() {
    let list = "<datalist><dataitem datatype='8'><datatitle>手册</datatitle><datadesc>新版</datadesc><datafmt>pdf</datafmt><datasize>128</datasize></dataitem><dataitem datatype='2'/></datalist>";
    for body in [
        format!("<favitem>{list}</favitem>"),
        format!("<recorditem><![CDATA[<favitem>{list}</favitem>]]></recorditem>"),
    ] {
        let msg = app(16, &body);
        assert_eq!(msg.kind, "collect");
        assert_eq!(msg.text, "[收藏] (2 条)");
        let md = wxlink_formats::render_markdown(&bundle_for(msg, 16));
        assert!(md.contains("手册 — 新版 · pdf · 128 字节"));
        assert!(md.contains("[图片]"));
    }
    assert_eq!(app(16, "<title>书签</title>").text, "[收藏] 书签");
}

#[test]
fn unknown_xml_prefers_display_fields_and_keeps_diagnostics() {
    for (ty, error) in [(9999, "unknown_structure"), (49, "appmsg_missing")] {
        let m = parse_message(
            ty,
            "<msg><id>123456</id><card><title>新消息</title></card></msg>".as_bytes(),
        );
        assert_eq!(m.text, format!("[未识别消息 {ty}] 新消息"));
        assert_eq!(m.error.as_deref(), Some(error));
        assert_eq!(m.detail["root"], "msg");
    }
}

#[test]
fn forwarded_records_accept_embedded_nodes_and_cdata() {
    let inner = "<recordinfo><datalist><dataitem datatype='1'><datadesc>你好</datadesc></dataitem></datalist></recordinfo>";
    let direct = app(19, &format!("<recorditem>{inner}</recorditem>"));
    let cdata = app(19, &format!("<recorditem><![CDATA[{inner}]]></recorditem>"));
    assert_eq!(direct.detail["item_count"], "1");
    assert_eq!(direct.detail, cdata.detail);
}

#[test]
fn note_items_survive_markdown_and_html_exports_without_reclassifying_products() {
    use wxlink_formats::{render_html, render_markdown};
    let body = "<title>计划</title><recorditem><datalist><dataitem datatype='1'><datadesc>整理会议纪要</datadesc></dataitem></datalist></recorditem>";
    let note = app(24, body);
    assert_eq!(note.kind, "note");
    assert_eq!(note.text, "[笔记] 计划 (1 条)");
    assert_eq!(app(20, body).kind, "note");
    assert_eq!(
        app(24, "<title>商品</title><recorditem/>").kind,
        "product_view"
    );
    let bundle = bundle_for(note, 24);
    assert!(render_markdown(&bundle).contains("整理会议纪要"));
    let html = render_html(&bundle).unwrap();
    assert!(html.contains("展开笔记"));
    assert!(html.contains("整理会议纪要"));
}

fn bundle_for(msg: ParsedMessage, sub: i64) -> wxlink_formats::ExportBundle {
    use wxlink_formats::{ExportBundle, ExportRecord};
    ExportBundle {
        schema_version: 2,
        meta: Default::default(),
        messages: vec![ExportRecord {
            shard: "demo".into(),
            local_id: "1".into(),
            sort_seq: 1,
            create_time: 1,
            time_text: "2026-01-01 12:00:00".into(),
            local_type: (sub << 32) | 49,
            kind: msg.kind,
            is_self: true,
            sender_id: "1".into(),
            sender_wxid: "demo".into(),
            sender_display: "我".into(),
            text: msg.text,
            quote_text: msg.quote,
            detail: msg.detail,
            media: None,
            error: None,
        }],
    }
}

#[test]
fn article_titles_are_searchable_after_html_export() {
    use wxlink_archive::{search_archive, ArchiveSearchQuery};
    let reader = r#"<mmreader><category name="校园报"><item><title>校历</title><url>https://example.org/1</url></item><item><title>社团招新</title><digest><![CDATA[欢迎 <同学>]]></digest></item><item/></category></mmreader>"#;
    let card = app(5, reader);
    assert_eq!(card.kind, "articles");
    assert_eq!(card.text, "[公众号] 校园报：校历；社团招新");
    assert_eq!(card.detail["item_count"], "2");
    assert_eq!(parse_message(49, reader.as_bytes()).text, card.text);
    for xml in [
        format!("<msg>{reader}</msg>"),
        format!("<msg><appmsg><type>5</type></appmsg>{reader}</msg>"),
    ] {
        assert_eq!(parse_message(49, xml.as_bytes()).text, card.text);
    }
    let articles: serde_json::Value = serde_json::from_str(&card.detail["articles_json"]).unwrap();
    assert_eq!(articles[0]["url"], "https://example.org/1");
    assert_eq!(articles[1]["digest"], "欢迎 <同学>");
    let bundle = bundle_for(card, 5);
    let path = std::env::temp_dir().join(format!("wxlink-articles-{}.html", std::process::id()));
    std::fs::write(&path, wxlink_formats::render_html(&bundle).unwrap()).unwrap();
    let report = search_archive(
        &path,
        &ArchiveSearchQuery {
            text: "社团招新".into(),
            kind: Some("articles".into()),
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(report.total_matches, 1);
    assert_eq!(report.hits[0].text, bundle.messages[0].text);
}

#[test]
fn incomplete_cards_keep_regular_link_and_quote_semantics() {
    let body = "<title>群投票</title><mmreader><category><item/></category></mmreader><vote/><finderNameCard/>";
    assert_eq!(app(5, body).kind, "link");
    let quote = app(57,"<finderNameCard><nickname>某某</nickname></finderNameCard><refermsg><type>1</type><content>原文</content></refermsg>");
    assert_eq!(quote.kind, "quote");
    assert_eq!(quote.quote.as_deref(), Some("原文"));
    let card = app(
        50,
        "<finderNameCard><nickname>小林</nickname><signature>旅行日记</signature></finderNameCard>",
    );
    assert_eq!(card.kind, "finder_card");
    assert_eq!(card.text, "[视频号名片] 小林：旅行日记");
}

#[test]
fn structured_votes_and_mini_programs_are_distinct() {
    let vote = app(
        0,
        "<vote><title>出发日期</title><option>周六</option><option>周日</option></vote>",
    );
    assert_eq!(vote.kind, "poll");
    assert_eq!(vote.text, "[群投票] 出发日期：周六、周日");
    for (source, category) in [
        ("微信群投票", None),
        ("群投票", Some("poll")),
        ("接龙管家", Some("chain")),
    ] {
        let m = app(
            33,
            &format!("<title>报名</title><sourcedisplayname>{source}</sourcedisplayname>"),
        );
        assert_eq!(m.kind, "miniprogram_h5");
        assert_eq!(m.detail.get("card_category").map(String::as_str), category);
    }
}

#[test]
fn text_chain_preserves_message_and_group_sender() {
    let text = "#接龙\r\n周五报名\r\n1. 甲\r\n2、乙\r\n3. ";
    let raw = format!("wxid_fixture:\n{text}");
    let m = parse_message(1, raw.as_bytes());
    assert_eq!(m.kind, "text");
    assert_eq!(m.group_sender.as_deref(), Some("wxid_fixture"));
    assert_eq!(m.text, text);
    assert_eq!(m.detail["chain_count"], "2");
    for s in ["#接龙规则\n1. 内容", "#接龙\n示例", "#接龙\n2. 乙"] {
        assert!(!parse_message(1, s.as_bytes())
            .detail
            .contains_key("chain_count"));
    }
}

#[test]
fn announcements_and_revoke_notices_use_display_text() {
    let system = r#"<sysmsg type="roomannouncement"><roomannouncement><content>周三开会</content></roomannouncement></sysmsg>"#;
    let notice = parse_message(10000, system.as_bytes());
    assert_eq!(notice.kind, "announcement");
    assert_eq!(notice.text, "[群公告] 周三开会");
    assert_eq!(
        app(0, "<announcement>周三开会</announcement>").text,
        notice.text
    );
    let revoke = r#"<sysmsg type="revokemsg"><revokemsg><oldmsgid>12345</oldmsgid><replacemsg>甲撤回了一条消息</replacemsg></revokemsg></sysmsg>"#;
    let m = parse_message(10002, revoke.as_bytes());
    assert_eq!(m.kind, "revoke");
    assert_eq!(m.text, "甲撤回了一条消息");
}

#[test]
fn system_template_preserves_member_order_and_literal_dollar_signs() {
    let xml = r#"<sysmsg type="sysmsgtemplate"><content_template><template>$actor$邀请$names$入群$unknown$</template><link_list>
        <link name="actor"><nickname>$names$</nickname></link>
        <link name="names"><memberlist><member><nickname>小王</nickname></member><member><username>demo</username><displayname>小吴</displayname></member><member><username>成员三</username></member></memberlist></link>
        </link_list></content_template></sysmsg>"#;
    assert_eq!(
        parse_message(10000, xml.as_bytes()).text,
        "$names$邀请小王、小吴、成员三入群$unknown$"
    );
}
