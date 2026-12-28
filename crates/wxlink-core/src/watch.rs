//! 消息监控 —— 批量指纹比对，不 hook 任何函数。
//!
//! # 血泪教训（两次崩溃）
//!
//! | 尝试 | 做法 | 结果 |
//! |---|---|---|
//! | 1 | 对 700+ 张表逐个 `SELECT count(*)` | 微信卡死 45 秒 |
//! | 2 | 同上 + 每张表在 4 个库里各试一遍 | **微信崩溃** |
//!
//! # 正确做法：批量指纹
//!
//! 旧项目的 `02-monitor.cpp` 早就解决了这个问题，我没先看就动手了。
//! 它的做法是把 100 张表合成**一条** SQL：
//!
//! ```sql
//! SELECT 0, MAX(local_id) FROM "Msg_a"
//! UNION ALL SELECT 1, MAX(local_id) FROM "Msg_b"
//! UNION ALL ...  (100 张)
//! ```
//!
//! 700 张表只需要 **7 次查询**，而不是 700 次。
//!
//! 而且 `MAX(local_id)` 走主键索引，是 O(1)，不是全表扫描。
//!
//! # 表清单缓存
//!
//! 发现表也要成本（查 sqlite_master）。所以：
//!
//! 1. 第一次发现后**存到本地 JSON**
//! 2. 之后直接读缓存，不再扫 sqlite_master
//! 3. 提供 `--refresh` 强制重新发现

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Result, WxError};
use crate::payload_ipc as ipc;
use crate::service::Service;

// 同名表可分布在不同分库，游标和失败记录都要按 (库名, 表名) 区分。
type TableKey = (String, String);
type Cursors = HashMap<TableKey, i64>;

/// 跨 `Watcher` 实例共享的游标表（由 monitor start 闭包持有，随每次重建传给新 Watcher）。
pub type SharedCursors = std::sync::Arc<std::sync::Mutex<HashMap<(String, String), i64>>>;

pub fn new_shared_cursors() -> SharedCursors {
    std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()))
}

/// 重建 Watcher 后合并游标：仍被监控且旧游标落后于 fresh `MAX(local_id)` 的表恢复旧游标，
/// 并把所在库列入 `dirty_dbs`（调用方需对它们 `wal.forget_dbs`，否则 `scan_once` 的 WAL mtime
/// 预筛会以为库没变化而直接跳过，空窗积压就永远扫不出来）。
///
/// 新出现的表取 fresh 游标（不回放整库历史）；旧游标异常大于 fresh（如库重建）时不设置高于
/// fresh 的游标，避免跳过 cur_fp..old 之间的未来新消息，也不低于 fresh 基线。
pub fn merge_preserved_cursors(
    fresh_fp: &HashMap<(String, String), i64>,
    old_shared: &HashMap<(String, String), i64>,
) -> (HashMap<(String, String), i64>, Vec<String>) {
    let mut merged = HashMap::with_capacity(fresh_fp.len());
    let mut dirty_dbs = std::collections::BTreeSet::new();
    for (key, &fresh) in fresh_fp {
        match old_shared.get(key) {
            Some(&old) if old < fresh => {
                merged.insert(key.clone(), old);
                dirty_dbs.insert(key.0.clone());
            }
            _ => {
                merged.insert(key.clone(), fresh);
            }
        }
    }
    (merged, dirty_dbs.into_iter().collect())
}

/// 共享表只按单调 `max` 写回游标：旧监视线程停止前最后一轮迟到的小游标不能覆盖新游标。
/// 调用方只传本 watcher 负责的表的游标（`Watcher::cursors` 天然只含 `self.tables` 的键）。
pub fn merge_cursors_monotonic(
    shared_map: &mut HashMap<(String, String), i64>,
    new_cursors: &HashMap<(String, String), i64>,
) {
    for (key, &val) in new_cursors {
        shared_map
            .entry(key.clone())
            .and_modify(|cur| *cur = (*cur).max(val))
            .or_insert(val);
    }
}

pub use wxlink_message::WatchedMessage;

/// 表清单缓存（本地 JSON）。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TableCache {
    /// 建缓存时的微信版本，版本变了要重扫
    pub weixin_version: String,
    /// [(库名, 表名)]
    pub tables: Vec<(String, String)>,
}

fn cache_path() -> PathBuf {
    crate::runtime::RuntimePaths::table_cache_file()
}

impl TableCache {
    pub fn load() -> Option<Self> {
        let s = std::fs::read_to_string(cache_path()).ok()?;
        serde_json::from_str(&s).ok()
    }

    pub fn save(&self) {
        let path = cache_path();
        // 缓存可重建，诊断和只读加载不创建目录。
        let write = || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, serde_json::to_vec(self)?)
        };
        if let Err(e) = write() {
            tracing::warn!("保存表清单缓存 {} 失败：{e}", path.display());
        }
    }
}

/// 发现所有消息表（每张表属于哪个库）。
///
/// **这一步很重**，只在缓存失效时做一次。
///
/// 注意：不做 `count(*)` 判断表是否有数据 —— 那个操作让我们崩了两次。
/// 空表在后续的 `MAX(local_id)` 里会返回 NULL，自然被过滤掉。
pub fn discover_tables(svc: &Service) -> Result<TableCache> {
    // 先用一次 discover 知道哪些库真的打开了（省得对没打开的库白白注入）；
    // 瞬时错误不能静默覆盖磁盘上的 TableCache 为空表清单。
    let discovered = svc.call(ipc::Op::Discover)?;
    let available: Vec<String> = discovered
        .get("dbs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("basename").and_then(|x| x.as_str()))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();

    let tables = query_message_tables(svc, &available);

    let cache = TableCache {
        weixin_version: current_weixin_version(),
        tables,
    };
    if !cache.tables.is_empty() {
        cache.save();
    }
    Ok(cache)
}

/// 从 `available` 里筛出真实数字消息分片，一次 `sql_batch` 查出全部 `Msg_` 表（不写本地缓存）。
///
/// 表清单按排序后的库名顺序、再按各库 `sqlite_master` 返回顺序汇总；单库失败只跳过该库，
/// 批量整体失败也返回已收集结果（不抛错），与原逐库 `svc.sql` 失败只 debug 跳过的容错一致。
fn query_message_tables(svc: &Service, available: &[String]) -> Vec<(String, String)> {
    let mut msg_dbs: Vec<String> = available
        .iter()
        .filter(|name| crate::discover::is_message_db_name(name))
        .cloned()
        .collect();
    msg_dbs.sort();
    msg_dbs.dedup();
    if msg_dbs.is_empty() {
        return Vec::new();
    }

    let sql = "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'";
    let queries: Vec<(String, String)> = msg_dbs
        .iter()
        .map(|db| (db.clone(), sql.to_string()))
        .collect();
    let results = match svc.sql_batch(queries) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("批量发现消息表失败: {e}");
            return Vec::new();
        }
    };

    let mut tables: Vec<(String, String)> = Vec::new();
    for db in &msg_dbs {
        let Some(r) = results.iter().find(|r| r.db.as_str() == db.as_str()) else {
            continue;
        };
        if let Some(e) = &r.error {
            tracing::debug!("跳过 {db}: {e}");
            continue;
        }
        for row in &r.rows {
            if let Some(name) = row.first() {
                if crate::session::is_msg_table(name) {
                    tables.push((db.clone(), name.clone()));
                }
            }
        }
    }
    tables
}

/// 当前微信版本（从 DLL 大小反推 profile 名）。
///
/// 拿不到就返回空串 —— 这个值只用于缓存标注，不参与安全判断。
fn current_weixin_version() -> String {
    crate::wechat::main_process()
        .ok()
        .and_then(|p| crate::wechat::weixin_dll_path(p.pid).ok())
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| {
            let dir = crate::service::default_profiles_dir();
            crate::profile::ProfileSet::load_dir(&dir)
                .ok()
                .and_then(|set| set.find_by_size(m.len()))
                .map(|p| p.meta.weixin_version)
        })
        .unwrap_or_default()
}

/// 拿表清单：优先缓存，没有就发现一次。
pub fn ensure_tables(svc: &Service, refresh: bool) -> Result<TableCache> {
    if !refresh {
        if let Some(c) = TableCache::load() {
            if !c.tables.is_empty() {
                return Ok(c);
            }
        }
    }
    discover_tables(svc)
}

/// 批量取每张表的 max(local_id)。
///
/// # 关键优化：每个库只用一条 SQL
///
/// 第一版按 FINGER_CHUNK 分块，572 张表要 20 条 SQL，
/// 每条都要一次注入（约 0.9 秒），一轮就是 18 秒 —— **比监控间隔还长**。
///
/// 现在改成：把同一个库的所有表拼进**一条** SQL。
/// SQLite 完全能处理几百个 UNION ALL 分支，实测 200 张表一条 SQL 约 1.5 秒。
///
/// 代价：SQL 字符串变长（约 20KB），但只注入一次，总耗时反而大幅下降。
/// 批量取每张表的 max(local_id)；同时返回因错误/忙跳过的库名，避免误提交 WAL 状态。
fn fingerprints(svc: &Service, tables: &[(String, String)]) -> Result<(Cursors, Vec<String>)> {
    let mut out = HashMap::new();
    let mut failed_dbs: Vec<String> = Vec::new();
    if tables.is_empty() {
        return Ok((out, failed_dbs));
    }

    // 按库分组
    let mut by_db: HashMap<&str, Vec<&str>> = HashMap::new();
    for (db, t) in tables {
        by_db.entry(db.as_str()).or_default().push(t.as_str());
    }

    const PER_BATCH: usize = 25;
    let mut queries: Vec<(String, String)> = Vec::new();
    let mut meta: Vec<(&str, &[&str])> = Vec::new();

    for (db, names) in &by_db {
        for chunk in names.chunks(PER_BATCH) {
            use std::fmt::Write;
            let mut sql = String::with_capacity(chunk.len() * 60);
            sql.push_str("SELECT");
            for (k, name) in chunk.iter().enumerate() {
                if k > 0 {
                    sql.push_str(" UNION ALL SELECT");
                }
                let _ = write!(sql, " {k}, MAX(local_id) FROM \"{name}\"");
            }
            queries.push(((*db).to_string(), sql));
            meta.push((*db, chunk));
        }
    }

    if queries.is_empty() {
        return Ok((out, failed_dbs));
    }

    let results = svc.sql_batch(queries)?;

    for (idx, (db, names)) in meta.iter().enumerate() {
        let Some(r) = results.get(idx) else {
            // 响应数量短于查询数量时，未返回的库必须标记失败，避免外层漏刷新 WAL。
            if !failed_dbs.iter().any(|d| d == db) {
                failed_dbs.push((*db).to_string());
            }
            continue;
        };
        if r.error.is_some() {
            if !failed_dbs.iter().any(|d| d == db) {
                failed_dbs.push((*db).to_string());
            }
            continue;
        }
        for row in &r.rows {
            if row.len() < 2 {
                continue;
            }
            let k: usize = row[0].parse().unwrap_or(usize::MAX);
            if k >= names.len() {
                continue;
            }
            if let Ok(v) = row[1].parse::<i64>() {
                out.insert(((*db).to_string(), names[k].to_string()), v);
            }
        }
    }

    Ok((out, failed_dbs))
}

