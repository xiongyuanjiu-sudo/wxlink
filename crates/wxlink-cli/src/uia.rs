//! `wxlink uia` —— 不注入的 UIA＋窗口消息路线。
//!
//! 所有子命令输出结构化 JSON（`--json` 为兼容脚本显式保留）。读取不移动鼠标
//! 指针；搜索、打开、写草稿、发送可能把微信激活到前台，详见 docs/UIA.md。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::json;
use wxlink_core::WxError;
use wxlink_uia::{SendOptions, Uia, UiaError, UiaErrorInfo};

const USAGE: &str = "用法（输出均为 JSON）:
  wxlink uia status [--hwnd <句柄>]
  wxlink uia chats [--hwnd <句柄>]
  wxlink uia read [--history <页数>] [--pause-ms <毫秒>] [--hwnd <句柄>]
  wxlink uia search <关键词> [--hwnd <句柄>]
  wxlink uia open <会话标题> [--hwnd <句柄>]
  wxlink uia draft <文本> [--hwnd <句柄>]
  wxlink uia clear [--hwnd <句柄>]
  wxlink uia send <目标会话> <文本> [--dry-run] [--overwrite-draft] [--hwnd <句柄>]

说明:
  默认操作当前桌面上的微信主窗口；--hwnd 可指定另一个 mmui::MainWindow。
  read 默认为只读视口快照；--history N 会投递向上滚轮读取更早的可见项，再滚回最新位置。
  send 会先打开目标会话，再用 UIA ValuePattern 写草稿、PostMessage 点击发送。
  写入会让微信激活到前台但不移动系统指针；默认拒绝覆盖输入框中已有的不同草稿。
  --dry-run 只把草稿写入并确认发送按钮可用，不点击发送。
  文本以 -- 开头时先写一个 -- 终止选项解析。";

struct Parsed {
    positional: Vec<String>,
    flags: BTreeSet<String>,
    values: BTreeMap<String, String>,
}

impl Parsed {
    fn parse(args: &[String]) -> Result<Self, UiaError> {
        let mut positional = Vec::new();
        let mut flags = BTreeSet::new();
        let mut values = BTreeMap::new();
        let mut literal = false;
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if !literal && arg == "--" {
                literal = true;
                i += 1;
                continue;
            }
            if !literal && arg == "--json" {
                i += 1;
                continue;
            }
            if !literal && arg.starts_with("--") {
                if matches!(arg.as_str(), "--hwnd" | "--history" | "--pause-ms") {
                    let value = args.get(i + 1).ok_or_else(|| {
                        UiaError::InvalidArgument(format!("{arg} 缺少参数\n{USAGE}"))
                    })?;
                    values.insert(arg.clone(), value.clone());
                    i += 2;
                } else {
                    flags.insert(arg.clone());
                    i += 1;
                }
                continue;
            }
            positional.push(arg.clone());
            i += 1;
        }
        Ok(Self {
            positional,
            flags,
            values,
        })
    }

    fn reject_unknown(
        &self,
        allowed_flags: &[&str],
        allowed_values: &[&str],
    ) -> Result<(), UiaError> {
        for flag in &self.flags {
            if !allowed_flags.contains(&flag.as_str()) {
                return Err(UiaError::InvalidArgument(format!(
                    "未知选项 {flag}\n{USAGE}"
                )));
            }
        }
        for value in self.values.keys() {
            if !allowed_values.contains(&value.as_str()) {
                return Err(UiaError::InvalidArgument(format!(
                    "未知选项 {value}\n{USAGE}"
                )));
            }
        }
        Ok(())
    }

    fn hwnd(&self) -> Result<Option<i64>, UiaError> {
        let Some(raw) = self.values.get("--hwnd") else {
            return Ok(None);
        };
        let text = raw.trim();
        let parsed = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))
        {
            i64::from_str_radix(hex, 16)
        } else {
            text.parse::<i64>()
        };
        parsed.map(Some).map_err(|_| {
            UiaError::InvalidArgument(format!(
                "--hwnd 必须是十进制或 0x 十六进制整数，收到 {raw:?}"
            ))
        })
    }
}

fn attach(parsed: &Parsed) -> Result<Uia, UiaError> {
    Uia::attach(parsed.hwnd()?)
}

fn print_json<T: serde::Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(error) => eprintln!("序列化 UIA 结果失败：{error}"),
    }
}

