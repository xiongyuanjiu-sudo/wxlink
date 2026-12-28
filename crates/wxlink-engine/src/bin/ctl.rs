//! wxlink-ctl —— engine 的手工调试客户端。
//!
//! # 为什么需要它
//!
//! engine 是纯服务进程，没有命令行界面。没有这个工具的话，
//! 排查问题只能靠 GUI —— 而 GUI 本身还在开发中，
//! 等于「想验证 A 得先有 B」。
//!
//! 这个工具只做一件事：发一个请求，把响应的 JSON 原样打出来。
//!
//! # 用法
//!
//! ```text
//! wxlink-ctl ping
//! wxlink-ctl status
//! wxlink-ctl sessions --limit 5
//! wxlink-ctl read --target 小满 --limit 10
//! wxlink-ctl shutdown
//! wxlink-ctl send --target 小满 --text "你好" --dry-run
//! ```
//!
//! # 为什么不做成完整的 CLI
//!
//! 已经有一个 wxlink.exe 了，它是直接调 core 的（不经过 engine）。
//! 这个工具定位不同：它是**engine 的体检工具**，
//! 只验证协议通路，不做参数美化。

use std::time::Duration;

use wxlink_ipc::pipe::{active_pipe_name, call_once_named};
use wxlink_ipc::Op;

fn main() {
    // 崩溃留痕。ctl 是排查工具，它自己崩了会让人以为是 engine 的问题 ——
    // 留下文件就能分清。
    wxlink_ipc::crash::install_panic_hook("ctl");

    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        usage();
        return;
    }

    let op_name = &args[0];
    let Some(op) = Op::parse(op_name) else {
        eprintln!("未知操作: {op_name}");
        eprintln!();
        usage();
        std::process::exit(2);
    };

    // 哪些参数是数组类型。
    //
    // # 为什么必须显式声明
    //
    // 命令行给一次 `--targets a` 得到的是字符串 "a"，
    // 而 engine 侧 `as_array()` 期望数组 —— 拿到字符串会返回 None，
    // 于是「没给 targets」这个错误就冒出来了，**明明给了**。
    //
    // 靠「给多次就聚合」不够：只给一个的时候仍然是字符串。
    const ARRAY_PARAMS: &[&str] = &["targets"];

    // 解析 --key value 形式的参数
    let mut params = serde_json::Map::new();
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if let Some(rest) = a.strip_prefix("--") {
            // 支持 --key=value 和 --key value 两种写法。
            //
            // 为什么两种都要：习惯 `--limit 5` 的人很多，
            // 习惯 `--limit=5` 的也很多。只支持一种就会让人莫名其妙地失败。
            let (key_raw, inline_val) = match rest.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (rest, None),
            };
            let key = key_raw.replace('-', "_");

            let (val, consumed): (Option<String>, usize) = match inline_val {
                Some(v) => (Some(v), 1),
                None => {
                    // 不带值 = 布尔开关 true；下一个是 -- 开头也算不带值
                    if i + 1 >= args.len() || args[i + 1].starts_with("--") {
                        (None, 1)
                    } else {
                        (Some(args[i + 1].clone()), 2)
                    }
                }
            };

            let v = match &val {
                None => serde_json::json!(true),
                Some(s) => parse_value(s),
            };

            // 数组类型参数：无论给几次都是数组。
            //
            // 用法：`--targets a` -> ["a"]，`--targets a --targets b` -> ["a", "b"]
            if ARRAY_PARAMS.contains(&key.as_str()) {
                match params.get_mut(&key) {
                    Some(serde_json::Value::Array(arr)) => arr.push(v),
                    Some(_) => unreachable!("数组参数不该是别的类型"),
                    None => {
                        params.insert(key, serde_json::Value::Array(vec![v]));
                    }
                }
            } else {
                params.insert(key, v);
            }
            i += consumed;
        } else {
            eprintln!("意外的位置参数: {}（所有参数都需带 --key 前缀）", args[i]);
            std::process::exit(2);
        }
    }

    let pipe = active_pipe_name();
    let mut print_event = |ev: wxlink_ipc::Event| {
        eprintln!("[事件] {} {}", ev.event, ev.data);
    };

    match call_once_named(
        &pipe,
        1,
        op,
        params,
        1000,
        Some(Duration::from_secs(120)),
        Some(&mut print_event),
    ) {
        Ok(data) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&data).unwrap_or_default()
            );
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// 把命令行里的一个值字符串转成 JSON 值。
///
/// # 为什么需要专门一个函数
///
/// 踩过：`--live=false` 被当成字符串 `"false"` 发过去，
/// 而 engine 侧是这样取的：
///
/// ```text
/// let live = p.get("live").and_then(|v| v.as_bool());
/// ```
///
/// `as_bool()` 对字符串返回 `None`，engine 于是**保持原值不变**。
/// 结果：用户明明写了 `--live=false`，bot 还是留在 live。
/// 整个过程没有任何报错 —— 这是最难查的那种失败：
/// 命令执行了、输出正常、就是没生效。
///
/// 同理 `--running` 不带值要转成 `true`（这条原来是对的），
/// 带值的布尔要真的转成布尔。
fn parse_value(s: &str) -> serde_json::Value {
    // 只把显式 true/false 转成 JSON bool；数字 0/1 保持为整数（dispatch::get_bool 已能识别 0/1，
    // 这样 --limit 1 / --limit 0 不会误变成布尔值）
    match s {
        "true" => serde_json::json!(true),
        "false" => serde_json::json!(false),
        _ => match s.parse::<u64>() {
            Ok(n) => serde_json::json!(n),
            Err(_) => match s.parse::<i64>() {
                Ok(n) => serde_json::json!(n),
                Err(_) => match s.parse::<f64>() {
                    // 浮点也要认：限流参数允许 2.5 秒这种值
                    Ok(f) => serde_json::json!(f),
                    Err(_) => serde_json::json!(s),
                },
            },
        },
    }
}

