//! `wxlink doctor` —— 一条命令体检整条链路。
//!
//! # 为什么要有它
//!
//! 事故恢复记录里那些检查（profile 匹配、payload/inject 在不在、常驻开关有没有被
//! `%TEMP%` 清理误删、模块有没有泄漏、配置合不合法、限流是否静默失效）原来全靠
//! 人记着一条条跑 `status` / `modules` / `resident` / `ratelimit`。
//! 漏查一项的代价就是「界面看起来正常，实际发不出/不回消息」。
//!
//! # 硬约束
//!
//! **纯只读，不注入、不改配置、不碰微信内存。**
//! 所以它可以在 engine 运行或没运行时随便跑，也不会打扰正在工作的 bot。

use std::path::Path;
use std::time::Duration;

#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use wxlink_common::diagnostics::{Level, Report};
use wxlink_core::{wechat, WxError};

/// 常驻状态的判定表。
///
/// 拆成纯函数是为了能把 8 种组合全部用单测钉死 —— 这些组合正是
/// `resident` 注释里列出的那些「心跳/模块不一致」的误判来源。
pub fn classify_resident(
    enabled: bool,
    alive: bool,
    modules: usize,
) -> (Level, String, Option<String>) {
    match (enabled, alive, modules) {
        (_, _, n) if n > 1 => (
            Level::Fail,
            format!("进程里有 {n} 份 payload 模块（>1 = 泄漏）"),
            Some("运行 `wxlink resident off` 卸载；清不掉就重启微信".into()),
        ),
        (true, true, 1) => (Level::Ok, "常驻运行中：1 份模块，心跳新鲜".into(), None),
        (true, false, 1) => (
            Level::Warn,
            "模块在进程里但心跳过期 —— 泵线程可能已退出".into(),
            Some("下次调用会重新注入；若反复出现请跑 `wxlink resident off` 后重开".into()),
        ),
        (true, true, 0) => (
            Level::Warn,
            "心跳新鲜但模块不在进程里 —— 心跳可能残留".into(),
            Some("下次调用会降级重新注入，通常无需处理".into()),
        ),
        (true, false, 0) => (
            Level::Ok,
            "常驻已开启，当前未加载（尚未首次使用或已空闲自动卸载；下次 payload 操作按需注入）"
                .into(),
            None,
        ),
        (false, _, 0) => (
            Level::Ok,
            "单次注入模式（默认），当前无残留模块".into(),
            None,
        ),
        (false, true, 1) => (
            Level::Warn,
            "常驻开关已关，但进程里有 1 份残留模块".into(),
            Some("运行 `wxlink resident off` 清理".into()),
        ),
        // (false, false, 1) 已被上面 (false, true, 1) 的通配覆盖不到，单独处理
        (false, false, 1) => (
            Level::Warn,
            "常驻开关已关，但进程里有 1 份残留模块".into(),
            Some("运行 `wxlink resident off` 清理".into()),
        ),
        // 其余组合（负数模块数之类）不会出现，按异常报出来
        _ => (
            Level::Warn,
            format!("未知常驻状态 enabled={enabled} alive={alive} modules={modules}"),
            None,
        ),
    }
}

/// 纯只读收集所有检查项。
fn classify_bot_config(
    cfg_path: &Path,
    loaded: &Result<wxlink_assistant::BotConfig, String>,
    bot_autostart_enabled: bool,
) -> (Level, String, Option<String>) {
    match loaded {
        Err(e) => (
            Level::Fail,
            format!("宿主配置解析/结构校验失败（{}）：{e}", cfg_path.display()),
            Some(
                "修正 TOML 语法、未知键或字段类型后重试；在此之前 engine 启动会回退默认配置、发送白名单按空拒绝（engine 并不会因 bot 规则未填好而拒绝启动）"
                    .to_string(),
            ),
        ),
        Ok(cfg) => match cfg.validate() {
            Ok(()) => {
                let llm = cfg
                    .llm
                    .as_ref()
                    .map(|l| if l.enabled { "启用" } else { "关闭" })
                    .unwrap_or("未配置");
                (
                    Level::Ok,
                    format!(
                        "{}：targets={} allow={} LLM={} resident={} inject_mode={}",
                        cfg_path.display(),
                        cfg.targets.len(),
                        cfg.allow.len(),
                        llm,
                        cfg.resident,
                        cfg.inject_mode
                    ),
                    None,
                )
            }
            Err(problems) => {
                let flat = problems.split_whitespace().collect::<Vec<_>>().join(" ");
                if bot_autostart_enabled {
                    (
                        Level::Fail,
                        format!("宿主配置可读取，但自动回复已设为启用/重启恢复且 bot 语义校验未通过：{flat}"),
                        Some("按上述问题修正 bot 配置或显式关闭自动回复后再体检".into()),
                    )
                } else if cfg.targets.is_empty() && cfg.allow.is_empty() {
                    (
                        Level::Warn,
                        format!(
                            "宿主配置合法（手动连接器/MCP 可用）；自动回复尚未配置 targets/allow（默认安全配置，bot 不会启动）：{}",
                            cfg_path.display()
                        ),
                        Some("开启自动回复前请填写监控会话、发送白名单及回复规则或 LLM；当前不影响宿主、手动查询与档案功能".into()),
                    )
                } else {
                    (
                        Level::Warn,
                        format!("宿主配置可被 engine 读取，但未通过 bot 启动语义校验（当前未开启自动恢复）：{flat}"),
                        Some("手动发送仍要求 allow 非空；需要开启自动回复时请按上述提示补齐规则".into()),
                    )
                }
            }
        },
    }
}

