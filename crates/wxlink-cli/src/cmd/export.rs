use std::time::Duration;

use wxlink_core::payload_ipc as ipc;
use wxlink_core::service::{Config, Service};
use wxlink_core::wechat;
use wxlink_core::WxError;

/// 列出某个库里的表名和行数（engine 运行时转发给 engine，离线时直调 Service）。
pub fn cmd_tables(db: &str) -> Result<(), WxError> {
    if wxlink_ipc::pipe::probe_existing() {
        let v = crate::engine_call(
            wxlink_ipc::proto::Op::Tables,
            serde_json::json!({ "db": db }),
        )?;
        let rows = v
            .get("tables")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        println!("{db} 共 {} 张表:", rows.len());
        println!();
        for row in &rows {
            let n = row.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let cnt = match row.get("rows").and_then(|x| x.as_i64()) {
                Some(c) => c.to_string(),
                None => "?".to_string(),
            };
            println!("  {n:<50} {cnt:>10}");
        }
        return Ok(());
    }

    let svc = Service::new(Config::default());
    let tables = svc.list_tables(db)?;
    println!("{db} 共 {} 张表:", tables.len());
    println!();
    for (name, cnt) in &tables {
        let cnt_str = if *cnt >= 0 {
            cnt.to_string()
        } else {
            "?".to_string()
        };
        println!("  {name:<50} {cnt_str:>10}");
    }
    Ok(())
}

/// 借微信连接导出明文 SQLite 库。
///
/// payload 只写 %TEMP% 下 wxlink- 前缀的唯一暂存文件；只有暂存完整成功且确认为明文库后，
/// 宿主才把暂存文件移动到用户目标路径，失败路径绝不碰用户已有文件并返回 Err（非零退出）。
pub fn cmd_export(db: &str, out_path: &str) -> Result<(), WxError> {
    let main = wechat::main_process()?;
    let out = crate::resolve_abs_out(out_path)?;
    println!("主进程 pid={}", main.pid);
    println!("导出 {db} -> {}", out.display());
    // 先做目标路径/覆盖策略门禁：目标不可写时不必白跑一次注入。
    check_target_policy(&out)?;

    let staging = staging_path();
    let t0 = std::time::Instant::now();
    let mut v = match wechat::call_payload(
        main.pid,
        &crate::dll_path(),
        &crate::injector_path(),
        ipc::Op::Export {
            db: db.to_string(),
            out_path: staging.display().to_string(),
        },
        Duration::from_secs(300),
    ) {
        Ok(v) => v,
        Err(e) => {
            cleanup_staging(&staging);
            return Err(e);
        }
    };

    let pub_res = publish_export_staging(true, &v, &staging, &out);
    // stdout 报告 JSON 结构保持原样，只把其中的输出路径键写回用户最终路径（原报告键为 "out"）。
    if let Some(obj) = v.as_object_mut() {
        if obj.contains_key("out") {
            obj.insert(
                "out".to_string(),
                serde_json::Value::String(out.display().to_string()),
            );
        }
        if obj.contains_key("out_path") {
            obj.insert(
                "out_path".to_string(),
                serde_json::Value::String(out.display().to_string()),
            );
        }
    }

    println!();
    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    println!();
    println!("耗时 {:.2}s", t0.elapsed().as_secs_f64());

    match pub_res {
        Ok(()) => {
            println!();
            println!("✓ 导出成功，输出是明文 SQLite 库");
            println!("  可以用任何 sqlite 工具打开: {}", out.display());
            Ok(())
        }
        Err(e) => {
            println!();
            println!("✗ 导出失败：{e}");
            Err(e)
        }
    }
}

/// 拉取单表为明文 SQLite（复用 `Service::export_table`，不再在 CLI 重复实现写入逻辑）。
pub fn cmd_pull(db: &str, table: &str, out_path: &str) -> Result<(), WxError> {
    let out = crate::resolve_abs_out(out_path)?;
    println!("从微信拉取 {db} / {table} -> {}", out.display());

    let svc = Service::new(Config::default());
    let stats = svc.export_table(db, table, &out)?;
    println!();
    println!(
        "完成: {} 行 / {} 字节 / 耗时 {:.1}s",
        stats.rows, stats.bytes, stats.seconds
    );
    println!("输出是明文 SQLite，可以直接用任何工具打开:");
    println!("  {}", stats.out_path);
    Ok(())
}

