use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wxlink_core::census;
use wxlink_core::cipher;
use wxlink_core::keyfind;
use wxlink_core::parse::{decode_hex, parse_message};
use wxlink_core::payload_ipc as ipc;
use wxlink_core::service::{Config, Service};
use wxlink_core::wechat;
use wxlink_core::WxError;

pub fn cmd_types(all: bool, sample: bool) -> Result<(), WxError> {
    let svc = Service::new(Config::default());
    let t0 = std::time::Instant::now();
    let c = census::census(&svc)?;
    let dt = t0.elapsed();

    println!("=== 库概况 ===");
    for d in &c.dbs {
        println!("  {:<16} {:>4} 张表  {:>9} 条", d.db, d.tables, d.messages);
    }
    println!();
    println!(
        "共 {} 个库 / {} 张表 / {} 条消息   ({} 次查询失败)   耗时 {:.1}s",
        c.dbs.len(),
        c.dbs.iter().map(|d| d.tables).sum::<usize>(),
        c.total,
        c.failures,
        dt.as_secs_f64()
    );

    let closed = census::closed_dbs(&svc);
    if !closed.is_empty() {
        println!();
        println!("注意：以下库在磁盘上存在但**微信当前没打开**，无法普查：");
        for db in &closed {
            println!("  {db}");
        }
        println!("  （微信按需打开库；上面的统计只覆盖已打开的库）");
    }

    println!();
    println!("=== 按基础类型（local_type 低 32 位）===");
    let mut by_base: Vec<(String, i64)> = c.by_base().into_iter().collect();
    by_base.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (k, n) in &by_base {
        let pct = if c.total > 0 {
            *n as f64 * 100.0 / c.total as f64
        } else {
            0.0
        };
        println!("  {:<16} {:>9}  ({:>5.1}%)", k, n, pct);
    }

    println!();
    println!("=== 按解析分支（应用消息按子类型拆开）===");
    let mut by_kind: Vec<(String, i64)> = c.by_kind().into_iter().collect();
    by_kind.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (k, n) in &by_kind {
        let pct = if c.total > 0 {
            *n as f64 * 100.0 / c.total as f64
        } else {
            0.0
        };
        println!("  {:<20} {:>9}  ({:>5.1}%)", k, n, pct);
    }

    if all {
        println!();
        println!("=== 全部原始类型值 ===");
        println!(
            "  {:<16} {:<14} {:<6} {:<6} {:<14} 条数",
            "类型值", "十六进制", "base", "sub", "子类型名"
        );
        for t in &c.types {
            println!(
                "  {:<16} 0x{:<12X} {:<6} {:<6} {:<14} {}",
                t.raw, t.raw, t.base, t.sub, t.sub_name, t.count
            );
        }
    }

    let unc = c.uncovered();
    if !unc.is_empty() {
        println!();
        println!("=== 解析器尚未覆盖的类型（TODO）===");
        for t in unc.iter().take(30) {
            println!(
                "  raw={:<16} base={:<6} sub={:<6} 条数={}",
                t.raw, t.base, t.sub, t.count
            );
        }
        if unc.len() > 30 {
            println!("  ... 还有 {} 种", unc.len() - 30);
        }
        println!();
        println!("提示：按上表的 base/sub 在 parse.rs 里加分支。");

        if sample {
            let raws: Vec<i64> = unc.iter().map(|t| t.raw).collect();
            println!();
            println!("=== 样本消息（解压后）===");
            match census::find_samples(&svc, &raws, 200) {
                Ok(map) => {
                    for t in &unc {
                        println!();
                        println!(
                            "--- raw={} (base={} sub={}) 共 {} 条 ---",
                            t.raw, t.base, t.sub, t.count
                        );
                        match map.get(&t.raw) {
                            Some(s) => {
                                println!(
                                    "  位置: {} / {} / local_id={}",
                                    s.db, s.table, s.local_id
                                );
                                let bytes = decode_hex(&s.hex).unwrap_or_default();
                                let p = parse_message(t.raw, &bytes);
                                println!("  kind={} text={:?}", p.kind, p.text);
                                if let Some(e) = &p.error {
                                    println!("  error={e}");
                                }
                                for (k, v) in &p.detail {
                                    println!(
                                        "  detail.{k} = {}",
                                        v.chars().take(120).collect::<String>()
                                    );
                                }
                                if let Some(raw) =
                                    wxlink_core::parse::debug_dump(t.raw, &bytes, 1200)
                                {
                                    println!("  原始内容:");
                                    for line in raw.lines().take(30) {
                                        println!("    {line}");
                                    }
                                }
                            }
                            None => println!("  （没找到样本 —— 可能在没打开的库里）"),
                        }
                    }
                }
                Err(e) => println!("  取样失败: {e}"),
            }
        }
    } else {
        println!();
        println!("解析器已覆盖全部 {} 种类型。", c.types.len());
    }

    Ok(())
}

