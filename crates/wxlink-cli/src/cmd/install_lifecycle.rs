//! `install --force` 的后台 engine 优雅停起守卫：只停目标程序目录内的 engine，异常退出自动恢复。

use std::path::Path;

#[cfg(not(test))]
use std::process::{Command, Stdio};
#[cfg(not(test))]
use std::time::{Duration, Instant};

#[cfg(not(test))]
use serde_json::json;
#[cfg(not(test))]
use wxlink_core::wechat;
#[cfg(not(test))]
use wxlink_ipc::{pipe, Op};

#[cfg(not(test))]
use super::install::path_key;

pub trait EngineLifecycle {
    fn stop_running(
        &self,
        program_dir: &Path,
        data_root: &Path,
    ) -> Result<Option<InstallEngineGuard>, String>;
}

impl<F> EngineLifecycle for F
where
    F: Fn(&Path, &Path) -> Result<Option<InstallEngineGuard>, String>,
{
    fn stop_running(
        &self,
        program_dir: &Path,
        data_root: &Path,
    ) -> Result<Option<InstallEngineGuard>, String> {
        self(program_dir, data_root)
    }
}

/// 持有拉起暂停标记直到重启完成；若安装中途失败提前返回，Drop 自动按已回滚目录恢复 engine。
pub struct InstallEngineGuard {
    restart_fn: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
    pause: Option<wxlink_ipc::LaunchPauseGuard>,
}

impl InstallEngineGuard {
    pub fn restart(mut self) -> Result<(), String> {
        let result = self.run_restart();
        // 无论重启成功与否都撤掉暂停标记：失败后 GUI/客户端也应恢复自动拉起尝试。
        self.pause = self.pause.take();
        result
    }

    #[cfg(test)]
    pub fn for_test(f: impl FnOnce() -> Result<(), String> + Send + 'static) -> Self {
        Self {
            restart_fn: Some(Box::new(f)),
            pause: None,
        }
    }

    fn run_restart(&mut self) -> Result<(), String> {
        match self.restart_fn.take() {
            Some(f) => f(),
            None => Ok(()),
        }
    }
}

impl Drop for InstallEngineGuard {
    fn drop(&mut self) {
        if self.restart_fn.is_some() {
            if let Err(e) = self.run_restart() {
                tracing::warn!("安装中止后恢复后台 engine 失败：{e}");
            }
        }
    }
}

#[cfg(not(test))]
pub(crate) fn real_stop_running(
    program_dir: &Path,
    data_root: &Path,
) -> Result<Option<InstallEngineGuard>, String> {
    let target_exe = program_dir.join("wxlink-engine.exe");
    let target_key = path_key(&target_exe);
    let running: Vec<u32> = wechat::process_pids_with_image("wxlink-engine.exe")
        .into_iter()
        .filter(|(_, image)| path_key(image) == target_key)
        .map(|(pid, _)| pid)
        .collect();
    if running.is_empty() {
        return Ok(None);
    }

    // 先放拉起暂停标记，阻止 GUI 在旧管道断开瞬间把旧 exe 重新拉起来。
    let pause = wxlink_ipc::launch_pause(Duration::from_secs(180))?;
    let pipe_name = pipe::active_pipe_name();
    for pid in &running {
        let mut params = match serde_json::to_value(json!({
            "expected_pid": pid,
            "reason": "install_upgrade",
        })) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        params.insert(
            wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
            serde_json::json!("cli"),
        );
        match pipe::call_once_named(
            &pipe_name,
            1,
            Op::Shutdown,
            params,
            1500,
            Some(Duration::from_secs(15)),
            None,
        ) {
            Ok(v) if v.get("stopping").and_then(|b| b.as_bool()) == Some(true) => {}
            Ok(_) => {
                return Err(format!(
                    "engine（PID {pid}）未确认优雅停止，安装已中止（未执行强杀）"
                ));
            }
            Err(e) => {
                if !wechat::process_running(*pid) {
                    continue;
                }
                let ei = e.into_error_info();
                if ei.code == "bad_params" && ei.message.contains("未知操作") {
                    return Err(format!(
                        "运行中的旧版 engine（PID {pid}）尚不支持优雅停止指令，请先通过原终端 Ctrl+C 或任务管理器正常退出后重试（本次安装未改动正式文件、未强杀进程）"
                    ));
                }
                return Err(format!(
                    "停止本安装目录的 engine（PID {pid}）失败（{}）：{}。安装已中止且未强杀进程",
                    ei.code, ei.message
                ));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        while wechat::process_running(*pid) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "engine（PID {pid}）收到停止请求后 20 秒内未退出，安装已中止且未强杀进程"
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    let dir = program_dir.to_path_buf();
    let data = data_root.to_path_buf();
    Ok(Some(InstallEngineGuard {
        restart_fn: Some(Box::new(move || spawn_installed_engine(&dir, &data))),
        pause: Some(pause),
    }))
}

#[cfg(not(test))]
fn spawn_installed_engine(program_dir: &Path, data_root: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    let exe = program_dir.join("wxlink-engine.exe");
    if !exe.is_file() {
        return Err(format!("找不到回滚/安装后的 engine：{}", exe.display()));
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(&exe)
        .arg("--data-dir")
        .arg(data_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("拉起 {} 失败：{e}", exe.display()))?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if pipe::probe_existing() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("新 engine 已启动但 15 秒内未在控制管道就绪".into());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn guard_restarts_once_on_explicit_restart_and_once_on_drop_fallback() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = calls.clone();
        let g = InstallEngineGuard {
            restart_fn: Some(Box::new(move || {
                c1.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            pause: None,
        };
        g.restart().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let c2 = calls.clone();
        {
            let _g = InstallEngineGuard {
                restart_fn: Some(Box::new(move || {
                    c2.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })),
                pause: None,
            };
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "提前离开作用域必须兜底恢复一次"
        );
    }
}
