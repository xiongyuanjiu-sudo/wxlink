//! `wxlink adapt` —— 基于旧版 profile + 新旧两份 Weixin.dll 生成新版本候选 profile 草稿。
//!
//! 纯只读文件分析：不注入、不启动 engine、不改任何现有 profile（除非显式 `--out` 且文件不存在/带 `--force`）。

use std::path::{Path, PathBuf};

use wxlink_core::adapt::{self, AdaptReport, Confidence};
use wxlink_core::profile::{sha256_of_file, Meta, ProfileSet};
use wxlink_core::scan::PeImage;
use wxlink_core::WxError;

fn print_usage() {
    eprintln!("用法: wxlink adapt <新 Weixin.dll> --from <旧 profile.toml> [选项]");
    eprintln!();
    eprintln!("  --from <path>      旧版本 profile 模板（必填，如 profiles/4.2.1.57.toml）");
    eprintln!("  --old-dll <path>   与旧 profile 对应的 Weixin.dll（默认找 C:\\Program Files\\Tencent\\Weixin\\<旧版本>\\Weixin.dll）");
    eprintln!(
        "  --out <path>       草稿输出路径（默认只打印报告不落盘；如 profiles/4.2.2.1.toml）"
    );
    eprintln!("  --version <ver>    新微信版本号（默认从新 DLL 的父目录名推断，形如 4.2.1.57）");
    eprintln!(
        "  --force            允许覆盖已存在的 --out 文件（覆盖前先确认不是现有可用 profile）"
    );
    eprintln!("  --json             以 JSON 输出完整定位报告（不写文件）");
    eprintln!();
    eprintln!("只读 PE 分析，不注入、不碰微信进程。生成的草稿永远 verified=false，需按报告末尾的分阶段验证实测。");
}

struct Args {
    new_dll: PathBuf,
    from: PathBuf,
    old_dll: Option<PathBuf>,
    out: Option<PathBuf>,
    version: Option<String>,
    force: bool,
    json: bool,
}

fn parse_args(args: &[String]) -> Result<Option<Args>, WxError> {
    let mut new_dll: Option<PathBuf> = None;
    let mut from: Option<PathBuf> = None;
    let mut old_dll = None;
    let mut out = None;
    let mut version = None;
    let mut force = false;
    let mut json = false;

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
            "--from" => from = Some(PathBuf::from(need("--from")?)),
            "--old-dll" => old_dll = Some(PathBuf::from(need("--old-dll")?)),
            "--out" => out = Some(PathBuf::from(need("--out")?)),
            "--version" => version = Some(need("--version")?),
            "--force" => force = true,
            "--json" => json = true,
            other if other.starts_with("--") => {
                return Err(WxError::Other(format!(
                    "未知选项 {other}；用 wxlink adapt --help 查看用法"
                )));
            }
            other => {
                if new_dll.is_some() {
                    return Err(WxError::Other(format!(
                        "多余的参数 {other}；wxlink adapt 只接受一个 DLL 路径"
                    )));
                }
                new_dll = Some(PathBuf::from(other));
            }
        }
        i += 1;
    }

    let Some(new_dll) = new_dll else {
        print_usage();
        return Err(WxError::Other("缺少新 Weixin.dll 路径".into()));
    };
    let Some(from) = from else {
        print_usage();
        return Err(WxError::Other("缺少 --from <旧 profile.toml>".into()));
    };
    Ok(Some(Args {
        new_dll,
        from,
        old_dll,
        out,
        version,
        force,
        json,
    }))
}

fn default_old_dll(old_version: &str) -> PathBuf {
    PathBuf::from(r"C:\Program Files\Tencent\Weixin")
        .join(old_version)
        .join("Weixin.dll")
}

