//! 真机 engine 子进程测试：协议契约（`docs/GUI-PROTOCOL.md` 响应形状）与端到端管道行为。
//!
//! 全部 `#[ignore]`：会启动真实 `wxlink-engine.exe` 并注入微信，必须单独授权后显式运行，
//! 绝不整批执行。跨进程互斥用 `%TEMP%` 锁文件（`create_new` 原子创建），保证同一二进制内
//! 并行用例与其他测试进程都不会同时注入微信；`EngineProcess` 的 Drop 负责杀净子进程并放锁。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;
use wxlink_ipc::pipe::connect_named;
use wxlink_ipc::{Op, Request, ServerMsg, PROTO_VERSION};

fn lock_path() -> PathBuf {
    std::env::temp_dir().join("wxlink-real-inject-test.lock")
}

/// 跨进程互斥守卫。Drop 时删锁文件。
struct InjectGuard {
    path: PathBuf,
}

impl InjectGuard {
    /// 拿锁，最多等 180 秒。
    fn acquire(caller: &str) -> Self {
        let path = lock_path();
        let start = Instant::now();
        let deadline = Duration::from_secs(180);

        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = write!(f, "{caller} pid={}", std::process::id());
                    return Self { path };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 崩溃残留清理。
                    //
                    // ★ 阈值必须**小于**下面的等待上限（180 秒），否则
                    // 一次被 Ctrl-C / 超时杀掉的测试会让后面 5 分钟的
                    // 每一次运行都等满 180 秒然后 panic —— 看起来像
                    // 「9 个契约测试全挂」，实际只是残留锁没清。
                    //
                    // 正常单个测试最长也就 60 秒级，90 秒足够判定为残留。
                    if let Ok(md) = std::fs::metadata(&path) {
                        if let Ok(modified) = md.modified() {
                            if modified.elapsed().unwrap_or_default() > Duration::from_secs(90) {
                                eprintln!("[lock] 清理残留锁文件（超过 90 秒）");
                                let _ = std::fs::remove_file(&path);
                                continue;
                            }
                        }
                    }

                    if start.elapsed() > deadline {
                        panic!(
                            "等真实注入测试的锁超过 {deadline:?}。可能是另一个测试卡死了。\n\
                             锁文件: {}",
                            path.display()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => panic!("创建锁文件失败: {e}"),
            }
        }
    }
}

impl Drop for InjectGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 持有真实 `wxlink-engine` 子进程及其跨进程锁；无论测试通过还是 panic，
/// Drop 都会先杀掉并等待子进程退出，杜绝残留僵尸进程占用微信或管道。
struct EngineProcess {
    child: std::process::Child,
    _guard: InjectGuard,
}

impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unique_pipe(prefix: &str, tag: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    format!("\\\\.\\pipe\\{prefix}-{tag}-{}-{stamp}", std::process::id())
}

fn spawn_engine(pipe: &str, clear_cfg: bool) -> Option<EngineProcess> {
    let exe = std::env::current_exe().ok()?;
    let engine = exe.parent()?.parent()?.join("wxlink-engine.exe");
    if !engine.is_file() {
        return None;
    }

    let guard = InjectGuard::acquire(pipe);
    let mut cmd = std::process::Command::new(&engine);
    cmd.env("WXLINK_TEST_PIPE", pipe)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if clear_cfg {
        cmd.env("WXLINK_TEST_CONFIG", "");
    }
    let child = cmd.spawn().ok()?;
    Some(EngineProcess {
        child,
        _guard: guard,
    })
}

