//! 实时只读来源：从微信数据库文件复制稳定副本，解密后在临时明文库上执行查询。
//!
//! 读消息、会话发现、监控和 MCP 查询都只走这里，不需要 payload、DLL 或 RVA。
//! 写入（发送）仍由 `Service` 的 payload 路径负责。两层只在 `Service::call` 的
//! 操作分发处汇合，避免读命令因为 payload 版本不匹配而一起失效。
//!
//! 源库是 SQLCipher；不能直接把源文件当普通 SQLite 打开。这里先把主库和 WAL
//! 复制到 `%TEMP%\wxlink-read-*`，确认复制前后源指纹一致，再用已通过第 1 页
//! HMAC 校验的密钥解密整份副本（WAL 同时合并）。明文只留在本次进程拥有的临时
//! 目录里，后端析构时删除。每个库按主库/WAL 大小和 mtime 复用快照。
//!
//! 主库没变、只有 WAL 追加且已提交前缀的盐和 SHA-256 摘要仍匹配时，只解密新
//! 提交的帧：没有查询借用旧明文就原地写回，有借用就复制到新一代快照。WAL 重置、
//! 变短、主库 checkpoint 或任何校验失败都回退到整库重新解密，不会把旧快照当新
//! 消息返回。
//!
//! 红线：全程只读源文件，最多用 `PROCESS_VM_READ` 找回缺失密钥；不加载 DLL、
//! 不调用微信内部函数，也不碰 `SessionTable` 家族（查询仍经过 `sqlguard`）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

#[cfg(test)]
use crate::cipher::decrypt_sqlcipher4_database_tracked;
use crate::cipher::{
    apply_sqlcipher4_wal_update, decrypt_sqlcipher4_database_tracked_ephemeral,
    derive_sqlcipher4_mac_key, plan_sqlcipher4_wal, read_head, verify_sqlcipher4_page1,
    SqlCipher4Key, SqlCipher4Params, SqlCipher4WalPlan, SqlCipher4WalState, DEFAULT_PAGE_SIZE,
};
use crate::error::{Result, WxError};
use crate::keyring::{self, KeyToRemember};
use crate::service::{DbResult, ReadBackend};
use crate::{keyfind, payload_ipc::Op, sqlguard, wechat};

const READ_LIMIT: usize = 500;
const COPY_ATTEMPTS: usize = 3;
pub const READ_MODE: &str = "readonly_snapshot";
/// 显式指定微信账号根目录或 `db_storage` 目录的环境变量名（覆盖自动识别）。
pub const ACCOUNT_DIR_ENV: &str = "WXLINK_ACCOUNT_DIR";
/// 内存密钥扫描最多尝试的响应中 `Weixin.exe` 进程数（按工作集降序）。
const MAX_KEY_SCAN_PIDS: usize = 6;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceFingerprint {
    db_len: u64,
    db_mtime_ns: u128,
    wal_len: Option<u64>,
    wal_mtime_ns: Option<u128>,
}

#[derive(Debug, Clone)]
struct SourceDb {
    basename: String,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct CachedDb {
    fingerprint: SourceFingerprint,
    plain: PathBuf,
    enc_key: [u8; 32],
    mac_key: [u8; 32],
    wal_state: Option<SqlCipher4WalState>,
    last_refresh: &'static str,
}

type DbQueryOutcome = std::result::Result<(String, QueryData), (String, String)>;

/// 批量 SQL 的单条执行结果：错误项的 columns/rows/truncated 无意义，仅供组 JSON 与 DbResult 共用。
struct BatchExecItem {
    db: String,
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    truncated: bool,
    error: Option<String>,
}

/// 源数据库路径索引缓存 TTL：TTL 内源枚举与已知库路径解析直接复用内存索引，不做递归 `read_dir`。
/// 按目标查询未命中缓存或源文件指纹读取失败仍会立刻重扫一次并刷新 TTL，保证新库/移动库即时发现；
/// 30s 到期后下一次源访问兜底重扫。账号 `db_storage` 根另由实例级 `OnceLock` 固定，不在 TTL 内跳账号。
const SOURCE_INDEX_TTL: Duration = Duration::from_secs(30);

/// 同分片并发构建去重等待器：仅作状态通知，绝不在持有 `State` 锁时 wait/notify。
struct BuildWaiter {
    done: Mutex<bool>,
    cv: Condvar,
}

impl BuildWaiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|p| p.into_inner());
        while !*done {
            done = self.cv.wait(done).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn notify(&self) {
        let mut done = self.done.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        self.cv.notify_all();
    }
}

/// Panic 安全的分片构建占位守卫：无论正常完成还是异常退栈，都会在释放 `State` 锁后唤醒所有等待者。
struct BuildGuard<'a> {
    backend: &'a LiveReadBackend,
    cache_key: String,
    waiter: Arc<BuildWaiter>,
    disarmed: bool,
}

impl BuildGuard<'_> {
    fn finish(mut self) {
        self.disarmed = true;
        self.release_inner();
    }

    fn release_inner(&self) {
        {
            let mut state = self.backend.state.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .building
                .get(&self.cache_key)
                .is_some_and(|w| Arc::ptr_eq(w, &self.waiter))
            {
                state.building.remove(&self.cache_key);
            }
        }
        self.waiter.notify();
    }
}

impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.release_inner();
        }
    }
}

#[derive(Default)]
struct State {
    root: Option<PathBuf>,
    /// 仅在 `invalidate_snapshots` / `cleanup_disk_snapshots` 时递增：
    /// 锁外构建完成的快照若发现 epoch 已变化，则不回写 `caches`，改标 `retired` 供本次调用方用完即删。
    invalidate_epoch: u64,
    caches: HashMap<String, CachedDb>,
    /// 当前正在锁外构建（复制/解密/增量刷新）的分片占位表，按 `cache_key` 去重防重复解密及原地写并发冲突。
    building: HashMap<String, Arc<BuildWaiter>>,
    keys: HashMap<[u8; 16], [u8; 32]>,
    key_fail_until: HashMap<[u8; 16], std::time::Instant>,
    in_flight: HashMap<PathBuf, usize>,
    retired: HashSet<PathBuf>,
    /// 跨批次/跨调用复用的只读明文库连接（按明文快照路径索引，初始化为 HashMap::new()）。
    /// Connection: Send 非 Sync 故包 Arc<Mutex<_>>；不放 CachedDb 内，缓存摘除时同步移出关闭句柄。
    conns: HashMap<PathBuf, Arc<Mutex<Connection>>>,
    /// 源库完整路径字符串 → 完整路径：不同子目录下的同名 `.db` 各占独立键，不互相覆盖。
    source_paths: HashMap<String, PathBuf>,
    /// 按 basename 去重（保留 `walk_db_files` 顺序中首个命中项）并按 basename 排序的源列表。
    source_list: Vec<SourceDb>,
    source_indexed_at: Option<std::time::Instant>,
}

/// 一次查询借用的快照文件。持有期间引用计数大于零，刷新快照时不会把
/// 引擎主线程和监视线程正在读的旧明文库删掉；最后一个借用释放后再清理。
struct Snapshot<'a> {
    backend: &'a LiveReadBackend,
    path: PathBuf,
}

impl Snapshot<'_> {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let (conn_to_drop, path_to_remove) = {
            let mut state = self
                .backend
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let last = if let Some(count) = state.in_flight.get_mut(&self.path) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
            if last {
                state.in_flight.remove(&self.path);
                if state.retired.remove(&self.path) {
                    // 退役快照：先在锁内摘出句柄，释放 state 锁后再关 SQLite 连接并删文件，避免锁内 I/O。
                    (state.conns.remove(&self.path), Some(self.path.clone()))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        };
        drop(conn_to_drop);
        if let Some(path) = path_to_remove {
            let _ = fs::remove_file(&path);
        }
    }
}

struct Pending<'a> {
    result_indices: Vec<usize>,
    /// 展示与临时文件名用的 basename。
    db: String,
    /// `caches` 缓存键（源库完整路径字符串）。
    cache_key: String,
    /// 本分片独占的文件序号，避免同批次不同目录同名库撞名覆盖。
    seq: u64,
    source: PathBuf,
    stage: PathBuf,
    copy: PathBuf,
    fingerprint: SourceFingerprint,
    head: Vec<u8>,
    salt: [u8; 16],
    guard: BuildGuard<'a>,
}

/// 只读快照后端。`Service::new` 默认使用它；测试可注入固定数据库目录和临时目录。
pub struct LiveReadBackend {
    db_storage: Option<PathBuf>,
    /// 实例级固定的默认 `db_storage` 根（只缓存非空结果）：避免多账号目录体积此消彼长时，
    /// 同一后端的不同查询或 `account_root()` 跳到不同账号目录。
    resolved_db_storage: OnceLock<PathBuf>,
    fixed_root: Option<PathBuf>,
    keyring_path: PathBuf,
    legacy_key_cache: PathBuf,
    allow_memory_scan: bool,
    /// 无锁递增的文件序号，生成唯一 `stage-{seq}` / `snap-{seq}` 路径。
    file_seq: AtomicU64,
    /// 仅用于串行化进程内存密钥扫描，避免并发冷 miss 同时发起多遍 `PROCESS_VM_READ`。
    mem_scan_lock: Mutex<()>,
    state: Mutex<State>,
    #[cfg(test)]
    stage_copies: std::sync::atomic::AtomicUsize,
    /// 测试计数 keyring 文件真正读盘反序列化的次数：验证热路径零读盘、冷路径最多一次。
    #[cfg(test)]
    keyring_file_loads: std::sync::atomic::AtomicUsize,
    /// 源目录全量扫描计数钩子（`AtomicUsize` 而非 `Cell`，保持后端 `Sync`）：验证 TTL 命中零扫描。
    #[cfg(test)]
    source_scans: std::sync::atomic::AtomicUsize,
    /// 测试注入候选 `xwechat_files` 根，避免改写进程级 `USERPROFILE` 影响并行测试。
    #[cfg(test)]
    storage_roots_override: Option<Vec<PathBuf>>,
}

impl LiveReadBackend {
    pub fn from_default_account() -> Self {
        Self {
            db_storage: None,
            resolved_db_storage: OnceLock::new(),
            fixed_root: None,
            keyring_path: keyring::keyring_path(),
            legacy_key_cache: legacy_key_cache_path(),
            allow_memory_scan: true,
            file_seq: AtomicU64::new(0),
            mem_scan_lock: Mutex::new(()),
            state: Mutex::new(State::default()),
            #[cfg(test)]
            stage_copies: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            keyring_file_loads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            source_scans: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            storage_roots_override: None,
        }
    }

    #[cfg(test)]
    fn for_tests(db_storage: PathBuf, root: PathBuf, keyring: PathBuf) -> Self {
        Self {
            db_storage: Some(db_storage),
            resolved_db_storage: OnceLock::new(),
            fixed_root: Some(root.clone()),
            keyring_path: keyring,
            legacy_key_cache: root.join("absent-legacy-key.json"),
            allow_memory_scan: false,
            file_seq: AtomicU64::new(0),
            mem_scan_lock: Mutex::new(()),
            state: Mutex::new(State::default()),
            #[cfg(test)]
            stage_copies: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            keyring_file_loads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            source_scans: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            storage_roots_override: None,
        }
    }

    /// 构造绑定到指定账号根目录或 `db_storage` 目录的只读后端。
    pub fn from_account_dir(account_or_db_storage: &Path) -> Result<Self> {
        let dir = normalize_db_storage_path(account_or_db_storage).ok_or_else(|| {
            WxError::Other(format!(
                "指定的微信账号目录无效或不包含 db_storage: {}",
                account_or_db_storage.display()
            ))
        })?;
        Ok(Self {
            db_storage: Some(dir),
            resolved_db_storage: OnceLock::new(),
            fixed_root: None,
            keyring_path: keyring::keyring_path(),
            legacy_key_cache: legacy_key_cache_path(),
            allow_memory_scan: true,
            file_seq: AtomicU64::new(0),
            mem_scan_lock: Mutex::new(()),
            state: Mutex::new(State::default()),
            #[cfg(test)]
            stage_copies: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            keyring_file_loads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            source_scans: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            storage_roots_override: None,
        })
    }

    fn source_dir(&self) -> Result<PathBuf> {
        if let Some(path) = &self.db_storage {
            return Ok(path.clone());
        }
        if let Some(dir) = self.resolved_db_storage.get() {
            return Ok(dir.clone());
        }
        #[cfg(test)]
        let use_env = self.storage_roots_override.is_none();
        #[cfg(not(test))]
        let use_env = true;
        if use_env {
            if let Some(raw) = env_account_dir_raw() {
                let dir = normalize_db_storage_path(&raw).ok_or_else(|| {
                    WxError::Other(format!(
                        "环境变量 {ACCOUNT_DIR_ENV} 指向的目录无效或不包含 db_storage: {}",
                        raw.display()
                    ))
                })?;
                return Ok(self.resolved_db_storage.get_or_init(|| dir).clone());
            }
        }
        let roots = self.default_storage_roots();
        let dir = find_default_db_storage(&roots).ok_or_else(|| {
            WxError::Other(format!(
                "没有找到微信账号的 db_storage 目录；只读快照无法启动。请先登录微信，确认 \
                 Documents\\xwechat_files 下的账号目录可访问，或设置 {ACCOUNT_DIR_ENV} 指定账号目录"
            ))
        })?;
        // 并发首次解析以 `get_or_init` 写入者为准，保证全实例固定同一个目录；
        // 上面 `None` 已提前返回错误，未写入 `OnceLock`，用户登录后下次调用仍可重试。
        Ok(self.resolved_db_storage.get_or_init(|| dir).clone())
    }

    fn default_storage_roots(&self) -> Vec<PathBuf> {
        #[cfg(test)]
        if let Some(roots) = &self.storage_roots_override {
            return roots.clone();
        }
        default_xwechat_roots()
    }

