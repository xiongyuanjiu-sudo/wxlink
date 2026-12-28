//! 会话内斜杠指令解析（参考 AstrBot `/sid`、`/persona` 与 QQ bot `/help` `/reset` 习惯）。
//!
//! # 为什么指令不经过模型
//!
//! `/sid`、`/status` 这类信息是本地已有的确定事实：问模型既花配额、又有 2 秒延迟，
//! 还可能编错模型名或白名单状态。指令全部本地确定性生成，并作为 `command` 来源的候选
//! 走与正常回复完全一致的投递管道（`allow` 白名单、`draft_mode`、`live`/dry-run 都照常生效）。

/// 解析出的指令请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRequest {
    Help,
    Sid,
    Status,
    NewChat,
    PersonaList,
    PersonaSwitch(String),
    ModelList,
    ModelSwitch(String),
    MemoryList,
    MemoryAdd(String),
    /// 用户输入的 1-based 序号（未校验越界，执行侧判断）。
    MemoryRemove(usize),
    Unknown(String),
    /// 参数格式本身有误时的即时用法提示文本。
    Usage(String),
}

/// 若 `text` 以 `prefix` 开头且属于指令格式，解析成 [`CommandRequest`]；否则返回 `None`。
///
/// 单独发一个 `/`（前缀后无内容）返回 `None`，避免误触；未识别的 `/xxx` 返回 `Unknown`。
pub fn parse_command(text: &str, prefix: &str) -> Option<CommandRequest> {
    if prefix.is_empty() {
        return None;
    }
    let t = text.trim();
    let rest = t.strip_prefix(prefix)?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let head_raw = parts.next().unwrap_or("").trim();
    let head = head_raw.to_ascii_lowercase();
    let tail = parts.next().unwrap_or("").trim().to_string();

    match head.as_str() {
        "help" | "h" | "帮助" => Some(CommandRequest::Help),
        "sid" | "id" => Some(CommandRequest::Sid),
        "status" | "状态" => Some(CommandRequest::Status),
        "new" | "reset" | "clear" | "新对话" | "重置" => Some(CommandRequest::NewChat),
        "persona" | "人设" => {
            if tail.is_empty() {
                Some(CommandRequest::PersonaList)
            } else {
                Some(CommandRequest::PersonaSwitch(tail))
            }
        }
        "model" | "模型" => {
            if tail.is_empty() {
                Some(CommandRequest::ModelList)
            } else {
                Some(CommandRequest::ModelSwitch(tail))
            }
        }
        "memory" | "记忆" => {
            if tail.is_empty() {
                return Some(CommandRequest::MemoryList);
            }
            let mut sp = tail.splitn(2, char::is_whitespace);
            let sub = sp.next().unwrap_or("").to_ascii_lowercase();
            let arg = sp.next().unwrap_or("").trim();
            match sub.as_str() {
                "add" | "添加" | "记一下" => {
                    if arg.is_empty() {
                        Some(CommandRequest::Usage(format!(
                            "用法：{prefix}memory add <要记住的事实>（至少 4 个字，需管理员权限）"
                        )))
                    } else {
                        Some(CommandRequest::MemoryAdd(arg.to_string()))
                    }
                }
                "del" | "remove" | "删除" => match arg.parse::<usize>() {
                    Ok(n) if n >= 1 => Some(CommandRequest::MemoryRemove(n)),
                    _ => Some(CommandRequest::Usage(format!(
                        "用法：{prefix}memory del <序号>（序号见 {prefix}memory 列表，需管理员权限）"
                    ))),
                },
                _ => Some(CommandRequest::Usage(format!(
                    "记忆指令用法：\n{prefix}memory 查看长期记忆\n{prefix}memory add <内容> 添加（管理员）\n{prefix}memory del <序号> 删除（管理员）"
                ))),
            }
        }
        _ => Some(CommandRequest::Unknown(head)),
    }
}

/// `/help` 文案：纯文本、不用 Markdown 表格，直接在微信里可读。
pub fn help_text(prefix: &str, is_admin: bool) -> String {
    let p = if prefix.is_empty() { "/" } else { prefix };
    let mut lines = vec![
        "可用指令（不消耗模型配额）：".to_string(),
        format!("{p}help — 查看指令帮助"),
        format!("{p}sid — 查看当前会话 ID 与你的 wxid（配白名单用）"),
        format!("{p}status — 查看 bot 模式、模型、上下文与心情状态"),
        format!("{p}new — 开启新话题（清短期上下文，保留长期记忆）"),
        format!("{p}persona — 查看/切换人设预设（{p}persona default 恢复默认）"),
        format!("{p}model — 查看当前模型与可选备选模型"),
        format!("{p}memory — 查看本会话长期记忆"),
    ];
    if is_admin {
        lines.push(format!(
            "{p}model <名称或序号> — 切换模型（仅管理员，限配置列表）"
        ));
        lines.push(format!(
            "{p}memory add <内容> / {p}memory del <序号> — 改记忆（仅管理员）"
        ));
        lines.push(format!("群聊里 {p}new 也仅限管理员执行。"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aliases_and_subcommands() {
        assert_eq!(parse_command("/help", "/"), Some(CommandRequest::Help));
        assert_eq!(
            parse_command("  /状态  ", "/"),
            Some(CommandRequest::Status)
        );
        assert_eq!(parse_command("/sid", "/"), Some(CommandRequest::Sid));
        assert_eq!(
            parse_command("/persona 可爱", "/"),
            Some(CommandRequest::PersonaSwitch("可爱".into()))
        );
        assert_eq!(
            parse_command("/memory add 对方喜欢爬山", "/"),
            Some(CommandRequest::MemoryAdd("对方喜欢爬山".into()))
        );
        assert_eq!(
            parse_command("/memory del 2", "/"),
            Some(CommandRequest::MemoryRemove(2))
        );
        assert!(matches!(
            parse_command("/memory del abc", "/"),
            Some(CommandRequest::Usage(_))
        ));
        assert_eq!(parse_command("/", "/"), None);
        assert_eq!(parse_command("普通聊天", "/"), None);
        assert_eq!(parse_command("/help", ""), None);
        assert_eq!(parse_command("!status", "!"), Some(CommandRequest::Status));
    }
}