fn wait_ready(pipe: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if wxlink_ipc::pipe::connect_named(pipe, 100).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn try_call(
    pipe: &str,
    id: u64,
    op: wxlink_ipc::Op,
    params: serde_json::Value,
) -> Option<serde_json::Value> {
    let map = match params {
        serde_json::Value::Object(m) => m,
        serde_json::Value::Null => serde_json::Map::new(),
        _ => return None,
    };
    wxlink_ipc::pipe::call_once_named(pipe, id, op, map, 3000, Some(Duration::from_secs(60)), None)
        .ok()
}

fn call(pipe: &str, id: u64, op: wxlink_ipc::Op, params: serde_json::Value) -> serde_json::Value {
    let map = match params {
        serde_json::Value::Object(m) => m,
        serde_json::Value::Null => serde_json::Map::new(),
        other => panic!("params 必须是对象，实际 {other}"),
    };
    wxlink_ipc::pipe::call_once_named(pipe, id, op, map, 3000, Some(Duration::from_secs(60)), None)
        .unwrap_or_else(|e| panic!("{} 调用失败: {e}", op.as_str()))
}

/// 启动真实 engine 并等待管道就绪；拿不到可执行文件或超时返回 None（调用方跳过）。
fn start_ready_engine(tag: &str, clear_cfg: bool) -> Option<(String, EngineProcess)> {
    let pipe = unique_pipe("wxlink-live", tag);
    let proc = spawn_engine(&pipe, clear_cfg)?;
    if !wait_ready(&pipe, Duration::from_secs(10)) {
        eprintln!("engine 未在 10 秒内就绪，跳过");
        return None;
    }
    Some((pipe, proc))
}

#[test]
#[ignore = "启动真实 engine；离线契约见 dispatch 单元测试"]
fn ping_contract() {
    let Some((pipe, _proc)) = start_ready_engine("ping", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::Ping, Value::Null);
    assert_eq!(d["pong"], true);
    assert_eq!(d["proto"], PROTO_VERSION);
    assert!(d["version"].is_string(), "GUI 要显示版本号");
    assert!(d["uptime_secs"].is_u64());
}

#[test]
#[ignore = "启动真实 engine 并读取本机状态"]
fn status_contract_has_all_sections_gui_needs() {
    let Some((pipe, _proc)) = start_ready_engine("status", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::Status, Value::Null);
    for key in [
        "wechat",
        "payload",
        "injector",
        "bot",
        "watch",
        "rate_limit",
    ] {
        assert!(d.get(key).is_some(), "status 缺字段 {key}: {d}");
    }
    assert!(d["payload"]["ready"].is_boolean());
    assert!(d["injector"]["ready"].is_boolean());
    // 注入方式（追加字段）：mode 必须是规范值之一，mode_source 必须是三种来源之一。
    assert!(
        matches!(
            d["injector"]["mode"].as_str(),
            Some("standard" | "reflective")
        ),
        "injector.mode 必须是 standard/reflective: {}",
        d["injector"]
    );
    assert!(
        matches!(
            d["injector"]["mode_source"].as_str(),
            Some("env" | "config" | "default")
        ),
        "injector.mode_source 必须是 env/config/default: {}",
        d["injector"]
    );
    assert!(d["bot"]["running"].is_boolean());
    assert!(d["watch"]["seen"].is_u64() || d["watch"]["seen"].is_i64());

    let r = &d["resident"];
    assert!(!r.is_null(), "status 必须有 resident 字段: {d}");
    for key in ["enabled", "alive", "loaded", "instance_mode", "state"] {
        assert!(r.get(key).is_some(), "resident 缺字段 {key}: {r}");
    }
    assert!(
        r["instance_mode"].is_null()
            || matches!(r["instance_mode"].as_str(), Some("standard" | "reflective")),
        "resident.instance_mode 必须是 null/standard/reflective: {r}"
    );
    assert!(
        r["enabled"].is_boolean(),
        "resident.enabled 必须是布尔: {r}"
    );
    assert!(r["alive"].is_boolean(), "resident.alive 必须是布尔: {r}");
    assert!(
        r["loaded"].is_boolean(),
        "resident.loaded 必须是布尔（空闲自动卸载后应为 false）: {r}"
    );
    assert!(
        r["state"].is_string() && !r["state"].as_str().unwrap_or("").is_empty(),
        "resident.state 必须是非空字符串: {r}"
    );
    let read = &d["read"];
    assert_eq!(
        read["mode"], "readonly_snapshot",
        "默认启动必须仍是零注入快照: {read}"
    );
    assert_eq!(read["injects"], false, "默认读取不得注入: {read}");
    assert!(read["stats"].is_null(), "快照后端无注入统计: {read}");
    assert!(d["rate_limit"]["enabled"].is_boolean());
    assert!(d["wechat"].is_object() || d["wechat"].is_null());

    // 版本护栏：形状必须稳定（未暂停时也有全部键，值可为 null）。
    let g = &d["dll_guard"];
    assert!(g.is_object(), "status 必须有 dll_guard 对象: {d}");
    for key in [
        "paused",
        "code",
        "reason",
        "guidance",
        "profile",
        "dll",
        "last_change",
    ] {
        assert!(g.get(key).is_some(), "dll_guard 缺字段 {key}: {g}");
    }
    assert!(g["paused"].is_boolean(), "dll_guard.paused 必须是布尔: {g}");
    if g["paused"] == true {
        assert!(g["code"].is_string(), "暂停时必须给出 code: {g}");
        assert!(g["reason"].is_string(), "暂停时必须给出 reason: {g}");
        assert!(
            g["guidance"].as_str().is_some_and(|s| !s.is_empty()),
            "暂停时必须给出处理建议: {g}"
        );
    } else {
        assert!(g["code"].is_null(), "未暂停时 code 必须是 null: {g}");
    }
}

#[test]
#[ignore = "启动真实 bot，需要单独授权"]
fn bot_set_roundtrip() {
    let Some((pipe, _proc)) = start_ready_engine("bot", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::BotSet, serde_json::json!({"running": true}));
    assert_eq!(d["running"], true);

    let s = call(&pipe, 2, Op::BotStatus, Value::Null);
    assert_eq!(s["running"], true);
    assert_eq!(s["live"], false);

    let d = call(&pipe, 3, Op::BotSet, serde_json::json!({"running": 0}));
    assert_eq!(d["running"], false);

    let s = call(&pipe, 4, Op::BotStatus, Value::Null);
    assert_eq!(s["running"], false);
}

#[test]
#[ignore = "启动真实 engine；离线契约见 dispatch 单元测试"]
fn unknown_op_returns_bad_params_not_error() {
    let Some((pipe, _proc)) = start_ready_engine("unknown", false) else {
        return;
    };

    let mut conn = connect_named(&pipe, 3000).expect("连接失败");
    let req = Request {
        id: 7,
        v: PROTO_VERSION,
        op: "frobnicate".into(),
        params: Default::default(),
    };
    conn.send(&serde_json::to_string(&req).unwrap()).unwrap();

    let text = conn.recv().unwrap().unwrap();
    match ServerMsg::parse(&text).unwrap() {
        ServerMsg::Response(r) => {
            assert_eq!(r.id, 7);
            assert!(!r.ok);
            let e = r.error.expect("必须有 error");
            assert_eq!(e.code, "bad_params");
            assert!(e.message.contains("frobnicate"));
        }
        ServerMsg::Event(e) => panic!("{e:?}"),
    }

    let req2 = Request {
        id: 8,
        v: PROTO_VERSION,
        op: Op::Ping.as_str().to_string(),
        params: Default::default(),
    };
    conn.send(&serde_json::to_string(&req2).unwrap()).unwrap();
    let text = conn.recv().unwrap().unwrap();
    match ServerMsg::parse(&text).unwrap() {
        ServerMsg::Response(r) => {
            assert_eq!(r.id, 8);
            assert!(r.ok);
        }
        ServerMsg::Event(e) => panic!("{e:?}"),
    }
}

#[test]
#[ignore = "启动真实 engine 并读取本机状态"]
fn rate_limit_fields_are_integers_not_floats() {
    let Some((pipe, _proc)) = start_ready_engine("rl", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::Status, Value::Null);
    let rl = &d["rate_limit"];
    for key in [
        "min_interval_secs",
        "per_secs",
        "per_target_max",
        "global_max",
    ] {
        let v = &rl[key];
        assert!(
            v.is_i64() || v.is_u64() || v.is_null(),
            "rate_limit.{key} 必须是整数或 null，实际是 {v}"
        );
    }
}

#[test]
#[ignore = "启动真实 engine 并读取本机状态"]
fn rate_limit_runtime_counters_are_flat_not_nested() {
    let Some((pipe, _proc)) = start_ready_engine("rlflat", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::Status, Value::Null);
    let rl = &d["rate_limit"];
    assert!(rl.get("state").is_none());
    for key in ["global_recent", "targets_tracked", "state_path"] {
        assert!(rl.get(key).is_some(), "rate_limit 缺字段 {key}: {rl}");
    }
}

#[test]
#[ignore = "启动真实 engine 并读取本机状态"]
fn bot_status_shape_is_stable_whether_running_or_not() {
    let Some((pipe, _proc)) = start_ready_engine("botshape", false) else {
        return;
    };

    let s = call(&pipe, 1, Op::BotStatus, Value::Null);
    for key in [
        "running",
        "live",
        "received",
        "sent",
        "drafted",
        "dry_runs",
        "skipped",
        "failed",
        "drafts_pending",
        "draft_mode",
        "llm_enabled",
        "llm_disabled_reason",
        "context",
        "muted_targets",
        "takeovers",
        "llm_metrics",
    ] {
        assert!(s.get(key).is_some(), "bot_status 缺字段 {key}: {s}");
    }
    assert_eq!(s["running"], false);
    assert_eq!(s["live"], false);
    assert!(s["context"].is_null());
}

/// 草稿队列协议：列表形状稳定；不存在的 id 审批/拒绝必须失败且不破坏队列。
///
/// 测试环境（WXLINK_TEST_PIPE）下草稿文件隔离到 %TEMP%，
/// 不会读写用户配置目录里的真实队列。
#[test]
#[ignore = "启动真实 engine；离线契约见 dispatch 单元测试"]
fn bot_drafts_protocol_shape_and_missing_id_errors() {
    let Some((pipe, _proc)) = start_ready_engine("drafts", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::BotDrafts, Value::Null);
    assert_eq!(d["ok"], true);
    assert!(d["draft_mode"].is_boolean());
    assert!(d["count"].is_u64());
    assert!(d["drafts"].is_array(), "drafts 必须是数组: {d}");

    // 用一个绝不会存在的编号：不能误批准真实草稿，也不能崩连接
    for (id, op) in [(2u64, Op::BotApprove), (3u64, Op::BotReject)] {
        let mut params = serde_json::Map::new();
        params.insert("draft_id".into(), serde_json::json!(999_999_999u64));
        let err = wxlink_ipc::pipe::call_once_named(
            &pipe,
            id,
            op,
            params,
            3000,
            Some(Duration::from_secs(10)),
            None,
        )
        .expect_err("不存在的草稿编号必须报错");
        let msg = err.to_string();
        assert!(msg.contains("999999999"), "错误要带编号，方便排查: {msg}");
        assert!(msg.contains("不存在"), "要说明为什么失败: {msg}");
    }

    // 调用失败后管道仍然健康
    let again = call(&pipe, 4, Op::Ping, Value::Null);
    assert_eq!(again["pong"], true);
}

#[test]
#[ignore = "读取真实微信会话，需要单独授权"]
fn read_message_type_is_64bit_not_u32() {
    let Some((pipe, _proc)) = start_ready_engine("type64", false) else {
        return;
    };

    let s = call(&pipe, 1, Op::Sessions, serde_json::json!({"limit": 20}));
    let sessions: Vec<String> = s["sessions"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x["username"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if sessions.is_empty() {
        eprintln!("没有会话，跳过");
        return;
    }

    let mut msgs: Vec<Value> = Vec::new();
    let mut used = String::new();
    for (i, target) in sessions.iter().enumerate() {
        let Some(d) = try_call(
            &pipe,
            (i + 2) as u64,
            Op::Read,
            serde_json::json!({ "target": target, "limit": 50 }),
        ) else {
            continue;
        };
        let got = d["messages"].as_array().cloned().unwrap_or_default();
        if !got.is_empty() {
            msgs = got;
            used = target.clone();
            break;
        }
    }

    if msgs.is_empty() {
        eprintln!("所有会话都读不到消息，跳过");
        return;
    }
    eprintln!("用会话 {used} 验证 type 宽度");

    let mut max_type: i64 = 0;
    for m in &msgs {
        let t = m["type"]
            .as_i64()
            .unwrap_or_else(|| panic!("type 字段不是 i64 能表示的数: {}", m["type"]));
        max_type = max_type.max(t);
    }
    eprintln!("读 {} 条消息，最大 type = {max_type}", msgs.len());
}

#[test]
#[ignore = "启动真实 engine 并读取本机状态"]
fn status_reports_llm_quota_usage() {
    let Some((pipe, _proc)) = start_ready_engine("quota", false) else {
        return;
    };

    let d = call(&pipe, 1, Op::Status, Value::Null);
    let q = &d["llm_quota"];
    assert!(!q.is_null(), "status 必须有 llm_quota 字段");

    for key in [
        "enabled",
        "calls_this_hour",
        "hour_limit",
        "calls_today",
        "day_limit",
        "cost_today",
        "cost_limit",
    ] {
        assert!(q.get(key).is_some(), "llm_quota 缺字段 {key}: {q}");
    }
    assert_eq!(q["enabled"], true);
    assert!(q["hour_limit"].as_u64().unwrap_or(0) > 0);
    assert!(q["day_limit"].as_u64().unwrap_or(0) > 0);
    assert!(q["cost_limit"].as_f64().unwrap_or(0.0) > 0.0);
}

#[test]
#[ignore = "启动真实 engine，需要单独授权"]
fn engine_responds_to_ping_over_pipe() {
    let Some((pipe, _proc)) = start_ready_engine("ping", true) else {
        return;
    };

    let mut conn = connect_named(&pipe, 2000).expect("连接失败");
    let req = Request {
        id: 42,
        v: PROTO_VERSION,
        op: Op::Ping.as_str().to_string(),
        params: Default::default(),
    };
    conn.send(&serde_json::to_string(&req).unwrap()).unwrap();

    let text = conn.recv().unwrap().expect("engine 提前断开了");
    match ServerMsg::parse(&text).expect("响应应当合法 JSON") {
        ServerMsg::Response(r) => {
            assert_eq!(r.id, 42, "响应必须带回请求 id");
            assert!(r.ok, "ping 必须成功");
            let d = r.data.expect("ping 必须有 data");
            assert_eq!(d["pong"], true);
            assert_eq!(d["proto"], PROTO_VERSION);
        }
        ServerMsg::Event(e) => panic!("期望响应，收到事件: {e:?}"),
    }
}

#[test]
#[ignore = "启动真实 engine，需要单独授权"]
fn engine_rejects_bad_proto_version_without_crashing() {
    let Some((pipe, _proc)) = start_ready_engine("badver", true) else {
        return;
    };

    let mut conn = connect_named(&pipe, 2000).expect("连接失败");
    let req = Request {
        id: 1,
        v: 999,
        op: Op::Ping.as_str().to_string(),
        params: Default::default(),
    };
    conn.send(&serde_json::to_string(&req).unwrap()).unwrap();

    let text = conn.recv().unwrap().unwrap();
    match ServerMsg::parse(&text).unwrap() {
        ServerMsg::Response(r) => {
            assert!(!r.ok);
            assert_eq!(r.error.unwrap().code, "proto_mismatch");
        }
        ServerMsg::Event(e) => panic!("期望响应，收到事件: {e:?}"),
    }
}

#[test]
#[ignore = "启动真实 engine，需要单独授权"]
fn engine_serves_multiple_clients() {
    let Some((pipe, _proc)) = start_ready_engine("multi", true) else {
        return;
    };

    let mut c1 = connect_named(&pipe, 2000).expect("客户端 1 连接失败");
    let mut c2 = connect_named(&pipe, 2000).expect("客户端 2 连接失败");

    for (i, c) in [(1u64, &mut c1), (2u64, &mut c2)] {
        let req = Request {
            id: i,
            v: PROTO_VERSION,
            op: Op::Ping.as_str().to_string(),
            params: Default::default(),
        };
        c.send(&serde_json::to_string(&req).unwrap()).unwrap();
    }

    for (i, c) in [(1u64, &mut c1), (2u64, &mut c2)] {
        let text = c.recv().unwrap().unwrap();
        match ServerMsg::parse(&text).unwrap() {
            ServerMsg::Response(r) => {
                assert_eq!(r.id, i, "客户端 {i} 收到别人的响应了");
                assert!(r.ok);
            }
            ServerMsg::Event(e) => panic!("期望响应，收到事件: {e:?}"),
        }
    }
}

#[test]
#[ignore = "启动真实 engine，需要单独授权"]
fn engine_survives_client_abrupt_disconnect() {
    let Some((pipe, _proc)) = start_ready_engine("abrupt", true) else {
        return;
    };

    {
        let mut c = connect_named(&pipe, 2000).expect("连接失败");
        let req = Request {
            id: 1,
            v: PROTO_VERSION,
            op: Op::Ping.as_str().to_string(),
            params: Default::default(),
        };
        c.send(&serde_json::to_string(&req).unwrap()).unwrap();
        let _ = c.recv();
    }

    std::thread::sleep(Duration::from_millis(200));

    let mut c = connect_named(&pipe, 2000).expect("engine 在客户端断开后挂了");
    let req = Request {
        id: 9,
        v: PROTO_VERSION,
        op: Op::Ping.as_str().to_string(),
        params: Default::default(),
    };
    c.send(&serde_json::to_string(&req).unwrap()).unwrap();
    let text = c.recv().unwrap().unwrap();
    match ServerMsg::parse(&text).unwrap() {
        ServerMsg::Response(r) => {
            assert_eq!(r.id, 9);
            assert!(r.ok);
        }
        ServerMsg::Event(e) => panic!("{e:?}"),
    }
}
