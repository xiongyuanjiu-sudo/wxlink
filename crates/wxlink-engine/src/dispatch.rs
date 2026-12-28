//! 请求分发：把 CtrlOp 变成具体动作。
//!
//! # 为什么单独成模块
//!
//! `main.rs` 要管 accept 循环、线程、生命周期。
//! 分发逻辑放进去会让那个文件难以阅读，而且没法单独测。
//!
//! 这里只依赖 `Engine` 的方法，不碰管道和线程。

use std::path::Path;

use serde_json::{json, Value};

use wxlink_core::error::WxError;
use wxlink_ipc::{ErrorInfo, Op, Request, Response, PROTO_VERSION};
use wxlink_paths::access;

use crate::engine::{BotTestPrepared, Engine};

/// 解析 `bot_test` 参数并准备试算：把慢模型调用隔离成可后台执行的 `BotTestPrepared::Async`。
///
/// 只读工作池 worker 调用它拿到 `Async` 后由池内 worker 执行并通过 `Pending.reply` 回包；
/// `dispatch_from`（测试/同步调用方）对 `Async` 走同步执行，两条路径共享完全相同的参数校验与结果契约。
#[derive(Debug, Clone)]
pub(crate) struct BotTestParams {
    pub target: String,
    pub text: String,
    pub sender: Option<String>,
    pub is_group: Option<bool>,
    pub include_images: bool,
    pub mode: Option<String>,
}

pub(crate) fn parse_bot_test_params(
    p: &serde_json::Map<String, Value>,
) -> Result<BotTestParams, ErrorInfo> {
    let target = p.get("target").and_then(|v| v.as_str()).unwrap_or("");
    let text = get_str(p, "text")?;
    if text.trim().is_empty() {
        return Err(ErrorInfo::new("bad_params", "试算消息 text 不能为空"));
    }
    let sender = p.get("sender").and_then(|v| v.as_str()).map(str::to_string);
    let is_group = get_opt_bool(p, "is_group");
    let include_images = get_opt_bool(p, "include_images").unwrap_or(false);
    let mode = match p.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t != "reply" && t != "context_only" {
                return Err(ErrorInfo::new(
                    "bad_params",
                    "mode 必须是 reply 或 context_only",
                ));
            }
            Some(t.to_string())
        }
        Some(_) => {
            return Err(ErrorInfo::new(
                "bad_params",
                "mode 必须是 reply 或 context_only",
            ));
        }
    };
    Ok(BotTestParams {
        target: target.to_string(),
        text,
        sender,
        is_group,
        include_images,
        mode,
    })
}

/// 同步沙盒试算入口（供 `dispatch_from` 与单测直接调用；线上 `main.rs` 走 `read_pool` 把准备与模型一起下放 worker）。
pub fn prepare_bot_test_request(
    engine: &Engine,
    p: &serde_json::Map<String, Value>,
) -> Result<BotTestPrepared, ErrorInfo> {
    let bp = parse_bot_test_params(p)?;
    engine.prepare_bot_test(
        &bp.target,
        &bp.text,
        bp.sender.as_deref(),
        bp.is_group,
        bp.mode.as_deref(),
        bp.include_images,
    )
}

/// 有界队列满 / 后台读繁忙时立即返回的标准错误（客户端按 `retry_after_ms` 退避，不阻塞连接线程）。
pub(crate) fn server_busy_error(what: &str, retry_after_ms: u64) -> ErrorInfo {
    let mut e = ErrorInfo::new(
        "server_busy",
        format!("{what} 当前繁忙或排队已满，请稍后重试"),
    );
    e.retry_after_ms = Some(retry_after_ms);
    e
}

pub(crate) fn server_busy_response(id: u64, what: &str, retry_after_ms: u64) -> Response {
    Response::err(id, server_busy_error(what, retry_after_ms))
}

/// 后台只读 worker 的轻量分发：处理 Read / ReadMedia / Search / Tables / Sessions / Backup，绝不接触 `Engine` 可变状态。
///
/// 参数校验、默认值夹取、错误映射与 `handle` 主线程分支一致，保证客户端无感切换执行位置。
pub(crate) fn dispatch_read_only(
    svc: &wxlink_core::service::Service,
    cache: &std::sync::Mutex<wxlink_engine::cache::SessionCache>,
    image_key_cache: &std::sync::Arc<wxlink_core::media::ImageKeyCache>,
    cfg_path: &Path,
    req: &Request,
) -> Response {
    let id = req.id;
    if req.v != PROTO_VERSION {
        return Response::err(
            id,
            ErrorInfo::new(
                "proto_mismatch",
                format!(
                    "协议版本不一致（你 {}.{}，我 {}.{}）。请更新到同一版本的程序。",
                    req.v, 0, PROTO_VERSION, 0
                ),
            ),
        );
    }
    let Some(op) = Op::parse(&req.op) else {
        return Response::err(
            id,
            ErrorInfo::new("bad_params", format!("未知操作: {}", req.op)),
        );
    };
    // 只读池 worker 的业务请求由 main 主循环直接投进池、不经过 dispatch_from，
    // 所以门禁必须在这里（worker 实际执行处）查且只查这一次。
    if let Err(e) = crate::access_guard::check_op_access(cfg_path, op, &req.params) {
        return Response::err(id, e);
    }
    let business_params = params_without_client_origin(&req.params);
    let p = business_params.as_ref();
    let run = || -> Result<Value, ErrorInfo> {
        match op {
            Op::Sessions => {
                let limit = get_usize(p, "limit", 30).clamp(1, 200);
                let include_empty = get_bool(p, "include_empty", false);
                let refresh = get_bool(p, "refresh", false);
                crate::engine::sessions_via_cache(svc, cache, limit, include_empty, refresh)
                    .map_err(|e| map_error(&e))
            }
            Op::Read => {
                let target = get_str(p, "target")?;
                let limit = get_usize(p, "limit", 30).clamp(1, 200);
                crate::engine::read_with_service(svc, &target, limit).map_err(|e| map_error(&e))
            }
            Op::ReadMedia => {
                let target = get_str(p, "target")?;
                let db = get_opt_str(p, "db").unwrap_or_default();
                let local_id = get_str(p, "local_id")?;
                let limit = get_usize(p, "limit", 200).clamp(1, 500);
                crate::engine::read_media_with_service(
                    svc,
                    image_key_cache,
                    &target,
                    &db,
                    &local_id,
                    limit,
                )
                .map_err(|e| map_error(&e))
            }
            Op::Search => {
                let keyword = get_str(p, "keyword")?;
                let limit = get_usize(p, "limit", 20).clamp(1, 200);
                crate::engine::search_with_service(svc, &keyword, limit).map_err(|e| map_error(&e))
            }
            Op::Tables => {
                let db = get_str(p, "db")?;
                crate::engine::tables_with_service(svc, &db).map_err(|e| map_error(&e))
            }
            Op::Contacts | Op::Moments | Op::Favorites | Op::GroupMembers => {
                crate::ext_read::handle(svc, op, p)
            }
            Op::Backup => {
                let out_path = get_str(p, "out_path")?;
                let target = get_opt_str(p, "target");
                let db = get_opt_str(p, "db");
                let table = get_opt_str(p, "table");
                let extras = parse_backup_extras(p)?;
                crate::engine::backup_with_service(svc, target, db, table, &out_path, extras)
                    .map_err(|e| map_error(&e))
            }
            _ => Err(ErrorInfo::new(
                "bad_params",
                format!("该操作不走后台只读通道: {}", op.as_str()),
            )),
        }
    };
    match run() {
        Ok(data) => Response::ok(id, data),
        Err(e) => Response::err(id, e),
    }
}

/// 错误码映射。
///
/// # 为什么不能直接把 WxError 的 Display 丢给 GUI
///
/// GUI 要根据错误类型决定展示方式：
/// 「微信没开」是状态提示，「不在白名单」是配置提示，
/// 「限流」要显示倒计时。
///
/// 只给一句话的话，GUI 只能原样弹出来，用户看到的是
/// 「等响应超时（90秒）。payload 日志尾部：...」这种天书。
pub fn map_error(e: &WxError) -> ErrorInfo {
    match e {
        WxError::NotRunning => ErrorInfo::new(
            "not_running",
            "微信没在运行。请先启动微信并登录，然后重试。",
        ),
        WxError::NotResponding { pid } => ErrorInfo::new(
            "not_responding",
            format!("微信进程 (pid {pid}) 无响应。可能需要重启微信。"),
        ),
        WxError::NotAllowed { target, .. } => ErrorInfo::new(
            "not_allowed",
            format!("{target} 不在发送白名单里。请在配置的 allow 里加上它。"),
        ),
        WxError::RateLimited {
            // reason 是机器可读标识，这里**故意不用** —— 见下面的注释。
            reason: _,
            message,
            retry_after_ms,
        } => {
            // ★ 用人话的 message，不是机器码 reason。
            //
            // 这里踩过一次：原来写的是 format!("发送太快：{reason}")，
            // reason 的取值是 min_interval / per_target / global / quiet_hours
            // —— 全是英文标识符。GUI 会原样显示给用户：
            //
            //     「发送太快：min_interval」
            //
            // 用户完全看不懂。message 才是「距上条消息仅 750 毫秒」这种。
            //
            // reason 仍然有用，但它应该进 code 或日志，不是给用户看的。
            let mut info = ErrorInfo::new("rate_limited", format!("发送太快：{message}"));
            info.retry_after_ms = Some(*retry_after_ms);
            info
        }
        WxError::DllNotFound => {
            ErrorInfo::new("internal", "找不到 Weixin.dll。微信版本可能不受支持。")
        }
        WxError::InjectFailed(m) => ErrorInfo::new("internal", format!("注入失败: {m}")),
        // 版本护栏暂停：错误码单独给，界面/调用方据此引导用户做版本适配，
        // 而不是当成一次普通发送失败反复重试。
        WxError::SendPaused { reason, guidance } => ErrorInfo::new(
            "send_paused",
            format!("发送已暂停：{reason}\n处理建议：{guidance}"),
        ),
        WxError::BotRunnerBusy { holder } => ErrorInfo::new(
            "bot_runner_busy",
            format!(
                "自动回复已在其它实例运行（{holder}），不能双开以免重复回复。\
                 请先关闭独立 wxlink-bot 或另一个 engine 实例后再启动"
            ),
        ),
        other => ErrorInfo::new("internal", other.to_string()),
    }
}