/// 拿所有库的文件路径（用于 mtime 预筛）。
///
/// 实时只读层的 `Discover` 直接枚举账号的 db_storage，不注入、不读旧句柄缓存。
/// 旧 `%TEMP%\wxlink-handles.json` 可能来自另一个账号或上一次微信进程，不能作为
/// 快照来源；只有显式注入后端不可用时才退回读它。
fn discover_db_paths(svc: &Service) -> Result<Vec<(String, std::path::PathBuf)>> {
    let v = match svc.call(ipc::Op::Discover) {
        Ok(v) => v,
        Err(error) => {
            if let Ok(text) =
                std::fs::read_to_string(std::env::temp_dir().join("wxlink-handles.json"))
            {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(arr) = v.get("handles").and_then(|x| x.as_array()) {
                        let mut out = Vec::new();
                        for h in arr {
                            let Some(name) = h.get("basename").and_then(|x| x.as_str()) else {
                                continue;
                            };
                            let Some(path) = h.get("path").and_then(|x| x.as_str()) else {
                                continue;
                            };
                            out.push((name.to_string(), std::path::PathBuf::from(path)));
                        }
                        if !out.is_empty() {
                            return Ok(out);
                        }
                    }
                }
            }
            return Err(error);
        }
    };
    let mut out = Vec::new();
    if let Some(arr) = v.get("dbs").and_then(|x| x.as_array()) {
        for d in arr {
            let Some(name) = d.get("basename").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(path) = d.get("path").and_then(|x| x.as_str()) else {
                continue;
            };
            out.push((name.to_string(), std::path::PathBuf::from(path)));
        }
    }
    Ok(out)
}

