//! 消息类型解码 —— `local_type` 同时编码了基础类型与子类型。
//!
//! # 这是本项目第二个「差点搞错」的地方
//!
//! 一开始按老经验把 local_type 当枚举：1=文本、3=图片、49=应用消息……
//! 结果全库普查（81.8 万条）发现**大部分消息的类型值是天文数字**：
//!
//! ```text
//!      类型值                条数      十六进制
//!          1               510968    0x00000000000001
//!         47               120400    0x0000000000002F
//! 244813135921                36519    0x00003900000031   <- 啥？
//!          3                35685    0x00000000000003
//!      10000                13708    0x00000000002710
//! 266287972401                 5226    0x00003E00000031
//! ```
//!
//! 把那些大数拆成高低 32 位就一目了然：
//!
//! ```text
//! 244813135921 = (57 << 32) | 49
//!                     ^^^^      ^^
//!                   子类型    基础类型 49（应用消息）
//! ```
//!
//! **所有**大数的低 32 位都是 49，高 32 位各不相同（57/62/5/33/51/6/19/2001…）。
//! 也就是说：
//!
//! - 低 32 位 = local_type（真正的消息类别）
//! - 高 32 位 = sub_type（应用消息的细分，等价于 XML 里的 type 字段）
//!
//! # 为什么要单独成模块
//!
//! 老代码里到处写 if local_type == 49，只看低 32 位。
//! 这导致**引用消息（57）、链接（5）、文件（6）在 49 上面全被混成一类**。
//! 更糟的是有些地方写 local_type == 244813135921，
//! 把「50 种子类型里的 1 种」当成固定值 —— 一旦换成别的子类型就失效。
//!
//! 现在统一走 `decode`：拿到的永远是 (base, sub) 二元组。

use serde::{Deserialize, Serialize};

/// 解码后的消息类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgType {
    /// 低 32 位 —— 真正的消息类别（1/3/49/10000…）
    pub base: i64,
    /// 高 32 位 —— 应用消息的细分类型（仅 base=49 时有意义，否则为 0）
    pub sub: i64,
}

impl MsgType {
    /// 是否应用消息（local_type 低 32 位 = 49）。
    #[inline]
    pub fn is_app(&self) -> bool {
        self.base == 49
    }

    /// 应用消息的子类型是否等于给定值。
    #[inline]
    pub fn is_sub(&self, sub: i64) -> bool {
        self.base == 49 && self.sub == sub
    }

    /// 给人看的类别名。
    ///
    /// 应用消息会带上子类型，比如 app:57（引用）。
    pub fn name(&self) -> String {
        let base = base_name(self.base);
        if self.base == 49 && self.sub != 0 {
            format!("{base}:{}", self.sub)
        } else {
            base.to_string()
        }
    }
}

/// 从数据库里的原始 local_type 解码。
///
/// 负数和超大值都安全：用 u64 位运算，避免算术右移的符号扩展。
pub fn decode(local_type: i64) -> MsgType {
    let raw = local_type as u64;
    let base = (raw & 0xFFFF_FFFF) as i64;
    let sub = ((raw >> 32) & 0xFFFF_FFFF) as i64;
    MsgType { base, sub }
}

/// 基础类型名（**只看低 32 位**）。
pub fn base_name(base: i64) -> &'static str {
    match base {
        1 => "text",
        3 => "image",
        34 => "voice",
        37 => "friend_request",
        42 => "card",
        43 => "video",
        47 => "emoji",
        48 => "location",
        49 => "app",
        50 => "voip",
        66 => "sns_video",
        35 => "pushmail",
        10000 => "system",
        10002 => "system",
        _ => "unknown",
    }
}

/// 应用消息子类型名（appmsg 里的 type 字段）。
///
/// 数据来自实测 + 微信公开的 appmsg 类型表。
pub fn app_sub_name(sub: i64) -> &'static str {
    match sub {
        1 => "text",
        3 => "music",
        4 => "video_link",
        5 => "link",
        6 => "file",
        7 => "wxlink",
        8 => "misc",
        9 => "wxlink_emoji",
        10 => "product",
        13 => "voice_remind",
        14 => "product_pin",
        15 => "wxphoto",
        16 => "collect",
        17 => "redpacket",
        19 => "chat_record",
        20 => "note",
        21 => "miniprogram",
        24 => "product_view",
        27 => "product_view",
        33 => "miniprogram_h5",
        36 => "miniprogram_video",
        40 => "miniprogram_finder",
        44 => "redpacket_cover",
        46 => "redpacket_exclusive",
        51 => "finder_feed",
        53 => "miniprogram_notice",
        57 => "quote",
        47 => "app_47",
        50 => "app_50",
        62 => "pat",
        68 => "app_68",
        74 => "app_74",
        63 => "live",
        87 => "group_invite",
        92 => "postage_stamp",
        124 => "funds",
        2000 => "miniprogram_card",
        2001 => "miniprogram_shop",
        _ => "app_other",
    }
}