fn run_checks(plan: &wxlink_paths::PathPlan) -> Report {
    let cfg_path = plan.config.as_path();
    let mut r = Report::default();

    let procs = wechat::list_processes();
    let mut main_pid: Option<u32> = None;
    let mut weixin_dll: Option<std::path::PathBuf> = None;

    match &procs {
        Err(e) => r.fail(
            "wechat.running",
            "微信进程",
            format!("枚举进程失败: {e}"),
            "确认权限后重试",
        ),
        Ok(list) if list.is_empty() => r.fail(
            "wechat.running",
            "微信进程",
            "微信没有运行",
            "先启动并登录微信；其余依赖微信的检查会被跳过",
        ),
        Ok(list) => {
            let main = &list[0];
            main_pid = Some(main.pid);
            r.ok(
                "wechat.running",
                "微信进程",
                format!("{} 个进程，主进程 pid={}", list.len(), main.pid),
            );
            let bad: Vec<u32> = list
                .iter()
                .filter(|p| !p.responding)
                .map(|p| p.pid)
                .collect();
            if bad.is_empty() {
                r.ok(
                    "wechat.responding",
                    "进程响应",
                    format!("全部 {} 个 Weixin 进程 Responding=True", list.len()),
                );
            } else {
                r.fail(
                    "wechat.responding",
                    "进程响应",
                    format!("有 {} 个进程没有响应: pid={bad:?}", bad.len()),
                    "不要继续注入；先看微信是否卡死或崩溃，必要时重启微信",
                );
            }
            match wechat::weixin_dll_path(main.pid) {
                Ok(p) => {
                    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    r.ok(
                        "wechat.dll",
                        "Weixin.dll",
                        format!("{}（{} 字节）", p.display(), size),
                    );
                    weixin_dll = Some(p);
                }
                Err(e) => r.fail(
                    "wechat.dll",
                    "Weixin.dll",
                    format!("定位失败: {e}"),
                    "确认微信安装完整且进程是 Weixin.exe",
                ),
            }
        }
    }

    // ── profile 匹配（对 Weixin.dll 做大小 + SHA256 精确匹配）──
    let profiles_dir = wxlink_core::service::default_profiles_dir();
    if !profiles_dir.is_dir() {
        r.fail(
            "profile.dir",
            "profiles 目录",
            format!("不存在: {}", profiles_dir.display()),
            "设置 WXLINK_PROFILES 或在项目根放置 profiles/ 目录",
        );
    } else {
        match &weixin_dll {
            Some(dll) => match wxlink_core::profile::verify_dll_profile(dll, &profiles_dir) {
                Ok(p) => {
                    r.ok(
                        "profile.match",
                        "版本 profile",
                        format!(
                            "命中 {}（{}）",
                            p.meta.weixin_version,
                            p.meta.dll_sha256.get(..12).unwrap_or(&p.meta.dll_sha256)
                        ),
                    );
                    // sqlite / send 字段齐全性
                    match (p.validate_sqlite(), p.validate_send()) {
                        (Ok(()), Ok(())) => r.ok(
                            "profile.fields",
                            "profile 字段",
                            "SQLite 与发送链路所需偏移齐全",
                        ),
                        (s, send) => {
                            let mut problems = Vec::new();
                            if let Err(e) = s {
                                problems.push(format!("SQLite: {e}"));
                            }
                            if let Err(e) = send {
                                problems.push(format!("发送: {e}"));
                            }
                            r.fail(
                                "profile.fields",
                                "profile 字段",
                                problems.join("；"),
                                "补全 profile 后重新体检",
                            );
                        }
                    }
                    if p.global.verified {
                        r.ok(
                            "profile.verified",
                            "发送全局偏移",
                            "已标记 [global].verified = true（真机发送验证过）",
                        );
                    } else {
                        r.warn(
                            "profile.verified",
                            "发送全局偏移",
                            "该 profile 的 [global].verified = false，发送链路已被安全门禁暂停",
                            "完成当前版本偏移核对与真机发送回读验证后，在对应 profiles/<版本>.toml 中将 [global].verified 设为 true",
                        );
                    }
                }
                Err(e) => {
                    let exact = match &procs {
                        Ok(list) if !list.is_empty() => {
                            weixin_dll.as_ref().and_then(|d| weixin_version_dir_hint(d))
                        }
                        _ => None,
                    };
                    r.fail(
                        "profile.match",
                        "版本 profile",
                        match exact {
                            Some(v) => format!("没有适配当前微信版本（目录名 {v}）: {e}"),
                            None => format!("没有适配当前微信版本: {e}"),
                        },
                        "运行 `wxlink adapt <Weixin.dll路径> --from profiles/<旧版本>.toml --out profiles/<新版本>.toml` 生成候选 profile，按输出提示实测后再改 verified",
                    );
                }
            },
            None => {
                // 微信没跑时也能报告「装了哪些 profile」
                match wxlink_core::profile::ProfileSet::load_dir(&profiles_dir) {
                    Ok(set) => r.ok(
                        "profile.available",
                        "已加载 profile",
                        format!("{} 个: {}", set.len(), set.known_versions().join(", ")),
                    ),
                    Err(e) => r.fail(
                        "profile.available",
                        "已加载 profile",
                        format!("读取失败: {e}"),
                        "检查 profiles/*.toml 是否写坏",
                    ),
                }
            }
        }
    }

    // ── 构建产物 ──
    let payload = wxlink_core::service::default_payload_dll();
    let injector = wxlink_core::service::default_injector();
    for (id, title, path) in [
        ("artifact.payload", "payload DLL", &payload),
        ("artifact.injector", "注入器", &injector),
    ] {
        match std::fs::metadata(path) {
            Ok(m) if m.len() > 0 => r.ok(id, title, format!("{}（{} 字节）", path.display(), m.len())),
            Ok(_) => r.fail(
                id,
                title,
                format!("文件为空: {}", path.display()),
                "重新运行 `build.bat build --release --workspace`；构建前先停掉运行中的 exe",
            ),
            Err(e) => r.fail(
                id,
                title,
                format!("缺失: {}（{e}）", path.display()),
                "重新运行 `build.bat build --release --workspace` 或执行 `wxlink install --force`；注意 target/release 不是可随便清空的目录",
            ),
        }
    }

    // ── 常驻注入状态 ──
    let mut cached_instance_mode: Option<wechat::InjectMode> = None;
    if let Some(pid) = main_pid {
        let enabled = wechat::resident_enabled();
        let alive = wechat::resident_alive(pid);
        match wechat::payload_modules(pid) {
            Ok(mods) => {
                // 反射实例不在模块表里，但它算「进程里有一份我们的代码」，
                // 计入份数，否则常驻 + 反射时会被误判成「心跳新鲜但模块不在」。
                let reflective_on = wechat::reflective_module_present(pid);
                cached_instance_mode = if reflective_on {
                    Some(wechat::InjectMode::Reflective)
                } else if !mods.is_empty() {
                    Some(wechat::InjectMode::LoadLibrary)
                } else {
                    None
                };
                let loaded = mods.len() + usize::from(reflective_on);
                let (level, detail, hint) = classify_resident(enabled, alive, loaded);
                r.add("resident", level, "常驻注入", detail, hint);
            }
            Err(e) => r.warn(
                "resident",
                "常驻注入",
                format!("读取模块列表失败: {e}"),
                "通常是权限问题；可运行 `wxlink modules` 交叉确认",
            ),
        }
    }

    // ── bot 配置 ──
    let mut cfg_resident: Option<bool> = None;
    let mut cfg_inject_mode: Option<String> = None;
    let mut cfg_quota: Option<wxlink_core::quota::QuotaConfig> = None;
    let mut cfg_llm_state = "未配置";
    if !cfg_path.is_file() {
        r.warn(
            "config.bot",
            "bot 配置",
            format!(
                "未找到（宿主尚未初始化，不影响 doctor 只读体检）: {}",
                cfg_path.display()
            ),
            "首次启动 GUI/engine 或执行 `wxlink init` 会幂等创建安全配置；doctor 本身绝不写配置",
        );
    } else {
        let loaded = wxlink_assistant::BotConfig::load_host(cfg_path);
        if let Ok(cfg) = &loaded {
            cfg_resident = Some(cfg.resident);
            cfg_inject_mode = Some(cfg.inject_mode.clone());
            cfg_llm_state = cfg
                .llm
                .as_ref()
                .map(|l| if l.enabled { "启用" } else { "关闭" })
                .unwrap_or("未配置");
            cfg_quota = cfg.llm.as_ref().map(|l| l.quota.clone());
        }
        let bot_autostart = std::fs::read_to_string(plan.bot_runtime_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("enabled").and_then(Value::as_bool))
            .unwrap_or(false);
        let (level, detail, hint) = classify_bot_config(cfg_path, &loaded, bot_autostart);
        r.add("config.bot", level, "bot 配置", detail, hint);
    }

    // 配置里的 resident 与实际开关不一致（通常意味着改了配置但 engine 没跑/没热重载）
    if let (Some(cfg_r), Some(pid)) = (cfg_resident, main_pid) {
        let flag = wechat::resident_enabled();
        if cfg_r != flag {
            r.warn(
                "resident.config_mismatch",
                "常驻配置一致性",
                format!("配置文件 resident={cfg_r}，但实际常驻开关={flag}（pid={pid}）"),
                "engine 没在运行时改配置属正常；engine 在跑时通常会热重载同步",
            );
        }
    }

    // 实际生效注入方式（环境变量 WXLINK_INJECT_MODE 优先于配置）与进程内驻留实例对比，
    // 避免环境变量有意覆盖时误报配置不一致。
    if let Some(pid) = main_pid {
        if let Some(raw) = &cfg_inject_mode {
            wechat::apply_config_inject_mode(raw);
        }
        let (effective_mode, mode_source) = wechat::inject_mode_with_source();
        if let Some(instance_mode) = cached_instance_mode {
            if effective_mode != instance_mode {
                let src_hint = match mode_source {
                    wechat::InjectModeSource::Env => "环境变量 WXLINK_INJECT_MODE",
                    wechat::InjectModeSource::Config => "配置 inject_mode",
                    wechat::InjectModeSource::Default => "默认 standard",
                };
                r.warn(
                    "resident.inject_mode_mismatch",
                    "注入方式一致性",
                    format!(
                        "当前生效注入方式={}（来源：{src_hint}），但微信进程里驻留的是 {} 实例（pid={pid}）",
                        effective_mode.as_str(),
                        instance_mode.as_str()
                    ),
                    "engine 在跑时保存配置会自动卸载旧实例并按新方式重注；若 engine 没运行，重启 engine 或做一次写操作即生效",
                );
            }
        }
    }

    // ── 限流配置 ──
    {
        // 只加载限流文本，不构造完整 Service Config：后者会顺带检查 payload 过期并打印无关警告。
        let rate_path = plan.rate_limit_path();
        let rl = wxlink_core::ratelimit::RateLimit::load_cached_or_default(&rate_path);
        if let Some(err) = &rl.load_error {
            let first = err
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            r.warn(
                "config.ratelimit",
                "发送限流",
                format!(
                    "{} 解析失败，当前完全不限流（{first}）",
                    rate_path.display()
                ),
                format!(
                    "修好 {}（参考 rate-limit.toml.example），否则发送没有保护",
                    rate_path.display()
                ),
            );
        } else if rl.is_disabled() {
            r.ok(
                "config.ratelimit",
                "发送限流",
                format!("未配置限流（按设计不限制发送）：{}", rate_path.display()),
            );
        } else {
            r.ok(
                "config.ratelimit",
                "发送限流",
                format!(
                    "已启用：最小间隔 {:?}s，单会话 {:?}/{}s（{}）",
                    rl.min_interval_secs,
                    rl.per_target_max,
                    rl.per_secs,
                    rate_path.display()
                ),
            );
        }
    }

    // ── LLM 调用配额 ──
    //
    // 用户最怕的是「账单悄悄涨上去」：配额耗尽后 bot 不会崩，
    // 只是静默不再调 LLM（退回兜底/不回），不体检很难发现。
    {
        match (&cfg_quota, cfg_llm_state) {
            (None, _) => r.ok("config.quota", "LLM 配额", "未配置 LLM，不涉及调用配额"),
            (Some(_), "关闭") => r.ok("config.quota", "LLM 配额", "LLM 已关闭，不涉及调用配额"),
            (Some(q), _) => {
                let snap = wxlink_core::quota::snapshot(q);
                let (level, detail, hint) = classify_quota(&snap);
                r.add("config.quota", level, "LLM 配额", detail, hint);
            }
        }
    }

    // ── WAL 预筛闸门 ──
    //
    // 监控靠 `-wal` 文件 mtime 判断「有没有新消息」，这是零成本预筛。
    // 如果目标库没有 `-wal` 文件，`WalWatcher::poll` 会直接跳过这个库 ——
    // 表现为监控还在跑、界面正常，但该库的新消息永远不触发。
    // 这里只 stat 句柄缓存里的路径，不读库内容、不注入。
    check_wal_gate(&mut r);

    // ── engine / bot 运行状态（只走管道查询，不注入）──
    let pipe = wxlink_ipc::pipe::active_pipe_name();
    if wxlink_ipc::pipe::probe_existing_named(&pipe) {
        let mut status_params = serde_json::Map::new();
        status_params.insert(
            wxlink_paths::access::CLIENT_ORIGIN_KEY.to_string(),
            serde_json::json!("cli"),
        );
        match wxlink_ipc::pipe::call_once_named(
            &pipe,
            1,
            wxlink_ipc::Op::Status,
            status_params,
            300,
            Some(Duration::from_secs(5)),
            None,
        ) {
            Ok(st) => {
                let bot = &st["bot"];
                let watch = &st["watch"];
                let running = bot["running"].as_bool().unwrap_or(false);
                let live = bot["live"].as_bool().unwrap_or(false);
                let watch_running = watch["running"].as_bool().unwrap_or(false);
                r.ok(
                    "engine",
                    "engine",
                    format!(
                        "运行中；bot running={running} live={live}（收 {} 发 {}），监控 running={watch_running}",
                        bot["received"].as_u64().unwrap_or(0),
                        bot["sent"].as_u64().unwrap_or(0),
                    ),
                );
                if running && !watch_running {
                    r.warn(
                        "engine.watch",
                        "监控状态",
                        "bot 在运行但监控没在跑 —— 新消息不会到达 bot",
                        "在 GUI 顶栏点「重启监控」，或检查配置 targets",
                    );
                }
                if st["dll_guard"]["paused"].as_bool().unwrap_or(false) {
                    r.fail(
                        "engine.dll_guard",
                        "版本护栏",
                        st["dll_guard"]["reason"]
                            .as_str()
                            .unwrap_or("engine 已暂停发送与自动回复"),
                        st["dll_guard"]["guidance"]
                            .as_str()
                            .unwrap_or("按 profile/版本提示处理后重启 engine"),
                    );
                }
                if st["resident"]["enabled"].as_bool().unwrap_or(false)
                    && !st["resident"]["alive"].as_bool().unwrap_or(false)
                {
                    if st["resident"]["loaded"].as_bool().unwrap_or(false) {
                        r.warn(
                            "engine.resident",
                            "engine 常驻视图",
                            "模块还在微信进程里但心跳不新鲜（泵线程可能卡住或已退出）",
                            "做一次数据操作后再体检；若一直如此看 `wxlink resident` 输出",
                        );
                    } else {
                        r.ok(
                            "engine.resident",
                            "engine 常驻视图",
                            "常驻已开启，当前未加载（尚未首次使用或已空闲自动卸载），下次 payload 操作按需注入",
                        );
                    }
                }
            }
            Err(e) => r.fail(
                "engine",
                "engine",
                format!("管道存在但状态查询失败: {e}"),
                "engine 可能卡住或版本不匹配；看 `%TEMP%\\wxlink-crash-engine-*.txt` 后重启 engine",
            ),
        }
    } else {
        r.warn(
            "engine",
            "engine",
            "未运行（MCP 数据类工具与自动回复暂不可用）",
            "需要时启动 `wxlink-engine` 或打开 `wxlink-gui`（它会自动拉起）",
        );
    }

    // ── 最近的崩溃现场 ──
    let crashes = recent_crash_reports(Duration::from_secs(24 * 3600));
    if crashes.is_empty() {
        r.ok("crash.reports", "崩溃报告", "最近 24 小时没有新的崩溃报告");
    } else {
        let newest = crashes
            .iter()
            .max_by_key(|(_, t)| *t)
            .map(|(p, _)| p.display().to_string())
            .unwrap_or_default();
        r.warn(
            "crash.reports",
            "崩溃报告",
            format!(
                "最近 24 小时有 {} 份崩溃报告，最新: {newest}",
                crashes.len()
            ),
            "打开最新报告看 panic 位置和调用栈；清理后用 `wxlink doctor` 复查",
        );
    }

    r
}

