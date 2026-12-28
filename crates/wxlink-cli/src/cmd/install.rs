//! `wxlink install` —— 把程序产物部署到独立程序目录，并初始化独立数据目录与 MCP 配置。
//!
//! 目录边界：
//! - 程序默认装在 `%LOCALAPPDATA%\Programs\WxLink`；
//! - 用户配置、状态、档案库、备份默认放在 `%LOCALAPPDATA%\WxLink`（可用 `--data-dir` 指定）；
//! - 两个目录不允许相同或互相嵌套，卸载/覆盖程序目录不会碰用户数据。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use wxlink_core::WxError;

use super::atomic_file::replace_file;

const USAGE: &str =
    "用法: wxlink install [--dest <程序目录>] [--data-dir <数据目录>] [--force] [--json]

默认程序目录: %LOCALAPPDATA%\\Programs\\WxLink
默认数据目录: %LOCALAPPDATA%\\WxLink（便携标记或 WXLINK_DATA_DIR 存在时按路径层规则）
程序目录与数据目录不能相同或互相嵌套；已有配置永不被覆盖。";

/// 安装所需的全部产物（release 目录里应有的文件）。
pub const NEEDED: &[&str] = &[
    "wxlink.exe",
    "wxlink-engine.exe",
    "wxlink-ctl.exe",
    "wxlink-mcp.exe",
    "wxlink-bot.exe",
    "wxlink-gui.exe",
    "wxlink_payload.dll",
    "inject.exe",
];

const INSTALL_MANIFEST: &str = ".wxlink-install.json";

pub fn default_dest() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(p) => PathBuf::from(p).join("Programs").join("WxLink"),
        None => PathBuf::from("wxlink-app"),
    }
}

fn source_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub program_dir: String,
    pub data_dir: String,
    pub config_file: String,
    pub config_created: bool,
    pub files_installed: usize,
    pub stale_removed: usize,
    pub mcp_config: String,
    pub warnings: Vec<String>,
}

struct CleanGuard(PathBuf);

impl Drop for CleanGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct InstallManifest {
    version: u32,
    data_dir: String,
    files: Vec<String>,
}

pub(crate) fn path_key(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut s = abs.to_string_lossy().replace('\\', "/");
    while s.ends_with('/') && s.len() > 1 {
        s.pop();
    }
    s.to_ascii_lowercase()
}

fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

fn is_within(child: &Path, parent: &Path) -> bool {
    let child_key = path_key(child);
    let parent_key = path_key(parent);
    child_key.len() > parent_key.len()
        && child_key.starts_with(&parent_key)
        && child_key.as_bytes().get(parent_key.len()) == Some(&b'/')
}

fn ensure_separate_dirs(dest: &Path, data_root: &Path) -> Result<(), String> {
    if same_path(dest, data_root) || is_within(dest, data_root) || is_within(data_root, dest) {
        return Err(format!(
            "程序目录与数据目录必须分开（不能相同或互相嵌套）：程序={}，数据={}",
            dest.display(),
            data_root.display()
        ));
    }
    for marker in [
        "config/bot-config.toml",
        "backups",
        "catalog",
        ".wxlink-install.json.tmp",
    ] {
        if dest.join(marker).exists() && marker != ".wxlink-install.json.tmp" {
            return Err(format!(
                "目标目录看起来像数据目录（含 {marker}），拒绝把程序装进去：{}",
                dest.display()
            ));
        }
    }
    Ok(())
}

fn safe_relative(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn copy_checked(from: &Path, to: &Path) -> Result<(), WxError> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| WxError::Other(format!("创建目录 {} 失败: {e}", parent.display())))?;
    }
    fs::copy(from, to).map_err(|e| {
        WxError::Other(format!(
            "复制 {} → {} 失败: {e}",
            from.display(),
            to.display()
        ))
    })?;
    let a = fs::metadata(from)
        .map_err(|e| WxError::Other(e.to_string()))?
        .len();
    let b = fs::metadata(to)
        .map_err(|e| WxError::Other(e.to_string()))?
        .len();
    if a != b {
        return Err(WxError::Other(format!(
            "复制后大小不一致（{a} != {b}）：{}",
            to.display()
        )));
    }
    Ok(())
}

