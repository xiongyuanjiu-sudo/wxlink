use std::path::Path;
use std::time::Duration;

use wxlink_core::{payload_ipc as ipc, wechat, WxError};

pub fn cmd_status() -> Result<(), WxError> {
    let t0 = std::time::Instant::now();
    let list = wechat::list_processes()?;
    wxlink_core::dbgout!(
        wxlink_core::debug::debug(),
        "list_processes 耗时 {:?}",
        t0.elapsed()
    );
    if list.is_empty() {
        println!("微信没有运行");
        return Ok(());
    }
    println!("微信进程 {} 个:", list.len());
    for p in &list {
        let mark = if p.pid == list[0].pid {
            " <- 主进程"
        } else {
            ""
        };
        println!(
            "  pid={:<6} resp={:<5} threads={:<4} {:.0}MB{}",
            p.pid, p.responding, p.threads, p.memory_mb, mark
        );
    }
    let t1 = std::time::Instant::now();
    let dll = wechat::weixin_dll_path(list[0].pid)?;
    wxlink_core::dbgout!(
        wxlink_core::debug::debug(),
        "weixin_dll_path 耗时 {:?}",
        t1.elapsed()
    );
    wxlink_core::dbgout!(
        wxlink_core::debug::debug(),
        "payload DLL: {} ({} KB)",
        crate::dll_path().display(),
        std::fs::metadata(crate::dll_path())
            .map(|m| m.len() / 1024)
            .unwrap_or(0)
    );
    let size = std::fs::metadata(&dll).map(|m| m.len()).unwrap_or(0);
    println!();
    println!("Weixin.dll: {}", dll.display());
    println!("  大小: {size} 字节");
    println!();
    println!(
        "注入器: {}  {}",
        crate::injector_path().display(),
        if crate::injector_path().is_file() {
            "OK"
        } else {
            "缺失"
        }
    );
    println!(
        "payload: {}  {}",
        crate::dll_path().display(),
        if crate::dll_path().is_file() {
            "OK"
        } else {
            "缺失"
        }
    );
    Ok(())
}

pub fn cmd_discover() -> Result<(), WxError> {
    let main = wechat::main_process()?;
    println!("主进程 pid={}", main.pid);
    println!("注入 payload ...");
    let data = wechat::call_payload(
        main.pid,
        &crate::dll_path(),
        &crate::injector_path(),
        ipc::Op::Discover,
        Duration::from_secs(60),
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&data).unwrap_or_default()
    );
    Ok(())
}

/// 常驻注入控制（仅在无 engine 运行时操作，防止双进程争抢标志文件）。
pub fn cmd_resident(action: Option<&str>) -> Result<(), WxError> {
    let main = wechat::main_process()?;
    let pid = main.pid;

    match action {
        Some("on") => {
            let was = wechat::resident_enabled();
            wechat::set_resident(true)?;
            println!("常驻模式: 已开启");
            if !was {
                println!("下一次请求会注入 DLL 并让它常驻（之后不再注入）。");
            }
            println!();
            println!("预热中（注入第一次）...");
            let svc = wxlink_core::service::Service::new(wxlink_core::service::Config::default());
            // 必须直走 payload：Service::sql 已分流到只读快照，不会加载 DLL。
            match svc.prewarm_resident() {
                Ok(_) => println!("预热完成。"),
                Err(e) => println!("预热失败（不影响后续使用）: {e}"),
            }
            println!();
            cmd_resident_status()
        }
        Some("off") => {
            println!("正在卸载常驻 DLL ...");
            wechat::clear_resident_flag();
            let r = wechat::shutdown_resident(pid, Duration::from_secs(10))?;
            wechat::set_resident(false)?;
            println!(
                "泵线程退出: {}",
                if r.pump_exited {
                    "是"
                } else {
                    "**否（超时）**"
                }
            );
            println!("残留模块数: {}", r.modules_left);
            println!("耗时: {}ms", r.waited.as_millis());
            if r.modules_left == 0 {
                println!();
                println!("✓ 微信进程已干净，没有我们的代码在跑。");
            } else {
                println!();
                println!(
                    "⚠ 还有 {} 份模块没卸掉 —— 重启微信才会彻底清除。",
                    r.modules_left
                );
            }
            Ok(())
        }
        _ => cmd_resident_status(),
    }
}