/// 只监控指定会话。
///
/// 步骤：
///
/// 1. 把 target 转成表名（`Msg_<md5>`）
/// 2. 找到表在哪个库（查 sqlite_master，只查这几个库）
/// 3. 记下当前 max(local_id)
/// 4. 轮询：mtime 预筛 -> 只查这几张表
fn watch_selected(
    svc: &Service,
    seconds: f64,
    targets: &[String],
    on_batch: &mut impl FnMut(&[WatchedMessage]),
) -> Result<(usize, usize)> {
    let mut w = build_watcher_for_targets(svc, targets)?;
    let tables_len = w.table_count();

    let clamped_secs = if seconds.is_finite() {
        seconds.clamp(1.0, 300.0)
    } else {
        1.0
    };
    let deadline = Instant::now() + Duration::from_secs_f64(clamped_secs);
    let mut total = 0usize;
    let mut idle = 0u32;

    while Instant::now() < deadline {
        let msgs = w.scan_once(svc)?;
        if !msgs.is_empty() {
            total += msgs.len();
            // 昵称解析已经在 scan_once 里做完了（见那里的注释），
            // 这里不再重复 —— 重复调虽然走缓存不花钱，但会让
            // 人误以为"只有这条路才需要补名字"。
            on_batch(&msgs);
            idle = 0;
        } else {
            idle = idle.saturating_add(1);
        }
        let sleep_ms = if idle == 0 {
            300
        } else {
            (300u64 << idle.min(2)).min(1500)
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
    }

    Ok((total, tables_len))
}

/// 为指定 targets 构建 watcher（定位表在哪些库、prime 游标）。
///
/// 这是 `watch_selected` 和 `spawn_watch` 的公共前置步骤。
fn build_watcher_for_targets(svc: &Service, targets: &[String]) -> Result<Watcher> {
    // 1) target -> 表名
    let mut wanted: Vec<(String, String)> = Vec::new(); // (table, target)
    for t in targets {
        let table = if crate::session::is_msg_table(t) {
            t.clone()
        } else {
            crate::session::table_of(t)
        };
        wanted.push((table, t.clone()));
    }

    let dbs = discover_db_paths(svc)?;

    // 2) 找出每张表在哪个库
    //
    // ★ 合并成一次 sql_batch：早期是每张表、每个库各查一次，
    //   filehelper 要查 5 个库 = 5 次注入 = 5 秒。
    // 只用数字消息分片，排除 message_fts.db / message_resource.db 等辅助库。
    let mut msg_dbs: Vec<String> = dbs
        .iter()
        .map(|(db, _)| db.as_str())
        .filter(|db| crate::discover::is_message_db_name(db))
        .map(str::to_string)
        .collect();
    msg_dbs.sort();
    msg_dbs.dedup();

    // 每个分片只查 1 条 sqlite_master 拿全量 Msg_ 表名，而不是 (wanted 表数 × 分片数) 条 count(*)。
    let schema_sql = "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'";
    let queries: Vec<(String, String)> = msg_dbs
        .iter()
        .map(|db| (db.clone(), schema_sql.to_string()))
        .collect();

    // ★ 一个会话的表可能在**多个库**里同时存在！
    //
    // 踩过的坑：一开始找到第一个库就 break，结果 filehelper 的表在
    // message_0/1/2/3.db 里都有，代码永远选 message_0.db（旧消息），
    // 而新消息写在 message_3.db —— 表现为"监控永远捕获不到"。
    //
    // 现在把所有含该表的库都加进来。
    let mut tables: Vec<(String, String)> = Vec::new();
    if !queries.is_empty() {
        let results = svc.sql_batch(queries)?;
        // sql_batch 结果与 queries 顺序一一对应（与 fingerprints 相同的对齐约定）；
        // 预收每库存在的表名集合，再按 wanted 外层、msg_dbs 内层组装，保持原 Vec<(库,表)> 顺序规则。
        let present_by_db: Vec<std::collections::HashSet<&str>> = (0..msg_dbs.len())
            .map(|idx| {
                results
                    .get(idx)
                    .filter(|r| r.error.is_none())
                    .map(|r| {
                        r.rows
                            .iter()
                            .filter_map(|row| row.first().map(String::as_str))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();

        for (table, _) in &wanted {
            let mut found_any = false;
            for (db_idx, db) in msg_dbs.iter().enumerate() {
                if present_by_db
                    .get(db_idx)
                    .is_some_and(|set| set.contains(table.as_str()))
                {
                    tables.push((db.clone(), table.clone()));
                    found_any = true;
                }
            }
            if !found_any {
                tracing::warn!("{table} 不在任何已打开的库里（会话可能没加载过）");
            }
        }
    }

    tracing::debug!("命中 {} 个 (库,表) 组合", tables.len());

    tracing::debug!("只监控 {} 张表（全量是 572 张）", tables.len());

    // ★ mtime 预筛只盯**相关的库**。
    //
    // 踩过的坑：一开始传了全部 35 个库，结果微信后台一直在写
    // session.db-wal / message_fts.db-wal，预筛永远"有变化"，
    // 每轮都要注入查一次 —— 4 秒一次，白烧 CPU。
    //
    // 现在只传目标表所在的库：filehelper 只在 message_3.db，
    // 那就只盯 message_3.db-wal。
    let relevant_dbs: Vec<(String, std::path::PathBuf)> = dbs
        .into_iter()
        .filter(|(db, _)| tables.iter().any(|(t_db, _)| t_db == db))
        .collect();

    tracing::debug!(
        "mtime 只盯 {} 个库: {:?}",
        relevant_dbs.len(),
        relevant_dbs
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
    );

    let mut table_rooms: HashMap<String, String> = HashMap::new();
    for (table, target) in &wanted {
        if target.ends_with("@chatroom") {
            table_rooms.insert(table.clone(), target.clone());
        }
    }
    let mut w = Watcher::new(tables.clone(), relevant_dbs);
    w.set_table_rooms(table_rooms);
    w.prime(svc)?;
    Ok(w)
}

/// 拉取多张表的新消息（**一次注入**）。
///
/// # 为什么 `is_self` 不能再写成 `real_sender_id == "1"`
///
/// 那个常量只在 message_3.db 恰好成立：message_2.db 里 rowid=1 是
/// `90000000002@chatroom`（群），"我"是 2；message_0.db 里"我"是 4。
///
/// 监控是 bot 自动回复的唯一输入源，`is_self` 判错 = **bot 回复自己 = 死循环**。
/// 所以这里跟 `Service::read_messages` 用同一套判定（`sender::SenderMap`）：
/// 解析出的 username == 本机 wxid 才算自己发的。
///
/// # 名字也在这一条 SQL 里取回来
///
/// 用 `LEFT JOIN Name2Id` 把该分库自己的 username 一并带出，
/// 这样 `sender_name` 在落库前就有值，**不需要为它再注入一次**
/// （监控每个批次都多注入一次会直接吃掉轮询预算）。
/// 只读抓取指定会话表尾部 `limit` 条消息的 `(local_id, server_id, create_time)`，
/// 供路径 A 滑窗差集检测使用；仅在零注入只读后端上运行，缺 `server_id` 列或失败时返回 `None`。
pub fn fetch_recent_server_ids(
    svc: &Service,
    db: &str,
    table: &str,
    limit: usize,
) -> Option<Vec<(String, String, i64)>> {
    if svc.read_injects() || !crate::session::is_msg_table(table) || limit == 0 {
        return None;
    }
    let cap = limit.min(200);
    let sql = format!(
        "SELECT local_id, server_id, create_time FROM \"{table}\" ORDER BY local_id DESC LIMIT {cap}"
    );
    let res = svc.sql(db, &sql).ok()?;
    let first = res.first()?;
    if first.error.is_some() {
        return None;
    }
    let mut out = Vec::with_capacity(first.rows.len());
    for row in &first.rows {
        if row.len() < 3 {
            continue;
        }
        let sid = row[1].trim();
        if sid.is_empty() || sid == "0" {
            continue;
        }
        out.push((row[0].clone(), sid.to_string(), row[2].parse().unwrap_or(0)));
    }
    Some(out)
}

/// 一次批量拉取多个 `(db, table)` 的增量消息；返回 `(消息列表, 失败的(db, table)集合)`。
fn fetch_new_batch(
    svc: &Service,
    targets: &[(String, String, i64)],
) -> Result<(Vec<WatchedMessage>, Vec<TableKey>)> {
    if targets.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut queries: Vec<(String, String)> = Vec::with_capacity(targets.len());
    for (db, table, since) in targets {
        let sql = format!(
            "SELECT m.local_id, m.real_sender_id, m.local_type, m.create_time, \
             hex(m.message_content) AS body, \
             n.user_name AS sender, \
             hex(m.source) AS src, \
             m.server_id \
             FROM \"{table}\" AS m \
             LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
             WHERE m.local_id > {since} ORDER BY m.local_id LIMIT 100"
        );
        queries.push((db.clone(), sql));
    }

    let mut unique_dbs: Vec<String> = Vec::new();
    for (db, _, _) in targets {
        if !unique_dbs.iter().any(|d| d == db) {
            unique_dbs.push(db.clone());
        }
    }
    let n = targets.len();
    for db in &unique_dbs {
        queries.push((db.clone(), crate::sender::PROBE_NAME2ID.to_string()));
    }

    let results = svc.sql_batch(queries)?;

    let mut failed_tables: Vec<TableKey> = Vec::new();
    let mut legacy_retry: Vec<(String, String, i64, bool)> = Vec::new();
    let mut raw: Vec<(String, String, Vec<String>, bool)> = Vec::new();
    for (i, (db, table, since)) in targets.iter().enumerate() {
        let Some(r) = results.get(i) else {
            // 批量结果短于 targets 时，未返回结果的表必须记入 failed_tables，
            // 防止外层 scan_once 误把游标推进到 max_id 导致永久漏消息。
            failed_tables.push((db.clone(), table.clone()));
            continue;
        };
        let probe_idx = unique_dbs
            .iter()
            .position(|d| d == db)
            .unwrap_or(usize::MAX);
        let has_name2id =
            probe_idx != usize::MAX && crate::sender::probe_has_name2id(&results, n, probe_idx);
        if let Some(err) = r.error.as_deref() {
            if err.to_ascii_lowercase().contains("server_id") {
                legacy_retry.push((db.clone(), table.clone(), *since, has_name2id));
            } else {
                failed_tables.push((db.clone(), table.clone()));
            }
            continue;
        }
        for row in &r.rows {
            if row.len() < 5 {
                continue;
            }
            raw.push((db.clone(), table.clone(), row.clone(), has_name2id));
        }
    }
    if !legacy_retry.is_empty() {
        let fallback_queries: Vec<(String, String)> = legacy_retry
            .iter()
            .map(|(db, table, since, _)| {
                (
                    db.clone(),
                    format!(
                        "SELECT m.local_id, m.real_sender_id, m.local_type, m.create_time, \
                         hex(m.message_content) AS body, \
                         n.user_name AS sender, \
                         hex(m.source) AS src \
                         FROM \"{table}\" AS m \
                         LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
                         WHERE m.local_id > {since} ORDER BY m.local_id LIMIT 100"
                    ),
                )
            })
            .collect();
        match svc.sql_batch(fallback_queries) {
            Ok(fb_results) => {
                let mut fb_iter = fb_results.into_iter();
                for (db, table, _, has_name2id) in legacy_retry {
                    let Some(r) = fb_iter.next() else {
                        failed_tables.push((db, table));
                        continue;
                    };
                    if r.error.is_some() {
                        failed_tables.push((db, table));
                        continue;
                    }
                    for row in r.rows {
                        if row.len() < 5 {
                            continue;
                        }
                        raw.push((db.clone(), table.clone(), row, has_name2id));
                    }
                }
            }
            Err(_) => {
                // 回退批次失败时所有待重试表都必须记入 failed_tables，禁止推进游标漏消息。
                for (db, table, _, _) in legacy_retry {
                    failed_tables.push((db, table));
                }
            }
        }
    }

    let own = crate::sender::own_wxid(svc);
    if own.is_none() {
        tracing::warn!(
            "推不出本机 wxid，is_self 退回旧规则（real_sender_id==1）—— \
             message_3.db 以外的自己的消息可能被判成别人发的"
        );
    }
    let mut senders = crate::sender::SenderMap::new(own);
    for (db, _, row, has_name2id) in &raw {
        if !*has_name2id {
            continue;
        }
        let user = row.get(5).cloned().unwrap_or_default();
        if user.is_empty() {
            continue;
        }
        if let Ok(id) = row[1].parse::<i64>() {
            senders.insert(db, id, user);
        }
    }

    let mut out = Vec::with_capacity(raw.len());
    for (db, table, row, has_name2id) in raw {
        let local_type: i64 = row[2].parse().unwrap_or(0);
        let content: Vec<u8> = crate::parse::decode_hex(&row[4]).unwrap_or_default();
        let known_sender = row.get(5).map(String::as_str).filter(|s| !s.is_empty());
        let p = crate::parse::parse_message_with_sender(local_type, &content, known_sender);
        let at_users = row
            .get(6)
            .map(|h| {
                crate::parse::parse_atuserlist(&crate::parse::decode_hex(h).unwrap_or_default())
            })
            .unwrap_or_default();
        let sender_id = row[1].clone();
        let (is_self, sender_name) = sender_identity(&senders, &db, &sender_id, has_name2id);
        let sender_wxid = p
            .group_sender
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| sender_name.clone().filter(|s| !s.is_empty()));
        let quote_sender = p
            .detail
            .get("refer_user")
            .filter(|s| !s.is_empty())
            .cloned()
            .or_else(|| {
                p.detail
                    .get("refer_from")
                    .filter(|s| !s.is_empty())
                    .cloned()
            });
        let server_id = row
            .get(7)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != "0")
            .map(String::from);
        let revoke_target_id = p
            .detail
            .get("newmsgid")
            .or_else(|| p.detail.get("oldmsgid"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != "0")
            .map(String::from);
        out.push(WatchedMessage {
            db,
            table,
            local_id: row[0].clone(),
            sender_id,
            is_self,
            local_type,
            create_time: row[3].parse().unwrap_or(0),
            kind: p.kind,
            text: p.text,
            group_sender: p.group_sender,
            sender_name,
            at_users,
            own_wxid: senders.own_wxid().map(String::from),
            sender_wxid,
            quote_sender,
            quote_text: p.quote,
            server_id,
            revoke_target_id,
        });
    }

    Ok((out, failed_tables))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CachedName {
    Hit(String, Instant),
    Miss(Instant),
}

/// Hit 也必须有 TTL：备注/群昵称会被用户修改，且切账号后旧备注不能永久串号。
const HIT_TTL: Duration = Duration::from_secs(600);
const MISS_TTL: Duration = Duration::from_secs(120);
/// 进程级静态昵称缓存上限：长跑 engine 监控多群时避免只增不减泄漏内存。
const NAME_CACHE_MAX: usize = 4096;
/// key = (账号根目录, 群 room_wxid, wxid)：带上账号维度，双开/切号时同 wxid 的备注不混用。
type NameCacheKey = (Option<PathBuf>, Option<String>, String);
type NameCache = HashMap<NameCacheKey, CachedName>;

fn name_cache_prune_if_needed(cache: &mut NameCache, now: Instant) {
    if cache.len() < NAME_CACHE_MAX {
        return;
    }
    cache.retain(|_, v| match v {
        CachedName::Hit(_, at) => now.duration_since(*at) < HIT_TTL,
        CachedName::Miss(at) => now.duration_since(*at) < MISS_TTL,
    });
    if cache.len() < NAME_CACHE_MAX {
        return;
    }
    // 仍超上限时按写入时间淘汰最旧的四分之一，保证均摊 O(1)。
    let target = NAME_CACHE_MAX * 3 / 4;
    let drop_count = cache.len().saturating_sub(target);
    let mut stamped: Vec<(Instant, NameCacheKey)> = cache
        .iter()
        .map(|(k, v)| {
            let at = match v {
                CachedName::Hit(_, at) | CachedName::Miss(at) => *at,
            };
            (at, k.clone())
        })
        .collect();
    stamped.sort_by_key(|(at, _)| *at);
    for (_, k) in stamped.into_iter().take(drop_count) {
        cache.remove(&k);
    }
}

/// 判断是否需要重新查库：新鲜 Hit / 新鲜 Miss 不需要；过期或缺失返回 true 并清掉过期项。
fn name_cache_needs_resolve(
    cache: &mut NameCache,
    key: &(Option<PathBuf>, Option<String>, String),
    now: Instant,
) -> bool {
    let expired = match cache.get(key) {
        None => return true,
        Some(CachedName::Hit(_, at)) => now.duration_since(*at) >= HIT_TTL,
        Some(CachedName::Miss(at)) => now.duration_since(*at) >= MISS_TTL,
    };
    if expired {
        cache.remove(key);
    }
    expired
}

fn sender_target_key(m: &WatchedMessage) -> Option<&str> {
    if m.is_self || crate::msgtype::decode(m.local_type).base == 10000 {
        return None;
    }
    if let Some(g) = m.group_sender.as_deref().filter(|s| !s.is_empty()) {
        return Some(g);
    }
    let name = m.sender_name.as_deref().filter(|s| !s.is_empty())?;
    if crate::service::looks_like_wxid(name) || m.sender_wxid.as_deref() == Some(name) {
        Some(name)
    } else {
        None
    }
}

/// 给一批监控消息补上联系人昵称（同时覆盖群聊 `group_sender` 与单聊原始 `sender_name`）。
///
/// 监控回调是在扫描循环里同步调用的，不能每次都查库（慢）。
/// 这里用**进程内静态缓存**：Hit 10 分钟 TTL、Miss 120s TTL；跨群缺失成员合并成一次批量解析。
fn fill_sender_names_in_rooms(
    svc: &Service,
    table_rooms: &HashMap<String, String>,
    batch: &mut [WatchedMessage],
) {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<NameCache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    fill_sender_names_with_cache(svc, table_rooms, batch, cache);
}

/// 拆出可注入缓存的函数体：单测用独立 `Mutex<NameCache>`，不污染全局静态缓存。
fn fill_sender_names_with_cache(
    svc: &Service,
    table_rooms: &HashMap<String, String>,
    batch: &mut [WatchedMessage],
    cache: &std::sync::Mutex<NameCache>,
) {
    let account = svc.read_account_root();
    let now = Instant::now();
    // 按群 room_wxid 分组收集缺失项（单聊与不同群分别缓存，防止群昵称互相覆盖）
    let mut missing_by_room: HashMap<Option<String>, Vec<String>> = HashMap::new();
    {
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        for m in batch.iter() {
            let Some(key) = sender_target_key(m) else {
                continue;
            };
            let room = table_rooms.get(&m.table).cloned();
            let cache_key = (account.clone(), room.clone(), key.to_string());
            if name_cache_needs_resolve(&mut c, &cache_key, now) {
                let list = missing_by_room.entry(room).or_default();
                if !list.iter().any(|x| x == key) {
                    list.push(key.to_string());
                }
            }
        }
    }

    if !missing_by_room.is_empty() {
        let requests: Vec<(Option<String>, Vec<String>)> = missing_by_room.into_iter().collect();
        // 所有群的缺失 wxid 并集一次批量解析（内部再统一分块 ≤80），群昵称由解析侧按群隔离。
        let (resolved, had_error) = crate::group::try_resolve_wxids_in_rooms(svc, &requests);
        let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
        name_cache_prune_if_needed(&mut c, now);
        for ((room, k), v) in resolved {
            c.insert((account.clone(), room, k), CachedName::Hit(v, now));
        }
        if !had_error {
            for (room, missing) in &requests {
                for key in missing {
                    let cache_key = (account.clone(), room.clone(), key.clone());
                    let has_fresh_hit = matches!(
                        c.get(&cache_key),
                        Some(CachedName::Hit(_, at)) if now.duration_since(*at) < HIT_TTL
                    );
                    if !has_fresh_hit {
                        c.insert(cache_key, CachedName::Miss(now));
                    }
                }
            }
        }
    }

    let c = cache.lock().unwrap_or_else(|e| e.into_inner());
    for m in batch.iter_mut() {
        let Some(key) = sender_target_key(m).map(str::to_string) else {
            continue;
        };
        if m.sender_wxid.is_none() {
            m.sender_wxid = Some(key.clone());
        }
        let room = table_rooms.get(&m.table).cloned();
        let cache_key = (account.clone(), room, key);
        if let Some(CachedName::Hit(n, at)) = c.get(&cache_key) {
            if now.duration_since(*at) < HIT_TTL {
                m.sender_name = Some(n.clone());
            }
        }
    }
}

/// 从 (分库, sender_id) 推出 `is_self` 和 `sender_name`。
///
/// 抽成自由函数是为了**能单测**：这条判定错了，bot 会把自己的消息当成
/// 用户发来的、回复自己、再触发监控 —— 无限循环。
/// `SenderMap` 本身也不碰注入，所以整个判定链在单测里完全可复现。
fn sender_identity(
    senders: &crate::sender::SenderMap,
    db: &str,
    sender_id: &str,
    has_name2id: bool,
) -> (bool, Option<String>) {
    let Ok(id) = sender_id.parse::<i64>() else {
        // real_sender_id 不是整数属于数据异常，宁可判成"别人发的"也不能
        // 判成"自己" —— 判成自己最多漏回一条，判成别人会死循环。
        return (false, None);
    };
    let is_self = senders.is_self(db, id);
    // 老库（没有 Name2Id）解析不出名字 -> 保持 None，别塞空串冒充名字
    let name = if has_name2id {
        let u = senders.username(db, id);
        if u.is_empty() {
            None
        } else {
            Some(u.to_string())
        }
    } else {
        None
    };
    (is_self, name)
}

/// 监控器。
pub struct Watcher {
    tables: Vec<TableKey>,
    cursors: Cursors,
    /// 库名 -> 文件路径（用于 mtime 预筛）
    db_paths: Vec<(String, std::path::PathBuf)>,
    /// WAL 探测器
    wal: crate::walwatch::WalWatcher,
    /// 消息表名 -> 群聊 username (`*@chatroom`)，用于群昵称解析
    table_rooms: HashMap<String, String>,
    /// 可选的跨重建共享游标表；`None` 时行为与旧版完全一致（每次 prime 到最新）。
    shared_cursors: Option<SharedCursors>,
}

impl Watcher {
    pub fn new(tables: Vec<(String, String)>, db_paths: Vec<(String, std::path::PathBuf)>) -> Self {
        Self {
            tables,
            cursors: HashMap::new(),
            db_paths,
            wal: crate::walwatch::WalWatcher::new(),
            table_rooms: HashMap::new(),
            shared_cursors: None,
        }
    }

    pub fn set_table_rooms(&mut self, table_rooms: HashMap<String, String>) {
        self.table_rooms = table_rooms;
    }

    pub fn set_shared_cursors(&mut self, shared: SharedCursors) {
        self.shared_cursors = Some(shared);
    }

    /// 在 `prime` 之后调用：把仍在监控的表的游标恢复为上次共享值（若落后于当前 MAX），
    /// 并标记落后库在下一轮 WAL 预筛必查。
    pub fn restore_shared_cursors(&mut self) {
        let Some(shared) = self.shared_cursors.clone() else {
            return;
        };
        let old_snapshot = {
            let g = shared.lock().unwrap_or_else(|p| p.into_inner());
            g.clone()
        };
        let (merged, dirty_dbs) = merge_preserved_cursors(&self.cursors, &old_snapshot);
        self.cursors = merged;
        if !dirty_dbs.is_empty() {
            self.wal
                .forget_dbs(dirty_dbs.iter().map(String::as_str), &self.db_paths);
        }
        self.sync_shared_cursors();
    }

    fn sync_shared_cursors(&self) {
        if let Some(shared) = &self.shared_cursors {
            let mut g = shared.lock().unwrap_or_else(|p| p.into_inner());
            merge_cursors_monotonic(&mut g, &self.cursors);
        }
    }

    /// 初始化：先记录 WAL 状态再取最新游标，消除两步之间的消息竞态窗口。
    pub fn prime(&mut self, svc: &Service) -> Result<usize> {
        self.wal.prime(&self.db_paths);
        let (fp, failed_dbs) = fingerprints(svc, &self.tables)?;
        if !failed_dbs.is_empty() {
            self.wal
                .forget_dbs(failed_dbs.iter().map(String::as_str), &self.db_paths);
        }
        self.cursors = fp;
        Ok(self.cursors.len())
    }

    /// 扫一轮：先比指纹，只对有变化的表拉数据。
    pub fn scan_once(&mut self, svc: &Service) -> Result<Vec<WatchedMessage>> {
        let changed_dbs = self.wal.poll(&self.db_paths);
        if changed_dbs.is_empty() {
            return Ok(Vec::new());
        }

        let tables: Vec<(String, String)> = if changed_dbs.len() == self.db_paths.len() {
            self.tables.clone()
        } else {
            self.tables
                .iter()
                .filter(|(db, _)| changed_dbs.iter().any(|d| d == db))
                .cloned()
                .collect()
        };

        if tables.is_empty() {
            return Ok(Vec::new());
        }

        tracing::debug!(
            "mtime 检测到 {} 个库变化，只查 {} 张表（共 {} 张）",
            changed_dbs.len(),
            tables.len(),
            self.tables.len()
        );

        let (fp, fp_failed_dbs) = fingerprints(svc, &tables)?;
        if !fp_failed_dbs.is_empty() {
            self.wal
                .forget_dbs(fp_failed_dbs.iter().map(String::as_str), &self.db_paths);
        }

        let mut changed: Vec<(String, String, i64, i64)> = Vec::new();
        for (key, max_id) in &fp {
            let prev = *self.cursors.get(key).unwrap_or(&0);
            if *max_id > prev {
                let (db, table) = key.clone();
                changed.push((db, table, prev, *max_id));
            }
        }

        if changed.is_empty() {
            return Ok(Vec::new());
        }

        tracing::debug!("{} 张表有新消息", changed.len());

        let targets: Vec<(String, String, i64)> = changed
            .iter()
            .map(|(db, t, prev, _)| (db.clone(), t.clone(), *prev))
            .collect();

        let (mut out, fetch_failed) = fetch_new_batch(svc, &targets)?;
        if !fetch_failed.is_empty() {
            self.wal.forget_dbs(
                fetch_failed.iter().map(|(db, _)| db.as_str()),
                &self.db_paths,
            );
        }

        let mut fetched_stats: HashMap<(&str, &str), (usize, i64)> = HashMap::new();
        for m in &out {
            let lid = m.local_id.parse::<i64>().unwrap_or(0);
            let entry = fetched_stats
                .entry((m.db.as_str(), m.table.as_str()))
                .or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.max(lid);
        }

        for (db, table, _, max_id) in changed {
            if fetch_failed
                .iter()
                .any(|(fdb, ft)| fdb == &db && ft == &table)
            {
                continue;
            }
            match fetched_stats.get(&(db.as_str(), table.as_str())) {
                Some(&(count, last_id)) if count >= 100 && last_id < max_id => {
                    self.wal
                        .forget_dbs(std::iter::once(db.as_str()), &self.db_paths);
                    self.cursors.insert((db, table), last_id);
                }
                _ => {
                    self.cursors.insert((db, table), max_id);
                }
            }
        }

        out.sort_by_key(|m| (m.create_time, m.local_id.parse::<i64>().unwrap_or(0)));

        // ★ 解析群成员昵称 —— 必须在**这里**做，不能留给各调用方。
        //
        // # 这是个真 bug（2026-11-11 查出）
        //
        // 这一步原来只写在 `watch_selected`（CLI 那条路）里。
        // 而 bot 和 engine 走的是 `spawn_watch`，**从来没调过** ——
        // 于是线上 `sender_name` 一直是 `wxid_xxx`，
        // 上层 `runtime::handle` 拿它当发言人，被
        // `looks_like_wxid` 过滤后回落成「对方」。
        //
        // 后果：模型永远不知道当前这条是谁发的，system 的成员列表里
        // 还会多出一个叫「对方」的假人。实测同一条消息在 prompt 里
        // 因此显示成「小风：xxx」+「对方：xxx」两行 ——
        // 模型读成两个人同时发，于是回「你俩又同步」。
        //
        // # 为什么不各调用方各调一次
        //
        // `watch_selected` 调 `spawn_watch` 之外还有 `watch_for_sessions`
        // 等入口，谁忘了加谁就静默退化成 wxid。放在 `scan_once` 里
        // 是**结构上**保证：只要消息从监控出来，名字就已经解析好。
        //
        // 开销可忽略：`fill_sender_names` 有进程内缓存，同一个 wxid 只查一次。
        fill_sender_names_in_rooms(svc, &self.table_rooms, &mut out);

        self.sync_shared_cursors();
        Ok(out)
    }

    pub fn table_count(&self) -> usize {
        self.tables.len()
    }
}

/// 后台推送用的监视线程句柄。
///
/// # 与 `watch_for` 的区别
///
/// | | `watch_for` | `WatchSession` |
/// |---|---|---|
/// | 生命周期 | 固定秒数，阻塞 | 直到 `stop()` 或宿主退出 |
/// | 结果交付 | 窗口结束后一次性返回 | **每条消息立即回调** |
/// | 用途 | CLI 手动看一眼 | MCP 服务端推送 |
///
/// # 为什么要逐条回调
///
/// 自动回复的延迟 = 监控窗口长度（旧模式）或轮询间隔（新模式）。
/// 旧模式必须等窗口结束才拿到消息，窗口设 2 秒就只能 2 秒起步；
/// 逐条回调下，扫到就能处理，延迟压到接近轮询间隔。
pub struct WatchSession {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 退避休眠唤醒通道：stop / Drop 发一条消息即可立刻打断 `recv_timeout`。
    wake_tx: std::sync::mpsc::Sender<()>,
    /// 线程真的活着吗。
    ///
    /// # 为什么不能拿 `handle.is_finished()` 当判据
    ///
    /// `WatchSession` 在 `main.rs` 的主循环局部变量里，而**读状态的
    /// 是 `Engine`（另一个结构体）**。Engine 拿不到 `JoinHandle`，
    /// 于是它只能信自己记的 `running` 字段 —— 线程死了也不知道。
    ///
    /// 这就是 2026-11-12 那个事故：监视线程 11:40 因为连续失败退出，
    /// 而 `watch.running` 一直报 `true`，引擎空跑了 7 小时，
    /// bot 一条消息都收不到，界面却全绿。
    ///
    /// 用 `Arc<AtomicBool>` 是因为它**可以跨结构体共享**：
    /// Engine 持一份（只读），线程自己持一份（退出前置 false）。
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WatchSession {
    /// 请求停止并等待线程退出。
    ///
    /// 最多等 `timeout` —— 线程可能正卡在一次注入里。
    /// 等不到就放弃 join（线程是 detached 的，进程退出时自然结束）。
    pub fn stop(mut self, timeout: Duration) -> bool {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.wake_tx.send(());

        let deadline = Instant::now() + timeout;
        let Some(h) = self.handle.take() else {
            return true;
        };

        // std 没有 "join with timeout"，用轮询 is_finished 实现
        while Instant::now() < deadline {
            if h.is_finished() {
                let _ = h.join();
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // 超时：把 JoinHandle 丢掉（detach），线程会在下次检查 stop 时自己退出
        false
    }

    /// 线程是否还活着。
    pub fn is_running(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 取「存活标志」的共享句柄，交给 `Engine` 读。
    ///
    /// # 为什么要交出去，而不是让 Engine 调 `is_running`
    ///
    /// `WatchSession` 归 `main.rs` 所有，`Engine` 在另一个模块里，
    /// 调用方向上拿不到它（Engine 只能发命令，不能反向持有 main 的东西）。
    /// 一个 `Arc<AtomicBool>` 是唯一不需要改动这个架构就能共享的事实源。
    pub fn alive_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.alive.clone()
    }
}

impl Drop for WatchSession {
    fn drop(&mut self) {
        // 未显式 stop 直接 drop 句柄时也要停止线程并立即唤醒，避免留下 detached 扫描线程。
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.wake_tx.send(());
    }
}

/// 启动后台监视线程，**每条新消息立即回调**。
///
/// # 线程安全
///
/// 回调在线程里执行，所以要求 `Send`。回调里**不要做重活**
/// （比如再调 `svc.send`）—— 那会拉长本轮扫描间隔。
/// 正确做法是把消息丢进 channel，由另一个线程处理。
///
/// # 注入串行
///
/// 本线程和主线程都会调 `call_payload`，靠 `wechat` 模块里的
/// 全局锁串行化。所以这里不需要额外同步。
pub fn spawn_watch<F>(svc: Service, targets: Vec<String>, on_message: F) -> Result<WatchSession>
where
    F: FnMut(&WatchedMessage) + Send + 'static,
{
    spawn_watch_inner(svc, targets, None, on_message)
}

/// 与 `spawn_watch` 相同，但跨重启共享游标：重建时保留仍在监控表的 `local_id` 游标，
/// 并补扫重启空窗内到达的消息。
pub fn spawn_watch_with_cursors<F>(
    svc: Service,
    targets: Vec<String>,
    shared_cursors: SharedCursors,
    on_message: F,
) -> Result<WatchSession>
where
    F: FnMut(&WatchedMessage) + Send + 'static,
{
    spawn_watch_inner(svc, targets, Some(shared_cursors), on_message)
}

fn spawn_watch_inner<F>(
    svc: Service,
    targets: Vec<String>,
    shared_cursors: Option<SharedCursors>,
    mut on_message: F,
) -> Result<WatchSession>
where
    F: FnMut(&WatchedMessage) + Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();

    // 存活标志：线程起来时置 true，**任何**退出路径都必须置回 false。
    //
    // # 为什么用 Drop guard 而不是在每个 return 前手写
    //
    // 线程里有两条退出路径（stop 标志、连续失败 60 轮），
    // 以后还可能加。靠人工在每个 `return` 前写一行必然漏。
    // `Drop` 在作用域结束（含 `return`）时一定执行，是**结构上**的保证。
    let alive = Arc::new(AtomicBool::new(true));
    let alive2 = alive.clone();

    // 先同步做一次"准备"（发现表、prime 游标），失败要立刻报出来，
    // 不能等到线程里才发现 —— 那样调用方拿不到任何错误。
    let prepared = prepare_watch(&svc, &targets)?;
    let prepared = if let Some(shared) = shared_cursors {
        let mut w = prepared;
        w.set_shared_cursors(shared);
        w.restore_shared_cursors();
        w
    } else {
        prepared
    };

    let handle = std::thread::Builder::new()
        .name("wxlink-watch".into())
        .spawn(move || {
            /// 线程退出时把存活标志置 false。
            struct AliveGuard(Arc<AtomicBool>);
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = AliveGuard(alive2);

            let mut st = prepared;
            let mut idle = 0u32;
            let mut consecutive_errors = 0u32;

            while !stop2.load(Ordering::SeqCst) {
                match st.scan_once(&svc) {
                    Ok(msgs) => {
                        consecutive_errors = 0;
                        if msgs.is_empty() {
                            idle = idle.saturating_add(1);
                        } else {
                            idle = 0;
                            for m in &msgs {
                                on_message(m);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("监控扫描失败: {e}");
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        idle = idle.saturating_add(1);
                        if consecutive_errors > 60 {
                            tracing::error!("监控连续失败 60 轮，退出");
                            return;
                        }
                    }
                }

                // 有新消息 200ms 后立刻再扫，空闲退避到 1.5 秒。
                // 比 CLI 版更快，因为服务端推送对延迟敏感。
                let sleep_ms = if idle == 0 {
                    200
                } else {
                    (200u64 << idle.min(3)).min(1500)
                };
                // 用 recv_timeout 替代 20ms 轮询空醒：退避期间零唤醒，收到停止信号立即返回；
                // 循环头仍检查 stop2 原子标志双保险（收到非停止唤醒也安全回到循环条件判断）。
                let _ = wake_rx.recv_timeout(Duration::from_millis(sleep_ms));
            }
            tracing::debug!("监视线程已停止");
        })
        .map_err(|e| WxError::Other(format!("启动监视线程失败: {e}")))?;

    Ok(WatchSession {
        stop,
        wake_tx,
        alive,
        handle: Some(handle),
    })
}

/// 监控前的准备工作（发现表、prime 游标）。
///
/// 抽出来是为了让 `spawn_watch` 能在**启动线程之前**把错误暴露给调用方。
fn prepare_watch(svc: &Service, targets: &[String]) -> Result<Watcher> {
    if targets.is_empty() {
        return Err(WxError::Other(
            "后台监控必须指定 targets（全量监控会拖垮微信）".into(),
        ));
    }
    let w = build_watcher_for_targets(svc, targets)?;
    Ok(w)
}

/// 监控 N 秒。
///
/// 间隔：有新消息 400ms，空闲最多退避到 2 秒。
/// **不要更快** —— 每次扫描都是一次注入 + 若干次 SQL。
pub fn watch_for(
    svc: &Service,
    seconds: f64,
    refresh_tables: bool,
    mut on_batch: impl FnMut(&[WatchedMessage]),
) -> Result<(usize, usize)> {
    watch_for_sessions(svc, seconds, refresh_tables, &[], &mut on_batch)
}

/// 只监控指定会话（**大幅降低开销**）。
///
/// # 为什么值得单独做
///
/// 全量监控要维护 572 张表。但实际用途大部分是"盯某几个人"，
/// 这时只需要 1 张表 —— 查表数从 16 降到 1，开销可忽略。
///
/// `targets` 是会话 id（`wxid_*` / `filehelper` / `*@chatroom`）或表名。
/// 空数组表示全量监控。
pub fn watch_for_sessions(
    svc: &Service,
    seconds: f64,
    refresh_tables: bool,
    targets: &[String],
    mut on_batch: impl FnMut(&[WatchedMessage]),
) -> Result<(usize, usize)> {
    // ★ 指定会话时不查表清单 —— 直接算表名。
    //
    // 这省掉了 10-28 秒的表发现过程，也避免了"微信没打开对应库时扫不到"的问题。
    if !targets.is_empty() {
        return watch_selected(svc, seconds, targets, &mut on_batch);
    }

    let cache = ensure_tables(svc, refresh_tables)?;

    // 拿库的文件路径（用于 mtime 预筛）
    let db_paths = discover_db_paths(svc)?;

    let mut w = Watcher::new(cache.tables.clone(), db_paths);

    // 先 prime 游标到当前最大值
    w.prime(svc)?;

    let clamped_secs = if seconds.is_finite() {
        seconds.clamp(1.0, 300.0)
    } else {
        1.0
    };
    let deadline = Instant::now() + Duration::from_secs_f64(clamped_secs);
    let mut total = 0usize;
    let mut idle = 0u32;

    // 注意：**不做首轮丢弃**。
    //
    // 曾经试过"第一轮丢弃历史消息"，结果把 prime 之后、
    // 首轮扫描之前用户发的消息也一起丢了（实测漏报）。
    //
    // prime 已经把游标设为当前最大，所以第一轮只会拿到
    // prime 之后的新消息 —— 那正是我们要的，不能丢。
    while Instant::now() < deadline {
        let msgs = w.scan_once(svc)?;

        if !msgs.is_empty() {
            total += msgs.len();
            on_batch(&msgs);
            idle = 0;
        } else {
            idle = idle.saturating_add(1);
        }

        let sleep_ms = if idle == 0 {
            400
        } else {
            (400u64 << idle.min(2)).min(2000)
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
    }

    Ok((total, w.table_count()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sender::SenderMap;

    /// 真机实测的 (分库, rowid) -> username（2026-11-10，微信 4.2.0.52）。
    /// 竞品参照：本机账号是 wxid_demoself。
    fn map() -> SenderMap {
        let mut m = SenderMap::new(Some("wxid_demoself".into()));
        m.insert("message_3.db", 1, "wxid_demoself");
        m.insert("message_3.db", 55, "wxid_demopeer");
        m.insert("message_2.db", 1, "90000000002@chatroom");
        m.insert("message_2.db", 2, "wxid_demoself");
        m.insert("message_2.db", 61, "wxid_demoother");
        m.insert("message_0.db", 1, "90000000004@chatroom");
        m.insert("message_0.db", 2, "90000000000000002@openim");
        m.insert("message_0.db", 4, "wxid_demoself");
        m.insert("message_0.db", 675, "wxid_demoother");
        m
    }

    #[test]
    fn self_detection_does_not_depend_on_shard_three_constant() {
        let s = map();
        // 旧实现 row[1]=="1" 判定的三个反例，全都必须在 message_3 之外
        assert!(
            sender_identity(&s, "message_2.db", "2", true).0,
            "message_2.db 里 2 是我，旧规则会漏判"
        );
        assert!(
            sender_identity(&s, "message_0.db", "4", true).0,
            "message_0.db 里 4 是我"
        );
        assert!(
            !sender_identity(&s, "message_2.db", "1", true).0,
            "message_2.db 里 1 是群，旧规则会误判成我"
        );
        assert!(
            !sender_identity(&s, "message_0.db", "1", true).0,
            "message_0.db 里 1 也是群"
        );
        // message_3.db 里旧规则恰好对的情况，新实现也得对
        assert!(sender_identity(&s, "message_3.db", "1", true).0);
        assert!(!sender_identity(&s, "message_3.db", "55", true).0);
    }

    #[test]
    fn sender_name_comes_from_own_shard() {
        let s = map();
        // 同一个 id=55 在两个库指向不同的人
        let mut s2 = s.clone();
        s2.insert("message_2.db", 55, "wxid_demoalias2");
        let (_, a) = sender_identity(&s2, "message_3.db", "55", true);
        let (_, b) = sender_identity(&s2, "message_2.db", "55", true);
        assert_eq!(a.as_deref(), Some("wxid_demopeer"));
        assert_eq!(b.as_deref(), Some("wxid_demoalias2"));
        assert_ne!(a, b, "同一个 id 在不同分库必须是不同的人");
    }

    #[test]
    fn missing_name2id_keeps_name_none_but_still_judges_self_by_id() {
        let s = map();
        let (is_self, name) = sender_identity(&s, "message_3.db", "1", false);
        // 名字解析不了就是 None，别塞空串冒充
        assert_eq!(name, None);
        // 但 is_self 仍按 fallback 规则给（id==1）—— 有信息总比没有好
        assert!(is_self);
    }

    #[test]
    fn non_numeric_sender_id_is_never_self() {
        let s = map();
        // 数据异常时必须判"别人"，判"自己"最多漏回一条，判错方向会死循环
        assert!(!sender_identity(&s, "message_3.db", "abc", true).0);
        assert_eq!(sender_identity(&s, "message_3.db", "", true), (false, None));
    }

    #[test]
    fn unknown_id_in_known_shard_is_not_self() {
        let s = map();
        // 99 在哪个库都没解析出来 -> 走降级规则（id != 1），不能是我
        assert!(!sender_identity(&s, "message_3.db", "99", true).0);
        // 整库都没解析过（比如没打开 / 老库）：降级到旧规则 id==1。
        // 这是**已知降级**，不是 bug —— 没有依据时只能退回旧规则。
        assert!(sender_identity(&s, "message_9.db", "1", true).0);
        assert!(!sender_identity(&s, "message_9.db", "2", true).0);
    }

    /// 监视线程必须是「跑起来就活、退出就死」，任何退出路径都算。
    ///
    /// # 回归背景（2026-11-12，空跑 7 小时）
    ///
    /// 原来 `WatchSession` 只有 `stop: AtomicBool` 和 `JoinHandle`。
    /// 线程自己因「连续失败 60 轮」退出时，**没有任何共享状态反映这件事** ——
    /// 宿主（Engine）读不到 `JoinHandle`，只能信自己记的 `running: true`。
    ///
    /// 现在线程持有一个 `Arc<AtomicBool>`，用 `Drop` guard 保证
    /// **所有**退出路径（正常 stop、连续失败、panic）都会把它置 false。
    ///
    /// # 为什么这条能测
    ///
    /// 不需要微信：`spawn_watch` 会先做 `prepare_watch`（要注入），
    /// 所以这里直接测 flag 的共享语义和 Drop 行为 ——
    /// 那是这个修复的关键机制，注入部分不属于本 bug。
    #[test]
    fn alive_flag_is_shared_and_flips_on_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 模拟 spawn_watch 里的所有权结构
        let alive = Arc::new(AtomicBool::new(true));
        let alive_in_thread = alive.clone();

        // 线程侧：Drop guard 置 false（和 spawn_watch 里一模一样）
        let h = std::thread::spawn(move || {
            struct AliveGuard(Arc<AtomicBool>);
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = AliveGuard(alive_in_thread);
            std::thread::sleep(Duration::from_millis(30));
            // 这里 return = 模拟「连续失败 60 轮，退出」
        });

        // 线程还活着的时候，宿主看到的是 true
        assert!(
            alive.load(Ordering::SeqCst),
            "线程刚起来，标志必须是 true，否则会立刻触发无谓重建"
        );

        h.join().unwrap();

        assert!(
            !alive.load(Ordering::SeqCst),
            "线程已经退出，标志还是 true —— 宿主会以为监控正常，\
             而它其实是 bot 唯一的消息来源"
        );
    }

    #[test]
    fn merge_preserved_cursors_keeps_backlog_only_for_retained_tables() {
        let key_a = ("message_0.db".to_string(), "Msg_a".to_string());
        let key_b = ("message_0.db".to_string(), "Msg_b".to_string());
        let key_c = ("message_1.db".to_string(), "Msg_c".to_string());
        let key_d = ("message_3.db".to_string(), "Msg_d".to_string());
        let key_stale = ("message_2.db".to_string(), "Msg_stale".to_string());

        let fresh: HashMap<(String, String), i64> = [
            (key_a.clone(), 100),
            (key_b.clone(), 50),
            (key_c.clone(), 20),
            (key_d.clone(), 10),
        ]
        .into_iter()
        .collect();
        let old: HashMap<(String, String), i64> = [
            (key_a.clone(), 80),    // 保留表且落后 -> 恢复 80 并把 message_0.db 标 dirty
            (key_b.clone(), 50),    // 保留表已追平 -> fresh，不 dirty
            (key_d.clone(), 999),   // 异常：旧游标比 fresh 还大 -> 不跳到 999，取 fresh 10
            (key_stale.clone(), 7), // 本次不再监控的表 -> 不进入 merged
        ]
        .into_iter()
        .collect();

        let (merged, dirty) = merge_preserved_cursors(&fresh, &old);
        assert_eq!(merged.get(&key_a), Some(&80));
        assert_eq!(merged.get(&key_b), Some(&50));
        assert_eq!(merged.get(&key_c), Some(&20), "新表必须用 fresh 基线");
        assert_eq!(merged.get(&key_d), Some(&10));
        assert!(!merged.contains_key(&key_stale));
        assert_eq!(
            dirty,
            vec!["message_0.db".to_string()],
            "只有游标真正落后的保留表所在库才进 dirty（新表 message_1.db 不进）"
        );
    }

    #[test]
    fn merge_cursors_monotonic_never_overwrites_with_smaller_late_value() {
        let k1 = ("message_0.db".to_string(), "Msg_a".to_string());
        let k2 = ("message_0.db".to_string(), "Msg_b".to_string());
        let k_other = ("message_5.db".to_string(), "Msg_x".to_string());
        let mut shared: HashMap<(String, String), i64> =
            [(k1.clone(), 100), (k2.clone(), 5), (k_other.clone(), 42)]
                .into_iter()
                .collect();
        let late_write: HashMap<(String, String), i64> =
            [(k1.clone(), 80), (k2.clone(), 9)].into_iter().collect();
        merge_cursors_monotonic(&mut shared, &late_write);
        assert_eq!(
            shared.get(&k1),
            Some(&100),
            "迟到旧线程的小游标不能覆盖新游标"
        );
        assert_eq!(shared.get(&k2), Some(&9));
        assert_eq!(shared.get(&k_other), Some(&42));
    }

    #[test]
    fn wal_forget_dbs_clears_stamps_so_failed_batch_retries_next_poll() {
        let dir = std::env::temp_dir().join(format!("wxlink-wal-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db0 = dir.join("message_0.db");
        let wal0 = dir.join("message_0.db-wal");
        let db1 = dir.join("message_1.db");
        let wal1 = dir.join("message_1.db-wal");
        std::fs::write(&db0, b"db0").unwrap();
        std::fs::write(&wal0, b"wal0").unwrap();
        std::fs::write(&db1, b"db1").unwrap();
        std::fs::write(&wal1, b"wal1").unwrap();

        let dbs = vec![
            ("message_0.db".to_string(), db0),
            ("message_1.db".to_string(), db1),
        ];

        let mut wal = crate::walwatch::WalWatcher::new();
        wal.prime(&dbs);
        assert!(wal.poll(&dbs).is_empty(), "prime 后未写 WAL 不应报变化");

        wal.forget_dbs(std::iter::once("message_0.db"), &dbs);
        assert_eq!(
            wal.poll(&dbs),
            vec!["message_0.db".to_string()],
            "forget_dbs 清掉印记后，下轮必须继续检测到该库待拉取"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_message_quotes_and_name_mentions_and_serde_compat() {
        let legacy_json = r#"{
            "db": "message_0.db",
            "table": "Msg_1",
            "local_id": "1",
            "sender_id": "2",
            "is_self": false,
            "local_type": 1,
            "create_time": 100,
            "kind": "quote",
            "text": "[引用 大肥鱼] 哈哈怎么了",
            "sender_name": "张三",
            "own_wxid": "wxid_bot"
        }"#;
        let mut msg: WatchedMessage = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(msg.sender_wxid, None);
        assert!(!msg.quotes_me());
        assert!(
            !msg.mentions_name(&["大肥鱼"]),
            "引用头里的名字不算文本点名"
        );

        msg.quote_sender = Some("wxid_bot".into());
        assert!(msg.quotes_me());

        msg.text = "[引用 张三] 哎 大肥鱼 你看".into();
        assert!(msg.mentions_name(&["大肥鱼"]));
    }

    /// 直接测 `Watcher::restore_shared_cursors`：保留表恢复旧游标、所在库被 forget 成 WAL 待查脏库，
    /// 且共享表不被 fresh 高游标提前抬高（否则空窗积压会被下一轮的 max 写回永久跳过）。
    #[test]
    fn restore_shared_cursors_marks_db_dirty_and_keeps_shared_backlog_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "wxlink-watcher-restore-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db0 = dir.join("message_0.db");
        let wal0 = dir.join("message_0.db-wal");
        std::fs::write(&db0, b"db0").unwrap();
        std::fs::write(&wal0, b"wal0").unwrap();
        let dbs = vec![("message_0.db".to_string(), db0)];

        let key_keep = ("message_0.db".to_string(), "Msg_keep".to_string());
        let key_new = ("message_0.db".to_string(), "Msg_new".to_string());
        let mut w = Watcher::new(
            vec![
                ("message_0.db".to_string(), "Msg_keep".to_string()),
                ("message_0.db".to_string(), "Msg_new".to_string()),
            ],
            dbs.clone(),
        );
        w.wal.prime(&dbs);
        assert!(
            w.wal.poll(&dbs).is_empty(),
            "prime 后 WAL 未变化本不该触发扫描"
        );

        // 模拟 prime 取到的 fresh 游标，以及上一代留下的共享游标（Msg_keep 在重启空窗期间从 80 涨到 100）
        w.cursors.insert(key_keep.clone(), 100);
        w.cursors.insert(key_new.clone(), 20);
        let shared = new_shared_cursors();
        shared.lock().unwrap().insert(key_keep.clone(), 80);

        w.set_shared_cursors(shared.clone());
        w.restore_shared_cursors();

        assert_eq!(
            w.cursors.get(&key_keep),
            Some(&80),
            "保留表必须恢复旧游标补扫空窗"
        );
        assert_eq!(
            w.cursors.get(&key_new),
            Some(&20),
            "新表保持 fresh 基线不回放历史"
        );
        assert_eq!(
            w.wal.poll(&dbs),
            vec!["message_0.db".to_string()],
            "restore_shared_cursors 必须把落后库标脏，否则下一轮 WAL mtime 预筛直接跳过"
        );
        assert_eq!(
            shared.lock().unwrap().get(&key_keep),
            Some(&80),
            "共享游标不能被 fresh=100 提前抬高"
        );

        // 模拟本轮补扫完成推进游标后，共享表才前进到 100，且迟到旧值 90 不能回写降低它
        w.cursors.insert(key_keep.clone(), 100);
        w.sync_shared_cursors();
        let mut late = HashMap::new();
        late.insert(key_keep.clone(), 90);
        merge_cursors_monotonic(&mut shared.lock().unwrap(), &late);
        assert_eq!(shared.lock().unwrap().get(&key_keep), Some(&100));

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct TableListBackend {
        rows_by_db: HashMap<String, Vec<Vec<String>>>,
        fail_db: Option<String>,
        fail_all: bool,
        batches: std::sync::Mutex<Vec<Vec<(String, String)>>>,
    }

    impl crate::service::ReadBackend for TableListBackend {
        fn call(&self, op: &ipc::Op) -> crate::error::Result<serde_json::Value> {
            if let ipc::Op::SqlBatch { queries } = op {
                if self.fail_all {
                    return Err(WxError::Database("模拟批量失败".into()));
                }
                self.batches.lock().unwrap().push(queries.clone());
                let batch: Vec<serde_json::Value> = queries
                    .iter()
                    .map(|(db, _)| {
                        if self.fail_db.as_deref() == Some(db.as_str()) {
                            serde_json::json!({ "db": db, "error": "db busy" })
                        } else {
                            let rows = self.rows_by_db.get(db).cloned().unwrap_or_default();
                            serde_json::json!({ "db": db, "columns": ["name"], "rows": rows })
                        }
                    })
                    .collect();
                return Ok(serde_json::json!({ "batch": batch }));
            }
            Ok(serde_json::json!({ "results": [] }))
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
    }

    #[test]
    fn query_message_tables_uses_dynamic_shards_and_single_sql_batch() {
        let t0 = crate::session::table_of("wxid_t0");
        let t4 = crate::session::table_of("wxid_t4");
        let t12 = crate::session::table_of("wxid_t12");
        let make_backend = |fail_db: Option<String>, fail_all: bool| {
            std::sync::Arc::new(TableListBackend {
                rows_by_db: HashMap::from([
                    (
                        "message_0.db".into(),
                        vec![vec![t0.clone()], vec!["Msg_short".into()]],
                    ),
                    ("message_4.db".into(), vec![vec![t4.clone()]]),
                    ("message_12.db".into(), vec![vec![t12.clone()]]),
                    (
                        "message_fts.db".into(),
                        vec![vec![crate::session::table_of("fts")]],
                    ),
                ]),
                fail_db,
                fail_all,
                batches: std::sync::Mutex::new(Vec::new()),
            })
        };
        let available = vec![
            "message_4.db".into(),
            "message_0.db".into(),
            "message_fts.db".into(),
            "message_resource.db".into(),
            "message_revoke.db".into(),
            "message_12.db".into(),
            "message_0.db".into(),
        ];

        let b = make_backend(None, false);
        let svc = Service::new(crate::service::Config::default()).with_read_backend(b.clone());
        let got = query_message_tables(&svc, &available);
        assert_eq!(
            got,
            vec![
                ("message_0.db".to_string(), t0.clone()),
                ("message_12.db".to_string(), t12.clone()),
                ("message_4.db".to_string(), t4.clone()),
            ]
        );
        {
            let batches = b.batches.lock().unwrap();
            assert_eq!(batches.len(), 1, "只发一次 sql_batch");
            assert_eq!(batches[0].len(), 3, "3 个去重后的数字分片各 1 条 SQL");
            assert!(batches[0].iter().all(|(db, _)| db != "message_fts.db"));
        }

        // 单库在 batch 内报错只跳过该库；整批失败返回空表清单而不 panic。
        let b_one_err = make_backend(Some("message_12.db".into()), false);
        let svc_err = Service::new(crate::service::Config::default()).with_read_backend(b_one_err);
        let got_err = query_message_tables(&svc_err, &available);
        assert_eq!(
            got_err,
            vec![
                ("message_0.db".to_string(), t0.clone()),
                ("message_4.db".to_string(), t4.clone())
            ]
        );

        let b_all_err = make_backend(None, true);
        let svc_all_err =
            Service::new(crate::service::Config::default()).with_read_backend(b_all_err);
        assert!(query_message_tables(&svc_all_err, &available).is_empty());
    }

    struct LocateBackend {
        t_shared: String,
        t_four: String,
        schema_batches: std::sync::Mutex<Vec<Vec<(String, String)>>>,
    }

    impl crate::service::ReadBackend for LocateBackend {
        fn call(&self, op: &ipc::Op) -> crate::error::Result<serde_json::Value> {
            match op {
                ipc::Op::Discover => {
                    let names = [
                        "message_0.db",
                        "message_3.db",
                        "message_4.db",
                        "message_fts.db",
                        "message_resource.db",
                    ];
                    let dbs: Vec<serde_json::Value> = names
                        .iter()
                        .map(|n| {
                            serde_json::json!({
                                "basename": n,
                                "path": format!("C:/nonexistent_wxlink_ut/{n}"),
                            })
                        })
                        .collect();
                    Ok(serde_json::json!({ "dbs": dbs }))
                }
                ipc::Op::SqlBatch { queries } => {
                    if queries.iter().any(|(_, q)| q.contains("sqlite_master")) {
                        self.schema_batches.lock().unwrap().push(queries.clone());
                    }
                    let batch: Vec<serde_json::Value> = queries
                        .iter()
                        .map(|(db, q)| {
                            if q.contains("FROM sqlite_master") {
                                let mut rows: Vec<Vec<String>> = Vec::new();
                                if db == "message_0.db" || db == "message_3.db" {
                                    rows.push(vec![self.t_shared.clone()]);
                                } else if db == "message_4.db" {
                                    rows.push(vec![self.t_shared.clone()]);
                                    rows.push(vec![self.t_four.clone()]);
                                }
                                serde_json::json!({
                                    "db": db,
                                    "columns": ["name"],
                                    "rows": rows,
                                })
                            } else {
                                serde_json::json!({ "db": db, "columns": ["k", "m"], "rows": [] })
                            }
                        })
                        .collect();
                    Ok(serde_json::json!({ "batch": batch }))
                }
                _ => Ok(serde_json::json!({ "results": [], "batch": [] })),
            }
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
    }

    #[test]
    fn build_watcher_collects_every_shard_with_one_query_per_db() {
        let t_shared = crate::session::table_of("wxid_shared_target");
        let t_four = crate::session::table_of("wxid_only_four_target");
        let backend = std::sync::Arc::new(LocateBackend {
            t_shared: t_shared.clone(),
            t_four: t_four.clone(),
            schema_batches: std::sync::Mutex::new(Vec::new()),
        });
        let svc =
            Service::new(crate::service::Config::default()).with_read_backend(backend.clone());
        let w = build_watcher_for_targets(
            &svc,
            &["wxid_shared_target".into(), "wxid_only_four_target".into()],
        )
        .expect("合成后端应能构建 watcher");

        assert_eq!(
            w.tables,
            vec![
                ("message_0.db".to_string(), t_shared.clone()),
                ("message_3.db".to_string(), t_shared.clone()),
                ("message_4.db".to_string(), t_shared),
                ("message_4.db".to_string(), t_four),
            ],
            "同名表跨 message_0/3/4 多个分片必须全部保留，不能找到首个库就 break"
        );
        let schema_batches = backend.schema_batches.lock().unwrap();
        assert_eq!(schema_batches.len(), 1);
        assert_eq!(
            schema_batches[0].len(),
            3,
            "每个数字分片 1 条 SQL，不含 fts/resource"
        );
        for (_, q) in &schema_batches[0] {
            assert!(q.contains("name LIKE 'Msg_%'"));
            assert!(!q.contains("count(*)"), "不再生成逐表 count(*) 探测");
        }
    }

    #[test]
    fn watch_session_wake_channel_stops_and_drops_immediately() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 1) 显式 stop()：线程阻塞在 60s recv_timeout 上，应被 wake_tx 立即唤醒并退出。
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
        {
            let stop2 = stop.clone();
            let alive2 = alive.clone();
            let h = std::thread::spawn(move || {
                struct AliveGuard(Arc<AtomicBool>);
                impl Drop for AliveGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                let _g = AliveGuard(alive2);
                while !stop2.load(Ordering::SeqCst) {
                    let _ = wake_rx.recv_timeout(Duration::from_secs(60));
                }
            });
            let session = WatchSession {
                stop: stop.clone(),
                wake_tx,
                alive: alive.clone(),
                handle: Some(h),
            };
            std::thread::sleep(Duration::from_millis(30));
            assert!(session.is_running());
            let t0 = Instant::now();
            assert!(
                session.stop(Duration::from_secs(2)),
                "stop 应在超时前 join 成功"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "stop 不应等待 60s 退避结束"
            );
            assert!(!alive.load(Ordering::SeqCst));
        }

        // 2) 未显式 stop 直接 Drop：Drop 同样置 stop 并唤醒线程退出。
        let stop_b = Arc::new(AtomicBool::new(false));
        let alive_b = Arc::new(AtomicBool::new(true));
        let done_b = Arc::new(AtomicBool::new(false));
        let (wake_tx_b, wake_rx_b) = std::sync::mpsc::channel::<()>();
        {
            let stop2 = stop_b.clone();
            let done2 = done_b.clone();
            let h = std::thread::spawn(move || {
                while !stop2.load(Ordering::SeqCst) {
                    let _ = wake_rx_b.recv_timeout(Duration::from_secs(60));
                }
                done2.store(true, Ordering::SeqCst);
            });
            let session = WatchSession {
                stop: stop_b,
                wake_tx: wake_tx_b,
                alive: alive_b.clone(),
                handle: Some(h),
            };
            std::thread::sleep(Duration::from_millis(30));
            drop(session);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !done_b.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(done_b.load(Ordering::SeqCst), "Drop 必须唤醒并终止监视线程");
    }

    #[test]
    fn sender_name_cache_hit_ttl_and_account_dimension() {
        let mut cache: NameCache = HashMap::new();
        let now = Instant::now();
        let k_a: (Option<PathBuf>, Option<String>, String) = (
            Some(PathBuf::from("acct_a")),
            Some("r@chatroom".to_string()),
            "wxid_1".to_string(),
        );
        let k_b: (Option<PathBuf>, Option<String>, String) = (
            Some(PathBuf::from("acct_b")),
            Some("r@chatroom".to_string()),
            "wxid_1".to_string(),
        );

        assert!(name_cache_needs_resolve(&mut cache, &k_a, now));
        cache.insert(k_a.clone(), CachedName::Hit("旧备注".into(), now));
        assert!(
            !name_cache_needs_resolve(&mut cache, &k_a, now),
            "新鲜 Hit 命中"
        );
        assert!(
            name_cache_needs_resolve(&mut cache, &k_b, now),
            "切账号后 key 含账号维度，不复用旧账号 Hit"
        );

        cache.insert(
            k_a.clone(),
            CachedName::Hit("过期备注".into(), now - HIT_TTL - Duration::from_secs(1)),
        );
        assert!(
            name_cache_needs_resolve(&mut cache, &k_a, now),
            "Hit 超过 TTL 必须失效重查"
        );
        assert!(!cache.contains_key(&k_a), "过期 Hit 顺手移除");

        cache.insert(k_a.clone(), CachedName::Miss(now));
        assert!(
            !name_cache_needs_resolve(&mut cache, &k_a, now),
            "新鲜 Miss 在 TTL 内不重查"
        );
        cache.insert(
            k_a.clone(),
            CachedName::Miss(now - MISS_TTL - Duration::from_secs(1)),
        );
        assert!(
            name_cache_needs_resolve(&mut cache, &k_a, now),
            "过期 Miss 重新查询"
        );
    }

    fn ext_hex_for_test(entries: &[(&str, &str)]) -> String {
        fn push_varint(out: &mut Vec<u8>, mut n: usize) {
            loop {
                let mut b = (n & 0x7f) as u8;
                n >>= 7;
                if n != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if n == 0 {
                    break;
                }
            }
        }
        let mut blob = Vec::new();
        for (wx, gn) in entries {
            let mut inner = vec![0x0a];
            push_varint(&mut inner, wx.len());
            inner.extend_from_slice(wx.as_bytes());
            inner.push(0x12);
            push_varint(&mut inner, gn.len());
            inner.extend_from_slice(gn.as_bytes());
            blob.push(0x0a);
            push_varint(&mut blob, inner.len());
            blob.extend(inner);
        }
        blob.iter().map(|b| format!("{b:02x}")).collect()
    }

    struct SenderNameBackend {
        account: PathBuf,
        contact_rows: Vec<Vec<String>>,
        stranger_rows: Vec<Vec<String>>,
        ext_rows: Vec<Vec<String>>,
        batch_calls: std::sync::atomic::AtomicUsize,
        sql_total: std::sync::atomic::AtomicUsize,
    }

    impl crate::service::ReadBackend for SenderNameBackend {
        fn call(&self, op: &ipc::Op) -> crate::error::Result<serde_json::Value> {
            if let ipc::Op::SqlBatch { queries } = op {
                self.batch_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.sql_total
                    .fetch_add(queries.len(), std::sync::atomic::Ordering::SeqCst);
                let batch: Vec<serde_json::Value> = queries
                    .iter()
                    .map(|(db, q)| {
                        if q.contains("FROM stranger") {
                            serde_json::json!({
                                "db": db,
                                "columns": [],
                                "rows": self.stranger_rows,
                            })
                        } else if q.contains("FROM chat_room WHERE") {
                            serde_json::json!({
                                "db": db,
                                "columns": [],
                                "rows": self.ext_rows,
                            })
                        } else {
                            serde_json::json!({
                                "db": db,
                                "columns": [],
                                "rows": self.contact_rows,
                            })
                        }
                    })
                    .collect();
                return Ok(serde_json::json!({ "batch": batch }));
            }
            Ok(serde_json::json!({ "results": [] }))
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
        fn account_root(&self) -> Option<PathBuf> {
            Some(self.account.clone())
        }
    }

    fn make_watch_msg(table: &str, gs: Option<&str>, sn: Option<&str>) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: table.into(),
            local_id: "1".into(),
            sender_id: "2".into(),
            is_self: false,
            local_type: 1,
            create_time: 1_700_000_000,
            kind: "text".into(),
            text: "hi".into(),
            group_sender: gs.map(str::to_string),
            sender_name: sn.map(str::to_string),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: None,
            quote_sender: None,
            quote_text: None,
            server_id: None,
            revoke_target_id: None,
        }
    }

    #[test]
    fn fill_sender_names_batches_rooms_and_keeps_group_nick_priority() {
        use std::sync::atomic::Ordering;

        let room_a = "100@chatroom".to_string();
        let room_b = "200@chatroom".to_string();
        let table_rooms = HashMap::from([
            ("Msg_table_a".to_string(), room_a.clone()),
            ("Msg_table_b".to_string(), room_b.clone()),
        ]);
        let account_a = PathBuf::from("C:/fake/account_a");
        let backend_a = std::sync::Arc::new(SenderNameBackend {
            account: account_a.clone(),
            contact_rows: vec![
                vec![
                    "wxid_shared".into(),
                    "共享微信昵称".into(),
                    "".into(),
                    "alias1".into(),
                ],
                vec![
                    "wxid_rmk".into(),
                    "备注者微信昵称".into(),
                    "备注优先".into(),
                    "alias2".into(),
                ],
            ],
            stranger_rows: vec![vec![
                "wxid_sg".into(),
                "陌生人昵称".into(),
                "".into(),
                "sg".into(),
            ]],
            ext_rows: vec![
                vec![
                    room_a.clone(),
                    ext_hex_for_test(&[("wxid_shared", "A群昵称"), ("wxid_rmk", "A群群名")]),
                ],
                vec![
                    room_b.clone(),
                    ext_hex_for_test(&[("wxid_shared", "B群昵称")]),
                ],
            ],
            batch_calls: std::sync::atomic::AtomicUsize::new(0),
            sql_total: std::sync::atomic::AtomicUsize::new(0),
        });
        let svc_a =
            Service::new(crate::service::Config::default()).with_read_backend(backend_a.clone());
        let cache: std::sync::Mutex<NameCache> = std::sync::Mutex::new(HashMap::new());

        let sample_batch = || {
            vec![
                make_watch_msg("Msg_table_a", Some("wxid_shared"), None),
                make_watch_msg("Msg_table_b", Some("wxid_shared"), None),
                make_watch_msg("Msg_direct", None, Some("wxid_shared")),
                make_watch_msg("Msg_table_a", Some("wxid_rmk"), None),
                make_watch_msg("Msg_table_b", Some("wxid_sg"), None),
                make_watch_msg("Msg_table_a", Some("wxid_missing"), None),
            ]
        };

        let mut batch1 = sample_batch();
        fill_sender_names_with_cache(&svc_a, &table_rooms, &mut batch1, &cache);
        assert_eq!(batch1[0].sender_name.as_deref(), Some("A群昵称"));
        assert_eq!(batch1[1].sender_name.as_deref(), Some("B群昵称"));
        assert_eq!(batch1[2].sender_name.as_deref(), Some("共享微信昵称"));
        assert_eq!(batch1[3].sender_name.as_deref(), Some("备注优先"));
        assert_eq!(batch1[4].sender_name.as_deref(), Some("陌生人昵称"));
        assert_eq!(batch1[5].sender_name, None);
        assert_eq!(batch1[5].sender_wxid.as_deref(), Some("wxid_missing"));
        assert_eq!(batch1[0].sender_wxid.as_deref(), Some("wxid_shared"));

        assert_eq!(
            backend_a.batch_calls.load(Ordering::SeqCst),
            2,
            "跨群只跑 2 轮 sql_batch"
        );
        assert_eq!(
            backend_a.sql_total.load(Ordering::SeqCst),
            3,
            "第 1 轮 1 条 contact + 1 条合并 chat_room IN 查询，第 2 轮 1 条 stranger；绝不逐群 N+1"
        );

        // 第二轮全部命中 Hit / Miss 缓存，不再查库。
        let mut batch2 = sample_batch();
        fill_sender_names_with_cache(&svc_a, &table_rooms, &mut batch2, &cache);
        assert_eq!(batch2[0].sender_name.as_deref(), Some("A群昵称"));
        assert_eq!(backend_a.batch_calls.load(Ordering::SeqCst), 2);

        // 手动把 A 群 wxid_shared 的 Hit 改成已过期：下一次应重新查库并恢复真名。
        {
            let mut c = cache.lock().unwrap();
            let k = (
                Some(account_a.clone()),
                Some(room_a.clone()),
                "wxid_shared".into(),
            );
            c.insert(
                k,
                CachedName::Hit(
                    "过期旧名".into(),
                    Instant::now() - HIT_TTL - Duration::from_secs(1),
                ),
            );
        }
        let mut batch3 = vec![make_watch_msg("Msg_table_a", Some("wxid_shared"), None)];
        fill_sender_names_with_cache(&svc_a, &table_rooms, &mut batch3, &cache);
        assert_eq!(batch3[0].sender_name.as_deref(), Some("A群昵称"));
        assert!(backend_a.batch_calls.load(Ordering::SeqCst) > 2);

        // 切到另一账号（不同 account_root）：旧账号的 A群昵称 / 备注不能串过来。
        let backend_b = std::sync::Arc::new(SenderNameBackend {
            account: PathBuf::from("C:/fake/account_b"),
            contact_rows: vec![vec![
                "wxid_shared".into(),
                "B号微信昵称".into(),
                "B号备注".into(),
                "".into(),
            ]],
            stranger_rows: Vec::new(),
            ext_rows: Vec::new(),
            batch_calls: std::sync::atomic::AtomicUsize::new(0),
            sql_total: std::sync::atomic::AtomicUsize::new(0),
        });
        let svc_b = Service::new(crate::service::Config::default()).with_read_backend(backend_b);
        let mut batch_b = vec![make_watch_msg("Msg_table_a", Some("wxid_shared"), None)];
        fill_sender_names_with_cache(&svc_b, &table_rooms, &mut batch_b, &cache);
        assert_eq!(batch_b[0].sender_name.as_deref(), Some("B号备注"));
    }

    #[test]
    fn name_cache_prune_caps_size_and_evicts_oldest() {
        let mut cache = NameCache::new();
        let now = Instant::now();
        for i in 0..(NAME_CACHE_MAX + 32) {
            let age = Duration::from_millis((NAME_CACHE_MAX + 32 - i) as u64);
            cache.insert(
                (None, None, format!("wxid_{i:05}")),
                CachedName::Hit(format!("u{i}"), now - age),
            );
        }
        assert!(cache.len() > NAME_CACHE_MAX);
        name_cache_prune_if_needed(&mut cache, now);
        assert!(
            cache.len() <= NAME_CACHE_MAX * 3 / 4,
            "淘汰后缓存条数应回落到 3/4 上限以内，当前 {}",
            cache.len()
        );
        // 最新插入的条目应保留，最旧的应被淘汰。
        assert!(
            cache.contains_key(&(None, None, format!("wxid_{:05}", NAME_CACHE_MAX + 31))),
            "最新条目不应被淘汰"
        );
        assert!(
            !cache.contains_key(&(None, None, "wxid_00000".to_string())),
            "最旧条目应被优先淘汰"
        );
    }
}
