//! 会话级斜杠指令覆盖（`/new`、`/persona`、`/model`）的轻量持久化存储。
//!
//! `SessionManager` 本身保持纯内存状态机，这里只提供带私有 ACL 与原子替换的文件读写，
//! 由 `BotSupervisor` 在观察到 `overrides_revision` 变化时调用。
//! 文件缺省放在心情账本同目录的 `session-overrides.json`（即运行根 `data/` 下）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use wxlink_common::win_acl::{ensure_private_dir_all, restrict_private_dacl};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOverrideEntry {
    pub account_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub context_since_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona_choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionOverridesFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<SessionOverrideEntry>,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_version() -> u32 {
    1
}

pub fn default_overrides_path_for_mood(mood_path: &Path) -> PathBuf {
    mood_path.with_file_name("session-overrides.json")
}

/// 读取会话覆盖。文件不存在返回空列表；JSON 损坏或含非法条目时跳过坏项并保留其余合法项，绝不 panic。
pub fn load_session_overrides(path: &Path) -> Vec<SessionOverrideEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let entries = if let Ok(f) = serde_json::from_str::<SessionOverridesFile>(&text) {
        f.entries
    } else if let Ok(list) = serde_json::from_str::<Vec<SessionOverrideEntry>>(&text) {
        list
    } else {
        tracing::warn!(path = %path.display(), "session-overrides.json 解析失败，本次忽略旧覆盖从空状态启动");
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|e| !e.conversation_id.trim().is_empty())
        .collect()
}

/// 原子写入会话覆盖：父目录与文件均收紧为当前用户私有 ACL（拒绝重解析点），先写唯一 tmp 再替换。
pub fn save_session_overrides(path: &Path, entries: &[SessionOverrideEntry]) -> Result<(), String> {
    let file = SessionOverridesFile {
        version: 1,
        entries: entries.to_vec(),
    };
    let text = serde_json::to_string_pretty(&file)
        .map_err(|e| format!("序列化 session-overrides 失败: {e}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir_all(parent)
                .map_err(|e| format!("创建/收紧目录私有权限失败（{}）: {e}", parent.display()))?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp-{}-{seq}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, text.as_bytes()) {
        return Err(format!("写入临时文件失败（{}）: {e}", tmp.display()));
    }
    if let Err(e) = restrict_private_dacl(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "收紧临时文件私有权限失败（{}）: {e}",
            tmp.display()
        ));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换 {} 失败: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(conv: &str, persona: Option<&str>) -> SessionOverrideEntry {
        SessionOverrideEntry {
            account_id: "".into(),
            conversation_id: conv.into(),
            context_since_unix: 12345,
            persona_choice: persona.map(str::to_string),
            model_override: None,
        }
    }

    #[test]
    fn roundtrip_replace_missing_and_corrupt_are_safe() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-ov-store-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let p = dir.join("nested").join("session-overrides.json");
        assert!(load_session_overrides(&p).is_empty(), "不存在文件返回空");

        let v1 = vec![entry("wxid_a", Some("预设甲"))];
        save_session_overrides(&p, &v1).unwrap();
        assert_eq!(load_session_overrides(&p), v1);

        // 覆盖写已存在文件（Windows 原子替换）也必须成功
        let v2 = vec![entry("wxid_b", None), entry("wxid_c", Some("预设乙"))];
        save_session_overrides(&p, &v2).unwrap();
        assert_eq!(load_session_overrides(&p), v2);

        // 损坏 JSON 容错返回空且原文件不被删除
        std::fs::write(&p, "{broken json").unwrap();
        assert!(load_session_overrides(&p).is_empty());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{broken json");

        // 空 conversation_id 条目被过滤，合法条目保留
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "entries": [
                    { "account_id": "", "conversation_id": "", "context_since_unix": 1 },
                    { "account_id": "", "conversation_id": "wxid_ok", "context_since_unix": 2 }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded = load_session_overrides(&p);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].conversation_id, "wxid_ok");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
