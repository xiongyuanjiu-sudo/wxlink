//! `wxlink export-chat` —— 多格式、可筛选、带媒体解密与离线 .db 重导出的聊天导出命令。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use wxlink_core::export::{
    export_from_sqlite, export_with_service, parse_time_spec, ExportFormat, ExportJobReport,
    ExportOptions,
};
use wxlink_core::service::{Config, Service};
use wxlink_core::WxError;
use wxlink_ipc::Op;

const EXPORT_POLL_INTERVAL: Duration = Duration::from_millis(300);
// 大导出（多会话 + 媒体解密）可能耗时很久，给足 30 分钟墙钟上限，同时防止卡死任务无限轮询。
const EXPORT_POLL_TIMEOUT: Duration = Duration::from_secs(1800);

#[derive(Debug)]
enum ExportPollDecision {
    Continue,
    DoneOk(ExportJobReport),
    DoneCanceled(ExportJobReport),
    Failed(String),
}

fn start_job_id(start: &Value) -> Result<u64, String> {
    match start
        .get("job_id")
        .and_then(Value::as_u64)
        .filter(|id| *id != 0)
    {
        Some(id) => Ok(id),
        None => {
            let actual = start
                .get("job_id")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "缺失".to_string());
            Err(format!(
                "ExportStart 返回缺少有效非零 job_id（实际 {actual}），拒绝盲等导出状态"
            ))
        }
    }
}

/// 裁决单次导出状态：job_id 不一致、空报告结束、锁中毒 fallback（只有 running:false）都不得报成功。
/// 注：engine 的 ExportJobState::to_json 正常快照恒带 job_id；锁中毒 fallback 不带 job_id，
/// 但那种 fallback 也必然没有 last_report，会落到空报告失败分支。
fn decide_export_poll(st: &Value, job_id: u64) -> ExportPollDecision {
    if let Some(id_v) = st.get("job_id").filter(|v| !v.is_null()) {
        if id_v.as_u64() != Some(job_id) {
            return ExportPollDecision::Failed(format!(
                "导出状态 job_id 与本次任务不一致（期望 {job_id}，实际 {id_v}），拒绝误读其它任务结果"
            ));
        }
    }
    match st.get("running").and_then(Value::as_bool) {
        Some(true) => ExportPollDecision::Continue,
        Some(false) => {
            if let Some(err_v) = st.get("last_error").filter(|v| !v.is_null()) {
                let msg = err_v
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| err_v.to_string());
                return ExportPollDecision::Failed(msg);
            }
            match st.get("last_report").filter(|v| !v.is_null()) {
                Some(rep_v) => match serde_json::from_value::<ExportJobReport>(rep_v.clone()) {
                    Ok(rep) if rep.canceled => ExportPollDecision::DoneCanceled(rep),
                    Ok(rep) => ExportPollDecision::DoneOk(rep),
                    Err(e) => ExportPollDecision::Failed(format!(
                        "导出状态 last_report 解析失败（job_id={job_id}）：{e}"
                    )),
                },
                None => ExportPollDecision::Failed(format!(
                    "导出已结束但既无 last_report 也无 last_error（job_id={job_id}，可能状态读取异常），拒绝按空报告成功处理"
                )),
            }
        }
        None => ExportPollDecision::Failed(format!(
            "导出状态响应缺少 running 字段（job_id={job_id}）：{st}"
        )),
    }
}

