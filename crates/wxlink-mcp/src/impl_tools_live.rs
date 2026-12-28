//! MCP 工具的实际实现。
//!
//! # 架构（v3：engine 客户端）
//!
//! 业务操作都转发给 engine。读消息/会话/监控由 engine 的只读快照执行；
//! 只有发送等**写入**操作才让 engine 注入 payload，MCP 自己始终不注入。
//!
//! ```text
//! AI 客户端 --stdio--> wxlink-mcp --命名管道--> wxlink-engine
//!                                     读：临时解密快照；写：payload 注入
//! ```
//!
//! # 为什么这样改
//!
//! 旧版 MCP 直接调 core 注入。问题是 GUI 和 wxlink-bot 也可能在跑，
//! **各自注入 → 各自跑监视线程 → 同一条消息被回复多次**。
//!
//! 现在写入注入只有 engine 有，MCP 主要是协议层；`wx_catalog_*` 是本地只读
//! 离线档案库的例外，`wx_vault_*` 则直接读非聊天库的明文备份；两者都不调用
//! engine，更不注入。
//!
//! # 工具分三类
//!
//! | 类别 | 工具 | 在哪实现 |
//! |---|---|---|
//! | 只读进程/策略信息 | wx_status / wx_access_status | wx_status 为本地进程信息 + engine 在线时合并运行期 read/bot 状态；wx_access_status 为本地策略自查 |
//! | 离线档案库 | wx_catalog_conversations/search/timeline/stats | 本地（只读 Catalog，不启动微信或 engine） |
//! | 离线扩展库 | wx_vault_moments/favorites/group_members/contacts/recalls | 本地（只读 sns/favorite/contact/撤回归档） |
//! | 实时扩展只读 | wx_contacts/wx_moments/wx_favorites/wx_group_members | 转发给 engine（固定零注入 readonly_snapshot 快照） |
//! | MCP 推送机制 | wx_watch_start/stop/status | 本地（是 MCP 自己的功能） |
//! | bot 启停/试算等 | wx_bot_start/stop/mute/test/mood | 转发给 engine |
//! | bot 状态与草稿审批 | wx_bot_status/drafts/approve/reject | engine 优先，仅连接未建立时切独立 bot 控制端点 |
//! | 配置读写 | wx_config_get/set | 转发给 engine |
//! | 其余全部 | search/send/read/sessions/tables/backup | 转发给 engine |

use std::time::Duration;

use serde_json::{json, Map, Value};
use wxlink_ipc::{pipe::BotCallError, ErrorInfo, Op};

use crate::content::{error_to_content, ok_to_content};
use crate::engine_client::EngineClient;

/// MCP 的 JSON-RPC 错误码（和 rpc.rs 保持一致）。
const INVALID_PARAMS: i32 = -32602;

fn req_str(args: &Value, key: &str) -> Result<String, ErrorInfo> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| ErrorInfo::new("bad_params", format!("缺少必填参数 {key:?}")))
}

/// 取必需的非负整数参数（草稿编号）。
///
/// 不接受字符串/浮点数：编号写错时宁可明确报参数错，也不能让 engine
/// 落到默认值或批准另一条草稿。
fn req_u64(args: &Value, key: &str) -> Result<u64, ErrorInfo> {
    args.get(key).and_then(|v| v.as_u64()).ok_or_else(|| {
        ErrorInfo::new(
            "bad_params",
            format!("缺少必填参数 {key:?}（应为非负整数）"),
        )
    })
}

fn opt_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn opt_str_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// 构造请求参数，跳过 null。
///
/// # 为什么要跳过 null
///
/// `wx_backup` 的三个可选参数里只给一个时，其余是 null。
/// 直接把 null 发过去会让 engine 侧以为是「显式给了个 null」，
/// 虽然当前实现能容忍，但协议上没定义 null 的语义 —— 干脆不发。
fn params(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    for (k, v) in pairs {
        if !v.is_null() {
            m.insert((*k).to_string(), v.clone());
        }
    }
    m
}