fn collect_payload_files(
    src: &Path,
    profiles_src: Option<&Path>,
) -> Result<BTreeSet<String>, WxError> {
    let missing: Vec<&str> = NEEDED
        .iter()
        .copied()
        .filter(|f| !src.join(f).is_file())
        .collect();
    if !missing.is_empty() {
        return Err(WxError::Other(format!(
            "缺少产物: {}；请先用 build.bat build --release --workspace 构建",
            missing.join(", ")
        )));
    }
    let mut files: BTreeSet<String> = NEEDED.iter().map(|s| s.to_string()).collect();
    files.insert("tools/inject.exe".to_string());
    if let Some(prof) = profiles_src.filter(|p| p.is_dir()) {
        let mut entries: Vec<_> = fs::read_dir(prof)
            .map_err(|e| WxError::Other(format!("读取 profiles 失败: {e}")))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        entries.sort();
        for p in entries {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                files.insert(format!("profiles/{name}"));
            }
        }
    }
    files.insert("mcp-config.json".to_string());
    Ok(files)
}

fn write_mcp_config_file(path: &Path, data_root: &Path) -> Result<(), WxError> {
    let value = serde_json::json!({
        "mcpServers": {
            "wxlink": {
                "command": path.parent().unwrap_or_else(|| Path::new(".")).join("wxlink-mcp.exe").to_string_lossy(),
                "args": [],
                "env": { "WXLINK_DATA_DIR": data_root.to_string_lossy() }
            }
        }
    });
    let text = serde_json::to_string_pretty(&value)
        .map_err(|e| WxError::Other(format!("生成 MCP 配置失败: {e}")))?;
    fs::write(path, text).map_err(|e| WxError::Other(format!("写 mcp-config.json 失败: {e}")))
}

