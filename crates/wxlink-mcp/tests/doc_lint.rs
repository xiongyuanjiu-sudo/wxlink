//! 文档一致性检查（doc-lint）。
//!
//! # 为什么用测试而不是人工检查
//!
//! 这个项目的文档漂移过好几次：README 说「6 个工具」、GETTING-STARTED 还写着
//! `wx_watch` 和禁用 `wx_sessions`、支持的微信版本只列了旧版本、各处测试数量
//! 互相矛盾。文档写错比代码写错更难发现 —— 它不会编译失败。
//!
//! 这里把「文档里列的东西必须和仓库事实一致」变成测试：
//! - MCP 工具表覆盖 `crates/wxlink-mcp/src/tools.rs` 声明的每一个工具；
//! - README / GETTING-STARTED 列全 `profiles/*.toml` 里的微信版本；
//! - 试错案例数量与 `docs/lessons/*.md` 文件数一致；
//! - 关键文档的相对链接都能落到真实文件（不存在的文件不再被引用）。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/wxlink-mcp 应该在 workspace 下")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let p = workspace_root().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("读不到 {}: {e}", p.display()))
}

/// 从 tools.rs 源码里提取声明的 MCP 工具名（只认 `"name": "wx_..."` 字面量）。
fn declared_tools() -> Vec<String> {
    let src = include_str!("../src/tools.rs");
    let needle = "\"name\": \"";
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let Some(end) = after.find('"') else { break };
        let name = &after[..end];
        if name.starts_with("wx_") {
            out.push(name.to_string());
        }
        rest = &after[end..];
    }
    out
}

#[test]
fn mcp_docs_list_every_declared_tool() {
    let tools = declared_tools();
    assert!(!tools.is_empty(), "tools.rs 应至少声明一个 MCP 工具");
    let unique: BTreeSet<&String> = tools.iter().collect();
    assert_eq!(unique.len(), tools.len(), "工具名不能重复: {tools:?}");

    let mcp_doc = read("docs/MCP.md");
    let readme = read("README.md");
    let getting = read("GETTING-STARTED.md");
    let count = tools.len();
    assert!(
        mcp_doc.contains(&format!("## 工具表（全部 {count} 个）")),
        "docs/MCP.md 工具表标题的数量与源码声明的 {count} 个不一致"
    );
    assert!(
        readme.contains(&format!("## 已实现的 {count} 个 MCP 工具")),
        "README.md 工具章节标题的数量与源码声明的 {count} 个不一致"
    );
    assert!(
        getting.contains(&format!("## MCP 工具一览（{count} 个）")),
        "GETTING-STARTED.md 工具标题的数量与源码声明的 {count} 个不一致"
    );
    for t in &tools {
        let quoted = format!("`{t}`");
        assert!(mcp_doc.contains(&quoted), "docs/MCP.md 漏了工具 {t}");
        assert!(
            readme.contains(&quoted),
            "README.md 工具表漏了 {t}（当前说明的工具数必须等于实际声明数）"
        );
        assert!(
            getting.contains(&quoted),
            "GETTING-STARTED.md 工具一览漏了 {t}"
        );
    }

    // 已移除的阻塞式工具不能再被当成可用工具列在快速开始里。
    let getting_tools_section = getting
        .split("## MCP 工具一览")
        .nth(1)
        .and_then(|s| s.split("## 命令行完整用法").next())
        .unwrap_or("");
    assert!(
        !getting_tools_section.contains("| `wx_watch` |"),
        "GETTING-STARTED 工具表还在列已移除的 wx_watch"
    );
    assert!(
        getting.contains("替代已移除的阻塞式 `wx_watch`") || getting.contains("移除"),
        "需要说明 wx_watch 已被 wx_watch_start 取代"
    );
}

#[test]
fn docs_index_covers_every_topic_and_project_entry() {
    let index = read("docs/README.md");
    let docs_dir = workspace_root().join("docs");
    for entry in std::fs::read_dir(&docs_dir).expect("读 docs 目录") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|x| x.to_str()) != Some("md") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if name == "README.md" {
            continue;
        }
        assert!(
            index.contains(&format!("]({name})")),
            "docs/README.md 文档索引漏了顶层专题 {name}"
        );
    }
    // 根目录面向维护者的入口也要能在索引里找到；只检查文件实际存在且被链接。
    for name in [
        "ARCHITECTURE.md",
        "DESIGN.md",
        "ROADMAP.md",
        "GETTING-STARTED.md",
        "AGENTS.md",
        "PROJECT-STATE.md",
    ] {
        assert!(
            index.contains(&format!("](../{name})")),
            "docs/README.md 项目级入口漏了 {name}"
        );
    }
}