    fn next_file_seq(&self) -> u64 {
        self.file_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 锁外准备临时快照根目录，仅在发布 `state.root` 时短暂持锁。
    fn ensure_root_unlocked(&self) -> std::result::Result<PathBuf, String> {
        if let Some(root) = self.fixed_root.as_deref() {
            create_private_snapshot_root(root)?;
            return Ok(root.to_path_buf());
        }
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(root) = &state.root {
                return Ok(root.clone());
            }
        }
        static STARTUP_SWEEP: OnceLock<()> = OnceLock::new();
        STARTUP_SWEEP.get_or_init(|| {
            let _ = cleanup_stale_snapshot_dirs_now();
        });
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("wxlink-read-{}-{stamp}-{n}", std::process::id()));
        create_private_snapshot_root(&root)?;
        let winner = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = &state.root {
                Some(existing.clone())
            } else {
                state.root = Some(root.clone());
                None
            }
        };
        if let Some(existing) = winner {
            let _ = fs::remove_dir_all(&root);
            Ok(existing)
        } else {
            Ok(root)
        }
    }

    /// 锁外递归扫描一次当前固定的 `db_storage`，只在替换索引时短暂持 `state` 锁。
    fn scan_source_index_unlocked(&self) -> Result<()> {
        let dir = self.source_dir()?;
        #[cfg(test)]
        self.source_scans.fetch_add(1, Ordering::Relaxed);
        let mut files = Vec::new();
        walk_db_files(&dir, &mut files)?;
        let mut next_paths: HashMap<String, PathBuf> = HashMap::with_capacity(files.len());
        let mut next_list: Vec<SourceDb> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for path in files {
            let Some(basename) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // 完整路径索引保留所有 `.db` 文件；对外/按 basename 列表仍维持原规则：
            // 同一 basename 只保留 `walk_db_files` 顺序中的首个命中项。
            next_paths.insert(source_path_key(&path), path.clone());
            if seen.insert(basename.to_string()) {
                next_list.push(SourceDb {
                    basename: basename.to_string(),
                    path,
                });
            }
        }
        next_list.sort_by(|a, b| a.basename.cmp(&b.basename));
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.source_paths = next_paths;
        state.source_list = next_list;
        state.source_indexed_at = Some(std::time::Instant::now());
        Ok(())
    }

    /// 保证源索引可用于解析 `targets`，返回本次是否执行了重扫（锁外执行目录遍历）。
    fn ensure_source_index_unlocked(&self, targets: &[String]) -> Result<bool> {
        let all_known = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fresh = state
                .source_indexed_at
                .is_some_and(|t| t.elapsed() < SOURCE_INDEX_TTL);
            fresh
                && targets
                    .iter()
                    .all(|t| self.lookup_source(&state, t).is_some())
        };
        if all_known {
            return Ok(false);
        }
        self.scan_source_index_unlocked()?;
        Ok(true)
    }

    /// 按完整/相对路径优先、basename 原优先级（索引首个命中）解析源库完整路径。
    fn lookup_source(&self, state: &State, target: &str) -> Option<PathBuf> {
        if target.contains(['\\', '/']) {
            let candidate = PathBuf::from(target);
            let full = match (candidate.is_absolute(), self.source_dir()) {
                (true, _) => Some(candidate),
                (false, Ok(dir)) => Some(dir.join(&candidate)),
                (false, Err(_)) => None,
            };
            if let Some(found) = full.and_then(|p| {
                state
                    .source_paths
                    .get(source_path_key(&p).as_str())
                    .cloned()
            }) {
                return Some(found);
            }
        }
        let base = normalize_db_name(target);
        state
            .source_list
            .iter()
            .find(|s| s.basename == base)
            .map(|s| s.path.clone())
    }

    fn sources(&self) -> Result<Vec<SourceDb>> {
        // 多会话 `read_messages` 每次都会经 `message_dbs()` 触发 `Op::Discover`，
        // 这里走 TTL 缓存且在锁外完成目录遍历，避免阻塞并发读。
        self.ensure_source_index_unlocked(&[])?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(state.source_list.clone())
    }

    fn dispatch(&self, op: &Op) -> Result<Value> {
        match op {
            Op::Discover => {
                let sources = self.sources()?;
                let dbs: Vec<Value> = sources
                    .iter()
                    .map(|s| {
                        json!({
                            "basename": s.basename,
                            "path": s.path.display().to_string(),
                        })
                    })
                    .collect();
                Ok(json!({
                    "regions": 0,
                    "candidates": dbs.len(),
                    "db_count": dbs.len(),
                    "dbs": dbs,
                    "source": "readonly_snapshot",
                }))
            }
            Op::Sql { db, query } => {
                sqlguard::check(query)?;
                // SQL 上限取 READ_LIMIT+1：run_query 靠多读第 max_rows+1 行判定 truncated，
                // 若 SQL 本身只放 500 行，超限时 truncated 会被误报成 false。
                let limited_query = sqlguard::ensure_limit(query, READ_LIMIT + 1);
                let db = normalize_db_name(db);
                let targets: Vec<String> = if db.is_empty() {
                    self.sources()?.into_iter().map(|s| s.basename).collect()
                } else {
                    vec![db.clone()]
                };
                let mut results = Vec::new();
                for item in self.query_each(&targets, &limited_query, READ_LIMIT)? {
                    match item {
                        Ok((name, data)) => results.push(json!({
                            "db": name,
                            "columns": data.columns,
                            "rows": data.rows,
                            "truncated": data.truncated,
                            "source": "readonly_snapshot",
                        })),
                        Err((name, error)) => results.push(json!({
                            "db": name,
                            "error": error,
                        })),
                    }
                }
                if !db.is_empty() && results.len() == 1 && results[0].get("error").is_some() {
                    return Err(WxError::Database(
                        results[0]["error"]
                            .as_str()
                            .unwrap_or("只读快照查询失败")
                            .to_string(),
                    ));
                }
                if db.is_empty() && results.is_empty() {
                    return Err(WxError::Database("找不到可读取的数据库".into()));
                }
                Ok(json!({ "results": results }))
            }
            Op::SqlBatch { queries } => {
                let items = self.execute_batch_queries(queries)?;
                let results: Vec<Value> = items
                    .into_iter()
                    .map(|item| match item.error {
                        Some(error) => json!({
                            "db": item.db,
                            "error": error,
                        }),
                        None => json!({
                            "db": item.db,
                            "columns": item.columns,
                            "rows": item.rows,
                            "truncated": item.truncated,
                        }),
                    })
                    .collect();
                Ok(json!({ "batch": results }))
            }
            Op::DumpTable {
                db,
                table,
                after_rowid,
                limit,
            } => self.dump_table(db, table, *after_rowid, *limit),
            other => Err(WxError::Other(format!(
                "只读快照后端不支持写操作: {other:?}"
            ))),
        }
    }

    fn dump_table(&self, db: &str, table: &str, after_rowid: i64, limit: usize) -> Result<Value> {
        let db = normalize_db_name(db);
        if db.is_empty() || db.contains(['\\', '/']) || db.contains("..") {
            return Err(WxError::Other(format!("非法的库名: {db:?}")));
        }
        if table.is_empty()
            || table.len() > 200
            || !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(WxError::Other(format!("非法的表名: {table:?}")));
        }
        let lim = limit.clamp(1, 5000);
        // SQL 上限取 lim + 1：run_query 靠多读第 max_rows + 1 行判定 truncated，
        // 否则 LIMIT lim 时 truncated 永远被误报成 false。
        let sql_lim = lim + 1;
        let query = format!(
            "SELECT rowid AS __rowid, * FROM \"{table}\" WHERE rowid > {after_rowid} \
             ORDER BY rowid LIMIT {sql_lim}"
        );
        sqlguard::check(&query)?;
        let plain = self.ensure_one(&db)?;
        let data = self.query_with_cached_conn(plain.path(), &query, lim, true)?;
        let last_rowid = data
            .rows
            .last()
            .and_then(|row| row.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(after_rowid);
        Ok(json!({
            "db": db,
            "table": table,
            "columns": data.columns,
            "rows": data.rows,
            "types": data.types,
            "count": data.rows.len(),
            "last_rowid": last_rowid,
            "truncated": data.truncated,
        }))
    }

    /// Op::SqlBatch 与原生 DbResult 直通共用的批查询核心：顺序、去重 prepare、错误项与旧 dispatch 一致。
    fn execute_batch_queries(&self, queries: &[(String, String)]) -> Result<Vec<BatchExecItem>> {
        for (_, query) in queries {
            sqlguard::check(query)?;
        }
        let limited_queries: Vec<String> = queries
            .iter()
            .map(|(_, q)| sqlguard::ensure_limit(q, READ_LIMIT + 1))
            .collect();
        // 一次请求只枚举、复制和解密每个库一次，且把所有缺失 salt 合并成
        // 一次内存扫描。监控一轮会包含几十个同库查询，若逐条 prepare，
        // 冷缓存下会重复扫堆，热路径也会反复 stat 全部库文件。
        let mut unique: Vec<String> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut query_indices: Vec<usize> = Vec::with_capacity(queries.len());
        for (db, _) in queries {
            let name = normalize_db_name(db);
            let idx = match positions.get(&name).copied() {
                Some(i) => i,
                None => {
                    let i = unique.len();
                    positions.insert(name.clone(), i);
                    unique.push(name);
                    i
                }
            };
            query_indices.push(idx);
        }
        let prepared = self.ensure_dbs(&unique);
        let mut items = Vec::with_capacity(queries.len());
        for (query, index) in limited_queries.iter().zip(query_indices) {
            let Some(name) = unique.get(index) else {
                continue;
            };
            let Some(item) = prepared.get(index) else {
                continue;
            };
            let plain = match item {
                Ok(path) => path,
                Err(error) => {
                    items.push(BatchExecItem {
                        db: name.clone(),
                        columns: Vec::new(),
                        rows: Vec::new(),
                        truncated: false,
                        error: Some(error.to_string()),
                    });
                    continue;
                }
            };
            // prepared 中的 Snapshot pin 在整个批循环期间一直存活；连接锁仅在单次查询内持有。
            match self.query_with_cached_conn(plain.path(), query, READ_LIMIT, false) {
                Ok(data) => items.push(BatchExecItem {
                    db: name.clone(),
                    columns: data.columns,
                    rows: data.rows,
                    truncated: data.truncated,
                    error: None,
                }),
                Err(error) => items.push(BatchExecItem {
                    db: name.clone(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    truncated: false,
                    error: Some(error.to_string()),
                }),
            }
        }
        Ok(items)
    }

    /// 原生批查询直通 DbResult：省掉中间 JSON DOM 与二次字符串解析。
    /// error 项对齐 service.rs parse_sql_results 的映射规则（columns/rows 置空 Vec）。
    fn run_native_sql_batch(&self, queries: &[(String, String)]) -> Result<Vec<DbResult>> {
        let items = self.execute_batch_queries(queries)?;
        Ok(items
            .into_iter()
            .map(|item| match item.error {
                Some(error) => DbResult {
                    db: item.db,
                    columns: Vec::new(),
                    rows: Vec::new(),
                    error: Some(error),
                },
                None => DbResult {
                    db: item.db,
                    columns: item.columns,
                    rows: item.rows,
                    error: None,
                },
            })
            .collect())
    }

    fn ensure_one(&self, db: &str) -> Result<Snapshot<'_>> {
        let mut items = self.ensure_dbs(&[db.to_string()]);
        match items.pop() {
            Some(Ok(path)) => Ok(path),
            Some(Err(error)) => Err(error),
            None => Err(WxError::Database(format!("无法准备只读快照: {db}"))),
        }
    }

    fn query_each(
        &self,
        dbs: &[String],
        query: &str,
        max_rows: usize,
    ) -> Result<Vec<DbQueryOutcome>> {
        let prepared = self.ensure_dbs(dbs);
        let mut out = Vec::with_capacity(dbs.len());
        for (db, item) in dbs.iter().zip(prepared) {
            let plain = match item {
                Ok(path) => path,
                Err(error) => {
                    out.push(Err((db.clone(), error.to_string())));
                    continue;
                }
            };
            let result = self.query_with_cached_conn(plain.path(), query, max_rows, false);
            out.push(match result {
                Ok(data) => Ok((db.clone(), data)),
                Err(error) => Err((db.clone(), error.to_string())),
            });
        }
        Ok(out)
    }

    /// 获取明文快照路径对应的缓存只读连接；命中返回 Arc::clone，未命中在 state 锁外 open_plain 后入库。
    /// 调用方绝不能在持有 state 锁时调用本函数；open 失败直接返回 Err，绝不缓存失败连接。
    fn cached_conn(&self, plain: &Path) -> Result<Arc<Mutex<Connection>>> {
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = state.conns.get(plain) {
                return Ok(Arc::clone(existing));
            }
        }
        // 锁外打开 SQLite，避免 open/pragma 阻塞其它分片；未入库的竞争失败者在本函数返回时关闭。
        let opened = open_plain(plain)?;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = state.conns.get(plain) {
            return Ok(Arc::clone(existing));
        }
        // 已退役的快照绝不补回 state.conns，避免阻挡 Snapshot::drop 删除文件。
        if state.retired.contains(plain) {
            return Ok(Arc::new(Mutex::new(opened)));
        }
        let arc = Arc::new(Mutex::new(opened));
        state.conns.insert(plain.to_path_buf(), Arc::clone(&arc));
        Ok(arc)
    }

    /// 经跨批次缓存的只读连接执行查询。open_plain 使用 SQLITE_OPEN_NO_MUTEX，必须全程持有外层 Mutex guard。
    /// 铁律：持有 conn guard 期间绝不回锁 state；调用方在外层持有 Snapshot pin 直到本函数返回（guard/arc 先析构）。
    fn query_with_cached_conn(
        &self,
        snap_path: &Path,
        sql: &str,
        max_rows: usize,
        want_types: bool,
    ) -> Result<QueryData> {
        let arc = self.cached_conn(snap_path)?;
        let guard = arc.lock().unwrap_or_else(|p| p.into_inner());
        run_query(&guard, sql, max_rows, want_types).map_err(|e| WxError::Database(e.to_string()))
    }

    /// 替换缓存项并收集被淘汰的旧句柄/文件，供调用方在释放 `state` 锁后关闭句柄并删除旧文件。
    fn replace_cached_deferred(
        state: &mut State,
        cache_key: &str,
        cached: CachedDb,
    ) -> (PathBuf, Option<Arc<Mutex<Connection>>>, Option<PathBuf>) {
        let final_path = cached.plain.clone();
        let mut evicted_conn = None;
        let mut evicted_file = None;
        if let Some(old) = state.caches.insert(cache_key.to_string(), cached) {
            if old.plain != final_path {
                evicted_conn = state.conns.remove(&old.plain);
                if state.in_flight.get(&old.plain).copied().unwrap_or(0) > 0 {
                    state.retired.insert(old.plain);
                } else {
                    evicted_file = Some(old.plain);
                }
            }
        }
        (final_path, evicted_conn, evicted_file)
    }

    /// 锁外执行 WAL 增量刷新（调用方必须已通过 `state.building` 独占该 `cache_key`）。
    ///
    /// 重 I/O（`copy_wal_stable`、`plan_sqlcipher4_wal`、原地备份/写回/回滚、CoW `fs::copy`）
    /// 全部在 `state` 锁外执行；原地写回前通过 `in_flight` 独占写 pin 阻断 `invalidate_snapshots`
    /// 提前删文件，CoW 复制前同样 pin 住旧快照防止并发失效删除源文件。
    #[allow(clippy::too_many_arguments)]
    fn try_incremental_refresh_unlocked<'a>(
        &'a self,
        cache_key: &str,
        label: &str,
        source: &Path,
        cached: &CachedDb,
        fingerprint: &SourceFingerprint,
        start_epoch: u64,
        pin_count: usize,
    ) -> std::result::Result<Vec<Snapshot<'a>>, String> {
        let main_unchanged = cached.fingerprint.db_len == fingerprint.db_len
            && cached.fingerprint.db_mtime_ns == fingerprint.db_mtime_ns;
        if !main_unchanged
            || fingerprint.wal_len.is_none()
            || !cached.plain.is_file()
            || !wal_path(source).is_file()
        {
            return Err("主库变化、WAL 缺失或旧快照不在".into());
        }
        let seq = self.next_file_seq();
        let root = self.ensure_root_unlocked()?;
        let stage = root.join(format!("stage-inc-{seq}-{}", safe_name(label)));
        let result = (|| -> std::result::Result<Vec<Snapshot<'a>>, String> {
            let stable = copy_wal_stable(source, &stage)?;
            if stable.db_len != cached.fingerprint.db_len
                || stable.db_mtime_ns != cached.fingerprint.db_mtime_ns
            {
                return Err("复制 WAL 时主库发生变化".into());
            }
            let params = SqlCipher4Params::default();
            let plan = plan_sqlcipher4_wal(
                &stage.join("source.db-wal"),
                &cached.enc_key,
                &cached.mac_key,
                &params,
                cached.wal_state.as_ref(),
            )
            .map_err(|e| format!("WAL 增量校验失败: {e}"))?;
            let update = match plan {
                SqlCipher4WalPlan::Unchanged { state: wal_state } => {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.invalidate_epoch != start_epoch
                        || !state
                            .caches
                            .get(cache_key)
                            .is_some_and(|e| e.plain == cached.plain)
                    {
                        return Err("增量检查期间快照已失效".into());
                    }
                    if let Some(entry) = state.caches.get_mut(cache_key) {
                        entry.fingerprint = stable;
                        entry.wal_state = wal_state;
                        entry.last_refresh = "incremental";
                    }
                    return Ok(self.pin_many(&mut state, &cached.plain, pin_count));
                }
                SqlCipher4WalPlan::NeedsFullDecrypt(reason) => return Err(reason),
                SqlCipher4WalPlan::Update(update) => update,
            };

            let old_len = fs::metadata(&cached.plain)
                .map_err(|e| format!("读取旧快照信息失败 {}: {e}", cached.plain.display()))?
                .len();
            let new_len = update.final_pages.saturating_mul(params.page_size as u64);

            // 在短暂 state 锁内决策原地写回还是 CoW，并立即加上对应的 pin 保护旧文件。
            enum Mode<'b> {
                InPlace {
                    write_pin: Snapshot<'b>,
                    evicted_conn: Option<Arc<Mutex<Connection>>>,
                },
                Cow {
                    read_pin: Snapshot<'b>,
                },
            }
            let mode = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.invalidate_epoch != start_epoch
                    || !state
                        .caches
                        .get(cache_key)
                        .is_some_and(|e| e.plain == cached.plain)
                {
                    return Err("增量应用前快照已失效".into());
                }
                let borrowed = state.in_flight.get(&cached.plain).copied().unwrap_or(0) > 0;
                if !borrowed && new_len >= old_len {
                    let evicted_conn = state.conns.remove(&cached.plain);
                    // 独占写 pin：building 阻止其它读者 pin，in_flight=1 阻止 invalidate_snapshots 直接删文件。
                    let write_pin = self.pin(&mut state, cached.plain.clone());
                    Mode::InPlace {
                        write_pin,
                        evicted_conn,
                    }
                } else {
                    let read_pin = self.pin(&mut state, cached.plain.clone());
                    Mode::Cow { read_pin }
                }
            };

            match mode {
                Mode::InPlace {
                    write_pin,
                    evicted_conn,
                } => {
                    // 先在锁外关闭可能缓存的只读连接释放句柄，再原地备份并写回。
                    drop(evicted_conn);
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&cached.plain)
                        .map_err(|e| format!("打开缓存快照失败 {}: {e}", cached.plain.display()))?;
                    let page_size = params.page_size;
                    let page_size_u64 = page_size as u64;
                    let mut backup_buf: Vec<u8> =
                        Vec::with_capacity(update.pages.len() * page_size);
                    let mut backups: HashMap<u32, Option<usize>> =
                        HashMap::with_capacity(update.pages.len());
                    for (pgno, _) in &update.pages {
                        if backups.contains_key(pgno) {
                            continue;
                        }
                        let offset = pgno.saturating_sub(1) as u64 * page_size_u64;
                        let original = if offset + page_size_u64 <= old_len {
                            let start = backup_buf.len();
                            backup_buf.resize(start + page_size, 0);
                            file.seek(SeekFrom::Start(offset))
                                .and_then(|_| {
                                    file.read_exact(&mut backup_buf[start..start + page_size])
                                })
                                .map_err(|e| format!("备份旧页 {pgno} 失败: {e}"))?;
                            Some(start)
                        } else {
                            None
                        };
                        backups.insert(*pgno, original);
                    }
                    if let Err(apply_err) = apply_sqlcipher4_wal_update(&mut file, &params, &update)
                    {
                        let mut rollback_error = None;
                        for (pgno, original) in &backups {
                            if let Some(start) = *original {
                                let offset = (*pgno as u64 - 1) * page_size_u64;
                                if let Err(e) = file.seek(SeekFrom::Start(offset)).and_then(|_| {
                                    file.write_all(&backup_buf[start..start + page_size])
                                }) {
                                    rollback_error = Some(format!("恢复第 {pgno} 页失败: {e}"));
                                    break;
                                }
                            }
                        }
                        if rollback_error.is_none() {
                            if let Err(e) = file.set_len(old_len) {
                                rollback_error = Some(format!("恢复旧快照长度失败: {e}"));
                            }
                        }
                        if rollback_error.is_none() {
                            if let Err(e) = file.flush() {
                                rollback_error = Some(format!("刷新回滚后的快照失败: {e}"));
                            }
                        }
                        drop(file);
                        if let Some(rollback_err) = rollback_error {
                            let evicted = {
                                let mut state = self
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                if state
                                    .caches
                                    .get(cache_key)
                                    .is_some_and(|e| e.plain == cached.plain)
                                {
                                    state.caches.remove(cache_key);
                                }
                                state.retired.insert(cached.plain.clone());
                                state.conns.remove(&cached.plain)
                            };
                            drop(evicted);
                            // drop(write_pin) 看到 retired 后自动删掉已损坏文件。
                            drop(write_pin);
                            return Err(format!(
                                "原地应用增量失败（{apply_err}），回滚也失败（{rollback_err}）"
                            ));
                        }
                        drop(write_pin);
                        return Err(format!("原地应用增量失败（{apply_err}），旧快照已恢复"));
                    }
                    drop(file);
                    // 原地写回成功：把独占写 pin 直接转成首个读者 Snapshot；若期间已失效，
                    // invalidate_snapshots 已把 cached.plain 标成 retired，不回写 caches，用完即删。
                    let mut snaps = Vec::with_capacity(pin_count);
                    snaps.push(write_pin);
                    {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state.invalidate_epoch == start_epoch {
                            if let Some(entry) = state.caches.get_mut(cache_key) {
                                if entry.plain == cached.plain {
                                    entry.fingerprint = stable;
                                    entry.wal_state = Some(update.state);
                                    entry.last_refresh = "incremental";
                                }
                            }
                        }
                        for _ in 1..pin_count {
                            snaps.push(self.pin(&mut state, cached.plain.clone()));
                        }
                    }
                    Ok(snaps)
                }
                Mode::Cow { read_pin } => {
                    let plain_tmp = stage.join("plain.db");
                    let copy_res = fs::copy(&cached.plain, &plain_tmp);
                    drop(read_pin);
                    copy_res.map_err(|e| {
                        format!("复制旧明文快照 {} 失败: {e}", cached.plain.display())
                    })?;
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&plain_tmp)
                        .map_err(|e| format!("打开增量明文副本失败: {e}"))?;
                    apply_sqlcipher4_wal_update(&mut file, &params, &update)
                        .map_err(|e| format!("应用增量到副本失败: {e}"))?;
                    drop(file);
                    let final_path = self
                        .ensure_root_unlocked()
                        .map_err(|e| format!("准备快照目录失败: {e}"))?
                        .join(format!("snap-{seq}-{}.db", safe_name(label)));
                    fs::rename(&plain_tmp, &final_path)
                        .map_err(|e| format!("发布增量快照 {} 失败: {e}", final_path.display()))?;
                    let (snaps, evicted_conn, evicted_file) = {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state.invalidate_epoch == start_epoch {
                            let new_cached = CachedDb {
                                fingerprint: stable,
                                plain: final_path.clone(),
                                enc_key: cached.enc_key,
                                mac_key: cached.mac_key,
                                wal_state: Some(update.state),
                                last_refresh: "incremental",
                            };
                            let (published, ec, ef) =
                                Self::replace_cached_deferred(&mut state, cache_key, new_cached);
                            (self.pin_many(&mut state, &published, pin_count), ec, ef)
                        } else {
                            // 构建期间发生了 invalidate_snapshots：不入 caches，标 retired 供本次调用方用完即删。
                            state.retired.insert(final_path.clone());
                            (
                                self.pin_many(&mut state, &final_path, pin_count),
                                None,
                                None,
                            )
                        }
                    };
                    drop(evicted_conn);
                    if let Some(old) = evicted_file {
                        let _ = fs::remove_file(old);
                    }
                    Ok(snaps)
                }
            }
        })();
        let _ = fs::remove_dir_all(&stage);
        result
    }

    /// 为一次查询批量准备所需快照。
    ///
    /// 重 I/O（目录扫描、文件复制、WAL 校验、进程内存密钥扫描、整库解密）全部在 `state` 锁外完成，
    /// 同分片并发请求经 `state.building` 去重，且严格遵守「先完成并释放全部自己认领的分片，再等待
    /// 其它线程构建中的分片」规则，彻底杜绝跨分片 ABBA 死锁。
    fn ensure_dbs<'a>(&'a self, dbs: &[String]) -> Vec<Result<Snapshot<'a>>> {
        let names: Vec<String> = dbs.iter().map(|db| normalize_db_name(db)).collect();
        let mut results: Vec<Option<Result<Snapshot<'a>>>> = (0..dbs.len()).map(|_| None).collect();
        let mut refreshed_once = match self.ensure_source_index_unlocked(dbs) {
            Ok(scanned) => scanned,
            Err(e) => {
                return dbs
                    .iter()
                    .map(|_| Err(WxError::Other(e.to_string())))
                    .collect();
            }
        };

        // 第一步：按源路径解析并按 cache_key 去重，避免单次批量含重复分片名时自锁或重复解密。
        struct UniqueTarget {
            name: String,
            cache_key: String,
            source_path: PathBuf,
            fingerprint: SourceFingerprint,
            result_indices: Vec<usize>,
        }
        let mut unique_targets: Vec<UniqueTarget> = Vec::new();
        let mut key_to_unique: HashMap<String, usize> = HashMap::new();

        for (idx, name) in names.into_iter().enumerate() {
            let target = dbs.get(idx).map(String::as_str).unwrap_or(name.as_str());
            let mut source_path = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.lookup_source(&state, target)
            };
            let Some(mut sp) = source_path.take() else {
                results[idx] = Some(Err(WxError::Database(format!(
                    "找不到数据库文件 {name}（缓存尚未由只读快照解密）"
                ))));
                continue;
            };
            let fingerprint = match source_fingerprint(&sp) {
                Ok(fp) => fp,
                Err(_) if !refreshed_once => {
                    refreshed_once = true;
                    match self.scan_source_index_unlocked() {
                        Ok(()) => {
                            let new_sp = {
                                let state = self
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                self.lookup_source(&state, target)
                            };
                            match new_sp {
                                Some(new_path) => {
                                    sp = new_path;
                                    match source_fingerprint(&sp) {
                                        Ok(fp) => fp,
                                        Err(e) => {
                                            results[idx] = Some(Err(e));
                                            continue;
                                        }
                                    }
                                }
                                None => {
                                    results[idx] = Some(Err(WxError::Database(format!(
                                        "找不到数据库文件 {name}（缓存尚未由只读快照解密）"
                                    ))));
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            results[idx] = Some(Err(e));
                            continue;
                        }
                    }
                }
                Err(e) => {
                    results[idx] = Some(Err(e));
                    continue;
                }
            };
            let cache_key = source_path_key(&sp);
            if let Some(&u_idx) = key_to_unique.get(&cache_key) {
                unique_targets[u_idx].result_indices.push(idx);
            } else {
                let u_idx = unique_targets.len();
                key_to_unique.insert(cache_key.clone(), u_idx);
                unique_targets.push(UniqueTarget {
                    name,
                    cache_key,
                    source_path: sp,
                    fingerprint,
                    result_indices: vec![idx],
                });
            }
        }

        let params = SqlCipher4Params::default();
        let mut key_files = LazyKeyFiles::default();
        let mut remaining: Vec<UniqueTarget> = unique_targets;
        let mut rounds = 0usize;

        while !remaining.is_empty() {
            rounds += 1;
            struct Claimed<'b> {
                target: UniqueTarget,
                inc_cached: Option<CachedDb>,
                guard: BuildGuard<'b>,
            }
            let mut claimed: Vec<Claimed<'a>> = Vec::new();
            let mut to_wait: Vec<(UniqueTarget, Arc<BuildWaiter>)> = Vec::new();
            let start_epoch;

            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                start_epoch = state.invalidate_epoch;
                for t in remaining.drain(..) {
                    // 必须先检查 building：防止别的线程正在原地写回 cached.plain 时被误 pin。
                    if let Some(waiter) = state.building.get(&t.cache_key).cloned() {
                        to_wait.push((t, waiter));
                        continue;
                    }
                    let hit_path = state
                        .caches
                        .get(t.cache_key.as_str())
                        .filter(|c| c.fingerprint == t.fingerprint && c.plain.is_file())
                        .map(|c| c.plain.clone());
                    if let Some(cached_path) = hit_path {
                        for idx in t.result_indices {
                            results[idx] = Some(Ok(self.pin(&mut state, cached_path.clone())));
                        }
                        continue;
                    }
                    let inc_cached = state
                        .caches
                        .get(t.cache_key.as_str())
                        .filter(|c| {
                            c.plain.is_file()
                                && c.fingerprint.db_len == t.fingerprint.db_len
                                && c.fingerprint.db_mtime_ns == t.fingerprint.db_mtime_ns
                                && t.fingerprint.wal_len.is_some()
                        })
                        .cloned();
                    let waiter = BuildWaiter::new();
                    state
                        .building
                        .insert(t.cache_key.clone(), Arc::clone(&waiter));
                    let guard = BuildGuard {
                        backend: self,
                        cache_key: t.cache_key.clone(),
                        waiter,
                        disarmed: false,
                    };
                    claimed.push(Claimed {
                        target: t,
                        inc_cached,
                        guard,
                    });
                }
            }

            // 第二步：先全部处理并释放自己认领的 claimed，再等待 to_wait，保证零 ABBA 死锁。
            let mut pending: Vec<Pending<'a>> = Vec::new();
            for item in claimed {
                let Claimed {
                    target: t,
                    inc_cached,
                    guard,
                } = item;
                if let Some(cached) = inc_cached {
                    match self.try_incremental_refresh_unlocked(
                        &t.cache_key,
                        &t.name,
                        &t.source_path,
                        &cached,
                        &t.fingerprint,
                        start_epoch,
                        t.result_indices.len(),
                    ) {
                        Ok(snaps) => {
                            for (idx, snap) in t.result_indices.into_iter().zip(snaps) {
                                results[idx] = Some(Ok(snap));
                            }
                            guard.finish();
                            continue;
                        }
                        Err(reason) => {
                            tracing::debug!("{} 增量刷新回退整库: {reason}", t.name);
                        }
                    }
                }

                // 复制前只读源文件页头拿 salt：缓存/keyring 无 key 且处于内存扫描冷却期（或本就不允许
                // 读内存）的分片直接返回缺 key 错误，避免白复制几百 MB 主库+WAL。
                if let Some((salt, head)) = read_stable_source_head(&t.source_path, &t.fingerprint)
                {
                    key_files.ensure_loaded(self);
                    let mut fast_fail: Option<String> = None;
                    {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if let Some(key) = lookup_known_key(
                            &state.keys,
                            key_files.keyring.as_ref().and_then(Option::as_ref),
                            key_files.legacy.flatten(),
                            &salt,
                            &head,
                            &params,
                        ) {
                            state.keys.insert(salt, key);
                            state.key_fail_until.remove(&salt);
                        } else {
                            let in_cooldown = self.allow_memory_scan
                                && state
                                    .key_fail_until
                                    .get(&salt)
                                    .is_some_and(|until| *until > std::time::Instant::now());
                            if !self.allow_memory_scan {
                                fast_fail = Some(why_no_memory_scan());
                            } else if in_cooldown {
                                fast_fail = Some(String::new());
                            }
                        }
                    }
                    if let Some(why_tag) = fast_fail {
                        let why = if why_tag.is_empty() {
                            match wechat::main_process() {
                                Ok(main) => why_not_found_in_live_process(main.pid),
                                Err(e) => format!("微信主进程不可用: {e}"),
                            }
                        } else {
                            why_tag
                        };
                        for idx in t.result_indices {
                            results[idx] = Some(Err(missing_key_error(&why)));
                        }
                        guard.finish();
                        continue;
                    }
                }

                let seq = self.next_file_seq();
                let root = match self.ensure_root_unlocked() {
                    Ok(root) => root,
                    Err(e) => {
                        for idx in t.result_indices {
                            results[idx] = Some(Err(WxError::Other(e.clone())));
                        }
                        guard.finish();
                        continue;
                    }
                };
                let safe = safe_name(&t.name);
                let stage = root.join(format!("stage-{seq}-{safe}"));
                #[cfg(test)]
                self.stage_copies.fetch_add(1, Ordering::Relaxed);
                match copy_stable(&t.source_path, &stage) {
                    Ok((copy, stable_fp)) => match read_page1_copy(&copy) {
                        Ok(head) => {
                            let salt: [u8; 16] =
                                head[..16].try_into().expect("第 1 页含 16 字节 salt");
                            pending.push(Pending {
                                result_indices: t.result_indices,
                                db: t.name,
                                cache_key: t.cache_key,
                                seq,
                                source: t.source_path,
                                stage,
                                copy,
                                fingerprint: stable_fp,
                                head,
                                salt,
                                guard,
                            });
                        }
                        Err(e) => {
                            let _ = fs::remove_dir_all(&stage);
                            for idx in t.result_indices {
                                results[idx] = Some(Err(WxError::Other(e.to_string())));
                            }
                            guard.finish();
                        }
                    },
                    Err(e) => {
                        for idx in t.result_indices {
                            results[idx] = Some(Err(WxError::Other(e.clone())));
                        }
                        guard.finish();
                    }
                }
            }

            if !pending.is_empty() {
                // 先按已知来源解码密钥：内存缓存、多库 keyring、旧单密钥缓存。
                let mut keys: HashMap<[u8; 16], [u8; 32]> = HashMap::new();
                key_files.ensure_loaded(self);
                let mut seen_salts: HashSet<[u8; 16]> = HashSet::new();
                let mut missing_indices: Vec<usize> = Vec::new();
                let mut cooldown_skipped: HashSet<[u8; 16]> = HashSet::new();
                {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for p in &pending {
                        if let Some(key) = lookup_known_key(
                            &state.keys,
                            key_files.keyring.as_ref().and_then(Option::as_ref),
                            key_files.legacy.flatten(),
                            &p.salt,
                            &p.head,
                            &params,
                        ) {
                            state.keys.insert(p.salt, key);
                            state.key_fail_until.remove(&p.salt);
                            keys.insert(p.salt, key);
                        }
                    }
                    let now = std::time::Instant::now();
                    for (i, p) in pending.iter().enumerate() {
                        if keys.contains_key(&p.salt) || !seen_salts.insert(p.salt) {
                            continue;
                        }
                        if state
                            .key_fail_until
                            .get(&p.salt)
                            .is_some_and(|until| *until > now)
                        {
                            cooldown_skipped.insert(p.salt);
                        } else {
                            missing_indices.push(i);
                        }
                    }
                }

                let mut live_note: Option<String> = None;
                let mut found_pid: Option<u32> = None;
                if !missing_indices.is_empty() && self.allow_memory_scan {
                    // 仅对内存扫描串行化，不持 state 锁，避免并发冷 miss 同时扫两遍微信内存。
                    let _scan_guard = self
                        .mem_scan_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut still_missing: Vec<usize> = Vec::new();
                    {
                        let state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let now = std::time::Instant::now();
                        for idx in missing_indices {
                            let p = &pending[idx];
                            if let Some(&k) = state.keys.get(&p.salt) {
                                keys.insert(p.salt, k);
                            } else if state
                                .key_fail_until
                                .get(&p.salt)
                                .is_some_and(|until| *until > now)
                            {
                                cooldown_skipped.insert(p.salt);
                            } else {
                                still_missing.push(idx);
                            }
                        }
                    }
                    let mut fresh: Vec<(PathBuf, [u8; 16], [u8; 32])> = Vec::new();
                    if !still_missing.is_empty() {
                        match wechat::list_processes() {
                            Ok(procs) => {
                                let total_procs = procs.len();
                                let candidates: Vec<wechat::WeChatProcess> = procs
                                    .into_iter()
                                    .filter(|p| p.responding)
                                    .take(MAX_KEY_SCAN_PIDS)
                                    .collect();
                                if candidates.is_empty() {
                                    live_note = Some(if total_procs == 0 {
                                        format!("微信主进程不可用: {}", WxError::NotRunning)
                                    } else {
                                        "微信进程不可读或未响应，无法读取内存密钥".to_string()
                                    });
                                } else {
                                    let mut any_scan_ok = false;
                                    let mut last_scan_err: Option<String> = None;
                                    let mut remaining = still_missing;
                                    for proc in candidates {
                                        if remaining.is_empty() {
                                            break;
                                        }
                                        let samples: Vec<&[u8]> = remaining
                                            .iter()
                                            .map(|&i| pending[i].head.as_slice())
                                            .collect();
                                        match keyfind::find_keys_via_salt(proc.pid, &samples) {
                                            Ok(found) => {
                                                any_scan_ok = true;
                                                let mut next_remaining = Vec::new();
                                                let mut state =
                                                    self.state.lock().unwrap_or_else(|poisoned| {
                                                        poisoned.into_inner()
                                                    });
                                                for (i, item) in remaining.into_iter().zip(found) {
                                                    let p = &pending[i];
                                                    if let Some(item) = item {
                                                        let key = item.check.key;
                                                        state.keys.insert(p.salt, key);
                                                        keys.insert(p.salt, key);
                                                        state.key_fail_until.remove(&p.salt);
                                                        fresh.push((p.source.clone(), p.salt, key));
                                                        if found_pid.is_none() {
                                                            found_pid = Some(proc.pid);
                                                        }
                                                    } else {
                                                        next_remaining.push(i);
                                                    }
                                                }
                                                remaining = next_remaining;
                                            }
                                            Err(e) => {
                                                last_scan_err =
                                                    Some(format!("读取微信内存失败: {e}"));
                                            }
                                        }
                                    }
                                    if any_scan_ok {
                                        if !remaining.is_empty() {
                                            let cooldown_at =
                                                std::time::Instant::now() + KEY_FAIL_COOLDOWN;
                                            let mut state = self
                                                .state
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                                            for i in remaining {
                                                state
                                                    .key_fail_until
                                                    .insert(pending[i].salt, cooldown_at);
                                            }
                                        }
                                    } else if let Some(err) = last_scan_err {
                                        live_note = Some(err);
                                    }
                                }
                            }
                            Err(e) => live_note = Some(format!("微信主进程不可用: {e}")),
                        }
                    }
                    drop(_scan_guard);
                    if !fresh.is_empty() {
                        let entries: Vec<KeyToRemember<'_>> = fresh
                            .iter()
                            .map(|(sample, salt, key)| KeyToRemember { salt, key, sample })
                            .collect();
                        let _ = keyring::remember_many_to(&self.keyring_path, &entries);
                    }
                }

                for p in pending {
                    let Pending {
                        result_indices,
                        db,
                        cache_key,
                        seq,
                        source: _,
                        stage,
                        copy,
                        fingerprint,
                        head: _,
                        salt,
                        guard,
                    } = p;
                    type BuildOutput<'b> = (
                        Vec<Snapshot<'b>>,
                        Option<Arc<Mutex<Connection>>>,
                        Option<PathBuf>,
                    );
                    let build_res = (|| -> Result<BuildOutput<'a>> {
                        let Some(key) = keys.get(&salt).copied() else {
                            let why = live_note.clone().unwrap_or_else(|| {
                                if let Some(pid) = found_pid {
                                    why_not_found_in_live_process(pid)
                                } else if cooldown_skipped.contains(&salt) && self.allow_memory_scan
                                {
                                    match wechat::main_process() {
                                        Ok(main) => why_not_found_in_live_process(main.pid),
                                        Err(e) => format!("微信主进程不可用: {e}"),
                                    }
                                } else {
                                    why_no_memory_scan()
                                }
                            });
                            return Err(missing_key_error(&why));
                        };
                        let plain_tmp = stage.join("plain.db");
                        let (_stats, wal_state) = decrypt_sqlcipher4_database_tracked_ephemeral(
                            &copy,
                            &plain_tmp,
                            &SqlCipher4Key::Raw(key),
                            &params,
                            true,
                        )?;
                        let mac_key = derive_sqlcipher4_mac_key(&key, &salt);
                        let _ = fs::remove_file(&copy);
                        let _ = fs::remove_file(stage.join("source.db-wal"));
                        let final_path = self
                            .ensure_root_unlocked()
                            .map_err(WxError::Other)?
                            .join(format!("snap-{seq}-{}.db", safe_name(&db)));
                        fs::rename(&plain_tmp, &final_path).map_err(|e| {
                            WxError::Other(format!(
                                "发布只读快照 {} 失败: {e}",
                                final_path.display()
                            ))
                        })?;
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state.invalidate_epoch == start_epoch {
                            let new_cached = CachedDb {
                                fingerprint,
                                plain: final_path.clone(),
                                enc_key: key,
                                mac_key,
                                wal_state,
                                last_refresh: "full",
                            };
                            let (published, ec, ef) =
                                Self::replace_cached_deferred(&mut state, &cache_key, new_cached);
                            let snaps = self.pin_many(&mut state, &published, result_indices.len());
                            Ok((snaps, ec, ef))
                        } else {
                            // 构建期间发生了 invalidate_snapshots：不写回 caches，标 retired 用完即删。
                            state.retired.insert(final_path.clone());
                            let snaps =
                                self.pin_many(&mut state, &final_path, result_indices.len());
                            Ok((snaps, None, None))
                        }
                    })();
                    let _ = fs::remove_dir_all(&stage);
                    match build_res {
                        Ok((snaps, ec, ef)) => {
                            drop(ec);
                            if let Some(old) = ef {
                                let _ = fs::remove_file(old);
                            }
                            for (idx, snap) in result_indices.into_iter().zip(snaps) {
                                results[idx] = Some(Ok(snap));
                            }
                        }
                        Err(error) => {
                            let msg = error.to_string();
                            for idx in result_indices {
                                results[idx] = Some(Err(WxError::Other(msg.clone())));
                            }
                        }
                    }
                    guard.finish();
                }
            }

            if to_wait.is_empty() {
                break;
            }
            // 所有自己认领的 BuildGuard 已释放，现在安全等待其它线程完成它们的分片构建。
            for (t, waiter) in to_wait {
                waiter.wait();
                if rounds >= 8 {
                    for idx in t.result_indices {
                        results[idx] =
                            Some(Err(WxError::Database("只读快照并发刷新重试超限".into())));
                    }
                } else {
                    remaining.push(t);
                }
            }
        }

        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(WxError::Database("只读快照未生成".into()))))
            .collect()
    }

    fn pin<'a>(&'a self, state: &mut State, path: PathBuf) -> Snapshot<'a> {
        *state.in_flight.entry(path.clone()).or_default() += 1;
        Snapshot {
            backend: self,
            path,
        }
    }

    fn pin_many<'a>(&'a self, state: &mut State, path: &Path, count: usize) -> Vec<Snapshot<'a>> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.pin(state, path.to_path_buf()));
        }
        out
    }
}