/// 带来源连接 id 的请求分发入口（`client_id: None` 表示无连接上下文，供离线单测直接调用）。
///
/// 具名监控订阅需要把订阅绑定到发起连接以便断开清理；线上 `main.rs` 总是传 `Some(p.client_id)`。
///
/// 任何情况下都返回 `Response`（不返回 Err）——
/// engine 的 accept 循环不该因为一个坏请求就断开连接。
pub fn dispatch_from(engine: &mut Engine, req: &Request, client_id: Option<u64>) -> Response {
    let id = req.id;

    // 版本校验放在最前面：
    // 版本不一致时后面的参数解释可能是错的，继续执行更危险。
    if req.v != PROTO_VERSION {
        return Response::err(
            id,
            ErrorInfo::new(
                "proto_mismatch",
                format!(
                    "协议版本不一致（你 {}.{}，我 {}.{}）。请更新到同一版本的程序。",
                    req.v, 0, PROTO_VERSION, 0
                ),
            ),
        );
    }

    let Some(op) = Op::parse(&req.op) else {
        // 未知 op 只报「不认识」，不要当成协议错误 ——
        // 旧版 GUI 连新版 engine 时应当能继续用其他功能。
        return Response::err(
            id,
            ErrorInfo::new("bad_params", format!("未知操作: {}", req.op)),
        );
    };

    // 主线程执行路径（main 主循环的非池请求、以及测试同步直调）只在这里查一次门禁；
    // main 主循环会先经 read_pools.try_dispatch 把池接管 op 送走，不会重复经过这里。
    if let Err(e) = crate::access_guard::check_op_access(engine.config_path(), op, &req.params) {
        return Response::err(id, e);
    }
    let business_params = params_without_client_origin(&req.params);
    match handle(engine, op, business_params.as_ref(), client_id) {
        Ok(data) => Response::ok(id, data),
        Err(e) => Response::err(id, e),
    }
}

/// 剥离协议通用来源标记 `client_origin` 后再交给业务 handler：
/// 它只用于访问门禁识别调用主体；即使未来某个参数 DTO 加 `deny_unknown_fields`，也不会因它误报 `bad_params`。
pub(crate) fn params_without_client_origin(
    p: &serde_json::Map<String, Value>,
) -> std::borrow::Cow<'_, serde_json::Map<String, Value>> {
    if p.contains_key(access::CLIENT_ORIGIN_KEY) {
        let mut cloned = p.clone();
        cloned.remove(access::CLIENT_ORIGIN_KEY);
        std::borrow::Cow::Owned(cloned)
    } else {
        std::borrow::Cow::Borrowed(p)
    }
}

fn handle_access_policy_set(
    cfg_path: &Path,
    p: &serde_json::Map<String, Value>,
) -> Result<Value, ErrorInfo> {
    let Some(text) = p.get("text").and_then(Value::as_str) else {
        return Err(ErrorInfo::new(
            "bad_params",
            "缺少字符串参数 text（访问控制策略 TOML 全文）",
        ));
    };
    let save = match p.get("save") {
        None => true,
        Some(v) => v.as_bool().ok_or_else(|| bad("save", "布尔值"))?,
    };
    let base_rev = match p.get("base_rev") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(bad("base_rev", "字符串")),
    };

    let path = access::access_policy_path_for_config(cfg_path);
    if !save {
        let (valid, problems) = match access::validate_policy_text(text) {
            Ok(_) => (true, Vec::new()),
            Err(problems) => (false, problems),
        };
        let current_rev = access::load_policy(&path).rev;
        let result = access::SavePolicyResult {
            ok: true,
            saved: false,
            valid,
            conflict: false,
            unchanged: false,
            problems,
            rev: current_rev,
            path: path.display().to_string(),
        };
        return serde_json::to_value(result)
            .map_err(|e| ErrorInfo::new("internal", format!("序列化策略校验结果失败: {e}")));
    }

    match access::save_policy(&path, text, base_rev) {
        Ok(r) => serde_json::to_value(r)
            .map_err(|e| ErrorInfo::new("internal", format!("序列化策略保存结果失败: {e}"))),
        Err(e) => Err(ErrorInfo::new(
            "internal",
            format!("写入访问控制策略文件失败 {}: {e}", path.display()),
        )),
    }
}