/// 用真实消息验证解析器覆盖率。
pub fn cmd_selftest(limit: usize, only: Option<String>) -> Result<(), WxError> {
    let svc = Service::new(Config::default());
    let dbs = census::message_dbs(&svc)?;
    if dbs.is_empty() {
        return Err(WxError::Database("没有已打开的 message 库".into()));
    }

    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut errors: BTreeMap<String, usize> = BTreeMap::new();
    let mut bad: Vec<(String, String, String)> = Vec::new();
    let mut total = 0usize;
    let mut samples: BTreeMap<String, String> = BTreeMap::new();

    for db in &dbs {
        let tables = match census::tables_in(&svc, db) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("  [{db}] 读取表列表失败: {e}");
                continue;
            }
        };
        for chunk in tables.chunks(20) {
            // 保证整批行数不超过 query::MAX_ROWS(500)，防止后半 chunk 的表被静默截断。
            let per_table = limit.clamp(1, (500 / chunk.len().max(1)).max(1));
            let mut sql = String::new();
            for (k, name) in chunk.iter().enumerate() {
                if k > 0 {
                    sql.push_str(" UNION ALL ");
                }
                sql.push_str(&format!(
                    "SELECT {k}, local_type, hex(substr(message_content,1,20000)) \
                     FROM (SELECT local_type, message_content FROM \"{name}\" LIMIT {per_table})"
                ));
            }
            let results = match svc.sql_batch(vec![(db.clone(), sql)]) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("  [{db}] sql_batch 失败: {e}");
                    continue;
                }
            };
            for r in results {
                if let Some(e) = &r.error {
                    eprintln!(
                        "  [{db}] SQL 错误: {}",
                        e.chars().take(200).collect::<String>()
                    );
                    continue;
                }
                for row in &r.rows {
                    if row.len() < 3 {
                        continue;
                    }
                    let ty: i64 = row[1].parse().unwrap_or(0);
                    let bytes = decode_hex(&row[2]).unwrap_or_default();
                    let p = parse_message(ty, &bytes);
                    if let Some(want) = &only {
                        if &p.kind != want {
                            continue;
                        }
                        total += 1;
                        println!("=== kind={} raw_type={} ===", p.kind, ty);
                        println!("  text: {}", p.text);
                        if let Some(e) = &p.error {
                            println!("  error: {e}");
                        }
                        if let Some(d) = wxlink_core::parse::debug_dump(ty, &bytes, 3000) {
                            for line in d.lines().take(60) {
                                println!("  | {line}");
                            }
                        }
                        println!();
                        if total >= limit {
                            return Ok(());
                        }
                        continue;
                    }
                    total += 1;
                    *kinds.entry(p.kind.clone()).or_insert(0) += 1;
                    samples
                        .entry(p.kind.clone())
                        .or_insert_with(|| p.text.clone());
                    if let Some(e) = &p.error {
                        *errors.entry(e.clone()).or_insert(0) += 1;
                        if bad.len() < 15 {
                            let idx: usize = row[0].parse().unwrap_or(usize::MAX);
                            let table = chunk.get(idx).map(String::as_str).unwrap_or("?");
                            let dump =
                                wxlink_core::parse::debug_dump(ty, &bytes, 400).unwrap_or_default();
                            bad.push((format!("{db}/{table} ty={ty}"), p.kind.clone(), dump));
                        }
                    }
                }
            }
        }
    }

    println!("=== 解析结果分布（{total} 条真实消息）===");
    let mut kv: Vec<(String, usize)> = kinds.into_iter().collect();
    kv.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (k, n) in &kv {
        let pct = if total > 0 {
            *n as f64 * 100.0 / total as f64
        } else {
            0.0
        };
        println!("  {k:<20} {n:>7}  ({pct:>5.1}%)");
    }

    println!();
    println!("=== 每种类型的一句话摘要 ===");
    let mut sk: Vec<(String, String)> = samples.into_iter().collect();
    sk.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, t) in &sk {
        println!("  {k:<18} {t}");
    }

    if errors.is_empty() {
        println!();
        println!("没有解析失败。");
    } else {
        println!();
        println!("=== 失败原因 ===");
        for (e, n) in &errors {
            println!("  {e:<28} {n}");
        }
        println!();
        println!("=== 失败样本（最多 15 条）===");
        for (where_, kind, dump) in &bad {
            println!();
            println!("--- {where_}  kind={kind} ---");
            for line in dump.lines().take(12) {
                println!("    {line}");
            }
        }
    }
    Ok(())
}

