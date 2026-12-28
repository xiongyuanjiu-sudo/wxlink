//! 模型目录（OpenAI 兼容 `GET {base_url}/models`）与账户余额（`GET /user/balance`）只读查询。
//!
//! 只发 HTTP GET、绝不调用任何微信接口，也不往聊天补全接口发测试消息烧钱。错误信息全部脱敏 api_key。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::http;
use crate::model::CancelFlag;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteModel {
    pub id: String,
    pub owned_by: Option<String>,
    pub context_length: Option<u32>,
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub supports_images: Option<bool>,
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceLine {
    pub currency: String,
    pub total_balance: String,
    pub granted_balance: String,
    pub topped_up_balance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceInfo {
    pub is_available: Option<bool>,
    pub balances: Vec<BalanceLine>,
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "***")
    }
}

fn http_err_text(prefix: &str, e: &http::HttpError, api_key: &str) -> String {
    let clean = redact_secret(&format!("{e}"), api_key);
    let clean_body = redact_secret(&e.body, api_key);
    let snippet: String = clean_body.trim().chars().take(160).collect();
    match e.kind {
        http::HttpErrorKind::Timeout => format!("{prefix}超时（请检查网络或接口地址是否可达）"),
        http::HttpErrorKind::Connect => format!("{prefix}连接失败（{clean}）"),
        http::HttpErrorKind::Cancelled => format!("{prefix}已取消"),
        _ => format!("{prefix}网络请求失败（{clean} {snippet}）"),
    }
}

fn status_err_text(prefix: &str, status: u16, body: &str, api_key: &str) -> String {
    let snippet: String = redact_secret(body, api_key)
        .trim()
        .chars()
        .take(160)
        .collect();
    match status {
        401 | 403 => format!("{prefix}密钥无效或无权限（HTTP {status}），请检查 api_key"),
        429 => format!("{prefix}触发接口限流（HTTP 429），请稍后再试"),
        404 => format!("{prefix}接口不存在（HTTP 404），请确认接口地址是否需要带 /v1 路径"),
        _ => format!("{prefix}HTTP {status}：{snippet}"),
    }
}

fn validate_base_url(base_url: &str) -> Result<String, String> {
    let b = base_url.trim().trim_end_matches('/');
    if !(b.starts_with("http://") || b.starts_with("https://")) {
        return Err(format!(
            "接口地址必须以 http:// 或 https:// 开头（当前：{base_url}）"
        ));
    }
    Ok(b.to_string())
}

pub fn normalize_models_url(base_url: &str) -> Result<String, String> {
    let b = validate_base_url(base_url)?;
    if b.ends_with("/models") {
        Ok(b)
    } else {
        Ok(format!("{b}/models"))
    }
}

pub fn normalize_balance_url(base_url: &str) -> Result<String, String> {
    let b = validate_base_url(base_url)?;
    // DeepSeek 余额接口在根路径 /user/balance（base_url 通常配成 .../v1，这里去掉末尾 /v1 拼接）
    let root = b.strip_suffix("/v1").unwrap_or(&b);
    Ok(format!("{root}/user/balance"))
}

fn val_str(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 拉取端点可用模型列表（解析 OpenAI 兼容 `{"data":[{"id":"...","owned_by":"..."}]}`，去重并按模型名排序）。
pub fn fetch_models(
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    cancel: &CancelFlag,
) -> Result<Vec<RemoteModel>, String> {
    let url = normalize_models_url(base_url)?;
    let key = api_key.trim();
    let token = if key.is_empty() { None } else { Some(key) };
    let timeout = Duration::from_secs(timeout_secs.clamp(2, 30));
    let resp = http::get_collect(&url, token, timeout, cancel)
        .map_err(|e| http_err_text("拉取模型列表", &e, key))?;
    if !(200..300).contains(&resp.status) {
        return Err(status_err_text(
            "拉取模型列表失败：",
            resp.status,
            &resp.body,
            key,
        ));
    }
    let v: serde_json::Value =
        serde_json::from_str(&resp.body).map_err(|e| format!("模型列表响应不是合法 JSON：{e}"))?;
    let arr = v.get("data").and_then(|d| d.as_array()).ok_or_else(|| {
        "模型列表响应缺少 data 数组（该端点可能不是 OpenAI 兼容 /models 接口）".to_string()
    })?;

    let mut map = std::collections::BTreeMap::new();
    for item in arr {
        let Some(id) = item
            .get("id")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let owned_by = item
            .get("owned_by")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        let ctx = item
            .get("context_length")
            .or_else(|| item.get("max_context_length"))
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok());
        let max_out = item
            .get("max_output_tokens")
            .or_else(|| item.get("max_completion_tokens"))
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok());
        let supports_images = item.get("supports_images").and_then(|x| x.as_bool());
        let input_modalities = item
            .get("input_modalities")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            });
        map.entry(id.to_string()).or_insert(RemoteModel {
            id: id.to_string(),
            owned_by,
            context_length: ctx,
            max_output_tokens: max_out,
            supports_images,
            input_modalities,
        });
        if map.len() >= 2_000 {
            break;
        }
    }
    Ok(map.into_values().collect())
}