#[test]
fn project_state_current_snapshot_matches_workspace() {
    let manifest = read("Cargo.toml");
    let members = manifest
        .split("members = [")
        .nth(1)
        .and_then(|s| s.split(']').next())
        .expect("Cargo.toml 应有 workspace.members");
    let crate_count = members
        .lines()
        .filter(|line| line.trim_start().starts_with("\"crates/"))
        .count();
    let state = read("PROJECT-STATE.md");
    let current = state
        .split("**当前快照（截至 M21）：**")
        .nth(1)
        .and_then(|s| s.split("## 工程进度").next())
        .expect("PROJECT-STATE.md 顶部应有当前快照");
    assert!(
        current.contains(&format!("workspace 共 **{crate_count} 个 crate**")),
        "PROJECT-STATE.md 顶部 crate 数与 Cargo.toml 的 {crate_count} 个不一致"
    );
    let tool_count = declared_tools().len();
    assert!(
        current.contains(&format!("声明 **{tool_count} 个 MCP 工具**")),
        "PROJECT-STATE.md 顶部 MCP 工具数与源码的 {tool_count} 个不一致"
    );
    let arch = read("ARCHITECTURE.md");
    assert!(
        arch.contains(&format!("## 代码分层（{crate_count} 个 crate")),
        "ARCHITECTURE.md 的 crate 数标题与 Cargo.toml 的 {crate_count} 个不一致"
    );
}

#[test]
fn docs_cover_every_profile_version() {
    let profiles_dir = workspace_root().join("profiles");
    let mut versions = Vec::new();
    for entry in std::fs::read_dir(&profiles_dir).expect("读 profiles 目录") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let v = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("weixin_version"))
            .and_then(|rest| rest.split('"').nth(1))
            .unwrap_or_else(|| panic!("{} 里没有 weixin_version", path.display()))
            .to_string();
        versions.push(v);
    }
    versions.sort();
    assert!(
        versions.len() >= 4,
        "profiles/ 里至少应包含 4 个版本: {versions:?}"
    );

    let readme = read("README.md");
    let getting = read("GETTING-STARTED.md");
    let supported_line = readme
        .lines()
        .find(|l| l.contains("支持的微信版本"))
        .unwrap_or("");
    for v in &versions {
        assert!(
            supported_line.contains(v.as_str()),
            "README.md 支持版本行漏了 profile {v}: {supported_line}"
        );
        assert!(
            getting.contains(v.as_str()),
            "GETTING-STARTED.md 前提/版本说明漏了 profile {v}"
        );
    }
}

#[test]
fn lesson_counts_match_lesson_files() {
    let lessons_dir = workspace_root().join("docs/lessons");
    let count = std::fs::read_dir(&lessons_dir)
        .expect("读 docs/lessons")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("md"))
        .count();
    assert!(count > 0, "lessons 目录不应该为空");

    let docs_readme = read("docs/README.md");
    assert!(
        docs_readme.contains(&format!("{count} 个案例")),
        "docs/README.md 里的案例总数与 docs/lessons/ 的 {count} 篇不一致"
    );
    let lessons = read("docs/LESSONS.md");
    assert!(
        lessons.contains(&format!("共 {count} 篇")),
        "docs/LESSONS.md 里的篇数与 docs/lessons/ 的 {count} 篇不一致"
    );
    let agents = read("AGENTS.md");
    assert!(
        agents.contains(&format!("{count} 个案例")),
        "AGENTS.md 里的案例数与 docs/lessons/ 的 {count} 篇不一致"
    );
}

fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[test]
fn compat_matrix_matches_profiles() {
    let profiles_dir = workspace_root().join("profiles");
    let matrix = read("RVA-ADAPTATION.md");
    let matrix_section = matrix
        .split("## 版本兼容矩阵")
        .nth(1)
        .expect("RVA-ADAPTATION.md 缺少「版本兼容矩阵」一节");
    let mut checked = 0usize;
    for entry in std::fs::read_dir(&profiles_dir).expect("读 profiles 目录") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let mut version = String::new();
        let mut size = 0u64;
        let mut sha = String::new();
        let mut verified = None;
        let mut in_global = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                in_global = t == "[global]";
                continue;
            }
            if let Some(v) = t.strip_prefix("weixin_version") {
                version = v.split('"').nth(1).unwrap_or("").to_string();
            } else if let Some(v) = t.strip_prefix("dll_size") {
                size = v.trim_start_matches([' ', '=']).trim().parse().unwrap_or(0);
            } else if let Some(v) = t.strip_prefix("dll_sha256") {
                sha = v.split('"').nth(1).unwrap_or("").to_string();
            } else if in_global && t.starts_with("verified") {
                verified = Some(t.ends_with("true"));
            }
        }
        assert!(
            !version.is_empty(),
            "{} 缺少 weixin_version",
            path.display()
        );
        assert!(
            size > 0 && sha.len() == 64,
            "{} meta 不完整",
            path.display()
        );
        let verified =
            verified.unwrap_or_else(|| panic!("{} 缺少 [global].verified", path.display()));

        let row = matrix_section
            .lines()
            .find(|l| l.starts_with(&format!("| {version} |")))
            .unwrap_or_else(|| panic!("版本兼容矩阵缺少 {version} 一行"));
        assert!(
            row.contains(&format!("`profiles/{version}.toml`")),
            "{version} 行 profile 路径不对: {row}"
        );
        assert!(
            row.contains(&grouped(size)),
            "{version} 行 DLL 大小与 profile 不一致（期望 {}）: {row}",
            grouped(size)
        );
        assert!(
            row.contains(&sha[..12].to_uppercase()),
            "{version} 行 SHA256 前 12 位与 profile 不一致: {row}"
        );
        let marker = if verified { "✅ true" } else { "❌ false" };
        assert!(
            row.contains(marker),
            "{version} 行 verified 标记与 profile 不一致（期望 {marker}）: {row}"
        );
        checked += 1;
    }
    assert!(checked >= 4, "版本兼容矩阵只覆盖了 {checked} 个 profile");
}

#[test]
fn release_runbook_matches_ci_and_cli() {
    let release = read("docs/RELEASE.md");
    for needle in [
        "build.bat fmt",
        "build.bat clippy",
        "build.bat check",
        "build.bat test",
        "build.bat deny",
        "wxlink checksums",
        "signtool sign",
        "/Brepro",
        "/DEBUG:NONE",
        "--remap-path-prefix",
    ] {
        assert!(
            release.contains(needle),
            "docs/RELEASE.md 缺少发布流程关键字 `{needle}`（runbook 与工具/CI 漂移了）"
        );
    }
    assert!(
        read("README.md").contains("docs/RELEASE.md"),
        "README.md 没有链接 docs/RELEASE.md"
    );
    assert!(
        read("docs/README.md").contains("](RELEASE.md)"),
        "docs/README.md 文档索引漏了 RELEASE.md"
    );

    let ci = read(".github/workflows/ci.yml");
    let pin = read("rust-toolchain.toml");
    let channel = pin
        .lines()
        .find_map(|line| line.strip_prefix("channel = "))
        .unwrap();
    assert!(
        release.contains(channel.trim_matches('"')),
        "发布说明的 Rust 版本需要更新"
    );
    for needle in [
        "run: ./dev.ps1 setup",
        "run: ./ci.ps1",
        "rust-toolchain.toml",
    ] {
        assert!(
            ci.contains(needle),
            ".github/workflows/ci.yml 缺少 `{needle}`（与 docs/RELEASE.md 漂移了）"
        );
    }
    let local_ci = read("ci.ps1");
    for needle in [
        "build.bat",
        "'fmt'",
        "'clippy'",
        "'test'",
        "'deny'",
        "'--frozen'",
        "'--offline'",
    ] {
        assert!(
            local_ci.contains(needle),
            "ci.ps1 与 CI 步骤不一致：缺少 {needle}"
        );
    }
    // 防止 README.md Mermaid 架构图里的 MCP 工具计数随新增工具静默漂移。
    let readme = read("README.md");
    let expected_tool_count = declared_tools().len();
    let mermaid_marker = format!("wxlink-mcp ({expected_tool_count} 工具)");
    assert!(
        readme.contains(&mermaid_marker),
        "README.md Mermaid 图中的 MCP 工具数漂移了，预期包含 `{mermaid_marker}`"
    );
    for needle in ["'wxlink-gui'", "'--features'", "'screenshot'"] {
        assert!(
            local_ci.contains(needle),
            "ci.ps1 缺少截图 GUI Clippy 参数 {needle}（screenshot Clippy 步骤不得删除）"
        );
    }
    let deny = read("deny.toml");
    for section in ["[advisories]", "[licenses]", "[bans]", "[sources]"] {
        assert!(deny.contains(section), "deny.toml 缺少 {section}");
    }
}