/// 从微信内存取 SQLCipher 主密钥。
pub fn cmd_key(db: Option<String>) -> Result<(), WxError> {
    let main = wechat::main_process()?;
    println!("微信主进程 pid={}", main.pid);

    let target = match db {
        Some(p) => PathBuf::from(p),
        None => {
            let base = guess_db_dir()
                .ok_or_else(|| WxError::Other("猜不出库目录，请手动指定库路径".into()))?;
            let mut best: Option<(PathBuf, u64)> = None;
            for name in [
                "message_2.db",
                "message_0.db",
                "message_1.db",
                "message_3.db",
            ] {
                let p = base.join(name);
                if let Ok(m) = std::fs::metadata(&p) {
                    if best.as_ref().map(|(_, s)| m.len() > *s).unwrap_or(true) {
                        best = Some((p, m.len()));
                    }
                }
            }
            best.map(|(p, _)| p)
                .ok_or_else(|| WxError::Other("没找到 message_*.db".into()))?
        }
    };

    println!("样本库: {}", target.display());
    let head = cipher::read_head(&target, cipher::DEFAULT_PAGE_SIZE)?;
    println!(
        "文件头: {}",
        head.iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );

    println!();
    println!("=== 第一步：零注入 salt 指针链定位（仅 PROCESS_VM_READ）===");
    let t0 = std::time::Instant::now();
    if let Some(f) = keyfind::find_key_via_salt(main.pid, &head)? {
        println!();
        println!("=== 通过 salt 指针链找到密钥（零注入）===");
        report_key(&f, t0.elapsed());
        save_key_cache(&f, &target);
        return Ok(());
    }
    println!("  salt 指针链未命中，继续句柄附近扫描");

    println!();
    println!("=== 第二步：查已知 sqlite3 句柄附近 ===");
    let mut handles: Vec<usize> = Vec::new();
    match wechat::call_payload(
        main.pid,
        &crate::dll_path(),
        &crate::injector_path(),
        ipc::Op::Discover,
        std::time::Duration::from_secs(90),
    ) {
        Ok(v) => {
            if let Some(arr) = v.get("dbs").and_then(|x| x.as_array()) {
                for d in arr {
                    if let Some(s) = d.get("ptr").and_then(|x| x.as_str()) {
                        if let Ok(n) = usize::from_str_radix(
                            s.trim_start_matches("0x").trim_start_matches("0X"),
                            16,
                        ) {
                            handles.push(n);
                        }
                    }
                }
            }
            println!("  找到 {} 个句柄", handles.len());
        }
        Err(e) => println!("  句柄发现失败（继续全内存扫描）: {e}"),
    }

    if !handles.is_empty() {
        match keyfind::find_key_near_handles(main.pid, &head, &handles, 64 * 1024)? {
            Some(f) => {
                println!();
                println!("=== 在句柄附近找到密钥 ===");
                report_key(&f, t0.elapsed());
                save_key_cache(&f, &target);
                return Ok(());
            }
            None => println!("  句柄附近没找到，继续全内存扫描"),
        }
    }

    println!();
    println!("=== 第二步：全堆内存扫描 ===");
    println!("扫描微信内存（优先堆区，找到就停）...");

    let mut last_report = std::time::Instant::now();
    let mut found = keyfind::find_key_with_progress(main.pid, &head, 0, &mut |s| {
        if last_report.elapsed().as_secs() >= 4 {
            eprintln!(
                "  ... {} 区域 / {:.0} MB / {} 个候选",
                s.regions,
                s.bytes as f64 / (1024.0 * 1024.0),
                s.candidates
            );
            last_report = std::time::Instant::now();
        }
    })?;

    match found.take() {
        Some(f) => {
            println!();
            println!("=== 找到密钥 ===");
            report_key(&f, t0.elapsed());
            save_key_cache(&f, &target);
            Ok(())
        }
        None => {
            println!();
            println!("没找到密钥（耗时 {:.2}s）", t0.elapsed().as_secs_f64());
            println!("可能原因：");
            println!("  1. 需要管理员权限（读别的进程内存）");
            println!("  2. 该库没被微信打开（密钥不在内存里）");
            println!("  3. KDF 变体不在已知的 4 种里");
            Ok(())
        }
    }
}

