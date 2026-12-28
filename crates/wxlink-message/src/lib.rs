//! 从调用方提供的字节解析消息，不依赖客户端、数据库或运行目录。
pub mod contact;
mod event;
pub use event::WatchedMessage;
#[cfg(feature = "parser")]
pub mod group;
pub mod msgtype;
mod records;
mod row;
pub mod session;
pub use contact::Contact;
pub use records::{MediaResolution, RecordItem};
pub use row::MessageRow;
pub use session::{md5_of_table, table_of, ActiveSession, Discovery};
#[cfg(feature = "parser")]
pub mod parse;
#[cfg(feature = "parser")]
pub mod xml;

pub use msgtype::{decode, MsgType, TypeInfo};
#[cfg(feature = "parser")]
pub use parse::{parse_message, parse_message_with_sender, type_name, ParsedMessage};

/// 真实微信地址判据：只用于路由与发送目标判定。
///
/// 只用于真实微信地址判定，不含上下文展示层的 `id=` 占位串。
/// 保持不 trim 的原行为：`" wxid_x"` 这种带空白的输入不能被当成合法路由地址。
pub fn is_wechat_username(s: &str) -> bool {
    s.starts_with("wxid_")
        || s.starts_with("gh_")
        || s == "filehelper"
        || s == "weixin"
        || s.ends_with("@chatroom")
        || s.ends_with("@openim")
}

/// 显示名过滤判据：只用于判断一段「名字」是否其实是机器 ID / 占位串。
///
/// 只用于判断显示名是否其实是机器 ID（不要拿它当真人昵称展示），绝不用于发送路由：
/// `id=55` 是解析失败时退出来的行号占位串，把它发给微信会发错人或发送失败。
/// 内部先 `trim()`，兼容展示层带前后空白的字符串。
pub fn is_opaque_id_label(s: &str) -> bool {
    let t = s.trim();
    is_wechat_username(t) || t.starts_with("id=")
}

/// 群消息前缀和会话查找共用同一套标识规则。
///
/// 等价于 [`is_wechat_username`]（路由语义，不含 `id=` 占位串）。
/// 展示层过滤机器名请用 [`is_opaque_id_label`]。
pub fn looks_like_wxid(s: &str) -> bool {
    is_wechat_username(s)
}

#[cfg(test)]
mod tests {
    #[test]
    fn openim_is_recognized_as_wechat_id_but_nickname_is_not() {
        assert!(super::looks_like_wxid("90000000000000001@openim"));
        assert!(super::looks_like_wxid("90000000001@chatroom"));
        assert!(!super::looks_like_wxid("demo_qq_0012"));
        assert!(!super::looks_like_wxid("客服刚子"));
    }

    #[test]
    fn is_wechat_username_matches_only_real_routable_addresses() {
        use super::{is_wechat_username, looks_like_wxid};
        for yes in [
            "wxid_abc123",
            "gh_0123456789ab",
            "filehelper",
            "weixin",
            "90000000001@chatroom",
            "90000000000000001@openim",
        ] {
            assert!(is_wechat_username(yes), "{yes:?} 应是真实微信地址");
            assert!(
                looks_like_wxid(yes),
                "looks_like_wxid 必须保持路由语义: {yes:?}"
            );
        }
        for no in [
            "id=55",
            "id=",
            " wxid_abc123",
            " filehelper",
            "filehelper ",
            "weixin ",
            "90000000001@chatroom ",
            "demo_user_wx1",
            "demo_qq_0012",
            "普通中文昵称",
            "",
            "   ",
        ] {
            assert!(!is_wechat_username(no), "{no:?} 不能当真实路由地址");
            assert!(
                !looks_like_wxid(no),
                "looks_like_wxid 绝不能收进 id= 或未 trim 脏输入: {no:?}"
            );
        }
        // 前缀判据本身不排斥尾部字符，原规则不 trim 时原样保留这一行为。
        assert!(is_wechat_username("wxid_abc123 "));
    }

    #[test]
    fn is_opaque_id_label_catches_display_placeholders_with_trim() {
        use super::is_opaque_id_label;
        for yes in [
            "wxid_abc123",
            "gh_0123456789ab",
            "90000000001@chatroom",
            "90000000000000001@openim",
            "  90000000000000001@openim \t",
            "id=55",
            "  id=55  ",
            "id=",
            "filehelper",
            "  filehelper ",
            "weixin",
            "  weixin",
            "  wxid_abc123 ",
            "  90000000001@chatroom ",
        ] {
            assert!(is_opaque_id_label(yes), "{yes:?} 是机器串，不该当昵称展示");
        }
        for no in [
            "demo_user_wx1",
            "demo_qq_0012",
            "普通中文昵称",
            " 小满 ",
            "id_card",
            "",
            "   ",
            "\t\n ",
        ] {
            assert!(
                !is_opaque_id_label(no),
                "{no:?} 不是机器占位串，应允许作为名字"
            );
        }
    }
}