pub fn cmd_export_chat(args: &[String]) -> Result<(), WxError> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    let mut format = ExportFormat::Html;
    let mut format_str = String::from("html");
    let mut targets: Vec<String> = Vec::new();
    let mut out_path: Option<PathBuf> = None;
    let mut after_raw: Option<String> = None;
    let mut before_raw: Option<String> = None;
    let mut senders: Vec<String> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    let mut include_media = false;
    let mut incremental = false;
    let mut overwrite = false;
    let mut img_key: Option<String> = None;
    let mut xwechat_dir: Option<PathBuf> = None;
    let mut from_db: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |idx: usize, flag: &str| -> Result<String, WxError> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| WxError::Other(format!("{flag} 需要参数")))
        };
        match a {
            "--format" | "--fmt" | "-f" => {
                format_str = next(i, a)?;
                format = ExportFormat::parse(&format_str)?;
                i += 2;
            }
            "--targets" => {
                for t in next(i, a)?.split(',') {
                    let s = t.trim();
                    if !s.is_empty() {
                        targets.push(s.to_string());
                    }
                }
                i += 2;
            }
            "--target" | "-t" => {
                let s = next(i, a)?;
                if !s.trim().is_empty() {
                    targets.push(s.trim().to_string());
                }
                i += 2;
            }
            "--out" | "-o" => {
                out_path = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--after" => {
                after_raw = Some(next(i, a)?);
                i += 2;
            }
            "--before" => {
                before_raw = Some(next(i, a)?);
                i += 2;
            }
            "--sender" | "--senders" => {
                for s in next(i, a)?.split(',') {
                    if !s.trim().is_empty() {
                        senders.push(s.trim().to_string());
                    }
                }
                i += 2;
            }
            "--kind" | "--kinds" => {
                for k in next(i, a)?.split(',') {
                    if !k.trim().is_empty() {
                        kinds.push(k.trim().to_string());
                    }
                }
                i += 2;
            }
            "--media" => {
                include_media = true;
                i += 1;
            }
            "--incremental" | "--inc" => {
                incremental = true;
                i += 1;
            }
            "--overwrite" => {
                overwrite = true;
                i += 1;
            }
            "--img-key" => {
                img_key = Some(next(i, a)?);
                i += 2;
            }
            "--xwechat-dir" => {
                xwechat_dir = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--from-db" => {
                from_db = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            other if !other.starts_with('-') => {
                if targets.is_empty() && from_db.is_none() {
                    targets.push(other.to_string());
                } else if out_path.is_none() {
                    out_path = Some(PathBuf::from(other));
                } else {
                    return Err(WxError::Other(format!("多余的位置参数: {other}")));
                }
                i += 1;
            }
            other => return Err(WxError::Other(format!("未知参数: {other}"))),
        }
    }

    let out = out_path
        .ok_or_else(|| WxError::Other("请用 --out <路径> 指定导出文件或目录（批量模式）".into()))?;
    let abs_out = if out.is_absolute() {
        out
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(out)
    };
    let after_time = after_raw.as_deref().map(parse_time_spec).transpose()?;
    let before_time = before_raw.as_deref().map(parse_time_spec).transpose()?;

    let opts = ExportOptions {
        format,
        targets: targets.clone(),
        out_path: abs_out.clone(),
        after_time,
        before_time,
        senders: senders.clone(),
        kinds: kinds.clone(),
        include_media,
        incremental,
        overwrite,
        xwechat_dir: xwechat_dir.clone(),
        img_key: img_key.clone(),
        from_db: from_db.clone(),
    };

    // 1. 纯离线模式：直接本地读 .db 解码并渲染，无需微信或 engine
    if opts.from_db.is_some() {
        let rep = export_from_sqlite(&opts, None, |p| {
            eprintln!("[{}] {} — {}", p.stage, p.target, p.message);
        })?;
        print_report(&rep);
        return Ok(());
    }

    if opts.targets.is_empty() {
        return Err(WxError::Other(
            "请指定 --target <会话>、--targets a,b 或 --from-db <库路径>".into(),
        ));
    }

    // 2. 如果 wxlink-engine 正在运行，经由管道走后台异步任务并轮询进度
    if wxlink_ipc::pipe::probe_existing() {
        let mut params = Map::new();
        params.insert("targets".into(), json!(opts.targets));
        params.insert("out_path".into(), json!(abs_out.display().to_string()));
        params.insert("format".into(), json!(format_str));
        params.insert("include_media".into(), json!(include_media));
        params.insert("incremental".into(), json!(incremental));
        params.insert("overwrite".into(), json!(overwrite));
        if let Some(a) = after_time {
            params.insert("after_time".into(), json!(a));
        }
        if let Some(b) = before_time {
            params.insert("before_time".into(), json!(b));
        }
        if !senders.is_empty() {
            params.insert("senders".into(), json!(senders));
        }
        if !kinds.is_empty() {
            params.insert("kinds".into(), json!(kinds));
        }
        if let Some(k) = img_key {
            params.insert("img_key".into(), json!(k));
        }
        if let Some(d) = xwechat_dir {
            params.insert("xwechat_dir".into(), json!(d.display().to_string()));
        }

        let start = crate::engine_call(Op::ExportStart, Value::Object(params))?;
        let job_id = start_job_id(&start).map_err(WxError::Other)?;
        eprintln!("已提交到 wxlink-engine 后台导出任务 (job_id={job_id})");
        let poll_begin = Instant::now();
        let mut last_msg = String::new();
        loop {
            if poll_begin.elapsed() >= EXPORT_POLL_TIMEOUT {
                // 超时退出前尽力通知 engine 取消，避免后台任务无人接管继续写盘。
                let _ = crate::engine_call(Op::ExportCancel, json!({}));
                return Err(WxError::Other(format!(
                    "导出任务超时（超过 {} 分钟未完成，job_id={job_id}），已请求取消后台导出",
                    EXPORT_POLL_TIMEOUT.as_secs() / 60
                )));
            }
            std::thread::sleep(EXPORT_POLL_INTERVAL);
            let st = crate::engine_call(Op::ExportStatus, json!({}))?;
            let msg = st.get("message").and_then(|v| v.as_str()).unwrap_or("");
            if msg != last_msg && !msg.is_empty() {
                eprintln!("  [{}/{}] {msg}", st["target_index"], st["target_total"]);
                last_msg = msg.to_string();
            }
            match decide_export_poll(&st, job_id) {
                ExportPollDecision::Continue => {}
                ExportPollDecision::DoneOk(rep) => {
                    print_report(&rep);
                    return Ok(());
                }
                ExportPollDecision::DoneCanceled(rep) => {
                    print_report(&rep);
                    return Err(WxError::Other(format!("导出任务已取消（job_id={job_id}）")));
                }
                ExportPollDecision::Failed(msg) => return Err(WxError::Other(msg)),
            }
        }
    }

    // 3. 无 engine 时直连 Service 运行
    let svc = Service::new(Config::default());
    let rep = export_with_service(&svc, &opts, None, |p| {
        eprintln!(
            "[{}/{} {}] {} — {}",
            p.target_index, p.target_total, p.stage, p.target, p.message
        );
    })?;
    print_report(&rep);
    Ok(())
}