fn report_key(found: &keyfind::FoundKey, elapsed: std::time::Duration) {
    let hex: String = found.check.key.iter().map(|b| format!("{b:02x}")).collect();
    println!("  值        : {hex}");
    if found.sqlcipher4 {
        println!(
            "  格式      : 标准 SQLCipher 4（page_size={}, reserve={}，HMAC-SHA512 已校验）",
            found.check.page_size, found.check.reserve
        );
    } else {
        println!("  KDF 变体  : {}", found.check.variant.name());
    }
    if let Some(c) = found.combo {
        println!("  参数组合  : {}", c.describe());
    }
    println!("  内存地址  : 0x{:X}", found.address);
    println!("  hex 形式  : x'{hex}'");
    println!();
    println!(
        "扫描统计: {} 区域 / {:.1} MB / {} 个候选 / {} 次读失败 / 耗时 {:.2}s",
        found.stats.regions,
        found.stats.bytes as f64 / (1024.0 * 1024.0),
        found.stats.candidates,
        found.stats.read_failures,
        elapsed.as_secs_f64()
    );
}

fn save_key_cache(found: &keyfind::FoundKey, sample: &Path) {
    let hex: String = found.check.key.iter().map(|b| format!("{b:02x}")).collect();
    // 多库缓存按 salt 分开存；旧的单密钥文件继续保留，兼容旧版 decrypt。
    if let Ok(head) = cipher::read_head(sample, cipher::DEFAULT_PAGE_SIZE) {
        if let Ok(salt) = <[u8; 16]>::try_from(&head[..16.min(head.len())]) {
            if let Err(e) = super::keyring::remember(&salt, &found.check.key, sample) {
                println!("警告: 写多库密钥缓存失败: {e}");
            }
        }
    }
    let json = serde_json::json!({
        "key_hex": hex,
        "variant": found.check.variant.name(),
        "page_size": found.check.page_size,
        "reserve": found.check.reserve,
        "sample_db": sample.display().to_string(),
    });
    let cache = super::key_cache_path();
    match std::fs::write(
        &cache,
        serde_json::to_string_pretty(&json).unwrap_or_default(),
    ) {
        Ok(_) => {
            println!();
            println!("密钥已缓存: {}", cache.display());
            println!("SQLCipher 连接串: PRAGMA key = \"x'{hex}'\";");
            println!(
                "离线解密命令: wxlink decrypt \"{}\" \"<输出明文.db>\" --key {hex}",
                sample.display()
            );
        }
        Err(e) => println!("警告: 写密钥缓存失败: {e}"),
    }
}

fn guess_db_dir() -> Option<PathBuf> {
    let p = std::env::temp_dir().join("wxlink-handles.json");
    if let Ok(text) = std::fs::read_to_string(p) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(dir) = v.get("handles").and_then(|x| x.as_array()).and_then(|a| {
                a.iter()
                    .filter_map(|h| h.get("path").and_then(|x| x.as_str()))
                    .find(|p| p.contains("\\db_storage\\message\\"))
                    .and_then(|p| Path::new(p).parent().map(|d| d.to_path_buf()))
            }) {
                return Some(dir);
            }
        }
    }
    // 没跑过注入时没有句柄缓存：直接按微信 4.x 默认目录找，避免零注入流程依赖旧 payload。
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(home).join("Documents").join("xwechat_files"));
    }
    if let Some(od) = std::env::var_os("OneDrive") {
        roots.push(PathBuf::from(od).join("Documents").join("xwechat_files"));
    }
    let mut best: Option<(PathBuf, u64)> = None;
    for root in roots {
        let Ok(accounts) = std::fs::read_dir(&root) else {
            continue;
        };
        for account in accounts.flatten() {
            let dir = account.path().join("db_storage").join("message");
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("message_") || !name.ends_with(".db") {
                    continue;
                }
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                if best.as_ref().map(|(_, s)| meta.len() > *s).unwrap_or(true) {
                    best = Some((dir.clone(), meta.len()));
                }
            }
        }
    }
    best.map(|(dir, _)| dir)
}
