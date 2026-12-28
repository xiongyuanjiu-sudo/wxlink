//! IPC 真实 OS 资源测试：真实命名管道收发 + 真实子进程崩溃留痕。
//!
//! 内存 `Cursor` 测不了 `CreateNamedPipeW` / `ConnectNamedPipe` 参数与竞态；
//! 单元测试也测不了 panic hook 在真崩溃时是否执行、能否在 abort 前写盘。
//! 管道测试各自用唯一管道名防并行串线；崩溃测试的子进程只跑 `--exact crash_child_entry_point`，
//! 互不影响同进程内并行运行的其他用例。

#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use wxlink_ipc::pipe::{connect_named, probe_existing_named, Connection, PipeServer};
use wxlink_ipc::{Op, Request, Response, ServerMsg};

fn unique_name(tag: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    format!(
        r"\\.\pipe\wxlink-test-{tag}-{}-{n}-{stamp}",
        std::process::id()
    )
}

fn serve_once<T, F>(name: &str, handle: F) -> mpsc::Receiver<Result<T, String>>
where
    T: Send + 'static,
    F: FnOnce(Connection) -> Result<T, String> + Send + 'static,
{
    let srv_name = name.to_owned();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| {
            let srv = PipeServer::bind_named(&srv_name).map_err(|e| format!("bind: {e}"))?;
            let conn = srv.accept().map_err(|e| format!("accept: {e}"))?;
            handle(conn)
        })();
        let _ = tx.send(result);
    });
    // bind_named 只记名字，OS 实例在 accept 线程里才创建；connect_named 对 code 2 立即失败，
    // 先等实例建好再让调用方 connect（probe_existing_named 只探测不连接，不消耗 accept）。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !probe_existing_named(name) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    rx
}

fn finish_server(rx: mpsc::Receiver<Result<(), String>>, timeout: Duration) {
    match rx.recv_timeout(timeout) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("服务端出错: {e}"),
        Err(e) => panic!("服务端超时未结束: {e}"),
    }
}

fn self_exe() -> PathBuf {
    std::env::current_exe().expect("拿不到自身路径")
}

fn clean_old_reports() {
    let dir = wxlink_ipc::crash::crash_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with("wxlink-crash-itest-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn find_report() -> Option<(PathBuf, String)> {
    let dir = wxlink_ipc::crash::crash_dir();
    let rd = std::fs::read_dir(&dir).ok()?;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with("wxlink-crash-itest-") && n.ends_with(".txt") {
            if let Ok(text) = std::fs::read_to_string(e.path()) {
                return Some((e.path(), text));
            }
        }
    }
    None
}

fn run_crash_child() -> Output {
    Command::new(self_exe())
        .env("WXLINK_CRASH_CHILD", "1")
        .args([
            "--ignored",
            "--exact",
            "crash_child_entry_point",
            "--test-threads=1",
        ])
        .output()
        .expect("起不来子进程")
}

#[test]
fn pipe_roundtrip_across_threads() {
    let name = unique_name("roundtrip");
    let rx = serve_once(&name, |mut conn| -> Result<(), String> {
        let text = conn
            .recv()
            .map_err(|e| format!("recv: {e}"))?
            .ok_or("客户端未发数据就断开")?;
        conn.send(&format!("echo:{text}"))
            .map_err(|e| format!("send: {e}"))?;
        Ok(())
    });

    let mut conn = connect_named(&name, 3000).expect("应当能连上");
    conn.send("你好，engine").expect("发送失败");
    let reply = conn.recv().expect("接收失败").expect("不该是 EOF");
    assert_eq!(reply, "echo:你好，engine");
    finish_server(rx, Duration::from_secs(5));
}

#[test]
fn pipe_carries_real_protocol_messages() {
    let name = unique_name("proto");
    let rx = serve_once(&name, |mut conn| -> Result<(), String> {
        let text = conn
            .recv()
            .map_err(|e| format!("recv: {e}"))?
            .ok_or("EOF")?;
        let req: Request = serde_json::from_str(&text).map_err(|e| format!("解析请求失败: {e}"))?;
        if req.id != 42 {
            return Err(format!("id 不对: {}", req.id));
        }
        if req.op != "read" {
            return Err(format!("op 不对: {}", req.op));
        }
        if Op::parse(&req.op) != Some(Op::Read) {
            return Err("Op::parse 不认 read".into());
        }
        let target = req
            .params
            .get("target")
            .and_then(|v| v.as_str())
            .ok_or("缺 target")?;
        let resp = Response::ok(req.id, serde_json::json!({ "target": target, "count": 2 }));
        conn.send(&serde_json::to_string(&resp).map_err(|e| e.to_string())?)
            .map_err(|e| format!("send: {e}"))?;
        Ok(())
    });

    let mut conn = connect_named(&name, 3000).expect("连接失败");
    let req = serde_json::json!({
        "id": 42,
        "v": wxlink_ipc::PROTO_VERSION,
        "op": "read",
        "target": "小满",
        "limit": 30
    });
    conn.send(&req.to_string()).expect("发送失败");

    let text = conn.recv().expect("接收失败").expect("不该是 EOF");
    match ServerMsg::parse(&text).expect("响应解析失败") {
        ServerMsg::Response(r) => {
            assert_eq!(r.id, 42);
            assert!(r.ok, "应当成功");
            let d = r.data.expect("应当有 data");
            assert_eq!(d["target"], "小满");
            assert_eq!(d["count"], 2);
        }
        ServerMsg::Event(e) => panic!("期望响应，收到事件: {e:?}"),
    }
    finish_server(rx, Duration::from_secs(5));
}