impl ReadBackend for LiveReadBackend {
    fn call(&self, op: &Op) -> Result<Value> {
        self.dispatch(op)
    }

    fn mode(&self) -> &'static str {
        READ_MODE
    }

    fn with_plain_dbs(
        &self,
        dbs: &[String],
        f: &mut dyn FnMut(&[&Connection]) -> Result<Value>,
    ) -> Result<Value> {
        if dbs.is_empty() {
            return f(&[]);
        }
        // 先批量 ensure_dbs 拿齐全部 Snapshot pin：任一失败随 collect 的 `?` 立即释放已拿 pin，
        // 绝不只拿一部分库去回调（避免跨代拼接快照）。
        let pins: Vec<Snapshot<'_>> = self
            .ensure_dbs(dbs)
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        // 在持有任何 conn guard 之前取齐缓存连接 Arc（cached_conn 内部要拿 state 锁）。
        let mut arcs: Vec<Arc<Mutex<Connection>>> = Vec::with_capacity(pins.len());
        for pin in &pins {
            arcs.push(self.cached_conn(pin.path())?);
        }
        // 同一连接 Arc 只锁一次，并按 Mutex 指针地址升序加锁：既支持重复库入参（如两库都缺省回落同一库），
        // 也避免并发调用方传相反库顺序时互相 ABBA。
        let mut sorted_ptrs: Vec<usize> = arcs.iter().map(|a| Arc::as_ptr(a) as usize).collect();
        sorted_ptrs.sort_unstable();
        sorted_ptrs.dedup();
        let mut lock_positions: Vec<usize> = Vec::with_capacity(sorted_ptrs.len());
        for ptr in &sorted_ptrs {
            let pos = arcs
                .iter()
                .position(|a| Arc::as_ptr(a) as usize == *ptr)
                .ok_or_else(|| WxError::Database("快照连接排序索引缺失".into()))?;
            lock_positions.push(pos);
        }
        let mut guards: Vec<std::sync::MutexGuard<'_, Connection>> =
            Vec::with_capacity(lock_positions.len());
        for &pos in &lock_positions {
            guards.push(arcs[pos].lock().unwrap_or_else(|p| p.into_inner()));
        }
        let mut refs: Vec<&Connection> = Vec::with_capacity(arcs.len());
        for a in &arcs {
            let ptr = Arc::as_ptr(a) as usize;
            let idx = sorted_ptrs
                .binary_search(&ptr)
                .map_err(|_| WxError::Database("快照连接索引查找失败".into()))?;
            let guard = guards
                .get(idx)
                .ok_or_else(|| WxError::Database("快照连接 guard 缺失".into()))?;
            refs.push(&**guard);
        }
        // 析构顺序（逆声明序）：refs → guards → arcs → pins；先放 conn 锁再释放 pin，
        // 满足 Snapshot::drop 关于“不得持 guard 回锁 state”与退役清理的约束。
        f(&refs)
    }

    fn account_root(&self) -> Option<PathBuf> {
        // source_dir() 返回的是 `.../<账号目录>/db_storage`，其父目录即账号根（含 msg/attach）。
        self.source_dir()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
    }

    fn sql_batch_db_results(&self, queries: &[(String, String)]) -> Option<Result<Vec<DbResult>>> {
        Some(self.run_native_sql_batch(queries))
    }

    fn message_db_names_native(&self) -> Option<Result<Vec<String>>> {
        let result = (|| -> Result<Vec<String>> {
            self.ensure_source_index_unlocked(&[])?;
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut out: Vec<String> = state
                .source_list
                .iter()
                .filter(|s| crate::census::is_census_message_db_name(&s.basename))
                .map(|s| s.basename.clone())
                .collect();
            out.sort();
            Ok(out)
        })();
        Some(result)
    }

    fn source_snapshot_token(&self, db: &str) -> Option<String> {
        match self.ensure_one(&normalize_db_name(db)) {
            Ok(snap) => {
                // 先在块作用域内读 fingerprint 并释放 state 锁，再 drop(snap) 释放文件 pin。
                let token = {
                    let state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match state
                        .caches
                        .values()
                        .find(|c| c.plain.as_path() == snap.path())
                    {
                        Some(c) => {
                            let path = c.plain.display();
                            let fp = &c.fingerprint;
                            format!("{path}::{fp:?}")
                        }
                        None => {
                            let path = snap.path().display();
                            format!("{path}::uncached")
                        }
                    }
                };
                drop(snap);
                Some(token)
            }
            Err(_) => None,
        }
    }

    fn invalidate_snapshots(&self) -> bool {
        let (conns_to_drop, files_to_remove) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let conns: Vec<Arc<Mutex<Connection>>> = state.conns.drain().map(|(_, c)| c).collect();
            let old_caches = std::mem::take(&mut state.caches);
            let mut files = Vec::new();
            for (_, cached) in old_caches {
                let borrowed = state.in_flight.get(&cached.plain).copied().unwrap_or(0) > 0;
                if borrowed {
                    state.retired.insert(cached.plain);
                } else {
                    files.push(cached.plain);
                }
            }
            // 递增 invalidate_epoch 让锁外正在构建的旧代快照完成时不写回 caches。
            state.invalidate_epoch = state.invalidate_epoch.saturating_add(1);
            (conns, files)
        };
        // 先关闭所有 SQLite 连接释放句柄，再删文件（全部在 state 锁外执行）。
        drop(conns_to_drop);
        for f in files_to_remove {
            let _ = fs::remove_file(f);
        }
        // 保留已验证过的内存密钥：避免每次清快照都去微信进程里重扫一遍内存找 key。
        true
    }

    fn cleanup_disk_snapshots(&self) {
        let (conns_to_drop, files_to_remove, root_to_remove) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let conns: Vec<Arc<Mutex<Connection>>> = state.conns.drain().map(|(_, c)| c).collect();
            let old_caches = std::mem::take(&mut state.caches);
            let mut files = Vec::new();
            for (_, cached) in old_caches {
                let borrowed = state.in_flight.get(&cached.plain).copied().unwrap_or(0) > 0;
                if borrowed {
                    state.retired.insert(cached.plain);
                } else {
                    files.push(cached.plain);
                }
            }
            state.invalidate_epoch = state.invalidate_epoch.saturating_add(1);
            let root = if state.in_flight.is_empty() && state.building.is_empty() {
                self.fixed_root.clone().or_else(|| state.root.take())
            } else {
                None
            };
            (conns, files, root)
        };
        drop(conns_to_drop);
        for f in files_to_remove {
            let _ = fs::remove_file(f);
        }
        if let Some(root) = root_to_remove {
            let _ = fs::remove_dir_all(root);
        }
    }
}

impl Drop for LiveReadBackend {
    fn drop(&mut self) {
        self.cleanup_disk_snapshots();
        if let Some(fixed) = &self.fixed_root {
            let _ = fs::remove_dir_all(fixed);
        }
    }
}

pub fn default_backend() -> Arc<dyn ReadBackend> {
    Arc::new(LiveReadBackend::from_default_account())
}

fn legacy_key_cache_path() -> PathBuf {
    std::env::temp_dir().join("wxlink-sqlcipher-key.json")
}

fn load_legacy_key(path: &Path) -> Option<[u8; 32]> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    SqlCipher4Key::parse_hex_key(value.get("key_hex")?.as_str()?).ok()
}

const KEY_FAIL_COOLDOWN: Duration = Duration::from_secs(30);

fn missing_key_error(why: &str) -> WxError {
    WxError::Other(format!(
        "无法为只读快照取得密钥：{why}。请先运行 wxlink key，或在微信打开该库后重试。"
    ))
}

fn why_not_found_in_live_process(pid: u32) -> String {
    format!("微信进程 {pid} 在运行，但内存里没找到该库密钥（库可能尚未被微信打开）")
}

fn why_no_memory_scan() -> String {
    "密钥缓存未命中，且本次不读取微信内存".to_string()
}

/// ensure_dbs 单次调用内的 keyring / legacy 密钥文件惰性快照。
/// 外层 `None` 表示尚未读盘，内层类型与原预读变量完全一致（`Option<Keyring>` / `Option<[u8; 32]>`），
/// 保证 `lookup_known_key` 的 state.keys → ring → legacy 优先级与校验顺序一字不动。
#[derive(Default)]
struct LazyKeyFiles {
    keyring: Option<Option<keyring::Keyring>>,
    legacy: Option<Option<[u8; 32]>>,
}

impl LazyKeyFiles {
    fn ensure_loaded(&mut self, backend: &LiveReadBackend) {
        if self.keyring.is_none() {
            #[cfg(test)]
            backend.keyring_file_loads.fetch_add(1, Ordering::Relaxed);
            self.keyring = Some(keyring::load_from(&backend.keyring_path).ok());
        }
        if self.legacy.is_none() {
            self.legacy = Some(load_legacy_key(&backend.legacy_key_cache));
        }
    }
}