/// 备份会话全部消息到明文 SQLite（engine 运行时转发给 engine，离线直调 `Service::export_session`）。
pub fn cmd_backup(target: &str, out_path: &str) -> Result<(), WxError> {
    let out = crate::resolve_abs_out(out_path)?;
    if wxlink_ipc::pipe::probe_existing() {
        let v = crate::engine_call(
            wxlink_ipc::proto::Op::Backup,
            serde_json::json!({ "target": target, "out_path": out.display().to_string() }),
        )?;
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(());
    }

    println!("正在备份会话 {target} -> {} ...", out.display());
    let svc = Service::new(Config::default());
    let stats = svc.export_session(target, &out)?;
    println!();
    println!(
        "备份完成: {} 行 / {} KB / 分片 {:?} / 耗时 {:.1}s",
        stats.rows,
        stats.bytes / 1024,
        stats.shards,
        stats.seconds
    );
    println!("明文库: {}", stats.out_path);
    Ok(())
}

/// 生成 %TEMP% 下唯一的 wxlink- 前缀非存在暂存路径（满足 payload 侧硬门禁）。
fn staging_path() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for salt in 0u32..1024 {
        let p = std::env::temp_dir().join(format!(
            "wxlink-export-{pid}-{}.db",
            nanos + u128::from(salt)
        ));
        if std::fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
    std::env::temp_dir().join(format!("wxlink-export-{pid}-{nanos}-retry.db"))
}

/// 原 cmd_export 的目标覆盖策略：目标不存在或现存 0 字节普通文件时可写；非空文件拒绝覆盖。
/// 原实现是在 payload 里删掉空文件，现在改到宿主发布前复核，payload 不再删除任何文件。
fn check_target_policy(out: &std::path::Path) -> Result<(), WxError> {
    if !out.is_absolute() {
        return Err(WxError::Other("输出路径必须是绝对路径".into()));
    }
    let parent = out
        .parent()
        .ok_or_else(|| WxError::Other("输出路径缺少父目录".into()))?;
    if !parent.is_dir() {
        return Err(WxError::Other(format!(
            "输出目录不存在: {}",
            parent.display()
        )));
    }
    match std::fs::metadata(out) {
        Ok(md) => {
            if !md.is_file() {
                return Err(WxError::Other(format!(
                    "输出目标不是普通文件，拒绝覆盖: {}",
                    out.display()
                )));
            }
            if md.len() > 0 {
                return Err(WxError::Other(format!(
                    "输出文件已存在且非空，不覆盖: {}（请先删除或换一个路径）",
                    out.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(WxError::Other(format!(
            "检查输出文件失败 {}: {e}",
            out.display()
        ))),
    }
}

/// 只清理本次 staging 及其 SQLite 派生临时文件（staging 路径均为本次新建唯一路径），绝不动用户 out。
fn cleanup_staging(staging: &std::path::Path) {
    let _ = std::fs::remove_file(staging);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = staging.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(os));
    }
}

/// 把 staging 移动到最终目标；跨卷时先复制到目标同目录临时文件再原子改名，绝不留半文件。
fn move_staging_to_target(staging: &std::path::Path, out: &std::path::Path) -> std::io::Result<()> {
    if std::fs::rename(staging, out).is_ok() {
        return Ok(());
    }
    let parent = out.parent().unwrap_or(std::path::Path::new("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let tmp_target = (0u32..1024)
        .map(|salt| {
            parent.join(format!(
                "wxlink-publish-{pid}-{}.tmp",
                nanos + u128::from(salt)
            ))
        })
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "找不到未被占用的发布临时文件路径",
            )
        })?;
    let staging_len = std::fs::metadata(staging)?.len();
    let copied = match std::fs::copy(staging, &tmp_target) {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_target);
            return Err(e);
        }
    };
    if copied != staging_len {
        let _ = std::fs::remove_file(&tmp_target);
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            format!("复制导出暂存文件字节数不符: {copied} != {staging_len}"),
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_target, out) {
        let _ = std::fs::remove_file(&tmp_target);
        return Err(e);
    }
    let _ = std::fs::remove_file(staging);
    Ok(())
}

