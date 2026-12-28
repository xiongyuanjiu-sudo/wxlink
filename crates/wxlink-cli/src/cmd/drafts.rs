//! 待审批草稿队列（draft_mode）的命令行入口。
//!
//! # 端点路由：engine 优先，独立 bot 控制端点兜底
//!
//! 草稿文件虽然和配置文件放在一起，但「批准发送」必须经过宿主（engine 或独立 `wxlink-bot`）：
//! 只有宿主能在发送前重新读白名单、检查 Weixin.dll 版本护栏、
//! 走同一套限流，并通知正在运行的 bot 运行时（群冷却 / 回声去重）。
//! CLI 自己读队列或直连 core 会绕过这些检查。
//!
//! 优先转发给 engine；engine 未运行而独立 `wxlink-bot` 控制端点在跑时，路由到独立 bot。
//! 只在连接尚未建立（请求字节尚未发出）时切换端点，绝不因发送中超时、断开或业务拒绝
//! 换进程重发，避免前一次请求已在执行造成重复发送。
//! 读超时给 30 秒，给审批后的真实发送留足时间，避免 CLI 过早超时让用户重试。

use std::time::Duration;

use serde_json::{Map, Value};
use wxlink_core::WxError;
use wxlink_ipc::{pipe::call_bot_op, Op};

pub fn cmd_drafts(args: &[String]) -> Result<(), WxError> {
    let json_out = args.iter().any(|a| a == "--json");
    let rest: Vec<&str> = args
        .iter()
        .filter(|a| a.as_str() != "--json")
        .map(String::as_str)
        .collect();
    let action = rest.first().copied().unwrap_or("list");

    match action {
        "list" => {
            let data = bot_call(Op::BotDrafts, Map::new())?;
            if json_out {
                print_json(&data);
            } else {
                print_list(&data);
            }
            Ok(())
        }
        "approve" | "reject" => {
            let Some(raw) = rest.get(1) else {
                return Err(WxError::Other(format!(
                    "用法: wxlink drafts {action} <id> [--json]"
                )));
            };
            let id: u64 = raw
                .parse()
                .map_err(|_| WxError::Other(format!("草稿编号必须是正整数: {raw}")))?;
            let op = if action == "approve" {
                Op::BotApprove
            } else {
                Op::BotReject
            };
            let mut params = Map::new();
            params.insert("draft_id".to_string(), serde_json::json!(id));
            let data = bot_call(op, params)?;
            if json_out {
                print_json(&data);
            } else if action == "approve" {
                println!(
                    "已批准并发送草稿 #{id} → {}（seq={:?}，剩余 {} 条）",
                    data["target"].as_str().unwrap_or("?"),
                    data["seq"].as_u64(),
                    data["remaining"].as_u64().unwrap_or(0)
                );
                println!("内容: {}", data["text"].as_str().unwrap_or(""));
            } else {
                println!(
                    "已拒绝草稿 #{id}，未发送（剩余 {} 条）",
                    data["remaining"].as_u64().unwrap_or(0)
                );
            }
            Ok(())
        }
        other => Err(WxError::Other(format!(
            "未知 drafts 子命令: {other}（可用: list / approve <id> / reject <id>）"
        ))),
    }
}

/// 统一走 `call_bot_op` 路由（engine 优先、独立 bot 控制端点兜底），错误转成中文 `WxError`。
fn bot_call(op: Op, params: Map<String, Value>) -> Result<Value, WxError> {
    let mut params = params;
    params.insert(
        wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
        Value::String("cli".to_string()),
    );
    call_bot_op(op, params, Some(Duration::from_secs(30))).map_err(|e| WxError::Other(e.message))
}

fn print_json(v: &serde_json::Value) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => println!("{s}"),
        Err(_) => println!("{v}"),
    }
}

fn print_list(data: &serde_json::Value) {
    let draft_mode = data["draft_mode"].as_bool().unwrap_or(false);
    let drafts = data["drafts"].as_array().cloned().unwrap_or_default();
    if drafts.is_empty() {
        println!(
            "没有待审批草稿（draft_mode {}）",
            if draft_mode { "已开启" } else { "未开启" }
        );
        return;
    }
    println!(
        "待审批草稿 {} 条（draft_mode {}）：",
        drafts.len(),
        if draft_mode { "已开启" } else { "未开启" }
    );
    for d in &drafts {
        let id = d["id"].as_u64().unwrap_or(0);
        let target = d["target"].as_str().unwrap_or("?");
        let source = d["source"].as_str().unwrap_or("?");
        let reply = truncate(d["reply"].as_str().unwrap_or(""), 100);
        let incoming = truncate(d["incoming_text"].as_str().unwrap_or(""), 60);
        let mut src = source.to_string();
        if let Some(ms) = d["llm_ms"].as_u64() {
            src.push_str(&format!(" {ms}ms"));
        }
        println!("#{id} → {target} [{src}]");
        println!("   收到: {incoming}");
        println!("   回复: {reply}");
        if let Some(id) = d["id"].as_u64() {
            println!("   批准: wxlink drafts approve {id} / 拒绝: wxlink drafts reject {id}");
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        format!("{}…", chars[..n].iter().collect::<String>())
    }
}