pub fn call(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    // access gate 放在所有业务分发（含 UIA 本地写门控、watch 本地推送、bot_control_tool、
    // 以及本模块内 catalog/vault 分支）之前：任何直达本函数的调用都无法绕过准入。
    // 经 impl_tools::call 转发的 live 工具只在这里过一次，避免重复审计。
    if let Some(denied) = crate::impl_tools::check_access_gate(name, args) {
        return Ok(denied);
    }

    match name {
        // ─── 本地：只读进程信息 / 访问控制自查 ───
        "wx_status" => Ok(status()),
        "wx_access_status" => Ok(crate::impl_tools::access_status_tool()),

        // ─── 本地：离线 Catalog（只读 SQLite，不经过 engine）───
        "wx_catalog_conversations"
        | "wx_catalog_search"
        | "wx_catalog_timeline"
        | "wx_catalog_stats" => crate::catalog_tools::call(name, args),

        // ─── 本地：离线扩展库（只读 SQLite，不经过 engine）───
        "wx_vault_moments"
        | "wx_vault_favorites"
        | "wx_vault_group_members"
        | "wx_vault_contacts"
        | "wx_vault_recalls" => crate::vault_tools::call(name, args),

        // ─── 本地：外部 UIA＋窗口消息（不注入、不走 engine）───
        "wx_uia_status"
        | "wx_uia_conversations"
        | "wx_uia_messages"
        | "wx_uia_search"
        | "wx_uia_open" => crate::uia_tools::call(name, args),
        "wx_uia_draft" | "wx_uia_send" => crate::uia_policy::call_write(name, args),

        // ─── 本地：MCP 推送机制 ───
        "wx_watch_start" => Ok(watch_start(args)),
        "wx_watch_stop" => Ok(to_content(Ok(crate::push::stop()))),
        "wx_watch_status" => Ok(to_content(Ok(crate::push::status()))),
        "wx_selftest_push" => Ok(to_content(
            crate::push::selftest_emit(
                args.get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("自测推送"),
                args.get("group").and_then(|v| v.as_bool()).unwrap_or(false),
            )
            .map_err(wxlink_core::WxError::Other),
        )),

        // ─── 转发给 engine ───
        //
        // 注意：这些工具在网络语义上都是「远程调用」，
        // 参数解析失败要回 INVALID_PARAMS（不是 content 里的 isError），
        // 因为那是**调用方写错了**，不是业务失败。
        "wx_search" => {
            let keyword = req_str(args, "keyword").map_err(rpc)?;
            let limit = opt_usize(args, "limit", 20);
            Ok(forward(
                Op::Search,
                params(&[("keyword", json!(keyword)), ("limit", json!(limit))]),
            ))
        }
        "wx_send" => {
            let target = req_str(args, "target").map_err(rpc)?;
            let text = req_str(args, "text").map_err(rpc)?;
            // 白名单不再是 MCP 的参数：
            //
            // 旧版要求调用方传 allow，但那等于「让调用方自己决定能不能发」，
            // 完全没有约束力。现在白名单只从 engine 的配置文件读，
            // AI 客户端无法绕过。
            let dry_run = opt_bool(args, "dry_run", false);
            Ok(forward(
                Op::Send,
                params(&[
                    ("target", json!(target)),
                    ("text", json!(text)),
                    ("dry_run", json!(dry_run)),
                ]),
            ))
        }
        "wx_read" => {
            let target = req_str(args, "target").map_err(rpc)?;
            let limit = opt_usize(args, "limit", 30);
            Ok(forward(
                Op::Read,
                params(&[("target", json!(target)), ("limit", json!(limit))]),
            ))
        }
        "wx_sessions" => Ok(forward(
            Op::Sessions,
            params(&[
                ("limit", json!(opt_usize(args, "limit", 20))),
                (
                    "include_empty",
                    json!(opt_bool(args, "include_empty", false)),
                ),
                ("refresh", json!(opt_bool(args, "refresh", false))),
            ]),
        )),
        "wx_tables" => {
            let db = req_str(args, "db").map_err(rpc)?;
            Ok(forward(Op::Tables, params(&[("db", json!(db))])))
        }
        "wx_contacts" | "wx_moments" | "wx_favorites" | "wx_group_members" => {
            let (op, p) = ext_read_request(name, args).map_err(rpc)?;
            Ok(forward(op, p))
        }
        "wx_backup" => {
            let out_path = req_str(args, "out_path").map_err(rpc)?;
            let mut m = serde_json::Map::new();
            m.insert("out_path".into(), json!(out_path));
            m.insert(
                "target".into(),
                args.get("target").cloned().unwrap_or(Value::Null),
            );
            m.insert("db".into(), args.get("db").cloned().unwrap_or(Value::Null));
            m.insert(
                "table".into(),
                args.get("table").cloned().unwrap_or(Value::Null),
            );
            for k in [
                "format",
                "after_time",
                "before_time",
                "img_key",
                "xwechat_dir",
            ] {
                if let Some(v) = args.get(k) {
                    if !v.is_null() {
                        m.insert(k.into(), v.clone());
                    }
                }
            }
            for k in ["include_media", "incremental", "overwrite"] {
                if let Some(b) = args.get(k).and_then(|x| x.as_bool()) {
                    m.insert(k.into(), json!(b));
                }
            }
            for k in ["senders", "kinds"] {
                let list = opt_str_list(args, k);
                if !list.is_empty() {
                    m.insert(k.into(), json!(list));
                }
            }
            Ok(forward(Op::Backup, m))
        }

        // ─── 转发给 engine：bot 控制 ───
        //
        // wx_bot_start 的 live 语义见 bot_start_params 的注释 ——
        // 「不传」必须落成显式 false，不能靠 engine 的「省略 = 保持不变」。
        "wx_bot_start" => Ok(forward(Op::BotSet, bot_start_params(args))),

        // 停止不带 live：停 bot 不该顺手改 live 开关，
        // 否则下次启动时的模式取决于「上次停之前是什么」，用户没法预期。
        "wx_export_start" => {
            let out_path = req_str(args, "out_path").map_err(rpc)?;
            let mut m = serde_json::Map::new();
            m.insert("out_path".into(), json!(out_path));
            let targets = opt_str_list(args, "targets");
            if !targets.is_empty() {
                m.insert("targets".into(), json!(targets));
            }
            for k in [
                "target",
                "format",
                "after_time",
                "before_time",
                "from_db",
                "img_key",
                "xwechat_dir",
            ] {
                if let Some(v) = args.get(k).and_then(|x| x.as_str()) {
                    m.insert(k.into(), json!(v));
                } else if let Some(n) = args.get(k).and_then(|x| x.as_i64()) {
                    m.insert(k.into(), json!(n));
                }
            }
            for k in ["include_media", "incremental", "overwrite"] {
                if let Some(v) = args.get(k).and_then(|x| x.as_bool()) {
                    m.insert(k.into(), json!(v));
                }
            }
            for k in ["senders", "kinds"] {
                let list = opt_str_list(args, k);
                if !list.is_empty() {
                    m.insert(k.into(), json!(list));
                }
            }
            Ok(forward(Op::ExportStart, m))
        }

        "wx_export_status" => Ok(forward(Op::ExportStatus, empty_params())),

        "wx_export_cancel" => Ok(forward(Op::ExportCancel, empty_params())),

        "wx_bot_stop" => Ok(forward(Op::BotSet, params(&[("running", json!(false))]))),

        "wx_bot_status" => bot_control_tool(name, args),

        "wx_bot_mute" => {
            let target = req_str(args, "target").map_err(rpc)?;
            let mut m = serde_json::Map::new();
            m.insert("target".into(), json!(target));
            if let Some(v) = args.get("muted").and_then(|x| x.as_bool()) {
                m.insert("muted".into(), json!(v));
            }
            if let Some(v) = args.get("clear_takeover").and_then(|x| x.as_bool()) {
                m.insert("clear_takeover".into(), json!(v));
            }
            Ok(forward(Op::BotMute, m))
        }

        "wx_bot_test" => {
            let m = bot_test_params(args).map_err(rpc)?;
            Ok(forward(Op::BotTest, m))
        }

        "wx_bot_mood" => {
            let mut m = serde_json::Map::new();
            for k in ["action", "target", "nickname", "fact"] {
                if let Some(v) = args.get(k).and_then(|x| x.as_str()) {
                    m.insert(k.into(), json!(v));
                }
            }
            for k in ["mood", "index"] {
                if let Some(v) = args.get(k).and_then(|x| x.as_i64()) {
                    m.insert(k.into(), json!(v));
                }
            }
            Ok(forward(Op::BotMood, m))
        }

        // 草稿列表与审批走统一 bot 控制路由：engine 优先，engine 连接未建立时切独立 bot。
        "wx_bot_drafts" => bot_control_tool(name, args),

        // 批准会真的发送（不可撤销），但安全检查在宿主侧：
        // 这里只做参数形状校验，白名单/版本护栏/限流都由审批宿主重查。
        "wx_bot_approve" | "wx_bot_reject" => bot_control_tool(name, args),

        // ─── 转发给 engine：配置读写 ───
        "wx_config_get" => Ok(forward(Op::ConfigGet, empty_params())),

        "wx_config_set" => {
            let text = req_str(args, "text").map_err(rpc)?;
            // save 显式发：engine 的默认值也是 true，但显式写出来
            // 让抓包/日志一眼能看出这次到底存没存。
            let save = opt_bool(args, "save", true);
            Ok(forward(
                Op::ConfigSet,
                params(&[("text", json!(text)), ("save", json!(save))]),
            ))
        }

        // wx_watch 是阻塞式版本，engine 没有对应 op。
        //
        // 不静默降级成别的东西 —— 那会让调用方以为拿到了数据。
        // 明确告诉它用 wx_watch_start。
        "wx_watch" => Err((
            INVALID_PARAMS,
            "wx_watch 已移除（它会阻塞住整个连接）。请用 wx_watch_start 启动后台推送，".to_string(),
        )),

        other => Err((INVALID_PARAMS, format!("未知工具: {other}"))),
    }
}

fn rpc(e: ErrorInfo) -> (i32, String) {
    (INVALID_PARAMS, e.message)
}

/// 无参数 op 的空参数表。
///
/// 注意 engine 侧对这些 op 的参数是「取不到就用默认值」，
/// 但显式给一个空对象比给 `null` 更贴近协议 —— 协议里 params 是 Map。
fn empty_params() -> serde_json::Map<String, Value> {
    serde_json::Map::new()
}

/// `wx_bot_start` 的参数表。
///
/// # 为什么「不传 live」要落成显式 false，而不是省略
///
/// engine 侧 `Op::BotSet` 对 live 的语义是：
///
/// - `Some(true)`  真发
/// - `Some(false)` dry-run
/// - `None`        **保持当前设置不变**
///
/// 而 engine 自己记着上一次的 `bot_live`。如果 MCP 这里省略 live，
/// 用户「调一次 wx_bot_start（不带参数）」就会继承上一轮的状态 ——
/// 上一轮要是 live 过，这次就**直接真发消息了**。
///
/// 工具的契约（见 description）是「默认 false = dry-run，不会发消息」。
/// 省略参数导致真发，是最坏的一类 bug：没有报错、没有日志，
/// 只有对方收到了一条不该发的消息。所以这里强制显式下发。
fn bot_start_params(args: &Value) -> serde_json::Map<String, Value> {
    params(&[
        ("running", json!(true)),
        ("live", json!(opt_bool(args, "live", false))),
    ])
}