pub fn cmd_resident_status() -> Result<(), WxError> {
    let main = wechat::main_process()?;
    let pid = main.pid;

    println!("微信主进程 pid = {pid}");
    println!();

    let enabled = wechat::resident_enabled();
    println!(
        "常驻开关:     {}",
        if enabled {
            "开（wxlink-resident.on 存在）"
        } else {
            "关（默认）"
        }
    );

    let (inject_mode, mode_source) = wechat::inject_mode_with_source();
    let mods = wechat::payload_modules(pid)?;
    let (reflective_on, reflective_base) = wechat::probe_reflective_state(pid);
    let instance_mode = if reflective_on {
        Some(wechat::InjectMode::Reflective)
    } else if !mods.is_empty() {
        Some(wechat::InjectMode::LoadLibrary)
    } else {
        None
    };
    println!(
        "注入方式:     {}（来源：{}；标准=LoadLibrary / 反射=手工映射，不进模块表）",
        inject_mode.as_str(),
        mode_source.as_str()
    );
    if let Some(instance_mode) = instance_mode {
        println!("驻留实例方式: {}", instance_mode.as_str());
    } else {
        println!("驻留实例方式: （当前没有驻留实例）");
    }

    let state = ipc::paths::resident_state(pid);
    println!("心跳文件:     {}", state.display());

    let alive = wechat::resident_alive(pid);
    if let Ok(md) = std::fs::metadata(&state) {
        let age = md
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| format!("{}ms 前", d.as_millis()))
            .unwrap_or_else(|| "未知".into());
        let body = std::fs::read_to_string(&state).unwrap_or_default();
        println!("心跳更新:     {age}   内容: {}", body.trim());
    } else {
        println!("心跳更新:     （没有心跳文件 —— DLL 当前不在常驻状态）");
    }
    println!(
        "心跳判定:     {}",
        if alive {
            "新鲜，下次调用会跳过注入"
        } else {
            "过期/不存在，下次调用会注入"
        }
    );

    println!("payload 模块: {} 份", mods.len());
    for m in &mods {
        println!(
            "              base=0x{:X}  size={}  {}",
            m.base, m.size, m.path
        );
    }
    if reflective_on {
        let base = reflective_base
            .map(|b| format!("0x{b:X}"))
            .unwrap_or_else(|| "?".into());
        println!("反射实例:     在场（基址 {base}，不在模块表里）");
    } else {
        println!("反射实例:     不在场");
    }
    println!();

    let visible = mods.len() + usize::from(reflective_on);
    match (enabled, alive, visible) {
        (true, true, 1) => println!("状态：常驻运行中，注入 1 次持续服务。"),
        (true, true, 0) => {
            println!("状态：心跳新鲜但模块不在进程里 —— 心跳可能残留，下次调用会降级注入。")
        }
        (true, true, n) => println!("状态：常驻运行中，但进程里有 {n} 份模块（>1 = 有泄漏）。"),
        (true, false, 0) => println!(
            "状态：常驻已开启但当前未加载（尚未首次使用，或已空闲自动卸载）。下一次 payload 请求会按需重新注入。"
        ),
        (true, false, n) => println!(
            "状态：模块在但没有心跳 —— 泵线程可能已退出，下次调用会重注入（当前 {n} 份模块）。"
        ),
        (false, _, 0) => println!("状态：单次注入模式（默认），每次调用都注入一次。"),
        (false, _, n) => println!("状态：单次注入模式，但有 {n} 份模块残留。"),
    }
    Ok(())
}