/// 提取 Markdown 行内链接 `](...)` 的目标，跳过围栏代码块（``` / ~~~）内的示例文本。
/// 支持 `](<含 空格的路径.md>)` 尖括号写法：先取 `<` 到 `>` 之间的完整内容，避免把内部空格截断。
fn extract_link_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(idx) = rest.find("](") {
            let after = &rest[idx + 2..];
            if let Some(inner) = after.strip_prefix('<') {
                let Some(end) = inner.find('>') else { break };
                targets.push(inner[..end].trim().to_string());
                rest = &inner[end + 1..];
            } else {
                let Some(end) = after.find(')') else { break };
                targets.push(after[..end].trim().to_string());
                rest = &after[end..];
            }
        }
    }
    targets
}

#[test]
fn docs_relative_links_resolve() {
    let root = workspace_root();
    let mut files = Vec::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() && (dir != root || entry.file_name() == "docs") {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|x| x == "md") {
                files.push(path);
            }
        }
    }

    let mut broken = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for target in extract_link_targets(&text) {
            // 尖括号内的目标已由 extract_link_targets 剥去 < >，这里只按内容特征跳过模板/外链。
            if target.is_empty()
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with('#')
                || target.starts_with("mailto:")
                || target.contains(['{', '}', '*'])
                || target.contains(":\\")
            {
                continue;
            }
            let path_part = target
                .split('#')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            if path_part.is_empty() {
                continue;
            }
            let base = file.parent().unwrap_or(&root);
            // Markdown 链接可能带 title（"path" "title"），这里只取第一段。
            let path_part = path_part.split_whitespace().next().unwrap_or(path_part);
            let resolved = base.join(path_part);
            if !resolved.exists() {
                broken.push(format!(
                    "{} -> {target}",
                    file.strip_prefix(&root).unwrap_or(file).display()
                ));
            }
        }
    }
    assert!(
        broken.is_empty(),
        "以下相对链接指向不存在的文件:\n{}",
        broken.join("\n")
    );
}

#[test]
fn ps1_scripts_with_non_ascii_have_utf8_bom() {
    // Windows PowerShell 5.1 对无 BOM 的 .ps1 按系统 ANSI（中文系统为 GBK）解码，
    // UTF-8 中文会被按 GBK 双字节错位组合，吞掉紧随其后的 ASCII 引号/括号导致语法错误。
    let root = workspace_root();
    let mut scripts = vec![root.join("ci.ps1"), root.join("dev.ps1")];
    for entry in std::fs::read_dir(root.join("scripts")).expect("读 scripts 目录") {
        let path = entry.expect("读 scripts 目录项").path();
        if path.extension().is_some_and(|ext| ext == "ps1") {
            scripts.push(path);
        }
    }
    for path in scripts {
        let bytes =
            std::fs::read(&path).unwrap_or_else(|e| panic!("读不到 {}: {e}", path.display()));
        if bytes.iter().any(|b| *b > 127) {
            assert!(
                bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
                "{} 含非 ASCII 字节，必须带 UTF-8 BOM 供 PowerShell 5.1 解码",
                path.display()
            );
        }
    }
}

#[test]
fn extract_link_targets_handles_fences_angles_and_anchors() {
    let fence = "```";
    let sample = format!(
        "[外链](https://example.com/a) 与 [本地](README.md)\n\
         {fence}markdown\n[代码块内链接](no-such-fenced-file.md)\n{fence}\n\
         ~~~\n[波浪围栏](also-missing-tilde.md)\n~~~\n\
         [尖括号带空格](<a b.md>)\n\
         [带锚点](docs/RELEASE.md#可复现构建)\n"
    );
    let targets = extract_link_targets(&sample);
    assert_eq!(
        targets,
        vec![
            "https://example.com/a",
            "README.md",
            "a b.md",
            "docs/RELEASE.md#可复现构建",
        ]
    );
    assert!(
        !targets
            .iter()
            .any(|t| t.contains("no-such") || t.contains("also-missing")),
        "围栏代码块内的链接不能被提取: {targets:?}"
    );

    // 带 # 锚点的链接剥掉锚点后必须落到仓库真实文件上。
    let last = targets.last().expect("应提取到最后一个带锚点链接");
    let path_part = last.split('#').next().unwrap_or("");
    assert_eq!(path_part, "docs/RELEASE.md");
    assert!(
        workspace_root().join(path_part).is_file(),
        "带锚点链接对应的文件必须真实存在: {path_part}"
    );
}
