// 工具清单是一个不断增长的 json! 字面量；默认 128 层递归在 29 个工具时不够。
#![recursion_limit = "512"]

//! wxlink-mcp —— 微信 MCP 服务器。
//!
//! 传输：stdio，每行一个 JSON-RPC 2.0 对象。
//!
//! # 并发模型（v2：支持服务端推送）
//!
//! 旧版是纯同步的：
//!
//! \`\`\`text
//! for line in stdin.lines() { let resp = handle(line); write(resp); }
//! \`\`\`
//!
//! 一旦某个工具（比如 `wx_watch`）阻塞住，整个进程就卡死，
//! **既读不到新请求，也没法主动推消息**。
//!
//! 现在分三部分：
//!
//! | 线程 | 职责 |
//! |---|---|
//! | 主线程 | 读 stdin；快路径直接处理 `ping`/`tools/list`/`logging/setLevel` 与轻量通知，其余丢进队列 |
//! | worker 线程 | 从队列取请求，串行执行长工具等业务调用，执行完直接写 stdout |
//! | 推送线程 | 监控到新消息时直接往输出队列塞 notification |
//!
//! 三个线程共享一个 **输出互斥锁**：stdout 是行协议，
//! 两个线程同时写会把 JSON 撕裂成半行，客户端直接解析失败。

mod access_gate;
mod catalog_tools;
mod content;
#[cfg(feature = "live")]
mod engine_client;
mod impl_tools;
#[cfg(feature = "live")]
mod impl_tools_live;
mod io_bus;
#[cfg(feature = "live")]
mod push;
mod rpc;
mod tools;
#[cfg(feature = "live")]
mod uia_policy;
#[cfg(feature = "live")]
mod uia_tools;
mod vault_tools;

use std::io::BufRead;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use rpc::{Response, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "wxlink";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 全局输出通道。
///
/// **所有**写 stdout 的动作都必须经过 `io_bus::emit_json` / `io_bus::emit_serializable` —— 这是防止 JSON 行被撕裂的唯一保证。
type Out = io_bus::Out;

#[inline]
fn emit(out: &Out, v: &Value) {
    io_bus::emit_json(out, v);
}

/// 已入队请求的 RAII 计数：主线程入队前 +1，随请求一起移交 worker，
/// worker 处理完（含 emit 完响应）离开本轮作用域时 -1。
///
/// 为什么必须在入队前 +1 而不是 worker 取出时才 +1：
/// 旧版只统计 worker 正在执行的那一条，队列里积压的请求不算在途，stdin EOF 时
/// 计数会假性归零。包装结构携带 Arc 后，无论 worker 走哪条 `continue` 分支、
/// 还是 `send` 失败把请求退回主线程直接丢弃，Drop 都会准确减一。
struct PendingGuard(Arc<std::sync::atomic::AtomicUsize>);

impl PendingGuard {
    fn new(c: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(c.clone())
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct QueuedRequest {
    req: rpc::Request,
    _pending: PendingGuard,
}

fn main() {
    // 崩溃留痕。MCP 的 stdout 是协议通道，崩了之后
    // 客户端只会看到「连接断了」，没有任何原因。
    wxlink_ipc::crash::install_panic_hook("mcp");

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr) // stdout 是协议通道，日志只能走 stderr
        .init();

    tracing::info!("wxlink-mcp {SERVER_VERSION} 启动");

    let out: Out = Arc::new(Mutex::new(Box::new(std::io::stdout())));

    // 请求队列：主线程（读 stdin）-> worker（执行）
    let (req_tx, req_rx): (Sender<QueuedRequest>, Receiver<QueuedRequest>) =
        std::sync::mpsc::channel();

    #[cfg(feature = "live")]
    push::init(out.clone());

    // 排队 + 执行中的请求总数：主线程 EOF 后靠它判断「队列是否已排空」。
    let pending_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // worker：串行执行实时工具等长耗时请求
    let worker = {
        let out = out.clone();
        std::thread::Builder::new()
            .name("wxlink-worker".into())
            .spawn(move || {
                for item in req_rx {
                    // 解构出的 _pending 活到本轮循环体末尾：所有 continue 分支与正常路径
                    // 都在 emit 完成后才减计数。
                    let QueuedRequest { req, _pending } = item;
                    let id = req.id.clone().unwrap_or(Value::Null);
                    let is_notification = req.id.is_none();

                    if req.method.is_empty() {
                        if !is_notification {
                            emit(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": INVALID_REQUEST, "message": "缺少 method" }
                                }),
                            );
                        }
                        continue;
                    }

                    let result = dispatch(&req.method, req.params);
                    if is_notification {
                        continue;
                    }
                    let resp = match result {
                        Ok(v) => Response::ok(id, v),
                        Err((code, msg)) => Response::err(id, code, msg),
                    };
                    // 直接序列化 Response，省掉 to_value 深拷贝与二次 DOM 序列化。
                    io_bus::emit_serializable(&out, &resp);
                }
            })
            .expect("启动 worker 线程失败")
    };

    // 主线程：只负责读 stdin 和分发
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("读 stdin 失败: {e}");
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let req: rpc::Request = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("无效 JSON: {e}");
                emit(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": rpc::PARSE_ERROR, "message": e.to_string() }
                    }),
                );
                continue;
            }
        };

        // 控制面快路径：ping / tools/list / logging/setLevel 不依赖 worker 独占状态
        // （push::set_level 内部有全局 Mutex，tools::list 用 OnceLock 模板 + 实时读配置），
        // 直接在主线程处理，避免被 UIA 翻页数百秒、engine 120s 超时的长工具饿死导致客户端断连。
        let is_fast_method = matches!(
            req.method.as_str(),
            "ping" | "tools/list" | "logging/setLevel"
        );
        // 通知按 JSON-RPC 约定不回响应；轻量通知（如 notifications/initialized）在主线程直接处理。
        // 刻意把无 id 的 tools/call 留给 worker 串行执行：不在主线程跑可能阻塞百秒的副作用调用，
        // 也不与 worker 并发展开同一工具。
        let is_light_notification = req.id.is_none() && req.method != "tools/call";

        if req.method.is_empty() && req.id.is_none() {
            continue;
        }
        if is_fast_method || is_light_notification {
            let is_notification = req.id.is_none();
            let result = dispatch(&req.method, req.params);
            if !is_notification {
                let id = req.id.unwrap_or(Value::Null);
                let resp = match result {
                    Ok(v) => Response::ok(id, v),
                    Err((code, msg)) => Response::err(id, code, msg),
                };
                io_bus::emit_serializable(&out, &resp);
            }
            continue;
        }

        // 入队前 +1（PendingGuard 随 item 移交 worker）：保证 EOF 时排队中的请求也被计入。
        let item = QueuedRequest {
            req,
            _pending: PendingGuard::new(&pending_count),
        };
        if req_tx.send(item).is_err() {
            // send 失败返回的 SendError 随即 Drop，内部 _pending 自动减回去，不会虚增计数。
            tracing::error!("worker 已退出");
            break;
        }
    }

    // stdin 关闭 = 客户端断开。
    //
    // ★ 但不能立刻退出 —— worker 线程可能还有排队的请求没处理完。
    //
    // 踩过：用管道把三个请求一次性喂进来（`cat req.txt | wxlink-mcp`），
    // 结果只回了第一个 initialize 的响应，后面两个静默丢失。
    //
    // 原因：主线程读完 stdin 就走到这里退出，整个进程结束，
    // worker 还在处理第二个请求 —— 它的输出永远发不出去。
    //
    // 真实场景也会遇到：客户端可能在发完最后一句话后立刻关闭 stdin
    // （某些脚本化客户端就是这样）。丢了最后一个工具调用，
    // 表现是「AI 说它调了工具，但什么都没发生」。
    //
    // 修法：drop 掉发送端让 worker 处理完剩余请求后退出循环，同时用覆盖排队的计数有界等待。
    drop(req_tx);

    // 每 20ms 轮询 pending_count，最多等 15 秒；超时绝不无限等（客户端可能已断开无人收响应）。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while pending_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        if std::time::Instant::now() >= deadline {
            tracing::warn!("关闭时仍有请求未完成，已满 15 秒上限，不再等待直接退出");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // 只在 worker 已自然结束时 join 回收；未结束则不 join，进程退出后由 OS 回收线程，
    // 消除「计数已归零但 worker 卡在收尾」等任何分支下的无界 join。
    if worker.is_finished() {
        let _ = worker.join();
    }

    // 停掉后台监控再退出。
    #[cfg(feature = "live")]
    push::shutdown();
    tracing::info!("wxlink-mcp 退出");
}