fn production_validate(bin: &Path, data_root: &Path) -> Result<(), String> {
    // 只跑纯路径体检，不探测微信进程、不读配置正文、不注入。
    let output = Command::new(bin)
        .arg("doctor")
        .arg("--paths-only")
        .arg("--data-dir")
        .arg(data_root)
        .arg("--json")
        .env_remove("WXLINK_TEST_PIPE")
        .output()
        .map_err(|e| format!("无法运行安装产物自检 {}: {e}", bin.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let tail: String = stdout.chars().take(400).collect();
        Err(format!(
            "安装产物自检退出码 {:?}：{}",
            output.status.code(),
            tail.trim()
        ))
    }
}

fn install_from_source(
    src: &Path,
    dest: &Path,
    data_root: &Path,
    profiles_src: Option<&Path>,
    force: bool,
    validate: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Result<InstallReport, WxError> {
    #[cfg(not(test))]
    let lifecycle =
        |dir: &Path, root: &Path| super::install_lifecycle::real_stop_running(dir, root);
    #[cfg(test)]
    let lifecycle = |_: &Path, _: &Path| Ok(None);
    install_from_source_with_lifecycle(
        src,
        dest,
        data_root,
        profiles_src,
        force,
        validate,
        &lifecycle,
    )
}

fn install_from_source_with_lifecycle(
    src: &Path,
    dest: &Path,
    data_root: &Path,
    profiles_src: Option<&Path>,
    force: bool,
    validate: &dyn Fn(&Path, &Path) -> Result<(), String>,
    lifecycle: &dyn super::install_lifecycle::EngineLifecycle,
) -> Result<InstallReport, WxError> {
    let dest =
        std::path::absolute(dest).map_err(|e| WxError::Other(format!("解析程序目录失败: {e}")))?;
    let data_root = std::path::absolute(data_root)
        .map_err(|e| WxError::Other(format!("解析数据目录失败: {e}")))?;
    ensure_separate_dirs(&dest, &data_root).map_err(WxError::Other)?;

    let manifest_path = dest.join(INSTALL_MANIFEST);
    let previous: Vec<String> = if manifest_path.is_file() {
        fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|t| serde_json::from_str::<InstallManifest>(&t).ok())
            .map(|m| m.files)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if dest.exists() && !force {
        let has_program = dest.join("wxlink.exe").is_file() || !previous.is_empty();
        if has_program {
            return Err(WxError::Other(format!(
                "目标程序目录已有 WxLink 安装；升级请加 --force：{}",
                dest.display()
            )));
        }
    }

    let files = collect_payload_files(src, profiles_src)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| WxError::Other(format!("创建父目录 {} 失败: {e}", parent.display())))?;
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stage = parent.join(format!(
        ".wxlink-install-stage-{}-{seq}",
        std::process::id()
    ));
    if stage.exists() {
        fs::remove_dir_all(&stage)
            .map_err(|e| WxError::Other(format!("清理旧暂存目录失败: {e}")))?;
    }
    fs::create_dir_all(&stage).map_err(|e| WxError::Other(format!("创建暂存目录失败: {e}")))?;
    let _guard = CleanGuard(stage.clone());
    let payload = stage.join("payload");

    // 1. 在暂存区完整组装并验证，绝不边验证边改正式目录或用户数据根。
    for rel in &files {
        if rel == "mcp-config.json" {
            continue;
        }
        let from = if rel == "tools/inject.exe" {
            src.join("inject.exe")
        } else if let Some(name) = rel.strip_prefix("profiles/") {
            let prof_root = profiles_src
                .ok_or_else(|| WxError::Other("内部错误：profiles 文件缺少来源目录".into()))?;
            prof_root.join(name)
        } else {
            src.join(rel)
        };
        copy_checked(&from, &payload.join(rel))?;
    }
    write_mcp_config_file(&payload.join("mcp-config.json"), &data_root)?;
    let self_check_data = stage.join("self-check-data");
    wxlink_paths::init_runtime_root(&self_check_data).map_err(WxError::Other)?;
    validate(&payload.join("wxlink.exe"), &self_check_data)
        .map_err(|e| WxError::Other(format!("安装前自检未通过，正式目录未做任何改动：{e}")))?;

    // 2. 初始化数据目录（幂等；已有配置绝不覆盖）。
    let config_created = wxlink_paths::init_runtime_root(&data_root).map_err(WxError::Other)?;

    // 2b. 若在 force 覆盖前目标程序目录的 engine 正在运行，先经 Shutdown 协议礼貌退场。
    //     守卫存活至替换结束：成功则拉起新 engine，失败/提前返回则自动恢复旧 engine。
    let stopped_engine = lifecycle
        .stop_running(&dest, &data_root)
        .map_err(WxError::Other)?;

    // 3. 逐文件原子替换 + 陈旧清理 + 发布清单作为一个提交步骤：任一步失败都必须在
    //    CleanGuard 与 InstallEngineGuard Drop 之前同步回滚，否则引擎会重启半新半旧目录。
    fs::create_dir_all(&dest)
        .map_err(|e| WxError::Other(format!("创建程序目录 {} 失败: {e}", dest.display())))?;
    let mut replaced: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let commit_result =
        commit_install_step(&dest, &stage, &data_root, &files, &previous, &mut replaced);

    let (stale_removed, mut warnings) = match commit_result {
        Ok(v) => v,
        Err(e) => {
            let rollback_failures = rollback_files(&replaced);
            let msg = install_failure_message(&e.to_string(), &rollback_failures);
            return Err(WxError::Other(msg));
        }
    };

    if let Some(guard) = stopped_engine {
        if let Err(e) = guard.restart() {
            warnings.push(format!(
                "安装已完成，但后台 engine 自动重启失败：{e}（重开 GUI 或稍后访问会自动拉起）"
            ));
        }
    }

    Ok(InstallReport {
        program_dir: dest.display().to_string(),
        config_file: data_root
            .join("config/bot-config.toml")
            .display()
            .to_string(),
        mcp_config: dest.join("mcp-config.json").display().to_string(),
        data_dir: data_root.display().to_string(),
        config_created,
        files_installed: files.len(),
        stale_removed,
        warnings,
    })
}

/// 逐文件原子替换 → 陈旧残留清理 → 写入并发布安装清单。任何一步失败由调用方立即回滚。
fn commit_install_step(
    dest: &Path,
    stage: &Path,
    data_root: &Path,
    files: &BTreeSet<String>,
    previous: &[String],
    replaced: &mut Vec<(PathBuf, Option<PathBuf>)>,
) -> Result<(usize, Vec<String>), WxError> {
    let payload = stage.join("payload");
    let backup = stage.join("backup");
    let manifest_path = dest.join(INSTALL_MANIFEST);
    for rel in files {
        let dst = dest.join(rel);
        let tmp = dst.with_file_name(format!(
            ".{}.installing-{}",
            dst.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        let write_result = if rel.ends_with("mcp-config.json") {
            write_mcp_config_file(&tmp, data_root)
        } else {
            copy_checked(&payload.join(rel), &tmp)
        };
        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        let backup_path = backup.join(rel);
        let had_old = dst.exists();
        if had_old {
            if let Err(e) = copy_checked(&dst, &backup_path) {
                let _ = fs::remove_file(&tmp);
                return Err(WxError::Other(format!("备份待替换旧文件失败，已中止: {e}")));
            }
        }
        if let Err(e) = replace_file(&tmp, &dst) {
            let _ = fs::remove_file(&tmp);
            return Err(WxError::Other(format!(
                "替换 {} 失败（文件可能正被运行中的 wxlink 占用，请先退出后重试）：{e}",
                dst.display()
            )));
        }
        // 只有原子替换真正成功才登记回滚项：未改动的文件不能进回滚列表被冤枉覆盖/删除。
        replaced.push((dst.clone(), if had_old { Some(backup_path) } else { None }));
    }

    // 4. 清理上一代安装清单里有、这一代已不用的程序文件；不碰清单外的任何文件。
    //    删除前先备份并登记回滚项，避免清单发布失败后旧版残留文件永久丢失。
    let new_set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut stale_removed = 0usize;
    let mut warnings = Vec::new();
    for old in previous {
        if !safe_relative(old) || new_set.contains(old.as_str()) {
            continue;
        }
        let p = dest.join(old);
        if p.is_file() {
            // stale 不在 new_set 中，backup.join(old) 不会与本轮文件备份冲突。
            let stale_bak = backup.join(old);
            if let Err(e) = copy_checked(&p, &stale_bak) {
                warnings.push(format!("旧文件备份失败，保留未清理 {}: {e}", p.display()));
                continue;
            }
            match fs::remove_file(&p) {
                Ok(()) => {
                    stale_removed += 1;
                    replaced.push((p, Some(stale_bak)));
                }
                Err(e) => warnings.push(format!("旧文件未能清理 {}: {e}", p.display())),
            }
        }
    }

    let manifest = InstallManifest {
        version: 1,
        data_dir: data_root.display().to_string(),
        files: files.iter().cloned().collect(),
    };
    let manifest_text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| WxError::Other(format!("序列化安装清单失败: {e}")))?;
    let manifest_tmp = dest.join(format!(".install-manifest-{}.tmp", std::process::id()));
    if let Err(e) = fs::write(&manifest_tmp, manifest_text) {
        // 只尝试 remove_file：若同名路径是外部预建目录，绝不能 remove_dir_all 误删用户内容。
        let _ = fs::remove_file(&manifest_tmp);
        return Err(WxError::Other(format!("写安装清单失败: {e}")));
    }
    if let Err(e) = replace_file(&manifest_tmp, &manifest_path) {
        let _ = fs::remove_file(&manifest_tmp);
        return Err(WxError::Other(format!("发布安装清单失败: {e}")));
    }
    Ok((stale_removed, warnings))
}

fn install_failure_message(original: &str, rollback_failures: &[String]) -> String {
    if rollback_failures.is_empty() {
        format!("{original}；已回滚已替换文件")
    } else {
        format!(
            "安装失败且部分文件回滚未完成，请重新安装；原始错误：{original}；回滚失败详情：{}",
            rollback_failures.join("；")
        )
    }
}

/// 逆序恢复已替换/新增/删除的文件，返回回滚失败详情列表（空列表才代表全部回滚成功）。
/// 恢复旧文件必须先复制到目标同目录临时文件再原子替换，不能原地 fs::copy 截断目标。
fn rollback_files(replaced: &[(PathBuf, Option<PathBuf>)]) -> Vec<String> {
    let mut failures = Vec::new();
    for (idx, (dst, backup)) in replaced.iter().rev().enumerate() {
        match backup {
            Some(bak) => {
                let tmp = dst.with_file_name(format!(
                    ".{}.rollback-{}-{idx}",
                    dst.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                    std::process::id()
                ));
                let _ = fs::remove_file(&tmp);
                if let Err(e) = copy_checked(bak, &tmp) {
                    let _ = fs::remove_file(&tmp);
                    failures.push(format!(
                        "恢复 {} 失败（备份 {} 写入同目录临时文件失败）: {e}",
                        dst.display(),
                        bak.display()
                    ));
                    continue;
                }
                if let Err(e) = replace_file(&tmp, dst) {
                    let _ = fs::remove_file(&tmp);
                    failures.push(format!("恢复 {} 原子替换失败: {e}", dst.display()));
                }
            }
            None => match fs::remove_file(dst) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => failures.push(format!("删除本次新增文件 {} 失败: {e}", dst.display())),
            },
        }
    }
    failures
}

pub fn cmd_install(args: &[String]) -> Result<(), WxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut dest: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut force = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" | "-f" => {
                force = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--dest" | "-d" | "--data-dir" => {
                let flag = &args[i];
                let value = args
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"));
                let Some(value) = value else {
                    return Err(WxError::Other(format!("{flag} 缺少路径\n{USAGE}")));
                };
                if flag == "--data-dir" {
                    data_dir = Some(PathBuf::from(value));
                } else {
                    dest = Some(PathBuf::from(value));
                }
                i += 2;
            }
            other => {
                return Err(WxError::Other(format!("未知参数: {other}\n{USAGE}")));
            }
        }
    }

    let dest = dest.unwrap_or_else(default_dest);
    let data_root = match data_dir {
        Some(d) => d,
        None => wxlink_paths::resolve(None)
            .map(|(_, root)| root)
            .map_err(WxError::Other)?,
    };
    let src = source_dir();
    let profiles = find_profiles_dir();
    let report = install_from_source(
        &src,
        &dest,
        &data_root,
        profiles.as_deref(),
        force,
        &production_validate,
    )?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|e| WxError::Other(format!("输出 JSON 失败: {e}")))?
        );
        return Ok(());
    }
    println!("安装完成");
    println!("  程序目录:   {}", report.program_dir);
    println!("  数据目录:   {}", report.data_dir);
    println!(
        "  配置文件:   {}（{}）",
        report.config_file,
        if report.config_created {
            "已创建安全默认配置"
        } else {
            "保留已有配置"
        }
    );
    println!(
        "  程序文件:   {} 个（清理旧版残留 {} 个）",
        report.files_installed, report.stale_removed
    );
    println!("  MCP 配置:   {}", report.mcp_config);
    println!("  自检:       doctor --paths-only 通过（未探测微信）");
    for w in &report.warnings {
        println!("  ! {w}");
    }
    println!("\n使用提示：默认不带参数启动程序会使用上述数据目录；纯离线查看请使用不带 host 功能的离线版本。");
    Ok(())
}

