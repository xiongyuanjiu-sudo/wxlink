//! `wxlink checksums` —— 生成 / 校验发布产物的 SHA256 清单。
//!
//! 清单格式与 GNU `sha256sum` 兼容：`<sha256>  <文件名>`（小写十六进制、按文件名排序），
//! 方便用标准工具交叉校验；只接受 8 个固定发布产物，多一个少一个都算失败，
//! 避免把调试符号、临时文件或者半套产物当成发布包。
//!
//! 用法: `wxlink checksums [--dir <产物目录>] [--out <清单文件>] [--verify <清单文件>]`

use std::path::{Path, PathBuf};

use wxlink_core::profile::sha256_of_file;
use wxlink_core::WxError;

use super::install::NEEDED;

fn print_usage() {
    eprintln!("用法: wxlink checksums [选项]");
    eprintln!();
    eprintln!(
        "  --dir <目录>        产物目录（默认当前 exe 所在目录，如 target\\release 或安装目录）"
    );
    eprintln!("  --out <文件>        生成清单并写入文件（默认只打印到 stdout）");
    eprintln!("  --verify <文件>     按清单校验产物（要求恰好覆盖 8 个发布产物）");
    eprintln!();
    eprintln!("清单格式: `<sha256>  <文件名>`（小写，按文件名排序，与 GNU sha256sum 兼容）");
}

#[derive(Debug)]
struct Args {
    dir: Option<PathBuf>,
    out: Option<PathBuf>,
    verify: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Option<Args>, WxError> {
    let mut dir = None;
    let mut out = None;
    let mut verify = None;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let mut need = |name: &str| -> Result<String, WxError> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| WxError::Other(format!("{name} 缺少参数值")))
        };
        match a {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--dir" | "-d" => dir = Some(PathBuf::from(need("--dir")?)),
            "--out" => out = Some(PathBuf::from(need("--out")?)),
            "--verify" => verify = Some(PathBuf::from(need("--verify")?)),
            other => {
                return Err(WxError::Other(format!(
                    "wxlink checksums 未知参数: {other}；用 wxlink checksums --help 查看用法"
                )));
            }
        }
        i += 1;
    }

    if out.is_some() && verify.is_some() {
        return Err(WxError::Other(
            "--out 与 --verify 不能同时使用：要么生成清单，要么校验清单".into(),
        ));
    }
    Ok(Some(Args { dir, out, verify }))
}

/// 发布产物文件名（排序后），顺序固定保证清单可复现。
fn expected_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = NEEDED.to_vec();
    names.sort_unstable();
    names
}

/// 计算目录下全部 8 个产物的 (小写 sha256, 文件名)。
fn collect_entries(dir: &Path) -> Result<Vec<(String, String)>, WxError> {
    let names = expected_names();
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !dir.join(name).is_file())
        .collect();
    if !missing.is_empty() {
        return Err(WxError::Other(format!(
            "目录缺少发布产物（{} 个）: {}；用 --dir 指定 target\\release 或安装目录",
            missing.len(),
            missing.join(", ")
        )));
    }

    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let path = dir.join(name);
        let hash = sha256_of_file(&path)?.to_ascii_lowercase();
        entries.push((hash, name.to_string()));
    }
    Ok(entries)
}

fn render_entries(entries: &[(String, String)]) -> String {
    let mut out = String::new();
    for (hash, name) in entries {
        out.push_str(hash);
        out.push_str("  ");
        out.push_str(name);
        out.push('\n');
    }
    out
}

fn parse_manifest(text: &str) -> Result<Vec<(String, String)>, WxError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((hash, rest)) = line.split_once(char::is_whitespace) else {
            return Err(WxError::Other(format!(
                "清单第 {} 行格式错误（缺少文件名）: {line}",
                lineno + 1
            )));
        };
        let hash = hash.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(WxError::Other(format!(
                "清单第 {} 行哈希不是 64 位十六进制: {hash}",
                lineno + 1
            )));
        }
        // GNU sha256sum 的二进制模式会在文件名前加 `*`；只接受纯文件名。
        let name = rest.trim_start().trim_start_matches('*').trim();
        if name.is_empty() || name.contains(['/', '\\']) || name == ".." {
            return Err(WxError::Other(format!(
                "清单第 {} 行文件名不合法（只允许产物文件名）: {raw}",
                lineno + 1
            )));
        }
        if out.iter().any(|(_, n)| n == name) {
            return Err(WxError::Other(format!(
                "清单第 {} 行重复列出 {name}",
                lineno + 1
            )));
        }
        out.push((hash, name.to_string()));
    }
    if out.is_empty() {
        return Err(WxError::Other("校验清单为空".into()));
    }
    Ok(out)
}