fn handle(
    engine: &mut Engine,
    op: Op,
    p: &serde_json::Map<String, Value>,
    client_id: Option<u64>,
) -> Result<Value, ErrorInfo> {
    match op {
        Op::Ping => {
            let mut pong = engine.ping();
            if p.contains_key("expected_config") || p.contains_key("expected_root") {
                pong["paths_match"] = json!(engine.matches_paths(
                    p.get("expected_config").and_then(Value::as_str),
                    p.get("expected_root").and_then(Value::as_str),
                ));
            }
            Ok(pong)
        }
        Op::Status => engine.status().map_err(|e| map_error(&e)),
        Op::Sessions => {
            let limit = get_usize(p, "limit", 30).clamp(1, 200);
            let include_empty = get_bool(p, "include_empty", false);
            let refresh = get_bool(p, "refresh", false);
            engine
                .sessions(limit, include_empty, refresh)
                .map_err(|e| map_error(&e))
        }
        Op::Read => {
            let target = get_str(p, "target")?;
            let limit = get_usize(p, "limit", 30).clamp(1, 200);
            engine.read(&target, limit).map_err(|e| map_error(&e))
        }
        Op::Send => {
            let target = get_str(p, "target")?;
            let text = get_str(p, "text")?;
            let dry_run = get_bool(p, "dry_run", false);
            engine
                .send(&target, &text, dry_run)
                .map_err(|e| map_error(&e))
        }
        Op::BotSet => {
            let running = get_bool(p, "running", true);
            let live = get_opt_bool(p, "live");
            engine.bot_set(running, live).map_err(|e| map_error(&e))
        }
        Op::BotStatus => Ok(engine.bot_status()),
        Op::BotMute => {
            let target = get_str(p, "target")?;
            let muted = get_opt_bool(p, "muted");
            let clear_takeover = get_bool(p, "clear_takeover", false);
            engine
                .bot_mute(&target, muted, clear_takeover)
                .map_err(|e| map_error(&e))
        }
        Op::BotTest => match prepare_bot_test_request(engine, p)? {
            BotTestPrepared::Immediate(res) => res,
            BotTestPrepared::Async(job) => Ok(job.run()),
        },
        Op::BotModels => engine.bot_models(p),
        Op::BotMood => {
            let action = p.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            let target = p.get("target").and_then(|v| v.as_str()).unwrap_or("");
            let nickname = p.get("nickname").and_then(|v| v.as_str());
            let mood = p.get("mood").and_then(|v| v.as_i64()).map(|n| n as i32);
            let fact = p.get("fact").and_then(|v| v.as_str());
            let index = p.get("index").and_then(|v| v.as_u64()).map(|n| n as usize);
            engine
                .bot_mood(action, target, nickname, mood, fact, index)
                .map_err(|e| map_error(&e))
        }
        Op::BotDrafts => Ok(engine.bot_drafts()),
        // 参数名必须是 draft_id：Request 用 flatten 把参数平铺到顶层，
        // 顶层 `id` 已经是请求序号，同名参数会让请求 JSON 出现重复字段而序列化失败。
        Op::BotApprove => {
            let id = get_u64(p, "draft_id")?;
            let edited_text = match p.get("edited_text") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        return Err(ErrorInfo::new(
                            "bad_params",
                            "edited_text 不能为空字符串；不改字请省略该参数",
                        ));
                    }
                    Some(t.to_string())
                }
                Some(_) => return Err(bad("edited_text", "字符串")),
            };
            engine
                .bot_approve_with(id, edited_text)
                .map_err(|e| map_error(&e))
        }
        Op::BotReject => {
            let id = get_u64(p, "draft_id")?;
            engine.bot_reject(id).map_err(|e| map_error(&e))
        }
        Op::ConfigGet => engine.config_get(),
        Op::ConfigSet => {
            let text = get_str(p, "text")?;
            let save = get_bool(p, "save", true);
            if let Some(raw) = p.get("base_rev") {
                if !raw.is_null() && !raw.is_string() {
                    return Err(bad("base_rev", "字符串"));
                }
            }
            let base_rev = get_opt_str(p, "base_rev");
            engine.config_set_with_base_rev(&text, save, base_rev.as_deref())
        }
        Op::ProfileRecallGet => engine.profile_recall_get(),
        Op::ProfileRecallSet => {
            let text = get_str(p, "text")?;
            let save = get_bool(p, "save", true);
            if let Some(raw) = p.get("base_rev") {
                if !raw.is_null() && !raw.is_string() {
                    return Err(bad("base_rev", "字符串"));
                }
            }
            let base_rev = get_opt_str(p, "base_rev");
            engine.profile_recall_set(&text, save, base_rev.as_deref())
        }
        Op::WatchSet => {
            let running = get_bool(p, "running", true);
            if let Some(raw_sub) = p.get("subscriber") {
                if !raw_sub.is_null() && !raw_sub.is_string() {
                    return Err(bad("subscriber", "字符串"));
                }
            }
            let subscriber = get_opt_str(p, "subscriber");
            let norm_sub = subscriber.as_deref().map(str::trim).unwrap_or("");
            if norm_sub == wxlink_engine::watch_hub::BOT_SUBSCRIBER {
                return Err(ErrorInfo::new(
                    "bad_params",
                    "subscriber \"bot\" 为自动回复内部保留，外部 watch_set 不能设置",
                ));
            }
            let targets = p
                .get("targets")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            engine
                .watch_set_for(running, targets, subscriber.as_deref(), client_id)
                .map_err(|e| map_error(&e))
        }
        Op::WatchStatus => Ok(engine.watch_status()),
        Op::Recalls => {
            let session = get_opt_str(p, "session");
            let limit = get_usize(p, "limit", 100).clamp(1, 500);
            let mode_raw = get_opt_str(p, "mode").unwrap_or_default();
            let mode = wxlink_engine::recall::RecallMode::parse(&mode_raw).ok_or_else(|| {
                ErrorInfo::new(
                    "bad_params",
                    format!("mode 只能是 archive 或 external，实际为 {mode_raw}"),
                )
            })?;
            engine
                .list_recalls(session.as_deref(), limit, mode)
                .map_err(|code| {
                    if code == "external_not_configured" {
                        ErrorInfo::new(
                            "external_not_configured",
                            "路径 B（外部主动撤回 Provider）当前仅预留 RecallProvider 扩展接口，未注册实现；请使用 mode=archive",
                        )
                    } else {
                        map_error(&WxError::Other(code))
                    }
                })
        }
        Op::Search => {
            let keyword = get_str(p, "keyword")?;
            let limit = get_usize(p, "limit", 20).clamp(1, 200);
            engine.search(&keyword, limit).map_err(|e| map_error(&e))
        }
        Op::Tables => {
            let db = get_str(p, "db")?;
            engine.tables(&db).map_err(|e| map_error(&e))
        }
        Op::Contacts | Op::Moments | Op::Favorites | Op::GroupMembers => {
            let svc = engine.read_service();
            crate::ext_read::handle(&svc, op, p)
        }
        Op::Backup => {
            let out_path = get_str(p, "out_path")?;
            let target = get_opt_str(p, "target");
            let db = get_opt_str(p, "db");
            let table = get_opt_str(p, "table");
            let extras = parse_backup_extras(p)?;
            engine
                .backup(target, db, table, &out_path, extras)
                .map_err(|e| map_error(&e))
        }
        Op::ExportStart => {
            let opts = parse_export_options(p)?;
            engine.export_start(opts).map_err(|e| map_error(&e))
        }
        Op::ExportStatus => Ok(engine.export_status()),
        Op::ExportCancel => Ok(engine.export_cancel()),
        Op::EngineRefresh => engine.engine_refresh().map_err(|e| map_error(&e)),
        Op::ReadModeSet => {
            let mode = get_str(p, "mode")?;
            if mode != wxlink_core::service::READ_MODE_SNAPSHOT
                && mode != wxlink_core::service::READ_MODE_RESIDENT_PAYLOAD
            {
                return Err(ErrorInfo::new(
                    "bad_params",
                    format!("mode 只能是 readonly_snapshot 或 resident_payload，实际为 {mode}"),
                ));
            }
            let resident = get_opt_bool(p, "resident");
            engine.read_mode_set(&mode, resident)
        }
        Op::ReadMedia => {
            let target = get_str(p, "target")?;
            let db = get_opt_str(p, "db").unwrap_or_default();
            let local_id = get_str(p, "local_id")?;
            let limit = get_usize(p, "limit", 200).clamp(1, 500);
            engine
                .read_media(&target, &db, &local_id, limit)
                .map_err(|e| map_error(&e))
        }
        // 访问策略读取/保存放主线程本地处理（is_long_running=false、不执行 SQL、不进只读池）；
        // 权限已由 dispatch_from 的统一 gate 按 cap None / ChangePolicy 判定。
        Op::AccessPolicyGet => {
            let path = access::access_policy_path_for_config(engine.config_path());
            let loaded = access::load_policy(&path);
            Ok(access::policy_snapshot_json(&loaded, 30))
        }
        Op::AccessPolicySet => handle_access_policy_set(engine.config_path(), p),
        Op::Shutdown => engine.request_shutdown(p),
    }
}

// ─── 参数取值（类型不对要给出明确错误）───

fn bad(key: &str, want: &str) -> ErrorInfo {
    ErrorInfo::new(
        "bad_params",
        format!("参数 {key} 应为 {want}，实际缺失或类型不符"),
    )
}

fn get_str(p: &serde_json::Map<String, Value>, key: &str) -> Result<String, ErrorInfo> {
    p.get(key)
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| bad(key, "字符串"))
}

/// 取必需的 u64 参数（草稿编号 `draft_id` 等）。
///
/// 不接受字符串或负数：调用方把编号写错时宁可明确报 bad_params，
/// 也不要静默当成某个默认值 —— 那可能批准/拒绝错的草稿。
fn get_u64(p: &serde_json::Map<String, Value>, key: &str) -> Result<u64, ErrorInfo> {
    p.get(key)
        .and_then(|v| v.as_u64())
        .ok_or_else(|| bad(key, "非负整数"))
}