/// 按原优先级（内存 `state.keys` → keyring → legacy 单密钥）查找并用第 1 页 HMAC 校验，
/// 不触发内存扫描。供复制前预判与复制后统一查找共用同一套优先级与校验。
fn lookup_known_key(
    state_keys: &HashMap<[u8; 16], [u8; 32]>,
    ring: Option<&keyring::Keyring>,
    legacy_key: Option<[u8; 32]>,
    salt: &[u8; 16],
    head: &[u8],
    params: &SqlCipher4Params,
) -> Option<[u8; 32]> {
    if let Some(key) = state_keys.get(salt).copied() {
        if verify_sqlcipher4_page1(&key, head, params) {
            return Some(key);
        }
    }
    if let Some(ring) = ring {
        if let Some(entry) = ring.keys.get(&keyring::salt_hex(salt)) {
            if let Ok(key) = SqlCipher4Key::parse_hex_key(&entry.key_hex) {
                if verify_sqlcipher4_page1(&key, head, params) {
                    return Some(key);
                }
            }
        }
    }
    if let Some(key) = legacy_key {
        if verify_sqlcipher4_page1(&key, head, params) {
            return Some(key);
        }
    }
    None
}

/// 直接从源库读第 1 页页头拿 salt，读完后确认源指纹未变，避免读到半新半旧页头。
/// 任何失败或长度不足一页返回 None，让调用方回退原 `copy_stable` 错误路径。
fn read_stable_source_head(
    source: &Path,
    fingerprint: &SourceFingerprint,
) -> Option<([u8; 16], Vec<u8>)> {
    let head = read_head(source, DEFAULT_PAGE_SIZE).ok()?;
    if head.len() < DEFAULT_PAGE_SIZE {
        return None;
    }
    let after = source_fingerprint(source).ok()?;
    if &after != fingerprint {
        return None;
    }
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&head[..16]);
    Some((salt, head))
}

/// 源库完整路径字符串键：不同子目录下的同名 `.db` 各自独立，不共享缓存槽位。
fn source_path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn normalize_db_name(db: &str) -> String {
    db.rsplit(['\\', '/']).next().unwrap_or(db).to_string()
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn create_private_snapshot_root(root: &Path) -> std::result::Result<(), String> {
    wxlink_common::win_acl::ensure_private_dir_all(root)
        .map_err(|e| format!("创建私有只读快照目录 {} 失败: {e}", root.display()))
}

const MIN_STALE_DIR_AGE_SECS: u64 = 60;
const STALE_SWEEP_INTERVAL_SECS: u64 = 60;
static LAST_SWEEP_SECS: AtomicU64 = AtomicU64::new(0);

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 扫描 `%TEMP%`，只删除严格命名、非重解析点且属主进程已终止的 `wxlink-read-*` 目录。
pub fn cleanup_stale_snapshot_dirs_now() -> usize {
    let now = unix_now_secs();
    LAST_SWEEP_SECS.store(now, Ordering::Relaxed);
    sweep_read_dirs_in(&std::env::temp_dir(), now)
}

/// 进程内 60 秒节流版本，供注入链路和快照初始化调用，避免每次注入全扫 `%TEMP%`。
pub fn cleanup_stale_snapshot_dirs() -> usize {
    let now = unix_now_secs();
    let last = LAST_SWEEP_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < STALE_SWEEP_INTERVAL_SECS {
        return 0;
    }
    if LAST_SWEEP_SECS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return 0;
    }
    sweep_read_dirs_in(&std::env::temp_dir(), now)
}

fn parse_snapshot_dir_name(name: &str) -> Option<(u32, u64)> {
    let rest = name.strip_prefix("wxlink-read-")?;
    let mut parts = rest.split('-');
    let pid_s = parts.next()?;
    let stamp_s = parts.next()?;
    let n_s = parts.next()?;
    if parts.next().is_some()
        || pid_s.is_empty()
        || stamp_s.is_empty()
        || n_s.is_empty()
        || !pid_s.bytes().all(|b| b.is_ascii_digit())
        || !stamp_s.bytes().all(|b| b.is_ascii_digit())
        || !n_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let pid: u32 = pid_s.parse().ok()?;
    let stamp: u64 = stamp_s.parse().ok()?;
    let _: u64 = n_s.parse().ok()?;
    if pid == 0 {
        return None;
    }
    Some((pid, stamp))
}

fn sweep_read_dirs_in(base: &Path, now_unix: u64) -> usize {
    use std::os::windows::fs::MetadataExt;

    let Ok(rd) = fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some((pid, stamp)) = parse_snapshot_dir_name(&name) else {
            continue;
        };
        if now_unix < stamp.saturating_add(MIN_STALE_DIR_AGE_SECS) {
            continue;
        }
        let path = entry.path();
        let Ok(md) = entry.metadata() else { continue };
        if !md.is_dir() || md.file_attributes() & 0x0400 != 0 {
            continue;
        }
        if remove_dir_if_owner_dead(pid, || {
            let _ = fs::remove_dir_all(&path);
        }) && !path.exists()
        {
            removed += 1;
        }
    }
    removed
}

/// 持有进程内核句柄直到删除结束：句柄未关期间 Windows 不会复用该 PID。
/// OpenProcess 报 ERROR_INVALID_PARAMETER（PID 不在表内）时由 >=60 秒目录年龄排除刚建同名目录的竞态。
fn remove_dir_if_owner_dead(pid: u32, remove: impl FnOnce()) -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(h) => {
            let _guard = HandleGuard(h);
            if unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0 {
                remove();
                true
            } else {
                false
            }
        }
        Err(e) => {
            let win32 = (e.code().0 as u32) & 0xFFFF;
            if win32 == 87 {
                remove();
                true
            } else {
                false
            }
        }
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn wal_path(db: &Path) -> PathBuf {
    let mut raw = db.as_os_str().to_os_string();
    raw.push("-wal");
    PathBuf::from(raw)
}

fn source_fingerprint(db: &Path) -> Result<SourceFingerprint> {
    let meta = fs::metadata(db)
        .map_err(|e| WxError::Other(format!("读取源库信息 {} 失败: {e}", db.display())))?;
    let (wal_len, wal_mtime_ns) = match fs::metadata(wal_path(db)) {
        Ok(meta) if meta.is_file() => (Some(meta.len()), Some(mtime_ns(&meta))),
        _ => (None, None),
    };
    Ok(SourceFingerprint {
        db_len: meta.len(),
        db_mtime_ns: mtime_ns(&meta),
        wal_len,
        wal_mtime_ns,
    })
}

fn copy_stable(
    source: &Path,
    stage: &Path,
) -> std::result::Result<(PathBuf, SourceFingerprint), String> {
    let mut last_error = String::new();
    for attempt in 1..=COPY_ATTEMPTS {
        fs::create_dir_all(stage)
            .map_err(|e| format!("创建只读暂存目录 {} 失败: {e}", stage.display()))?;
        let before = match source_fingerprint(source) {
            Ok(fp) => fp,
            Err(e) => {
                let _ = fs::remove_dir_all(stage);
                return Err(e.to_string());
            }
        };
        let copy = stage.join("source.db");
        if let Err(e) = fs::copy(source, &copy) {
            last_error = format!("复制源库 {} 失败: {e}", source.display());
            let _ = fs::remove_dir_all(stage);
            if attempt < COPY_ATTEMPTS {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            break;
        }
        let wal = wal_path(source);
        if wal.is_file() {
            if let Err(e) = fs::copy(&wal, stage.join("source.db-wal")) {
                last_error = format!("复制 WAL {} 失败: {e}", wal.display());
                let _ = fs::remove_dir_all(stage);
                if attempt < COPY_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                break;
            }
        }
        let after = match source_fingerprint(source) {
            Ok(fp) => fp,
            Err(e) => {
                last_error = e.to_string();
                let _ = fs::remove_dir_all(stage);
                break;
            }
        };
        if before == after {
            return Ok((copy, before));
        }
        last_error = format!("源库 {} 在复制期间仍在变化", source.display());
        let _ = fs::remove_dir_all(stage);
        if attempt < COPY_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    Err(format!(
        "无法获得稳定的只读快照（{last_error}）；请等当前写入结束后重试"
    ))
}

/// 只复制 WAL，供增量解密使用。主库由调用方比较指纹保证没变，不需要重复
/// 拷贝整份密文库。WAL 在复制期间仍在增长时重试，返回复制对应的稳定指纹。
fn copy_wal_stable(source: &Path, stage: &Path) -> std::result::Result<SourceFingerprint, String> {
    let wal = wal_path(source);
    if !wal.is_file() {
        return Err(format!("WAL 不存在: {}", wal.display()));
    }
    let mut last_error = String::new();
    for attempt in 1..=COPY_ATTEMPTS {
        fs::create_dir_all(stage)
            .map_err(|e| format!("创建增量暂存目录 {} 失败: {e}", stage.display()))?;
        let before = source_fingerprint(source).map_err(|e| e.to_string())?;
        if let Err(e) = fs::copy(&wal, stage.join("source.db-wal")) {
            last_error = format!("复制 WAL {} 失败: {e}", wal.display());
            let _ = fs::remove_dir_all(stage);
            if attempt < COPY_ATTEMPTS {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            break;
        }
        let after = source_fingerprint(source).map_err(|e| e.to_string())?;
        if before == after {
            return Ok(before);
        }
        last_error = format!("WAL {} 在复制期间仍在增长", wal.display());
        let _ = fs::remove_dir_all(stage);
        if attempt < COPY_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    Err(format!("无法获得稳定的 WAL 副本（{last_error}）；稍后重试"))
}

fn read_page1_copy(path: &Path) -> Result<Vec<u8>> {
    let head = read_head(path, DEFAULT_PAGE_SIZE)?;
    if head.len() < DEFAULT_PAGE_SIZE {
        return Err(WxError::Other(format!(
            "源库不足一页（{} < {} 字节），无法校验密钥: {}",
            head.len(),
            DEFAULT_PAGE_SIZE,
            path.display()
        )));
    }
    Ok(head)
}

fn walk_db_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| WxError::Other(format!("读取数据库目录 {} 失败: {e}", dir.display())))?
        .collect::<std::io::Result<_>>()
        .map_err(|e| WxError::Other(format!("枚举数据库目录 {} 失败: {e}", dir.display())))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| WxError::Other(format!("读取 {} 信息失败: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_db_files(&path, out)?;
        } else if meta.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("db"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn default_xwechat_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(home).join("Documents").join("xwechat_files"));
    }
    if let Some(od) = std::env::var_os("OneDrive") {
        roots.push(PathBuf::from(od).join("Documents").join("xwechat_files"));
    }
    roots
}

/// 读取环境变量 `WXLINK_ACCOUNT_DIR`（非空时返回原始路径）。
pub fn env_account_dir_raw() -> Option<PathBuf> {
    let raw = std::env::var_os(ACCOUNT_DIR_ENV)?;
    if raw.to_string_lossy().trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(raw.to_string_lossy().trim().to_string()))
}

/// 将用户提供的账号根目录或 `db_storage` 路径规范化为存在的 `db_storage` 目录。
pub fn normalize_db_storage_path(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let child = path.join("db_storage");
    if child.is_dir() {
        return Some(child);
    }
    if path
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("db_storage"))
    {
        return Some(path.to_path_buf());
    }
    let mut files = Vec::new();
    if walk_db_files(path, &mut files).is_ok() && !files.is_empty() {
        return Some(path.to_path_buf());
    }
    None
}

/// 按统一规则解析默认 `db_storage`：优先环境变量 `WXLINK_ACCOUNT_DIR`（无效则报错不静默切号），
/// 否则按 `(最新 .db/.db-wal 修改时间, .db 总字节数)` 选择最活跃账号。
pub fn resolve_default_db_storage() -> Result<PathBuf> {
    if let Some(raw) = env_account_dir_raw() {
        return normalize_db_storage_path(&raw).ok_or_else(|| {
            WxError::Other(format!(
                "环境变量 {ACCOUNT_DIR_ENV} 指向的目录无效或不包含 db_storage: {}",
                raw.display()
            ))
        });
    }
    let roots = default_xwechat_roots();
    find_default_db_storage(&roots).ok_or_else(|| {
        WxError::Other(format!(
            "没有找到微信账号的 db_storage 目录；请先登录微信，或设置 {ACCOUNT_DIR_ENV} 指定账号目录"
        ))
    })
}

/// 按统一规则解析默认账号根目录（含 `db_storage` 与 `msg` 的目录）。
pub fn find_default_account_root() -> Option<PathBuf> {
    resolve_default_db_storage()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

fn db_file_activity_mtime_ns(db_path: &Path) -> u128 {
    let mut latest = fs::metadata(db_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_mtime = fs::metadata(PathBuf::from(wal_os))
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if wal_mtime > latest {
        latest = wal_mtime;
    }
    latest
}

/// 在给定候选父目录中按 `(最新 .db/.db-wal 写入时间, .db 总字节数)` 挑选最活跃账号 `db_storage`。
fn find_default_db_storage(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, u128, u64)> = None;
    for root in roots {
        let Ok(accounts) = fs::read_dir(root) else {
            continue;
        };
        for account in accounts.flatten() {
            let db_storage = account.path().join("db_storage");
            if !db_storage.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            if walk_db_files(&db_storage, &mut files).is_err() {
                continue;
            }
            let mut total: u64 = 0;
            let mut latest_mtime: u128 = 0;
            for p in &files {
                if let Ok(m) = fs::metadata(p) {
                    total = total.saturating_add(m.len());
                }
                let mt = db_file_activity_mtime_ns(p);
                if mt > latest_mtime {
                    latest_mtime = mt;
                }
            }
            let better = best
                .as_ref()
                .map(|(_, best_mt, best_size)| (latest_mtime, total) > (*best_mt, *best_size))
                .unwrap_or(true);
            if better {
                best = Some((db_storage, latest_mtime, total));
            }
        }
    }
    best.map(|(path, _, _)| path)
}

fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file:");
    if !raw.starts_with('/') {
        uri.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'_' | b'-' | b'.' | b'~') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

fn open_plain(path: &Path) -> Result<Connection> {
    let uri = sqlite_immutable_uri(path);
    let conn = Connection::open_with_flags(
        PathBuf::from(uri),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| WxError::Database(format!("打开只读快照失败: {e}")))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|e| WxError::Database(format!("设置只读模式失败: {e}")))?;
    // 大排序的临时 B 树放内存，避免在系统临时盘反复落盘；失败忽略不影响只读打开。
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    // 连接跨批次复用后提高预处理语句 LRU 容量，减少热路径重复 prepare。
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

struct QueryData {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    /// 每行一个标签字符串（如 "iitbn"），与 payload DumpTable 的 types 契约一致。
    types: Vec<String>,
    truncated: bool,
}

fn cell_display(value: ValueRef<'_>) -> (String, char) {
    match value {
        ValueRef::Null => (String::new(), 'n'),
        ValueRef::Integer(v) => (v.to_string(), 'i'),
        ValueRef::Real(v) => (v.to_string(), 'f'),
        ValueRef::Text(s) => (String::from_utf8_lossy(s).into_owned(), 't'),
        ValueRef::Blob(b) => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut s = String::with_capacity(b.len() * 2);
            for &x in b {
                s.push(HEX[(x >> 4) as usize] as char);
                s.push(HEX[(x & 0x0f) as usize] as char);
            }
            (s, 'b')
        }
    }
}

fn run_query(
    conn: &Connection,
    sql: &str,
    max_rows: usize,
    want_types: bool,
) -> rusqlite::Result<QueryData> {
    let mut stmt = conn.prepare_cached(sql)?;
    let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let mut rows = stmt.query([])?;
    let mut out_rows = Vec::new();
    let mut out_types = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        if out_rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut text_row = Vec::with_capacity(columns.len());
        if want_types {
            let mut tag_row = String::with_capacity(columns.len());
            for i in 0..columns.len() {
                let (text, tag) = cell_display(row.get_ref(i)?);
                tag_row.push(tag);
                text_row.push(text);
            }
            out_types.push(tag_row);
        } else {
            for i in 0..columns.len() {
                // 普通 SQL 不构造 types，也不再为 types clone 一遍 String。
                text_row.push(cell_display(row.get_ref(i)?).0);
            }
        }
        out_rows.push(text_row);
    }
    Ok(QueryData {
        columns,
        rows: out_rows,
        types: out_types,
        truncated,
    })
}

