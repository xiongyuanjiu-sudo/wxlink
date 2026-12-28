//! engine 客户端：MCP 侧所有业务调用都走这里。
//!
//! # 为什么 MCP 不直接调 core 了
//!
//! 旧的 MCP 直接 `Service::new(...)` 然后注入微信。问题是：
//!
//! - GUI 可能同时开着（它也注入）
//! - 用户可能同时跑着 wxlink-bot.exe
//!
//! 两边各跑一个监视线程 → **同一条消息被回复两次**。
//!
//! 现在 MCP 变成一个**纯客户端**：所有业务操作转给 engine，
//! 自己只负责 MCP 协议层（stdio + JSON-RPC）。

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use wxlink_ipc::pipe::{connect_named, CallError, Connection};
use wxlink_ipc::{ErrorInfo, Op, Request, ServerMsg, PROTO_VERSION};

// # 为什么没有「直连 core」的降级模式
//
// 本来设计过 Mode::Direct —— engine 没跑时 MCP 自己注入。
// 但那是**危险的**：
//
// GUI 或 wxlink-bot 可能正在跑，它们各自有监视线程。
// MCP 再自己注入一份，就变成三份注入、两份监视线程，
// 同一条消息会被回复多次。
//
// 而且「engine 没跑」这个状态本身就该被暴露出来，
// 让用户去启动它，而不是让 MCP 偷偷绕过。
//
// 所以：**MCP 只做客户端**。engine 没跑就明确报错。

thread_local! {
    /// 当前线程的请求序号（0 保留给事件）。engine 每次连接都会起多个 OS 线程，跨连接同 id 日志也难对账。
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
    /// 当前线程私有的长连接缓存（按管道全名区分）：绝不跨线程共享句柄，也不用 try_clone 双句柄读写。
    static CACHED_CONN: RefCell<Option<(String, Connection)>> = const { RefCell::new(None) };
}

fn allocate_request_id() -> u64 {
    NEXT_ID.with(|cell| {
        let mut id = cell.get();
        if id == 0 {
            id = 1;
        }
        cell.set(id.wrapping_add(1).max(1));
        id
    })
}

fn store_cached_connection(pipe: &str, conn: Connection) {
    CACHED_CONN.with(|slot| {
        *slot.borrow_mut() = Some((pipe.to_string(), conn));
    });
}

/// engine 客户端。即使调用方每次新建 `EngineClient::new()`，底层长连接也按 worker 线程复用。
pub struct EngineClient {
    pipe: String,
}

impl EngineClient {
    pub fn new() -> Self {
        Self {
            pipe: wxlink_ipc::pipe::active_pipe_name(),
        }
    }

    /// 发一个请求，等响应（默认响应超时 120s）。
    pub fn call(&mut self, op: Op, params: Map<String, Value>) -> Result<Value, ErrorInfo> {
        self.call_with_timeout(op, params, Duration::from_secs(120))
    }