/// `wx_bot_test` 的参数表与校验。
///
/// `mode` 只在调用方显式给出时下发：省略时不往 params 里塞，让 engine 用自己的默认。
/// 显式给了就必须是 `reply` 或 `context_only`（先 trim，精确匹配这两个值）——
/// 非法值宁可报参数错，也不能静默按别的模式跑（比如想要 `context_only` 不调模型，
/// 结果拼错跑成了 `reply` 调模型计了配额）。
fn bot_test_params(args: &Value) -> Result<Map<String, Value>, ErrorInfo> {
    let text = req_str(args, "text")?;
    let mut m = params(&[("text", json!(text))]);
    if let Some(v) = args.get("target").and_then(|x| x.as_str()) {
        m.insert("target".into(), json!(v));
    }
    if let Some(v) = args.get("sender").and_then(|x| x.as_str()) {
        m.insert("sender".into(), json!(v));
    }
    if let Some(v) = args.get("is_group").and_then(|x| x.as_bool()) {
        m.insert("is_group".into(), json!(v));
    }
    if let Some(v) = args.get("include_images").and_then(|x| x.as_bool()) {
        m.insert("include_images".into(), json!(v));
    }
    if let Some(raw) = args.get("mode") {
        let mode = raw.as_str().map(str::trim).ok_or_else(|| {
            ErrorInfo::new(
                "bad_params",
                "mode 必须是字符串，合法取值为 \"reply\" 或 \"context_only\"",
            )
        })?;
        if mode != "reply" && mode != "context_only" {
            return Err(ErrorInfo::new(
                "bad_params",
                format!("mode 取值非法（{mode:?}），只支持 \"reply\" 或 \"context_only\""),
            ));
        }
        m.insert("mode".into(), json!(mode));
    }
    Ok(m)
}

/// `wx_bot_approve` / `wx_bot_reject` 的协议参数表。
///
/// 协议参数必须叫 draft_id：请求信封顶层已有 id（请求序号），
/// 参数平铺后同名会让 engine 反序列化报 duplicate field `id`。
/// 对外 MCP 入参仍叫 `id`，只在这里转换，绝不把 `id` 塞进 params。
fn bot_review_params(name: &str, args: &Value) -> Result<(Op, Map<String, Value>), ErrorInfo> {
    let id = req_u64(args, "id")?;
    let approve = name == "wx_bot_approve";
    let op = if approve {
        Op::BotApprove
    } else {
        Op::BotReject
    };
    let mut m = params(&[("draft_id", json!(id))]);

    // edited_text 只作用于批准：拒绝永远是丢弃原文，不接收改字参数。
    if approve {
        if let Some(raw) = args.get("edited_text") {
            let s = raw.as_str().ok_or_else(|| {
                ErrorInfo::new("bad_params", "edited_text 必须是字符串；不改字请省略该参数")
            })?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(ErrorInfo::new(
                    "bad_params",
                    "edited_text 不能为空字符串；不改字请省略该参数",
                ));
            }
            m.insert("edited_text".into(), json!(trimmed));
        }
    }
    Ok((op, m))
}

fn bad_param(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new("bad_params", message.into())
}

/// 显式给出的分页/天数参数必须落在范围内；不像旧 `opt_usize` 静默回落默认值，
/// 否则调用方传 `limit=0` 却拿到 50 条会误以为分页契约生效了。
fn strict_opt_u64(args: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, ErrorInfo> {
    let Some(value) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(number) = value.as_u64() else {
        return Err(bad_param(format!("参数 {key:?} 必须是整数")));
    };
    if number < min || number > max {
        return Err(bad_param(format!("参数 {key:?} 必须在 {min}..={max} 之间")));
    }
    Ok(Some(number))
}

fn ext_opt_string(args: &Value, key: &str) -> Result<Option<String>, ErrorInfo> {
    match args.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(Value::String(raw)) => Ok(Some(raw.clone())),
        Some(_) => Err(bad_param(format!("参数 {key:?} 必须是字符串"))),
    }
}

fn ext_trimmed_nonempty(args: &Value, key: &str) -> Result<Option<String>, ErrorInfo> {
    Ok(ext_opt_string(args, key)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// 时间参数统一解析成 Unix 秒 i64 下发；字符串走 catalog 与离线工具一致的日期解析，
/// 但数字只收整数，避免浮点被静默截断成另一秒。
fn ext_opt_time(args: &Value, key: &str) -> Result<Option<i64>, ErrorInfo> {
    let Some(value) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let parsed = match value {
        Value::Number(n) => n.as_i64(),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                wxlink_catalog::parse_time_value(&Value::String(trimmed.to_string()))
            }
        }
        _ => None,
    };
    parsed.map(Some).ok_or_else(|| {
        bad_param(format!(
            "参数 {key:?} 时间格式不对（支持 Unix 秒整数、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS）"
        ))
    })
}

fn ext_time_pair(args: &Value) -> Result<(Option<i64>, Option<i64>), ErrorInfo> {
    let after = ext_opt_time(args, "after_time")?;
    let before = ext_opt_time(args, "before_time")?;
    if let (Some(a), Some(b)) = (after, before) {
        if a > b {
            return Err(bad_param(format!(
                "after_time={a} 晚于 before_time={b}，时间范围为空"
            )));
        }
    }
    Ok((after, before))
}

/// 实时扩展只读工具的 engine 参数表构造。
///
/// # 为什么固定这些键名且绝不含 id/v/op
///
/// engine 命名管道把 params 平铺进 `{id, v, op, ...params}` 请求信封；若参数里带 `id`/`v`/`op`
/// 或 null 值，轻则反序列化 duplicate field，重则让 engine 对「未传」与「传 null」产生分歧。
/// `days` 也原样透传，由 engine 在真正执行查询的时刻计算最近 N 天，避免 MCP 与 engine 时钟/边界不一致。
pub(crate) fn ext_read_request(
    name: &str,
    args: &Value,
) -> Result<(Op, Map<String, Value>), ErrorInfo> {
    if !args.is_object() {
        return Err(bad_param("arguments 必须是 JSON 对象"));
    }
    match name {
        "wx_contacts" => {
            let kind = crate::vault_tools::parse_contact_kind(args, "kind").map_err(bad_param)?;
            let query = ext_opt_string(args, "query")?.unwrap_or_default();
            let limit = strict_opt_u64(args, "limit", 1, 500)?.unwrap_or(50);
            let offset = strict_opt_u64(args, "offset", 0, i64::MAX as u64)?.unwrap_or(0);
            Ok((
                Op::Contacts,
                params(&[
                    ("kind", json!(kind)),
                    ("query", json!(query)),
                    ("limit", json!(limit)),
                    ("offset", json!(offset)),
                ]),
            ))
        }
        "wx_moments" => {
            let query = ext_opt_string(args, "query")?.unwrap_or_default();
            let limit = strict_opt_u64(args, "limit", 1, 200)?.unwrap_or(20);
            let offset = strict_opt_u64(args, "offset", 0, i64::MAX as u64)?.unwrap_or(0);
            let (after_time, before_time) = ext_time_pair(args)?;
            let mut m = params(&[
                ("query", json!(query)),
                ("limit", json!(limit)),
                ("offset", json!(offset)),
            ]);
            if let Some(user) = ext_trimmed_nonempty(args, "user")? {
                m.insert("user".into(), json!(user));
            }
            if let Some(after) = after_time {
                m.insert("after_time".into(), json!(after));
            }
            if let Some(before) = before_time {
                m.insert("before_time".into(), json!(before));
            }
            if let Some(days) = strict_opt_u64(args, "days", 1, i64::MAX as u64)? {
                m.insert("days".into(), json!(days));
            }
            Ok((Op::Moments, m))
        }
        "wx_favorites" => {
            let query = ext_opt_string(args, "query")?.unwrap_or_default();
            let limit = strict_opt_u64(args, "limit", 1, 500)?.unwrap_or(20);
            let offset = strict_opt_u64(args, "offset", 0, i64::MAX as u64)?.unwrap_or(0);
            let (after_time, before_time) = ext_time_pair(args)?;
            let mut m = params(&[
                ("query", json!(query)),
                ("limit", json!(limit)),
                ("offset", json!(offset)),
            ]);
            if let Some(raw) = args.get("type").filter(|v| !v.is_null()) {
                match raw {
                    Value::String(text) if text.trim().is_empty() => {}
                    Value::String(text) => {
                        let number = wxlink_vault::FavoriteType::parse(text).ok_or_else(|| {
                            bad_param(format!(
                                "参数 \"type\" 不是已知收藏类型：{text:?}（可用 text/image/voice/video/link/location/music/file/chat_log/app_msg/chat_record/note/miniprogram 或整数）"
                            ))
                        })?;
                        m.insert("type".into(), json!(number));
                    }
                    Value::Number(n) => {
                        let number = n
                            .as_i64()
                            .ok_or_else(|| bad_param("参数 \"type\" 必须是已知类型名或整数"))?;
                        m.insert("type".into(), json!(number));
                    }
                    _ => return Err(bad_param("参数 \"type\" 必须是字符串或整数")),
                }
            }
            if let Some(tag) = ext_trimmed_nonempty(args, "tag")? {
                m.insert("tag".into(), json!(tag));
            }
            if let Some(after) = after_time {
                m.insert("after_time".into(), json!(after));
            }
            if let Some(before) = before_time {
                m.insert("before_time".into(), json!(before));
            }
            if let Some(days) = strict_opt_u64(args, "days", 1, i64::MAX as u64)? {
                m.insert("days".into(), json!(days));
            }
            Ok((Op::Favorites, m))
        }
        "wx_group_members" => {
            let group = ext_opt_string(args, "group")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    bad_param("缺少必填参数 \"group\"（群 wxid 或唯一精确群名/备注）")
                })?;
            let limit = strict_opt_u64(args, "limit", 1, 1000)?.unwrap_or(100);
            let offset = strict_opt_u64(args, "offset", 0, i64::MAX as u64)?.unwrap_or(0);
            Ok((
                Op::GroupMembers,
                params(&[
                    ("group", json!(group)),
                    ("limit", json!(limit)),
                    ("offset", json!(offset)),
                ]),
            ))
        }
        other => Err(bad_param(format!("非实时扩展只读工具: {other}"))),
    }
}