/// 配额用量的判定结论（纯函数，单测覆盖）。
///
/// 用尽/接近上限只报 WARN 而不是 FAIL：bot 仍能跑（走兜底或跳过 LLM），
/// 但用户需要知道「为什么它突然不聪明了」。
fn classify_quota(snap: &Value) -> (Level, String, Option<String>) {
    if !snap["enabled"].as_bool().unwrap_or(true) {
        return (
            Level::Warn,
            "LLM 配额已关闭（[llm.quota].enabled = false），调用次数与花费没有上限".into(),
            Some("在 bot-config.toml 的 [llm.quota] 里启用配额或设置上限，避免账单失控".into()),
        );
    }
    let hour_used = snap["calls_this_hour"].as_u64().unwrap_or(0);
    let hour_limit = snap["hour_limit"].as_u64().unwrap_or(0);
    let day_used = snap["calls_today"].as_u64().unwrap_or(0);
    let day_limit = snap["day_limit"].as_u64().unwrap_or(0);
    let cost_used = snap["cost_today"].as_f64().unwrap_or(0.0);
    let cost_limit = snap["cost_limit"].as_f64().unwrap_or(0.0);

    let ratio = |used: f64, limit: f64| if limit > 0.0 { used / limit } else { 0.0 };
    let max_ratio = ratio(hour_used as f64, hour_limit as f64)
        .max(ratio(day_used as f64, day_limit as f64))
        .max(ratio(cost_used, cost_limit));

    let detail = format!(
        "本小时 {hour_used}/{hour_limit} 次，今日 {day_used}/{day_limit} 次，花费约 {cost_used:.4}/{cost_limit:.2} 元"
    );
    if max_ratio >= 1.0 {
        return (
            Level::Warn,
            format!("{detail} —— 配额已用尽，LLM 回复会暂停到下一小时/次日重置"),
            Some("等待配额重置，或在 bot-config.toml 的 [llm.quota] 调整上限后重启 engine".into()),
        );
    }
    if max_ratio >= 0.8 {
        return (
            Level::Warn,
            format!("{detail} —— 已用到 80% 以上"),
            Some("留意用量；需要更多额度时调整 [llm.quota] 上限".into()),
        );
    }
    (Level::Ok, detail, None)
}

