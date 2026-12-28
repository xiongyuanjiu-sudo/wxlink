//! MCP `content` 结果包装：离线档案工具与实时转发共用。
use serde_json::Value;
use wxlink_ipc::ErrorInfo;

/// 借用字段直接序列化，省去先建 `json!` Value 树的分配；键与 null 语义与原完全一致。
#[derive(serde::Serialize)]
struct ErrorPayload<'a> {
    ok: bool,
    code: &'a str,
    message: &'a str,
    retry_after_ms: Option<u64>,
    retryable: bool,
}

/// 把 engine 的 ErrorInfo 转成 MCP 的 isError 内容。
pub fn error_to_content(e: &ErrorInfo) -> Value {
    let payload = ErrorPayload {
        ok: false,
        code: e.code.as_str(),
        message: e.message.as_str(),
        retry_after_ms: e.retry_after_ms,
        // rate_limited 但 retry_after_ms 为 0 表示「别重试」
        retryable: e.retry_after_ms.map(|v| v > 0).unwrap_or(false),
    };
    serde_json::json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&payload).unwrap_or_default()
        }],
        "isError": true
    })
}

/// 把成功的数据包装成 MCP content。
pub fn ok_to_content(data: &Value) -> Value {
    serde_json::json!({
        "content": [{
            "type": "text",
            // 紧凑 JSON 语义等价，省掉大量缩进换行转义与 LLM token；序列化失败不 panic
            "text": serde_json::to_string(data).unwrap_or_default()
        }],
        "isError": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wxlink_ipc::ErrorInfo;

    #[test]
    fn ok_content_shape() {
        let v = ok_to_content(&serde_json::json!({"count": 3}));
        assert_eq!(v["isError"], false);
        assert_eq!(v["content"][0]["type"], "text");
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["count"], 3);
    }

    #[test]
    fn rate_limited_error_carries_retry_hint() {
        // 这类错误不能显示成「失败」，要让客户端知道等多久
        let e = ErrorInfo {
            code: "rate_limited".into(),
            message: "太快了".into(),
            retry_after_ms: Some(1500),
        };
        let v = error_to_content(&e);
        assert_eq!(v["isError"], true);
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["code"], "rate_limited");
        assert_eq!(inner["retry_after_ms"], 1500);
        assert_eq!(inner["retryable"], true);
    }

    #[test]
    fn zero_retry_after_means_dont_retry() {
        // quiet_hours 时段 retry_after_ms = 0，客户端应当直接放弃
        let e = ErrorInfo {
            code: "rate_limited".into(),
            message: "静音时段".into(),
            retry_after_ms: Some(0),
        };
        let v = error_to_content(&e);
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["retryable"], false, "0 表示别重试");
    }

    #[test]
    fn engine_unavailable_error_is_actionable() {
        // 错误信息必须告诉用户「去启动 engine」
        let e = ErrorInfo::new("engine_unavailable", "engine 没在运行: 管道不存在");
        let v = error_to_content(&e);
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["code"], "engine_unavailable");
        assert!(inner["message"].as_str().unwrap().contains("engine"));
    }

    #[test]
    fn compact_serialization_keeps_null_retry_after_and_keys() {
        let e = ErrorInfo::new("not_allowed", "不在白名单");
        let v = error_to_content(&e);
        let text = v["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains('\n'), "错误 JSON 应为紧凑格式: {text}");
        let inner: Value = serde_json::from_str(text).unwrap();
        assert_eq!(inner["ok"], false);
        assert_eq!(inner["retry_after_ms"], Value::Null);
        assert_eq!(inner["retryable"], false);
        assert_eq!(
            inner.as_object().unwrap().len(),
            5,
            "字段集合必须与原版完全一致"
        );

        let ok = ok_to_content(&serde_json::json!({"b": 2, "a": [1, 2]}));
        let ok_text = ok["content"][0]["text"].as_str().unwrap();
        assert!(!ok_text.contains('\n'), "成功 JSON 应为紧凑格式: {ok_text}");
    }
}