#[test]
fn connect_to_missing_pipe_reports_not_running() {
    let name = unique_name("nobody-home");
    let start = std::time::Instant::now();
    let err = connect_named(&name, 150)
        .map(|_| ())
        .expect_err("不存在的管道不该连上");
    match &err {
        wxlink_ipc::pipe::PipeError::NotRunning { name: reported } => {
            // 错误里必须是被实际尝试的那个名字，不是全局默认名。
            assert_eq!(reported, &name, "错误信息里的管道名不对");
        }
        other => panic!("不存在的管道必须立即报 NotRunning，实际: {other}"),
    }
    assert!(
        err.to_string().contains(&name),
        "Display 错误消息也必须包含实际测试管道名 {name}: {err}"
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "code 2 必须快速失败，不应睡到 wait_ms 满，实际耗时 {elapsed:?}"
    );
}

#[test]
fn server_sends_correlation_id_back() {
    let name = unique_name("corr");
    let rx = serve_once(&name, |mut conn| -> Result<(), String> {
        let text = conn
            .recv()
            .map_err(|e| format!("recv: {e}"))?
            .ok_or("EOF")?;
        let req: Request = serde_json::from_str(&text).map_err(|e| format!("解析失败: {e}"))?;
        let resp = Response::ok(req.id, serde_json::json!({"pong": true}));
        conn.send(&serde_json::to_string(&resp).map_err(|e| e.to_string())?)
            .map_err(|e| format!("send: {e}"))?;
        Ok(())
    });

    let mut conn = connect_named(&name, 3000).expect("连接失败");
    let req = Request {
        id: 987,
        v: wxlink_ipc::PROTO_VERSION,
        op: "ping".into(),
        params: Default::default(),
    };
    conn.send(&serde_json::to_string(&req).unwrap()).unwrap();
    let text = conn.recv().unwrap().unwrap();
    match ServerMsg::parse(&text).unwrap() {
        ServerMsg::Response(r) => assert_eq!(r.id, 987),
        ServerMsg::Event(e) => panic!("期望响应，收到: {e:?}"),
    }
    finish_server(rx, Duration::from_secs(5));
}

#[test]
fn large_payload_crosses_buffers() {
    // 64KB 管道缓冲，发 1.2MB 数据要跨很多次读写，验证帧编码不截断。
    let name = unique_name("large");
    let rx = serve_once(&name, |mut conn| -> Result<(), String> {
        let text = conn
            .recv()
            .map_err(|e| format!("recv: {e}"))?
            .ok_or("EOF")?;
        conn.send(&format!("{}", text.len()))
            .map_err(|e| format!("send: {e}"))?;
        Ok(())
    });

    let mut conn = connect_named(&name, 3000).expect("连接失败");
    let big = "中".repeat(400_000);
    let payload = serde_json::json!({ "data": big }).to_string();
    let expect_len = payload.len();
    conn.send(&payload).expect("发送大载荷失败");

    let reply = conn.recv().unwrap().unwrap();
    assert_eq!(
        reply.parse::<usize>().unwrap(),
        expect_len,
        "服务端收到的长度必须和发的一致（不能被截断）"
    );
    finish_server(rx, Duration::from_secs(10));
}

#[test]
fn panic_hook_writes_a_full_report() {
    clean_old_reports();
    let out = run_crash_child();

    assert!(
        !out.status.success(),
        "子进程应当因 panic 而失败，实际退出码 {:?}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.windows(11).any(|w| w == b"CHILD_READY"),
        "子进程没走到 panic 之前那行 —— 环境变量或参数解析有问题。\nstdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let (path, text) = find_report().unwrap_or_else(|| {
        panic!(
            "没找到崩溃报告（{}）。说明 panic hook 没有执行 —— 这正是本次要验证的事。\n子进程 stderr:\n{}",
            wxlink_ipc::crash::crash_dir().display(),
            String::from_utf8_lossy(&out.stderr)
        )
    });

    println!("崩溃报告: {}", path.display());
    assert!(text.contains("itest"), "要能看出是哪个程序:\n{text}");
    assert!(text.contains("崩溃现场"), "要有标题:\n{text}");
    assert!(text.contains("pid:"), "要带 pid:\n{text}");
    assert!(text.contains("运行:"), "要带运行了多久:\n{text}");
    assert!(
        text.contains("这是一次故意的崩溃"),
        "必须带上 panic 消息 —— 那通常就是根因:\n{text}"
    );
    assert!(
        text.contains("位置:") && text.contains(".rs:"),
        "必须带上出错位置（文件:行号）:\n{text}"
    );
    assert!(text.contains("调用栈:"), "要有调用栈段:\n{text}");
    assert!(
        text.len() > 200,
        "报告只有 {} 字节，多半是调用栈没抓到:\n{text}",
        text.len()
    );
}

#[test]
fn abort_profile_exits_with_fastfail_code() {
    if !cfg!(panic = "abort") {
        println!("跳过：当前是 panic=unwind 的 test profile，退出码不会是 0xC0000409");
        return;
    }

    clean_old_reports();
    let out = run_crash_child();
    assert_eq!(
        out.status.code(),
        Some(-1073740791),
        "panic=abort 必须是 __fastfail 的 0xC0000409，和事件日志里看到的一致"
    );
    assert!(
        find_report().is_some(),
        "abort 之前 hook 必须先写盘 —— 这正是本方案成立的依据"
    );
}

#[test]
#[ignore = "由 panic_hook_writes_a_full_report 以子进程方式调用"]
fn crash_child_entry_point() {
    if std::env::var("WXLINK_CRASH_CHILD").is_err() {
        return;
    }
    wxlink_ipc::crash::install_panic_hook("itest");
    println!("CHILD_READY");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    panic!("这是一次故意的崩溃，用来验证崩溃报告写得出来");
}