/// 走统一 bot 控制路由（engine 优先、独立 bot 控制端点兜底）的工具入口。
///
/// 30 秒读超时给批准后的真实发送留足时间，避免 MCP 过早超时让 AI 重试批准。
fn bot_control_tool(name: &str, args: &Value) -> Result<Value, (i32, String)> {
    bot_control_tool_with(name, args, |op, p| {
        wxlink_ipc::pipe::call_bot_op(
            op,
            crate::access_gate::with_mcp_origin(p),
            Some(Duration::from_secs(30)),
        )
    })
}

/// 参数校验、单次调用与 MCP content 包装。
///
/// # 为什么拆出 `caller` 注入点
///
/// `call_bot_op` 没有 `EngineClient` 那样的 `cfg!(test)` 离线短路；即使 `build.bat test`
/// 现已把 `WXLINK_TEST_PIPE` 设为隔离测试管道（不再落回真实 engine 管道），直连仍会发起管道连接。
/// 把 `caller` 做成闭包参数后，单测全部注入假闭包验证参数构造、调用次数与错误映射，
/// 绝不连真实 engine/bot 命名管道（更不可能碰到正在运行的真实 bot）。
///
/// # 为什么这里不重试
///
/// 「engine 返回业务错误不 fallback」「连接建立后超时/断开不 fallback」已由
/// `call_bot_op` 内部保证。本层只调用一次 `caller` 并原样包装：成功走 `ok_to_content`，
/// 失败经 `BotCallError::into_error_info`（远端拒绝原样保留 `ErrorInfo` 的
/// `code`/`message`/`retry_after_ms`；连接不可达映射为 `engine_unavailable`）
/// 交给与 `forward` 相同的 `error_to_content`。
fn bot_control_tool_with<F>(name: &str, args: &Value, caller: F) -> Result<Value, (i32, String)>
where
    F: FnOnce(Op, Map<String, Value>) -> Result<Value, BotCallError>,
{
    let (op, p) = match name {
        "wx_bot_status" => (Op::BotStatus, empty_params()),
        "wx_bot_drafts" => (Op::BotDrafts, empty_params()),
        "wx_bot_approve" | "wx_bot_reject" => bot_review_params(name, args).map_err(rpc)?,
        other => return Err((INVALID_PARAMS, format!("非 bot 控制端点工具: {other}"))),
    };
    Ok(match caller(op, p) {
        Ok(data) => ok_to_content(&data),
        Err(e) => error_to_content(&e.into_error_info()),
    })
}

/// 转发一个 op 给 engine，把结果包成 MCP content。
fn forward(op: Op, p: serde_json::Map<String, Value>) -> Value {
    let mut client = EngineClient::new();
    match client.call(op, crate::access_gate::with_mcp_origin(p)) {
        Ok(data) => ok_to_content(&data),
        Err(e) => error_to_content(&e),
    }
}

fn to_content(v: Result<Value, wxlink_core::WxError>) -> Value {
    match v {
        Ok(data) => ok_to_content(&data),
        Err(e) => error_to_content(&ErrorInfo::new(e.code(), e.to_string())),
    }
}

/// wx_status 的本地实现。
///
/// # 为什么本地做
///
/// 进程、DLL、注入器路径信息本地读（`CreateToolhelp32Snapshot`），不碰微信数据库、不注入，
/// engine 没跑时也能回答「微信在不在、DLL 在不在」。engine 在线时再合并一次 `Op::Status`
/// 返回的真实运行期 read 模式与 bot 状态。
fn status() -> Value {
    let procs = if cfg!(test) {
        Ok(Vec::new())
    } else {
        wxlink_core::wechat::list_processes()
    };
    let (wechat, err) = match procs {
        Ok(list) if list.is_empty() => (Value::Null, Some("微信没在运行".to_string())),
        Ok(list) => {
            let main = &list[0];
            (
                json!({
                    "running": true,
                    "pid": main.pid,
                    "responding": main.responding,
                    "threads": main.threads,
                    "memory_mb": (main.memory_mb * 10.0).round() / 10.0,
                    "process_count": list.len(),
                }),
                None,
            )
        }
        Err(e) => (Value::Null, Some(e.to_string())),
    };

    let payload = wxlink_core::service::default_payload_dll();
    let injector = wxlink_core::service::default_injector();
    // 注入方式（与宿主同源 core 判定，不读配置文件也不注入）：MCP 自身不发起注入，
    // 实时写入最终由 engine 代理，这里给出本进程看到的方式与来源供诊断参考。
    let (inject_mode, inject_mode_source) = wxlink_core::wechat::inject_mode_with_source();

    let payload_info = json!({
        "path": payload.display().to_string(),
        "ready": payload.is_file(),
    });
    let injector_info = json!({
        "path": injector.display().to_string(),
        "ready": injector.is_file(),
        // 追加字段：与 engine status.injector 同名字段（standard / reflective）。
        "mode": inject_mode.as_str(),
        "mode_source": inject_mode_source.as_str(),
    });

    // 一次 Op::Status 同时拿 engine 存活、运行期真实 read 模式与 bot 状态，省掉两次往返。
    // 超时压到 5s（而非默认 120s）：wx_status 是诊断工具，engine 假死也不能把 MCP worker 长挂住。
    // EngineClient 内部在 cfg!(test) 下短路返回离线错误，单测绝不连管道。
    let engine_status =
        EngineClient::new().call_with_timeout(Op::Status, empty_params(), Duration::from_secs(5));
    ok_to_content(&build_status_value(
        engine_status,
        wechat,
        err,
        payload_info,
        injector_info,
    ))
}

fn local_default_read_value() -> Value {
    json!({
        "mode": wxlink_core::live_read::READ_MODE,
        "injects": false,
    })
}

/// 把 engine `Op::Status` 结果映射成 wx_status 内层 JSON（纯函数）。
///
/// engine 在线时透传 `status.read`（含真实 mode/injects/stats）与 `status.bot`；
/// engine 不可达或查询失败时回退本地默认只读 read，并在 note 明说未能确认运行期读模式，
/// 避免实验读（payload_resident_experimental）开启时硬编码 `injects:false` 误导调用方。
fn build_status_value(
    engine_status: Result<Value, ErrorInfo>,
    wechat: Value,
    wechat_error: Option<String>,
    payload: Value,
    injector: Value,
) -> Value {
    let (engine_up, read, bot, bot_error, note) = match engine_status {
        Ok(v) => {
            let read = v.get("read").cloned();
            let bot = v.get("bot").cloned().unwrap_or(Value::Null);
            let note = if read.is_some() {
                "已连接 engine，数据操作会转发给它；read 为 engine 运行期真实读模式".to_string()
            } else {
                "已连接 engine，数据操作会转发给它；engine 未返回 read 字段，未能从 engine 确认运行期读模式"
                    .to_string()
            };
            let bot_error = if bot.is_null() {
                Some("engine status 未返回 bot 状态".to_string())
            } else {
                None
            };
            (
                true,
                read.unwrap_or_else(local_default_read_value),
                bot,
                bot_error,
                note,
            )
        }
        Err(e) if e.code == "engine_unavailable" => (
            false,
            local_default_read_value(),
            Value::Null,
            Some("engine 没在运行".to_string()),
            "engine 没在运行，未能从 engine 确认运行期读模式（read 为本地默认只读模式）。先启动 wxlink-engine，数据类工具才能用"
                .to_string(),
        ),
        Err(e) => {
            let msg = e.message;
            (
                true,
                local_default_read_value(),
                Value::Null,
                Some(msg.clone()),
                format!(
                    "查询 engine status 失败（{msg}），未能从 engine 确认运行期读模式（read 为本地默认只读模式）"
                ),
            )
        }
    };

    json!({
        "ok": true,
        "mode": "engine-client",
        "engine_running": engine_up,
        "wechat": wechat,
        "wechat_error": wechat_error,
        "payload": payload,
        "read": read,
        "injector": injector,
        // bot 为 null 时 bot_error 一定有值，客户端据此知道该去启动 engine 或查 engine 报错。
        "bot": bot,
        "bot_error": bot_error,
        "note": note,
    })
}

