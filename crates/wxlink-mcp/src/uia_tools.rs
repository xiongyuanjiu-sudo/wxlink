//! 外部 UIA＋窗口消息路线的 MCP 工具。
//!
//! 与 engine 的 `wx_send` 完全独立：这里不注入、不加载 payload、也不需要
//! engine 在跑。它只操作当前交互桌面上的可见微信窗口，写入会让微信自己激活
//! 到前台，适合作为备用发送/界面核对通道。已有 `wxlink-engine` 的注入发送
//! 仍是主写入链路；不要对同一条消息自动同时调用两条链路。

use std::time::Duration;

use serde_json::{json, Value};

use wxlink_ipc::ErrorInfo;
use wxlink_uia::{SendOptions, Uia, UiaError};

use crate::content::{error_to_content, ok_to_content};

const INVALID_PARAMS: i32 = -32602;

pub fn call(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    if !args.is_object() {
        return Err((INVALID_PARAMS, "arguments 必须是 JSON 对象".into()));
    }
    match run(name, args) {
        Ok(data) => Ok(ok_to_content(&data)),
        Err(UiaError::InvalidArgument(message)) => Err((INVALID_PARAMS, message)),
        Err(error) => Ok(error_to_content(&ErrorInfo::new(
            error.code(),
            error.to_string(),
        ))),
    }
}

fn run(name: &str, args: &Value) -> Result<Value, UiaError> {
    let hwnd = optional_i64(args, "hwnd")?;
    match name {
        "wx_uia_status" => {
            let status = Uia::attach(hwnd)?.status()?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "injects": false,
                "status": status,
            }))
        }
        "wx_uia_conversations" => {
            let chats = Uia::attach(hwnd)?.conversations()?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "read_only": true,
                "count": chats.len(),
                "conversations": chats,
            }))
        }
        "wx_uia_messages" => {
            let pages = optional_usize(args, "history_pages", 0, 100)?;
            let pause_ms = optional_usize(args, "pause_ms", 180, 5_000)?;
            let uia = Uia::attach(hwnd)?;
            if pages == 0 {
                let snapshot = uia.messages()?;
                Ok(json!({
                    "ok": true,
                    "route": "uia_external",
                    "read_only": true,
                    "conversation": snapshot.conversation,
                    "visible_count": snapshot.messages.len(),
                    "list_bounds": snapshot.list_bounds,
                    "messages": snapshot.messages,
                }))
            } else {
                let history = uia.history(pages, Duration::from_millis(pause_ms as u64))?;
                Ok(json!({
                    "ok": true,
                    "route": "uia_external",
                    "read_only": true,
                    "history": history,
                }))
            }
        }
        "wx_uia_search" => {
            let keyword = req_str(args, "keyword")?;
            let results = Uia::attach(hwnd)?.search(&keyword)?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "keyword": keyword,
                "count": results.len(),
                "results": results,
            }))
        }
        "wx_uia_open" => {
            let conversation = req_str(args, "conversation")?;
            let opened = Uia::attach(hwnd)?.open_chat(&conversation)?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "opened": opened,
            }))
        }
        "wx_uia_draft" => {
            let text = req_str(args, "text")?;
            let receipt = Uia::attach(hwnd)?.set_draft(&text)?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "foreground_side_effect": true,
                "sent": false,
                "draft": receipt,
            }))
        }
        "wx_uia_send" => {
            let target = req_str(args, "target")?;
            let text = req_str(args, "text")?;
            let options = SendOptions {
                dry_run: args
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                overwrite_draft: args
                    .get("overwrite_draft")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let receipt = Uia::attach(hwnd)?.send_text(&target, &text, options)?;
            Ok(json!({
                "ok": true,
                "route": "uia_external",
                "injects": false,
                "may_activate_foreground": true,
                "receipt": receipt,
            }))
        }
        other => Err(UiaError::InvalidArgument(format!("未知 UIA 工具: {other}"))),
    }
}

fn req_str(args: &Value, key: &str) -> Result<String, UiaError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| UiaError::InvalidArgument(format!("缺少必填字符串参数 {key:?}")))
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, UiaError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| UiaError::InvalidArgument(format!("{key} 必须是整数"))),
    }
}

fn optional_usize(args: &Value, key: &str, default: usize, max: usize) -> Result<usize, UiaError> {
    let value = match args.get(key) {
        None | Some(Value::Null) => return Ok(default),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| UiaError::InvalidArgument(format!("{key} 必须是非负整数")))?,
    };
    let value =
        usize::try_from(value).map_err(|_| UiaError::InvalidArgument(format!("{key} 超出范围")))?;
    if value > max {
        return Err(UiaError::InvalidArgument(format!(
            "{key} 上限为 {max}，收到 {value}"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_arguments_are_rpc_errors_not_tool_failures() {
        let err = call("wx_uia_send", &json!({"target": "x"})).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
        assert!(err.1.contains("text"));
        let err = call("wx_uia_messages", &json!({"history_pages": 101})).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
        let err = call("wx_uia_status", &json!([])).unwrap_err();
        assert_eq!(err.0, INVALID_PARAMS);
    }

    #[test]
    fn optional_parameters_are_range_checked() {
        assert_eq!(
            optional_usize(&json!({}), "pause_ms", 180, 5000).unwrap(),
            180
        );
        assert!(optional_usize(&json!({"history_pages": -1}), "history_pages", 0, 100).is_err());
        assert!(optional_usize(&json!({"pause_ms": 5001}), "pause_ms", 180, 5000).is_err());
        assert_eq!(
            optional_i64(&json!({"hwnd": 68208}), "hwnd").unwrap(),
            Some(68208)
        );
        assert!(optional_i64(&json!({"hwnd": "68208"}), "hwnd").is_err());
    }
}