/// 测试用的合成 SQLCipher 4 数据库。把普通 SQLite 明文库逐页加密成与微信相同的
/// `16B IV + 64B HMAC-SHA512` 布局，供只读快照后端端到端验证。
#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use rusqlite::{Connection, FileControl, DEFAULT_NAME};

    use crate::cipher::{derive_sqlcipher4_mac_key, sqlcipher4_page_hmac, SqlCipher4Params};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    pub struct Fixture {
        pub root: PathBuf,
        pub db_storage: PathBuf,
        pub keyring: PathBuf,
        pub key: [u8; 32],
    }

    impl Fixture {
        pub fn new(tag: &str) -> Self {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("wxlink-read-test-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let db_storage = root.join("db_storage");
            fs::create_dir_all(db_storage.join("message")).unwrap();
            fs::create_dir_all(db_storage.join("contact")).unwrap();
            let keyring = root.join("keyring.json");
            Self {
                root,
                db_storage,
                keyring,
                key: std::array::from_fn(|i| (i as u8).wrapping_mul(17).wrapping_add(3)),
            }
        }

        pub fn remember(&self, salt: &[u8; 16], sample: &Path) {
            crate::keyring::remember_many_to(
                &self.keyring,
                &[crate::keyring::KeyToRemember {
                    salt,
                    key: &self.key,
                    sample,
                }],
            )
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    pub fn encrypt_plain_database(
        plain_path: &Path,
        encrypted_path: &Path,
        key: &[u8; 32],
        salt: &[u8; 16],
    ) -> u64 {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;
        let params = SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let plain = fs::read(plain_path).unwrap();
        let pages = plain.len() / params.page_size;
        let mac_key = derive_sqlcipher4_mac_key(key, salt);
        let mut out = vec![0u8; plain.len()];
        for i in 0..pages {
            let pgno = i as u32 + 1;
            let src = &plain[i * params.page_size..(i + 1) * params.page_size];
            let dst = &mut out[i * params.page_size..(i + 1) * params.page_size];
            let iv: [u8; 16] = if pgno == 1 {
                [0x5Au8; 16]
            } else {
                [pgno as u8; 16]
            };
            if pgno == 1 {
                dst[..16].copy_from_slice(salt);
                dst[16..usable].copy_from_slice(&src[16..usable]);
                let ct_len = usable - 16;
                Enc::new(key.into(), (&iv).into())
                    .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                        &mut dst[16..usable],
                        ct_len,
                    )
                    .unwrap();
            } else {
                dst[..usable].copy_from_slice(&src[..usable]);
                Enc::new(key.into(), (&iv).into())
                    .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                        &mut dst[..usable],
                        usable,
                    )
                    .unwrap();
            }
            // 第 1 页的 HMAC 覆盖 salt 之后的密文；其它页覆盖整页可用区密文。
            let tag = if pgno == 1 {
                sqlcipher4_page_hmac(&mac_key, &dst[16..usable], &iv, pgno)
            } else {
                sqlcipher4_page_hmac(&mac_key, &dst[..usable], &iv, pgno)
            };
            dst[usable..usable + 16].copy_from_slice(&iv);
            dst[usable + 16..usable + 80].copy_from_slice(&tag);
        }
        fs::write(encrypted_path, &out).unwrap();
        out.len() as u64
    }

    /// 把普通 SQLite 的明文 WAL 转成 SQLCipher 帧格式：保留 WAL/帧头不变，
    /// 只加密每帧页面并按 SQLCipher 4 放 IV 与 HMAC。用于验证增量回放与整库
    /// 重新解密的结果逐字节一致。
    pub fn encrypt_plain_wal(
        plain_wal: &[u8],
        encrypted_path: &Path,
        key: &[u8; 32],
        salt: &[u8; 16],
    ) {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        type Enc = cbc::Encryptor<aes::Aes256>;
        let params = SqlCipher4Params::default();
        let usable = params.page_size - params.reserve;
        let frame_size = 24 + params.page_size;
        assert!(plain_wal.len() >= 32);
        let frames = (plain_wal.len() - 32) / frame_size;
        let mac_key = derive_sqlcipher4_mac_key(key, salt);
        let mut out = vec![0u8; 32 + frames * frame_size];
        out[..32].copy_from_slice(&plain_wal[..32]);
        for i in 0..frames {
            let off = 32 + i * frame_size;
            out[off..off + 24].copy_from_slice(&plain_wal[off..off + 24]);
            let pgno = u32::from_be_bytes([
                plain_wal[off],
                plain_wal[off + 1],
                plain_wal[off + 2],
                plain_wal[off + 3],
            ]);
            let src = &plain_wal[off + 24..off + 24 + params.page_size];
            let dst = &mut out[off + 24..off + 24 + params.page_size];
            let iv = [(i as u8).wrapping_mul(13).wrapping_add(0x61); 16];
            if pgno == 1 {
                dst[..16].copy_from_slice(salt);
                dst[16..usable].copy_from_slice(&src[16..usable]);
                Enc::new(key.into(), (&iv).into())
                    .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                        &mut dst[16..usable],
                        usable - 16,
                    )
                    .unwrap();
            } else {
                dst[..usable].copy_from_slice(&src[..usable]);
                Enc::new(key.into(), (&iv).into())
                    .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(
                        &mut dst[..usable],
                        usable,
                    )
                    .unwrap();
            }
            let tag = if pgno == 1 {
                sqlcipher4_page_hmac(&mac_key, &dst[16..usable], &iv, pgno)
            } else {
                sqlcipher4_page_hmac(&mac_key, &dst[..usable], &iv, pgno)
            };
            dst[usable..usable + 16].copy_from_slice(&iv);
            dst[usable + 16..usable + 80].copy_from_slice(&tag);
        }
        fs::write(encrypted_path, &out).unwrap();
    }

    /// 创建最小微信消息库：Name2Id + 一张 Msg_ 表，内容按真实格式存 UTF-8。
    pub fn write_message_db(
        plain_path: &Path,
        wxid: &str,
        rows: &[(i64, i64, &str)],
    ) -> Connection {
        let _ = fs::remove_file(plain_path);
        let conn = Connection::open(plain_path).unwrap();
        conn.pragma_update(None, "page_size", 4096).unwrap();
        let mut reserve = 80i32;
        conn.file_control(DEFAULT_NAME, FileControl::ReserveBytes(&mut reserve))
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE Name2Id (user_name TEXT); \
             INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_democontact');",
        )
        .unwrap();
        let table = crate::session::table_of(wxid);
        conn.execute_batch(&format!(
            "CREATE TABLE \"{table}\" (local_id INTEGER PRIMARY KEY, local_type INTEGER, \
             create_time INTEGER, real_sender_id INTEGER, message_content TEXT, source BLOB)"
        ))
        .unwrap();
        for (id, sender, text) in rows {
            conn.execute(
                &format!(
                    "INSERT INTO \"{table}\"(local_id, local_type, create_time, real_sender_id, \
                     message_content) VALUES (?1, 1, ?2, ?3, ?4)"
                ),
                rusqlite::params![id, 1_764_000_000i64 + id, sender, text],
            )
            .unwrap();
        }
        conn
    }

    pub fn write_contact_db(plain_path: &Path, wxid: &str, nickname: &str) {
        let _ = fs::remove_file(plain_path);
        let conn = Connection::open(plain_path).unwrap();
        conn.pragma_update(None, "page_size", 4096).unwrap();
        let mut reserve = 80i32;
        conn.file_control(DEFAULT_NAME, FileControl::ReserveBytes(&mut reserve))
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE contact (id INTEGER PRIMARY KEY, username TEXT, alias TEXT, \
             nick_name TEXT, remark TEXT, local_type TEXT); \
             CREATE TABLE chat_room (id INTEGER PRIMARY KEY, username TEXT, ext_buffer BLOB); \
             CREATE TABLE chatroom_member (room_id INTEGER, member_id INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contact(id, username, alias, nick_name, remark, local_type) \
             VALUES (1, ?1, '', ?2, '', '3')",
            rusqlite::params![wxid, nickname],
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn service_with_backend(
        f: &Fixture,
        root: &Path,
    ) -> (crate::service::Service, Arc<LiveReadBackend>) {
        let backend = Arc::new(LiveReadBackend::for_tests(
            f.db_storage.clone(),
            root.to_path_buf(),
            f.keyring.clone(),
        ));
        let cfg = crate::service::Config {
            payload_dll: PathBuf::from(r"C:\definitely\missing\wxlink_payload.dll"),
            injector: PathBuf::from(r"C:\definitely\missing\inject.exe"),
            profiles_dir: PathBuf::from(r"C:\definitely\missing\profiles"),
            ..Default::default()
        };
        let svc = crate::service::Service::new(cfg).with_read_backend(backend.clone());
        (svc, backend)
    }

    fn service(f: &Fixture, root: &Path) -> crate::service::Service {
        service_with_backend(f, root).0
    }

    fn build_message_fixture(f: &Fixture, rows: &[(i64, i64, &str)]) -> PathBuf {
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x11; 16]);
        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(&msg_plain, "wxid_democontact", rows));
        let msg_enc = f.db_storage.join("message").join("message_0.db");
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, &[0x22; 16]);
        f.remember(&[0x11; 16], &contact_enc);
        f.remember(&[0x22; 16], &msg_enc);
        msg_enc
    }

    #[test]
    fn reads_messages_without_payload_or_injector() {
        let f = Fixture::new("basic");
        let _enc = build_message_fixture(&f, &[(1, 1, "第一条合成消息")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        let rows = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(rows.len(), 1, "只读快照应返回合成消息");
        assert_eq!(rows[0].text, "第一条合成消息");
        assert_eq!(rows[0].sender_name, "wxid_democontact");
        assert!(temp.is_dir(), "已写入临时明文快照");
    }

    #[test]
    fn discovers_sessions_through_dump_and_batch_without_payload() {
        let f = Fixture::new("discover");
        let _enc = build_message_fixture(&f, &[(1, 1, "会话发现用消息")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        let d = crate::discover::discover_sessions(&svc, 10, false).unwrap();
        assert_eq!(d.sessions.len(), 1, "应通过只读快照发现一个会话");
        assert_eq!(d.sessions[0].username, "wxid_democontact");
        assert_eq!(d.sessions[0].total, 1);
    }

    #[test]
    fn with_plain_dbs_pins_multiple_readonly_snapshots_in_input_order() {
        use rusqlite::{FileControl, DEFAULT_NAME};
        let f = Fixture::new("plain-dbs");
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x31; 16]);
        f.remember(&[0x31; 16], &contact_enc);

        let sns_plain = f.root.join("sns-plain.db");
        {
            let c = Connection::open(&sns_plain).unwrap();
            c.pragma_update(None, "page_size", 4096).unwrap();
            let mut reserve = 80i32;
            c.file_control(DEFAULT_NAME, FileControl::ReserveBytes(&mut reserve))
                .unwrap();
            c.execute_batch(
                "CREATE TABLE SnsTimeLine(tid INTEGER PRIMARY KEY DESC, user_name TEXT, content TEXT); \
                 INSERT INTO SnsTimeLine VALUES(-5, 'wxid_democontact', '<x/>');",
            )
            .unwrap();
        }
        fs::create_dir_all(f.db_storage.join("sns")).unwrap();
        let sns_enc = f.db_storage.join("sns").join("sns.db");
        encrypt_plain_database(&sns_plain, &sns_enc, &f.key, &[0x32; 16]);
        f.remember(&[0x32; 16], &sns_enc);

        let (_svc, backend) = service_with_backend(&f, &f.root.join("snapshots"));
        let out = backend
            .with_plain_dbs(
                &[
                    "sns.db".to_string(),
                    "contact.db".to_string(),
                    "sns.db".to_string(),
                ],
                &mut |conns| {
                    assert_eq!(conns.len(), 3, "连接列表必须与请求库一一对应（含重复项）");
                    let tid: i64 = conns[0]
                        .query_row("SELECT tid FROM SnsTimeLine", [], |r| r.get(0))
                        .map_err(|e| WxError::Database(e.to_string()))?;
                    assert_eq!(tid, -5);
                    let nick: String = conns[1]
                        .query_row("SELECT nick_name FROM contact", [], |r| r.get(0))
                        .map_err(|e| WxError::Database(e.to_string()))?;
                    assert_eq!(nick, "示例联系人");
                    let tid2: i64 = conns[2]
                        .query_row("SELECT tid FROM SnsTimeLine", [], |r| r.get(0))
                        .map_err(|e| WxError::Database(e.to_string()))?;
                    assert_eq!(tid2, -5);
                    assert!(
                        conns[0].execute("DELETE FROM SnsTimeLine", []).is_err(),
                        "快照连接必须保持 query_only 只读"
                    );
                    let inflight: usize = {
                        let state = backend.state.lock().unwrap_or_else(|p| p.into_inner());
                        state.in_flight.values().sum()
                    };
                    assert!(inflight >= 2, "回调执行期间所有快照必须处于 pin 状态");
                    Ok(json!("done"))
                },
            )
            .expect("多库快照读取成功");
        assert_eq!(out, json!("done"));
        {
            let state = backend.state.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(
                state.in_flight.values().sum::<usize>(),
                0,
                "返回后 pin 计数必须归零"
            );
        }

        let mut called = false;
        let missing = backend.with_plain_dbs(
            &["contact.db".to_string(), "missing-not-found.db".to_string()],
            &mut |_| {
                called = true;
                Ok(json!(true))
            },
        );
        assert!(missing.is_err(), "任一目标库准备失败应整体返回 Err");
        assert!(!called, "快照未全部就绪前不得执行用户回调");
        let state = backend.state.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            state.in_flight.values().sum::<usize>(),
            0,
            "失败路径也须释放全部 pin"
        );
    }

    #[test]
    fn refresh_rebuilds_snapshot_after_source_changes() {
        let f = Fixture::new("refresh");
        let enc = build_message_fixture(&f, &[(1, 1, "旧消息")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        assert_eq!(svc.read_messages("wxid_democontact", 30).unwrap().len(), 1);

        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "旧消息"), (2, 1, "新消息")],
        ));
        encrypt_plain_database(&msg_plain, &enc, &f.key, &[0x22; 16]);
        let rows = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(rows.len(), 2, "源库变化后必须重建快照");
        assert_eq!(rows[1].text, "新消息");
    }

    #[test]
    fn invalidate_snapshots_clears_plain_files_and_redecrypts() {
        let f = Fixture::new("invalidate");
        let _enc = build_message_fixture(&f, &[(1, 1, "缓存一"), (2, 1, "缓存二")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        let count_dbs = || {
            fs::read_dir(&temp)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "db"))
                        .count()
                })
                .unwrap_or(0)
        };
        let rows = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(count_dbs() > 0, "首次读取后必须生成明文快照文件");

        assert!(svc.invalidate_read_snapshots(), "快照后端支持缓存失效");
        assert_eq!(count_dbs(), 0, "失效后所有明文快照缓存文件应立即清理");

        let again = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(again.len(), 2, "失效后再次读取必须重新解密源库恢复数据");
        assert_eq!(again[0].text, "缓存一");
        assert_eq!(again[1].text, "缓存二");
    }

    #[test]
    fn incremental_wal_refresh_matches_full_decrypt_and_falls_back_on_reset() {
        let f = Fixture::new("wal-incremental");
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x11; 16]);
        f.remember(&[0x11; 16], &contact_enc);

        let wxid = "wxid_democontact";
        let table = crate::session::table_of(wxid);
        let msg_plain = f.root.join("message-wal-plain.db");
        let conn = write_message_db(&msg_plain, wxid, &[(1, 1, "WAL前已有")]);
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        let main_before = fs::read(&msg_plain).unwrap();
        let msg_enc = f.db_storage.join("message").join("message_0.db");
        let crypt_salt = [0x22; 16];
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, &crypt_salt);
        f.remember(&crypt_salt, &msg_enc);
        let enc_wal = wal_path(&msg_enc);

        let insert_sql = format!(
            "INSERT INTO \"{table}\"(local_id, local_type, create_time, real_sender_id, \
             message_content) VALUES (?1, 1, ?2, 1, ?3)"
        );
        conn.execute(
            &insert_sql,
            rusqlite::params![2i64, 1_764_000_002i64, "WAL提交一"],
        )
        .unwrap();
        assert_eq!(
            fs::read(&msg_plain).unwrap(),
            main_before,
            "WAL 未 checkpoint 时主库字节不应变化"
        );
        let wal1_plain = fs::read(wal_path(&msg_plain)).unwrap();
        assert!(wal1_plain.len() > 32, "SQLite 应产生 WAL 帧");
        let wal1_enc_path = f.root.join("wal1-encrypted");
        encrypt_plain_wal(&wal1_plain, &wal1_enc_path, &f.key, &crypt_salt);
        fs::copy(&wal1_enc_path, &enc_wal).unwrap();

        let temp = f.root.join("snapshots");
        let backend = Arc::new(LiveReadBackend::for_tests(
            f.db_storage.clone(),
            temp,
            f.keyring.clone(),
        ));
        let cfg = crate::service::Config {
            payload_dll: PathBuf::from(r"C:\definitely\missing\wxlink_payload.dll"),
            injector: PathBuf::from(r"C:\definitely\missing\inject.exe"),
            profiles_dir: PathBuf::from(r"C:\definitely\missing\profiles"),
            ..Default::default()
        };
        let svc = crate::service::Service::new(cfg).with_read_backend(backend.clone());

        let rows = svc.read_messages(wxid, 30).unwrap();
        assert_eq!(rows.len(), 2);
        let first_path = {
            let state = backend.state.lock().unwrap();
            let cached = state
                .caches
                .get(source_path_key(&msg_enc).as_str())
                .unwrap();
            assert_eq!(cached.last_refresh, "full");
            assert!(cached.wal_state.is_some(), "整库解密后应记录 WAL 前缀状态");
            cached.plain.clone()
        };

        // 同一连接继续提交第二笔：主库仍不变，WAL 在原 salt 前缀后追加帧。
        conn.execute(
            &insert_sql,
            rusqlite::params![3i64, 1_764_000_003i64, "WAL提交二"],
        )
        .unwrap();
        assert_eq!(
            fs::read(&msg_plain).unwrap(),
            main_before,
            "第二笔提交也不应改动主库"
        );
        let wal2_plain = fs::read(wal_path(&msg_plain)).unwrap();
        assert!(wal2_plain.len() > wal1_plain.len());
        encrypt_plain_wal(&wal2_plain, &enc_wal, &f.key, &crypt_salt);

        let rows = svc.read_messages(wxid, 30).unwrap();
        assert_eq!(rows.len(), 3, "应只回放 WAL 新帧后看到第三条消息");
        assert_eq!(rows[2].text, "WAL提交二");
        let second_path = {
            let state = backend.state.lock().unwrap();
            let cached = state
                .caches
                .get(source_path_key(&msg_enc).as_str())
                .unwrap();
            assert_eq!(
                cached.last_refresh, "incremental",
                "主库未变、WAL 追加应走增量路径"
            );
            assert!(cached.wal_state.unwrap().frames > 1);
            cached.plain.clone()
        };
        assert_eq!(
            first_path, second_path,
            "没有查询借用时应原地增量写回，不复制整份快照"
        );

        let fresh = f.root.join("fresh-full-decrypt.db");
        let (_stats, _state) = decrypt_sqlcipher4_database_tracked(
            &msg_enc,
            &fresh,
            &SqlCipher4Key::Raw(f.key),
            &SqlCipher4Params::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            fs::read(&second_path).unwrap(),
            fs::read(&fresh).unwrap(),
            "只回放 WAL 新帧的明文必须与整库重解逐字节一致"
        );
        let second_bytes = fs::read(&second_path).unwrap();

        // 旧快照正被查询借用时，同一份 WAL 增量必须写到新副本，不能改旧文件。
        let held = backend.ensure_one("message_0.db").unwrap();
        assert_eq!(held.path(), second_path.as_path());
        conn.execute(
            &insert_sql,
            rusqlite::params![4i64, 1_764_000_004i64, "WAL提交三"],
        )
        .unwrap();
        let wal3_plain = fs::read(wal_path(&msg_plain)).unwrap();
        assert!(wal3_plain.len() > wal2_plain.len());
        encrypt_plain_wal(&wal3_plain, &enc_wal, &f.key, &crypt_salt);
        let rows = svc.read_messages(wxid, 30).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3].text, "WAL提交三");
        let third_path = {
            let state = backend.state.lock().unwrap();
            let cached = state
                .caches
                .get(source_path_key(&msg_enc).as_str())
                .unwrap();
            assert_eq!(cached.last_refresh, "incremental");
            cached.plain.clone()
        };
        assert_ne!(third_path, second_path, "有读取借用时增量必须发布到新快照");
        assert_eq!(
            fs::read(held.path()).unwrap(),
            second_bytes,
            "仍在借用的旧快照不能被子线程增量改写"
        );
        assert!(second_path.exists());
        drop(held);
        assert!(
            !second_path.exists(),
            "最后一个借用释放后应回收被淘汰的旧快照"
        );

        // WAL 缩短（reset/checkpoint 后重写）不能复用旧明文，应自动整库重建。
        fs::copy(&wal1_enc_path, &enc_wal).unwrap();
        let rows = svc.read_messages(wxid, 30).unwrap();
        assert_eq!(rows.len(), 2, "WAL 回退后应重建并反映较短 WAL 的状态");
        let state = backend.state.lock().unwrap();
        let cached = state
            .caches
            .get(source_path_key(&msg_enc).as_str())
            .unwrap();
        assert_eq!(cached.last_refresh, "full");
        assert!(!third_path.exists(), "重建后旧增量快照应回收");
        drop(state);
        drop(conn);
    }

    #[test]
    #[ignore = "手动性能基准：构造数十 MB 的合成库"]
    fn bench_incremental_refresh_on_large_database() {
        use std::time::Instant;

        let f = Fixture::new("bench-incremental");
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x31; 16]);
        f.remember(&[0x31; 16], &contact_enc);

        let wxid = "wxid_democontact";
        let table = crate::session::table_of(wxid);
        let msg_plain = f.root.join("bench-message-plain.db");
        let conn = write_message_db(&msg_plain, wxid, &[(1, 1, "起始消息")]);
        let filler = "长消息内容".repeat(600);
        conn.execute_batch("BEGIN").unwrap();
        {
            let sql = format!(
                "INSERT INTO \"{table}\"(local_id, local_type, create_time, real_sender_id, \
                 message_content) VALUES (?1, 1, ?2, 1, ?3)"
            );
            let mut stmt = conn.prepare(&sql).unwrap();
            for id in 2i64..=20_002 {
                stmt.execute(rusqlite::params![id, 1_764_000_000i64 + id, &filler])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let main_len = fs::metadata(&msg_plain).unwrap().len();

        let msg_enc = f.db_storage.join("message").join("message_0.db");
        let crypt_salt = [0x41; 16];
        let t0 = Instant::now();
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, &crypt_salt);
        let encrypt_time = t0.elapsed();
        f.remember(&crypt_salt, &msg_enc);

        let backend = Arc::new(LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        ));
        let cfg = crate::service::Config {
            payload_dll: PathBuf::from(r"C:\definitely\missing\wxlink_payload.dll"),
            injector: PathBuf::from(r"C:\definitely\missing\inject.exe"),
            profiles_dir: PathBuf::from(r"C:\definitely\missing\profiles"),
            ..Default::default()
        };
        let svc = crate::service::Service::new(cfg).with_read_backend(backend.clone());

        let t = Instant::now();
        let full_guard = backend.ensure_one("message_0.db").unwrap();
        let full_refresh = t.elapsed();
        drop(full_guard);
        let t = Instant::now();
        let rows = svc.read_messages(wxid, 30).unwrap();
        let full_read = t.elapsed();
        assert!(!rows.is_empty());
        let snapshot_path = {
            let state = backend.state.lock().unwrap();
            state
                .caches
                .get(source_path_key(&msg_enc).as_str())
                .unwrap()
                .plain
                .clone()
        };
        let plain_len = fs::metadata(&snapshot_path).unwrap().len();

        let insert_sql = format!(
            "INSERT INTO \"{table}\"(local_id, local_type, create_time, real_sender_id, \
             message_content) VALUES (?1, 1, ?2, 1, ?3)"
        );
        conn.execute(
            &insert_sql,
            rusqlite::params![20_003i64, 1_764_000_000i64 + 20_003, "增量到达的新消息"],
        )
        .unwrap();
        let wal_plain = fs::read(wal_path(&msg_plain)).unwrap();
        encrypt_plain_wal(&wal_plain, &wal_path(&msg_enc), &f.key, &crypt_salt);

        let t = Instant::now();
        let incremental_guard = backend.ensure_one("message_0.db").unwrap();
        let incremental_refresh = t.elapsed();
        drop(incremental_guard);
        let t = Instant::now();
        let rows = svc.read_messages(wxid, 30).unwrap();
        let incremental_read = t.elapsed();
        assert!(rows.iter().any(|r| r.text == "增量到达的新消息"));
        {
            let state = backend.state.lock().unwrap();
            let cached = state
                .caches
                .get(source_path_key(&msg_enc).as_str())
                .unwrap();
            assert_eq!(cached.last_refresh, "incremental");
            assert_eq!(cached.plain, snapshot_path, "无借用时应原地写回");
        }

        // 最坏情况：刷新时仍有查询借用旧快照，只能写新副本，不能原地改。
        let held = backend.ensure_one("message_0.db").unwrap();
        conn.execute(
            &insert_sql,
            rusqlite::params![20_004i64, 1_764_000_000i64 + 20_004, "借出期间到达"],
        )
        .unwrap();
        let wal_plain2 = fs::read(wal_path(&msg_plain)).unwrap();
        encrypt_plain_wal(&wal_plain2, &wal_path(&msg_enc), &f.key, &crypt_salt);
        let t = Instant::now();
        let next = backend.ensure_one("message_0.db").unwrap();
        let borrowed_refresh = t.elapsed();
        assert_ne!(next.path(), snapshot_path.as_path());
        assert!(snapshot_path.exists(), "借出中的旧快照不能删除");
        drop(next);
        drop(held);
        assert!(!snapshot_path.exists(), "借用释放后旧快照应回收");
        let state = backend.state.lock().unwrap();
        let cached = state
            .caches
            .get(source_path_key(&msg_enc).as_str())
            .unwrap();
        assert_eq!(cached.last_refresh, "incremental");
        drop(state);
        drop(conn);
        eprintln!(
            "BENCH main={} plain={} encrypt_fixture={:?} full_refresh={:?} full_read={:?} \
             incremental_refresh={:?} incremental_read={:?} borrowed_copy_refresh={:?} \
             wal1={} wal2={}",
            main_len,
            plain_len,
            encrypt_time,
            full_refresh,
            full_read,
            incremental_refresh,
            incremental_read,
            borrowed_refresh,
            wal_plain.len(),
            wal_plain2.len()
        );
    }

    #[test]
    fn monitor_delivers_new_message_without_payload() {
        let f = Fixture::new("monitor");
        let enc = build_message_fixture(&f, &[(1, 1, "启动前消息")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        let table = crate::session::table_of("wxid_democontact");
        let mut watcher = crate::watch::Watcher::new(
            vec![("message_0.db".to_string(), table)],
            vec![("message_0.db".to_string(), enc.clone())],
        );
        watcher.prime(&svc).unwrap();
        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "启动前消息"), (2, 1, "监控新消息")],
        ));
        encrypt_plain_database(&msg_plain, &enc, &f.key, &[0x22; 16]);
        let msgs = watcher.scan_once(&svc).unwrap();
        assert!(
            msgs.iter().any(|m| m.text == "监控新消息"),
            "只读监控应交付新消息，实际: {msgs:?}"
        );
    }

    #[test]
    fn snapshot_temp_directory_is_removed_on_drop() {
        let f = Fixture::new("cleanup");
        let _enc = build_message_fixture(&f, &[(1, 1, "临时明文")]);
        let temp = f.root.join("snapshots");
        {
            let svc = service(&f, &temp);
            assert_eq!(svc.read_messages("wxid_democontact", 30).unwrap().len(), 1);
            assert!(temp.is_dir(), "读取时应存在临时快照目录");
        }
        assert!(
            !temp.exists(),
            "最后一个 Service 释放后必须删除明文快照目录"
        );
    }

    #[test]
    fn refresh_keeps_an_in_flight_snapshot_until_the_reader_finishes() {
        let f = Fixture::new("inflight");
        let enc = build_message_fixture(&f, &[(1, 1, "旧快照")]);
        let temp = f.root.join("snapshots");
        let backend =
            LiveReadBackend::for_tests(f.db_storage.clone(), temp.clone(), f.keyring.clone());
        let first = backend.ensure_one("message_0.db").unwrap();
        let first_path = first.path().to_path_buf();

        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "旧快照"), (2, 1, "新快照")],
        ));
        encrypt_plain_database(&msg_plain, &enc, &f.key, &[0x22; 16]);
        let second = backend.ensure_one("message_0.db").unwrap();
        let second_path = second.path().to_path_buf();
        assert_ne!(first_path, second_path, "源变化后应生成新一代快照");
        assert!(
            first_path.is_file(),
            "监视线程仍持有旧快照时，刷新不能删掉正在读的明文库"
        );
        drop(first);
        assert!(!first_path.exists(), "最后一个借用释放后应回收旧快照");
        assert!(second_path.is_file());
        drop(second);
        drop(backend);
        assert!(!temp.exists(), "后台释放时清理整个临时目录");
    }

    #[test]
    fn missing_keys_do_not_fall_back_to_injection() {
        let f = Fixture::new("nokey");
        let _enc = build_message_fixture(&f, &[(1, 1, "没有钥匙")]);
        fs::remove_file(&f.keyring).unwrap();
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);
        let error = svc.read_messages("wxid_democontact", 30).unwrap_err();
        assert!(
            error.to_string().contains("无法为只读快照取得密钥"),
            "{error}"
        );
        assert!(svc.config.payload_dll.starts_with(r"C:\definitely\missing"));
    }

    #[test]
    fn cell_display_blob_hex_is_lowercase_and_compact() {
        let bytes = [0x00u8, 0x0a, 0x10, 0x7f, 0x80, 0xfe, 0xff];
        let (s, tag) = cell_display(ValueRef::Blob(&bytes));
        assert_eq!(tag, 'b');
        assert_eq!(s, "000a107f80feff");
        assert_eq!(cell_display(ValueRef::Blob(&[])), (String::new(), 'b'));
    }

    #[test]
    fn run_query_want_types_and_limit_plus_one_truncation_semantics() {
        let f = Fixture::new("run-query-limits");
        let plain = f.root.join("plain-q.db");
        {
            let w = Connection::open(&plain).unwrap();
            w.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);")
                .unwrap();
            let tx = w.unchecked_transaction().unwrap();
            {
                let mut stmt = tx.prepare("INSERT INTO t VALUES(?1, ?2)").unwrap();
                for i in 1..=600i64 {
                    stmt.execute(rusqlite::params![i, vec![0xabu8, 0x01, i as u8]])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let conn = open_plain(&plain).unwrap();
        let temp_store: i64 = conn
            .query_row("PRAGMA temp_store", [], |r| r.get(0))
            .unwrap();
        assert_eq!(temp_store, 2, "open_plain 应设置 temp_store=MEMORY(2)");

        let q_all = sqlguard::ensure_limit("SELECT id, b FROM t ORDER BY id DESC", READ_LIMIT + 1);
        let d = run_query(&conn, &q_all, READ_LIMIT, false).unwrap();
        assert_eq!(d.rows.len(), 500, "超限查询仍只返回 READ_LIMIT 行");
        assert!(d.truncated, "超过 500 行 truncated 必须为 true");
        assert!(d.types.is_empty(), "want_types=false 不构造 types");
        assert_eq!(d.rows[0][0], "600");
        assert_eq!(d.rows[0][1], "ab0158");

        for (cond, expect_n, expect_trunc) in [
            ("WHERE id <= 500", 500usize, false),
            ("WHERE id <= 499", 499usize, false),
        ] {
            let sql = sqlguard::ensure_limit(
                &format!("SELECT id, b FROM t {cond} ORDER BY id DESC"),
                READ_LIMIT + 1,
            );
            let d = run_query(&conn, &sql, READ_LIMIT, false).unwrap();
            assert_eq!(d.rows.len(), expect_n, "{cond}");
            assert_eq!(d.truncated, expect_trunc, "{cond} truncated");
        }

        let d_t = run_query(&conn, "SELECT id, b FROM t LIMIT 3", 3, true).unwrap();
        assert_eq!(d_t.types.len(), 3);
        assert_eq!(d_t.types[0], "ib");
        assert_eq!(d_t.rows[0], vec!["1".to_string(), "ab0101".to_string()]);

        // 端到端验证 Op::Sql / Op::SqlBatch 的 READ_LIMIT+1 与 truncated 标志一致
        let f2 = Fixture::new("op-sql-limits");
        let texts: Vec<String> = (1..=600).map(|i| format!("行 {i}")).collect();
        let rows_in: Vec<(i64, i64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, s)| ((i + 1) as i64, 1, s.as_str()))
            .collect();
        build_message_fixture(&f2, &rows_in);
        let temp2 = f2.root.join("snapshots");
        let backend = LiveReadBackend::for_tests(f2.db_storage.clone(), temp2, f2.keyring.clone());
        let table = crate::session::table_of("wxid_democontact");
        let v = backend
            .dispatch(&Op::Sql {
                db: "message_0.db".to_string(),
                query: format!("SELECT local_id FROM \"{table}\" ORDER BY local_id DESC"),
            })
            .unwrap();
        assert_eq!(v["results"][0]["rows"].as_array().unwrap().len(), 500);
        assert_eq!(v["results"][0]["truncated"].as_bool(), Some(true));

        let vb = backend
            .dispatch(&Op::SqlBatch {
                queries: vec![
                    (
                        "message_0.db".to_string(),
                        format!(
                            "SELECT local_id FROM \"{table}\" WHERE local_id <= 500 ORDER BY local_id"
                        ),
                    ),
                    (
                        "message_0.db".to_string(),
                        format!("SELECT local_id FROM \"{table}\" WHERE local_id <= 499"),
                    ),
                ],
            })
            .unwrap();
        let batch = vb["batch"].as_array().unwrap();
        assert_eq!(batch[0]["rows"].as_array().unwrap().len(), 500);
        assert_eq!(batch[0]["truncated"].as_bool(), Some(false));
        assert_eq!(batch[1]["rows"].as_array().unwrap().len(), 499);
        assert_eq!(batch[1]["truncated"].as_bool(), Some(false));

        let dump = backend.dump_table("message_0.db", &table, 0, 10).unwrap();
        assert_eq!(dump["rows"].as_array().unwrap().len(), 10);
        assert_eq!(dump["types"].as_array().unwrap().len(), 10);
        assert_eq!(dump["types"][0].as_str(), Some("iiiiitn"));
        assert_eq!(dump["last_rowid"].as_i64(), Some(10));
    }

    fn build_zstd_message_fixture(f: &Fixture, salt: &[u8; 16]) -> PathBuf {
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x11; 16]);
        f.remember(&[0x11; 16], &contact_enc);

        let msg_plain = f.root.join("message-zstd-plain.db");
        let conn = write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "纯文本一"), (2, 1, "占位")],
        );
        let long_text = "压缩后的群聊长消息内容，包含 zstd 压缩与 XML 解析缓存路径。".repeat(12);
        let compressed = zstd::stream::encode_all(long_text.as_bytes(), 3).unwrap();
        let table = crate::session::table_of("wxid_democontact");
        conn.execute(
            &format!("UPDATE \"{table}\" SET message_content = ?1 WHERE local_id = 2"),
            rusqlite::params![rusqlite::types::Value::Blob(compressed)],
        )
        .unwrap();
        drop(conn);
        let msg_enc = f.db_storage.join("message").join("message_0.db");
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, salt);
        f.remember(salt, &msg_enc);
        msg_enc
    }

    #[test]
    fn read_messages_cache_hits_match_uncached_and_update_on_body_change() {
        let f = Fixture::new("msg-parse-cache");
        let salt = [0x22u8; 16];
        let enc = build_zstd_message_fixture(&f, &salt);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);

        let first = svc.read_messages("wxid_democontact", 30).unwrap();
        let second = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(
            format!("{first:?}"),
            format!("{second:?}"),
            "缓存命中与首次解析的所有字段必须逐字节一致"
        );
        assert_eq!(first[0].text, "纯文本一");
        assert!(
            first[1].text.contains("zstd 压缩"),
            "zstd BLOB 应解压成功: {}",
            first[1].text
        );

        // 同 local_id、同 local_type、同 sender、同 salt，只改 message_content -> 必须因 body_hex 不匹配重解析
        let msg_plain = f.root.join("message-zstd-plain.db");
        let conn = write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "改写后的正文"), (2, 1, "另一条")],
        );
        drop(conn);
        encrypt_plain_database(&msg_plain, &enc, &f.key, &salt);
        svc.invalidate_read_snapshots();
        let third = svc.read_messages("wxid_democontact", 30).unwrap();
        assert_eq!(third[0].text, "改写后的正文", "body_hex 变化后不能用旧缓存");
        assert_ne!(third[0].body, first[0].body);
    }

    #[test]
    fn read_messages_skip_display_keeps_other_fields_identical() {
        let f = Fixture::new("skip-display");
        let _enc = build_message_fixture(&f, &[(1, 1, "跳过昵称解析正文"), (2, 1, "第二条消息")]);
        let temp = f.root.join("snapshots");
        let svc = service(&f, &temp);

        let full = svc.read_messages("wxid_democontact", 30).unwrap();
        let skip = svc
            .read_messages_skip_display("wxid_democontact", 30)
            .unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(skip.len(), full.len());
        for (a, b) in full.iter().zip(skip.iter()) {
            assert!(
                b.sender_display.is_empty(),
                "skip_display 时 sender_display 保持初值"
            );
            assert!(
                !a.sender_display.is_empty(),
                "原 read_messages 仍填 sender_display"
            );
            assert_eq!(b.db, a.db);
            assert_eq!(b.local_id, a.local_id);
            assert_eq!(b.sender_id, a.sender_id);
            assert_eq!(b.sender_name, a.sender_name);
            assert_eq!(b.is_self, a.is_self);
            assert_eq!(b.local_type, a.local_type);
            assert_eq!(b.create_time, a.create_time);
            assert_eq!(b.body, a.body);
            assert_eq!(b.group_sender, a.group_sender);
            assert_eq!(b.kind, a.kind);
            assert_eq!(b.text, a.text);
            assert_eq!(b.error, a.error);
            assert_eq!(b.sender_wxid, a.sender_wxid);
            assert_eq!(b.quote_text, a.quote_text);
        }
    }

    fn count_stage_dirs(root: &Path) -> usize {
        fs::read_dir(root)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("stage-"))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn missing_key_shards_skip_stage_copy_and_cooldown_until_keyring_hits() {
        let f = Fixture::new("nokey-cooldown");
        // contact.db 有 key，message_0.db 故意不写 keyring
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x11; 16]);
        f.remember(&[0x11; 16], &contact_enc);

        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "无密钥消息")],
        ));
        let msg_enc = f.db_storage.join("message").join("message_0.db");
        let salt = [0x66u8; 16];
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, &salt);

        let temp = f.root.join("snapshots");
        let backend =
            LiveReadBackend::for_tests(f.db_storage.clone(), temp.clone(), f.keyring.clone());

        // 混合批次：有 key 分片仍成功，缺 key 分片按原规则单独报错（部分成功语义不变）
        let mixed = backend.ensure_dbs(&["contact.db".to_string(), "message_0.db".to_string()]);
        assert!(mixed[0].is_ok(), "有 key 分片应正常解密成功");
        assert!(mixed[1].is_err(), "缺 key 分片仍应报错");
        drop(mixed);

        // 不读内存模式下，缺 key 分片直接跳过 copy_stable，两次调用都不新建 stage 副本
        let after_mixed = backend.stage_copies.load(Ordering::Relaxed);
        for _ in 0..2 {
            let r = backend.ensure_dbs(&["message_0.db".to_string()]);
            assert!(r[0].is_err());
            let msg = r[0].as_ref().err().expect("缺 key 应报错").to_string();
            assert_eq!(
                msg,
                "无法为只读快照取得密钥：密钥缓存未命中，且本次不读取微信内存。请先运行 wxlink key，或在微信打开该库后重试。",
                "错误文案与原流程逐字节一致"
            );
            assert_eq!(count_stage_dirs(&temp), 0, "不得残留 stage 目录");
        }
        assert_eq!(
            backend.stage_copies.load(Ordering::Relaxed),
            after_mixed,
            "两次缺 key 读取均未触发 copy_stable 全库复制"
        );

        // 预置 30s 冷却 + allow_memory_scan=true：命中冷却期直接跳过内存扫描与 copy_stable（不碰真实微信）
        let mut backend_cool =
            LiveReadBackend::for_tests(f.db_storage.clone(), temp.join("cool"), f.keyring.clone());
        backend_cool.allow_memory_scan = true;
        backend_cool
            .state
            .lock()
            .unwrap()
            .key_fail_until
            .insert(salt, std::time::Instant::now() + KEY_FAIL_COOLDOWN);
        for _ in 0..2 {
            let r = backend_cool.ensure_dbs(&["message_0.db".to_string()]);
            assert!(r[0].is_err());
            assert!(r[0]
                .as_ref()
                .err()
                .expect("缺 key 应报错")
                .to_string()
                .contains("无法为只读快照取得密钥"));
            drop(r);
        }
        assert_eq!(backend_cool.stage_copies.load(Ordering::Relaxed), 0);

        // 外部补进 keyring 后：keyring 命中优先级高于冷却，立即清除冷却并正常解密
        f.remember(&salt, &msg_enc);
        let ok = backend_cool.ensure_dbs(&["message_0.db".to_string()]);
        assert!(ok[0].is_ok(), "keyring 有 key 后必须正常返回，不被冷却误挡");
        assert_eq!(backend_cool.stage_copies.load(Ordering::Relaxed), 1);
        assert!(!backend_cool
            .state
            .lock()
            .unwrap()
            .key_fail_until
            .contains_key(&salt));
        drop(ok);
    }
    #[test]
    fn source_index_ttl_skips_rescan_on_hit_and_rescans_on_miss() {
        let f = Fixture::new("source-ttl");
        let target_dir = f.db_storage.join("alpha").join("deep");
        fs::create_dir_all(&target_dir).unwrap();
        let target_db = target_dir.join("shard_target.db");
        fs::write(&target_db, b"target-db-bytes").unwrap();

        let other_dir = f.db_storage.join("beta");
        fs::create_dir_all(&other_dir).unwrap();
        let other_db = other_dir.join("unrelated.db");
        fs::write(&other_db, b"other-db-bytes").unwrap();

        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );
        let scan_count = || backend.source_scans.load(Ordering::Relaxed);

        let first = backend.sources().unwrap();
        assert_eq!(scan_count(), 1, "首次源枚举应全量扫描一次");
        assert_eq!(first.len(), 2);

        // 保留已缓存目标文件本身不动，只删除无关目录项并新建另一目录的库。
        fs::remove_file(&other_db).unwrap();
        fs::remove_dir_all(&other_dir).unwrap();
        let new_dir = f.db_storage.join("gamma");
        fs::create_dir_all(&new_dir).unwrap();
        let new_db = new_dir.join("new_shard.db");
        fs::write(&new_db, b"new-shard-bytes").unwrap();

        let second = backend.sources().unwrap();
        assert_eq!(scan_count(), 1, "TTL 内第二次源枚举不得触发重新扫描");
        let first_names: Vec<&str> = first.iter().map(|s| s.basename.as_str()).collect();
        let second_names: Vec<&str> = second.iter().map(|s| s.basename.as_str()).collect();
        assert_eq!(second_names, first_names, "TTL 内应返回缓存的源列表");
        assert!(target_db.is_file(), "目标源文件本身未被改动");
        assert!(
            !second_names.contains(&"new_shard.db"),
            "缓存未刷新前不含新文件"
        );

        // TTL 内目标命中走内存索引，不触发扫描。
        {
            let state = backend.state.lock().unwrap();
            let resolved = backend.lookup_source(&state, "shard_target.db");
            assert_eq!(resolved.as_deref(), Some(target_db.as_path()));
        }
        assert_eq!(scan_count(), 1);

        // 缓存未命中时保留现场补扫一次回退：刚新建的分片库仍能立即发现。
        let missed_targets = vec!["new_shard.db".to_string()];
        let rescanned = backend
            .ensure_source_index_unlocked(&missed_targets)
            .unwrap();
        assert!(rescanned, "TTL 内缓存未命中应触发一次现场重扫");
        assert_eq!(scan_count(), 2);
        {
            let state = backend.state.lock().unwrap();
            assert_eq!(
                backend.lookup_source(&state, "new_shard.db").as_deref(),
                Some(new_db.as_path())
            );
        }
        let again = backend
            .ensure_source_index_unlocked(&missed_targets)
            .unwrap();
        assert!(!again, "补扫后目标已在索引中，不应重复重扫");
        assert_eq!(scan_count(), 2);

        // TTL 到期后下一次源枚举兜底重扫，反映磁盘最新文件列表。
        {
            let mut state = backend.state.lock().unwrap();
            state.source_indexed_at =
                Some(std::time::Instant::now() - SOURCE_INDEX_TTL - Duration::from_secs(1));
        }
        let third = backend.sources().unwrap();
        assert_eq!(scan_count(), 3, "TTL 到期后应重新扫描一次");
        let third_names: Vec<&str> = third.iter().map(|s| s.basename.as_str()).collect();
        assert!(third_names.contains(&"shard_target.db"));
        assert!(third_names.contains(&"new_shard.db"));
        assert!(
            !third_names.contains(&"unrelated.db"),
            "重扫后已删除的库不再出现"
        );
        assert!(target_db.is_file());
    }

    #[test]
    fn default_storage_root_is_pinned_per_instance_once_resolved() {
        let f = Fixture::new("pinned-account-root");
        let xwechat_root = f.root.join("xwechat_files");
        let account_a = xwechat_root.join("wxid_account_a");
        let storage_a = account_a.join("db_storage");
        fs::create_dir_all(storage_a.join("message")).unwrap();
        fs::write(
            storage_a.join("message").join("message_0.db"),
            vec![1u8; 4096],
        )
        .unwrap();

        let temp_root = f.root.clone();
        let make_backend = |tag: &str, roots: Vec<PathBuf>| {
            let mut b = LiveReadBackend::from_default_account();
            b.fixed_root = Some(temp_root.join(format!("snap-{tag}")));
            b.allow_memory_scan = false;
            b.legacy_key_cache = temp_root.join(format!("absent-key-{tag}.json"));
            b.storage_roots_override = Some(roots);
            b
        };

        let backend_a = make_backend("a", vec![xwechat_root.clone()]);
        assert_eq!(backend_a.account_root(), Some(account_a.clone()));
        assert_eq!(backend_a.source_dir().unwrap(), storage_a);
        let a_sources = backend_a.sources().unwrap();
        assert_eq!(a_sources.len(), 1);
        assert!(
            a_sources[0].path.starts_with(&storage_a),
            "源库路径必须与 account_root 同账号"
        );

        // 再建一个体积更大的账号 B：旧实例仍稳定返回 A，新实例按原体积规则选中 B。
        let account_b = xwechat_root.join("wxid_account_b");
        let storage_b = account_b.join("db_storage");
        fs::create_dir_all(storage_b.join("message")).unwrap();
        fs::write(
            storage_b.join("message").join("message_0.db"),
            vec![2u8; 65_536],
        )
        .unwrap();

        assert_eq!(
            backend_a.account_root(),
            Some(account_a.clone()),
            "实例内 account_root 不得中途跳账号"
        );
        assert_eq!(
            backend_a.source_dir().unwrap(),
            storage_a,
            "实例内 source_dir 不得中途跳账号"
        );
        assert!(backend_a.sources().unwrap()[0].path.starts_with(&storage_a));

        let backend_b = make_backend("b", vec![xwechat_root.clone()]);
        assert_eq!(
            backend_b.account_root(),
            Some(account_b.clone()),
            "新实例按当前最大体积发现 B"
        );
        assert_eq!(backend_b.source_dir().unwrap(), storage_b);
        assert_eq!(
            find_default_db_storage(std::slice::from_ref(&xwechat_root)),
            Some(storage_b.clone())
        );

        // 首次解析失败（None）不写入 OnceLock：后续目录出现后同一实例可重试成功并固定。
        let empty_parent = f.root.join("xwechat_empty");
        fs::create_dir_all(&empty_parent).unwrap();
        let backend_late = make_backend("late", vec![empty_parent.clone()]);
        assert_eq!(backend_late.account_root(), None);
        assert!(backend_late.source_dir().is_err());
        assert!(
            backend_late.resolved_db_storage.get().is_none(),
            "None 不得写入 OnceLock"
        );

        let account_late = empty_parent.join("wxid_late");
        let storage_late = account_late.join("db_storage");
        fs::create_dir_all(storage_late.join("message")).unwrap();
        fs::write(storage_late.join("message").join("m.db"), vec![3u8; 1024]).unwrap();

        assert_eq!(backend_late.source_dir().unwrap(), storage_late);
        assert_eq!(backend_late.account_root(), Some(account_late));
        drop(backend_a);
        drop(backend_b);
        drop(backend_late);
    }

    #[test]
    fn find_default_db_storage_prefers_recent_activity_and_normalizes_paths() {
        let f = Fixture::new("default-storage-activity");
        let xwechat_root = f.root.join("xwechat_files");

        // 老账号体积更大但写入时间更早；新小号体积更小但刚刚写了 WAL。
        let old_account = xwechat_root.join("wxid_old_big");
        let old_storage = old_account.join("db_storage");
        fs::create_dir_all(old_storage.join("message")).unwrap();
        let old_db = old_storage.join("message").join("message_0.db");
        fs::write(&old_db, vec![1u8; 65_536]).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(30));

        let active_account = xwechat_root.join("wxid_active_small");
        let active_storage = active_account.join("db_storage");
        fs::create_dir_all(active_storage.join("message")).unwrap();
        let active_db = active_storage.join("message").join("message_0.db");
        fs::write(&active_db, vec![2u8; 4_096]).unwrap();
        let active_wal = active_storage.join("message").join("message_0.db-wal");
        fs::write(&active_wal, vec![3u8; 512]).unwrap();

        assert_eq!(
            find_default_db_storage(std::slice::from_ref(&xwechat_root)),
            Some(active_storage.clone()),
            "应优先选最近有 .db/.db-wal 写入的活跃账号，而不是体积更大的陈旧老号"
        );

        assert_eq!(
            normalize_db_storage_path(&active_account),
            Some(active_storage.clone())
        );
        assert_eq!(
            normalize_db_storage_path(&active_storage),
            Some(active_storage.clone())
        );
        let empty = f.root.join("empty_dir");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(normalize_db_storage_path(&empty), None);
        assert_eq!(
            normalize_db_storage_path(&f.root.join("non_existent_account")),
            None
        );
    }

    #[test]
    fn same_basename_in_subdirs_have_isolated_source_and_snapshot_caches() {
        let f = Fixture::new("same-basename-cache");
        let dir_a = f.db_storage.join("acct_a").join("message");
        let dir_b = f.db_storage.join("acct_b").join("message");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let table = crate::session::table_of("wxid_democontact");
        let wxid = "wxid_democontact";

        let plain_a = f.root.join("a-plain.db");
        drop(write_message_db(
            &plain_a,
            wxid,
            &[(1, 1, "来自A目录的消息")],
        ));
        let enc_a = dir_a.join("message_0.db");
        encrypt_plain_database(&plain_a, &enc_a, &f.key, &[0x51; 16]);
        f.remember(&[0x51; 16], &enc_a);

        let plain_b = f.root.join("b-plain.db");
        drop(write_message_db(
            &plain_b,
            wxid,
            &[(1, 1, "来自B目录的消息")],
        ));
        let enc_b = dir_b.join("message_0.db");
        encrypt_plain_database(&plain_b, &enc_b, &f.key, &[0x52; 16]);
        f.remember(&[0x52; 16], &enc_b);

        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );

        // 显式按完整路径请求同名库：各自解密各自源文件，不读错目录的明文或密钥。
        let req_b = source_path_key(&enc_b);
        let snap_b = backend.ensure_one(&req_b).unwrap();
        let rows_b = {
            let conn = open_plain(snap_b.path()).unwrap();
            run_query(
                &conn,
                &format!("SELECT message_content FROM \"{table}\""),
                10,
                false,
            )
            .unwrap()
            .rows
        };
        drop(snap_b);
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0][0], "来自B目录的消息");

        let req_a = source_path_key(&enc_a);
        let snap_a = backend.ensure_one(&req_a).unwrap();
        let rows_a = {
            let conn = open_plain(snap_a.path()).unwrap();
            run_query(
                &conn,
                &format!("SELECT message_content FROM \"{table}\""),
                10,
                false,
            )
            .unwrap()
            .rows
        };
        drop(snap_a);
        assert_eq!(rows_a.len(), 1);
        assert_eq!(rows_a[0][0], "来自A目录的消息");

        let state = backend.state.lock().unwrap();
        assert_eq!(
            state.caches.len(),
            2,
            "两个同名源库必须各占一个独立缓存槽位"
        );
        let key_a = source_path_key(&enc_a);
        let key_b = source_path_key(&enc_b);
        let cached_a = state.caches.get(key_a.as_str()).unwrap();
        let cached_b = state.caches.get(key_b.as_str()).unwrap();
        assert_ne!(cached_a.plain, cached_b.plain, "两份明文快照路径不得相同");
        assert_eq!(state.source_paths.get(key_a.as_str()), Some(&enc_a));
        assert_eq!(state.source_paths.get(key_b.as_str()), Some(&enc_b));
        assert_eq!(
            backend.lookup_source(&state, "message_0.db").as_deref(),
            Some(enc_a.as_path()),
            "仅给 basename 时仍保持原 walk 顺序首个命中的优先级"
        );
    }

    #[test]
    fn ensure_dbs_hot_queries_skip_keyring_disk_and_cold_loads_once() {
        let f = Fixture::new("lazy-keyring");
        let _enc = build_message_fixture(&f, &[(1, 1, "热路径消息一"), (2, 1, "热路径消息二")]);
        let temp = f.root.join("snapshots");
        let (svc, backend) = service_with_backend(&f, &temp);
        assert!(!backend.allow_memory_scan, "测试后端绝不扫描真实微信内存");

        // 预热：让 contact.db 与 message_0.db 都完成首次 keyring 查找、解密与快照 pin 缓存。
        assert_eq!(svc.read_messages("wxid_democontact", 30).unwrap().len(), 2);
        let contact_warm = svc
            .sql("contact.db", "SELECT username FROM contact")
            .unwrap();
        assert_eq!(contact_warm.len(), 1);
        assert!(contact_warm[0].error.is_none());

        backend.keyring_file_loads.store(0, Ordering::Relaxed);
        let table = crate::session::table_of("wxid_democontact");
        for _ in 0..20 {
            let one = svc
                .sql(
                    "message_0.db",
                    &format!("SELECT local_id FROM \"{table}\" ORDER BY local_id"),
                )
                .unwrap();
            assert_eq!(one.len(), 1);
            assert!(one[0].error.is_none());
            assert_eq!(one[0].rows.len(), 2);

            let batch = svc
                .sql_batch(vec![
                    (
                        "message_0.db".to_string(),
                        format!("SELECT local_id FROM \"{table}\" WHERE local_id <= 1"),
                    ),
                    (
                        "contact.db".to_string(),
                        "SELECT username FROM contact".to_string(),
                    ),
                ])
                .unwrap();
            assert_eq!(batch.len(), 2);
            assert!(batch.iter().all(|r| r.error.is_none()));
        }
        assert_eq!(
            backend.keyring_file_loads.load(Ordering::Relaxed),
            0,
            "预热后连续 20 次热查询 / sql_batch 命中缓存不得重读 keyring 文件"
        );

        // 新增不同 salt 的冷加密分片：首次冷查询只从 keyring 文件批量读一次并命中新 salt。
        let msg1_plain = f.root.join("message1-plain.db");
        drop(write_message_db(
            &msg1_plain,
            "wxid_democontact",
            &[(1, 1, "冷分片一"), (2, 1, "冷分片二")],
        ));
        let msg1_enc = f.db_storage.join("message").join("message_1.db");
        let cold_salt = [0x77u8; 16];
        encrypt_plain_database(&msg1_plain, &msg1_enc, &f.key, &cold_salt);
        f.remember(&cold_salt, &msg1_enc);

        let cold = svc
            .sql(
                "message_1.db",
                &format!("SELECT local_id, message_content FROM \"{table}\" ORDER BY local_id"),
            )
            .unwrap();
        assert_eq!(cold.len(), 1);
        assert!(cold[0].error.is_none(), "冷分片应通过 keyring 密钥解密成功");
        assert_eq!(cold[0].rows.len(), 2);
        assert_eq!(cold[0].rows[1][1], "冷分片二");
        let cold_loads = backend.keyring_file_loads.load(Ordering::Relaxed);
        assert!(
            cold_loads <= 1,
            "冷分片查询 keyring 读盘增量必须 <= 1，实际 {cold_loads}"
        );
        assert_eq!(
            cold_loads, 1,
            "新 salt 不在内存缓存时必须真正读一次 keyring"
        );

        // 冷分片再次查询转为热命中，计数不再增长；外部更新 keyring 在下一次新冷库查询仍会被感知。
        let hot_after_cold = svc
            .sql("message_1.db", &format!("SELECT local_id FROM \"{table}\""))
            .unwrap();
        assert!(hot_after_cold[0].error.is_none());
        assert_eq!(
            backend.keyring_file_loads.load(Ordering::Relaxed),
            cold_loads,
            "转热后不得再次读 keyring 文件"
        );
    }

    type LegacyQueryRefTuple = (
        Vec<String>,
        Vec<Vec<String>>,
        Vec<Vec<(String, char)>>,
        bool,
    );

    fn ref_run_query_legacy(
        conn: &Connection,
        sql: &str,
        max_rows: usize,
        want_types: bool,
    ) -> rusqlite::Result<LegacyQueryRefTuple> {
        let mut stmt = conn.prepare_cached(sql)?;
        let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = stmt.query([])?;
        let mut out_rows = Vec::new();
        let mut out_types = Vec::new();
        let mut truncated = false;
        while let Some(row) = rows.next()? {
            if out_rows.len() >= max_rows {
                truncated = true;
                break;
            }
            let mut text_row = Vec::with_capacity(columns.len());
            if want_types {
                let mut type_row = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    let (text, tag) = cell_display(row.get_ref(i)?);
                    type_row.push((text.clone(), tag));
                    text_row.push(text);
                }
                out_types.push(type_row);
            } else {
                for i in 0..columns.len() {
                    text_row.push(cell_display(row.get_ref(i)?).0);
                }
            }
            out_rows.push(text_row);
        }
        Ok((columns, out_rows, out_types, truncated))
    }

    #[test]
    fn dump_table_types_roundtrip_restores_sqlite_value_types() {
        use rusqlite::types::Value as SqlValue;

        let f = Fixture::new("dump-types-roundtrip");
        let plain = f.root.join("mixed-plain.db");
        {
            let conn = Connection::open(&plain).unwrap();
            conn.pragma_update(None, "page_size", 4096).unwrap();
            let mut reserve = 80i32;
            conn.file_control(
                rusqlite::DEFAULT_NAME,
                rusqlite::FileControl::ReserveBytes(&mut reserve),
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE mixed_types (id INTEGER PRIMARY KEY, n REAL, t TEXT, b BLOB, z TEXT);",
            )
            .unwrap();
            let sql = "INSERT INTO mixed_types (id, n, t, b, z) VALUES (?1, ?2, ?3, ?4, ?5)";
            conn.execute(
                sql,
                rusqlite::params![
                    1i64,
                    1.25f64,
                    "文本一",
                    SqlValue::Blob(vec![0x00, 0xff, 0xfe, 0x80]),
                    SqlValue::Null,
                ],
            )
            .unwrap();
            conn.execute(
                sql,
                rusqlite::params![
                    2i64,
                    SqlValue::Null,
                    "文本二",
                    SqlValue::Blob(vec![0x00, 0x41, 0x00, 0x7f]),
                    SqlValue::Null,
                ],
            )
            .unwrap();
            conn.execute(
                sql,
                rusqlite::params![
                    3i64,
                    -2.5f64,
                    "文本三",
                    SqlValue::Blob(Vec::<u8>::new()),
                    SqlValue::Null,
                ],
            )
            .unwrap();
        }
        let enc = f.db_storage.join("message").join("mixed_types.db");
        encrypt_plain_database(&plain, &enc, &f.key, &[0x44; 16]);
        f.remember(&[0x44; 16], &enc);

        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );
        let v = backend
            .dispatch(&Op::DumpTable {
                db: "mixed_types.db".to_string(),
                table: "mixed_types".to_string(),
                after_rowid: 0,
                limit: 100,
            })
            .unwrap();
        assert_eq!(v["count"].as_u64(), Some(3));
        assert_eq!(v["last_rowid"].as_i64(), Some(3));
        let cols: Vec<&str> = v["columns"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.as_str())
            .collect();
        assert_eq!(cols, vec!["__rowid", "id", "n", "t", "b", "z"]);

        let types_arr = v["types"].as_array().unwrap();
        assert_eq!(types_arr.len(), 3);
        for t in types_arr {
            let s = t.as_str().expect("types 每行必须是标签字符串");
            assert_eq!(s.len(), cols.len(), "标签字符数与列数一致");
        }
        assert_eq!(types_arr[0].as_str(), Some("iiftbn"));
        assert_eq!(types_arr[1].as_str(), Some("iintbn"));
        assert_eq!(types_arr[2].as_str(), Some("iiftbn"));

        // 与 export.rs 完全一致的方式取 types[r].as_str() 的第 c 字节标签调 dump_cell_to_rusqlite。
        let mut restored: Vec<Vec<SqlValue>> = Vec::new();
        for r in 0..3 {
            let row_cells = v["rows"][r].as_array().unwrap();
            let tag_chars = types_arr[r].as_str().map(|s| s.as_bytes());
            let mut out_row = Vec::with_capacity(cols.len());
            for (c, cell) in row_cells.iter().enumerate().take(cols.len()) {
                let tag = tag_chars.and_then(|b| b.get(c)).map(|ch| *ch as char);
                out_row.push(crate::service::dump_cell_to_rusqlite(cell, tag));
            }
            restored.push(out_row);
        }
        let expected = vec![
            vec![
                SqlValue::Integer(1),
                SqlValue::Integer(1),
                SqlValue::Real(1.25),
                SqlValue::Text("文本一".to_string()),
                SqlValue::Blob(vec![0x00, 0xff, 0xfe, 0x80]),
                SqlValue::Null,
            ],
            vec![
                SqlValue::Integer(2),
                SqlValue::Integer(2),
                SqlValue::Null,
                SqlValue::Text("文本二".to_string()),
                SqlValue::Blob(vec![0x00, 0x41, 0x00, 0x7f]),
                SqlValue::Null,
            ],
            vec![
                SqlValue::Integer(3),
                SqlValue::Integer(3),
                SqlValue::Real(-2.5),
                SqlValue::Text("文本三".to_string()),
                SqlValue::Blob(Vec::<u8>::new()),
                SqlValue::Null,
            ],
        ];
        assert_eq!(restored, expected, "BLOB/INTEGER/REAL/NULL 必须无损还原");
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_run_query_tag_string_vs_legacy_double_write() {
        use std::time::Instant;

        let f = Fixture::new("bench-run-query-types");
        let plain = f.root.join("wide-plain.db");
        {
            let conn = Connection::open(&plain).unwrap();
            conn.execute_batch(
                "CREATE TABLE wide (id INTEGER PRIMARY KEY, a TEXT, b REAL, c BLOB, \
                 d TEXT, e INTEGER, f TEXT, g TEXT);",
            )
            .unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            {
                let mut stmt = tx
                    .prepare("INSERT INTO wide VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")
                    .unwrap();
                for i in 1..=8_035i64 {
                    let text = format!("文本内容-{i}-abcdefghij");
                    let blob = vec![0x00u8, (i % 251) as u8, 0xff];
                    stmt.execute(rusqlite::params![
                        i,
                        text,
                        (i as f64) * 0.25,
                        blob,
                        format!("备注-{i}"),
                        i * 3,
                        "固定后缀文本",
                        format!("end-{i}"),
                    ])
                    .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let conn = open_plain(&plain).unwrap();
        let sql = "SELECT * FROM wide ORDER BY id";

        // 预热并校验新旧输出逐格一致。
        let (old_cols, old_rows, old_types, old_trunc) =
            ref_run_query_legacy(&conn, sql, 8_035, true).unwrap();
        let warm_new = run_query(&conn, sql, 8_035, true).unwrap();
        assert_eq!(warm_new.columns, old_cols);
        assert_eq!(warm_new.rows, old_rows);
        assert_eq!(warm_new.truncated, old_trunc);
        assert_eq!(warm_new.rows.len(), 8_035);
        assert!(!warm_new.truncated);
        assert_eq!(warm_new.types.len(), old_types.len());
        for (r, (nt, ot)) in warm_new.types.iter().zip(old_types.iter()).enumerate() {
            assert_eq!(nt.len(), old_cols.len());
            for (c, (otext, otag)) in ot.iter().enumerate() {
                assert_eq!(nt.as_bytes()[c], *otag as u8, "行 {r} 列 {c} 标签一致");
                assert_eq!(
                    otext.as_str(),
                    warm_new.rows[r][c].as_str(),
                    "旧 types 重复文本与 rows 一致"
                );
            }
        }

        let old_types_json_bytes = serde_json::to_vec(&old_types).unwrap().len();
        let new_types_json_bytes = serde_json::to_vec(&warm_new.types).unwrap().len();
        let old_total_json_bytes = serde_json::to_vec(&json!({
            "columns": old_cols,
            "rows": old_rows,
            "types": old_types,
        }))
        .unwrap()
        .len();
        let new_total_json_bytes = serde_json::to_vec(&json!({
            "columns": warm_new.columns,
            "rows": warm_new.rows,
            "types": warm_new.types,
        }))
        .unwrap()
        .len();
        assert!(new_total_json_bytes < old_total_json_bytes);
        assert!(new_types_json_bytes < old_types_json_bytes);

        let mut old_samples = Vec::new();
        let mut new_samples = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            let o = ref_run_query_legacy(&conn, sql, 8_035, true).unwrap();
            old_samples.push(t0.elapsed());
            std::hint::black_box(&o);

            let t1 = Instant::now();
            let n = run_query(&conn, sql, 8_035, true).unwrap();
            new_samples.push(t1.elapsed());
            std::hint::black_box(&n);
        }
        old_samples.sort();
        new_samples.sort();
        let old_med = old_samples[1];
        let new_med = new_samples[1];
        let speedup = old_med.as_secs_f64() / new_med.as_secs_f64().max(1e-9);
        println!(
            "P0-2 run_query 8035行x8列: legacy_double_write={old_med:?} new_tag_row={new_med:?} \
             speedup={speedup:.2}x types_json_bytes {old_types_json_bytes}->{new_types_json_bytes} \
             total_json_bytes {old_total_json_bytes}->{new_total_json_bytes}"
        );
    }

    fn ref_parse_sql_results(v: &Value) -> Result<Vec<DbResult>> {
        // 与 service.rs parse_sql_results 逐行等价的参考解析器（service.rs 内私有函数不可直接调）。
        let arr = v
            .get("results")
            .or_else(|| v.get("batch"))
            .and_then(|x| x.as_array())
            .ok_or_else(|| WxError::Database("payload 返回缺少 results 字段".into()))?;

        let mut out = Vec::new();
        for item in arr {
            let db = item
                .get("db")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(e) = item.get("error").and_then(|x| x.as_str()) {
                out.push(DbResult {
                    db,
                    columns: Vec::new(),
                    rows: Vec::new(),
                    error: Some(e.to_string()),
                });
                continue;
            }
            let columns = item
                .get("columns")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let rows = item
                .get("rows")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|r| {
                            r.as_array().map(|cells| {
                                cells
                                    .iter()
                                    .map(|c| c.as_str().unwrap_or("").to_string())
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(DbResult {
                db,
                columns,
                rows,
                error: None,
            });
        }
        Ok(out)
    }

    fn db_result_tuple(r: DbResult) -> (String, Vec<String>, Vec<Vec<String>>, Option<String>) {
        (r.db, r.columns, r.rows, r.error)
    }

    #[test]
    fn sql_batch_db_results_matches_legacy_json_parse_and_wire_keys() {
        use std::time::Instant;

        let f = Fixture::new("native-sql-batch");
        let texts: Vec<String> = (1..=40).map(|i| format!("消息文本-{i}")).collect();
        let rows_in: Vec<(i64, i64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, s)| ((i + 1) as i64, 1, s.as_str()))
            .collect();
        build_message_fixture(&f, &rows_in);
        let temp = f.root.join("snapshots");
        let backend = LiveReadBackend::for_tests(f.db_storage.clone(), temp, f.keyring.clone());
        let table = crate::session::table_of("wxid_democontact");

        let scenarios: Vec<Vec<(String, String)>> = vec![
            vec![
                (
                    "message_0.db".to_string(),
                    format!("SELECT local_id, message_content FROM \"{table}\" ORDER BY local_id"),
                ),
                (
                    "contact.db".to_string(),
                    "SELECT username, nick_name FROM contact".to_string(),
                ),
                (
                    "message_0.db".to_string(),
                    format!("SELECT count(*) AS c FROM \"{table}\""),
                ),
            ],
            vec![
                (
                    "message_0.db".to_string(),
                    "SELECT * FROM definitely_missing_table_xyz".to_string(),
                ),
                ("missing_shard_99.db".to_string(), "SELECT 1".to_string()),
                (
                    "contact.db".to_string(),
                    "SELECT count(*) FROM contact".to_string(),
                ),
                (
                    "message_0.db".to_string(),
                    format!("SELECT local_id FROM \"{table}\" WHERE local_id = 3"),
                ),
                ("missing_shard_99.db".to_string(), "SELECT 2".to_string()),
            ],
            Vec::new(),
        ];

        for queries in &scenarios {
            let native = backend
                .sql_batch_db_results(queries)
                .expect("LiveReadBackend 覆写 sql_batch_db_results 必须返回 Some")
                .expect("只读快照批查询整体应返回 Ok");
            let json_v = backend
                .dispatch(&Op::SqlBatch {
                    queries: queries.clone(),
                })
                .unwrap();

            let batch_arr = json_v["batch"].as_array().unwrap();
            assert_eq!(batch_arr.len(), queries.len());
            assert_eq!(native.len(), queries.len());
            for item in batch_arr {
                let obj = item.as_object().unwrap();
                if obj.contains_key("error") {
                    assert_eq!(
                        obj.len(),
                        2,
                        "错误分支 wire JSON 只能有 db/error 两个键，实际: {item}"
                    );
                    assert!(obj.get("db").and_then(|d| d.as_str()).is_some());
                } else {
                    assert_eq!(
                        obj.len(),
                        4,
                        "成功分支 wire JSON 只能有 db/columns/rows/truncated 四个键，实际: {item}"
                    );
                    for k in ["db", "columns", "rows", "truncated"] {
                        assert!(obj.contains_key(k), "成功项缺少键 {k}");
                    }
                }
            }

            let native_tuples: Vec<_> = native.into_iter().map(db_result_tuple).collect();
            let ref_tuples: Vec<_> = ref_parse_sql_results(&json_v)
                .unwrap()
                .into_iter()
                .map(db_result_tuple)
                .collect();
            assert_eq!(
                native_tuples, ref_tuples,
                "原生 DbResult 与旧 JSON 解析结果必须全等"
            );
        }

        // 场景 2 里确认确实覆盖到了两类 error（缺表 no such table 与缺库文件），不是假阳性全 Ok。
        let mixed_native = backend
            .sql_batch_db_results(&scenarios[1])
            .unwrap()
            .unwrap();
        assert!(mixed_native[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("no such table")));
        assert!(mixed_native[1].error.is_some());
        assert!(mixed_native[2].error.is_none());
        assert!(mixed_native[3].error.is_none());
        assert!(
            mixed_native[0].columns.is_empty(),
            "error 项 columns 按 parse_sql_results 规则为空 Vec"
        );
        assert!(mixed_native[0].rows.is_empty());

        // sqlguard 失败：整体 Err，且与旧 dispatch 错误文本一致。
        for bad_sql in [
            "DELETE FROM contact",
            "SELECT * FROM SessionTable",
            "SELECT 1; SELECT 2",
        ] {
            let bad = vec![("message_0.db".to_string(), bad_sql.to_string())];
            let n_err = backend
                .sql_batch_db_results(&bad)
                .expect("返回 Some")
                .expect_err("sqlguard 拒绝必须整体 Err");
            let d_err = backend
                .dispatch(&Op::SqlBatch { queries: bad })
                .expect_err("dispatch 同样整体 Err");
            assert_eq!(n_err.to_string(), d_err.to_string());
        }

        // 预热 + 新旧交替 3 轮取中位数，打印去 JSON DOM 的新旧耗时。
        let bench_q = scenarios[0].clone();
        for _ in 0..3 {
            let v = backend
                .dispatch(&Op::SqlBatch {
                    queries: bench_q.clone(),
                })
                .unwrap();
            std::hint::black_box(ref_parse_sql_results(&v).unwrap());
            std::hint::black_box(backend.sql_batch_db_results(&bench_q).unwrap().unwrap());
        }
        let mut old_samples = Vec::new();
        let mut new_samples = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            for _ in 0..200 {
                let v = backend
                    .dispatch(&Op::SqlBatch {
                        queries: bench_q.clone(),
                    })
                    .unwrap();
                let parsed = ref_parse_sql_results(&v).unwrap();
                std::hint::black_box(&parsed);
            }
            old_samples.push(t0.elapsed());

            let t1 = Instant::now();
            for _ in 0..200 {
                let r = backend.sql_batch_db_results(&bench_q).unwrap().unwrap();
                std::hint::black_box(&r);
            }
            new_samples.push(t1.elapsed());
        }
        old_samples.sort();
        new_samples.sort();
        let old_med = old_samples[1];
        let new_med = new_samples[1];
        let speedup = old_med.as_secs_f64() / new_med.as_secs_f64().max(1e-9);
        println!(
            "P1 sql_batch 去 JSON DOM (200轮/组): legacy_json_dispatch+parse={old_med:?} \
             native_db_results={new_med:?} speedup={speedup:.2}x"
        );
    }

    #[test]
    fn message_db_names_native_matches_filtered_sources_and_census_rule() {
        let f = Fixture::new("native-msg-db-names");
        for (subdir, name) in [
            ("message", "message_1.db"),
            ("message", "message_0.db"),
            ("contact", "message_2.db"),
            ("message", "message_fts.db"),
            ("message", "message_resource.db"),
            ("message", "message_revoke.db"),
            ("message", "message_3.db-wal"),
            ("contact", "contact.db"),
        ] {
            fs::write(f.db_storage.join(subdir).join(name), b"dummy").unwrap();
        }
        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );

        let sources = backend.sources().unwrap();
        let mut expected: Vec<String> = sources
            .iter()
            .filter(|s| crate::census::is_census_message_db_name(&s.basename))
            .map(|s| s.basename.clone())
            .collect();
        expected.sort();

        let got = backend
            .message_db_names_native()
            .expect("LiveReadBackend 覆写 message_db_names_native 返回 Some")
            .expect("源索引枚举应成功");
        assert_eq!(
            got, expected,
            "原生枚举与 sources() 经 census 同源过滤+sort 全等"
        );
        let got_refs: Vec<&str> = got.iter().map(String::as_str).collect();
        assert!(got_refs.contains(&"message_0.db"));
        assert!(got_refs.contains(&"message_1.db"));
        assert!(!got_refs.contains(&"contact.db"));
        assert!(!got_refs.contains(&"message_fts.db"));
        assert!(!got_refs.contains(&"message_resource.db"));
        assert!(!got_refs.contains(&"message_revoke.db"));
    }

    #[test]
    fn source_snapshot_token_stable_until_source_refreshed() {
        let f = Fixture::new("snapshot-token");
        let enc = build_message_fixture(&f, &[(1, 1, "token 初始消息")]);
        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );

        let t1 = backend.source_snapshot_token("message_0.db");
        assert!(t1.is_some(), "存在快照源库必须返回 Some token");
        let t2 = backend.source_snapshot_token("message_0.db");
        assert_eq!(t1, t2, "源库未变化时 token 必须稳定不变");
        assert!(
            backend
                .source_snapshot_token("missing_token_db_404.db")
                .is_none(),
            "不存在的源库返回 None"
        );

        // 改写源库（增大页数使文件长度确定变化，并沿用同一 salt 便于 keyring 直接解密）。
        let long_body = "源库文件内容变化触发新快照".repeat(400);
        let msg_plain = f.root.join("message-plain.db");
        drop(write_message_db(
            &msg_plain,
            "wxid_democontact",
            &[(1, 1, "token 初始消息"), (2, 1, long_body.as_str())],
        ));
        encrypt_plain_database(&msg_plain, &enc, &f.key, &[0x22; 16]);

        let t3 = backend.source_snapshot_token("message_0.db");
        assert!(t3.is_some());
        assert_ne!(t1, t3, "源库变化且 ensure 刷新快照后 token 必须改变");
        let t4 = backend.source_snapshot_token("message_0.db");
        assert_eq!(t3, t4, "刷新后再无变化则新 token 保持稳定");
    }

    fn ref_sql_batch(backend: &LiveReadBackend, queries: &[(String, String)]) -> Result<Value> {
        // 原未跨批复用连接的 Op::SqlBatch 实现参考：仅本批内按 unique 库各开一个 Connection，
        // 函数返回即全部关闭，不走 state.conns。
        for (_, query) in queries {
            sqlguard::check(query)?;
        }
        let limited_queries: Vec<String> = queries
            .iter()
            .map(|(_, q)| sqlguard::ensure_limit(q, READ_LIMIT + 1))
            .collect();
        let mut unique: Vec<String> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut query_indices: Vec<usize> = Vec::with_capacity(queries.len());
        for (db, _) in queries {
            let name = normalize_db_name(db);
            let idx = match positions.get(&name).copied() {
                Some(i) => i,
                None => {
                    let i = unique.len();
                    positions.insert(name.clone(), i);
                    unique.push(name);
                    i
                }
            };
            query_indices.push(idx);
        }
        let prepared = backend.ensure_dbs(&unique);
        let mut conns: Vec<Option<std::result::Result<Connection, String>>> =
            (0..unique.len()).map(|_| None).collect();
        let mut results = Vec::with_capacity(queries.len());
        for (query, index) in limited_queries.iter().zip(query_indices) {
            let Some(name) = unique.get(index) else {
                continue;
            };
            let Some(item) = prepared.get(index) else {
                continue;
            };
            let plain = match item {
                Ok(path) => path,
                Err(error) => {
                    results.push(json!({
                        "db": name,
                        "error": error.to_string(),
                    }));
                    continue;
                }
            };
            let conn_slot = conns[index]
                .get_or_insert_with(|| open_plain(plain.path()).map_err(|e| e.to_string()));
            let res = match conn_slot {
                Ok(conn) => run_query(conn, query, READ_LIMIT, false)
                    .map_err(|e| WxError::Database(e.to_string())),
                Err(e) => Err(WxError::Database(e.clone())),
            };
            match res {
                Ok(data) => results.push(json!({
                    "db": name,
                    "columns": data.columns,
                    "rows": data.rows,
                    "truncated": data.truncated,
                })),
                Err(error) => results.push(json!({
                    "db": name,
                    "error": error.to_string(),
                })),
            }
        }
        Ok(json!({ "batch": results }))
    }

    #[test]
    fn sql_batch_cached_conn_matches_ref_across_batches_and_invalidate() {
        let f = Fixture::new("cached-conn-equiv");
        let texts: Vec<String> = (1..=25).map(|i| format!("缓存对拍消息-{i}")).collect();
        let rows_in: Vec<(i64, i64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, s)| ((i + 1) as i64, 1, s.as_str()))
            .collect();
        build_message_fixture(&f, &rows_in);
        let temp = f.root.join("snapshots");
        let backend = LiveReadBackend::for_tests(f.db_storage.clone(), temp, f.keyring.clone());
        let table = crate::session::table_of("wxid_democontact");

        let queries: Vec<(String, String)> = vec![
            (
                "message_0.db".to_string(),
                format!("SELECT local_id, message_content FROM \"{table}\" ORDER BY local_id"),
            ),
            (
                "contact.db".to_string(),
                "SELECT username, nick_name FROM contact".to_string(),
            ),
            (
                "message_0.db".to_string(),
                "SELECT * FROM no_such_table_in_batch_test".to_string(),
            ),
            (
                "message_0.db".to_string(),
                format!("SELECT count(*) AS c FROM \"{table}\" WHERE local_id > 10"),
            ),
            ("missing_shard_77.db".to_string(), "SELECT 1".to_string()),
            (
                "message_0.db".to_string(),
                "SELECT * FROM no_such_table_in_batch_test".to_string(),
            ),
        ];

        for r in 0..50 {
            let new_v = backend
                .dispatch(&Op::SqlBatch {
                    queries: queries.clone(),
                })
                .unwrap();
            let ref_v = ref_sql_batch(&backend, &queries).unwrap();
            assert_eq!(
                new_v, ref_v,
                "第 {r} 轮跨批复用连接结果必须与未跨批参考 JSON 全等"
            );
        }

        // 验证跨批次确实复用了同一个 Arc<Mutex<Connection>>，而不是每批新建。
        {
            let before: Vec<(PathBuf, Arc<Mutex<Connection>>)> = {
                let state = backend.state.lock().unwrap();
                assert!(
                    state.conns.len() >= 2,
                    "至少缓存 message_0.db 与 contact.db 两个连接"
                );
                state
                    .conns
                    .iter()
                    .map(|(k, v)| (k.clone(), Arc::clone(v)))
                    .collect()
            };
            for _ in 0..2 {
                backend
                    .dispatch(&Op::SqlBatch {
                        queries: queries.clone(),
                    })
                    .unwrap();
            }
            let state = backend.state.lock().unwrap();
            for (path, arc) in &before {
                let cur = state
                    .conns
                    .get(path)
                    .expect("同一明文快照路径的连接不应被无故重建");
                assert!(
                    Arc::ptr_eq(cur, arc),
                    "跨批次必须复用同一个 Arc<Mutex<Connection>>"
                );
            }
        }

        // invalidate_snapshots 必须清空 conns；之后再查与参考实现依然全等。
        assert!(backend.invalidate_snapshots());
        assert!(
            backend.state.lock().unwrap().conns.is_empty(),
            "invalidate_snapshots 后 conns 必须清空"
        );
        for r in 0..5 {
            let new_v = backend
                .dispatch(&Op::SqlBatch {
                    queries: queries.clone(),
                })
                .unwrap();
            let ref_v = ref_sql_batch(&backend, &queries).unwrap();
            assert_eq!(new_v, ref_v, "invalidate 后第 {r} 轮结果仍与参考实现全等");
        }
    }

    #[test]
    fn wal_in_place_refresh_drops_cached_conn_and_reads_fresh_pages() {
        let f = Fixture::new("wal-conn-freshness");
        let contact_plain = f.root.join("contact-plain.db");
        write_contact_db(&contact_plain, "wxid_democontact", "示例联系人");
        let contact_enc = f.db_storage.join("contact").join("contact.db");
        encrypt_plain_database(&contact_plain, &contact_enc, &f.key, &[0x11; 16]);
        f.remember(&[0x11; 16], &contact_enc);

        let wxid = "wxid_democontact";
        let table = crate::session::table_of(wxid);
        let msg_plain = f.root.join("message-wal-fresh-plain.db");
        let conn = write_message_db(&msg_plain, wxid, &[(1, 1, "WAL前已有")]);
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        let msg_enc = f.db_storage.join("message").join("message_0.db");
        let crypt_salt = [0x22; 16];
        encrypt_plain_database(&msg_plain, &msg_enc, &f.key, &crypt_salt);
        f.remember(&crypt_salt, &msg_enc);
        let enc_wal = wal_path(&msg_enc);

        let insert_sql = format!(
            "INSERT INTO \"{table}\"(local_id, local_type, create_time, real_sender_id, \
             message_content) VALUES (?1, 1, ?2, 1, ?3)"
        );
        conn.execute(
            &insert_sql,
            rusqlite::params![2i64, 1_764_000_002i64, "WAL提交一"],
        )
        .unwrap();
        let wal1_plain = fs::read(wal_path(&msg_plain)).unwrap();
        encrypt_plain_wal(&wal1_plain, &enc_wal, &f.key, &crypt_salt);

        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );
        let qsql = format!("SELECT local_id, message_content FROM \"{table}\" ORDER BY local_id");

        // 第一次查询：整库解密 + 建立跨批缓存连接并预热页缓存。
        let snap1 = backend.ensure_one("message_0.db").unwrap();
        let plain1 = snap1.path().to_path_buf();
        let d1 = backend
            .query_with_cached_conn(snap1.path(), &qsql, 100, false)
            .unwrap();
        assert_eq!(d1.rows.len(), 2);
        assert_eq!(d1.rows[1][1], "WAL提交一");
        assert!(backend.state.lock().unwrap().conns.contains_key(&plain1));
        drop(snap1);

        // 追加第二笔 WAL 提交（主库不变）：触发原地增量刷新。
        conn.execute(
            &insert_sql,
            rusqlite::params![3i64, 1_764_000_003i64, "WAL提交二"],
        )
        .unwrap();
        let wal2_plain = fs::read(wal_path(&msg_plain)).unwrap();
        assert!(wal2_plain.len() > wal1_plain.len());
        encrypt_plain_wal(&wal2_plain, &enc_wal, &f.key, &crypt_salt);

        let snap2 = backend.ensure_one("message_0.db").unwrap();
        assert_eq!(
            snap2.path(),
            plain1.as_path(),
            "无借用时应原地写回同一明文文件"
        );
        {
            let state = backend.state.lock().unwrap();
            let key = source_path_key(&msg_enc);
            let cached = state.caches.get(key.as_str()).unwrap();
            assert_eq!(cached.last_refresh, "incremental");
            assert!(
                !state.conns.contains_key(snap2.path()),
                "原地写分支必须在 OpenOptions 之前移除该明文路径的缓存连接"
            );
        }

        // 即使走同一个明文路径，连接也已重建，绝不能读到 immutable=1 旧页缓存。
        let d2 = backend
            .query_with_cached_conn(snap2.path(), &qsql, 100, false)
            .unwrap();
        assert_eq!(d2.rows.len(), 3, "原地增量后必须读到第 3 行最新数据");
        assert_eq!(d2.rows[2][1], "WAL提交二");
        drop(snap2);
        drop(conn);
    }

    #[test]
    fn concurrent_query_and_invalidate_releases_all_file_handles() {
        let f = Fixture::new("concurrent-handle-release");
        let texts: Vec<String> = (1..=20).map(|i| format!("并发消息-{i}")).collect();
        let rows_in: Vec<(i64, i64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, s)| ((i + 1) as i64, 1, s.as_str()))
            .collect();
        build_message_fixture(&f, &rows_in);
        let temp = f.root.join("snapshots");
        let backend =
            LiveReadBackend::for_tests(f.db_storage.clone(), temp.clone(), f.keyring.clone());
        let table = crate::session::table_of("wxid_democontact");
        let warm_q = vec![(
            "message_0.db".to_string(),
            format!("SELECT local_id, message_content FROM \"{table}\" ORDER BY local_id"),
        )];
        assert!(backend
            .dispatch(&Op::SqlBatch {
                queries: warm_q.clone(),
            })
            .is_ok());

        std::thread::scope(|s| {
            let b_inv = &backend;
            s.spawn(move || {
                for i in 0..80 {
                    assert!(b_inv.invalidate_snapshots());
                    if i % 4 == 0 {
                        std::thread::yield_now();
                    }
                }
            });
            for _ in 0..4 {
                let b_q = &backend;
                let q = warm_q.clone();
                s.spawn(move || {
                    for _ in 0..30 {
                        let v = b_q.dispatch(&Op::SqlBatch { queries: q.clone() }).unwrap();
                        let first = &v["batch"][0];
                        assert!(first.get("error").is_none(), "并发失效下查询不应报错: {v}");
                        assert_eq!(
                            first["rows"].as_array().map(|a| a.len()),
                            Some(20),
                            "Snapshot pin 保护下结果行数稳定"
                        );
                    }
                });
            }
        });

        // 所有线程 join、所有 Snapshot 释放后，invalidate_snapshots 仅靠 remove_file 删除（不删根目录）。
        assert!(backend.state.lock().unwrap().in_flight.is_empty());
        assert!(backend.invalidate_snapshots());
        let count_dbs = || {
            fs::read_dir(&temp)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "db"))
                        .count()
                })
                .unwrap_or(0)
        };
        assert!(temp.is_dir(), "invalidate_snapshots 不删快照根目录本身");
        assert_eq!(
            count_dbs(),
            0,
            "所有明文快照 remove_file 必须成功（连接句柄未残留导致静默删除失败）"
        );

        backend.cleanup_disk_snapshots();
        drop(backend);
        assert!(
            !temp.exists(),
            "cleanup_disk_snapshots 与 drop 后临时目录彻底清理"
        );
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_sql_batch_cached_conn_4shards_200_rounds() {
        use std::time::Instant;

        let f = Fixture::new("bench-4shards-conns");
        let wxid = "wxid_democontact";
        let table = crate::session::table_of(wxid);
        let mut queries = Vec::new();
        for shard in 0..4 {
            let plain = f.root.join(format!("shard-{shard}-plain.db"));
            let seed_rows: Vec<(i64, i64, String)> = (1..=200i64)
                .map(|id| (id, 1, format!("分片{shard}第{id}条消息正文内容")))
                .collect();
            let borrowed: Vec<(i64, i64, &str)> = seed_rows
                .iter()
                .map(|(a, b, s)| (*a, *b, s.as_str()))
                .collect();
            drop(write_message_db(&plain, wxid, &borrowed));
            let enc = f
                .db_storage
                .join("message")
                .join(format!("message_{shard}.db"));
            let salt = [(0x61 + shard) as u8; 16];
            encrypt_plain_database(&plain, &enc, &f.key, &salt);
            f.remember(&salt, &enc);
            queries.push((
                format!("message_{shard}.db"),
                format!(
                    "SELECT local_id, message_content, create_time FROM \"{table}\" \
                     WHERE local_id > {shard} ORDER BY local_id LIMIT 50"
                ),
            ));
        }

        let backend = LiveReadBackend::for_tests(
            f.db_storage.clone(),
            f.root.join("snapshots"),
            f.keyring.clone(),
        );

        // 预热 + 正确性对拍
        for _ in 0..10 {
            let old_v = ref_sql_batch(&backend, &queries).unwrap();
            let new_v = backend
                .dispatch(&Op::SqlBatch {
                    queries: queries.clone(),
                })
                .unwrap();
            assert_eq!(old_v, new_v);
        }

        let mut old_samples = Vec::new();
        let mut new_samples = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            for _ in 0..200 {
                let v = ref_sql_batch(&backend, &queries).unwrap();
                std::hint::black_box(&v);
            }
            old_samples.push(t0.elapsed());

            let t1 = Instant::now();
            for _ in 0..200 {
                let v = backend
                    .dispatch(&Op::SqlBatch {
                        queries: queries.clone(),
                    })
                    .unwrap();
                std::hint::black_box(&v);
            }
            new_samples.push(t1.elapsed());
        }
        old_samples.sort();
        new_samples.sort();
        let old_med = old_samples[1];
        let new_med = new_samples[1];
        let old_per_ms = old_med.as_secs_f64() * 1000.0 / 200.0;
        let new_per_ms = new_med.as_secs_f64() * 1000.0 / 200.0;
        let speedup = old_med.as_secs_f64() / new_med.as_secs_f64().max(1e-9);
        println!(
            "P2 4分片 sql_batch 200轮/组: legacy_per_batch_open={old_med:?} ({old_per_ms:.3} ms/批) \
             cached_conns={new_med:?} ({new_per_ms:.3} ms/批) speedup={speedup:.2}x"
        );
    }
}

