//! wxlink-ipc —— 桌面端与常驻服务之间的本地控制通道。
//!
//! # 这个 crate 在整个项目里的位置
//!
//! ```text
//! ┌──────────┐   ┌──────────┐   ┌──────────┐
//! │ wxlink-  │   │ wxlink   │   │  AI 客户端 │
//! │ gui      │   │ -cli     │   │          │
//! └────┬─────┘   └────┬─────┘   └────┬─────┘
//!      │              │              │
//!      │  这个 crate  │              │ stdio
//!      └──────┬───────┘              │
//!             ▼                      ▼
//!      ┌──────────────┐      ┌──────────────┐
//!      │wxlink-engine │      │  MCP 层      │
//!      │ (唯一注入方)  │◄─────┘              │
//!      └──────────────┘
//! ```
//!
//! # 为什么 IPC 层要独立成一个 crate
//!
//! 如果没有它，GUI 想连 engine 就必须依赖 `wxlink-engine`，
//! 而 engine 依赖 `wxlink-core`（连带 windows、rusqlite、aes……）。
//! 结果是编 GUI 要先把整条链编一遍。
//!
//! 独立后协议层**零业务依赖**：只有 serde + serde_json，
//! Windows 相关部分用 windows crate 但只在 cfg(windows) 下。
//!
//! # 分层
//!
//! - [`proto`] 协议类型（请求、响应、事件）
//! - [`dto`] 业务数据 DTO（`Response.data` / `Event.data` 的强类型映射）
//! - [`frame`] 帧编码（4 字节长度前缀 + JSON）
//! - [`pipe`]  Windows 命名管道传输
//! - [`crash`] 崩溃现场留存（panic hook）
//!
//! 三层可以单独测：proto 和 frame 是纯逻辑，pipe 才碰系统 API。

// 保留宿主调用路径，离线 CLI 无需为崩溃报告引入管道实现。
pub use wxlink_common::crash;
pub use wxlink_common::reflective_abi;
pub mod dto;
pub mod frame;
pub mod proto;

#[cfg(windows)]
pub mod pipe;

pub use crash::{civil_from_days, local_offset_secs};
pub use frame::{FrameError, MAX_FRAME};
pub use proto::{
    event, ErrorInfo, Event, Op, Request, Response, ServerMsg, DEFAULT_CONTEXT_RECENT,
    DEFAULT_CONTEXT_TOKENS, DEFAULT_LLM_MAX_TOKENS, DEFAULT_LLM_MODEL, DEFAULT_LLM_TEMPERATURE,
    DEFAULT_LLM_TIMEOUT_SECS, EVENT_ID, PROTO_VERSION,
};

/// 将 UTF-8 字符串编码为以 NUL 结尾的 UTF-16（供 Win32 PCWSTR API 共用）。
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把 `Response` 或 `Event` 序列化成要发的字符串。
///
/// # 为什么不直接 serde_json::to_string
///
/// 能直接序列化。这个函数存在的理由是**统一入口** ——
/// 将来如果要加压缩或加密，只改这里一处。
pub fn encode_server_msg(msg: &ServerMsg) -> Result<String, serde_json::Error> {
    match msg {
        ServerMsg::Response(r) => serde_json::to_string(r),
        ServerMsg::Event(e) => serde_json::to_string(e),
    }
}

/// 尝试拉起 engine 进程（如果它没在跑）。
///
/// # 为什么放在 ipc 层
///
/// GUI 需要一个「确保 engine 在跑」的动作，而这个动作的本质是
/// 「探测管道 + 找不到就 spawn 进程 + 等管道出现」。
/// 三段都和 IPC 强相关，放在调用方会让每个客户端各写一遍。
///
/// # 返回什么
///
/// - `Ok(true)`  —— 本来就在跑、已成功拉起并连上，或正处于安装器升级拉起暂停期（调用方继续连接重试即可）
/// - `Ok(false)` —— 没找到 engine 可执行文件（返回 false 而不是 Err：
///   调用方可能只想显示「请手动启动」而不是报错）
/// - `Err(_)`    —— 找到了但拉不起来 / 拉起来但连不上
///
/// # 为什么等管道而不是等进程
///
/// 进程起来了不代表能服务（还要 bind 管道、初始化）。
/// 等管道出现才是「真的可用了」。
#[cfg(windows)]
pub fn ensure_engine() -> Result<bool, String> {
    ensure_engine_with(&Selection::Legacy)
}

pub use wxlink_paths::Selection;

#[cfg(windows)]
fn engine_command(path: &std::path::Path, selection: &Selection) -> std::process::Command {
    let mut command = std::process::Command::new(path);
    match selection {
        Selection::Legacy => (),
        Selection::Config(file) => {
            command.arg("--config").arg(file);
        }
        Selection::Runtime { root, .. } => {
            command.arg("--data-dir").arg(root);
        }
    }
    command
}