/// 从当前 exe 往上找仓库根的 profiles/ 目录（开发形态），安装后则以同级 profiles/ 为准。
fn find_profiles_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("profiles");
            if local.is_dir() {
                return Some(local);
            }
        }
    }
    let mut cur = source_dir().parent().map(|p| p.to_path_buf());
    while let Some(d) = cur {
        let cand = d.join("profiles");
        if cand.is_dir() {
            return Some(cand);
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("wxlink-install-test-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fake_source(root: &Path) -> (PathBuf, PathBuf) {
        let src = root.join("src");
        let prof = root.join("src-profiles");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&prof).unwrap();
        for name in NEEDED {
            fs::write(src.join(name), format!("binary:{name}:v1")).unwrap();
        }
        fs::write(prof.join("4.2.1.57.toml"), b"profile fixture").unwrap();
        (src, prof)
    }

    #[test]
    fn install_and_upgrade_keep_program_and_data_separate() {
        let tmp = Temp::new();
        let (src, prof) = fake_source(&tmp.0);
        let dest = tmp.0.join("Programs/WxLink");
        let data = tmp.0.join("Data/WxLink");
        let ok_validate = |_: &Path, _: &Path| Ok(());

        let r1 = install_from_source(&src, &dest, &data, Some(&prof), false, &ok_validate).unwrap();
        assert!(r1.config_created);
        assert!(dest.join("wxlink.exe").is_file());
        assert!(dest.join("tools/inject.exe").is_file());
        assert!(!dest.join("config").exists());
        assert!(!dest.join("data").exists());
        assert!(data.join("data").is_dir());
        let mcp_text = fs::read_to_string(dest.join("mcp-config.json")).unwrap();
        assert!(mcp_text.contains("WXLINK_DATA_DIR"));

        // 不加 --force 拒绝覆盖已有安装。
        assert!(install_from_source(&src, &dest, &data, Some(&prof), false, &ok_validate).is_err());

        // 用户改配置、往程序目录放自己的笔记、旧清单里放一个将来会废弃的文件。
        let user_cfg = "# 用户自己的配置\n".to_string();
        fs::write(data.join("config/bot-config.toml"), &user_cfg).unwrap();
        fs::write(dest.join("my-notes.txt"), b"keep me").unwrap();
        // 人为构造一个带废弃文件的旧安装清单，验证只删清单内的旧程序文件。
        let old_manifest = serde_json::json!({
            "version": 1, "data_dir": data.display().to_string(), "files": ["legacy-helper.exe"]
        });
        fs::write(dest.join("legacy-helper.exe"), b"old").unwrap();
        fs::write(
            manifest_path_for(&dest),
            serde_json::to_vec(&old_manifest).unwrap(),
        )
        .unwrap();

        fs::write(src.join("wxlink.exe"), b"binary:wxlink.exe:v2").unwrap();
        let r2 = install_from_source(&src, &dest, &data, Some(&prof), true, &ok_validate).unwrap();
        assert!(!r2.config_created);
        assert_eq!(
            fs::read(dest.join("wxlink.exe")).unwrap(),
            b"binary:wxlink.exe:v2"
        );
        assert_eq!(
            fs::read_to_string(data.join("config/bot-config.toml")).unwrap(),
            user_cfg
        );
        assert_eq!(fs::read(dest.join("my-notes.txt")).unwrap(), b"keep me");
        assert!(!dest.join("legacy-helper.exe").exists());
        assert_eq!(r2.stale_removed, 1);
    }

    fn manifest_path_for(dest: &Path) -> PathBuf {
        dest.join(INSTALL_MANIFEST)
    }

    #[test]
    fn failed_validation_leaves_existing_install_untouched() {
        let tmp = Temp::new();
        let (src, prof) = fake_source(&tmp.0);
        let dest = tmp.0.join("app");
        let data = tmp.0.join("data-root");
        let ok_validate = |_: &Path, _: &Path| Ok(());
        install_from_source(&src, &dest, &data, Some(&prof), false, &ok_validate).unwrap();

        let before_cfg = fs::read(data.join("config/bot-config.toml")).unwrap();
        fs::write(src.join("wxlink.exe"), b"broken-new-binary").unwrap();
        let fail_validate = |_: &Path, _: &Path| Err("synthetic self-check failed".to_string());
        let err =
            install_from_source(&src, &dest, &data, Some(&prof), true, &fail_validate).unwrap_err();
        assert!(err.to_string().contains("正式目录未做任何改动"));
        assert_eq!(
            fs::read(dest.join("wxlink.exe")).unwrap(),
            b"binary:wxlink.exe:v1"
        );
        assert_eq!(
            fs::read(data.join("config/bot-config.toml")).unwrap(),
            before_cfg,
            "自检失败时数据目录配置也不受影响"
        );
    }

    #[test]
    fn refuses_same_nested_or_data_shaped_destinations() {
        let tmp = Temp::new();
        let base = tmp.0.as_path();
        assert!(ensure_separate_dirs(&base.join("app"), &base.join("app")).is_err());
        assert!(ensure_separate_dirs(&base.join("app"), &base.join("app/data")).is_err());
        assert!(ensure_separate_dirs(&base.join("data"), &base.join("data/app")).is_err());
        assert!(ensure_separate_dirs(&base.join("Programs/WxLink"), &base.join("WxLink")).is_ok());

        let dest = base.join("looks-like-data");
        fs::create_dir_all(dest.join("config")).unwrap();
        fs::write(dest.join("config/bot-config.toml"), b"x").unwrap();
        assert!(ensure_separate_dirs(&dest, &base.join("other-data")).is_err());
    }

    #[test]
    fn rollback_files_restores_atomically_and_reports_real_failures() {
        let tmp = Temp::new();
        let root = tmp.0.as_path();
        let dst = root.join("app.bin");
        let bak = root.join("backup").join("app.bin");
        fs::create_dir_all(bak.parent().unwrap()).unwrap();
        fs::write(&bak, b"old-bytes").unwrap();
        fs::write(&dst, b"half-new-corrupted").unwrap();

        let added = root.join("added.exe");
        fs::write(&added, b"added").unwrap();
        let missing_added = root.join("already-gone.exe");
        // 非空目录 remove_file 必失败（且错误码不是 NotFound），稳定制造回滚失败项。
        let blocked_dir = root.join("blocked-new-dir");
        fs::create_dir_all(&blocked_dir).unwrap();
        fs::write(blocked_dir.join("keep.txt"), b"keep").unwrap();

        let entries = vec![
            (dst.clone(), Some(bak)),
            (added.clone(), None),
            (missing_added, None),
            (blocked_dir.clone(), None),
        ];
        let failures = rollback_files(&entries);
        assert_eq!(fs::read(&dst).unwrap(), b"old-bytes");
        assert!(!added.exists());
        assert_eq!(
            failures.len(),
            1,
            "非空目录删除失败应记入失败列表: {failures:?}"
        );
        assert!(failures[0].contains("blocked-new-dir"), "{failures:?}");

        let leftover_tmp: Vec<_> = fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".rollback-"))
            .collect();
        assert!(leftover_tmp.is_empty(), "同目录回滚临时文件不得残留");
    }

    #[test]
    fn rollback_failure_message_does_not_claim_full_rollback() {
        let full = install_failure_message("写安装清单失败: 模拟磁盘错误", &[]);
        assert!(full.contains("写安装清单失败: 模拟磁盘错误"), "{full}");
        assert!(full.contains("已回滚已替换文件"), "{full}");
        assert!(!full.contains("部分文件回滚未完成"), "{full}");

        let partial = install_failure_message(
            "写安装清单失败: 模拟磁盘错误",
            &["恢复 a.exe 原子替换失败: 文件被占用".to_string()],
        );
        assert!(
            partial.contains("安装失败且部分文件回滚未完成，请重新安装"),
            "{partial}"
        );
        assert!(
            partial.contains("写安装清单失败: 模拟磁盘错误"),
            "{partial}"
        );
        assert!(
            partial.contains("恢复 a.exe 原子替换失败: 文件被占用"),
            "{partial}"
        );
        assert!(!partial.contains("已回滚已替换文件"), "{partial}");
    }

    #[test]
    fn manifest_write_failure_rolls_back_all_files_before_engine_restart_and_cleans_stage() {
        type RestartSnap = (Vec<(PathBuf, Option<Vec<u8>>)>, Vec<u8>);
        use super::super::install_lifecycle::InstallEngineGuard;

        let tmp = Temp::new();
        let (src, prof) = fake_source(&tmp.0);
        let dest = tmp.0.join("Programs/WxLink");
        let data = tmp.0.join("Data/WxLink");
        let ok_v = |_: &Path, _: &Path| Ok(());
        install_from_source(&src, &dest, &data, Some(&prof), false, &ok_v).unwrap();

        // 往旧清单加一个已废弃文件，顺便验证「陈旧文件已删后又回滚」也能恢复。
        let manifest_file = dest.join(INSTALL_MANIFEST);
        let mut manifest_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_file).unwrap()).unwrap();
        if let Some(arr) = manifest_json
            .get_mut("files")
            .and_then(|f| f.as_array_mut())
        {
            arr.push(serde_json::Value::String("legacy-stale.exe".to_string()));
        }
        fs::write(
            &manifest_file,
            serde_json::to_vec_pretty(&manifest_json).unwrap(),
        )
        .unwrap();
        fs::write(dest.join("legacy-stale.exe"), b"legacy-v1").unwrap();

        let mut tracked_rel: Vec<String> = NEEDED.iter().map(|s| s.to_string()).collect();
        tracked_rel.push("tools/inject.exe".to_string());
        tracked_rel.push("mcp-config.json".to_string());
        tracked_rel.push("profiles/4.2.1.57.toml".to_string());
        tracked_rel.push("legacy-stale.exe".to_string());

        let expected: Vec<(PathBuf, Vec<u8>)> = tracked_rel
            .iter()
            .map(|rel| (PathBuf::from(rel), fs::read(dest.join(rel)).unwrap()))
            .collect();
        let manifest_before = fs::read(&manifest_file).unwrap();

        // 新版本内容全部改掉，并新增一个上一代没有的文件（回滚时必须按 None 分支删掉）。
        for name in NEEDED {
            fs::write(src.join(name), format!("binary:{name}:v2")).unwrap();
        }
        fs::write(prof.join("4.2.1.99.toml"), b"profile-new-version").unwrap();

        // 预建与 manifest 临时文件同名的目录，使 fs::write 必失败（此时逐文件替换已全部完成）。
        let manifest_tmp = dest.join(format!(".install-manifest-{}.tmp", std::process::id()));
        fs::create_dir_all(&manifest_tmp).unwrap();

        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let restart_seen: std::sync::Arc<std::sync::Mutex<Option<RestartSnap>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));

        let calls_stop = calls.clone();
        let dest_probe = dest.clone();
        let manifest_probe = manifest_file.clone();
        let expected_probe = expected.clone();
        let restart_seen_probe = restart_seen.clone();
        let lc_closure = move |_: &Path, _: &Path| -> Result<Option<InstallEngineGuard>, String> {
            calls_stop.lock().unwrap().push("stop");
            let calls_r = calls_stop.clone();
            let dest_r = dest_probe.clone();
            let manifest_r = manifest_probe.clone();
            let expected_r = expected_probe.clone();
            let seen_r = restart_seen_probe.clone();
            Ok(Some(InstallEngineGuard::for_test(move || {
                calls_r.lock().unwrap().push("restart");
                // 在重启回调内立刻抓取目录内容，证明 engine 重启发生在文件已回滚之后。
                let mut snap = Vec::new();
                for (rel, _) in &expected_r {
                    snap.push((rel.clone(), fs::read(dest_r.join(rel)).ok()));
                }
                let mbytes = fs::read(&manifest_r).unwrap_or_default();
                *seen_r.lock().unwrap() = Some((snap, mbytes));
                Ok(())
            })))
        };
        let lc: &dyn super::super::install_lifecycle::EngineLifecycle = &lc_closure;

        let err =
            install_from_source_with_lifecycle(&src, &dest, &data, Some(&prof), true, &ok_v, lc)
                .unwrap_err()
                .to_string();
        assert!(err.contains("写安装清单失败"), "{err}");
        assert!(err.contains("已回滚已替换文件"), "{err}");
        assert!(!err.contains("部分文件回滚未完成"), "{err}");

        assert_eq!(calls.lock().unwrap().as_slice(), &["stop", "restart"]);
        {
            let guard = restart_seen.lock().unwrap();
            let (snap, mbytes) = guard.as_ref().expect("engine 重启回调必须被触发");
            for (rel, expected_bytes) in &expected {
                let got = snap
                    .iter()
                    .find(|(p, _)| p == rel)
                    .and_then(|(_, b)| b.as_ref());
                assert_eq!(
                    got.map(|b| b.as_slice()),
                    Some(expected_bytes.as_slice()),
                    "重启时 {} 未恢复",
                    rel.display()
                );
            }
            assert_eq!(
                mbytes.as_slice(),
                manifest_before.as_slice(),
                "重启时 manifest 未恢复原字节"
            );
        }

        for (rel, expected_bytes) in &expected {
            assert_eq!(
                &fs::read(dest.join(rel)).unwrap(),
                expected_bytes,
                "最终 {} 字节不一致",
                rel.display()
            );
        }
        assert_eq!(fs::read(&manifest_file).unwrap(), manifest_before);
        assert!(
            !dest.join("profiles/4.2.1.99.toml").exists(),
            "本次新增文件必须回滚删除"
        );

        // 预建的是 fixture 自己的目录，安装失败后不应误删它；stage 备份目录必须清理。
        assert!(manifest_tmp.is_dir());
        let parent = dest.parent().unwrap();
        let leftover_stages: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".wxlink-install-stage-")
            })
            .collect();
        assert!(
            leftover_stages.is_empty(),
            "stage 备份目录必须清理: {leftover_stages:?}"
        );
    }
}