/// wx_watch_start —— 保持本地：这是 MCP 自己的推送机制。
fn watch_start(args: &Value) -> Value {
    let targets = opt_str_list(args, "targets");
    let skip_self = opt_bool(args, "skip_self", true);
    match crate::push::start(targets, skip_self) {
        Ok(v) => ok_to_content(&v),
        Err(e) => error_to_content(&ErrorInfo::new("internal", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_param_is_named() {
        let e = req_str(&json!({}), "target").unwrap_err();
        assert_eq!(e.code, "bad_params");
        assert!(e.message.contains("target"));
    }

    #[test]
    fn params_skips_null_values() {
        let p = params(&[("a", json!(1)), ("b", Value::Null)]);
        assert_eq!(p.len(), 1);
        assert!(p.contains_key("a"));
        assert!(!p.contains_key("b"));
    }

    #[test]
    fn status_works_without_engine() {
        let v = status();
        assert_eq!(v["isError"], false);
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["mode"], "engine-client");
        assert_eq!(inner["engine_running"], false);
        assert!(inner["wechat"].is_null());
        assert!(inner["note"].is_string(), "必须给出下一步该做什么");
    }

    #[test]
    fn status_passthrough_experimental_read_mode_and_bot() {
        let engine = json!({
            "ok": true,
            "read": {
                "mode": "payload_resident_experimental",
                "injects": true,
                "stats": { "reads": 17, "fallbacks": 3 },
                "available_modes": ["readonly_snapshot", "payload_resident_experimental"],
                "resident_enabled": true,
            },
            "bot": { "running": true, "enabled": true },
            "watch": { "running": true },
        });
        let v = build_status_value(
            Ok(engine),
            json!({"running": true, "pid": 1234}),
            None,
            json!({"path": "payload.dll", "ready": true}),
            json!({"path": "inject.exe", "ready": true, "mode": "standard", "mode_source": "default"}),
        );

        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["mode"], json!("engine-client"));
        assert_eq!(v["engine_running"], json!(true));
        assert_eq!(v["read"]["mode"], json!("payload_resident_experimental"));
        assert_eq!(
            v["read"]["injects"],
            json!(true),
            "实验读注入状态绝不能被本地默认值覆盖"
        );
        assert_eq!(v["read"]["stats"], json!({"reads": 17, "fallbacks": 3}));
        assert_eq!(v["read"]["resident_enabled"], json!(true));
        assert_eq!(v["bot"], json!({"running": true, "enabled": true}));
        assert!(v["bot_error"].is_null());
        assert_eq!(v["wechat"], json!({"running": true, "pid": 1234}));

        for key in [
            "ok",
            "mode",
            "engine_running",
            "wechat",
            "wechat_error",
            "payload",
            "read",
            "injector",
            "bot",
            "bot_error",
            "note",
        ] {
            assert!(v.get(key).is_some(), "wx_status 顶层缺少既有键 {key}");
        }
    }

    #[test]
    fn status_fallback_read_marks_engine_mode_unconfirmed() {
        for err in [
            ErrorInfo::new("engine_unavailable", "模拟 engine 离线"),
            ErrorInfo::new("internal", "模拟 status 查询超时"),
        ] {
            let expect_up = err.code != "engine_unavailable";
            let v = build_status_value(
                Err(err),
                Value::Null,
                Some("微信没在运行".to_string()),
                json!({"path": "payload.dll", "ready": false}),
                json!({"path": "inject.exe", "ready": false}),
            );
            assert_eq!(v["engine_running"], json!(expect_up));
            assert_eq!(v["read"]["mode"], json!(wxlink_core::live_read::READ_MODE));
            assert_eq!(v["read"]["injects"], json!(false));
            assert!(v["bot"].is_null());
            assert!(v["bot_error"].is_string());
            assert!(
                v["note"]
                    .as_str()
                    .unwrap_or("")
                    .contains("未能从 engine 确认运行期读模式"),
                "离线/失败回退必须说明 read 未获 engine 确认: {}",
                v["note"]
            );
        }
    }

    #[test]
    fn unknown_tool_is_reported() {
        let e = call("wx_frobnicate", &json!({})).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("frobnicate"));
    }

    #[test]
    fn send_requires_target_and_text() {
        let e = call("wx_send", &json!({})).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("target"));
    }

    #[test]
    fn watch_is_explicitly_removed_not_silently_aliased() {
        // 旧版 wx_watch 会阻塞连接。这里必须明确报错，
        // 而不是偷偷转成别的 op 让调用方以为拿到了数据。
        let e = call("wx_watch", &json!({"seconds": 5})).unwrap_err();
        assert!(e.1.contains("wx_watch_start"), "要指出替代方案: {}", e.1);
    }

    // ─── bot 控制 / 配置读写（新工具）───

    #[test]
    fn bot_start_defaults_to_dry_run_explicitly() {
        // 不传 live 时必须显式下发 false。
        //
        // 为什么不是「省略让 engine 保持原样」：engine 记着上次的 bot_live，
        // 省略就等于「继承上一轮」。上一轮要是 live 过，这次不带参数调用
        // 就会**直接真发消息** —— 工具的 description 明写了默认 dry-run，
        // 行为和文档不一致，而且没有任何报错。
        let p = bot_start_params(&json!({}));
        assert_eq!(p["running"], true);
        assert_eq!(p["live"], false, "不传 live 必须是显式 false，不能省略");
        assert!(p.contains_key("live"), "live 键必须在 params 里");
    }

    #[test]
    fn bot_start_passes_live_through() {
        let p = bot_start_params(&json!({"live": true}));
        assert_eq!(p["live"], true);
        // 非布尔值（比如字符串）不该被猜成 true —— 静默真发是最危险的
        let p = bot_start_params(&json!({"live": "true"}));
        assert_eq!(p["live"], false, "类型不对回落到 dry-run，不能猜");
    }

    #[test]
    fn bot_start_params_never_contains_nulls() {
        // params() 的 null 跳过逻辑对 5 个新工具都适用。
        let p = bot_start_params(&json!({"live": Value::Null}));
        for (k, v) in p.iter() {
            assert!(!v.is_null(), "参数 {k} 不该是 null");
        }
        assert_eq!(p.len(), 2, "只有 running / live 两个键");
    }

    #[test]
    fn config_set_requires_text() {
        let e = call("wx_config_set", &json!({})).unwrap_err();
        assert_eq!(e.0, INVALID_PARAMS);
        assert!(e.1.contains("text"), "错误要点名参数: {}", e.1);
    }

    #[test]
    fn draft_tools_require_integer_id() {
        for name in ["wx_bot_approve", "wx_bot_reject"] {
            let (code, msg) = call(name, &json!({})).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "{name}");
            assert!(msg.contains("id"), "错误要点名缺的参数: {msg}");

            let (code, _) = call(name, &json!({"id": "1"})).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "{name} 不能接受字符串编号");

            let (code, _) = call(name, &json!({"id": -1})).unwrap_err();
            assert_eq!(code, INVALID_PARAMS, "{name} 不能接受负数编号");
        }
    }

    #[test]
    fn bot_and_config_tools_fail_loudly_without_engine() {
        // 测试版 EngineClient 固定返回离线错误（不碰命名管道）；这里验证工具层的响应映射。
        for (name, args) in [
            ("wx_bot_start", json!({})),
            ("wx_bot_stop", json!({})),
            ("wx_config_get", json!({})),
            ("wx_config_set", json!({"text": "[not valid toml"})),
        ] {
            let v = call(name, &args).unwrap_or_else(|e| panic!("{name} 不该走 RPC 错误: {e:?}"));
            assert_eq!(v["isError"], true, "{name} 没有 engine 时必须报错");
            let inner: Value =
                serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                inner["code"], "engine_unavailable",
                "{name} 失败原因不对: {inner}"
            );
        }

        // wx_bot_status/drafts/approve/reject 走 call_bot_op，没有 cfg!(test) 短路。
        // 不直接对这些工具调 call() 去测离线：即使 WXLINK_TEST_PIPE 已被隔离为非空测试管道，
        // 直连也会发起真实管道连接与等待；纯函数单测应保持零 IPC 开销。
        // 这里用注入的假不可达 caller 验证同一层响应映射。
        for (name, args) in [
            ("wx_bot_status", json!({})),
            ("wx_bot_drafts", json!({})),
            ("wx_bot_approve", json!({"id": 1})),
            ("wx_bot_reject", json!({"id": 1})),
        ] {
            let v = bot_control_tool_with(name, &args, |_op, _p| {
                Err(BotCallError {
                    message:
                        "自动回复未运行（engine 与独立 wxlink-bot 控制管道均不可达）：模拟离线"
                            .to_string(),
                    unreachable: true,
                    remote: None,
                })
            })
            .unwrap_or_else(|e| panic!("{name} 不该走 RPC 错误: {e:?}"));
            assert_eq!(v["isError"], true, "{name} 没有 engine/bot 时必须报错");
            let inner: Value =
                serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                inner["code"], "engine_unavailable",
                "{name} 失败原因不对: {inner}"
            );
            assert!(inner["message"].as_str().unwrap().contains("未运行"));
        }
    }

    #[test]
    fn bot_test_mode_validation_and_passthrough() {
        // 未传 mode：params 里不带 mode，交给 engine 走默认。
        let m = bot_test_params(&json!({"text": "在吗"})).unwrap();
        assert_eq!(m["text"], "在吗");
        assert!(!m.contains_key("mode"), "未传 mode 时不能塞进 params");

        // 合法值原样透传（允许首尾空白，trim 后精确匹配）；原有可选参数照旧透传。
        for mode in ["reply", "context_only", " context_only "] {
            let m = bot_test_params(&json!({
                "text": "在吗",
                "mode": mode,
                "target": "wxid_a",
                "sender": "张三",
                "is_group": false
            }))
            .unwrap();
            assert_eq!(m["mode"], mode.trim());
            assert_eq!(m["target"], "wxid_a");
            assert_eq!(m["sender"], "张三");
            assert_eq!(m["is_group"], false);
            assert!(!m.contains_key("include_images"));
        }

        let mi = bot_test_params(&json!({"text": "看图", "include_images": true})).unwrap();
        assert_eq!(mi["include_images"], true);

        // 非法 mode / 非字符串 mode：走 JSON-RPC -32602（INVALID_PARAMS）参数错误。
        // 参数错误返回 Err，而 forward 失败只会返回 Ok(isError=true)，所以拿到 Err
        // 本身即证明请求根本没有发出去（不会调到真实 caller）。
        for bad in [
            json!("bogus"),
            json!(""),
            json!("CONTEXT_ONLY"),
            json!("context-only"),
            json!(1),
            json!(true),
            Value::Null,
        ] {
            let (code, msg) = call("wx_bot_test", &json!({"text": "在吗", "mode": bad}))
                .expect_err("非法 mode 必须报参数错");
            assert_eq!(code, INVALID_PARAMS);
            assert!(
                msg.contains("reply") && msg.contains("context_only"),
                "报错要点明合法取值 reply / context_only: {msg}"
            );
        }

        // mode 合法但缺 text：仍按原契约报 text 缺失。
        let (code, msg) = call("wx_bot_test", &json!({"mode": "context_only"})).unwrap_err();
        assert_eq!(code, INVALID_PARAMS);
        assert!(msg.contains("text"), "缺 text 要点名 text: {msg}");
    }

    #[test]
    fn bot_approve_edited_text_maps_to_draft_id_and_trims() {
        let seen = std::cell::RefCell::new(Vec::new());
        let fake_ok = |op: Op, p: Map<String, Value>| {
            seen.borrow_mut().push((op, p));
            Ok(json!({"ok": true, "seq": 99}))
        };

        // 合法 edited_text：trim 后透传；对外入参 id 转成 draft_id，绝不带 id。
        let v = bot_control_tool_with(
            "wx_bot_approve",
            &json!({"id": 42, "edited_text": "  改后的回复  "}),
            fake_ok,
        )
        .unwrap();
        assert_eq!(v["isError"], false);
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner, json!({"ok": true, "seq": 99}));
        {
            let calls = seen.borrow();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, Op::BotApprove);
            assert_eq!(calls[0].1.get("draft_id"), Some(&json!(42)));
            assert_eq!(calls[0].1.get("edited_text"), Some(&json!("改后的回复")));
            assert!(
                !calls[0].1.contains_key("id"),
                "不能用参数名 id 撞请求信封 id"
            );
            assert_eq!(calls[0].1.len(), 2);
        }

        // 不传 edited_text：不往 params 塞，发送草稿原回复。
        let v = bot_control_tool_with("wx_bot_approve", &json!({"id": 42}), fake_ok).unwrap();
        assert_eq!(v["isError"], false);
        {
            let calls = seen.borrow();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].1, params(&[("draft_id", json!(42))]));
        }

        // reject 维持 draft_id 映射不变，忽略 edited_text。
        bot_control_tool_with(
            "wx_bot_reject",
            &json!({"id": 7, "edited_text": "拒绝不改字"}),
            fake_ok,
        )
        .unwrap();
        {
            let calls = seen.borrow();
            assert_eq!(calls.len(), 3);
            assert_eq!(calls[2].0, Op::BotReject);
            assert_eq!(calls[2].1, params(&[("draft_id", json!(7))]));
        }
    }

    #[test]
    fn bot_approve_bad_edited_text_never_calls_caller() {
        let calls = std::cell::Cell::new(0usize);
        let counting_caller = |_op: Op, _p: Map<String, Value>| {
            calls.set(calls.get() + 1);
            Ok(json!({"ok": true}))
        };

        for bad in [
            json!(""),
            json!("   "),
            json!(" \t\r\n "),
            json!(123),
            json!(false),
            json!(["改字"]),
            json!({"text": "x"}),
            Value::Null,
        ] {
            let is_blank = bad.as_str().is_some_and(|s| s.trim().is_empty());
            let (code, msg) = bot_control_tool_with(
                "wx_bot_approve",
                &json!({"id": 5, "edited_text": bad}),
                counting_caller,
            )
            .expect_err("空串/空白/非字符串 edited_text 必须报参数错");
            assert_eq!(code, INVALID_PARAMS, "edited_text={bad} 要走 -32602");
            assert!(msg.contains("edited_text"), "错误要点名 edited_text: {msg}");
            if is_blank {
                assert!(msg.contains("不能为空"), "空白文本要说明不能为空: {msg}");
            }
        }
        assert_eq!(calls.get(), 0, "参数不合法时假 caller 必须一次都没被调用");

        // id 本身不合法时同样 0 次调用。
        let (code, _) = bot_control_tool_with(
            "wx_bot_approve",
            &json!({"id": -1, "edited_text": "正常文本"}),
            counting_caller,
        )
        .unwrap_err();
        assert_eq!(code, INVALID_PARAMS);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn bot_control_tools_route_once_and_preserve_error_semantics() {
        for (name, args, want_op, want_params) in [
            ("wx_bot_status", json!({}), Op::BotStatus, params(&[])),
            ("wx_bot_drafts", json!({}), Op::BotDrafts, params(&[])),
            (
                "wx_bot_approve",
                json!({"id": 3}),
                Op::BotApprove,
                params(&[("draft_id", json!(3))]),
            ),
            (
                "wx_bot_reject",
                json!({"id": 4}),
                Op::BotReject,
                params(&[("draft_id", json!(4))]),
            ),
        ] {
            let seen = std::cell::RefCell::new(Vec::new());
            let ok_caller = |op: Op, p: Map<String, Value>| {
                seen.borrow_mut().push((op, p));
                Ok(json!({"ok": true}))
            };
            let v = bot_control_tool_with(name, &args, ok_caller).unwrap();
            assert_eq!(v["isError"], false, "{name} 成功结果不能标 isError");
            assert_eq!(
                seen.borrow().as_slice(),
                &[(want_op, want_params)],
                "{name} 下发的 Op/params 不匹配"
            );

            // engine 明确返回业务错误（如限流）：包装层只调一次 caller，不重试不 fallback，
            // 并原样保留远端 code / message / retry_after_ms（AI 靠 retryable 判断能否重试）。
            let err_calls = std::cell::Cell::new(0usize);
            let remote_reject = |_op: Op, _p: Map<String, Value>| {
                err_calls.set(err_calls.get() + 1);
                Err(BotCallError::remote(
                    "engine",
                    ErrorInfo {
                        code: "rate_limited".into(),
                        message: "发送太快了".into(),
                        retry_after_ms: Some(1500),
                    },
                ))
            };
            let v = bot_control_tool_with(name, &args, remote_reject)
                .expect("远端业务错误走 isError 工具结果，不是 JSON-RPC 参数错");
            assert_eq!(err_calls.get(), 1, "{name} 遇到业务拒绝绝不能重发/重试");
            assert_eq!(v["isError"], true);
            let inner: Value =
                serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                inner["code"], "rate_limited",
                "{name} 要保留远端错误码: {inner}"
            );
            assert_eq!(inner["message"], "发送太快了");
            assert_eq!(inner["retry_after_ms"], 1500);
            assert_eq!(inner["retryable"], true);

            // 连接建立后的超时/通信错误（unreachable=false, remote=None）：同样只调一次，
            // 绝不换端点重发写请求。
            let other_calls = std::cell::Cell::new(0usize);
            let timeout_caller = |_op: Op, _p: Map<String, Value>| {
                other_calls.set(other_calls.get() + 1);
                Err(BotCallError::other("engine", "等待响应超时"))
            };
            let v = bot_control_tool_with(name, &args, timeout_caller).unwrap();
            assert_eq!(other_calls.get(), 1, "{name} 发送中超时绝不能换进程重发");
            assert_eq!(v["isError"], true);
            let inner: Value =
                serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(inner["code"], "internal");
            assert!(inner["message"].as_str().unwrap().contains("超时"));
        }
    }

    #[test]
    fn status_reports_bot_section_even_without_engine() {
        // wx_status 必须永远成功，bot 字段允许为 null（engine 没跑）
        let v = status();
        assert_eq!(v["isError"], false, "engine 没跑也不该让 wx_status 失败");
        let inner: Value = serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(inner.get("bot").is_some(), "status 必须有 bot 字段");
        assert!(inner["bot"].is_null(), "engine 没跑时 bot 应当是 null");
        assert!(inner["bot_error"].as_str().unwrap().contains("engine"));
        // 注入方式追加字段：规范值与来源枚举
        assert!(
            matches!(
                inner["injector"]["mode"].as_str(),
                Some("standard" | "reflective")
            ),
            "injector.mode 必须是 standard/reflective: {}",
            inner["injector"]
        );
        assert!(
            matches!(
                inner["injector"]["mode_source"].as_str(),
                Some("env" | "config" | "default")
            ),
            "injector.mode_source 必须是 env/config/default: {}",
            inner["injector"]
        );
    }

    fn assert_clean_params(p: &Map<String, Value>) {
        for (k, v) in p {
            assert!(
                !matches!(k.as_str(), "id" | "v" | "op"),
                "params 不能含信封键 {k}"
            );
            assert!(!v.is_null(), "params 不能含 null 值: {k}");
        }
    }

    #[test]
    fn ext_read_request_defaults_and_wire_safety() {
        for (name, input, want_op, want_params, wire) in [
            (
                "wx_contacts",
                json!({}),
                Op::Contacts,
                json!({"kind":"friend","query":"","limit":50,"offset":0}),
                "contacts",
            ),
            (
                "wx_moments",
                json!({}),
                Op::Moments,
                json!({"query":"","limit":20,"offset":0}),
                "moments",
            ),
            (
                "wx_favorites",
                json!({}),
                Op::Favorites,
                json!({"query":"","limit":20,"offset":0}),
                "favorites",
            ),
            (
                "wx_group_members",
                json!({"group":" room_demo@chatroom "}),
                Op::GroupMembers,
                json!({"group":"room_demo@chatroom","limit":100,"offset":0}),
                "group_members",
            ),
        ] {
            let (op, p) = ext_read_request(name, &input)
                .unwrap_or_else(|e| panic!("{name} 默认参数失败: {e:?}"));
            assert_eq!(op, want_op);
            assert_eq!(op.as_str(), wire);
            assert_eq!(Value::Object(p.clone()), want_params, "{name} 默认参数不符");
            assert_clean_params(&p);
        }
        for name in [
            "wx_contacts",
            "wx_moments",
            "wx_favorites",
            "wx_group_members",
        ] {
            for bad in [json!([]), json!(null), json!("x"), json!(1)] {
                assert_eq!(ext_read_request(name, &bad).unwrap_err().code, "bad_params");
            }
        }
        assert_eq!(
            ext_read_request("wx_search", &json!({})).unwrap_err().code,
            "bad_params"
        );
    }

    #[test]
    fn ext_read_request_contacts_kind_and_strict_pagination() {
        for kind in [
            "friend", "group", "official", "openim", "stranger", "cached", "other", "all",
        ] {
            let mixed = format!("  {}  ", kind.to_ascii_uppercase());
            let (op, p) = ext_read_request(
                "wx_contacts",
                &json!({"kind": mixed, "query": " 张 ", "limit": 500, "offset": 10}),
            )
            .unwrap();
            assert_eq!(op, Op::Contacts);
            assert_eq!(p["kind"], kind);
            assert_eq!(p["query"], " 张 ");
            assert_eq!(p["limit"], 500);
            assert_eq!(p["offset"], 10);
        }
        for bad_kind in [
            json!(""),
            json!("  "),
            json!("bogus"),
            json!(1),
            json!(true),
            json!(["friend"]),
        ] {
            assert_eq!(
                ext_read_request("wx_contacts", &json!({"kind": bad_kind}))
                    .unwrap_err()
                    .code,
                "bad_params"
            );
        }
        assert_eq!(
            ext_read_request("wx_contacts", &json!({"query": 1}))
                .unwrap_err()
                .code,
            "bad_params"
        );

        for bad in [
            json!(0),
            json!(501),
            json!(-1),
            json!("50"),
            json!(1.5),
            json!(1.0),
            json!(true),
        ] {
            assert_eq!(
                ext_read_request("wx_contacts", &json!({"limit": bad}))
                    .unwrap_err()
                    .code,
                "bad_params",
                "limit={bad}"
            );
        }
        for bad in [json!(-1), json!("0"), json!(1.5), json!(true)] {
            assert_eq!(
                ext_read_request("wx_contacts", &json!({"offset": bad}))
                    .unwrap_err()
                    .code,
                "bad_params",
                "offset={bad}"
            );
        }
        assert!(ext_read_request("wx_contacts", &json!({"offset": 0, "limit": 1})).is_ok());
        assert!(ext_read_request("wx_contacts", &json!({"offset": i64::MAX})).is_ok());
    }

    #[test]
    fn ext_read_request_moments_time_days_and_filters() {
        let (op, p) = ext_read_request(
            "wx_moments",
            &json!({
                "query": "咖啡", "user": " Alice ", "after_time": "2025-01-01",
                "before_time": "2025-01-31 23:59:59", "days": 7, "limit": 200, "offset": 5
            }),
        )
        .unwrap();
        assert_eq!(op, Op::Moments);
        assert_clean_params(&p);
        assert_eq!(p.len(), 7);
        assert_eq!(p["query"], "咖啡");
        assert_eq!(p["user"], "Alice");
        assert_eq!(
            p["after_time"],
            json!(wxlink_catalog::parse_time_value(&json!("2025-01-01")).unwrap())
        );
        assert_eq!(
            p["before_time"],
            json!(wxlink_catalog::parse_time_value(&json!("2025-01-31 23:59:59")).unwrap())
        );
        assert_eq!(
            p["days"], 7,
            "days 必须原样透传给 engine，MCP 侧不能混入当前时间"
        );
        assert_eq!(p["limit"], 200);
        assert_eq!(p["offset"], 5);

        // 仅给 days 时只透传 days 整数，由 engine 按执行时刻计算下界。
        let (_, only_days) = ext_read_request("wx_moments", &json!({"days": 3})).unwrap();
        assert_eq!(
            only_days,
            json!({"query":"","limit":20,"offset":0,"days":3})
                .as_object()
                .unwrap()
                .clone()
        );

        let (_, omitted) = ext_read_request(
            "wx_moments",
            &json!({"user": "  ", "after_time": null, "before_time": null}),
        )
        .unwrap();
        assert_eq!(
            omitted,
            json!({"query":"","limit":20,"offset":0})
                .as_object()
                .unwrap()
                .clone()
        );

        for bad_time in [
            json!(""),
            json!("   "),
            json!("not-a-date"),
            json!(true),
            json!(1.5),
            json!({}),
            json!([1]),
        ] {
            for key in ["after_time", "before_time"] {
                assert_eq!(
                    ext_read_request("wx_moments", &json!({key: bad_time}))
                        .unwrap_err()
                        .code,
                    "bad_params",
                    "{key}={bad_time}"
                );
            }
        }
        for bad_user in [json!(1), json!(true), json!([])] {
            assert_eq!(
                ext_read_request("wx_moments", &json!({"user": bad_user}))
                    .unwrap_err()
                    .code,
                "bad_params"
            );
        }
        assert_eq!(
            ext_read_request(
                "wx_moments",
                &json!({"after_time": 200, "before_time": 100})
            )
            .unwrap_err()
            .code,
            "bad_params"
        );
        assert_eq!(
            ext_read_request(
                "wx_moments",
                &json!({"after_time": 200, "before_time": 100, "days": 1})
            )
            .unwrap_err()
            .code,
            "bad_params",
            "给 days 也不能掩盖颠倒的原始区间"
        );
        assert_eq!(
            ext_read_request("wx_moments", &json!({"limit": 201}))
                .unwrap_err()
                .code,
            "bad_params"
        );
        for bad_days in [json!(0), json!(-1), json!("7"), json!(1.5)] {
            assert_eq!(
                ext_read_request("wx_moments", &json!({"days": bad_days}))
                    .unwrap_err()
                    .code,
                "bad_params"
            );
        }
        let (_, str_ts) =
            ext_read_request("wx_moments", &json!({"after_time": "1700000000"})).unwrap();
        assert_eq!(str_ts["after_time"], 1700000000i64);
    }

    #[test]
    fn ext_read_request_favorites_type_tag_and_limits() {
        let (op, p) = ext_read_request("wx_favorites", &json!({
            "query": "报销", "type": " LINK ", "tag": " work ", "after_time": 100, "before_time": 200,
            "days": 5, "limit": 500, "offset": 1
        })).unwrap();
        assert_eq!(op, Op::Favorites);
        assert_clean_params(&p);
        assert_eq!(p["type"], 5);
        assert_eq!(p["tag"], "work");
        assert_eq!(p["query"], "报销");
        assert_eq!(p["limit"], 500);

        for (t, want) in [
            (json!("text"), 1),
            (json!("file"), 8),
            (json!(8), 8),
            (json!("14"), 14),
            (json!("miniprogram"), 19),
        ] {
            let (_, p) = ext_read_request("wx_favorites", &json!({"type": t})).unwrap();
            assert_eq!(p["type"], want, "type={t}");
        }
        for empty_type in [json!(""), json!("   "), Value::Null] {
            let (_, p) = ext_read_request("wx_favorites", &json!({"type": empty_type})).unwrap();
            assert!(!p.contains_key("type"), "空 type 应省略: {p:?}");
        }
        for bad_type in [
            json!("not-a-type"),
            json!(true),
            json!(1.5),
            json!([]),
            json!({}),
        ] {
            assert_eq!(
                ext_read_request("wx_favorites", &json!({"type": bad_type}))
                    .unwrap_err()
                    .code,
                "bad_params",
                "type={bad_type}"
            );
        }
        let (_, tag_blank) = ext_read_request("wx_favorites", &json!({"tag": "  "})).unwrap();
        assert!(!tag_blank.contains_key("tag"));
        assert_eq!(
            ext_read_request("wx_favorites", &json!({"tag": 5}))
                .unwrap_err()
                .code,
            "bad_params"
        );
        assert_eq!(
            ext_read_request("wx_favorites", &json!({"limit": 501}))
                .unwrap_err()
                .code,
            "bad_params"
        );
        assert_eq!(
            ext_read_request("wx_favorites", &json!({"limit": 0}))
                .unwrap_err()
                .code,
            "bad_params"
        );
        assert_eq!(
            ext_read_request("wx_favorites", &json!({"days": 0}))
                .unwrap_err()
                .code,
            "bad_params"
        );
        assert_eq!(
            ext_read_request("wx_favorites", &json!({"after_time": 9, "before_time": 2}))
                .unwrap_err()
                .code,
            "bad_params"
        );
    }

    #[test]
    fn ext_read_request_group_and_call_routing_errors() {
        let (op, p) = ext_read_request(
            "wx_group_members",
            &json!({"group": " 技术群 ", "limit": 1000, "offset": 10}),
        )
        .unwrap();
        assert_eq!(op, Op::GroupMembers);
        assert_eq!(
            Value::Object(p),
            json!({"group":"技术群","limit":1000,"offset":10})
        );

        for bad_args in [
            json!({}),
            json!({"group": ""}),
            json!({"group": "   "}),
            json!({"group": 123}),
            json!({"group": "room@chatroom", "limit": 0}),
            json!({"group": "room@chatroom", "limit": 1001}),
            json!({"group": "room@chatroom", "limit": -2}),
            json!({"group": "room@chatroom", "offset": -1}),
        ] {
            assert_eq!(
                ext_read_request("wx_group_members", &bad_args)
                    .unwrap_err()
                    .code,
                "bad_params"
            );
            let err = call("wx_group_members", &bad_args).unwrap_err();
            assert_eq!(
                err.0, INVALID_PARAMS,
                "call 必须把参数错误映射为 -32602: {bad_args}"
            );
        }
        for name in [
            "wx_contacts",
            "wx_moments",
            "wx_favorites",
            "wx_group_members",
        ] {
            let bad = if name == "wx_group_members" {
                json!({"group":"a@chatroom","limit":0})
            } else {
                json!({"limit":0})
            };
            assert_eq!(call(name, &bad).unwrap_err().0, INVALID_PARAMS);
            assert_eq!(
                call(name, &json!({"limit": "abc"})).unwrap_err().0,
                INVALID_PARAMS
            );

            let valid = if name == "wx_group_members" {
                json!({"group":"a@chatroom"})
            } else {
                json!({})
            };
            let v = call(name, &valid)
                .unwrap_or_else(|e| panic!("{name} 合法参数不应走 RPC 错: {e:?}"));
            assert_eq!(
                v["isError"], true,
                "测试态 EngineClient 短路应返回 isError content: {v}"
            );
            let inner: Value =
                serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(inner["code"], "engine_unavailable", "{name}: {inner}");
        }
    }

    #[test]
    fn send_has_no_allow_param_anymore() {
        // 白名单只能来自配置文件 —— AI 客户端不该能自己声明。
        // 这条测试守着这个设计决定。
        let schema = crate::tools::list();
        let send = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "wx_send")
            .expect("必须有 wx_send");
        let req: Vec<&str> = send["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(!req.contains(&"allow"), "allow 不再是调用方参数");
    }
}