/// 一条消息的完整类型描述（基础类型 + 子类型，都要）。
///
/// 解析器用它决定走哪条分支 —— **不能只看基础类型**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeInfo {
    pub raw: i64,
    pub base: i64,
    pub sub: i64,
    /// 基础类型名（text/image/app…）
    pub base_name: String,
    /// 子类型名（仅 app 有，否则空）
    pub sub_name: String,
}

impl TypeInfo {
    pub fn from_raw(local_type: i64) -> Self {
        let t = decode(local_type);
        Self {
            raw: local_type,
            base: t.base,
            sub: t.sub,
            base_name: base_name(t.base).to_string(),
            sub_name: if t.base == 49 && t.sub != 0 {
                app_sub_name(t.sub).to_string()
            } else {
                String::new()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_types_decode_to_zero_sub() {
        for (raw, name) in [
            (1i64, "text"),
            (3, "image"),
            (34, "voice"),
            (43, "video"),
            (47, "emoji"),
            (48, "location"),
            (10000, "system"),
        ] {
            let t = decode(raw);
            assert_eq!(t.base, raw, "raw={raw}");
            assert_eq!(t.sub, 0, "raw={raw} 不该有子类型");
            assert_eq!(base_name(t.base), name);
        }
    }

    /// 实测值，来自 81.8 万条消息的全库普查。
    #[test]
    fn composite_types_decode_correctly() {
        // 244813135921 = (57 << 32) | 49  —— 引用消息
        let t = decode(244813135921);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 57);
        assert!(t.is_app());
        assert!(t.is_sub(57));
        assert_eq!(app_sub_name(t.sub), "quote");

        // 25769803825 = (6 << 32) | 49  —— 文件
        let t = decode(25769803825);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 6);
        assert_eq!(app_sub_name(t.sub), "file");

        // 21474836529 = (5 << 32) | 49  —— 链接
        let t = decode(21474836529);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 5);
        assert_eq!(app_sub_name(t.sub), "link");

        // 141733920817 = (33 << 32) | 49  —— 小程序
        let t = decode(141733920817);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 33);

        // 266287972401 = (62 << 32) | 49  —— 拍一拍
        let t = decode(266287972401);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 62);

        // 8594229559345 = (2001 << 32) | 49  —— 小程序商店
        let t = decode(8594229559345);
        assert_eq!(t.base, 49);
        assert_eq!(t.sub, 2001);
    }

    #[test]
    fn all_observed_composites_have_base_49() {
        // 全库普查里出现的全部复合值
        let observed: [i64; 22] = [
            244813135921,
            266287972401,
            21474836529,
            141733920817,
            219043332145,
            25769803825,
            81604378673,
            8594229559345,
            8589934592049,
            103079215153,
            154618822705,
            4294967345,
            270582939697,
            227633266737,
            373662154801,
            73014444081,
            201863462961,
            292057776177,
            532575944753,
            395136991281,
            30064771121,
            214748364849,
        ];
        for raw in observed {
            let t = decode(raw);
            assert_eq!(t.base, 49, "raw={raw} 低 32 位应为 49");
            assert!(t.sub > 0, "raw={raw} 应有子类型");
        }
    }

    #[test]
    fn negative_and_weird_values_do_not_panic() {
        assert_eq!(decode(-1).base, 0xFFFF_FFFF);
        assert_eq!(decode(i64::MAX).base, 0xFFFF_FFFF);
        assert_eq!(decode(0).base, 0);
        assert_eq!(decode(0).sub, 0);
    }

    #[test]
    fn type_info_carries_names() {
        let ti = TypeInfo::from_raw(244813135921);
        assert_eq!(ti.base_name, "app");
        assert_eq!(ti.sub_name, "quote");

        let ti = TypeInfo::from_raw(1);
        assert_eq!(ti.base_name, "text");
        assert_eq!(ti.sub_name, "");
    }
}