fn get_usize(p: &serde_json::Map<String, Value>, key: &str, default: usize) -> usize {
    p.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn get_opt_str(p: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    p.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn get_str_list(p: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    match p.get(key) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn get_opt_time(p: &serde_json::Map<String, Value>, key: &str) -> Result<Option<i64>, ErrorInfo> {
    let Some(v) = p.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(n) = v.as_i64() {
        return Ok(Some(n));
    }
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return wxlink_core::export::parse_time_spec(s)
            .map(Some)
            .map_err(|e| ErrorInfo::new("bad_params", e.to_string()));
    }
    Ok(None)
}

fn parse_backup_extras(
    p: &serde_json::Map<String, Value>,
) -> Result<crate::engine::BackupExtras, ErrorInfo> {
    let format = match get_opt_str(p, "format") {
        Some(f) => Some(
            wxlink_core::export::ExportFormat::parse(&f)
                .map_err(|e| ErrorInfo::new("bad_params", e.to_string()))?,
        ),
        None => None,
    };
    Ok(crate::engine::BackupExtras {
        format,
        include_media: get_bool(p, "include_media", false),
        incremental: get_bool(p, "incremental", false),
        overwrite: get_bool(p, "overwrite", false),
        after_time: get_opt_time(p, "after_time")?,
        before_time: get_opt_time(p, "before_time")?,
        senders: get_str_list(p, "senders"),
        kinds: get_str_list(p, "kinds"),
        img_key: get_opt_str(p, "img_key"),
        xwechat_dir: get_opt_str(p, "xwechat_dir").map(std::path::PathBuf::from),
    })
}

fn parse_export_options(
    p: &serde_json::Map<String, Value>,
) -> Result<wxlink_core::export::ExportOptions, ErrorInfo> {
    let out_path = get_str(p, "out_path")?;
    let extras = parse_backup_extras(p)?;
    let mut targets = get_str_list(p, "targets");
    if targets.is_empty() {
        if let Some(single) = get_opt_str(p, "target") {
            targets.push(single);
        }
    }
    let from_db = get_opt_str(p, "from_db").map(std::path::PathBuf::from);
    if from_db.is_none() && targets.is_empty() {
        return Err(bad("targets / from_db", "非空会话列表或离线来源路径"));
    }
    Ok(wxlink_core::export::ExportOptions {
        format: extras
            .format
            .unwrap_or(wxlink_core::export::ExportFormat::Html),
        targets,
        out_path: std::path::PathBuf::from(out_path),
        after_time: extras.after_time,
        before_time: extras.before_time,
        senders: extras.senders,
        kinds: extras.kinds,
        include_media: extras.include_media,
        incremental: extras.incremental,
        overwrite: extras.overwrite,
        xwechat_dir: extras.xwechat_dir,
        img_key: extras.img_key,
        from_db,
    })
}

/// 取布尔参数。
///
/// # 为什么接受 0/1 和字符串
///
/// 踩过：调试客户端 wxlink-ctl bot_set --running=0 把 0 解析成了
/// JSON 数字 0（命令行参数没有类型，只能猜），结果 as_bool() 返回 None，
/// 静默回落到默认值 true —— **用户想停 bot，实际把它启动了**。
///
/// 这类「参数写对了但语义反了」的 bug 最难查：没有报错、没有日志，
/// 只有行为不对。所以宽进：数字 0/1、字符串 "true"/"false"/"0"/"1" 都认。
///
/// # 但不能太宽
///
/// 字符串 "yes"/"no"/"on"/"off" **不认** —— 那是另一套约定，
/// 混进来会让协议变得没有边界。0/1 和 true/false 够了。
fn get_bool(p: &serde_json::Map<String, Value>, key: &str, default: bool) -> bool {
    get_opt_bool(p, key).unwrap_or(default)
}

fn get_opt_bool(p: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    let v = p.get(key)?;
    if let Some(b) = v.as_bool() {
        return Some(b);
    }
    if let Some(n) = v.as_i64() {
        return Some(n != 0);
    }
    match v.as_str() {
        Some("true") | Some("1") => Some(true),
        Some("false") | Some("0") => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod bool_param_tests {
    use super::*;

    fn p(kv: &[(&str, Value)]) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        for (k, v) in kv {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    #[test]
    fn accepts_json_bool() {
        assert!(get_bool(&p(&[("x", json!(true))]), "x", false));
        assert!(!get_bool(&p(&[("x", json!(false))]), "x", true));
    }

    #[test]
    fn accepts_number_zero_and_one() {
        // 这是真实 bug：命令行传 0 会变成 JSON 数字，
        // 原来 as_bool() 返回 None -> 回落默认值 true -> 想停却启动了
        assert!(
            !get_bool(&p(&[("x", json!(0))]), "x", true),
            "0 必须是 false"
        );
        assert!(
            get_bool(&p(&[("x", json!(1))]), "x", false),
            "1 必须是 true"
        );
    }

    #[test]
    fn accepts_string_forms() {
        assert!(!get_bool(&p(&[("x", json!("0"))]), "x", true));
        assert!(!get_bool(&p(&[("x", json!("false"))]), "x", true));
        assert!(get_bool(&p(&[("x", json!("1"))]), "x", false));
        assert!(get_bool(&p(&[("x", json!("true"))]), "x", false));
    }

    #[test]
    fn rejects_ambiguous_strings() {
        // yes/no/on/off 不属于这个协议，回落到默认值
        assert!(get_bool(&p(&[("x", json!("yes"))]), "x", true));
        assert!(!get_bool(&p(&[("x", json!("yes"))]), "x", false));
    }

    #[test]
    fn missing_key_uses_default() {
        assert!(get_bool(&p(&[]), "x", true));
        assert!(!get_bool(&p(&[]), "x", false));
    }
}

#[cfg(test)]
use wxlink_engine::events::decision_event;

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: u64, op: &str, params: &[(&str, Value)]) -> Request {
        let mut m = serde_json::Map::new();
        for (k, v) in params {
            m.insert((*k).to_string(), v.clone());
        }
        Request {
            id,
            v: PROTO_VERSION,
            op: op.to_string(),
            params: m,
        }
    }

    fn dummy_engine() -> Engine {
        let clients = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = std::env::temp_dir().join(format!("wxlink-dispatch-{}", std::process::id()));
        Engine::new(dir.join("nonexistent.toml"), clients)
    }

    #[test]
    fn ping_checks_layout_without_disclosing_config_path() {
        let mut engine = dummy_engine();
        let dir = std::env::temp_dir().join(format!("wxlink-dispatch-{}", std::process::id()));
        let config = dir.join("nonexistent.toml");
        for (key, path, expected) in [
            ("expected_config", &config, true),
            ("expected_config", &dir, false),
            ("expected_root", &dir, false),
        ] {
            let reply = dispatch_from(&mut engine, &req(1, "ping", &[(key, json!(path))]), None)
                .data
                .unwrap();
            assert_eq!(reply["paths_match"], expected);
            assert!(!reply.to_string().contains("wxlink-dispatch-"));
        }
    }

    #[test]
    fn offline_draft_errors_leave_dispatch_usable() {
        let mut engine = dummy_engine();
        let drafts = dispatch_from(&mut engine, &req(1, "bot_drafts", &[]), None)
            .data
            .unwrap();
        assert_eq!(drafts["count"], 0);
        assert_eq!(drafts["drafts"], json!([]));
        assert_eq!(drafts["draft_mode"], false);
        for op in ["bot_approve", "bot_reject"] {
            let response =
                dispatch_from(&mut engine, &req(2, op, &[("draft_id", json!(42))]), None);
            let message = response.error.unwrap().message;
            assert!(
                message.contains("42") && message.contains("不存在"),
                "{message}"
            );
        }
        let ping = dispatch_from(&mut engine, &req(3, "ping", &[]), None)
            .data
            .unwrap();
        assert_eq!(ping["pong"], true);
        assert!(ping.get("paths_match").is_none());
        assert_eq!(ping["proto"], PROTO_VERSION);
        assert!(ping["version"].is_string());
        assert!(ping["uptime_secs"].is_u64());
    }

    #[test]
    fn proto_mismatch_is_rejected_before_op_parsing() {
        let mut engine = dummy_engine();
        let mut r = req(7, "frobnicate", &[]);
        r.v = 999;
        let resp = dispatch_from(&mut engine, &r, None);
        assert_eq!(resp.id, 7);
        assert!(!resp.ok);
        let err = resp.error.expect("版本不对必须带 error");
        assert_eq!(
            err.code, "proto_mismatch",
            "必须先报 proto_mismatch 再检查 op"
        );
    }

    #[test]
    fn unknown_op_gets_bad_params_not_disconnect() {
        let mut engine = dummy_engine();
        let r = req(8, "frobnicate", &[]);
        let resp = dispatch_from(&mut engine, &r, None);
        assert_eq!(resp.id, 8);
        assert!(!resp.ok);
        let err = resp.error.expect("未知 op 必须带 error");
        assert_eq!(err.code, "bad_params");
        assert!(err.message.contains("frobnicate"));
    }

    #[test]
    fn missing_required_param_names_the_param() {
        let p = serde_json::Map::new();
        let e = get_str(&p, "target").unwrap_err();
        assert_eq!(e.code, "bad_params");
        assert!(
            e.message.contains("target"),
            "错误必须点名参数: {}",
            e.message
        );
    }

    #[test]
    fn wrong_type_param_is_rejected() {
        let mut p = serde_json::Map::new();
        p.insert("target".into(), json!(123));
        let e = get_str(&p, "target").unwrap_err();
        assert_eq!(e.code, "bad_params");
    }

    #[test]
    fn source_labels_are_lowercase() {
        // 协议规定小写。大小写错了 GUI 匹配不上，而且不会报错。
        use wxlink_bot::ReplySource as R;
        assert_eq!(R::Exact.code(), "exact");
        assert_eq!(R::Contains.code(), "contains");
        assert_eq!(R::Llm.code(), "llm");
        assert_eq!(R::Fallback.code(), "fallback");
    }

    #[test]
    fn rate_limit_error_carries_retry_after() {
        let e = WxError::RateLimited {
            reason: "min_interval".into(),
            message: "距上条消息仅 750 毫秒".into(),
            retry_after_ms: 1500,
        };
        let info = map_error(&e);
        assert_eq!(info.code, "rate_limited");
        assert_eq!(info.retry_after_ms, Some(1500), "GUI 靠它显示倒计时");
        // reason 是机器可读的，message 是人话，两者都要能到 GUI
        assert!(info.message.contains("750"), "{}", info.message);
    }

    #[test]
    fn send_paused_error_carries_guidance_and_own_code() {
        let e = WxError::SendPaused {
            reason: "Weixin.dll 已变化".into(),
            guidance: "运行 wxlink doctor 并执行 wxlink adapt".into(),
        };
        let info = map_error(&e);
        assert_eq!(info.code, "send_paused", "不能混进普通 internal 发送失败");
        assert!(info.message.contains("已暂停"), "{}", info.message);
        assert!(info.message.contains("wxlink adapt"), "{}", info.message);
    }

    #[test]
    fn not_allowed_error_tells_user_what_to_do() {
        let e = WxError::NotAllowed {
            target: "wxid_x".into(),
            allow: vec![],
        };
        let info = map_error(&e);
        assert_eq!(info.code, "not_allowed");
        assert!(
            info.message.contains("allow"),
            "要说清楚怎么修: {}",
            info.message
        );
    }

    fn sample_msg() -> wxlink_message::WatchedMessage {
        wxlink_message::WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_a".into(),
            local_id: "88".into(),
            sender_id: "1".into(),
            is_self: false,
            local_type: 1,
            create_time: 1700000000,
            kind: "text".into(),
            text: "hi".into(),
            group_sender: None,
            sender_name: None,
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: None,
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    #[test]
    fn decision_event_shapes_for_each_action() {
        use wxlink_bot::{Outcome, ReplySource};

        let m = sample_msg();
        let replied = decision_event(
            &m,
            &Outcome::Replied {
                target: "wxid_x".into(),
                text: "在的".into(),
                source: ReplySource::Llm,
                llm_ms: Some(1962),
                seq: Some(20245),
            },
        );
        assert_eq!(replied["action"], "replied");
        assert_eq!(replied["source"], "llm");
        assert_eq!(replied["llm_ms"], 1962);
        assert_eq!(replied["reply"], "在的");
        assert_eq!(replied["seq"], 20245);
        assert_eq!(replied["db"], "message_0.db");
        assert_eq!(replied["local_id"], "88");
        assert_eq!(replied["msg_key"], "message_0.db|Msg_a|88");
        assert!(replied["reason"].is_null());

        let skipped = decision_event(
            &m,
            &Outcome::Skipped {
                reason: "自己发的消息（防死循环）".into(),
            },
        );
        assert_eq!(skipped["action"], "skipped");
        assert_eq!(skipped["source"], "none");
        assert!(skipped["reason"].as_str().unwrap().contains("死循环"));
        assert!(skipped["seq"].is_null() && skipped["target"].is_null());
    }

    #[test]
    fn decision_event_has_target_for_gui() {
        // GUI 要把回复关联回会话，必须知道发给了谁
        use wxlink_bot::{Outcome, ReplySource};
        let v = decision_event(
            &sample_msg(),
            &Outcome::DryRun {
                target: "wxid_x".into(),
                text: "y".into(),
                source: ReplySource::Fallback,
                llm_ms: None,
            },
        );
        assert_eq!(v["target"], "wxid_x");
        assert_eq!(v["action"], "dry_run");
        assert_eq!(v["msg_key"], "message_0.db|Msg_a|88");
        assert!(v["seq"].is_null());
    }

    #[test]
    fn decision_event_drafted_carries_reply_for_approval_ui() {
        use wxlink_bot::{Outcome, ReplySource};
        let v = decision_event(
            &sample_msg(),
            &Outcome::Drafted {
                target: "wxid_x".into(),
                text: "在的".into(),
                source: ReplySource::Llm,
                llm_ms: Some(42),
            },
        );
        assert_eq!(v["action"], "drafted");
        assert_eq!(v["source"], "llm");
        assert_eq!(v["llm_ms"], 42);
        assert_eq!(v["reply"], "在的");
        assert_eq!(v["target"], "wxid_x");
        assert!(
            v["seq"].is_null(),
            "草稿没有 seq，必须显式为 null 而非假装已发送"
        );
        assert_eq!(v["db"], "message_0.db");
    }

    #[test]
    fn bot_runner_busy_maps_to_own_code_not_internal() {
        let e = WxError::BotRunnerBusy {
            holder: "kind=standalone, pid=123".into(),
        };
        let info = map_error(&e);
        assert_eq!(info.code, "bot_runner_busy");
        assert_eq!(e.code(), "bot_runner_busy");
        assert!(info.message.contains("kind=standalone"));
    }

    #[test]
    fn watch_set_reserved_bot_subscriber_is_bad_params() {
        let mut engine = dummy_engine();
        let r = dispatch_from(
            &mut engine,
            &req(
                91,
                "watch_set",
                &[
                    ("running", json!(true)),
                    ("targets", json!(["wxid_a"])),
                    ("subscriber", json!("bot")),
                ],
            ),
            None,
        );
        assert!(!r.ok);
        assert_eq!(r.error.unwrap().code, "bad_params");
    }

    #[test]
    fn dispatch_from_binds_named_subscriber_to_client_and_short_conn_can_stop_it() {
        let mut engine = dummy_engine();
        let r1 = dispatch_from(
            &mut engine,
            &req(
                92,
                "watch_set",
                &[
                    ("running", json!(true)),
                    ("targets", json!(["wxid_m"])),
                    ("subscriber", json!("mcp:push")),
                ],
            ),
            Some(10),
        );
        assert!(r1.ok, "{r1:?}");
        let st = engine.watch_status();
        let subs = st["subscriptions"].as_array().unwrap();
        assert!(subs.iter().any(|s| s["id"] == "mcp:push"));

        // stop 走另一条短连接 client_id=999：按订阅名撤销即可，不因属主不同拒绝。
        let r2 = dispatch_from(
            &mut engine,
            &req(
                93,
                "watch_set",
                &[("running", json!(false)), ("subscriber", json!("mcp:push"))],
            ),
            Some(999),
        );
        assert!(r2.ok);
        assert!(!engine.watch_status()["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "mcp:push"));
    }

    #[test]
    fn bot_approve_and_reject_require_integer_id() {
        let mut engine = dummy_engine();
        for op in ["bot_approve", "bot_reject"] {
            let missing = dispatch_from(&mut engine, &req(20, op, &[]), None);
            assert!(!missing.ok);
            assert_eq!(
                missing.error.unwrap().code,
                "bad_params",
                "{op} 缺 draft_id 必须报参数错"
            );

            // 顶层 id 是请求序号，参数只能用 draft_id；传 id 不能被当成草稿编号
            let legacy = dispatch_from(&mut engine, &req(21, op, &[("id", json!(1))]), None);
            assert!(!legacy.ok, "{op} 不接受 id 作为草稿编号");
            assert_eq!(legacy.error.unwrap().code, "bad_params");

            let wrong = dispatch_from(&mut engine, &req(22, op, &[("draft_id", json!("1"))]), None);
            assert!(!wrong.ok, "{op} 接受字符串编号可能批准错草稿");
            assert_eq!(wrong.error.unwrap().code, "bad_params");
        }
    }

    #[test]
    fn export_status_and_cancel_dispatch_cleanly() {
        let mut engine = dummy_engine();
        let r1 = dispatch_from(&mut engine, &req(10, "export_status", &[]), None);
        assert!(r1.ok);
        assert_eq!(r1.data.unwrap()["running"], false);

        let r2 = dispatch_from(&mut engine, &req(11, "export_cancel", &[]), None);
        assert!(r2.ok);
        assert_eq!(r2.data.unwrap()["canceling"], false);

        let r3 = dispatch_from(
            &mut engine,
            &req(12, "export_start", &[("out_path", json!("a.html"))]),
            None,
        );
        assert!(!r3.ok);
        assert_eq!(r3.error.unwrap().code, "bad_params");
    }

    #[test]
    fn engine_refresh_and_read_mode_set_contract() {
        let mut engine = dummy_engine();
        let dir = std::env::temp_dir().join(format!(
            "wxlink-rmset-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = wxlink_core::service::Config {
            payload_dll: dir.join("wxlink_payload.dll"),
            injector: dir.join("inject.exe"),
            profiles_dir: dir.clone(),
            ..Default::default()
        };
        engine.replace_service_for_tests(wxlink_core::service::Service::new(cfg));

        // 1) 未知 mode -> bad_params，后端不变
        let bad = dispatch_from(
            &mut engine,
            &req(30, "read_mode_set", &[("mode", json!("inject_everything"))]),
            None,
        );
        assert!(!bad.ok);
        assert_eq!(bad.error.unwrap().code, "bad_params");

        // 2) payload/injector 文件缺失 -> 拒绝切换，保持 readonly_snapshot
        let missing = dispatch_from(
            &mut engine,
            &req(31, "read_mode_set", &[("mode", json!("resident_payload"))]),
            None,
        );
        assert!(!missing.ok, "缺 DLL/注入器时不能允许切到注入读取");
        assert!(missing.error.unwrap().message.contains("找不到"));
        assert_eq!(
            engine.status().unwrap()["read"]["mode"],
            "readonly_snapshot"
        );

        // 3) 放置测试用空文件（仅满足 is_file 检查，绝不加载/调用）后可切换后端；
        //    全程不发起任何 read/sql，因此不会执行任何注入。
        std::fs::write(dir.join("wxlink_payload.dll"), b"stub").unwrap();
        std::fs::write(dir.join("inject.exe"), b"stub").unwrap();
        let switched = dispatch_from(
            &mut engine,
            &req(32, "read_mode_set", &[("mode", json!("resident_payload"))]),
            None,
        );
        assert!(switched.ok, "切换应成功: {:?}", switched.error);
        let sd = switched.data.unwrap();
        assert_eq!(sd["mode"], "payload_resident_experimental");
        assert_eq!(sd["injects"], true);
        assert_eq!(sd["changed"], true);
        assert_eq!(
            sd["status"]["read"]["available_modes"],
            json!(["readonly_snapshot", "resident_payload"])
        );

        // 4) 注入实验模式下 engine_refresh 不触发快照失效（该后端无快照缓存）
        let refresh_res = dispatch_from(&mut engine, &req(33, "engine_refresh", &[]), None);
        assert!(refresh_res.ok);
        let frd = refresh_res.data.unwrap();
        assert_eq!(frd["snapshot_cache_invalidated"], false);
        assert_eq!(frd["sessions_cache_cleared"], true);
        assert!(frd["wechat_pids"].is_array());
        assert_eq!(
            frd["status"]["read"]["mode"],
            "payload_resident_experimental"
        );

        // 5) 切回解密快照立即生效
        let back = dispatch_from(
            &mut engine,
            &req(34, "read_mode_set", &[("mode", json!("readonly_snapshot"))]),
            None,
        );
        assert!(back.ok);
        let bd = back.data.unwrap();
        assert_eq!(bd["mode"], "readonly_snapshot");
        assert_eq!(bd["injects"], false);
        assert_eq!(bd["previous_mode"], "payload_resident_experimental");

        let refresh_snap = dispatch_from(&mut engine, &req(35, "engine_refresh", &[]), None);
        assert!(refresh_snap.ok);
        assert_eq!(
            refresh_snap.data.unwrap()["snapshot_cache_invalidated"],
            true,
            "快照后端 engine_refresh 必须执行快照缓存失效"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_mode_set_rejects_inconsistent_resident_and_keeps_global_flag_untouched() {
        let global_flag = std::env::temp_dir().join("wxlink-resident.on");
        let global_owner = std::env::temp_dir().join("wxlink-resident-owner.json");
        let before_flag = std::fs::read(&global_flag).ok();
        let before_owner = std::fs::read(&global_owner).ok();

        let mut engine = dummy_engine();
        let dir = std::env::temp_dir().join(format!(
            "wxlink-rmset-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("wxlink_payload.dll"), b"stub").unwrap();
        std::fs::write(dir.join("inject.exe"), b"stub").unwrap();
        let cfg = wxlink_core::service::Config {
            payload_dll: dir.join("wxlink_payload.dll"),
            injector: dir.join("inject.exe"),
            profiles_dir: dir.clone(),
            ..Default::default()
        };
        engine.replace_service_for_tests(wxlink_core::service::Service::new(cfg));

        let r1 = dispatch_from(
            &mut engine,
            &req(
                201,
                "read_mode_set",
                &[
                    ("mode", json!("resident_payload")),
                    ("resident", json!(false)),
                    ("client_origin", json!("gui")),
                ],
            ),
            None,
        );
        assert!(!r1.ok);
        assert_eq!(r1.error.unwrap().code, "resident_disabled");
        assert_eq!(
            engine.status().unwrap()["read"]["mode"],
            "readonly_snapshot"
        );

        let r2 = dispatch_from(
            &mut engine,
            &req(
                202,
                "read_mode_set",
                &[
                    ("mode", json!("resident_payload")),
                    ("resident", json!(true)),
                    ("client_origin", json!("gui")),
                ],
            ),
            None,
        );
        assert!(r2.ok, "隔离模式切注入读取应成功: {:?}", r2.error);
        let d2 = r2.data.unwrap();
        assert_eq!(d2["mode"], "payload_resident_experimental");
        assert_eq!(d2["injects"], true);
        assert_eq!(d2["resident"]["enabled"], true);
        assert_eq!(d2["status"]["read"]["resident_enabled"], true);
        assert_eq!(
            d2["status"]["read"]["mode"],
            "payload_resident_experimental"
        );

        let r3 = dispatch_from(
            &mut engine,
            &req(
                203,
                "read_mode_set",
                &[("mode", json!("readonly_snapshot"))],
            ),
            None,
        );
        assert!(r3.ok);
        assert_eq!(r3.data.unwrap()["status"]["read"]["resident_enabled"], true);
        let r4 = dispatch_from(
            &mut engine,
            &req(
                204,
                "read_mode_set",
                &[
                    ("mode", json!("readonly_snapshot")),
                    ("resident", json!(false)),
                ],
            ),
            None,
        );
        assert!(r4.ok);
        assert_eq!(
            r4.data.unwrap()["status"]["read"]["resident_enabled"],
            false
        );

        assert_eq!(
            std::fs::read(&global_flag).ok(),
            before_flag,
            "测试不得改真实 resident.on"
        );
        assert_eq!(
            std::fs::read(&global_owner).ok(),
            before_owner,
            "测试不得改真实 owner 文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_set_base_rev_via_dispatch_and_status_source_contract() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-dispatch-cas-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        let clients = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut engine = Engine::new(cfg.clone(), clients);

        let initial = "targets = [\"wxid_a\"]\nallow = [\"wxid_a\"]\n[keywords]\nping = \"pong\"\n";
        std::fs::write(&cfg, initial).unwrap();

        let g = dispatch_from(&mut engine, &req(1, "config_get", &[]), None);
        assert!(g.ok);
        let gd = g.data.unwrap();
        assert_eq!(gd["syntax_valid"], true);
        assert_eq!(gd["bot_valid"], true);
        assert_eq!(gd["bot_problems"], json!([]));
        let rev0 = gd["rev"].as_str().unwrap().to_string();

        // 外部修改磁盘后旧 base_rev 保存返回 conflict:true
        let external =
            "targets = [\"wxid_b\"]\nallow = [\"wxid_b\"]\n[keywords]\nping = \"pong\"\n";
        std::fs::write(&cfg, external).unwrap();
        let c = dispatch_from(
            &mut engine,
            &req(
                2,
                "config_set",
                &[
                    ("text", json!(initial)),
                    ("save", json!(true)),
                    ("base_rev", json!(rev0)),
                ],
            ),
            None,
        );
        assert!(c.ok, "CAS 冲突是正常业务结果，不返回协议错误");
        let cd = c.data.unwrap();
        assert_eq!(cd["conflict"], true);
        assert_eq!(cd["saved"], false);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), external);
        let current_rev = cd["current_rev"].as_str().unwrap().to_string();

        // 传匹配 base_rev 保存成功
        let s = dispatch_from(
            &mut engine,
            &req(
                3,
                "config_set",
                &[("text", json!(initial)), ("base_rev", json!(current_rev))],
            ),
            None,
        );
        assert!(s.ok);
        assert_eq!(s.data.unwrap()["saved"], true);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), initial);

        // save=false 不判冲突；base_rev 非字符串报 bad_params
        let dry = dispatch_from(
            &mut engine,
            &req(
                4,
                "config_set",
                &[
                    ("text", json!(initial)),
                    ("save", json!(false)),
                    ("base_rev", json!("stale")),
                ],
            ),
            None,
        );
        assert!(dry.ok);
        let dd = dry.data.unwrap();
        assert_eq!(dd["saved"], false);
        assert!(dd.get("conflict").is_none());

        let bad_rev = dispatch_from(
            &mut engine,
            &req(
                5,
                "config_set",
                &[("text", json!(initial)), ("base_rev", json!(123))],
            ),
            None,
        );
        assert!(!bad_rev.ok);
        assert_eq!(bad_rev.error.unwrap().code, "bad_params");

        // bot_status.source 五字段齐全；watch_status 带 subscriptions
        let bs = dispatch_from(&mut engine, &req(6, "bot_status", &[]), None)
            .data
            .unwrap();
        for k in [
            "watching",
            "subscribed_targets",
            "covered_targets",
            "unresolved_tables",
            "last_event_at",
        ] {
            assert!(bs["source"].get(k).is_some(), "bot_status.source 缺 {k}");
        }
        assert!(bs["live"].is_boolean());
        assert!(bs["draft_mode"].is_boolean());
        let ws = dispatch_from(&mut engine, &req(7, "watch_status", &[]), None)
            .data
            .unwrap();
        assert!(ws["subscriptions"].is_array());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_test_dispatch_supports_mode_and_validates_params() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-dispatch-bottest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.toml");
        std::fs::write(
            &cfg,
            "targets = [\"wxid_a\"]\nallow = [\"wxid_other\"]\nfallback = \"嗯\"\n[keywords]\nping = \"pong\"\n",
        )
        .unwrap();
        let mut engine = Engine::new(cfg, std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));

        // 默认省略 mode：走 reply 规则命中，仍带 gate / messages_preview / llm_enabled / failure 全字段
        let r = dispatch_from(
            &mut engine,
            &req(
                1,
                "bot_test",
                &[("target", json!("wxid_a")), ("text", json!("ping"))],
            ),
            None,
        );
        assert!(r.ok, "{r:?}");
        let d = r.data.unwrap();
        assert_eq!(d["reply"], "pong");
        assert_eq!(d["source"], "exact");
        assert_eq!(
            d["gate"]["would_trigger"], false,
            "不在 allow 时 gate 如实报告拦截"
        );
        assert_eq!(d["gate"]["blocked_by"], "allow");
        assert!(d["messages_preview"].is_array());
        assert!(d.get("llm_enabled").is_some() && d.get("failure").is_some());
        assert_eq!(d["images_attached"], 0);

        // context_only：reply/source/llm_ms 为 null，note 说明未调模型
        let co = dispatch_from(
            &mut engine,
            &req(
                2,
                "bot_test",
                &[
                    ("target", json!("wxid_a")),
                    ("text", json!("ping")),
                    ("mode", json!("context_only")),
                ],
            ),
            None,
        );
        assert!(co.ok);
        let cd = co.data.unwrap();
        assert!(cd["reply"].is_null() && cd["source"].is_null() && cd["llm_ms"].is_null());
        assert!(cd["note"].as_str().unwrap_or("").contains("context_only"));

        // 非法 mode / 空 text 都给 bad_params
        for extra in [
            vec![("mode", json!("stream"))],
            vec![("mode", json!(123))],
            vec![("mode", json!(true))],
        ] {
            let mut kv = vec![("target", json!("wxid_a")), ("text", json!("hi"))];
            kv.extend(extra);
            let bad_mode = dispatch_from(&mut engine, &req(3, "bot_test", &kv), None);
            assert!(!bad_mode.ok);
            assert_eq!(bad_mode.error.unwrap().code, "bad_params");
        }
        let blank_text = dispatch_from(
            &mut engine,
            &req(4, "bot_test", &[("text", json!("   "))]),
            None,
        );
        assert!(!blank_text.ok);
        assert_eq!(blank_text.error.unwrap().code, "bad_params");

        // 停止态 bot_mute / bot_mood 经 dispatch 直接可用
        let mute = dispatch_from(
            &mut engine,
            &req(
                5,
                "bot_mute",
                &[("target", json!("wxid_a")), ("muted", json!(true))],
            ),
            None,
        );
        assert!(mute.ok);
        assert_eq!(mute.data.unwrap()["muted"], true);

        let mood = dispatch_from(
            &mut engine,
            &req(
                6,
                "bot_mood",
                &[
                    ("action", json!("set_mood")),
                    ("target", json!("wxid_a")),
                    ("mood", json!(77)),
                ],
            ),
            None,
        );
        assert!(mood.ok);
        assert_eq!(mood.data.unwrap()["mood"], 77);

        // bot_approve 传非空但不存在 id 时走业务错误，edited_text 类型错误走 bad_params
        let ok_type_missing_id = dispatch_from(
            &mut engine,
            &req(
                7,
                "bot_approve",
                &[("draft_id", json!(555)), ("edited_text", json!("改后"))],
            ),
            None,
        );
        assert!(!ok_type_missing_id.ok);
        assert!(ok_type_missing_id.error.unwrap().message.contains("555"));
        let bad_type = dispatch_from(
            &mut engine,
            &req(
                8,
                "bot_approve",
                &[("draft_id", json!(555)), ("edited_text", json!(42))],
            ),
            None,
        );
        assert!(!bad_type.ok);
        assert_eq!(bad_type.error.unwrap().code, "bad_params");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod access_dispatch_tests {
    use super::*;
    use crate::access_guard::test_support::TempDirGuard;
    use serde_json::Map;
    use std::sync::{Arc, Mutex};

    fn make_engine(tag: &str, cfg_text: &str) -> (Engine, TempDirGuard) {
        let guard = TempDirGuard::new(tag);
        std::fs::write(guard.cfg(), cfg_text).unwrap();
        let engine = Engine::new(guard.cfg(), Arc::new(Mutex::new(Vec::new())));
        (engine, guard)
    }

    fn make_req(id: u64, op: Op, origin: Option<&str>, extra: &[(&str, Value)]) -> Request {
        let mut params = Map::new();
        if let Some(o) = origin {
            params.insert("client_origin".to_string(), json!(o));
        }
        for (k, v) in extra {
            params.insert((*k).to_string(), v.clone());
        }
        Request {
            id,
            v: PROTO_VERSION,
            op: op.as_str().to_string(),
            params,
        }
    }

    fn err_code(resp: &Response) -> &str {
        resp.error
            .as_ref()
            .unwrap_or_else(|| panic!("预期失败响应，实际成功: {resp:?}"))
            .code
            .as_str()
    }

    #[test]
    fn dispatch_from_gate_and_access_policy_get_set_contract() {
        let initial_cfg = "targets = []\nallow = [\"wxid_a\"]\ndraft_mode = true\n";
        let (mut engine, dir) = make_engine("e2e-policy", initial_cfg);
        let policy_path = access::access_policy_path_for_config(engine.config_path());
        let initial_policy = "enabled = true\naudit_enabled = true\n[mcp]\nread_chat = false\nread_contacts = false\nsend_message = false\nmanage_config = false\n";
        std::fs::write(&policy_path, initial_policy).unwrap();

        // 主线程入口拒绝被禁能力：send/read/config_get 都在业务执行前被拦（不碰微信、不改配置）
        let r_read = dispatch_from(
            &mut engine,
            &make_req(1, Op::Read, Some("mcp"), &[("target", json!("wxid_a"))]),
            Some(7),
        );
        assert!(!r_read.ok);
        assert_eq!(err_code(&r_read), "access_denied");

        let r_contacts = dispatch_from(
            &mut engine,
            &make_req(2, Op::Contacts, Some("mcp"), &[]),
            Some(7),
        );
        assert!(!r_contacts.ok);
        assert_eq!(err_code(&r_contacts), "access_denied");

        let r_send = dispatch_from(
            &mut engine,
            &make_req(
                3,
                Op::Send,
                Some("mcp"),
                &[
                    ("target", json!("wxid_a")),
                    ("text", json!("绝不投递的正文")),
                ],
            ),
            Some(7),
        );
        assert!(!r_send.ok);
        assert_eq!(err_code(&r_send), "access_denied");

        let r_cfg_get = dispatch_from(
            &mut engine,
            &make_req(4, Op::ConfigGet, Some("mcp"), &[]),
            Some(7),
        );
        assert!(!r_cfg_get.ok);
        assert_eq!(err_code(&r_cfg_get), "access_denied");

        // 审计不泄漏正文
        let audit_raw = std::fs::read_to_string(dir.audit()).unwrap();
        assert!(audit_raw.contains("op:send"));
        assert!(!audit_raw.contains("绝不投递的正文"));
        let audit_count_before_get = audit_raw.lines().count();
        assert!(audit_count_before_get >= 4);

        // access_policy_get 不受 manage_config 限制，字段与 GUI-PROTOCOL 契约完全一致
        let r_get = dispatch_from(
            &mut engine,
            &make_req(5, Op::AccessPolicyGet, Some("mcp"), &[]),
            Some(7),
        );
        assert!(r_get.ok, "access_policy_get 应放行: {:?}", r_get.error);
        let d = r_get.data.as_ref().unwrap();
        assert_eq!(d["ok"], true);
        assert_eq!(d["exists"], true);
        assert_eq!(d["enabled"], true);
        assert_eq!(d["audit_enabled"], true);
        assert_eq!(d["broken_error"], Value::Null);
        assert_eq!(d["path"], json!(policy_path.display().to_string()));
        assert!(d["text"].is_string() && d["rev"].is_string());
        for principal in ["cli", "mcp", "gui", "other"] {
            for cap in [
                "read_chat",
                "read_contacts",
                "export_data",
                "send_message",
                "manage_config",
                "change_policy",
                "inject_ops",
                "process_control",
            ] {
                assert!(d["effective"][principal][cap].is_boolean());
            }
        }
        assert_eq!(d["effective"]["mcp"]["change_policy"], false);
        assert_eq!(d["effective"]["mcp"]["manage_config"], false);
        assert_eq!(d["effective"]["other"]["change_policy"], false);
        assert_eq!(d["effective"]["cli"]["change_policy"], true);
        assert_eq!(d["effective"]["gui"]["change_policy"], true);
        let recent = d["recent"].as_array().unwrap();
        assert!(!recent.is_empty());
        assert_eq!(recent.len(), 30.min(audit_count_before_get));
        for item in recent {
            for key in ["ts", "principal", "capability", "entry", "target", "code"] {
                assert!(item[key].is_string());
            }
            assert!(item["allowed"].is_boolean());
        }
        let audit_after_get = std::fs::read_to_string(dir.audit()).unwrap();
        assert_eq!(audit_after_get.lines().count(), audit_count_before_get);

        // access_policy_set：Mcp 默认 change_policy=false 被拒且不改文件
        let new_policy = "enabled = true\naudit_enabled = true\n[mcp]\nmanage_config = true\n";
        let r_mcp_set = dispatch_from(
            &mut engine,
            &make_req(
                6,
                Op::AccessPolicySet,
                Some("mcp"),
                &[("text", json!(new_policy)), ("save", json!(true))],
            ),
            Some(7),
        );
        assert!(!r_mcp_set.ok);
        assert_eq!(err_code(&r_mcp_set), "access_denied");
        assert_eq!(
            std::fs::read_to_string(&policy_path).unwrap(),
            initial_policy
        );

        // 参数严格校验
        for extra in [
            vec![],
            vec![("text", json!(123))],
            vec![("text", json!(new_policy)), ("save", json!("yes"))],
            vec![("text", json!(new_policy)), ("save", json!(1))],
            vec![("text", json!(new_policy)), ("base_rev", json!(123))],
        ] {
            let bad = dispatch_from(
                &mut engine,
                &make_req(7, Op::AccessPolicySet, Some("gui"), &extra),
                None,
            );
            assert!(!bad.ok, "非法参数必须失败: {extra:?}");
            assert_eq!(err_code(&bad), "bad_params");
        }

        // save=false 只校验：不写盘、不查 base_rev 冲突、返回当前磁盘 rev
        let disk_rev_before = access::load_policy(&policy_path).rev;
        let dry_ok = dispatch_from(
            &mut engine,
            &make_req(
                8,
                Op::AccessPolicySet,
                Some("gui"),
                &[
                    ("text", json!(new_policy)),
                    ("save", json!(false)),
                    ("base_rev", json!("definitely_stale_rev")),
                ],
            ),
            None,
        );
        assert!(dry_ok.ok, "save=false 合法校验应 ok: {:?}", dry_ok.error);
        let dd = dry_ok.data.as_ref().unwrap();
        assert_eq!(dd["ok"], true);
        assert_eq!(dd["saved"], false);
        assert_eq!(dd["valid"], true);
        assert_eq!(dd["conflict"], false);
        assert_eq!(dd["unchanged"], false);
        assert_eq!(dd["problems"], json!([]));
        assert_eq!(dd["rev"], json!(disk_rev_before));
        assert_eq!(dd["path"], json!(policy_path.display().to_string()));
        assert_eq!(
            std::fs::read_to_string(&policy_path).unwrap(),
            initial_policy
        );

        for bad_text in ["enabled = \"bad\"\n", "unknown_top_key = 1\n", "[[["] {
            let dry_bad = dispatch_from(
                &mut engine,
                &make_req(
                    9,
                    Op::AccessPolicySet,
                    Some("gui"),
                    &[("text", json!(bad_text)), ("save", json!(false))],
                ),
                None,
            );
            assert!(
                dry_bad.ok,
                "TOML 不合法属于业务校验结果 ok=true: {bad_text}"
            );
            let bd = dry_bad.data.as_ref().unwrap();
            assert_eq!(bd["saved"], false);
            assert_eq!(bd["valid"], false);
            assert_eq!(bd["conflict"], false);
            assert!(!bd["problems"].as_array().unwrap().is_empty());
            assert_eq!(
                std::fs::read_to_string(&policy_path).unwrap(),
                initial_policy
            );
        }

        // save=true 默认（省略 save）保存成功，热生效使 mcp.manage_config=true 立即生效
        let save1 = dispatch_from(
            &mut engine,
            &make_req(
                10,
                Op::AccessPolicySet,
                Some("gui"),
                &[("text", json!(new_policy)), ("base_rev", json!(""))],
            ),
            None,
        );
        assert!(save1.ok, "gui 默认 save=true 保存应成功: {:?}", save1.error);
        let s1d = save1.data.as_ref().unwrap();
        assert_eq!(s1d["saved"], true);
        assert_eq!(s1d["valid"], true);
        assert_eq!(s1d["conflict"], false);
        assert_eq!(s1d["unchanged"], false);
        let rev1 = s1d["rev"].as_str().unwrap().to_string();
        assert_eq!(rev1.len(), 64);
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), new_policy);

        let r_cfg_get_after = dispatch_from(
            &mut engine,
            &make_req(11, Op::ConfigGet, Some("mcp"), &[]),
            Some(7),
        );
        assert!(
            r_cfg_get_after.ok,
            "策略保存后下一次请求立即热生效: {:?}",
            r_cfg_get_after.error
        );

        // CAS 冲突：base_rev 过期返回 conflict=true, saved=false，不覆盖文件也不动 .bak
        let policy_v2 = "enabled = true\naudit_enabled = true\n[mcp]\nmanage_config = false\n";
        let conflict = dispatch_from(
            &mut engine,
            &make_req(
                12,
                Op::AccessPolicySet,
                Some("gui"),
                &[
                    ("text", json!(policy_v2)),
                    ("save", json!(true)),
                    ("base_rev", json!("stale_rev_value")),
                ],
            ),
            None,
        );
        assert!(conflict.ok, "CAS 冲突信封本身 ok=true");
        let cd = conflict.data.as_ref().unwrap();
        assert_eq!(cd["ok"], true);
        assert_eq!(cd["conflict"], true);
        assert_eq!(cd["saved"], false);
        assert_eq!(cd["valid"], true);
        assert!(!cd["problems"].as_array().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), new_policy);
        assert_eq!(
            std::fs::read_to_string(policy_path.with_extension("toml.bak")).unwrap(),
            initial_policy,
            "冲突时绝不覆盖已有 .bak（仍是上一次保存前的备份）"
        );

        // base_rev 精确匹配 → 保存成功并更新 .bak
        let save2 = dispatch_from(
            &mut engine,
            &make_req(
                13,
                Op::AccessPolicySet,
                Some("cli"),
                &[
                    ("text", json!(policy_v2)),
                    ("save", json!(true)),
                    ("base_rev", json!(rev1)),
                ],
            ),
            None,
        );
        assert!(save2.ok);
        assert_eq!(save2.data.as_ref().unwrap()["saved"], true);
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), policy_v2);
        assert_eq!(
            std::fs::read_to_string(policy_path.with_extension("toml.bak")).unwrap(),
            new_policy
        );

        let mcp_denied_again = dispatch_from(
            &mut engine,
            &make_req(14, Op::ConfigGet, Some("mcp"), &[]),
            Some(7),
        );
        assert!(!mcp_denied_again.ok);
        assert_eq!(err_code(&mcp_denied_again), "access_denied");

        // save=true 但 TOML 不合法：ok=true, valid=false, saved=false，文件保持原样
        let bad_save = dispatch_from(
            &mut engine,
            &make_req(
                15,
                Op::AccessPolicySet,
                Some("gui"),
                &[
                    ("text", json!("enabled = \"bad\"\n")),
                    ("save", json!(true)),
                ],
            ),
            None,
        );
        assert!(bad_save.ok);
        assert_eq!(bad_save.data.as_ref().unwrap()["valid"], false);
        assert_eq!(bad_save.data.as_ref().unwrap()["saved"], false);
        assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), policy_v2);
    }

    #[test]
    fn dispatch_read_only_gate_and_client_origin_regression() {
        assert!(std::env::var_os("WXLINK_ACCESS_POLICY").is_none());
        assert!(std::env::var_os("WXLINK_ACCESS_AUDIT").is_none());
        let cfg_text = "targets = [\"wxid_a\"]\nallow = [\"wxid_a\"]\nfallback = \"嗯\"\n[keywords]\nping = \"pong\"\n";
        let (mut engine, dir) = make_engine("e2e-ro", cfg_text);
        let svc = engine.read_service();
        let cache = engine.shared_cache();
        let img_cache = engine.shared_image_key_cache();

        std::fs::write(
            dir.policy(),
            "enabled = true\naudit_enabled = true\n[mcp]\nread_chat = false\nread_contacts = false\nchange_policy = false\n",
        )
        .unwrap();

        // 只读 worker 分发入口同样被 gate 拦截，业务 read / contacts 根本没执行
        let ro_read = dispatch_read_only(
            &svc,
            &cache,
            &img_cache,
            engine.config_path(),
            &make_req(101, Op::Read, Some("mcp"), &[("target", json!("wxid_a"))]),
        );
        assert!(!ro_read.ok);
        assert_eq!(err_code(&ro_read), "access_denied");

        let ro_contacts = dispatch_read_only(
            &svc,
            &cache,
            &img_cache,
            engine.config_path(),
            &make_req(102, Op::Contacts, Some("mcp"), &[]),
        );
        assert!(!ro_contacts.ok);
        assert_eq!(err_code(&ro_contacts), "access_denied");

        // 即使有人把 access_policy_set 直接塞给只读分发，gate 仍先查 ChangePolicy 拦截 MCP
        let ro_set = dispatch_read_only(
            &svc,
            &cache,
            &img_cache,
            engine.config_path(),
            &make_req(
                103,
                Op::AccessPolicySet,
                Some("mcp"),
                &[("text", json!("enabled = true\n"))],
            ),
        );
        assert!(!ro_set.ok);
        assert_eq!(err_code(&ro_set), "access_denied");

        // 策略只禁 mcp，不带 client_origin 的 other 默认可读，但这里确认 access_policy_get 仍可从只读 gate 放行（业务提示不走只读通道）
        let entries = access::read_recent_audit(&dir.audit(), 10);
        assert_eq!(entries.len(), 3, "dispatch_read_only 每次拒绝只写一条审计");
        assert!(entries
            .iter()
            .all(|e| e.code == "access_denied" && e.principal == "mcp"));

        // client_origin 回归：带 client_origin="gui" 的常见现有 op 均不报 bad_params
        std::fs::remove_file(dir.policy()).unwrap();
        for op in [
            Op::Ping,
            Op::Status,
            Op::ConfigGet,
            Op::BotStatus,
            Op::BotDrafts,
            Op::WatchStatus,
            Op::AccessPolicyGet,
        ] {
            let r = dispatch_from(&mut engine, &make_req(200, op, Some("gui"), &[]), None);
            assert!(
                r.ok,
                "带 client_origin 的 {op:?} 必须正常执行: {:?}",
                r.error
            );
        }

        // 带参数 DTO 的 op：bot_test / bot_mood / bot_models / contacts 等参数校验不受 client_origin 干扰
        let bt = dispatch_from(
            &mut engine,
            &make_req(
                201,
                Op::BotTest,
                Some("gui"),
                &[
                    ("target", json!("wxid_a")),
                    ("text", json!("ping")),
                    ("mode", json!("context_only")),
                ],
            ),
            None,
        );
        assert!(bt.ok, "带 client_origin 的 bot_test 应成功: {:?}", bt.error);
        assert!(bt.data.as_ref().unwrap()["reply"].is_null());
        assert!(bt.data.as_ref().unwrap()["note"]
            .as_str()
            .unwrap_or("")
            .contains("context_only"));

        let bm = dispatch_from(
            &mut engine,
            &make_req(
                202,
                Op::BotModels,
                Some("gui"),
                &[("action", json!("invalid_action"))],
            ),
            None,
        );
        assert!(!bm.ok);
        assert_eq!(err_code(&bm), "bad_params");
        assert!(bm.error.as_ref().unwrap().message.contains("action"));

        // params_without_client_origin 单测：有则剥离、无则借用原 map
        let with_origin = make_req(1, Op::Ping, Some("mcp"), &[("limit", json!(5))]).params;
        let stripped = params_without_client_origin(&with_origin);
        assert!(!stripped.contains_key("client_origin"));
        assert_eq!(stripped.get("limit"), Some(&json!(5)));
        assert_eq!(
            with_origin.get("client_origin"),
            Some(&json!("mcp")),
            "不改原 map"
        );

        let no_origin = Map::new();
        assert!(matches!(
            params_without_client_origin(&no_origin),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