#[cfg(all(test, feature = "host"))]
mod lifecycle_install_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct FakeLifecycle {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl super::super::install_lifecycle::EngineLifecycle for FakeLifecycle {
        fn stop_running(
            &self,
            _program_dir: &Path,
            _data_root: &Path,
        ) -> Result<Option<super::super::install_lifecycle::InstallEngineGuard>, String> {
            self.calls.lock().unwrap().push("stop");
            let c = self.calls.clone();
            Ok(Some(
                super::super::install_lifecycle::InstallEngineGuard::for_test(Box::new(
                    move || {
                        c.lock().unwrap().push("restart");
                        Ok(())
                    },
                )),
            ))
        }
    }

    #[test]
    fn force_install_stops_after_stage_validate_and_restarts_after_replace() {
        // 复用现有测试夹具构造函数路径
        let base =
            std::env::temp_dir().join(format!("wxlink-install-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dest = base.join("dest");
        let data = base.join("data");
        let prof = base.join("profiles");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&prof).unwrap();
        for f in NEEDED {
            std::fs::write(src.join(f), b"old").unwrap();
        }
        std::fs::write(prof.join("4.2.1.57.toml"), b"[meta]").unwrap();
        let ok_v = |_: &Path, _: &Path| Ok(());
        install_from_source(&src, &dest, &data, Some(&prof), false, &ok_v).unwrap();

        // 新版源文件内容
        for f in NEEDED {
            std::fs::write(src.join(f), b"new").unwrap();
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let lc = FakeLifecycle {
            calls: calls.clone(),
        };
        let dest_probe = dest.clone();
        let calls_probe = calls.clone();
        let validating = move |_: &Path, _: &Path| {
            assert_eq!(
                calls_probe.lock().unwrap().as_slice(),
                &[] as &[&str],
                "暂存自检必须在停 engine 前完成"
            );
            Ok(())
        };
        install_from_source_with_lifecycle(&src, &dest, &data, Some(&prof), true, &validating, &lc)
            .unwrap();
        assert_eq!(calls.lock().unwrap().as_slice(), &["stop", "restart"]);
        assert_eq!(
            std::fs::read(dest_probe.join("wxlink.exe")).unwrap(),
            b"new"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
