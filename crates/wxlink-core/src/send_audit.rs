//! 本地发送审计（engine 与 MCP UIA 共用）：JSONL 追加 + 文件锁 + 8 MiB 单文件滚动。
//!
//! 隐私与边界：只记录目标/解析后 ID、正文长度与 SHA-256（不落正文明文）、时间、结果码；
//! 审计 IO 失败只告警不阻断用户已授权的发送；写入目录收紧为当前用户 + SYSTEM 私有 DACL。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::json;
use sha2::{Digest, Sha256};

const MAX_AUDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub struct SendAuditInput<'a> {
    pub source: &'a str,
    pub route: &'a str,
    pub target: &'a str,
    pub resolved_wxid: Option<&'a str>,
    pub text: &'a str,
    pub dry_run: bool,
    pub ok: bool,
    pub sent: bool,
    pub code: &'a str,
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
fn audit_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "wxlink-test-send-audit-{}.jsonl",
        std::process::id()
    ))
}

#[cfg(not(test))]
fn audit_path() -> PathBuf {
    if let Some(rt) = wxlink_paths::RuntimePaths::active() {
        return rt.data_dir().join("send-audit.jsonl");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    wxlink_paths::plan_for_args(&args)
        .map(|p| p.data_root.join("data").join("send-audit.jsonl"))
        .unwrap_or_else(|_| std::env::temp_dir().join("wxlink-send-audit.jsonl"))
}

pub fn record(input: &SendAuditInput<'_>) {
    let path = audit_path();
    if let Err(e) = write_entry_to(&path, input, MAX_AUDIT_FILE_BYTES) {
        tracing::warn!(
            "写入发送审计失败（不影响本次操作结果） {}：{e}",
            path.display()
        );
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn write_entry_to(path: &Path, input: &SendAuditInput<'_>, max_bytes: u64) -> io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        wxlink_common::win_acl::ensure_private_dir_all(parent)?;
    }
    let lock_path = path.with_extension("lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock_file.lock()?;

    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) >= max_bytes {
        let mut name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        name.push_str(".1");
        let backup = path.with_file_name(name);
        let _ = fs::remove_file(&backup);
        fs::rename(path, backup)?;
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = serde_json::to_string(&json!({
        "ts": now,
        "source": truncate_chars(input.source, 64),
        "route": truncate_chars(input.route, 32),
        "target": truncate_chars(input.target, 200),
        "wxid": input.resolved_wxid.map(|s| truncate_chars(s, 128)),
        "text_len": input.text.chars().count(),
        "text_sha256": sha256_hex(input.text),
        "dry_run": input.dry_run,
        "ok": input.ok,
        "sent": input.sent,
        "code": truncate_chars(input.code, 64),
    }))
    .map_err(io::Error::from)?;

    let existed = path.exists();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if !existed {
        wxlink_common::win_acl::restrict_private_dacl(path)?;
    }
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    f.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_stores_hash_not_plaintext_and_rotates() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-audit-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file = dir.join("send-audit.jsonl");
        let input = SendAuditInput {
            source: "unit_test",
            route: "mcp_uia",
            target: "测试目标",
            resolved_wxid: Some("wxid_demo"),
            text: "绝不应落盘的秘密正文",
            dry_run: false,
            ok: true,
            sent: true,
            code: "ok",
        };
        write_entry_to(&file, &input, 1024).unwrap();
        write_entry_to(&file, &input, 1024).unwrap();
        let raw = fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("秘密正文"), "审计不得包含正文明文：{raw}");
        assert!(raw.contains(&sha256_hex(input.text)));
        let first: serde_json::Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!(first["code"], "ok");
        assert_eq!(first["sent"], true);
        assert_eq!(first["wxid"], "wxid_demo");

        let backup = dir.join("send-audit.jsonl.1");
        write_entry_to(&file, &input, 200).unwrap();
        assert!(backup.exists(), "达到字节上限应滚动出 .1 备份文件");
        let _ = fs::remove_dir_all(&dir);
    }
}