fn usage() {
    println!("wxlink-ctl —— engine 调试客户端");
    println!();
    println!("用法: wxlink-ctl <操作> [--参数 值]...");
    println!();
    println!("操作:");
    println!("  ping                    健康检查（不碰微信）");
    println!("  status                  整体状态");
    println!("  sessions [--limit 20] [--refresh]");
    println!("  read --target <名字> [--limit 30]");
    println!("  send --target <名字> --text <内容> [--dry-run]");
    println!("  bot_set [--running] [--live]");
    println!("  bot_status");
    println!("  config_get");
    println!("  config_set --text <内容> [--save]");
    println!("  tables --db <库名>");
    println!("  contacts [--kind friend] [--query 子串] [--limit 50] [--offset 0]");
    println!("  moments [--query 子串] [--user wxid或昵称] [--days N] [--limit 20]");
    println!("  favorites [--query 子串] [--type link或数字] [--tag 标签] [--limit 20]");
    println!("  group_members --group <群wxid或唯一群名> [--limit 100]");
    println!("  watch_set --running --targets <id> [--targets <id>...]");
    println!("  watch_status");
    println!(
        "  shutdown [--expected-pid <PID>] [--reason <原因>]  优雅停止 engine（先回包再收尾）"
    );
    println!();
    println!("参数给多次会聚合成数组，例如 --targets a --targets b");
    println!();
    println!("环境变量:");
    println!("  WXLINK_TEST_PIPE  覆盖管道名（调试用）");
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 布尔字面量必须转成真正的布尔值。
    ///
    /// # 回归背景
    ///
    /// `--live=false` 曾被转成字符串 "false"，engine 的 `as_bool()`
    /// 拿到 None 就**保持原值不变** —— 命令成功、输出正常、就是没生效。
    #[test]
    fn bool_literals_become_real_booleans() {
        assert_eq!(parse_value("true"), serde_json::json!(true));
        assert_eq!(parse_value("false"), serde_json::json!(false));
        // 0/1 保留为整数，保证 --limit 1 / --limit 0 不会误成布尔值；
        // dispatch 侧的 get_bool / get_opt_bool 仍会把数字 0/1 认作布尔。
        assert_eq!(parse_value("1"), serde_json::json!(1));
        assert_eq!(parse_value("0"), serde_json::json!(0));

        // 关键断言：显式 true/false 必须是 JSON 布尔，不是字符串
        assert!(
            parse_value("false").is_boolean(),
            "字符串 \"false\" 会让 engine 忽略布尔参数"
        );
    }

    #[test]
    fn numbers_parse_to_numbers() {
        assert_eq!(parse_value("20"), serde_json::json!(20));
        assert_eq!(parse_value("-3"), serde_json::json!(-3));
        assert_eq!(parse_value("2.5"), serde_json::json!(2.5));
    }

    #[test]
    fn plain_strings_stay_strings() {
        // wxid 绝不能被误判成数字或布尔
        assert_eq!(
            parse_value("wxid_demopeer"),
            serde_json::json!("wxid_demopeer")
        );
        assert_eq!(parse_value("小满"), serde_json::json!("小满"));
        assert_eq!(
            parse_value("90000000001@chatroom"),
            serde_json::json!("90000000001@chatroom")
        );
    }
}