    /// 在指定响应预算内发一个请求并等匹配 `id` 的响应。
    ///
    /// # 为什么复用线程私有连接且绝不自动重发
    ///
    /// 单 worker 模型下同一线程天然一问一答：忽略穿插的广播 Event、按 `r.id == 本次 id` 配对响应即可。
    /// 一旦请求进入发送阶段，出错或超时说明对端可能已收到写请求（如 `wx_send`），此时只丢弃本地缓存连接，
    /// **绝不自动重连重发**，避免重复发微信消息；下一次调用会自然建立新连接。
    /// 业务拒绝（`r.ok == false`）是明确回包，帧边界仍同步，连接继续放回缓存复用。
    pub fn call_with_timeout(
        &mut self,
        op: Op,
        params: Map<String, Value>,
        timeout: Duration,
    ) -> Result<Value, ErrorInfo> {
        // 测试离线短路必须放在任何缓存读取与管道连接之前，绝不碰真实线上管道。
        if cfg!(test) {
            return Err(ErrorInfo::new("engine_unavailable", "模拟 engine 离线"));
        }

        // 与 call_once_named 完全一致的扁平 wire 结构：{id, v, op, ...params}。
        // 统一打上 client_origin="mcp"：即使绕过 forward 直接调 EngineClient（如 Op::Status），
        // engine 侧访问控制也按 MCP 主体而非 Other 判定（engine dispatch 会先剥离该键再做业务参数解析）。
        let id = allocate_request_id();
        let req = Request {
            id,
            v: PROTO_VERSION,
            op: op.as_str().to_string(),
            params: crate::access_gate::with_mcp_origin(params),
        };
        let text = serde_json::to_string(&req)
            .map_err(|e| CallError::Protocol(format!("请求序列化失败: {e}")).into_error_info())?;

        // 取出后所有权归本次调用：失败/超时直接随函数返回 drop，不会把半开或残留半帧的连接留在缓存里。
        let cached = CACHED_CONN.with(|slot| slot.borrow_mut().take());
        let mut conn = match cached {
            Some((cached_pipe, conn)) if cached_pipe == self.pipe => conn,
            _ => connect_named(&self.pipe, 2000)
                .map_err(|e| CallError::Connect(e).into_error_info())?,
        };
        conn.send(&text)
            .map_err(|e| CallError::Transport(e).into_error_info())?;

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(CallError::ReadTimeout(timeout).into_error_info());
            }
            let remaining = deadline.saturating_duration_since(now);
            match conn.recv_timeout(remaining) {
                Ok(Some(text)) => match ServerMsg::parse(&text) {
                    // engine 向所有在线连接广播事件；worker 连接不订阅事件，读到就丢弃以免污染下次响应匹配。
                    Ok(ServerMsg::Event(_)) => {}
                    Ok(ServerMsg::Response(r)) => {
                        if r.id != id {
                            continue;
                        }
                        if r.ok {
                            let data = r.data.unwrap_or(Value::Null);
                            store_cached_connection(&self.pipe, conn);
                            return Ok(data);
                        }
                        let info = r.error.unwrap_or_else(|| {
                            ErrorInfo::new("internal", "engine 返回失败但没给 error 字段")
                        });
                        store_cached_connection(&self.pipe, conn);
                        return Err(CallError::Remote(info).into_error_info());
                    }
                    Err(e) => {
                        return Err(CallError::Protocol(format!(
                            "响应解析失败: {e}; 原文: {text}"
                        ))
                        .into_error_info());
                    }
                },
                // 超时切片内未收满完整帧（recv_timeout 内部保留半帧缓冲），回循环头核对总 deadline。
                Ok(None) => {}
                Err(e) => return Err(CallError::Transport(e).into_error_info()),
            }
        }
    }
}

impl Default for EngineClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_ids_start_at_one() {
        NEXT_ID.with(|cell| {
            let prev = cell.replace(1);
            assert_eq!(allocate_request_id(), 1);
            assert_eq!(allocate_request_id(), 2);
            assert_eq!(allocate_request_id(), 3);
            cell.set(prev);
        });
    }

    #[test]
    fn client_ids_wrap_and_never_use_zero() {
        NEXT_ID.with(|cell| {
            let prev = cell.replace(u64::MAX);
            assert_eq!(allocate_request_id(), u64::MAX);
            assert_eq!(allocate_request_id(), 1, "0 是事件专用 id，回绕必须跳过");
            cell.set(prev);
        });
    }

    #[test]
    fn test_build_never_touches_pipe_cache() {
        let mut c = EngineClient::new();
        let err = c
            .call_with_timeout(Op::Status, Map::new(), Duration::from_millis(5))
            .unwrap_err();
        assert_eq!(err.code, "engine_unavailable");
        let cached_is_empty = CACHED_CONN.with(|slot| slot.borrow().is_none());
        assert!(cached_is_empty, "cfg!(test) 短路不得写入连接缓存");
    }
}