/// 根据 payload 调用/报告与 staging 文件决定是否发布到最终 out，并清理本次 staging 临时文件。
///
/// 只有 payload 调用成功、报告 ok == true 且 plaintext == true 且 staging 为普通文件时才发布；
/// 任何失败路径只清理 staging，绝不删除、截断或覆盖用户已有 out 文件。
fn publish_export_staging(
    payload_ok: bool,
    report: &serde_json::Value,
    staging: &std::path::Path,
    out: &std::path::Path,
) -> Result<(), WxError> {
    let report_ok = report.get("ok").and_then(|x| x.as_bool()) == Some(true);
    let is_plain = report.get("plaintext").and_then(|x| x.as_bool()) == Some(true);
    let staging_file = staging.is_file();
    if !payload_ok || !report_ok || !is_plain || !staging_file {
        cleanup_staging(staging);
        return Err(WxError::Other(format!(
            "导出未发布到目标 {}（payload_ok={payload_ok}, ok={report_ok}, plaintext={is_plain}, staging存在={staging_file}），已清理暂存文件，原目标未改动",
            out.display()
        )));
    }
    if let Err(e) = check_target_policy(out) {
        cleanup_staging(staging);
        return Err(e);
    }
    if let Err(e) = move_staging_to_target(staging, out) {
        cleanup_staging(staging);
        return Err(WxError::Other(format!(
            "移动导出暂存文件到 {} 失败，已清理暂存文件: {e}",
            out.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wxlink-test-export-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录失败");
        dir
    }

    #[test]
    fn staging_path_satisfies_temp_and_prefix_contract() {
        let p = staging_path();
        assert!(p.is_absolute());
        assert!(p
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with("wxlink-")));
        assert!(p.starts_with(std::env::temp_dir()));
        assert!(!p.exists());
        assert!(validate_staging_parent_in_temp(&p));
    }

    fn validate_staging_parent_in_temp(p: &std::path::Path) -> bool {
        let parent_ok = p
            .parent()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .zip(std::fs::canonicalize(std::env::temp_dir()).ok())
            .map(|(a, b)| a.starts_with(&b));
        parent_ok == Some(true)
    }

    #[test]
    fn export_publish_failures_keep_original_and_clean_staging() {
        let dir = unique_dir("fail");
        let out = dir.join("user-target.db");
        let staging = dir.join("staging.db");
        let original: &[u8] = b"KNOWN-ORIGINAL-USER-BYTES-0123456789";
        std::fs::write(&out, original).unwrap();
        let ok_report = serde_json::json!({ "ok": true, "plaintext": true });

        // 1) payload 调用本身失败（Err/超时/SEH），staging 不存在。
        let r = publish_export_staging(false, &serde_json::Value::Null, &staging, &out);
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        // 2) payload 失败但暂存已写入半截文件：也必须清掉 staging 且不动原文件。
        std::fs::write(&staging, b"PARTIAL").unwrap();
        let r = publish_export_staging(false, &serde_json::Value::Null, &staging, &out);
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        // 3) payload 返回 ok:false。
        std::fs::write(&staging, b"NOT-PLAIN-OK-FALSE").unwrap();
        let r = publish_export_staging(
            true,
            &serde_json::json!({ "ok": false, "plaintext": false }),
            &staging,
            &out,
        );
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        // 4) payload 返回 ok:true 但 plaintext != true（非明文结果绝不发布）。
        std::fs::write(&staging, b"ENCRYPTED-HEADER").unwrap();
        let r = publish_export_staging(
            true,
            &serde_json::json!({ "ok": true, "plaintext": false }),
            &staging,
            &out,
        );
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        // 5) payload 报告成功但 staging 缺失。
        let r = publish_export_staging(true, &ok_report, &staging, &out);
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        // 6) 报告正常但用户目标在导出期间被写成了非空文件：仍拒绝覆盖并清掉 staging。
        std::fs::write(&staging, b"SQLite format 3\0valid").unwrap();
        let r = publish_export_staging(true, &ok_report, &staging, &out);
        assert!(r.is_err());
        assert_eq!(std::fs::read(&out).unwrap(), original);
        assert!(!staging.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_publish_success_moves_staging_and_preserves_bytes() {
        let dir = unique_dir("ok");
        let out = dir.join("user-target.db");
        let staging = dir.join("staging.db");
        let payload_bytes = b"SQLite format 3\0EXPORTED-PLAINTEXT-PAYLOAD";
        let report = serde_json::json!({ "ok": true, "plaintext": true });

        // 目标原本不存在：成功发布且 staging 无残留。
        std::fs::write(&staging, payload_bytes).unwrap();
        let r = publish_export_staging(true, &report, &staging, &out);
        assert!(r.is_ok(), "发布应成功: {r:?}");
        assert_eq!(std::fs::read(&out).unwrap(), payload_bytes);
        assert!(!staging.exists());

        // 目标原本为 0 字节空文件：按原策略允许替换，新字节完整一致。
        let out_empty = dir.join("empty-target.db");
        std::fs::write(&out_empty, b"").unwrap();
        let new_bytes = b"SQLite format 3\0SECOND-EXPORT";
        std::fs::write(&staging, new_bytes).unwrap();
        let r2 = publish_export_staging(true, &report, &staging, &out_empty);
        assert!(r2.is_ok(), "替换空文件应成功: {r2:?}");
        assert_eq!(std::fs::read(&out_empty).unwrap(), new_bytes);
        assert!(!staging.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
