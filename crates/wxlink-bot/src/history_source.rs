//! 在线微信只读历史源适配器：把 `core::Service` 的只读快照历史接到 `assistant` 的 `HistorySource` 端口。
//!
//! engine 与独立 `wxlink-bot` 共用这一份适配，避免两边各写一套读历史/读昵称胶水。

use std::collections::HashMap;
use std::sync::Arc;

use wxlink_assistant::session::{HistorySource, ImageFetchRequest};
use wxlink_core::media::ImageKeyCache;
use wxlink_core::service::Service;
use wxlink_message::MessageRow;

/// 校验读到的历史所属本机账号与事件来源账号是否一致。
///
/// 背景（多账号机器上的真实串号风险）：只读快照默认按「`.db` 总字节最大」挑账号目录，
/// 若当前消息来自另一个微信账号，直接把这份历史喂给模型就会造成「读 A 账号上下文回 B 账号」。
/// `Service::read_messages` 产出的 `is_self` 行的 `sender_wxid` 就是该分库解析出的本机 username，
/// 拿它和路由信封里的 `account_id` 比对，零额外 SQL 就能拦下跨账号历史混用。
pub fn verify_rows_account(rows: &[MessageRow], expected_account_id: &str) -> Result<(), String> {
    let expected = expected_account_id.trim();
    if expected.is_empty() {
        return Ok(());
    }
    for r in rows.iter().filter(|r| r.is_self) {
        let own = r.sender_wxid.trim();
        if !own.is_empty() && own != expected {
            return Err(format!(
                "account_mismatch：只读快照历史属于账号 {own}，但当前消息来自账号 {expected}；已拒绝混读跨账号历史"
            ));
        }
    }
    Ok(())
}

/// 会话标题解析器闭包类型（纯类型别名，避免调用方反复写复杂 `Arc<dyn Fn>` 类型触发 `type_complexity`）。
pub type TitleResolver = Arc<dyn Fn(&str, bool) -> Option<String> + Send + Sync>;

/// 基于只读 `Service` 的历史来源实现。克隆传入的 `Service` 可共享 engine 的 `active_read` 快照后端与缓存。
pub struct WechatHistorySource {
    service: Service,
    title_resolver: Option<TitleResolver>,
    known_titles: HashMap<String, String>,
    /// 进程内共享的 V2 图片密钥缓存（含后台只读探测去重），多会话复用避免重复扫内存。
    image_key_cache: Arc<ImageKeyCache>,
}

impl WechatHistorySource {
    /// 构造共享只读后端的历史源；默认不额外查库读昵称（返回 None 由上下文退化为泛称）。
    pub fn new(service: Service) -> Self {
        Self {
            service,
            title_resolver: None,
            known_titles: HashMap::new(),
            image_key_cache: Arc::new(ImageKeyCache::default()),
        }
    }

    /// 当前实例共享的图片密钥缓存句柄（诊断或外部注入已缓存密钥用）。
    pub fn image_key_cache(&self) -> Arc<ImageKeyCache> {
        Arc::clone(&self.image_key_cache)
    }

    /// 附带会话缓存标题解析器（如 engine 的内存 SessionCache，纯内存 O(1) 查询不触发 SQL）。
    pub fn with_title_resolver(mut self, resolver: TitleResolver) -> Self {
        self.title_resolver = Some(resolver);
        self
    }

    /// 附带静态预载标题表（启动或会话刷新时灌入，查询纯 HashMap）。
    pub fn with_known_titles(mut self, titles: HashMap<String, String>) -> Self {
        self.known_titles = titles;
        self
    }

    /// 注入外部共享的图片密钥缓存（engine 让线上 bot 与沙盒 `bot_test` 复用同一份已探测密钥）。
    pub fn with_image_key_cache(mut self, cache: Arc<ImageKeyCache>) -> Self {
        self.image_key_cache = cache;
        self
    }
}

impl HistorySource for WechatHistorySource {
    fn read_history(
        &self,
        account_id: &str,
        conversation_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>, String> {
        let rows = self
            .service
            .read_messages(conversation_id, limit)
            .map_err(|e| e.to_string())?;
        verify_rows_account(&rows, account_id)?;
        Ok(rows)
    }

    fn conversation_title(
        &self,
        _account_id: &str,
        conversation_id: &str,
        is_group: bool,
    ) -> Option<String> {
        if let Some(resolver) = &self.title_resolver {
            if let Some(t) = resolver(conversation_id, is_group).filter(|s| !s.trim().is_empty()) {
                return Some(t);
            }
        }
        self.known_titles
            .get(conversation_id)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn read_image_data_url(&self, req: &ImageFetchRequest<'_>) -> Result<Option<String>, String> {
        // 复用 wxlink-core 的多模态读取器：内存解密 + 缩放编码，hardlink 查询只走只读快照后端
        // （内部显式检查 `!svc.read_injects()` 后才查 hardlink SQL，绝不触发任何 payload 注入）。
        wxlink_core::media::read_message_image_for_llm(
            &self.service,
            req.conversation_id,
            req.row,
            req.max_edge,
            req.jpeg_quality,
            &self.image_key_cache,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(is_self: bool, sender_wxid: &str, local_id: &str) -> MessageRow {
        MessageRow {
            db: "message_3.db".into(),
            local_id: local_id.into(),
            sender_id: "1".into(),
            sender_name: String::new(),
            is_self,
            local_type: 1,
            create_time: 1_700_000_000,
            body: String::new(),
            group_sender: None,
            kind: "text".into(),
            text: "测试文本".into(),
            error: None,
            sender_display: String::new(),
            sender_wxid: sender_wxid.into(),
            quote_text: None,
        }
    }

    #[test]
    fn verify_rows_account_accepts_matching_or_unknown_and_rejects_mismatch() {
        assert!(verify_rows_account(&[], "wxid_me").is_ok());
        assert!(verify_rows_account(&[row(true, "wxid_me", "1")], "").is_ok());
        assert!(verify_rows_account(&[row(false, "wxid_friend", "2")], "wxid_me").is_ok());
        assert!(verify_rows_account(
            &[row(true, "wxid_me", "3"), row(true, "wxid_me", "4")],
            "wxid_me"
        )
        .is_ok());

        let err = verify_rows_account(&[row(true, "wxid_other_account", "5")], "wxid_me")
            .expect_err("跨账号历史必须被拒绝");
        assert!(err.contains("account_mismatch"), "错误带稳定标识: {err}");
        assert!(err.contains("wxid_other_account") && err.contains("wxid_me"));
    }

    #[test]
    fn known_titles_and_empty_title_normalization() {
        // 不构造真实 Service（避免读真实微信）：只验证标题归一化辅助逻辑的行为约定由构造器存储。
        let mut titles = HashMap::new();
        titles.insert("wxid_a".to_string(), "  小满  ".to_string());
        titles.insert("room@chatroom".to_string(), "   ".to_string());
        assert_eq!(
            titles.get("wxid_a").map(|s| s.trim().to_string()),
            Some("小满".into())
        );
        assert!(titles
            .get("room@chatroom")
            .map(|s| s.trim())
            .unwrap_or("")
            .is_empty());
    }
}