/// 从 `%TEMP%\wxlink-handles.json`（payload 写的句柄缓存）提取库路径。
///
/// 只读文件，不触发 `Op::Discover`（那个要注入且要 ~1.5 秒）。
fn handles_cache_dbs() -> Option<(Vec<(String, std::path::PathBuf)>, u64)> {
    let text = std::fs::read_to_string(std::env::temp_dir().join("wxlink-handles.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ts = v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0);
    let age = now.saturating_sub(ts);
    let mut out = Vec::new();
    if let Some(arr) = v.get("handles").and_then(|x| x.as_array()) {
        for h in arr {
            let (Some(name), Some(path)) = (
                h.get("basename").and_then(|x| x.as_str()),
                h.get("path").and_then(|x| x.as_str()),
            ) else {
                continue;
            };
            out.push((name.to_string(), std::path::PathBuf::from(path)));
        }
    }
    Some((out, age))
}

/// WAL 预筛的统计摘要。
struct WalSummary {
    message_dbs: usize,
    /// 库文件仍然存在（句柄缓存未过期）的数量
    existing: usize,
    /// 有 `-wal` 文件的数量
    wal_present: usize,
    idle: usize,
    busy: usize,
    hot: usize,
}

fn classify_wal(s: &WalSummary) -> (Level, String, Option<String>) {
    if s.message_dbs == 0 {
        return (
            Level::Warn,
            "句柄缓存里没有 message_*.db 的记录".into(),
            Some("让 engine 做一次读消息/监控后再体检；缓存缺失时不注入无法预知库路径".into()),
        );
    }
    if s.existing == 0 {
        return (
            Level::Warn,
            format!(
                "句柄缓存里的 {} 个 message 库文件都已不存在（缓存过期）",
                s.message_dbs
            ),
            Some(
                "重新启动 engine 或做一次数据查询刷新 %TEMP%\\wxlink-handles.json 后再体检".into(),
            ),
        );
    }
    if s.wal_present == 0 {
        return (
            Level::Warn,
            format!(
                "{} 个 message 库都没有 -wal 文件 —— WAL 预筛无法检测这些库的新消息（监控可能漏消息）",
                s.message_dbs
            ),
            Some("确认微信正常写库（发一条消息）后复查；若 -wal 一直不出现，检查是否是 WAL 模式/库路径不对".into()),
        );
    }
    let detail = format!(
        "WAL 预筛就绪：{}/{} 个 message 库有 -wal（空闲 {}，最近写入 {}，正在写 {}）",
        s.wal_present, s.message_dbs, s.idle, s.busy, s.hot
    );
    if s.wal_present < s.message_dbs {
        return (
            Level::Warn,
            format!(
                "{detail}；另有 {} 个库缺少 -wal，这些库有新消息时预筛不会触发",
                s.message_dbs - s.wal_present
            ),
            Some(
                "通常是这些库刚 checkpoint 或被关闭；持续缺失时发消息后复查，仍缺则检查句柄路径"
                    .into(),
            ),
        );
    }
    if s.hot > 0 {
        return (
            Level::Ok,
            format!("{detail}；正在写的库会被读安全闸门跳过本轮"),
            None,
        );
    }
    (Level::Ok, detail, None)
}

fn check_wal_gate(r: &mut Report) {
    let Some((dbs, age_secs)) = handles_cache_dbs() else {
        r.warn(
            "storage.wal",
            "WAL 预筛",
            "没有句柄缓存（%TEMP%\\wxlink-handles.json），尚未做过数据操作",
            "启动 engine 并读一次消息/开监控后再体检；本条不注入，所以无法在缓存缺失时检查",
        );
        return;
    };
    let mut s = WalSummary {
        message_dbs: 0,
        existing: 0,
        wal_present: 0,
        idle: 0,
        busy: 0,
        hot: 0,
    };
    for (name, path) in &dbs {
        if !(name.starts_with("message_") && name.ends_with(".db")) {
            continue;
        }
        s.message_dbs += 1;
        if !path.is_file() {
            continue;
        }
        s.existing += 1;
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        if !Path::new(&wal).is_file() {
            continue;
        }
        s.wal_present += 1;
        match wxlink_core::walwatch::pressure(path) {
            wxlink_core::walwatch::DbPressure::Idle => s.idle += 1,
            wxlink_core::walwatch::DbPressure::Busy { .. } => s.busy += 1,
            wxlink_core::walwatch::DbPressure::Hot { .. } => s.hot += 1,
        }
    }
    let (level, mut detail, hint) = classify_wal(&s);
    if age_secs > 3600 {
        detail.push_str(&format!(
            "（注意：句柄缓存已 {} 分钟未更新）",
            age_secs / 60
        ));
    }
    r.add("storage.wal", level, "WAL 预筛", detail, hint);
}

fn weixin_version_dir_hint(dll: &Path) -> Option<String> {
    dll.parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
}

/// 扫描 `%TEMP%\wxlink-crash-*.txt` 中最近 `window` 内修改过的报告。
fn recent_crash_reports(window: Duration) -> Vec<(std::path::PathBuf, std::time::SystemTime)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("wxlink-crash-") || !name.ends_with(".txt") {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        let Ok(mtime) = md.modified() else { continue };
        if mtime.elapsed().map(|age| age <= window).unwrap_or(true) {
            out.push((entry.path(), mtime));
        }
    }
    out
}

pub fn cmd_doctor(args: &[String]) -> Result<(), WxError> {
    let parsed = match crate::diagnostics::parse_doctor_args(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            let mut report = Report::default();
            report.fail(
                "doctor.args",
                "诊断参数",
                e,
                crate::diagnostics::DOCTOR_USAGE.to_string(),
            );
            crate::diagnostics::print(args, Ok(report));
            return Ok(());
        }
    };
    if parsed.help {
        println!("{}", crate::diagnostics::DOCTOR_USAGE);
        return Ok(());
    }
    let mut report = if parsed.paths_only {
        let data_checks_only =
            parsed.runtime_args.is_empty() && (parsed.vault.is_some() || parsed.catalog.is_some());
        match crate::diagnostics::paths(&parsed.runtime_args, data_checks_only) {
            Ok(report) => report,
            Err(e) => {
                let mut report = Report::default();
                report.fail(
                    "paths.selection",
                    "运行目录",
                    e,
                    "用 wxlink paths 核对目录和迁移结果",
                );
                report
            }
        }
    } else {
        match wxlink_paths::plan_for_args(&parsed.runtime_args) {
            Ok(plan) => run_checks(&plan),
            Err(e) => {
                let mut report = Report::default();
                report.fail(
                    "paths.selection",
                    "运行目录",
                    e,
                    "用 wxlink paths 核对目录和迁移结果",
                );
                report
            }
        }
    };
    if let Some(vault) = &parsed.vault {
        crate::diagnostics::check_vault(&mut report, vault);
    }
    if let Some(catalog) = &parsed.catalog {
        crate::diagnostics::check_catalog(&mut report, catalog);
    }
    // 纯 --paths-only 保持只核对路径的原有契约；带离线数据检查或完整诊断时才加入密钥缓存。
    if !parsed.paths_only || parsed.vault.is_some() || parsed.catalog.is_some() {
        crate::diagnostics::check_keyring(&mut report);
    }
    crate::diagnostics::print(args, Ok(report));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bot_config_is_warn_for_host_and_fail_when_autostart_expected() {
        let cfg = Path::new("C:/synthetic/bot-config.toml");
        let parsed = wxlink_assistant::BotConfig::parse_host(wxlink_paths::DEFAULT_BOT_CONFIG_TOML);
        assert!(parsed.is_ok());
        let (level, detail, hint) = classify_bot_config(cfg, &parsed, false);
        assert_eq!(level, Level::Warn);
        assert!(detail.contains("默认安全配置"));
        assert!(hint.is_some());

        let (level_auto, _, _) = classify_bot_config(cfg, &parsed, true);
        assert_eq!(level_auto, Level::Fail);

        let broken = wxlink_assistant::BotConfig::parse_host("targets = [123]");
        let (level_bad, _, _) = classify_bot_config(cfg, &broken, false);
        assert_eq!(level_bad, Level::Fail);
    }

    #[test]
    fn ok_and_warn_exit_zero_fail_exits_one() {
        let mut r = Report::default();
        r.ok("a", "A", "fine");
        r.warn("b", "B", "careful", "do x");
        assert_eq!(r.exit_code(), 0);
        r.fail("c", "C", "broken", "do y");
        assert_eq!(r.exit_code(), 1);
        let j = r.to_json();
        assert_eq!(j["ok"], false);
        assert_eq!(j["summary"]["ok"], 1);
        assert_eq!(j["summary"]["warn"], 1);
        assert_eq!(j["summary"]["fail"], 1);
        assert_eq!(j["checks"].as_array().unwrap().len(), 3);
        let text = r.render_text();
        assert!(text.contains("[FAIL]"), "{text}");
        assert!(text.contains("提示: do y"), "{text}");
        assert!(text.contains("1 项失败"), "{text}");
    }

    #[test]
    fn resident_matrix_never_hides_a_leak() {
        // 泄漏必须永远是 FAIL，不管开关/心跳是什么状态
        for enabled in [false, true] {
            for alive in [false, true] {
                let (lvl, _, _) = classify_resident(enabled, alive, 2);
                assert_eq!(
                    lvl,
                    Level::Fail,
                    "enabled={enabled} alive={alive} modules=2"
                );
            }
        }
        // 正常常驻
        assert_eq!(classify_resident(true, true, 1).0, Level::Ok);
        // 常驻开启但还没注入
        assert_eq!(classify_resident(true, false, 0).0, Level::Ok);
        // 单次模式无残留
        assert_eq!(classify_resident(false, false, 0).0, Level::Ok);
        // 各种不一致都必须是 WARN 且带下一步提示
        for (enabled, alive, n) in [
            (true, false, 1),
            (true, true, 0),
            (false, true, 1),
            (false, false, 1),
        ] {
            let (lvl, detail, hint) = classify_resident(enabled, alive, n);
            assert_eq!(lvl, Level::Warn, "({enabled},{alive},{n}) {detail}");
            assert!(hint.is_some(), "({enabled},{alive},{n}) 应该给出处理提示");
        }
    }

    #[test]
    fn quota_levels_reflect_usage_and_disabled_state() {
        let ok = classify_quota(&json!({
            "enabled": true, "calls_this_hour": 1, "hour_limit": 30,
            "calls_today": 10, "day_limit": 200, "cost_today": 0.01, "cost_limit": 5.0
        }));
        assert_eq!(ok.0, Level::Ok, "{}", ok.1);

        // 80% 以上 → WARN（即使次数还没撞线，也要提前提醒）
        let near = classify_quota(&json!({
            "enabled": true, "calls_this_hour": 25, "hour_limit": 30,
            "calls_today": 10, "day_limit": 200, "cost_today": 0.01, "cost_limit": 5.0
        }));
        assert_eq!(near.0, Level::Warn, "{}", near.1);

        // 花费撞线 → WARN 且提示已用尽
        let spent = classify_quota(&json!({
            "enabled": true, "calls_this_hour": 1, "hour_limit": 30,
            "calls_today": 200, "day_limit": 200, "cost_today": 5.0, "cost_limit": 5.0
        }));
        assert_eq!(spent.0, Level::Warn);
        assert!(spent.1.contains("用尽"), "{}", spent.1);

        let off = classify_quota(&json!({ "enabled": false }));
        assert_eq!(off.0, Level::Warn, "关闭配额必须明确警告");
        assert!(off.2.is_some());
    }

    #[test]
    fn wal_gate_catches_missing_wal_and_stale_cache() {
        let empty = WalSummary {
            message_dbs: 0,
            existing: 0,
            wal_present: 0,
            idle: 0,
            busy: 0,
            hot: 0,
        };
        assert_eq!(classify_wal(&empty).0, Level::Warn);

        let stale = WalSummary {
            message_dbs: 4,
            existing: 0,
            wal_present: 0,
            ..empty
        };
        assert_eq!(classify_wal(&stale).0, Level::Warn);

        // 全部文件在，但一个 -wal 都没有 → 监控会漏消息，必须 WARN
        let no_wal = WalSummary {
            message_dbs: 4,
            existing: 4,
            wal_present: 0,
            idle: 0,
            busy: 0,
            hot: 0,
        };
        let (lvl, detail, _) = classify_wal(&no_wal);
        assert_eq!(lvl, Level::Warn);
        assert!(detail.contains("漏消息"), "{detail}");

        // 部分缺 -wal → 仍然 WARN，并指出数量
        let partial = WalSummary {
            message_dbs: 4,
            existing: 4,
            wal_present: 3,
            idle: 2,
            busy: 1,
            hot: 0,
        };
        let (lvl, detail, _) = classify_wal(&partial);
        assert_eq!(lvl, Level::Warn);
        assert!(detail.contains("另有 1 个库"), "{detail}");

        // 全部就绪，即使有 Hot（正在写）也只提示保护闸门，不降级
        let ready = WalSummary {
            message_dbs: 4,
            existing: 4,
            wal_present: 4,
            idle: 2,
            busy: 1,
            hot: 1,
        };
        let (lvl, detail, _) = classify_wal(&ready);
        assert_eq!(lvl, Level::Ok, "{detail}");
        assert!(detail.contains("跳过本轮"), "{detail}");
    }

    #[test]
    fn recent_crash_scan_ignores_unrelated_files() {
        // 只验证过滤逻辑：不会把不是 wxlink-crash-*.txt 的条目当报告（不强依赖真实 TEMP 内容）
        let hits = recent_crash_reports(Duration::from_secs(24 * 3600));
        for (p, _) in &hits {
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("wxlink-crash-") && name.ends_with(".txt"));
        }
    }
}
