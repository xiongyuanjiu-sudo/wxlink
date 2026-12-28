//! 联系人模型与显示名称。
//!
//! ## 为什么要走数据库而不是 UIA
//!
//! 实测搜 `demo_alias`，UIA 搜索面板**完全找不到**（只返回网络结果和
//! 几个不相关的会话）。数据库一条 SQL 就定位到了。
//!
//! ## 表结构（contact.db）
//!
//! ```text
//! contact(username, alias, nick_name, remark, local_type, ...)
//!   username  = 内部 id（wxid_xxx / gh_xxx / ...@chatroom）
//!   alias     = 微信号（用户可改，如 demo_alias）
//!   nick_name = 昵称（**可能是全角空格**）
//!   remark    = 备注
//! ```
//!
//! 踩过的坑：`nick_name` 可能是 `\u{a0}`（全角空格），
//! 直接显示会是一片空白。必须 trim 后判空再退化到 alias。

use serde::{Deserialize, Serialize};

/// 一个联系人/群。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Contact {
    pub username: String,
    pub alias: String,
    pub nick_name: String,
    pub remark: String,
    pub local_type: String,
}

impl Contact {
    /// 显示名：备注 > 昵称 > 微信号 > wxid。
    ///
    /// 注意每个候选都要 trim —— 微信的昵称可能是全角空格。
    pub fn display(&self) -> String {
        for v in [&self.remark, &self.nick_name, &self.alias] {
            let t = v.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}');
            if !t.is_empty() {
                return t.to_string();
            }
        }
        self.username.clone()
    }

    /// 所有可用于匹配的名字（去重、去空）。
    pub fn all_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for v in [&self.alias, &self.remark, &self.nick_name, &self.username] {
            let t = v.trim();
            if !t.is_empty() && !out.iter().any(|x| x == t) {
                out.push(t.to_string());
            }
        }
        out
    }

    /// 是否是群。
    pub fn is_group(&self) -> bool {
        self.username.ends_with("@chatroom")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_skips_blank_nickname() {
        // 实测：demo_alias 的 nick_name 是全角空格
        let c = Contact {
            username: "wxid_democontact".into(),
            alias: "demo_alias".into(),
            nick_name: "\u{a0}".into(),
            remark: "".into(),
            local_type: "1".into(),
        };
        assert_eq!(c.display(), "demo_alias");
    }

    #[test]
    fn display_prefers_remark() {
        let c = Contact {
            username: "wxid_democontact2".into(),
            alias: "demo_wechat_id".into(),
            nick_name: "小冉".into(),
            remark: "小怡".into(),
            local_type: "1".into(),
        };
        assert_eq!(c.display(), "小怡");
    }

    #[test]
    fn group_detection() {
        assert!(Contact {
            username: "90000000001@chatroom".into(),
            ..Default::default()
        }
        .is_group());
        assert!(!Contact {
            username: "wxid_abc".into(),
            ..Default::default()
        }
        .is_group());
    }
}

pub(crate) fn clean_name_part(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}')
}

pub fn pick_display_name_with_group(
    remark: &str,
    group_nick: Option<&str>,
    nick: &str,
    alias: &str,
) -> Option<String> {
    let r = clean_name_part(remark);
    if !r.is_empty() {
        return Some(r.to_string());
    }
    if let Some(g) = group_nick.map(clean_name_part).filter(|s| !s.is_empty()) {
        return Some(g.to_string());
    }
    let n = clean_name_part(nick);
    if !n.is_empty() {
        return Some(n.to_string());
    }
    let a = clean_name_part(alias);
    if !a.is_empty() {
        return Some(a.to_string());
    }
    None
}

/// 联系人元数据快照。
#[derive(Debug, Clone, Default)]
pub struct ContactSnapshot {
    pub username: String,
    pub nick_name: String,
    pub remark: String,
    pub alias: String,
    pub local_type: String,
    pub group_nick: String,
}

impl ContactSnapshot {
    pub fn display(&self) -> String {
        pick_display_name_with_group(
            &self.remark,
            (!self.group_nick.is_empty()).then_some(self.group_nick.as_str()),
            &self.nick_name,
            &self.alias,
        )
        .unwrap_or_else(|| self.username.clone())
    }

    pub fn from_contact(c: &Contact) -> Self {
        Self {
            username: c.username.clone(),
            nick_name: c.nick_name.clone(),
            remark: c.remark.clone(),
            alias: c.alias.clone(),
            local_type: c.local_type.clone(),
            group_nick: String::new(),
        }
    }
}