/// 让报告变成终端里能逐行复核的列表。
fn print_report(
    report: &AdaptReport,
    new_meta: &Meta,
    from: &Path,
    old_dll: &Path,
    new_dll: &Path,
) {
    println!(
        "RVA 适配报告：{} → {}",
        report.old_version, report.new_version
    );
    println!("  模板 profile: {}", from.display());
    println!("  旧 DLL:       {}", old_dll.display());
    println!(
        "  新 DLL:       {}  (size={}, sha256={}...)",
        new_dll.display(),
        new_meta.dll_size,
        new_meta
            .dll_sha256
            .get(..16)
            .unwrap_or(&new_meta.dll_sha256)
    );
    println!();

    let high = report
        .fields
        .iter()
        .filter(|f| f.confidence == Confidence::High)
        .count();
    let medium = report
        .fields
        .iter()
        .filter(|f| f.confidence == Confidence::Medium)
        .count();
    let manual = report.manual().len();
    let unresolved = report.unresolved().len();
    println!(
        "字段定位：高置信 {high} / 中置信 {medium} / 需人工实测 {manual} / 未定位 {unresolved}"
    );
    println!();

    for group in ["rva", "vtable", "global", "sqlite", "struct"] {
        println!("[{group}]");
        for f in report
            .fields
            .iter()
            .filter(|f| f.field.starts_with(&format!("{group}.")))
        {
            let tag = match f.confidence {
                Confidence::High => "高",
                Confidence::Medium => "中",
                Confidence::Manual => {
                    if f.new.is_some() {
                        "手动"
                    } else {
                        "未定位"
                    }
                }
            };
            let shown = match (group, f.new) {
                ("global", Some(v)) | ("struct", Some(v)) => {
                    format!("0x{:X}（沿用旧值）", v)
                }
                (_, Some(v)) => format!("0x{:X}", v),
                (_, None) => "0（未定位）".to_string(),
            };
            println!(
                "  [{tag:>4}] {:<26} 旧 0x{:<10X} → {:<22} {}",
                f.field, f.old, shown, f.method
            );
            if !f.evidence.is_empty() {
                println!("         {}", f.evidence);
            }
            if !f.alternatives.is_empty() {
                let alts = f
                    .alternatives
                    .iter()
                    .map(|v| format!("0x{v:X}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("         候选: {alts}");
            }
        }
    }
    println!();

    if !report.warnings.is_empty() {
        println!("警告：");
        for w in &report.warnings {
            println!("  - {w}");
        }
        println!();
    }
}

fn print_verify_steps(out: Option<&Path>, version: &str) {
    println!("分阶段验证（全部通过后才把草稿里的 [global].verified 改为 true）：");
    if let Some(p) = out {
        println!("  0. 草稿已写入 {}（verified=false）", p.display());
    } else {
        println!("  0. 用 --out profiles/{version}.toml 落盘草稿（当前只打印，未写文件）");
    }
    println!(
        "  1. wxlink doctor                       确认 profile 被识别、meta 与当前 Weixin.dll 匹配"
    );
    println!("  2. wxlink discover                     注入并验证 sqlite.* 两处 RVA");
    println!("  3. wxlink sql \"contact.db\" \"SELECT 1\"  验证 SQLite 读取链路");
    println!("  4. wxlink read <会话> 5                验证消息解析（只读）");
    println!(
        "  5. wxlink send <wxid> \"test\"           验证发送链路（危险：先确认 wxid 与白名单）"
    );
    println!("  6. 把 profiles/{version}.toml 的 [global].verified 改为 true，再跑 wxlink doctor");
    println!("说明：verified=false 时 engine 的版本护栏会暂停发送与自动回复；未定位字段为 0 时严格校验也会拒绝发送。");
}

pub fn cmd_adapt(args: &[String]) -> Result<(), WxError> {
    let Some(a) = parse_args(args)? else {
        return Ok(());
    };

    if !a.new_dll.is_file() {
        return Err(WxError::Other(format!(
            "新 Weixin.dll 不存在: {}",
            a.new_dll.display()
        )));
    }
    let old = ProfileSet::load_file(&a.from)?;
    let new_version = match a.version {
        Some(v) => v,
        None => adapt::infer_version_from_path(&a.new_dll).ok_or_else(|| {
            WxError::Other(format!(
                "无法从 {} 的父目录名推断微信版本（需要形如 4.2.1.57 的目录名）；请用 --version <版本号> 指定",
                a.new_dll.display()
            ))
        })?,
    };

    let old_dll = a
        .old_dll
        .unwrap_or_else(|| default_old_dll(&old.meta.weixin_version));
    adapt::check_old_dll(&old, &old_dll)?;

    if a.new_dll
        .canonicalize()
        .ok()
        .zip(old_dll.canonicalize().ok())
        .is_some_and(|(x, y)| x == y)
    {
        eprintln!("提示：新旧 DLL 是同一个文件（自适配/校验模式），结果应与旧 profile 一致。");
    }

    let new_size = std::fs::metadata(&a.new_dll)
        .map_err(|e| WxError::Other(format!("读取 {} 元信息失败: {e}", a.new_dll.display())))?
        .len();
    let new_sha = sha256_of_file(&a.new_dll)?;
    let new_meta = Meta {
        weixin_version: new_version.clone(),
        dll_size: new_size,
        dll_sha256: new_sha,
    };

    let new_pe = PeImage::load(&a.new_dll)?;
    let old_pe = PeImage::load(&old_dll)?;
    let report = adapt::adapt_profile(&new_pe, &old_pe, &old, &new_meta);

    if a.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| WxError::Other(format!("序列化报告失败: {e}")))?;
        println!("{json}");
        return Ok(());
    }

    print_report(&report, &new_meta, &a.from, &old_dll, &a.new_dll);
    let draft = report.render_toml(&new_meta);

    if let Some(out) = &a.out {
        if out.exists() && !a.force {
            return Err(WxError::Other(format!(
                "目标 profile 已存在: {}。确认不是现有可用 profile 后加 --force 覆盖",
                out.display()
            )));
        }
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                std::fs::create_dir_all(parent).map_err(|e| WxError::Io {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
        }
        std::fs::write(out, &draft).map_err(|e| WxError::Io {
            path: out.clone(),
            source: e,
        })?;
    } else {
        println!("=== 候选 profile 草稿（未写文件）===");
        print!("{draft}");
        println!();
    }

    println!();
    print_verify_steps(a.out.as_deref(), &new_version);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_requires_dll_and_from() {
        assert!(parse_args(&v(&[])).is_err());
        assert!(parse_args(&v(&["new.dll"])).is_err());
        assert!(parse_args(&v(&["new.dll", "--from"])).is_err());
        assert!(parse_args(&v(&["new.dll", "--from", "p.toml", "--bogus"])).is_err());
        assert!(parse_args(&v(&["a.dll", "b.dll", "--from", "p.toml"])).is_err());
    }

    #[test]
    fn parse_args_reads_all_options() {
        let a = parse_args(&v(&[
            "C:\\weixin\\4.2.2.1\\Weixin.dll",
            "--from",
            "profiles\\4.2.1.57.toml",
            "--old-dll",
            "old.dll",
            "--out",
            "out.toml",
            "--version",
            "4.2.2.1",
            "--force",
            "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(a.new_dll, PathBuf::from("C:\\weixin\\4.2.2.1\\Weixin.dll"));
        assert_eq!(a.from, PathBuf::from("profiles\\4.2.1.57.toml"));
        assert_eq!(a.old_dll, Some(PathBuf::from("old.dll")));
        assert_eq!(a.out, Some(PathBuf::from("out.toml")));
        assert_eq!(a.version.as_deref(), Some("4.2.2.1"));
        assert!(a.force);
        assert!(a.json);
    }

    #[test]
    fn default_old_dll_points_at_version_dir() {
        let p = default_old_dll("4.2.1.57");
        assert!(p.ends_with("4.2.1.57\\Weixin.dll"));
        assert!(p.starts_with(r"C:\Program Files\Tencent\Weixin"));
    }
}