#[cfg(windows)]
pub fn ensure_engine_with(selection: &Selection) -> Result<bool, String> {
    const WAIT_MS: u32 = 8000;

    if pipe::probe_existing() {
        return Ok(true);
    }
    // 安装器替换文件期间抑制 GUI 自动重拉旧 engine；安装器直接启动新 engine 后撤销标记。
    if launch_pause_active() {
        return Ok(true);
    }

    // 在几个可能的位置找 engine
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("wxlink-engine.exe"));
            // 开发形态：GUI 在 target/debug，engine 也在同一个目录
            candidates.push(dir.join("wxlink-engine"));
        }
    }

    let Some(path) = candidates.iter().find(|p| p.is_file()) else {
        return Ok(false);
    };

    // ★ CREATE_NO_WINDOW：GUI 是 windows_subsystem="windows"（无控制台），
    // 它派生 engine 时若不加这个标志，engine 会因为父进程没有控制台
    // 而**新建一个控制台窗口** —— 用户会看到一个莫名其妙的黑框。
    //
    // 更麻烦的是失败路径：引擎启动失败时那个控制台会挂着，
    // 和 inject.exe 那次事故一个道理（见 wechat.rs 里 inject 的注释）。
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    engine_command(path, selection)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // 脱离父进程：GUI 关掉时 engine 应当继续跑。
        // Windows 上 std 没有 setsid，但 CREATE_NEW_PROCESS_GROUP 能避免
        // 控制台 Ctrl+C 误伤（当前没开控制台，影响有限，留着注释备查）。
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 engine 失败（{}）: {e}", path.display()))?;

    // 等管道出现
    let start = std::time::Instant::now();
    while start.elapsed().as_millis() < WAIT_MS as u128 {
        if pipe::probe_existing() {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    Err(format!(
        "engine 已启动但 {WAIT_MS}ms 内没建起管道。可能是启动失败，请查看它的输出。"
    ))
}

#[cfg(all(test, windows))]
#[test]
fn engine_arguments_preserve_selected_path_without_launching() {
    let exe = std::path::Path::new("fixture.exe");
    for flag in ["--config", "--data-dir"] {
        let selection =
            Selection::parse(&[flag.into(), "我的 目录".into(), "--use-runtime".into()]).unwrap();
        let command = engine_command(exe, &selection);
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], flag);
        assert_eq!(Selection::parse(&args).unwrap(), selection);
    }
    assert_eq!(engine_command(exe, &Selection::Legacy).get_args().len(), 0);
}

/// 安装器升级期间的 engine 拉起暂停标记守卫。Drop 仅删除 token 属于自己的标记，绝不误删后续守卫的文件。
#[cfg(windows)]
pub struct LaunchPauseGuard {
    path: std::path::PathBuf,
    token: String,
}

#[cfg(windows)]
impl Drop for LaunchPauseGuard {
    fn drop(&mut self) {
        remove_pause_if_token(&self.path, &self.token);
    }
}

#[cfg(windows)]
fn pause_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(windows)]
fn default_pause_path() -> std::path::PathBuf {
    std::env::temp_dir().join("wxlink-engine-launch-pause.json")
}

#[cfg(windows)]
fn launch_pause_active_at(path: &std::path::Path, pipe: &str, now_unix: u64) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        // 标记损坏宁可恢复拉起也不永久挡住后台服务。
        return false;
    };
    v.get("pipe").and_then(|x| x.as_str()) == Some(pipe)
        && v.get("expires_unix")
            .and_then(|x| x.as_u64())
            .is_some_and(|exp| exp > now_unix)
}

#[cfg(windows)]
fn remove_pause_if_token(path: &std::path::Path, token: &str) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if v.get("token").and_then(|x| x.as_str()) == Some(token) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(windows)]
pub fn launch_pause_active() -> bool {
    launch_pause_active_at(
        &default_pause_path(),
        &pipe::active_pipe_name(),
        pause_now_secs(),
    )
}

/// 创建升级拉起暂停标记（最长 600 秒）。已有未过期标记时拒绝覆盖，避免两个安装器互相踩状态。
#[cfg(windows)]
pub fn launch_pause(ttl: std::time::Duration) -> Result<LaunchPauseGuard, String> {
    let path = default_pause_path();
    let pipe_name = pipe::active_pipe_name();
    let now = pause_now_secs();
    if launch_pause_active_at(&path, &pipe_name, now) {
        return Err("已有另一个 engine 升级/拉起暂停操作正在进行，请稍后重试".into());
    }
    let token = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let body = serde_json::json!({
        "pid": std::process::id(),
        "pipe": pipe_name,
        "token": token,
        "expires_unix": now.saturating_add(ttl.as_secs().clamp(10, 600)),
    });
    let text =
        serde_json::to_string_pretty(&body).map_err(|e| format!("序列化暂停标记失败：{e}"))?;
    std::fs::write(&path, text).map_err(|e| format!("写入升级拉起暂停标记失败：{e}"))?;
    let _ = wxlink_common::win_acl::restrict_private_dacl(&path);
    Ok(LaunchPauseGuard { path, token })
}

#[cfg(all(test, windows))]
mod launch_pause_tests {
    use super::*;

    #[test]
    fn pause_respects_pipe_expiry_corrupt_json_and_token_ownership() {
        let dir = std::env::temp_dir().join(format!("wxlink-pause-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pause.json");
        let write = |pipe: &str, token: &str, exp: u64| {
            std::fs::write(
                &path,
                serde_json::json!({"pipe": pipe, "token": token, "expires_unix": exp}).to_string(),
            )
            .unwrap();
        };

        write("pipe-a", "tok-old", 1_000);
        assert!(launch_pause_active_at(&path, "pipe-a", 900));
        assert!(!launch_pause_active_at(&path, "pipe-b", 900));
        assert!(!launch_pause_active_at(&path, "pipe-a", 1_000));

        write("pipe-a", "tok-new", 2_000);
        remove_pause_if_token(&path, "tok-old");
        assert!(path.exists(), "旧 token 不得删除新守卫的暂停标记");
        remove_pause_if_token(&path, "tok-new");
        assert!(!path.exists());

        std::fs::write(&path, "{bad").unwrap();
        assert!(
            !launch_pause_active_at(&path, "pipe-a", 10),
            "损坏标记必须 fail-open"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