fn run(args: &[String]) -> Result<(), UiaError> {
    let Some(action) = args.first().map(String::as_str) else {
        println!("{USAGE}");
        return Ok(());
    };
    if matches!(action, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let parsed = Parsed::parse(&args[1..])?;
    match action {
        "status" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            if !parsed.positional.is_empty() {
                return Err(UiaError::InvalidArgument(format!(
                    "status 不接受位置参数\n{USAGE}"
                )));
            }
            let status = attach(&parsed)?.status()?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "injects": false,
                "status": status,
            }));
        }
        "chats" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            if !parsed.positional.is_empty() {
                return Err(UiaError::InvalidArgument(format!(
                    "chats 不接受位置参数\n{USAGE}"
                )));
            }
            let chats = attach(&parsed)?.conversations()?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "read_only": true,
                "count": chats.len(),
                "conversations": chats,
            }));
        }
        "read" => {
            parsed.reject_unknown(&[], &["--hwnd", "--history", "--pause-ms"])?;
            if !parsed.positional.is_empty() {
                return Err(UiaError::InvalidArgument(format!(
                    "read 不接受位置参数\n{USAGE}"
                )));
            }
            let history_pages = parsed
                .values
                .get("--history")
                .map(|v| parse_usize(v, "--history"))
                .transpose()?
                .unwrap_or(0);
            let pause_ms = parsed
                .values
                .get("--pause-ms")
                .map(|v| parse_usize(v, "--pause-ms"))
                .transpose()?
                .unwrap_or(180);
            if pause_ms > 5_000 {
                return Err(UiaError::InvalidArgument("--pause-ms 上限为 5000".into()));
            }
            let uia = attach(&parsed)?;
            if history_pages == 0 {
                let snapshot = uia.messages()?;
                print_json(&json!({
                    "ok": true,
                    "route": "uia_external",
                    "read_only": true,
                    "conversation": snapshot.conversation,
                    "visible_count": snapshot.messages.len(),
                    "list_bounds": snapshot.list_bounds,
                    "messages": snapshot.messages,
                }));
            } else {
                let history = uia.history(history_pages, Duration::from_millis(pause_ms as u64))?;
                print_json(&json!({
                    "ok": true,
                    "route": "uia_external",
                    "read_only": true,
                    "history": history,
                }));
            }
        }
        "search" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            let keyword = single_positional(&parsed, "search", "关键词")?;
            let results = attach(&parsed)?.search(&keyword)?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "keyword": keyword,
                "count": results.len(),
                "results": results,
            }));
        }
        "open" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            let title = single_positional(&parsed, "open", "会话标题")?;
            let receipt = attach(&parsed)?.open_chat(&title)?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "opened": receipt,
            }));
        }
        "draft" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            let text = single_positional(&parsed, "draft", "文本")?;
            let receipt = attach(&parsed)?.set_draft(&text)?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "foreground_side_effect": true,
                "draft": receipt,
            }));
        }
        "clear" => {
            parsed.reject_unknown(&[], &["--hwnd"])?;
            if !parsed.positional.is_empty() {
                return Err(UiaError::InvalidArgument(format!(
                    "clear 不接受位置参数\n{USAGE}"
                )));
            }
            let receipt = attach(&parsed)?.clear_draft()?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "foreground_side_effect": true,
                "draft": receipt,
            }));
        }
        "send" => {
            parsed.reject_unknown(&["--dry-run", "--overwrite-draft"], &["--hwnd"])?;
            if parsed.positional.len() != 2 {
                return Err(UiaError::InvalidArgument(format!(
                    "send 需要 <目标会话> <文本>\n{USAGE}"
                )));
            }
            let options = SendOptions {
                dry_run: parsed.flags.contains("--dry-run"),
                overwrite_draft: parsed.flags.contains("--overwrite-draft"),
            };
            let receipt = attach(&parsed)?.send_text(
                &parsed.positional[0],
                &parsed.positional[1],
                options,
            )?;
            print_json(&json!({
                "ok": true,
                "route": "uia_external",
                "injects": false,
                // dry-run 也会写草稿，实测同样会把微信激活到前台。
                "foreground_side_effect": true,
                "receipt": receipt,
            }));
        }
        other => {
            return Err(UiaError::InvalidArgument(format!(
                "未知 uia 子命令：{other}\n{USAGE}"
            )));
        }
    }
    Ok(())
}

fn single_positional(parsed: &Parsed, command: &str, label: &str) -> Result<String, UiaError> {
    if parsed.positional.len() != 1 {
        return Err(UiaError::InvalidArgument(format!(
            "{command} 需要且只接受一个{label}（含空格请用引号括起，以 -- 开头先写 --）\n{USAGE}"
        )));
    }
    Ok(parsed.positional[0].clone())
}

fn parse_usize(value: &str, flag: &str) -> Result<usize, UiaError> {
    value
        .trim()
        .parse::<usize>()
        .map_err(|_| UiaError::InvalidArgument(format!("{flag} 必须是非负整数，收到 {value:?}")))
}

/// CLI 入口。失败时 stdout 也有一份结构化错误，stderr 打印人类可读消息并退出 1。
pub fn cmd_uia(args: &[String]) -> Result<(), WxError> {
    match run(args) {
        Ok(()) => Ok(()),
        Err(error) => {
            print_json(&UiaErrorInfo::from(&error));
            Err(WxError::Other(format!("[{}] {error}", error.code())))
        }
    }
}