/// 列出微信进程已加载模块（纯只读，不注入）。
pub fn cmd_modules(all: bool) -> Result<(), WxError> {
    let main = wechat::main_process()?;
    println!("微信主进程 pid={}", main.pid);
    println!();

    let mods = wechat::list_modules(main.pid)?;
    let payload = wechat::filter_payload_modules(&mods);
    let (reflective_on, reflective_base) = wechat::probe_reflective_state(main.pid);
    let resident_now = wechat::resident_enabled() && wechat::resident_alive(main.pid);

    println!("已加载模块总数: {}", mods.len());
    println!("其中 wxlink payload: {} 份", payload.len());
    if reflective_on {
        let base = reflective_base
            .map(|b| format!("0x{b:X}"))
            .unwrap_or_else(|| "?".into());
        println!("反射加载实例: 在场（基址 {base}；模块表里看不到属于预期）");
    } else {
        println!("反射加载实例: 不在场");
    }
    println!();

    if payload.is_empty() {
        if reflective_on {
            println!("结论：模块表里没有我们的 DLL，但反射加载实例在场（见上）。");
            println!("      反射注入不经过加载器，不在 PEB 模块表里——这是预期形态。");
        } else {
            println!("结论：当前微信进程里没有我们的 DLL。");
            println!("      如果刚刚注入过，说明【假设 A 成立】—— 每次注入都真的卸载了。");
        }
    } else {
        println!("结论：微信进程里有 {} 份 payload 模块。", payload.len());
        println!();
        if payload.len() > 1 {
            println!("  ⚠ 超过 1 份 = 【正在泄漏】");
            println!("    每份都是一个不会退出的模块实例。");
            println!("    这比「要不要做常驻」更紧急，应先修泄漏。");
        } else if resident_now {
            println!("  1 份，且常驻模式开着、心跳新鲜 —— 这是【常驻模式的正常形态】，");
            println!("  不是卸载失败。要卸载请跑 `wxlink resident off`。");
        } else {
            println!("  1 份，但常驻模式没开（或心跳不新鲜）—— 【假设 B 成立】：");
            println!("  单次注入本该在结束时卸载，模块却留着。");
            println!("  跑 `wxlink resident off` 强制清理；清不掉就得重启微信。");
        }
        println!();
        for m in &payload {
            println!(
                "  base=0x{:X}  size={:>9}  name={}  path={}",
                m.base, m.size, m.name, m.path
            );
        }
    }

    if all {
        println!();
        println!("=== 全部模块 ===");
        for m in &mods {
            println!("  0x{:X}  {:>10}  {}", m.base, m.size, m.name);
        }
    }
    Ok(())
}

pub fn cmd_ratelimit() -> Result<(), WxError> {
    use wxlink_core::ratelimit;
    use wxlink_core::service::default_rate_limit_path;

    let path = default_rate_limit_path();
    let cfg = ratelimit::RateLimit::load_cached_or_default(&path);
    println!("配置文件: {}", path.display());
    println!("文件存在: {}", path.is_file());

    if let Some(err) = &cfg.load_error {
        println!();
        println!("╔══════════════════════════════════════════════════╗");
        println!("║  ⚠  限流配置解析失败，当前【完全不限流】         ║");
        println!("╚══════════════════════════════════════════════════╝");
        for line in err.lines() {
            let t = line.trim();
            if t.is_empty() || t == "|" || t.starts_with('|') {
                continue;
            }
            println!("  {t}");
        }
        println!();
        println!("修正后重新运行本命令即可。");
        println!();
    }

    println!("已启用:   {}", !cfg.is_disabled());
    if cfg.is_disabled() && cfg.load_error.is_none() {
        println!("  （未配置 = 完全不限流）");
    }
    println!("配置内容: {cfg:?}");
    println!();
    println!("当前状态: {}", ratelimit::snapshot());
    Ok(())
}

pub fn cmd_sql(db: &str, sql: &str) -> Result<(), WxError> {
    let main = wechat::main_process()?;
    let data = wechat::call_payload(
        main.pid,
        &crate::dll_path(),
        &crate::injector_path(),
        ipc::Op::Sql {
            db: db.to_string(),
            query: sql.to_string(),
        },
        Duration::from_secs(90),
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&data).unwrap_or_default()
    );
    Ok(())
}