/// 方法分发。
fn dispatch(method: &str, params: Option<Value>) -> Result<Value, (i32, String)> {
    tracing::debug!("method={method}");

    match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {
                "tools": {},
                // ★ 声明支持服务端推送
                "logging": {}
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            }
        })),

        "notifications/initialized" => Ok(json!({})),

        // 客户端调节日志级别。我们只用 info 推业务事件，按它的要求过滤。
        "logging/setLevel" => {
            #[cfg(feature = "live")]
            {
                let level = params
                    .as_ref()
                    .and_then(|p| p.get("level"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("info");
                push::set_level(level);
            }
            Ok(json!({}))
        }

        "tools/list" => Ok(tools::list()),

        "tools/call" => {
            let p = params.ok_or((INVALID_PARAMS, "缺少 params".to_string()))?;
            let name = p["name"]
                .as_str()
                .ok_or((INVALID_PARAMS, "缺少 params.name".to_string()))?;
            let args = p.get("arguments").cloned().unwrap_or(json!({}));
            impl_tools::call(name, &args)
        }

        "ping" => Ok(json!({})),

        other => Err((METHOD_NOT_FOUND, format!("未知方法: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn pending_guard_counts_until_drop_including_early_drop() {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = PendingGuard::new(&counter);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        {
            let _second = PendingGuard::new(&counter);
            assert_eq!(counter.load(Ordering::SeqCst), 2);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 1, "提前离开作用域也应减一");
        drop(first);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fast_path_methods_are_pure_or_mutex_guarded() {
        let ping = dispatch("ping", None).expect("ping 应成功");
        assert_eq!(ping, json!({}));
        let list = dispatch("tools/list", None).expect("tools/list 应成功");
        assert!(list["tools"].is_array());
        let level = dispatch("logging/setLevel", Some(json!({"level": "info"})));
        assert_eq!(level, Ok(json!({})));
    }

    #[test]
    fn tools_list_is_computed_per_request_and_access_status_routes_locally() {
        let first = dispatch("tools/list", None).expect("tools/list 第一次调用");
        let second = dispatch("tools/list", None).expect("tools/list 第二次调用");
        assert_eq!(first, second);
        assert!(first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "wx_access_status"));

        let tool_name = "wx_access_status";
        let resp = dispatch(
            "tools/call",
            Some(json!({"name": tool_name, "arguments": {}})),
        )
        .expect("tools/call wx_access_status 应走通");
        assert_eq!(resp["isError"], false);
        let inner: Value =
            serde_json::from_str(resp["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["ok"], true);
        assert_eq!(inner["principal"], "mcp");
    }
}