fn verify_entries(dir: &Path, manifest_text: &str) -> Result<(), WxError> {
    let parsed = parse_manifest(manifest_text)?;
    let expected = expected_names();
    let mut problems: Vec<String> = Vec::new();

    for name in &expected {
        if !parsed.iter().any(|(_, n)| n == name) {
            problems.push(format!("清单缺少产物 {name}"));
        }
    }
    for (_, name) in &parsed {
        if !expected.contains(&name.as_str()) {
            problems.push(format!("清单包含未知文件 {name}（只允许 8 个发布产物）"));
        }
    }
    for (want, name) in &parsed {
        if !expected.contains(&name.as_str()) {
            continue;
        }
        let path = dir.join(name);
        if !path.is_file() {
            problems.push(format!("缺少文件 {}（{name}）", path.display()));
            continue;
        }
        let got = sha256_of_file(&path)?.to_ascii_lowercase();
        if &got != want {
            problems.push(format!("哈希不匹配 {name}: 清单={want} 实际={got}"));
        } else {
            println!("OK   {name}  {got}");
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(WxError::Other(format!(
            "校验失败（{} 项）:\n  {}",
            problems.len(),
            problems.join("\n  ")
        )))
    }
}

pub fn cmd_checksums(args: &[String]) -> Result<(), WxError> {
    let Some(args) = parse_args(args)? else {
        return Ok(());
    };
    let dir = args.dir.unwrap_or_else(super::defender::default_dir);

    if let Some(manifest) = args.verify {
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| WxError::Other(format!("读不到校验清单 {}: {e}", manifest.display())))?;
        verify_entries(&dir, &text)?;
        println!(
            "校验通过: {} 个产物与 {} 一致",
            expected_names().len(),
            manifest.display()
        );
        return Ok(());
    }

    let entries = collect_entries(&dir)?;
    let text = render_entries(&entries);
    // stdout 只输出清单本身，方便 `wxlink checksums > SHA256SUMS.txt` 直接重定向。
    print!("{text}");
    if let Some(out) = args.out {
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| WxError::Io {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }
        std::fs::write(&out, text.as_bytes()).map_err(|e| WxError::Io {
            path: out.clone(),
            source: e,
        })?;
        eprintln!(
            "已写入校验清单: {}（{} 个产物）",
            out.display(),
            entries.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!(
            "wxlink-checksums-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_artifacts(dir: &Path) {
        for name in expected_names() {
            std::fs::write(dir.join(name), format!("artifact {name}")).unwrap();
        }
    }

    #[test]
    fn manifest_roundtrip_and_tamper_detection() {
        let dir = temp_dir("roundtrip");
        write_artifacts(&dir);
        let entries = collect_entries(&dir).unwrap();
        assert_eq!(entries.len(), NEEDED.len());

        let names: Vec<&str> = entries.iter().map(|(_, n)| n.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "清单顺序必须按文件名排序");

        let text = render_entries(&entries);
        for line in text.lines() {
            let (h, n) = line.split_once("  ").unwrap();
            assert_eq!(h.len(), 64);
            assert!(
                h.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "清单哈希应为小写十六进制: {h}"
            );
            assert!(NEEDED.contains(&n), "未知产物名 {n}");
        }

        verify_entries(&dir, &text).unwrap();

        // 大写哈希 + GNU 二进制模式 `*` 前缀也能校验通过（跨工具手写清单常见）。
        let gnu_style = text
            .lines()
            .map(|l| {
                let (h, n) = l.split_once("  ").unwrap();
                format!("{} *{}", h.to_uppercase(), n)
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        verify_entries(&dir, &gnu_style).unwrap();

        std::fs::write(dir.join("wxlink.exe"), "tampered").unwrap();
        let err = verify_entries(&dir, &text).unwrap_err().to_string();
        assert!(err.contains("哈希不匹配 wxlink.exe"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_requires_exactly_the_release_artifacts() {
        let dir = temp_dir("strict");
        write_artifacts(&dir);
        let text = render_entries(&collect_entries(&dir).unwrap());

        let missing: String = text
            .lines()
            .filter(|l| !l.ends_with("inject.exe"))
            .map(|l| format!("{l}\n"))
            .collect();
        let err = verify_entries(&dir, &missing).unwrap_err().to_string();
        assert!(err.contains("清单缺少产物 inject.exe"), "{err}");

        let extra = format!("{text}{}  extra.exe\n", "0".repeat(64));
        let err = verify_entries(&dir, &extra).unwrap_err().to_string();
        assert!(err.contains("未知文件 extra.exe"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_entries_reports_missing_artifacts() {
        let dir = temp_dir("missing");
        write_artifacts(&dir);
        std::fs::remove_file(dir.join("wxlink_payload.dll")).unwrap();
        let err = collect_entries(&dir).unwrap_err().to_string();
        assert!(err.contains("wxlink_payload.dll"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_args_validation() {
        let a = parse_args(&["--dir".into(), "x".into(), "--out".into(), "S.txt".into()])
            .unwrap()
            .unwrap();
        assert_eq!(a.dir.unwrap(), PathBuf::from("x"));
        assert_eq!(a.out.unwrap(), PathBuf::from("S.txt"));
        assert!(a.verify.is_none());

        let err = parse_args(&[
            "--verify".into(),
            "S.txt".into(),
            "--out".into(),
            "T.txt".into(),
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("不能同时"), "{err}");

        let err = parse_args(&["--bogus".into()]).unwrap_err().to_string();
        assert!(err.contains("未知参数"), "{err}");

        let err = parse_args(&["--dir".into()]).unwrap_err().to_string();
        assert!(err.contains("缺少参数值"), "{err}");

        assert!(parse_args(&["--help".into()]).unwrap().is_none());
    }

    #[test]
    fn parse_manifest_rejects_bad_lines() {
        assert!(parse_manifest("not-a-hash  wxlink.exe\n").is_err());

        let err = parse_manifest(&format!("{}  ..\\evil.exe\n", "0".repeat(64)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("不合法"), "{err}");

        let err = parse_manifest(&format!(
            "{}  wxlink.exe\n{}  wxlink.exe\n",
            "0".repeat(64),
            "1".repeat(64)
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("重复"), "{err}");

        assert!(parse_manifest("\n# 只有注释\n").is_err());
    }
}