fn print_report(rep: &ExportJobReport) {
    println!(
        "导出完成: {} 个会话, 总消息 {} 条, 耗时 {:.2}s{}",
        rep.targets.len(),
        rep.total_rows,
        rep.seconds,
        if rep.canceled { " (已取消)" } else { "" }
    );
    for t in &rep.targets {
        println!(
            "  • {} ({}) [{}] -> {} ({} 条, 新增 {}, 媒体成功 {}, V2缺密钥 {}, 缺失 {})",
            t.display_name,
            t.wxid,
            t.format,
            t.out_path,
            t.rows,
            t.new_rows,
            t.media_ok,
            t.media_v2_missing,
            t.media_missing
        );
    }
    for e in &rep.errors {
        eprintln!("  ! {e}");
    }
}

fn print_help() {
    println!("用法: wxlink export-chat [选项]");
    println!();
    println!("常用选项:");
    println!("  --target, -t <会话>        单会话名 / wxid / 群 id");
    println!("  --targets <a,b,c>          批量导出多个会话（此时 --out 为目录）");
    println!("  --from-db <文件.db>        纯离线从已导出的 .db 转换格式（不触碰微信）");
    println!("  --format, -f <格式>        html(默认) | markdown(md) | json | csv | sqlite(db)");
    println!("  --out, -o <路径>           输出文件或目录路径");
    println!("  --media                    解析并解密 .dat 图片 / 复制文件 / 提取语音 .silk");
    println!("  --incremental, --inc       增量续传：读取已有导出文件水印只追加新增消息");
    println!("  --overwrite                允许覆盖已存在目标文件");
    println!("  --after / --before <时间>  支持 Unix 秒数 / YYYY-MM-DD / YYYY-MM-DD HH:MM:SS");
    println!("  --sender <词1,词2>         按发言人 wxid 或昵称子串过滤");
    println!("  --kind <text,image,...>    按消息类型过滤");
    println!("  --img-key <密钥>           V2 加密图片 16 字节 AES 密钥（未传则按需只读探测）");
    println!("  --xwechat-dir <路径>       显式指定 xwechat_files 账号根目录");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_value(canceled: bool, rows: usize) -> Value {
        let rep = ExportJobReport {
            canceled,
            total_rows: rows,
            ..Default::default()
        };
        serde_json::to_value(rep).unwrap()
    }

    #[test]
    fn start_job_id_requires_positive_integer() {
        assert_eq!(start_job_id(&json!({ "job_id": 3 })).ok(), Some(3));
        assert!(start_job_id(&json!({})).is_err());
        assert!(start_job_id(&json!({ "job_id": 0 })).is_err());
        assert!(start_job_id(&json!({ "job_id": null })).is_err());
        assert!(start_job_id(&json!({ "job_id": "3" })).is_err());
    }

    #[test]
    fn poll_empty_running_false_fails_instead_of_empty_success() {
        let d1 = decide_export_poll(&json!({ "running": false, "job_id": 7 }), 7);
        assert!(matches!(d1, ExportPollDecision::Failed(_)), "{d1:?}");
        // engine 锁中毒 fallback 只有 running:false，无 job_id 也必须失败
        let d2 = decide_export_poll(&json!({ "running": false }), 7);
        assert!(matches!(d2, ExportPollDecision::Failed(_)), "{d2:?}");
        let d3 = decide_export_poll(
            &json!({ "running": false, "job_id": 7, "last_report": null }),
            7,
        );
        assert!(matches!(d3, ExportPollDecision::Failed(_)), "{d3:?}");
    }

    #[test]
    fn poll_last_error_wins_and_job_id_mismatch_fails() {
        let st = json!({
            "running": false,
            "job_id": 7,
            "last_error": "磁盘空间不足",
            "last_report": report_value(false, 10),
        });
        match decide_export_poll(&st, 7) {
            ExportPollDecision::Failed(msg) => assert_eq!(msg, "磁盘空间不足"),
            other => panic!("有 last_error 必须 Failed，实际 {other:?}"),
        }

        let running = json!({ "running": true, "job_id": 7 });
        assert!(matches!(
            decide_export_poll(&running, 7),
            ExportPollDecision::Continue
        ));
        let wrong_job =
            json!({ "running": false, "job_id": 8, "last_report": report_value(false, 1) });
        assert!(matches!(
            decide_export_poll(&wrong_job, 7),
            ExportPollDecision::Failed(_)
        ));
        let wrong_running = json!({ "running": true, "job_id": 8 });
        assert!(matches!(
            decide_export_poll(&wrong_running, 7),
            ExportPollDecision::Failed(_)
        ));
        // 状态不含 job_id（或 null）时不判 id 相等，继续按 running/报告裁决
        assert!(matches!(
            decide_export_poll(&json!({ "running": true }), 7),
            ExportPollDecision::Continue
        ));
    }

    #[test]
    fn poll_canceled_report_and_normal_report_split() {
        let cancel_st = json!({
            "running": false,
            "job_id": 7,
            "canceled": true,
            "last_report": report_value(true, 5),
        });
        match decide_export_poll(&cancel_st, 7) {
            ExportPollDecision::DoneCanceled(r) => {
                assert!(r.canceled);
                assert_eq!(r.total_rows, 5);
            }
            other => panic!("canceled 报告必须 DoneCanceled，实际 {other:?}"),
        }

        let ok_st = json!({
            "running": false,
            "job_id": 7,
            "canceled": false,
            "last_report": report_value(false, 42),
        });
        match decide_export_poll(&ok_st, 7) {
            ExportPollDecision::DoneOk(r) => {
                assert!(!r.canceled);
                assert_eq!(r.total_rows, 42);
            }
            other => panic!("正常报告必须 DoneOk，实际 {other:?}"),
        }

        let bad_rep = json!({ "running": false, "job_id": 7, "last_report": { "bad": 1 } });
        assert!(matches!(
            decide_export_poll(&bad_rep, 7),
            ExportPollDecision::Failed(_)
        ));
    }
}