#[cfg(test)]
mod stale_read_sweep_tests {
    use super::*;
    use std::process::{Child, Command};

    fn exited_child() -> (Child, u32) {
        let mut child = Command::new("cmd")
            .args(["/c", "exit 0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn cmd exit");
        let pid = child.id();
        let status = child.wait().expect("wait child");
        assert!(status.success());
        (child, pid)
    }

    #[test]
    fn parser_and_age_gate_are_strict() {
        assert_eq!(
            parse_snapshot_dir_name("wxlink-read-123-1700000000-0"),
            Some((123, 1700000000))
        );
        for bad in [
            "wxlink-read-test-123-1700000000-0",
            "wxlink-read-0-1700000000-0",
            "wxlink-read-12-1700000000",
            "wxlink-read-12-1700000000-0-extra",
            "wxlink-read--1700000000-0",
            "wxlink-read-+12-1700000000-0",
            "wxlink-read-12-abc-0",
            "wxlink-custom-12-1700000000-0",
        ] {
            assert_eq!(parse_snapshot_dir_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn removes_dead_owner_dirs_via_both_handle_and_missing_pid_paths_and_keeps_live() {
        let base = std::env::temp_dir().join(format!(
            "wxlink-sweep-test-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let (child_kept_handle, kept_pid) = exited_child();
        let dropped_pid = {
            let (child_dropped, pid) = exited_child();
            drop(child_dropped);
            pid
        };

        let now = unix_now_secs();
        let old_stamp = now - 3600;
        let dir_handle_path = format!("wxlink-read-{kept_pid}-{old_stamp}-0");
        let dir_missing_path = format!("wxlink-read-{dropped_pid}-{old_stamp}-0");
        let dir_live_path = format!("wxlink-read-{}-{old_stamp}-0", std::process::id());
        let dir_fresh_path = format!("wxlink-read-{dropped_pid}-{now}-0");

        for d in [
            &dir_handle_path,
            &dir_missing_path,
            &dir_live_path,
            &dir_fresh_path,
            "wxlink-custom-keep",
        ] {
            let p = base.join(d);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("dummy.db"), b"x").unwrap();
        }

        let removed = sweep_read_dirs_in(&base, now);
        assert_eq!(removed, 2, "两个死进程旧目录都应被回收");
        assert!(
            !base.join(&dir_handle_path).exists(),
            "持有已终止句柄分支应删除"
        );
        assert!(
            !base.join(&dir_missing_path).exists(),
            "PID 已不存在分支应删除"
        );
        assert!(base.join(&dir_live_path).exists(), "存活进程目录绝不可删除");
        assert!(base.join(&dir_fresh_path).exists(), "60 秒保护期内目录不删");
        assert!(
            base.join("wxlink-custom-keep").exists(),
            "非快照命名目录不删"
        );

        drop(child_kept_handle);
        let _ = fs::remove_dir_all(&base);
    }
}
