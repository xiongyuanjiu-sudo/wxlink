//! `wxlink engine stop`：通过控制管道礼貌请求匹配运行根/配置的 engine 退出并等待进程消失。

use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use wxlink_core::{wechat, WxError};
use wxlink_ipc::{pipe, Op};

const USAGE: &str = "用法: wxlink engine stop [--data-dir <目录> | --config <文件> | --use-runtime] [--expected-pid <PID>] [--timeout-secs <秒>] [--json]";

pub fn cmd_engine(args: &[String]) -> Result<(), WxError> {
    if args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "--help" | "-h" | "help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    let Some(sub) = args.first() else {
        return Err(WxError::Other(USAGE.into()));
    };
    if sub != "stop" {
        return Err(WxError::Other(format!(
            "未知 engine 子命令 {sub:?}\n{USAGE}"
        )));
    }

    let opts = parse_stop_args(&args[1..]).map_err(WxError::Other)?;
    let pipe_name = pipe::active_pipe_name();
    let mut params = opts.params.clone();
    params.insert(
        wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
        json!("cli"),
    );
    let result = pipe::call_once_named(
        &pipe_name,
        1,
        Op::Shutdown,
        params,
        1500,
        Some(Duration::from_secs(15)),
        None,
    );

    match result {
        Ok(data) => {
            let pid = data
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .or(opts.expected_pid)
                .ok_or_else(|| WxError::Other("shutdown 响应缺少有效 pid".into()))?;
            let deadline = Instant::now() + Duration::from_secs(opts.timeout_secs);
            while wechat::process_running(pid) {
                if Instant::now() >= deadline {
                    return Err(WxError::Other(format!(
                        "已向 engine（PID {pid}）发送优雅停止请求，但进程在 {} 秒内未退出；请检查是否有卡死的导出或查询任务",
                        opts.timeout_secs
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "stopped": true,
                        "pid": pid,
                        "reason": data.get("reason").cloned().unwrap_or(Value::Null),
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("engine 已优雅停止（PID {pid}）");
            }
            Ok(())
        }
        Err(e) => {
            let ei = e.into_error_info();
            if ei.code == "engine_unavailable" {
                if opts.json {
                    println!(
                        "{}",
                        json!({"ok": true, "stopped": false, "already_stopped": true})
                    );
                } else {
                    println!("engine 当前未在运行，无需停止。");
                }
                return Ok(());
            }
            if ei.code == "bad_params" && ei.message.contains("未知操作") {
                return Err(WxError::Other(
                    "当前运行的旧版 engine 不支持 shutdown 指令，请先手动结束旧进程后再升级".into(),
                ));
            }
            Err(WxError::Other(format!(
                "停止 engine 失败（{}）：{}",
                ei.code, ei.message
            )))
        }
    }
}

struct StopOptions {
    params: Map<String, Value>,
    expected_pid: Option<u32>,
    timeout_secs: u64,
    json: bool,
}

fn parse_stop_args(args: &[String]) -> Result<StopOptions, String> {
    let mut path_args = Vec::new();
    let mut timeout_secs = 15u64;
    let mut expected_pid: Option<u32> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (flag, inline) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("参数 {name} 缺少取值"))
        };
        match flag {
            "--timeout-secs" => {
                let v = take_value("--timeout-secs")?;
                timeout_secs = v
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=120).contains(n))
                    .ok_or_else(|| "--timeout-secs 应为 1~120 秒整数".to_string())?;
            }
            "--expected-pid" => {
                let v = take_value("--expected-pid")?;
                let pid = v
                    .parse::<u32>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| "--expected-pid 应为正整数 PID".to_string())?;
                expected_pid = Some(pid);
            }
            "--json" => json_out = true,
            "--data-dir" | "--config" => {
                let v = take_value(flag)?;
                path_args.push(flag.to_string());
                path_args.push(v);
            }
            "--use-runtime" | "--legacy-paths" => path_args.push(flag.to_string()),
            _ => return Err(format!("未知参数 {a:?}\n{USAGE}")),
        }
        i += 1;
    }

    let plan = wxlink_paths::plan_for_args(&path_args).map_err(|e| format!("路径参数错误：{e}"))?;
    let mut params = Map::new();
    if let Some(root) = &plan.runtime_root {
        let abs = std::path::absolute(root).map_err(|e| format!("解析运行根失败：{e}"))?;
        params.insert("expected_root".into(), json!(abs.to_string_lossy()));
    } else {
        let abs =
            std::path::absolute(&plan.config).map_err(|e| format!("解析配置路径失败：{e}"))?;
        params.insert("expected_config".into(), json!(abs.to_string_lossy()));
    }
    if let Some(pid) = expected_pid {
        params.insert("expected_pid".into(), json!(pid));
    }
    params.insert("reason".into(), json!("cli_engine_stop"));

    Ok(StopOptions {
        params,
        expected_pid,
        timeout_secs,
        json: json_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_params_select_runtime_root_without_touching_disk() {
        let dir = std::env::temp_dir().join("wxlink-cli-stop-pure-test-nonexistent");
        let _ = std::fs::remove_dir_all(&dir);
        let opts = parse_stop_args(&[
            "--data-dir".into(),
            dir.to_string_lossy().into_owned(),
            "--timeout-secs=20".into(),
            "--expected-pid".into(),
            "1234".into(),
        ])
        .unwrap();
        assert_eq!(opts.timeout_secs, 20);
        assert_eq!(opts.expected_pid, Some(1234));
        let expected_root = opts.params["expected_root"].as_str().unwrap();
        assert!(std::path::Path::new(expected_root)
            .ends_with(dir.file_name().unwrap().to_str().unwrap()));
        assert!(!dir.exists(), "纯参数解析不得创建数据目录");
    }

    #[test]
    fn stop_args_reject_bad_timeout_and_unknown_flags() {
        assert!(parse_stop_args(&["--timeout-secs".into(), "0".into()]).is_err());
        assert!(parse_stop_args(&["--timeout-secs".into(), "abc".into()]).is_err());
        assert!(parse_stop_args(&["--force-kill".into()]).is_err());
    }
}