pub fn cmd_scan(dll: &str, rva: u32) -> Result<(), WxError> {
    use wxlink_core::scan::PeImage;

    let pe = PeImage::load(Path::new(dll))?;

    println!("DLL: {dll}");
    println!("ImageBase: 0x{:X}", pe.image_base);
    println!("段:");
    for r in &pe.regions {
        println!(
            "  {:<12} RVA 0x{:<9X} 大小 {:<10} 文件偏移 0x{:X}",
            r.name, r.va, r.size, r.raw_offset
        );
    }
    println!();

    println!("=== 查询 RVA 0x{rva:X} ===");
    let Some(bytes) = pe.bytes_at(rva, 32) else {
        return Err(WxError::Other(format!("RVA 0x{rva:X} 不在任何段内")));
    };
    println!("前 32 字节: {}", hex_str(bytes));

    // 优先用 .pdata 的函数表：优化过的代码函数间不一定有 int3 填充，靠 0xCC 猜边界会失准。
    let funcs = pe.pdata_functions();
    let pdata_hit = {
        let idx = funcs.partition_point(|f| f.0 <= rva);
        if idx == 0 {
            None
        } else {
            let f = funcs[idx - 1];
            (rva < f.1).then_some(f)
        }
    };
    if let Some((s, e)) = pdata_hit {
        println!();
        println!(
            "函数起点: 0x{s:X}  (距查询点 {:+} 字节, 来自 .pdata)",
            s as i64 - rva as i64
        );
        println!("函数结束: 0x{e:X}  (长度 {})", e - s);
        if s != rva {
            if let Some(b) = pe.bytes_at(s, 64) {
                println!("起点前 64 字节: {}", hex_str(b));
            }
        }
    } else {
        match pe.find_function_start(rva, 0x200) {
            Some(s) => {
                println!();
                println!(
                    "函数起点: 0x{s:X}  (距查询点 {:+} 字节；.pdata 无记录，按 int3 填充推断)",
                    s as i64 - rva as i64
                );
                if let Some(e) = pe.find_function_end(s, 0x10000) {
                    println!("函数结束: 0x{e:X}  (长度 {})", e - s);
                } else {
                    println!("函数结束: 未找到（可能超过 64KB）");
                }
            }
            None => println!("函数起点: 未找到（.pdata 无记录，前面也没有 int3 填充）"),
        }
    }
    println!();
    println!(".pdata 函数总数: {}", funcs.len());

    println!();
    println!("=== 前 0x120 字节里的 RIP 相对引用（lea/mov）===");
    let Some(code) = pe.bytes_at(rva, 0x120) else {
        return Ok(());
    };
    let mut i = 0usize;
    let mut found = 0;
    while i + 7 <= code.len() && found < 16 {
        let rex = (code[i] & 0xF8) == 0x48;
        let op = code[i + 1];
        if rex && (op == 0x8D || op == 0x8B) && (code[i + 2] & 0xC7) == 0x05 {
            let disp = i32::from_le_bytes([code[i + 3], code[i + 4], code[i + 5], code[i + 6]]);
            let insn_rva = rva as i64 + i as i64;
            let target = insn_rva + 7 + disp as i64;
            let what = if op == 0x8D { "lea" } else { "mov" };
            let sec = pe
                .region_of(target.clamp(0, u32::MAX as i64) as u32)
                .map(|r| r.name)
                .unwrap_or("?");
            println!("  +0x{:03X}: {what} -> RVA 0x{:X} ({sec})", i, target);
            found += 1;
            i += 7;
            continue;
        }
        i += 1;
    }
    if found == 0 {
        println!("  （无）");
    }

    println!();
    println!("提示：把「函数起点」填入 profile 的 [rva] 段；也可以直接用 `wxlink adapt` 自动定位大部分字段。");
    Ok(())
}

fn hex_str(b: &[u8]) -> String {
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut out = String::new();
    for (i, c) in hex.chars().enumerate() {
        if i > 0 && i % 32 == 0 {
            out.push_str("\n            ");
        }
        out.push(c);
    }
    out
}