/// 查询账户余额（DeepSeek 等平台的 `/user/balance` 接口）。
pub fn fetch_balance(
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    cancel: &CancelFlag,
) -> Result<BalanceInfo, String> {
    let url = normalize_balance_url(base_url)?;
    let key = api_key.trim();
    if key.is_empty() {
        return Err("查询账户余额需要填写 api_key（本地无密钥模型无需查询账户余额）".to_string());
    }
    let timeout = Duration::from_secs(timeout_secs.clamp(2, 30));
    let resp = http::get_collect(&url, Some(key), timeout, cancel)
        .map_err(|e| http_err_text("查询账户余额", &e, key))?;
    if resp.status == 404 || resp.status == 405 {
        return Err("该模型平台不支持自动余额查询接口（/user/balance 不可用，目前 DeepSeek 等部分平台支持）。请以服务商官网控制台余额为准，或使用上方本地精确计费台账。".to_string());
    }
    if !(200..300).contains(&resp.status) {
        return Err(status_err_text(
            "查询账户余额失败：",
            resp.status,
            &resp.body,
            key,
        ));
    }
    let v: serde_json::Value =
        serde_json::from_str(&resp.body).map_err(|e| format!("余额响应不是合法 JSON：{e}"))?;
    let mut balances = Vec::new();
    if let Some(arr) = v.get("balance_infos").and_then(|x| x.as_array()) {
        for item in arr {
            balances.push(BalanceLine {
                currency: item
                    .get("currency")
                    .and_then(val_str)
                    .unwrap_or_else(|| "CNY".into()),
                total_balance: item
                    .get("total_balance")
                    .and_then(val_str)
                    .unwrap_or_else(|| "0".into()),
                granted_balance: item
                    .get("granted_balance")
                    .and_then(val_str)
                    .unwrap_or_else(|| "0".into()),
                topped_up_balance: item
                    .get("topped_up_balance")
                    .and_then(val_str)
                    .unwrap_or_else(|| "0".into()),
            });
        }
    } else if v.get("total_balance").is_some() {
        // 兼容直接平铺返回余额对象的网关
        balances.push(BalanceLine {
            currency: v
                .get("currency")
                .and_then(val_str)
                .unwrap_or_else(|| "CNY".into()),
            total_balance: v
                .get("total_balance")
                .and_then(val_str)
                .unwrap_or_else(|| "0".into()),
            granted_balance: v
                .get("granted_balance")
                .and_then(val_str)
                .unwrap_or_else(|| "0".into()),
            topped_up_balance: v
                .get("topped_up_balance")
                .and_then(val_str)
                .unwrap_or_else(|| "0".into()),
        });
    }
    Ok(BalanceInfo {
        is_available: v.get("is_available").and_then(|x| x.as_bool()),
        balances,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn mock_server_once(
        status: u16,
        body: &str,
        captured: std::sync::mpsc::Sender<String>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_owned = body.to_string();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let _ = captured.send(head);
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_owned}",
                body_owned.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn fetch_models_uses_get_and_parses_deduped_sorted() {
        let (tx, rx) = std::sync::mpsc::channel();
        let base = mock_server_once(
            200,
            r#"{"data":[{"id":"z-model","owned_by":"org","supports_images":true,"input_modalities":["text","image"]},{"id":"deepseek-chat","owned_by":"ds"},{"id":"deepseek-chat"},{"id":""}]}"#,
            tx,
        );
        let models = fetch_models(&base, "sk-test-secret", 5, &CancelFlag::new()).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "deepseek-chat");
        assert_eq!(models[1].id, "z-model");
        assert_eq!(models[0].supports_images, None);
        assert_eq!(models[1].supports_images, Some(true));
        assert_eq!(
            models[1].input_modalities,
            Some(vec!["text".to_string(), "image".to_string()])
        );
        let req_head = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            req_head.starts_with("GET /v1/models HTTP/1.1"),
            "{req_head}"
        );
        assert!(
            req_head.contains("Authorization: Bearer sk-test-secret"),
            "{req_head}"
        );
    }

    #[test]
    fn fetch_models_error_redacts_api_key_and_balance_url_strips_v1() {
        let (tx1, _rx1) = std::sync::mpsc::channel();
        let base401 = mock_server_once(401, r#"{"error":"bad key sk-leak-me-123"}"#, tx1);
        let err401 = fetch_models(&base401, "sk-leak-me-123", 5, &CancelFlag::new()).unwrap_err();
        assert!(err401.contains("HTTP 401"), "{err401}");
        assert!(
            !err401.contains("sk-leak-me-123"),
            "401 错误信息绝不能泄露 key: {err401}"
        );

        // 400 会附带截断的服务端正文片段，必须走脱敏把回显的 key 替换成 ***
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let base400 = mock_server_once(400, r#"{"error":"invalid param for sk-leak-me-123"}"#, tx2);
        let err400 = fetch_models(&base400, "sk-leak-me-123", 5, &CancelFlag::new()).unwrap_err();
        assert!(err400.contains("HTTP 400"), "{err400}");
        assert!(
            !err400.contains("sk-leak-me-123"),
            "正文片段绝不能泄露完整 key: {err400}"
        );
        assert!(err400.contains("***"), "{err400}");

        assert_eq!(
            normalize_balance_url("https://api.deepseek.com/v1").unwrap(),
            "https://api.deepseek.com/user/balance"
        );
        assert_eq!(
            normalize_balance_url("https://api.deepseek.com/v1/").unwrap(),
            "https://api.deepseek.com/user/balance"
        );
    }
    #[test]
    fn fetch_balance_parses_cny_balances() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"48.50","granted_balance":"10.00","topped_up_balance":"38.50"}]}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(resp.as_bytes());
        });
        let info = fetch_balance(&format!("http://{addr}/v1"), "k", 5, &CancelFlag::new()).unwrap();
        assert_eq!(info.is_available, Some(true));
        assert_eq!(info.balances.len(), 1);
        assert_eq!(info.balances[0].total_balance, "48.50");
        assert_eq!(info.balances[0].currency, "CNY");
    }
}
