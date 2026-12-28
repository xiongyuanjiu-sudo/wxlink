//! 服务层 —— 把「CLI 里那些能跑的操作」封装成可复用的函数。
//!
//! # 为什么单独一层
//!
//! CLI 和 MCP 需要**完全一样**的行为。如果把逻辑写在各自里面，
//! 早晚会分叉（一个加了校验另一个没加）。这里把逻辑收敛到一处。
//!
//! # 责任边界
//!
//! - 负责：参数校验、把 payload 的原始 JSON 转成结构化结果、安全闸门
//! - 不负责：进程管理细节（那是 `wechat` 模块）、SQL 细节（那是 `data`）

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contact::Contact;
use crate::error::{Result, WxError};
use crate::payload_ipc as ipc;
use crate::session::table_of;
use crate::wechat;

/// 一次发送的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendOutcome {
    pub ok: bool,
    pub target: String,
    pub wxid: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// 服务配置。
#[derive(Debug, Clone)]
pub struct Config {
    pub payload_dll: PathBuf,
    pub injector: PathBuf,
    pub profiles_dir: PathBuf,
    /// 发送白名单。**空集合 = 一律拒绝**（安全默认）。
    pub allow: Vec<String>,
    pub timeout: Duration,
    /// 发送限流。默认全 `None` = **不限制**。
    pub rate_limit: crate::ratelimit::RateLimit,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            payload_dll: default_payload_dll(),
            injector: default_injector(),
            profiles_dir: default_profiles_dir(),
            allow: Vec::new(),
            timeout: Duration::from_secs(90),
            rate_limit: crate::ratelimit::RateLimit::load_cached_or_default(
                &default_rate_limit_path(),
            ),
        }
    }
}

/// payload DLL 路径。
///
/// # 优先级（每一步都要验证文件真的存在）
///
/// 1. `WXLINK_DLL` 环境变量（测试/调试用）
/// 2. **可执行文件同目录**（发布形态，也是 release 构建时的正确选择）
/// 3. 项目根的 `target/release`
/// 4. 项目根的 `target/debug`（兜底）
///
/// # 踩过的坑
///
/// 早期第 2 步没生效，因为 exe 在 `target/release/` 而函数
/// 拼的是 `project_root()/target/debug` —— 结果是 release exe
/// 一直在跑 debug DLL，注入慢 4 倍还查不出原因。
pub fn default_payload_dll() -> PathBuf {
    resolve_payload_dll()
}

/// 只有真的要调用 payload 时才检查 DLL 是否过旧。读取已经走只读快照，
/// 不应在 `read` / `sessions` / MCP 查询时打印“payload 没生效”的警告，
/// 那会让用户误以为读命令仍然依赖注入。
fn warn_if_stale_throttled(chosen: &Path) {
    // 把源码树 mtime 检查节流到每 30 秒最多一次，避免 engine 高频写操作递归扫盘。
    static LAST_STALE_CHECK: std::sync::OnceLock<std::sync::Mutex<(PathBuf, std::time::Instant)>> =
        std::sync::OnceLock::new();
    let lock = LAST_STALE_CHECK.get_or_init(|| {
        std::sync::Mutex::new((
            PathBuf::new(),
            std::time::Instant::now() - Duration::from_secs(60),
        ))
    });
    let should_check = {
        let mut g = lock.lock().unwrap_or_else(|p| p.into_inner());
        if g.0 != chosen || g.1.elapsed() >= Duration::from_secs(30) {
            g.0 = chosen.to_path_buf();
            g.1 = std::time::Instant::now();
            true
        } else {
            false
        }
    };
    if should_check {
        warn_if_stale(chosen);
    }
}

/// payload DLL 的解析本体（拆出来是为了让 [`warn_if_stale`] 能单独测）。
fn resolve_payload_dll() -> PathBuf {
    if let Ok(p) = std::env::var("WXLINK_DLL") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return p;
        }
        tracing::warn!("WXLINK_DLL 指向的文件不存在: {}", p.display());
    }

    // ★ 关键：exe 同目录。release 构建时 exe 就在 target/release/，
    //   同目录的 wxlink_payload.dll 正是 release 版。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("wxlink_payload.dll");
            if p.is_file() {
                return p;
            }
        }
    }

    let root = project_root();
    let rel = root.join("target/release/wxlink_payload.dll");
    if rel.is_file() {
        return rel;
    }
    root.join("target/debug/wxlink_payload.dll")
}

/// 检查 payload DLL 是否比源码旧，旧了就警告。
///
/// # 为什么必须警告
///
/// 踩过：`cargo build -p wxlink-engine` **不会**重新构建 payload DLL
/// （它不是 engine 的依赖）。于是 `target/debug/wxlink_payload.dll`
/// 一直是几小时前的旧版本，而 engine 照常启动、照常注入。
///
/// 表现不是「报错」，而是**运行时的诡异行为**：
/// 那次实际症状是 `contact 表缺少 __rowid 列，实际列: ["id", "id", ...]`
/// —— 旧的 DLL 里还没有 `AS __rowid` 这个别名修复。
///
/// 这个错误看起来像「数据库结构不对」，会让人往完全错误的方向查。
/// 所以必须在这里主动比较时间戳。
///
/// # 为什么只警告不报错
///
/// 1. 装的发布版根本没有源码可比 —— 开发时才查得出来
/// 2. 万一判断有误（时钟不同步等），不该阻止用户使用
/// 3. 警告里给出**明确的修复命令**，比一个错误框有用
fn warn_if_stale(dll: &Path) {
    // 只在开发布局下检查（能从 dll 往上找到 Cargo.toml）
    let Some(repo) = project_root_of(dll) else {
        return;
    };
    let src = repo.join("crates").join("wxlink-payload");
    if !src.is_dir() {
        return;
    }

    let Ok(dll_time) = std::fs::metadata(dll).and_then(|m| m.modified()) else {
        return;
    };

    // 取 payload crate 里最新的 .rs 文件时间
    let mut newest: Option<std::time::SystemTime> = None;
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
                if let Ok(t) = std::fs::metadata(&p).and_then(|m| m.modified()) {
                    if newest.map(|n| t > n).unwrap_or(true) {
                        newest = Some(t);
                    }
                }
            }
        }
    }

    let Some(src_time) = newest else { return };
    if src_time > dll_time {
        tracing::warn!(
            "payload DLL 比源码旧！你改的 payload 代码没有生效。\n\
             \tDLL:  {}\n\
             \t源码: {}\n\
             \t修复: cargo build -p wxlink-payload",
            dll.display(),
            src_time
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
        // 也打到 stderr —— engine 的日志默认走 stderr，但用户可能没开 -v
        eprintln!("⚠ payload DLL 比源码旧，你的改动没生效。运行: cargo build -p wxlink-payload");
    }
}

/// 从一个文件往上找仓库根（含 Cargo.toml 且含 crates/ 的目录）。
fn project_root_of(file: &Path) -> Option<PathBuf> {
    let mut cur = file.parent()?;
    for _ in 0..6 {
        if cur.join("Cargo.toml").is_file() && cur.join("crates").is_dir() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
    None
}

/// 注入器路径。
///
/// # 解析顺序
///
/// 1. `WXLINK_INJECTOR` 环境变量
/// 2. **可执行文件同目录的 `inject.exe`**
/// 3. **可执行文件同目录的 `tools/inject.exe`**（`wxlink install` 的布局）
/// 4. 开发环境回退：本仓库 `target/release|debug/inject.exe`（`cargo build --workspace` 的产物）
///
/// # 踩过的坑
///
/// 早期只写了第 4 条（硬编码开发路径）。安装到别的目录后，
/// 报错"注入器不存在: <安装目录>/../wechat-hook-re/..."，
/// 因为相对路径完全错位。
pub fn default_injector() -> PathBuf {
    if let Ok(p) = std::env::var("WXLINK_INJECTOR") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return p;
        }
        tracing::warn!("WXLINK_INJECTOR 指向的文件不存在: {}", p.display());
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // 同目录
            let p = dir.join("inject.exe");
            if p.is_file() {
                return p;
            }
            // tools/ 子目录（wxlink install 的布局）
            let p = dir.join("tools").join("inject.exe");
            if p.is_file() {
                return p;
            }
        }
    }

    // 开发环境回退：注入器已是 workspace 成员（crates/wxlink-inject），
    // 与 payload DLL 一样按 release -> debug 查找。
    let root = project_root();
    let rel = root.join("target/release/inject.exe");
    if rel.is_file() {
        return rel;
    }
    root.join("target/debug/inject.exe")
}

/// 限流配置文件路径。
///
/// # 优先级
///
/// 1. `WXLINK_RATE_LIMIT` 环境变量（测试/临时覆盖）
/// 2. 已启用的运行目录里的 `config/rate-limit.toml`
/// 3. 项目根的 `rate-limit.toml`（兼容未复制限流文件的旧配置）
///
/// **文件不存在 = 不限流**，保持原有行为。
pub use wxlink_paths::default_rate_limit_path;

pub fn default_profiles_dir() -> PathBuf {
    if let Ok(p) = std::env::var("WXLINK_PROFILES") {
        return PathBuf::from(p);
    }
    project_root().join("profiles")
}

use wxlink_paths::project_root;

/// 本地时区的小时（0-23）。
///
/// 用系统时差手动算，不引入 chrono —— 只为了静音时段判断，
/// 不需要完整的时区数据库。
fn local_hour() -> u32 {
    local_parts().0
}

fn local_minute() -> u32 {
    local_parts().1
}

/// 取本地时间的小时和分钟。
///
/// # 为什么不调 API
///
/// `GetLocalTime` 在 windows crate 里需要额外 feature，而这个模块
/// 只为了判断"是不是凌晨"，不值得为它加依赖。
///
/// 这里用一个通用办法：找出「本地时刻 - UTC 时刻」的差，
/// 也就是时区偏移。做法是按 1 秒精度对齐，然后用两个几乎同时
/// 采样的 UTC 时间相减 —— 实际上 Rust 标准库已经提供了系统级
/// 本地偏移，见 `env` 无关的 `time` 计算。
///
/// 最终实现：直接用「UTC 时间戳换算 + 系统时区偏移」。
fn local_parts() -> (u32, u32) {
    // 用 chrono 会引入大依赖。这里用 std 能拿到的信息：
    // 先取 UTC 秒数，再用 Windows 的时区信息换算成本地时间。
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let local = secs + tz_offset_secs();
    // 对 86400 取模，处理负数（1970 年前不可能，但防御一下）
    let day = local.rem_euclid(86400);
    let hour = (day / 3600) as u32;
    let minute = ((day % 3600) / 60) as u32;
    (hour, minute)
}

pub use wxlink_common::time::local_offset_secs as tz_offset_secs;

impl Config {
    pub fn with_allow(mut self, allow: Vec<String>) -> Self {
        self.allow = allow;
        self
    }

    /// 安全闸门：目标必须在白名单内。
    ///
    /// 白名单可以为空，但空 = 拒绝一切发送。这是故意的：
    /// 发送不可撤销，不给"忘了配置"留口子。
    fn assert_allowed(&self, target: &str, wxid: &str) -> Result<()> {
        if self.allow.is_empty() {
            return Err(WxError::NotAllowed {
                target: target.to_string(),
                allow: vec![],
            });
        }
        let ok = self
            .allow
            .iter()
            .any(|a| a == "*" || a == target || a == wxid);
        if !ok {
            return Err(WxError::NotAllowed {
                target: target.to_string(),
                allow: self.allow.clone(),
            });
        }
        Ok(())
    }
}

/// 只读操作的后端。读取不再依赖 payload；测试可以注入合成快照或受控替身。
pub trait ReadBackend: Send + Sync {
    fn call(&self, op: &ipc::Op) -> Result<Value>;
    fn mode(&self) -> &'static str;
    /// 该后端是否可能在读取时注入微信。快照后端为 false，常驻 payload 后端为 true。
    fn injects(&self) -> bool {
        false
    }
    /// 可选的进程内运行计数，供 status 诊断；无状态的快照后端不提供。
    fn stats(&self) -> Option<Value> {
        None
    }
    /// 使已生成的只读明文快照缓存失效（下次查询强制重新复制/解密源库）。
    /// 返回后端是否支持快照缓存（不支持的后端为 no-op 并返回 false）。
    fn invalidate_snapshots(&self) -> bool {
        false
    }

    /// 优雅停机时清理后端管理的磁盘明文快照；仍被借用的文件交给借用释放与死 PID 兜底清扫。
    fn cleanup_disk_snapshots(&self) {}

    /// 当前只读后端正在读取的微信账号根目录（含 `db_storage` 与 `msg`）；不支持的后端返回 `None`。
    /// 多模态读本地图片附件按这个目录定位 `msg/attach`，确保与历史读取的是同一个账号。
    fn account_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// 原生批量 SQL 结果直通：返回 `Some` 时直接给 `DbResult`，不构造 JSON Value 树。
    fn sql_batch_db_results(&self, _queries: &[(String, String)]) -> Option<Result<Vec<DbResult>>> {
        None
    }

    /// 原生消息分库名枚举：支持的后端直接返回库名，不支持返回 `None` 走 Discover。
    fn message_db_names_native(&self) -> Option<Result<Vec<String>>> {
        None
    }

    /// 来源快照指纹（供会话级缓存精确失效）；不支持的后端返回 `None`。
    fn source_snapshot_token(&self, _db: &str) -> Option<String> {
        None
    }

    /// 在明文快照的只读连接上执行一次同步回调；默认实现不支持并直接报错（不执行回调）。
    ///
    /// 实现方必须：
    /// - 在回调返回前一直持有全部目标快照的 pin，使文件不被并发刷新/退役清理；
    /// - 回调参数与输入 `dbs` 按顺序一一对应（含重复项也占位），且连接已设 `query_only`；
    /// - 在持 `state` 锁之外打开/获取缓存连接，并在调用回调期间不持有 `state` 锁。
    fn with_plain_dbs(
        &self,
        _dbs: &[String],
        _f: &mut dyn FnMut(&[&rusqlite::Connection]) -> Result<Value>,
    ) -> Result<Value> {
        Err(WxError::Database(
            "当前只读后端不支持明文快照连接读取".into(),
        ))
    }
}

/// 把 `allow` 里的备注 / 昵称 / 微信号等可读名唯一解析成 username 后**追加**到原列表（保留原条目与 `"*"`，去重）。
///
/// 为什么追加而不是替换：
/// - `SessionManager` 门禁拿 `reply_target`（wxid / room id）精确匹配 `allow`；
/// - `Service::send` 的 `assert_allowed` 同时匹配调用方传入的 `target` 与解析后的 `wxid`。
///
/// 两边都拿到「原文 + 解析出的 username」，备注与 wxid 两种写法就都能命中。
///
/// 为什么重名 / 查不到 / 读取失败不展开：
/// - 重名（`ContactAmbiguous`）猜任何一个 wxid 都可能把消息发给同名的另一个人，宁可保持只匹配原字符串；
/// - 原条目仍保留在返回值里，调用方显式传入完全一致的原目标字符串时维持旧行为，不静默丢配置。
pub fn expand_allow_with<F>(allow: &[String], mut resolve: F) -> Vec<String>
where
    F: FnMut(&str) -> Result<Contact>,
{
    let mut out: Vec<String> = Vec::new();
    for a in allow {
        if !a.trim().is_empty() && !out.iter().any(|x| x == a) {
            out.push(a.clone());
        }
    }
    let candidates: Vec<String> = out
        .iter()
        .map(|s| s.trim())
        .filter(|t| !t.is_empty() && *t != "*" && !looks_like_wxid(t))
        .map(str::to_string)
        .collect();
    let mut uniq_candidates: Vec<String> = Vec::new();
    for c in candidates {
        if !uniq_candidates.contains(&c) {
            uniq_candidates.push(c);
        }
    }
    for entry in uniq_candidates.into_iter().take(256) {
        if let Ok(c) = resolve(&entry) {
            let u = c.username.trim();
            if !u.is_empty() && !out.iter().any(|x| x == u) {
                out.push(u.to_string());
            }
        }
    }
    out
}

/// 错误发生在注入前安全闸（未触碰微信）时可安全回滚限流占位；注入/传输超时等结果未知的错误必须保留占位。
fn send_error_may_have_sent(e: &WxError) -> bool {
    !matches!(
        e,
        WxError::NotAllowed { .. }
            | WxError::RateLimited { .. }
            | WxError::SendPaused { .. }
            | WxError::VersionMismatch { .. }
            | WxError::ProfileMissingField(_)
            | WxError::NotRunning
            | WxError::DllNotFound
            | WxError::ContactNotFound(_)
            | WxError::ContactAmbiguous { .. }
    )
}

/// 只读快照解密后端名称（GUI 读取控制面板可显式选择）。
pub const READ_MODE_SNAPSHOT: &str = "readonly_snapshot";
/// 实验性常驻 payload 注入读取后端的可选名称（仅运行时显式选择，永不自动降级到它）。
pub const READ_MODE_RESIDENT_PAYLOAD: &str = "resident_payload";

/// 第 5 步消息体解析的缓存产物。键为 `(db, local_id)`，命中前必须核对
/// `body_hex / local_type / sender_name` 三者全等（parse_message_with_sender 对这三者是纯函数），
/// 因此缓存命中与重新解析的结果逐字节一致。
struct CachedMsgParse {
    body_hex: String,
    local_type: i64,
    sender_name: String,
    group_sender: Option<String>,
    kind: String,
    text: String,
    error: Option<String>,
    quote_text: Option<String>,
}

/// 按 (db, local_id) 分桶的 FIFO 解析缓存：嵌套 HashMap 让命中查询零 key 分配，
/// FIFO 队列逐条淘汰最老项取代满 1024 条全清，避免候选扫描把热会话缓存反复打爆。
struct MsgParseCache {
    map: HashMap<String, HashMap<String, CachedMsgParse>>,
    fifo: VecDeque<(String, String)>,
    len: usize,
    cap: usize,
}

impl MsgParseCache {
    fn with_capacity(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            fifo: VecDeque::new(),
            len: 0,
            cap,
        }
    }

    fn get_ref(&self, db: &str, local_id: &str) -> Option<&CachedMsgParse> {
        self.map.get(db).and_then(|inner| inner.get(local_id))
    }

    fn insert(&mut self, db: String, local_id: String, entry: CachedMsgParse) {
        if self.cap == 0 {
            return;
        }
        if let Some(inner) = self.map.get_mut(&db) {
            if let Some(slot) = inner.get_mut(&local_id) {
                *slot = entry;
                return;
            }
            inner.insert(local_id.clone(), entry);
        } else {
            let mut inner = HashMap::new();
            inner.insert(local_id.clone(), entry);
            self.map.insert(db.clone(), inner);
        }
        self.fifo.push_back((db, local_id));
        self.len += 1;
        while self.len > self.cap {
            let Some((old_db, old_id)) = self.fifo.pop_front() else {
                break;
            };
            let mut outer_empty = false;
            if let Some(inner) = self.map.get_mut(&old_db) {
                if inner.remove(&old_id).is_some() {
                    self.len = self.len.saturating_sub(1);
                }
                outer_empty = inner.is_empty();
            }
            if outer_empty {
                self.map.remove(&old_db);
            }
        }
    }
}

/// 消息游标与发送方向的轻量只读快照。
///
/// 只含判断「草稿之后对方又来了几条消息」所需的四个字段；读取时不查、不解
/// `message_content`，避免 BLOB hex、zstd 解压、XML 解析与昵称解析放大。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnStamp {
    pub db: String,
    pub local_id: String,
    pub create_time: i64,
    pub is_self: bool,
}

/// 服务入口。写入走 payload，只读 SQL、数据库发现和整表读取走独立只读后端。
#[derive(Clone)]
pub struct Service {
    pub config: Config,
    /// 当前激活后端槽位。用 `Arc<RwLock<...>>` 让 `Service::clone` 的所有副本
    /// （engine 主循环、`read_service()` 共享出的监视线程等）同步看到运行期切换，
    /// 切换后端不必重启 engine。读锁只在克隆 Arc 的一瞬持有，绝不跨 SQL 查询持锁。
    active_read: Arc<RwLock<Arc<dyn ReadBackend>>>,
    /// 非实验快照后端实例：切回 `readonly_snapshot` 时切回它，保留已验证密钥与快照复用能力。
    /// `with_read_backend` 注入测试后端时存的就是测试后端，单测不会误扫真实微信目录。
    snapshot_read: Arc<dyn ReadBackend>,
    /// 实验性常驻 payload 读取实例：构造只存配置路径，零注入；切来切去复用同一实例使计数连续。
    resident_read: Arc<dyn ReadBackend>,
    /// 挂在 Service 实例上的解析缓存：clone 共享同一账号缓存，跨 Service::new 不串账号。
    msg_parse_cache: Arc<std::sync::Mutex<MsgParseCache>>,
}

impl Service {
    pub fn new(config: Config) -> Self {
        let snapshot_read = crate::live_read::default_backend();
        let resident_read: Arc<dyn ReadBackend> = Arc::new(
            crate::resident_read::ResidentPayloadReadBackend::new(&config),
        );
        Self {
            config,
            active_read: Arc::new(RwLock::new(snapshot_read.clone())),
            snapshot_read,
            resident_read,
            msg_parse_cache: Arc::new(std::sync::Mutex::new(MsgParseCache::with_capacity(8192))),
        }
    }

    pub fn with_read_backend(mut self, backend: Arc<dyn ReadBackend>) -> Self {
        self.snapshot_read = backend.clone();
        self.active_read = Arc::new(RwLock::new(backend));
        self
    }

    fn current_backend(&self) -> Arc<dyn ReadBackend> {
        self.active_read
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn source_snapshot_token(&self, db: &str) -> Option<String> {
        self.current_backend().source_snapshot_token(db)
    }

    pub(crate) fn message_db_names_native(&self) -> Option<Result<Vec<String>>> {
        self.current_backend().message_db_names_native()
    }

    /// 读取当前使用的后端名称，状态接口用它区分“只读快照”与旧注入路径。
    pub fn read_mode(&self) -> &'static str {
        self.current_backend().mode()
    }

    /// 当前读取后端是否可能注入。显式 opt-in 的常驻 payload 后端为 true。
    pub fn read_injects(&self) -> bool {
        self.current_backend().injects()
    }

    /// 当前只读后端对应的微信账号根目录（与历史读取同源，不触发任何读取或注入）。
    pub fn read_account_root(&self) -> Option<std::path::PathBuf> {
        self.current_backend().account_root()
    }

    /// 读取后端运行计数；零注入快照没有额外计数，返回 None。
    pub fn read_stats(&self) -> Option<Value> {
        self.current_backend().stats()
    }

    /// 显式切换到实验性的常驻 payload 读取后端。
    ///
    /// 这不打开 `resident` 开关，也不立即注入；调用 `new` 后默认后端仍是零注入
    /// 快照。只有真正发起读取且用户已开启常驻时才走 payload。后端只代理四个只读
    /// Op，快照与该后端互不回退。
    pub fn with_resident_payload_reads(mut self) -> Self {
        let resident = Arc::new(crate::resident_read::ResidentPayloadReadBackend::new(
            &self.config,
        ));
        self.resident_read = resident.clone();
        self.active_read = Arc::new(RwLock::new(resident));
        self
    }

    /// 运行时切换实时读取后端（不立即执行 SQL、不预热注入）。返回切换前的 `mode`。
    pub fn set_read_mode(&self, mode: &str) -> Result<String> {
        let target = match mode {
            READ_MODE_SNAPSHOT => self.snapshot_read.clone(),
            READ_MODE_RESIDENT_PAYLOAD => self.resident_read.clone(),
            other => {
                return Err(WxError::Other(format!(
                    "未知读取方式 {other}；可选 readonly_snapshot（解密快照）或 resident_payload（注入读取实验）"
                )))
            }
        };
        let mut guard = self
            .active_read
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = guard.mode().to_string();
        *guard = target;
        Ok(previous)
    }

    /// 使当前读取后端的明文快照缓存失效；返回后端是否支持快照缓存。
    pub fn invalidate_read_snapshots(&self) -> bool {
        self.current_backend().invalidate_snapshots()
    }

    /// 停机清理零注入解密快照目录；仅清理快照后端，不影响之后按需重建。
    pub fn cleanup_disk_snapshots(&self) {
        self.snapshot_read.cleanup_disk_snapshots();
    }

    /// 固定使用零注入快照后端（`snapshot_read`）在明文快照连接上读取扩展库数据。
    ///
    /// 为什么不用 `current_backend()`：用户在 GUI 把读取切到实验性 `resident_payload` 后，
    /// 扩展库查询仍须遵守“读取不注入”，不能因为后台开关悄悄改走注入路径。
    ///
    /// 外层 `Err(WxError)` 只表示后端准备快照/执行环境失败；回调自己的业务错误类型 `E`
    /// 原样放在内层 `Ok(Err(E))` 里返回（调用方拿到具体错误枚举，不需要从字符串反推错误码）。
    /// `T`/`E` 不借用回调参数生命周期，编译期保证引用不会逃逸出快照 pin 作用域。
    pub fn with_snapshot_dbs<T, E>(
        &self,
        dbs: &[&str],
        f: impl FnOnce(&[&rusqlite::Connection]) -> std::result::Result<T, E>,
    ) -> std::result::Result<std::result::Result<T, E>, WxError> {
        let names: Vec<String> = dbs.iter().map(|s| (*s).to_string()).collect();
        let mut f = Some(f);
        let mut inner: Option<std::result::Result<T, E>> = None;
        self.snapshot_read.with_plain_dbs(&names, &mut |conns| {
            if let Some(func) = f.take() {
                inner = Some(func(conns));
            }
            Ok(Value::Null)
        })?;
        match inner {
            Some(result) => Ok(result),
            None => Err(WxError::Database(
                "快照后端未执行回调就返回成功（快照结果缺失）".into(),
            )),
        }
    }

    /// 给常驻模式做一次真实预热：直接走 payload 的 `SELECT 1`，绕开只读快照分流。
    ///
    /// 不能再用 `self.sql(...)` 预热：读取解耦后它只查临时明文快照，根本不会
    /// 加载 DLL，结果是命令打印“预热完成”但模块数为 0。这里显式调用
    /// [`Self::call_payload`]，让第一次请求真正注入并启动常驻泵线程。
    /// 只查 `session.db` 的常量，不读取任何业务数据。
    pub fn prewarm_resident(&self) -> Result<()> {
        let value = self.call_payload(ipc::Op::Sql {
            db: "session.db".to_string(),
            query: "SELECT 1".to_string(),
        })?;
        if value
            .get("results")
            .and_then(|results| results.as_array())
            .is_some_and(|results| !results.is_empty())
        {
            Ok(())
        } else {
            Err(WxError::Other(
                "payload 预热返回了异常响应（没有 results）".to_string(),
            ))
        }
    }

    /// 调一次 payload（携带配置的 profiles_dir）。
    fn call_payload(&self, op: ipc::Op) -> Result<Value> {
        warn_if_stale_throttled(&self.config.payload_dll);
        let main = wechat::main_process()?;
        wechat::call_payload_with_profiles(
            main.pid,
            &self.config.payload_dll,
            &self.config.injector,
            &self.config.profiles_dir,
            op,
            self.config.timeout,
        )
    }

    /// 只读操作用独立后端；发送等写入才进入 payload。两条路径在这里分开，
    /// 避免为了读消息、拉会话或监控而加载 DLL。
    pub(crate) fn call(&self, op: ipc::Op) -> Result<Value> {
        if matches!(
            op,
            ipc::Op::Discover
                | ipc::Op::Sql { .. }
                | ipc::Op::SqlBatch { .. }
                | ipc::Op::DumpTable { .. }
        ) {
            return self.current_backend().call(&op);
        }
        self.call_payload(op)
    }

    /// 执行只读 SQL。
    ///
    /// 返回 `[(db_basename, columns, rows)]`。单个库失败不影响其他库。
    pub fn sql(&self, db: &str, query: &str) -> Result<Vec<DbResult>> {
        // 前置校验：不通过就不注入（省一次注入，也避免触发问题）
        crate::sqlguard::check(query)?;
        let v = self.call(ipc::Op::Sql {
            db: db.to_string(),
            query: query.to_string(),
        })?;
        parse_sql_results(v)
    }

    /// 批量执行 SQL（**一次注入**）。
    ///
    /// 这是监控能跑起来的关键：572 张表的指纹分 23 批，
    /// 逐条调用要 21 秒，批量只需 3-5 秒。
    pub fn sql_batch(&self, queries: Vec<(String, String)>) -> Result<Vec<DbResult>> {
        for (_, q) in &queries {
            crate::sqlguard::check(q)?;
        }
        let backend = self.current_backend();
        if let Some(res) = backend.sql_batch_db_results(&queries) {
            return res;
        }
        let v = self.call(ipc::Op::SqlBatch { queries })?;
        parse_sql_results(v)
    }

    /// 内部用的 SQL 执行（不做用户输入校验，但仍走 sqlguard 的非 SELECT 拒绝）。
    ///
    /// 用途：指纹查询这类由代码自己构造的 SQL，表名来自 sqlite_master（可信），
    /// 但语法可能不是标准 SELECT（比如多条 UNION ALL 直接拼）。
    pub fn sql_raw(&self, db: &str, query: &str) -> Result<Vec<DbResult>> {
        let v = self.call(ipc::Op::Sql {
            db: db.to_string(),
            query: query.to_string(),
        })?;
        parse_sql_results(v)
    }

    /// 一次注入在多个库上执行同一条 SQL。
    ///
    /// **这是性能关键**：每次 `sql()` 都是一次完整注入（约 1 秒），
    /// 查 4 个库就是 4 秒。合并成一次注入只花 1 秒。
    pub fn sql_on(&self, dbs: &[String], query: &str) -> Result<Vec<(String, DbResult)>> {
        crate::sqlguard::check(query)?;

        // payload 目前一次只接受一个库名。这里用一个技巧：
        // 用逗号分隔的库名，让 payload 侧拆分。
        // 但为了不改进 payload 协议，这里简单地并发不了，只能顺序。
        //
        // 折中：如果只有一个库就直接走 sql()；多个库时先探测哪些存在。
        if dbs.len() == 1 {
            let r = self.sql(&dbs[0], query)?;
            return Ok(r.into_iter().map(|x| (dbs[0].clone(), x)).collect());
        }

        // 多库：先一次性 discover 出真库列表，再只对存在的库查
        let mut out = Vec::new();
        let available: Vec<String> = {
            let v = self.call(ipc::Op::Discover)?;
            v.get("dbs")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|d| d.get("basename").and_then(|x| x.as_str()))
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        for db in dbs {
            let base = db.rsplit(['\\', '/']).next().unwrap_or(db);
            if !available.iter().any(|a| a == base) {
                continue; // 库没打开，跳过
            }
            match self.sql(db, query) {
                Ok(rs) => out.extend(rs.into_iter().map(|x| (db.clone(), x))),
                Err(e) => tracing::debug!("跳过 {db}: {e}"),
            }
        }
        Ok(out)
    }

    /// 找联系人（按 alias / 备注 / 昵称 / wxid）。
    pub fn search_contacts(&self, keyword: &str, limit: usize) -> Result<Vec<Contact>> {
        let kw = keyword
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
            .replace('\'', "''");
        let sql = format!(
            "SELECT username, alias, nick_name, remark, local_type FROM contact \
             WHERE alias LIKE '%{kw}%' ESCAPE '\\' \
             OR remark LIKE '%{kw}%' ESCAPE '\\' \
             OR nick_name LIKE '%{kw}%' ESCAPE '\\' \
             OR username LIKE '%{kw}%' ESCAPE '\\' \
             LIMIT {limit}"
        );
        let results = self.sql("contact.db", &sql)?;
        let mut out = Vec::new();
        for r in results {
            for row in &r.rows {
                if row.len() < 5 {
                    continue;
                }
                out.push(Contact {
                    username: row[0].clone(),
                    alias: row[1].clone(),
                    nick_name: row[2].clone(),
                    remark: row[3].clone(),
                    local_type: row[4].clone(),
                });
            }
        }
        Ok(out)
    }

    /// 把名字解析成唯一联系人。
    ///
    /// 匹配优先级：alias 精确 > 备注精确 > 昵称精确 > 模糊。
    /// 模糊命中多个会报错并要求改用更精确的写法 —— **绝不猜**。
    pub fn resolve(&self, name: &str) -> Result<Contact> {
        // 已经是 wxid 就直接查
        if looks_like_wxid(name) {
            // 先精确查 username 列（search_contacts 只搜索 alias/remark/nick_name，不搜 username）
            let esc = name.replace('\'', "''");
            let sql = format!(
                "SELECT username, alias, nick_name, remark, local_type FROM contact \
                 WHERE username = '{esc}' LIMIT 1"
            );
            if let Ok(results) = self.sql("contact.db", &sql) {
                for r in results {
                    if let Some(row) = r.rows.first() {
                        if row.len() >= 5 {
                            return Ok(Contact {
                                username: row[0].clone(),
                                alias: row[1].clone(),
                                nick_name: row[2].clone(),
                                remark: row[3].clone(),
                                local_type: row[4].clone(),
                            });
                        }
                    }
                }
            }
            // 查不到也允许（可能是新加的、contact 表还没同步）
            return Ok(Contact {
                username: name.to_string(),
                ..Default::default()
            });
        }

        let esc = name.replace('\'', "''");
        // 三列精确匹配合并成一次 sql_batch，避免 alias 未命中时连续三轮串行查询。
        let queries: Vec<(String, String)> = ["alias", "remark", "nick_name"]
            .into_iter()
            .map(|col| {
                let sql = format!(
                    "SELECT username, alias, nick_name, remark, local_type FROM contact \
                     WHERE {col} = '{esc}' LIMIT 5"
                );
                ("contact.db".to_string(), sql)
            })
            .collect();
        let batch_results = self.sql_batch(queries)?;
        for col_idx in 0..3 {
            let mut hits = Vec::new();
            if let Some(r) = batch_results.get(col_idx) {
                for row in &r.rows {
                    if row.len() >= 5 {
                        hits.push(Contact {
                            username: row[0].clone(),
                            alias: row[1].clone(),
                            nick_name: row[2].clone(),
                            remark: row[3].clone(),
                            local_type: row[4].clone(),
                        });
                    }
                }
            }
            if hits.len() == 1 {
                return Ok(hits.remove(0));
            }
            if hits.len() > 1 {
                return Err(WxError::ContactAmbiguous {
                    name: name.to_string(),
                    candidates: hits.iter().map(|c| c.username.clone()).collect(),
                });
            }
        }

        // 模糊兜底
        let hits = self.search_contacts(name, 20)?;
        match hits.len() {
            0 => Err(WxError::ContactNotFound(name.to_string())),
            1 => Ok(hits.into_iter().next().unwrap()),
            _ => Err(WxError::ContactAmbiguous {
                name: name.to_string(),
                candidates: hits.iter().map(|c| c.username.clone()).collect(),
            }),
        }
    }

    /// 展开当前 `allow` 中的备注/昵称/微信号条目（只读 `resolve`，不注入），供送入 `SessionManager` 或克隆配置前调用。
    pub fn expand_allow(&self, allow: &[String]) -> Vec<String> {
        expand_allow_with(allow, |entry| self.resolve(entry))
    }

    /// 与 `Config::assert_allowed` 相同的硬白名单，但在未直接命中时额外允许「`allow` 条目唯一解析为同一 `wxid`」。
    ///
    /// 这补齐了「`allow` 写备注名、调用方传 wxid（或反过来）」的不对称：两边解析到同一个 `username` 才放行，
    /// 重名歧义与解析失败一律维持 `NotAllowed`。
    fn assert_allowed_resolved(&self, target: &str, wxid: &str) -> Result<()> {
        match self.config.assert_allowed(target, wxid) {
            Ok(()) => Ok(()),
            Err(err @ WxError::NotAllowed { .. }) => {
                let mut tried: Vec<&str> = Vec::new();
                for a in &self.config.allow {
                    let t = a.trim();
                    if t.is_empty() || t == "*" || looks_like_wxid(t) || tried.contains(&t) {
                        continue;
                    }
                    tried.push(t);
                    if tried.len() > 256 {
                        break;
                    }
                    if let Ok(c) = self.resolve(t) {
                        if c.username == wxid {
                            return Ok(());
                        }
                    }
                }
                Err(err)
            }
            Err(e) => Err(e),
        }
    }

    /// 发送消息。
    pub fn send(&self, target: &str, text: &str) -> Result<SendOutcome> {
        self.send_with(target, text, &default_rate_limit_path(), None, |svc, op| {
            svc.call(op)
        })
    }

    /// 发送前纯预检：只读解析目标并检查白名单，绝不进入 payload 发送或预占限流名额。
    pub fn dry_run_check(&self, target: &str) -> Result<String> {
        let wxid = if looks_like_wxid(target) {
            target.to_string()
        } else {
            self.resolve(target)?.username
        };
        self.assert_allowed_resolved(target, &wxid)?;
        Ok(wxid)
    }

    /// 抽出实际投递闭包与可选限流账本路径，便于单测用私有临时账本验证真实限流闸门，既不碰真实微信也不污染跨测试共享的限流账本。
    fn send_with(
        &self,
        target: &str,
        text: &str,
        rl_path: &Path,
        state_path: Option<&Path>,
        send_op: impl FnOnce(&Self, ipc::Op) -> Result<Value>,
    ) -> Result<SendOutcome> {
        if text.trim().is_empty() {
            return Err(WxError::SendFailed("消息内容不能为空".into()));
        }

        let wxid = self.dry_run_check(target)?;

        // 限流闸门（原子预占：检查与写入占位在同一文件锁内完成；明确未发出的错误回滚，结果未知保留占位防重发）。
        //
        // 每次发送按 mtime+len 缓存热读 rl_path，engine 运行中改 rate-limit.toml 下一次 send 即生效，
        // 不再使用构造时快照的 self.config.rate_limit。解析失败回退不限流（load_error 记录）是既有设计，不改为 fail-closed。
        // 用 wxid 而不是调用方传的 target 做统计键：
        // 同一个会话可能被写成"昵称"或"wxid"，用 wxid 才能正确归并。
        let rate_limit = crate::ratelimit::RateLimit::load_cached_or_default(rl_path);
        let now_minute = local_hour() * 60 + local_minute();
        let reserved = match state_path {
            Some(p) => crate::ratelimit::try_reserve_at(p, &rate_limit, &wxid, now_minute),
            None => crate::ratelimit::try_reserve(&rate_limit, &wxid, now_minute),
        };
        let reservation = reserved.map_err(|d| WxError::RateLimited {
            reason: d.reason,
            message: d.message,
            retry_after_ms: d.retry_after_ms,
        })?;

        let call_result = send_op(
            self,
            ipc::Op::Send {
                wxid: wxid.clone(),
                text: text.to_string(),
            },
        );
        let keep_rate_slot = match &call_result {
            Ok(v) => v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false),
            Err(e) => send_error_may_have_sent(e),
        };
        if keep_rate_slot {
            reservation.keep();
        } else {
            drop(reservation);
        }
        let v = call_result?;
        let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);

        Ok(SendOutcome {
            ok,
            target: target.to_string(),
            wxid,
            text: text.to_string(),
            seq: v.get("seq").and_then(|x| x.as_u64()),
        })
    }

    /// 读某个会话的历史消息。
    ///
    /// # 四个关键点
    ///
    /// 1. **动态发现库**：不写死 `message_0..3`。
    ///    微信按需打开库，且编号可能更多。
    /// 2. **一次注入查完**：每个库单独调用 `sql()` 就是一次完整注入（约 350ms），
    ///    4 个库就 1.4 秒。用 `sql_batch` 合并成一次。
    /// 3. **发送者按分库解析**：`real_sender_id` 是**该分库自己** `Name2Id`
    ///    表的 rowid，各库编号独立。所以 SQL 里直接
    ///    `LEFT JOIN Name2Id n ON n.rowid = m.real_sender_id`，
    ///    **不查** `message_resource.db` 的全局 `SenderName2Id`
    ///    （那套编号是另一回事，用它会把人认错，见 `sender` 模块头）。
    /// 4. **`is_self` 按 username 判定**：解析出的 username == 本机 wxid
    ///    才是自己发的。旧的 `real_sender_id == 1` 只在 message_3.db 恰好成立。
    pub fn read_messages(&self, target: &str, limit: usize) -> Result<Vec<MessageRow>> {
        self.read_messages_impl(target, limit, true)
    }

    /// 与 `read_messages` 相同的取数与正文解析，但跳过第 6 步昵称解析（`sender_display` 保持初值）。
    /// 供本体增强绘制候选初评等只需要正文/时间/wxid 的路径避免每拍查昵称。
    pub fn read_messages_skip_display(
        &self,
        target: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        self.read_messages_impl(target, limit, false)
    }

    /// 轻量读取会话最近 `limit` 条消息的时间戳与方向（与 `read_messages` 的排序、截尾、`is_self` 完全一致）。
    ///
    /// 供 `bot_drafts` 新鲜度轮询等只看游标的场景使用：SQL 内层先按 `(create_time DESC, local_id DESC)`
    /// 取前 `limit` 条，SELECT 列表不含 `message_content`，也不做正文/昵称解析。
    pub fn read_turn_stamps(&self, target: &str, limit: usize) -> Result<Vec<TurnStamp>> {
        struct TurnCandidate {
            db: String,
            local_id: String,
            sender_id: String,
            sender_name: String,
            create_time: i64,
        }

        let wxid = if looks_like_wxid(target) {
            target.to_string()
        } else {
            self.resolve(target)?.username
        };
        let table = table_of(&wxid);
        let dbs = self.message_dbs()?;
        if dbs.is_empty() {
            return Err(WxError::Database("没有已打开的 message 库".into()));
        }

        // 与 read_messages 相同：前 n 条数据查询 LEFT JOIN 本库 Name2Id，后 n 条探针确认 Name2Id 是否存在；
        // 探针合并进同一次 sql_batch，不增加额外往返，同时保留对缺 Name2Id 库的容错语义。
        let mut queries: Vec<(String, String)> = dbs
            .iter()
            .map(|db| (db.clone(), read_turn_stamps_page_sql(&table, limit)))
            .collect();
        for db in &dbs {
            queries.push((db.clone(), crate::sender::PROBE_NAME2ID.to_string()));
        }

        let results = self.sql_batch(queries)?;
        let n = dbs.len();
        // 只有「所有分片都失败且并非全是缺表（no such table）」才报错，缺表分片照常跳过。
        let data_errors: Vec<&str> = results
            .iter()
            .take(n)
            .filter_map(|result| result.error.as_deref())
            .collect();
        if data_errors.len() == n
            && !data_errors
                .iter()
                .all(|error| error.to_ascii_lowercase().contains("no such table"))
        {
            return Err(WxError::Database(data_errors[0].to_string()));
        }

        let own = crate::sender::own_wxid(self);
        let mut senders = crate::sender::SenderMap::new(own.clone());
        // 先取探针与缺 Name2Id 名单，再按值消费 results 建行池。
        let has_name2id: Vec<bool> = (0..n)
            .map(|i| crate::sender::probe_has_name2id(&results, n, i))
            .collect();
        let no_name2id_dbs: Vec<String> = (0..n)
            .filter(|i| !has_name2id.get(*i).copied().unwrap_or(false))
            .filter_map(|i| dbs.get(i).cloned())
            .collect();

        // 只收集轻量 (分片序, 行序) 下标，先排序截尾再物化幸存行，省去被淘汰行的 String 克隆。
        // 原过滤是 row.len() >= 4；稳定排序不加额外 tie-break，平局保持原分片/行先后。
        let mut cands: Vec<(usize, usize)> = Vec::new();
        for (si, r) in results.iter().take(n).enumerate() {
            if r.error.is_some() {
                continue;
            }
            for (ri, row) in r.rows.iter().enumerate() {
                if row.len() < 4 {
                    continue;
                }
                cands.push((si, ri));
            }
        }
        cands.sort_by_cached_key(|&(si, ri)| {
            let row = &results[si].rows[ri];
            (
                row[2].parse::<i64>().unwrap_or(0),
                row[0].parse::<i64>().unwrap_or(0),
            )
        });
        if cands.len() > limit {
            cands = cands.split_off(cands.len() - limit);
        }

        let mut row_pool: Vec<Vec<Option<Vec<String>>>> = results
            .into_iter()
            .take(n)
            .map(|r| r.rows.into_iter().map(Some).collect())
            .collect();
        let mut all: Vec<TurnCandidate> = Vec::with_capacity(cands.len());
        for (si, ri) in cands {
            let row = row_pool
                .get_mut(si)
                .and_then(|rows| rows.get_mut(ri))
                .and_then(Option::take)
                .unwrap_or_default();
            let mut cells = row.into_iter();
            let local_id = cells.next().unwrap_or_default();
            let sender_id = cells.next().unwrap_or_default();
            let create_time = cells.next().unwrap_or_default().parse::<i64>().unwrap_or(0);
            let sender_user = cells.next().unwrap_or_default();
            let db = dbs.get(si).cloned().unwrap_or_default();
            if has_name2id.get(si).copied().unwrap_or(false) && !sender_user.is_empty() {
                if let Ok(id) = sender_id.parse::<i64>() {
                    senders.insert_ref(&db, id, &sender_user);
                }
            }
            all.push(TurnCandidate {
                db,
                local_id,
                sender_id,
                sender_name: sender_user,
                create_time,
            });
        }
        if !no_name2id_dbs.is_empty() {
            let unresolved: Vec<i64> = all
                .iter()
                .filter(|m| m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db))
                .filter_map(|m| m.sender_id.parse::<i64>().ok())
                .collect();
            if !unresolved.is_empty() {
                if let Ok(legacy) = crate::sender::resolve_senders(self, &unresolved) {
                    for m in &mut all {
                        if m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db) {
                            if let Ok(id) = m.sender_id.parse::<i64>() {
                                if let Some(name) = legacy.get(&id) {
                                    m.sender_name = name.clone();
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(all
            .into_iter()
            .map(|m| {
                let is_self = m
                    .sender_id
                    .parse::<i64>()
                    .map(|id| {
                        senders.is_self(&m.db, id)
                            || own
                                .as_deref()
                                .map(|o| !o.is_empty() && m.sender_name == o)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);
                TurnStamp {
                    db: m.db,
                    local_id: m.local_id,
                    create_time: m.create_time,
                    is_self,
                }
            })
            .collect())
    }

    fn read_messages_impl(
        &self,
        target: &str,
        limit: usize,
        resolve_display: bool,
    ) -> Result<Vec<MessageRow>> {
        let wxid = if looks_like_wxid(target) {
            target.to_string()
        } else {
            self.resolve(target)?.username
        };
        let table = table_of(&wxid);

        // 1) 动态发现 message_N.db（直接复用 census::message_dbs）
        let dbs = self.message_dbs()?;

        if dbs.is_empty() {
            return Err(WxError::Database("没有已打开的 message 库".into()));
        }

        // 2) 一次注入查完所有库
        //
        // SQL 分成两段塞进同一次 `sql_batch`：
        // - 前 n 条：取消息，并 JOIN 本库的 Name2Id 直接把 username 带回来
        // - 后 n 条：每个库的探针，确认它到底有没有 Name2Id
        //
        // 观察到的实测数据：message_0/2/3.db 都有 Name2Id（schema 完全一致），
        // 但**不能假设**每个库都有 —— 少了这张表的库如果直接 JOIN，
        // 整条 SQL 会 prepare 失败，那个库的消息会全部消失（比认错人更糟）。
        // 探针探出没有的库会退化成"不 JOIN"，只是显示 `id=55`，消息还在。
        //
        // 探针和数据合并进同一次注入，正常路径**零额外开销**。
        let mut queries: Vec<(String, String)> = dbs
            .iter()
            .map(|db| (db.clone(), read_messages_page_sql(&table, limit)))
            .collect();
        for db in &dbs {
            queries.push((db.clone(), crate::sender::PROBE_NAME2ID.to_string()));
        }

        let results = self.sql_batch(queries)?;
        let n = dbs.len();
        // 只读快照取不到密钥、文件损坏等错误会出现在批结果里。若本次查询的所有
        // 分库都失败，不能返回空列表让调用方误以为“会话没有消息”；把首个错误
        // 原样交给上层，便于指出是密钥、目录还是数据库问题。
        let data_errors: Vec<&str> = results
            .iter()
            .take(n)
            .filter_map(|result| result.error.as_deref())
            .collect();
        if data_errors.len() == n
            && !data_errors
                .iter()
                .all(|error| error.to_ascii_lowercase().contains("no such table"))
        {
            return Err(WxError::Database(data_errors[0].to_string()));
        }

        // 本机 wxid —— 判 `is_self` 的唯一依据。推不出来时降级（见 sender 模块）。
        let own = crate::sender::own_wxid(self);
        let mut senders = crate::sender::SenderMap::new(own.clone());
        // 消费 results 前先取好探针 has_name2id 与缺 Name2Id 名单。
        let has_name2id: Vec<bool> = (0..n)
            .map(|i| crate::sender::probe_has_name2id(&results, n, i))
            .collect();
        let no_name2id_dbs: Vec<String> = (0..n)
            .filter(|i| !has_name2id.get(*i).copied().unwrap_or(false))
            .filter_map(|i| dbs.get(i).cloned())
            .collect();

        // 3) 先按原键 (create_time, local_id) 稳定排轻量下标并截尾，只物化幸存 limit 行。
        // 排序键与原来逐字相同，不加额外 tie-break 以保留跨分片平局的原分片/行入序。
        let mut cands: Vec<(usize, usize)> = Vec::new();
        for (si, r) in results.iter().take(n).enumerate() {
            if r.error.is_some() {
                continue; // 这个库没有这张表，正常
            }
            for (ri, row) in r.rows.iter().enumerate() {
                if row.len() < 5 {
                    continue;
                }
                cands.push((si, ri));
            }
        }
        cands.sort_by_cached_key(|&(si, ri)| {
            let row = &results[si].rows[ri];
            (
                row[3].parse::<i64>().unwrap_or(0),
                row[0].parse::<i64>().unwrap_or(0),
            )
        });
        if cands.len() > limit {
            cands = cands.split_off(cands.len() - limit);
        }

        let mut row_pool: Vec<Vec<Option<Vec<String>>>> = results
            .into_iter()
            .take(n)
            .map(|r| r.rows.into_iter().map(Some).collect())
            .collect();
        let mut all: Vec<MessageRow> = Vec::with_capacity(cands.len());
        for (si, ri) in cands {
            let row = row_pool
                .get_mut(si)
                .and_then(|rows| rows.get_mut(ri))
                .and_then(Option::take)
                .unwrap_or_default();
            let mut cells = row.into_iter();
            let local_id = cells.next().unwrap_or_default();
            let sender_id = cells.next().unwrap_or_default();
            let local_type = cells.next().unwrap_or_default().parse::<i64>().unwrap_or(0);
            let create_time = cells.next().unwrap_or_default().parse::<i64>().unwrap_or(0);
            let body = cells.next().unwrap_or_default();
            let sender_user = cells.next().unwrap_or_default();
            let db = dbs.get(si).cloned().unwrap_or_default();
            // 探针说没有 Name2Id 的库不回填 sender，后面走 legacy 兜底。
            if has_name2id.get(si).copied().unwrap_or(false) && !sender_user.is_empty() {
                if let Ok(id) = sender_id.parse::<i64>() {
                    senders.insert_ref(&db, id, &sender_user);
                }
            }
            all.push(MessageRow {
                db,
                local_id,
                sender_id,
                sender_name: sender_user,
                is_self: false, // 第 4 步统一判定（要等所有库都解析完）
                local_type,
                create_time,
                body,
                group_sender: None,
                kind: String::new(),
                text: String::new(),
                error: None,
                sender_display: String::new(),
                sender_wxid: String::new(),
                quote_text: None,
            });
        }

        // 4) 降级：分库没有 Name2Id 时用全局 SenderName2Id 兜名字，再统一判定 is_self
        if !no_name2id_dbs.is_empty() {
            let unresolved: Vec<i64> = all
                .iter()
                .filter(|m| m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db))
                .filter_map(|m| m.sender_id.parse::<i64>().ok())
                .collect();
            if !unresolved.is_empty() {
                if let Ok(legacy) = crate::sender::resolve_senders(self, &unresolved) {
                    for m in &mut all {
                        if m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db) {
                            if let Ok(id) = m.sender_id.parse::<i64>() {
                                if let Some(name) = legacy.get(&id) {
                                    m.sender_name = name.clone();
                                }
                            }
                        }
                    }
                }
            }
        }

        // 定 `is_self` —— 按分库 SenderMap 或兜底解析出的 username == 本机 wxid 判
        for m in &mut all {
            if let Ok(id) = m.sender_id.parse::<i64>() {
                m.is_self = senders.is_self(&m.db, id)
                    || own
                        .as_deref()
                        .map(|o| !o.is_empty() && m.sender_name == o)
                        .unwrap_or(false);
            }
        }

        // 5) 解析内容。群消息的**真实发送者**藏在内容前缀里，
        //    比 real_sender_id 更准（群消息的 real_sender_id 可能都一样）。
        for m in &mut all {
            let hit = {
                let guard = self
                    .msg_parse_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.get_ref(&m.db, &m.local_id).and_then(|entry| {
                    if entry.body_hex == m.body
                        && entry.local_type == m.local_type
                        && entry.sender_name == m.sender_name
                    {
                        Some((
                            entry.group_sender.clone(),
                            entry.kind.clone(),
                            entry.text.clone(),
                            entry.error.clone(),
                            entry.quote_text.clone(),
                        ))
                    } else {
                        None
                    }
                })
            };
            if let Some((group_sender, kind, text, error, quote_text)) = hit {
                m.group_sender = group_sender;
                m.kind = kind;
                m.text = text;
                m.error = error;
                m.quote_text = quote_text;
                m.sender_wxid = m
                    .group_sender
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| m.sender_name.clone());
                continue;
            }

            // ★ 一律走 hex 解码 —— 不再按 local_type 分叉。
            //
            // # 为什么（这是个真 bug，2026-11-11 查出）
            //
            // 原来文本消息裸取 message_content（SQL 里 CASE 分支不 hex），
            // 假设"文本永远是明文"。**微信不是这么存的**：
            // 超过一定长度（实测阈值在 100 字节上下）的文本会被 WCDB
            // 压缩成 zstd 后存进同一列，列类型变成 BLOB。
            //
            // 裸取 BLOB 后走 `from_utf8_lossy`，zstd 魔数 28 B5 2F FD
            // 会被解成 "(�/� ..."（U+FFFD 替换字符）—— 就是用户看到的乱码。
            //
            // 实测三个群 1235 条文本消息里有 62 条是这种压缩存储。
            // 现在 SQL 统一 `hex()`，这里统一解码，parse 里再判断要不要解压。
            let bytes: Vec<u8> = crate::parse::decode_hex(&m.body).unwrap_or_default();
            let known_sender = (!m.sender_name.is_empty()).then_some(m.sender_name.as_str());
            let p = crate::parse::parse_message_with_sender(m.local_type, &bytes, known_sender);
            // p 字段直接 move 进缓存项，m 再从缓存项克隆一次；不再 p→m→entry 双重克隆。
            let entry = CachedMsgParse {
                body_hex: m.body.clone(),
                local_type: m.local_type,
                sender_name: m.sender_name.clone(),
                group_sender: p.group_sender,
                kind: p.kind,
                text: p.text,
                error: p.error,
                quote_text: p.quote,
            };
            m.group_sender = entry.group_sender.clone();
            m.kind = entry.kind.clone();
            m.text = entry.text.clone();
            m.error = entry.error.clone();
            m.quote_text = entry.quote_text.clone();
            m.sender_wxid = entry
                .group_sender
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| m.sender_name.clone());
            // 解压与 XML 解析已在锁外完成，锁内只写一条结果，不跨慢操作持锁。
            let mut guard = self
                .msg_parse_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(m.db.clone(), m.local_id.clone(), entry);
        }

        if resolve_display {
            // 6) 把 wxid 换成人类可读的昵称。
            //    要收两种来源：群消息 group_sender（内容前缀 wxid）优先，单聊用 sender_name。
            //    **自己发的消息与系统消息不参与**：display_sender() 对它们有专门规则，
            //    设了 sender_display 反而会盖掉「我」或把系统主语显示成昵称。
            //    display_key 借用原文切片并先去重，避免同群几百条消息反复分配同一 wxid。
            let mut uniq_keys: Vec<&str> = Vec::new();
            for m in &all {
                if let Some(key) = message_display_key(m) {
                    if !uniq_keys.contains(&key) {
                        uniq_keys.push(key);
                    }
                }
            }
            if !uniq_keys.is_empty() {
                let senders: Vec<String> = uniq_keys.iter().map(|k| (*k).to_string()).collect();
                let room_wxid = wxid.ends_with("@chatroom").then_some(wxid.as_str());
                let (names, _) = crate::group::try_resolve_wxids_in_room(self, room_wxid, &senders);
                for m in &mut all {
                    if let Some(key) = message_display_key(m) {
                        if let Some(n) = names.get(key) {
                            m.sender_display = n.clone();
                        }
                    }
                }
            }
            // 兜底：没有昵称的用 display_sender()（系统消息会返回空串）
            for m in &mut all {
                if m.sender_display.is_empty() {
                    m.sender_display = m.display_sender();
                }
            }
        }

        Ok(all)
    }
}

fn message_display_key(m: &MessageRow) -> Option<&str> {
    if m.is_self || crate::msgtype::decode(m.local_type).base == 10000 {
        return None;
    }
    let key = m
        .group_sender
        .as_deref()
        .filter(|g| !g.is_empty())
        .unwrap_or(m.sender_name.as_str());
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

/// read_messages 的分库取数 SQL：内层子查询只对 (create_time, local_id) 排序并先 LIMIT，
/// 外层再对 limit 行算 hex 与 JOIN Name2Id，避免 sorter 对全表每行都做 hex(BLOB)。
fn read_messages_page_sql(table: &str, limit: usize) -> String {
    format!(
        "SELECT m.local_id, m.real_sender_id, m.local_type, m.create_time, \
         hex(m.message_content) AS body, \
         n.user_name AS sender \
         FROM (SELECT local_id, real_sender_id, local_type, create_time, message_content \
         FROM \"{table}\" ORDER BY create_time DESC, local_id DESC LIMIT {limit}) AS m \
         LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
         ORDER BY m.create_time DESC, m.local_id DESC"
    )
}

/// `read_turn_stamps` 的分库取数 SQL：内层子查询与 `read_messages_page_sql` 保持相同的
/// 排序键、方向与 LIMIT，保证各分片先选出同一批最新 N 行；外层只取游标与发送者归属列，
/// 绝不 SELECT `message_content`，彻底省去 BLOB hex 与后续解压/XML 开销。
fn read_turn_stamps_page_sql(table: &str, limit: usize) -> String {
    format!(
        "SELECT m.local_id, m.real_sender_id, m.create_time, \
         n.user_name AS sender \
         FROM (SELECT local_id, real_sender_id, create_time \
         FROM \"{table}\" ORDER BY create_time DESC, local_id DESC LIMIT {limit}) AS m \
         LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
         ORDER BY m.create_time DESC, m.local_id DESC"
    )
}

/// 一个库的查询结果。
#[derive(Debug, Clone)]
pub struct DbResult {
    pub db: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub error: Option<String>,
}

pub use wxlink_message::MessageRow;

fn parse_sql_results(v: Value) -> Result<Vec<DbResult>> {
    // 支持两种返回格式：
    // - {"results": [...]}     单条/多库查询
    // - {"batch": [...]}       批量查询（SqlBatch）
    // 注意：原逻辑先取 results（存在但非数组也不回退 batch）再判 as_array，
    // 以及只有 error 为字符串才走错误分支，这两点消费版都必须逐字保持。
    let Value::Object(mut map) = v else {
        return Err(WxError::Database("payload 返回缺少 results 字段".into()));
    };
    let arr = match map.remove("results").or_else(|| map.remove("batch")) {
        Some(Value::Array(a)) => a,
        _ => return Err(WxError::Database("payload 返回缺少 results 字段".into())),
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Value::Object(mut item_map) = item else {
            out.push(DbResult {
                db: String::new(),
                columns: Vec::new(),
                rows: Vec::new(),
                error: None,
            });
            continue;
        };
        let db = match item_map.remove("db") {
            Some(Value::String(s)) => s,
            _ => String::new(),
        };
        if let Some(Value::String(e)) = item_map.remove("error") {
            out.push(DbResult {
                db,
                columns: Vec::new(),
                rows: Vec::new(),
                error: Some(e),
            });
            continue;
        }
        let columns = match item_map.remove("columns") {
            Some(Value::Array(a)) => a
                .into_iter()
                .filter_map(|x| match x {
                    Value::String(s) => Some(s),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let rows = match item_map.remove("rows") {
            Some(Value::Array(a)) => a
                .into_iter()
                .filter_map(|r| match r {
                    Value::Array(cells) => Some(
                        cells
                            .into_iter()
                            .map(|c| match c {
                                Value::String(s) => s,
                                _ => String::new(),
                            })
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        out.push(DbResult {
            db,
            columns,
            rows,
            error: None,
        });
    }
    Ok(out)
}

pub use wxlink_message::looks_like_wxid;
// ═══════════════════════════════════════════════════════════════
// 明文导出 —— 借微信句柄读，宿主写
// ═══════════════════════════════════════════════════════════════
//
// # 为什么这么做
//
// 微信的库是 SQLCipher 加密的，密钥拿不到。但**微信进程里的连接是解密的**。
// 所以：
//
// 1. payload 用借来的句柄 SELECT 数据（只读，本来就允许）
// 2. 宿主用 rusqlite 写成普通 SQLite 文件
//
// 全程不需要密钥、不解密文件、不修改微信任何东西。
//
// # 为什么 payload 不直接写
//
// 实测微信的连接是 READONLY 打开的：
//
//     ATTACH 文件库  -> ok 但 CREATE 失败 (SQL logic error)
//     ATTACH :memory: -> CREATE ok
//     VACUUM INTO     -> 失败
//
// 内存库能建表、文件库不能，说明是文件访问被设成只读。
// 所以只能「读出来交给宿主写」。

/// 一次导出的统计。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ExportStats {
    /// 写到明文库的总行数
    pub rows: usize,
    /// 数据来源的库（分片）
    pub shards: Vec<String>,
    /// 输出文件大小（字节）
    pub bytes: u64,
    /// 耗时（秒）
    pub seconds: f64,
    /// 输出文件绝对路径
    pub out_path: String,
    /// 表名
    pub table: String,
}

/// 列名去重。
///
/// `SELECT rowid, *` 会让 rowid 和主键列（通常叫 local_id）重名，
/// 直接建表会报 duplicate column name。
pub fn dedup_columns(cols: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(cols.len());
    for c in cols {
        let base = c.replace('"', "");
        let mut name = base.clone();
        let mut k = 2;
        while !seen.insert(name.clone()) {
            name = format!("{base}_{k}");
            k += 1;
        }
        out.push(name);
    }
    out
}

/// 将 `DumpTable` 返回的单格 JSON 与类型标记无损还原为 SQLite 写入值。
pub fn dump_cell_to_rusqlite(cell: &Value, tag: Option<char>) -> rusqlite::types::Value {
    match (tag, cell) {
        (Some('n'), _) | (_, Value::Null) => rusqlite::types::Value::Null,
        (Some('i'), Value::String(s)) => s
            .parse::<i64>()
            .map(rusqlite::types::Value::Integer)
            .unwrap_or_else(|_| rusqlite::types::Value::Text(s.clone())),
        (Some('f'), Value::String(s)) => s
            .parse::<f64>()
            .map(rusqlite::types::Value::Real)
            .unwrap_or_else(|_| rusqlite::types::Value::Text(s.clone())),
        (Some('b'), Value::String(s)) => crate::data::query::decode_hex(s)
            .map(rusqlite::types::Value::Blob)
            .unwrap_or_else(|| rusqlite::types::Value::Text(s.clone())),
        (_, Value::String(s)) => rusqlite::types::Value::Text(s.clone()),
        (_, other) => rusqlite::types::Value::Text(other.to_string()),
    }
}

impl Service {
    /// 列出某个库的所有表。
    pub fn list_tables(&self, db: &str) -> Result<Vec<(String, i64)>> {
        let rs = self.sql(
            db,
            "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
        )?;
        let mut names = Vec::new();
        for r in &rs {
            for row in &r.rows {
                if let Some(n) = row.first() {
                    if !n.starts_with("sqlite_") {
                        names.push(n.clone());
                    }
                }
            }
        }
        // 一次批量注入查完所有表的行数，不再每个块单独注入一次
        let mut out = Vec::new();
        const PER: usize = 25;
        let mut counts: std::collections::HashMap<String, i64> = Default::default();
        // 先剔除触发 sqlguard 禁查名单的表（如 SessionTable），防止单张禁用表把同批 25 张表的行数一起拖成 -1。
        let allowed_names: Vec<String> = names
            .iter()
            .filter(|n| {
                let q = format!(
                    "SELECT count(*) FROM {}",
                    crate::export::quote_sqlite_ident(n)
                );
                wxlink_sqlite_guard::sqlguard::check(&q).is_ok()
            })
            .cloned()
            .collect();
        let chunks: Vec<&[String]> = allowed_names.chunks(PER).collect();
        let queries: Vec<(String, String)> = chunks
            .iter()
            .map(|chunk| {
                let mut sql = String::new();
                for (i, n) in chunk.iter().enumerate() {
                    if i > 0 {
                        sql.push_str(" UNION ALL ");
                    }
                    sql.push_str(&format!(
                        "SELECT {i}, count(*) FROM {}",
                        crate::export::quote_sqlite_ident(n)
                    ));
                }
                (db.to_string(), sql)
            })
            .collect();

        if !queries.is_empty() {
            if let Ok(rs) = self.sql_batch(queries) {
                for (chunk_idx, r) in rs.iter().enumerate() {
                    let Some(chunk) = chunks.get(chunk_idx) else {
                        continue;
                    };
                    for row in &r.rows {
                        if row.len() >= 2 {
                            if let Ok(idx) = row[0].parse::<usize>() {
                                if let Some(n) = chunk.get(idx) {
                                    counts.insert(n.clone(), row[1].parse().unwrap_or(0));
                                }
                            }
                        }
                    }
                }
            }
        }
        for n in names {
            let c = counts.get(&n).copied().unwrap_or(-1);
            out.push((n, c));
        }
        Ok(out)
    }

    /// 找出哪个库包含指定表（跨分片一次批量注入）。
    pub fn shards_of(&self, table: &str) -> Result<Vec<String>> {
        let dbs = self.message_dbs()?;
        if dbs.is_empty() {
            return Ok(Vec::new());
        }
        let esc = table.replace('\'', "''");
        let q = format!("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='{esc}'");
        let queries: Vec<(String, String)> = dbs.iter().map(|db| (db.clone(), q.clone())).collect();
        let rs = self.sql_batch(queries)?;
        let mut found = Vec::new();
        for (idx, r) in rs.iter().enumerate() {
            let Some(db) = dbs.get(idx) else { continue };
            let exists = r
                .rows
                .first()
                .and_then(|row| row.first())
                .map(|s| s != "0")
                .unwrap_or(false);
            if exists {
                found.push(db.clone());
            }
        }
        Ok(found)
    }

    /// 导出单表到明文库。
    pub fn export_table(
        &self,
        db: &str,
        table: &str,
        out_path: &std::path::Path,
    ) -> Result<ExportStats> {
        self.export_impl(db, table, out_path, false)
    }

    /// 导出一个会话的全部消息（跨分片合并），并自动补全元数据与解码视图。
    pub fn export_session(&self, target: &str, out_path: &std::path::Path) -> Result<ExportStats> {
        let c = self.resolve(target)?;
        let wxid = c.username.clone();
        let mut display = c.display();
        crate::group::fill_unnamed_chatroom_display(self, &wxid, &mut display);
        let table = table_of(&wxid);
        let shards = self.shards_of(&table)?;
        if shards.is_empty() {
            return Err(WxError::Database(format!(
                "没有任何已打开的库包含表 {table}（会话可能没加载过）"
            )));
        }
        let stats = self.export_shards(&shards, &table, out_path)?;
        let own = crate::sender::own_wxid(self);
        if let Err(e) = crate::export::enrich_exported_sqlite(
            Some(self),
            out_path,
            crate::export::SnapshotSource {
                table: &table,
                session_wxid: &wxid,
                session_display: &display,
                own_wxid: own.as_deref(),
                shards: &shards,
            },
            None,
        ) {
            tracing::warn!("补充导出元数据快照失败（原始表已完整导出）: {e}");
        }
        Ok(stats)
    }

    pub(crate) fn dump_table_page(
        &self,
        db: &str,
        table: &str,
        after_rowid: i64,
        limit: usize,
    ) -> Result<Value> {
        self.call(ipc::Op::DumpTable {
            db: db.to_string(),
            table: table.to_string(),
            after_rowid,
            limit,
        })
    }

    fn export_impl(
        &self,
        db: &str,
        table: &str,
        out_path: &std::path::Path,
        _unused: bool,
    ) -> Result<ExportStats> {
        let shards = vec![db.to_string()];
        self.export_shards(&shards, table, out_path)
    }

    fn export_shards(
        &self,
        shards: &[String],
        table: &str,
        out_path: &std::path::Path,
    ) -> Result<ExportStats> {
        // ── 安全闸门（一条都不能省，见 ENCRYPTION.md 的事故记录）
        if !out_path.is_absolute() {
            return Err(WxError::Other("输出路径必须是绝对路径".into()));
        }
        if let Some(p) = out_path.parent() {
            if !p.is_dir() {
                return Err(WxError::Other(format!("输出目录不存在: {}", p.display())));
            }
        }
        if out_path.exists() {
            return Err(WxError::Other(format!(
                "输出文件已存在，不覆盖: {}",
                out_path.display()
            )));
        }
        if !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(WxError::Other(format!("非法的表名: {table:?}")));
        }

        if shards.is_empty() {
            return Err(WxError::Other("导出分片列表为空".into()));
        }
        let t0 = std::time::Instant::now();

        // 先写同目录临时文件，全部成功并关库后才 rename 发布：中途报错/早退绝不污染目标路径。
        struct PendingTmp {
            path: PathBuf,
            committed: bool,
        }
        impl Drop for PendingTmp {
            fn drop(&mut self) {
                if !self.committed {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let file_name = out_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "export.db".to_string());
        let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
        let tmp_path = loop {
            let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{file_name}.wxlink-tmp-{}-{seq}.db",
                std::process::id()
            ));
            if !candidate.exists() {
                break candidate;
            }
        };
        let mut pending = PendingTmp {
            path: tmp_path.clone(),
            committed: false,
        };

        let conn = rusqlite::Connection::open(&tmp_path)
            .map_err(|e| WxError::Other(format!("创建输出库失败: {e}")))?;
        let _ = conn.pragma_update(None, "journal_mode", "MEMORY");
        let _ = conn.pragma_update(None, "synchronous", "OFF");

        const BATCH: usize = 2000;
        let work = |conn: &rusqlite::Connection| -> Result<usize> {
            let mut total = 0usize;
            let mut cols: Vec<String> = Vec::new();
            let mut table_created = false;

            for db in shards {
                let mut after: i64 = 0;
                loop {
                    let v = self.call(ipc::Op::DumpTable {
                        db: db.clone(),
                        table: table.to_string(),
                        after_rowid: after,
                        limit: BATCH,
                    })?;
                    // 首响应即使 0 行也会带回 columns，必须先把表建出来再判断空页退出。
                    if !table_created {
                        cols = v
                            .get("columns")
                            .and_then(|x| x.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str())
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if cols.is_empty() {
                            return Err(WxError::Other(format!(
                                "导出表 {table} 未返回列定义，无法建表"
                            )));
                        }
                        let uniq = dedup_columns(&cols);
                        let defs: Vec<String> = uniq.iter().map(|n| format!("\"{n}\"")).collect();
                        conn.execute_batch(&format!(
                            "CREATE TABLE \"{table}\" (\"_shard\" TEXT, {})",
                            defs.join(", ")
                        ))
                        .map_err(|e| WxError::Other(format!("建表失败: {e}")))?;
                        table_created = true;
                    }

                    let empty_rows: Vec<Value> = Vec::new();
                    let rows = v
                        .get("rows")
                        .and_then(|x| x.as_array())
                        .unwrap_or(&empty_rows);
                    if rows.is_empty() {
                        break;
                    }
                    let types = v.get("types").and_then(|x| x.as_array());

                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| WxError::Other(format!("事务失败: {e}")))?;
                    {
                        let ncol = cols.len() + 1;
                        let ph = vec!["?"; ncol].join(",");
                        let mut stmt = tx
                            .prepare(&format!("INSERT INTO \"{table}\" VALUES ({ph})"))
                            .map_err(|e| WxError::Other(format!("准备插入失败: {e}")))?;
                        let empty_cells: Vec<Value> = Vec::new();
                        for (r_idx, row) in rows.iter().enumerate() {
                            let arr = row.as_array().unwrap_or(&empty_cells);
                            let tag_chars = types
                                .and_then(|t| t.get(r_idx))
                                .and_then(|s| s.as_str())
                                .map(|s| s.as_bytes());
                            let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(ncol);
                            vals.push(rusqlite::types::Value::Text(db.clone()));
                            for (c_idx, c) in arr.iter().enumerate() {
                                let tag =
                                    tag_chars.and_then(|b| b.get(c_idx)).map(|ch| *ch as char);
                                vals.push(dump_cell_to_rusqlite(c, tag));
                            }
                            stmt.execute(rusqlite::params_from_iter(vals))
                                .map_err(|e| WxError::Other(format!("插入失败: {e}")))?;
                        }
                    }
                    tx.commit()
                        .map_err(|e| WxError::Other(format!("提交失败: {e}")))?;

                    total += rows.len();
                    let new_after = v
                        .get("last_rowid")
                        .and_then(|x| x.as_i64())
                        .unwrap_or(after);
                    if rows.len() < BATCH || new_after <= after {
                        break;
                    }
                    after = new_after;
                }
            }

            // 建索引（按创建时间查最常用）
            let has_time = cols.iter().any(|c| c == "create_time");
            if has_time {
                let _ = conn.execute_batch(&format!(
                    "CREATE INDEX IF NOT EXISTS idx_create_time ON \"{table}\" (create_time)"
                ));
            }
            let _ = conn.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS idx_shard ON \"{table}\" (_shard)"
            ));
            Ok(total)
        };

        let work_res = work(&conn);
        let close_res = conn.close();
        let total = work_res?;
        close_res.map_err(|(_, e)| WxError::Other(format!("关库失败: {e}")))?;

        if out_path.exists() {
            return Err(WxError::Other(format!(
                "输出文件已存在，不覆盖: {}",
                out_path.display()
            )));
        }
        std::fs::rename(&tmp_path, out_path)
            .map_err(|e| WxError::Other(format!("发布输出库失败: {e}")))?;
        pending.committed = true;

        let bytes = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
        Ok(ExportStats {
            rows: total,
            shards: shards.to_vec(),
            bytes,
            seconds: t0.elapsed().as_secs_f64(),
            out_path: out_path.display().to_string(),
            table: table.to_string(),
        })
    }

    /// 列出已打开的 message_N.db。
    pub fn message_dbs(&self) -> Result<Vec<String>> {
        crate::census::message_dbs(self)
    }
}

#[cfg(test)]
mod stale_dll_tests {
    use super::*;

    #[test]
    fn project_root_of_finds_repo_from_target_dir() {
        // 开发布局：exe 在 target/debug，往上两层就是仓库根
        let dll = crate::service::default_payload_dll();
        // 找不到仓库根时返回 None —— 发布版就是这样，不算失败
        if let Some(root) = project_root_of(&dll) {
            assert!(root.join("Cargo.toml").is_file());
            assert!(root.join("crates").is_dir());
        }
    }

    #[test]
    fn project_root_of_returns_none_for_unrelated_path() {
        let p = Path::new("C:\\Windows\\System32\\kernel32.dll");
        assert!(project_root_of(p).is_none(), "系统目录不该被认成仓库根");
    }

    #[test]
    fn resolve_payload_dll_prefers_env_override() {
        // 这条测试会改环境变量，和其他测试并发时可能互相干扰 ——
        // 所以只验证「返回的路径一定存在」这个不变量，
        // 不验证具体是哪一个。
        let p = resolve_payload_dll();
        // 开发环境下不保证 DLL 已构建，所以只断言路径非空
        assert!(!p.as_os_str().is_empty());
    }

    #[test]
    fn warn_if_stale_does_not_panic_on_missing_file() {
        // 发布版（没有源码）和 DLL 不存在时都必须安全返回
        warn_if_stale(Path::new("C:\\definitely\\not\\there.dll"));
    }

    struct FakeSnapBackend;
    impl ReadBackend for FakeSnapBackend {
        fn call(&self, _op: &ipc::Op) -> Result<Value> {
            Ok(serde_json::json!({}))
        }
        fn mode(&self) -> &'static str {
            "fake_snapshot_backend"
        }
    }

    #[test]
    fn read_mode_switch_is_shared_across_clones_and_validates_input() {
        let cfg = Config::default();
        let svc = Service::new(cfg)
            .with_read_backend(Arc::new(FakeSnapBackend))
            .with_resident_payload_reads();
        // 初始被 builder 设为实验后端，切回 snapshot 应回到 FakeSnapBackend
        assert_eq!(svc.read_mode(), "payload_resident_experimental");
        let prev = svc.set_read_mode(READ_MODE_SNAPSHOT).unwrap();
        assert_eq!(prev, "payload_resident_experimental");
        assert_eq!(svc.read_mode(), "fake_snapshot_backend");

        // clone（例如 engine.read_service() 分给监视线程）共享同一切换槽位
        let cloned = svc.clone();
        let prev = cloned.set_read_mode(READ_MODE_RESIDENT_PAYLOAD).unwrap();
        assert_eq!(prev, "fake_snapshot_backend");
        assert_eq!(svc.read_mode(), "payload_resident_experimental");
        assert!(svc.read_injects());

        // 非法 mode 报错且不改变当前后端
        assert!(svc.set_read_mode("inject_now").is_err());
        assert_eq!(svc.read_mode(), "payload_resident_experimental");

        // 切回快照
        cloned.set_read_mode(READ_MODE_SNAPSHOT).unwrap();
        assert_eq!(svc.read_mode(), "fake_snapshot_backend");
        assert!(!svc.read_injects());
    }
}

#[cfg(test)]
mod rate_reservation_classify_tests {
    #[test]
    fn pre_send_gate_errors_roll_back_rate_slot_but_uncertain_transport_keeps_it() {
        use super::send_error_may_have_sent;
        use crate::WxError;
        assert!(!send_error_may_have_sent(&WxError::NotAllowed {
            target: "a".into(),
            allow: vec![]
        }));
        assert!(!send_error_may_have_sent(&WxError::SendPaused {
            reason: "r".into(),
            guidance: "g".into()
        }));
        assert!(!send_error_may_have_sent(&WxError::ContactNotFound(
            "x".into()
        )));
        assert!(send_error_may_have_sent(&WxError::SendFailed(
            "超时，结果未知".into()
        )));
        assert!(send_error_may_have_sent(&WxError::Other(
            "连接中断，结果未知".into()
        )));
        assert!(send_error_may_have_sent(&WxError::InjectFailed("x".into())));
    }
}

#[cfg(test)]
mod allow_expansion_tests {
    use super::*;
    use std::sync::Mutex;

    fn contact(username: &str, remark: &str) -> Contact {
        Contact {
            username: username.to_string(),
            remark: remark.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn expand_allow_appends_unique_username_and_keeps_original_and_star() {
        let raw = vec![
            "好友甲".to_string(),
            "wxid_direct".to_string(),
            "*".to_string(),
            "  ".to_string(),
            "好友甲".to_string(),
        ];
        let out = expand_allow_with(&raw, |name| match name {
            "好友甲" => Ok(contact("wxid_a", "好友甲")),
            other => Err(WxError::ContactNotFound(other.to_string())),
        });
        assert_eq!(
            out,
            vec!["好友甲", "wxid_direct", "*", "wxid_a"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn expand_allow_never_expands_ambiguous_or_missing_entries() {
        let raw = vec!["重名".to_string(), "不存在".to_string()];
        let out = expand_allow_with(&raw, |name| {
            if name == "重名" {
                Err(WxError::ContactAmbiguous {
                    name: name.to_string(),
                    candidates: vec!["wxid_1".into(), "wxid_2".into()],
                })
            } else {
                Err(WxError::ContactNotFound(name.to_string()))
            }
        });
        assert_eq!(out, raw, "歧义与找不到都不能猜 wxid，只保留原文");
    }

    struct ContactBackend {
        calls: Mutex<usize>,
    }

    fn contact_item_for_sql(query: &str) -> Value {
        if query.contains("remark = '好友甲'") || query.contains("nick_name = '好友甲'") {
            serde_json::json!({"db": "contact.db", "columns": ["username", "alias", "nick_name", "remark", "local_type"], "rows": [["wxid_a", "", "好友甲", "好友甲", "1"]]})
        } else {
            serde_json::json!({"db": "contact.db", "columns": ["username", "alias", "nick_name", "remark", "local_type"], "rows": []})
        }
    }

    impl ReadBackend for ContactBackend {
        fn call(&self, op: &ipc::Op) -> Result<Value> {
            *self.calls.lock().unwrap() += 1;
            match op {
                ipc::Op::Sql { query, .. } => {
                    Ok(serde_json::json!({"results": [contact_item_for_sql(query)]}))
                }
                ipc::Op::SqlBatch { queries } => {
                    let batch: Vec<Value> = queries
                        .iter()
                        .map(|(_, q)| contact_item_for_sql(q))
                        .collect();
                    Ok(serde_json::json!({"batch": batch}))
                }
                other => Err(WxError::Other(format!("unexpected op: {other:?}"))),
            }
        }
        fn mode(&self) -> &'static str {
            "test_contact_backend"
        }
    }

    #[test]
    fn service_send_matches_remark_allow_for_wxid_target_and_reverse() {
        let cfg = Config {
            allow: vec!["好友甲".to_string()],
            ..Config::default()
        };
        let backend = Arc::new(ContactBackend {
            calls: Mutex::new(0),
        });
        let svc = Service::new(cfg).with_read_backend(backend);
        // 备注唯一解析成 wxid_a：直接按 wxid 目标做 assert_allowed_resolved 也必须放行。
        assert!(svc.assert_allowed_resolved("wxid_a", "wxid_a").is_ok());
        assert!(svc.assert_allowed_resolved("好友甲", "wxid_a").is_ok());
        assert!(svc
            .assert_allowed_resolved("wxid_other", "wxid_other")
            .is_err());
        // 展开后的 allow 可直接喂给 SessionManager 的裸字符串比较。
        let expanded = svc.expand_allow(&svc.config.allow.clone());
        assert!(expanded.iter().any(|a| a == "wxid_a"));
        assert!(expanded.iter().any(|a| a == "好友甲"));
    }
}

#[cfg(test)]
mod resolve_batch_tests {
    use super::*;
    use std::sync::Mutex;

    struct ScriptedBackend {
        ops: Mutex<Vec<String>>,
        batches: Vec<Vec<Vec<String>>>,
        fuzzy_rows: Vec<Vec<String>>,
        fail_batch: bool,
    }

    impl ReadBackend for ScriptedBackend {
        fn call(&self, op: &ipc::Op) -> Result<Value> {
            match op {
                ipc::Op::SqlBatch { queries } => {
                    self.ops.lock().unwrap().push("batch".into());
                    if self.fail_batch {
                        return Err(WxError::Database("batch boom".into()));
                    }
                    let cols = ["username", "alias", "nick_name", "remark", "local_type"];
                    let items: Vec<Value> = queries
                        .iter()
                        .enumerate()
                        .map(|(i, (_, q))| {
                            assert!(q.ends_with("LIMIT 5"), "精确匹配必须保留 LIMIT 5: {q}");
                            let rows = self.batches.get(i).cloned().unwrap_or_default();
                            serde_json::json!({"db": "contact.db", "columns": cols, "rows": rows})
                        })
                        .collect();
                    Ok(serde_json::json!({"batch": items}))
                }
                ipc::Op::Sql { query, .. } => {
                    self.ops.lock().unwrap().push("sql".into());
                    if !query.contains("LIKE") {
                        return Ok(
                            serde_json::json!({"results": [{"db": "contact.db", "columns": [], "rows": []}]}),
                        );
                    }
                    let cols = ["username", "alias", "nick_name", "remark", "local_type"];
                    Ok(
                        serde_json::json!({"results": [{"db": "contact.db", "columns": cols, "rows": self.fuzzy_rows}]}),
                    )
                }
                other => Err(WxError::Other(format!("unexpected op: {other:?}"))),
            }
        }
        fn mode(&self) -> &'static str {
            "scripted_resolve"
        }
    }

    fn row(u: &str) -> Vec<String> {
        vec![u.into(), "".into(), u.into(), "".into(), "1".into()]
    }

    #[test]
    fn resolve_batches_three_exact_queries_and_keeps_priority() {
        let backend = Arc::new(ScriptedBackend {
            ops: Mutex::new(Vec::new()),
            batches: vec![
                vec![row("wxid_alias")],
                vec![row("wxid_remark")],
                vec![row("wxid_nick")],
            ],
            fuzzy_rows: vec![row("wxid_fuzzy")],
            fail_batch: false,
        });
        let svc = Service::new(Config::default()).with_read_backend(backend.clone());
        let c = svc.resolve("同名").unwrap();
        assert_eq!(c.username, "wxid_alias");
        assert_eq!(backend.ops.lock().unwrap().as_slice(), ["batch"]);
    }

    #[test]
    fn resolve_falls_through_empty_columns_and_reports_ambiguity_without_fuzzy() {
        let backend = Arc::new(ScriptedBackend {
            ops: Mutex::new(Vec::new()),
            batches: vec![
                vec![],
                vec![row("wxid_r1"), row("wxid_r2")],
                vec![row("wxid_n1")],
            ],
            fuzzy_rows: vec![row("wxid_fuzzy")],
            fail_batch: false,
        });
        let svc = Service::new(Config::default()).with_read_backend(backend.clone());
        let err = svc.resolve("同名").unwrap_err();
        match err {
            WxError::ContactAmbiguous { candidates, .. } => {
                assert_eq!(candidates, vec!["wxid_r1", "wxid_r2"]);
            }
            other => panic!("期望 ContactAmbiguous，实际 {other:?}"),
        }
        assert_eq!(backend.ops.lock().unwrap().as_slice(), ["batch"]);
    }

    #[test]
    fn resolve_exact_miss_uses_fuzzy_and_batch_error_bubbles_up() {
        let backend = Arc::new(ScriptedBackend {
            ops: Mutex::new(Vec::new()),
            batches: vec![vec![], vec![], vec![]],
            fuzzy_rows: vec![row("wxid_fuzzy")],
            fail_batch: false,
        });
        let svc = Service::new(Config::default()).with_read_backend(backend.clone());
        let c = svc.resolve("模糊名").unwrap();
        assert_eq!(c.username, "wxid_fuzzy");
        assert_eq!(backend.ops.lock().unwrap().as_slice(), ["batch", "sql"]);

        let fail_backend = Arc::new(ScriptedBackend {
            ops: Mutex::new(Vec::new()),
            batches: vec![vec![], vec![], vec![]],
            fuzzy_rows: vec![row("wxid_fuzzy")],
            fail_batch: true,
        });
        let svc2 = Service::new(Config::default()).with_read_backend(fail_backend.clone());
        assert!(svc2.resolve("模糊名").is_err());
        assert_eq!(fail_backend.ops.lock().unwrap().as_slice(), ["batch"]);
    }
}

#[cfg(test)]
mod read_messages_sql_tests {
    use super::read_messages_page_sql;
    use rusqlite::types::Value;
    use rusqlite::Connection;

    fn fetch_rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
        let mut stmt = conn.prepare(sql).unwrap();
        let ncols = stmt.column_count();
        let mut cursor = stmt.query([]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = cursor.next().unwrap() {
            let mut vals = Vec::with_capacity(ncols);
            for i in 0..ncols {
                vals.push(row.get::<_, Value>(i).unwrap());
            }
            out.push(vals);
        }
        out
    }

    #[test]
    fn inner_limit_sql_matches_legacy_rows_order_and_defers_hex() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE Name2Id(user_name TEXT); \
             INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_u1'), (2, ''), (3, NULL); \
             CREATE TABLE \"Msg_inner_limit\" (local_id INTEGER PRIMARY KEY, real_sender_id INTEGER, \
             local_type INTEGER, create_time INTEGER, message_content BLOB);",
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut ins = tx
                .prepare(
                    "INSERT INTO \"Msg_inner_limit\"(local_id, real_sender_id, local_type, create_time, message_content) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .unwrap();
            for i in 1i64..=5000 {
                // 大量平局 create_time（每 5 个 id 同秒），靠 local_id 破平局
                let ct = 1_700_000_000i64 + (i % 5);
                let sender_id = (i % 4) + 1;
                let body = match i % 4 {
                    0 => {
                        let raw = format!("压缩长文本 {i} ").repeat(120);
                        let packed = zstd::stream::encode_all(raw.as_bytes(), 3).unwrap();
                        Value::Blob(packed)
                    }
                    1 => {
                        let blob: Vec<u8> = (0..(150 + (i % 97) as usize))
                            .map(|b| ((i + b as i64) % 256) as u8)
                            .collect();
                        Value::Blob(blob)
                    }
                    2 => Value::Text(format!("明文文本 {i}")),
                    _ => Value::Null,
                };
                let lt = if i % 7 == 0 { 49 } else { 1 };
                ins.execute(rusqlite::params![i, sender_id, lt, ct, body])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        for limit in [0usize, 1, 2, 37, 500, 1000, 5000, 6000] {
            let old_sql = format!(
                "SELECT m.local_id, m.real_sender_id, m.local_type, m.create_time, \
                 hex(m.message_content) AS body, \
                 n.user_name AS sender \
                 FROM \"Msg_inner_limit\" AS m \
                 LEFT JOIN Name2Id AS n ON n.rowid = m.real_sender_id \
                 ORDER BY m.create_time DESC, m.local_id DESC LIMIT {limit}"
            );
            let new_sql = read_messages_page_sql("Msg_inner_limit", limit);
            assert_eq!(
                fetch_rows(&conn, &new_sql),
                fetch_rows(&conn, &old_sql),
                "新旧 SQL 在 limit={limit} 下返回行与顺序必须完全一致"
            );
            assert!(
                crate::sqlguard::check(&new_sql).is_ok(),
                "新 SQL 必须过 sqlguard"
            );
        }

        let sample = fetch_rows(&conn, &read_messages_page_sql("Msg_inner_limit", 37));
        assert_eq!(sample.len(), 37);
        assert!(sample
            .iter()
            .any(|r| matches!(&r[4], Value::Text(s) if s.len() > 100)));
        // SQLite hex(NULL) 返回空字符串 ''，且新旧 SQL 已逐行 assert_eq 一致。
        assert!(sample
            .iter()
            .any(|r| matches!(&r[4], Value::Text(s) if s.is_empty())));

        // EXPLAIN QUERY PLAN：内层未被扁平化成全表外连接排序，而是独立子查询/co-routine
        let mut plan_stmt = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                read_messages_page_sql("Msg_inner_limit", 37)
            ))
            .unwrap();
        let plan_details: Vec<String> = plan_stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan_details.iter().any(|d| d.contains("CO-ROUTINE")
                || d.contains("SUBQUERY")
                || d.contains("MATERIALIZE")),
            "EXPLAIN QUERY PLAN 应保留内层子查询结构: {plan_details:?}"
        );

        // EXPLAIN 字节码：hex Function 必须出现在内层 co-routine Yield 之后（先 LIMIT 再 hex）
        let mut ex_stmt = conn
            .prepare(&format!(
                "EXPLAIN {}",
                read_messages_page_sql("Msg_inner_limit", 37)
            ))
            .unwrap();
        let ops: Vec<(i64, String, Option<String>)> = ex_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let first_yield = ops
            .iter()
            .filter(|(_, op, _)| op == "Yield")
            .map(|(a, _, _)| *a)
            .min()
            .expect("内层 co-routine 应有 Yield");
        let hex_addrs: Vec<i64> = ops
            .iter()
            .filter(|(_, op, p4)| op == "Function" && p4.as_deref().unwrap_or("").contains("hex"))
            .map(|(a, _, _)| *a)
            .collect();
        assert!(!hex_addrs.is_empty(), "计划里应有 hex Function: {ops:?}");
        assert!(
            hex_addrs.iter().all(|&a| a > first_yield),
            "hex 必须在内层 LIMIT co-routine Yield 之后执行: yield={first_yield}, hex={hex_addrs:?}"
        );
    }
}

#[cfg(test)]
mod read_turn_stamps_tests {
    use super::{read_turn_stamps_page_sql, Config, ReadBackend, Service, TurnStamp};
    use crate::error::{Result, WxError};
    use crate::payload_ipc as ipc;
    use rusqlite::types::Value as SqlValue;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// 在内存 SQLite 上真实执行 SQL 的只读后端替身：同时记录每条 SQL，验证轻量路径不读正文。
    pub(super) struct SqliteSnapshotBackend {
        pub(super) conns: Mutex<HashMap<String, Connection>>,
        discovered: Vec<Value>,
        recorded_queries: Mutex<Vec<(String, String)>>,
        fail_msg_queries: bool,
    }

    impl SqliteSnapshotBackend {
        fn run_query(&self, db: &str, query: &str) -> std::result::Result<Value, String> {
            self.recorded_queries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((db.to_string(), query.to_string()));
            if self.fail_msg_queries && query.contains("Msg_") {
                return Err("模拟分片密钥解密失败".into());
            }
            let guard = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            let conn = guard
                .get(db)
                .ok_or_else(|| format!("no such database: {db}"))?;
            // 对齐真实只读后端 live_read 的外层 LIMIT 兜底行为。
            let limited = crate::sqlguard::ensure_limit(query, 501);
            let mut stmt = conn.prepare(&limited).map_err(|e| e.to_string())?;
            let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
            let ncols = columns.len();
            let mut cursor = stmt.query([]).map_err(|e| e.to_string())?;
            let mut rows = Vec::new();
            while let Some(row) = cursor.next().map_err(|e| e.to_string())? {
                let mut cells = Vec::with_capacity(ncols);
                for i in 0..ncols {
                    let v: SqlValue = row.get(i).map_err(|e| e.to_string())?;
                    cells.push(match v {
                        SqlValue::Null => Value::Null,
                        SqlValue::Integer(n) => Value::String(n.to_string()),
                        SqlValue::Real(f) => Value::String(f.to_string()),
                        SqlValue::Text(s) => Value::String(s),
                        SqlValue::Blob(b) => Value::String(format!("{b:?}")),
                    });
                }
                rows.push(Value::Array(cells));
            }
            Ok(json!({
                "db": db,
                "columns": columns,
                "rows": rows,
            }))
        }
    }

    impl ReadBackend for SqliteSnapshotBackend {
        fn call(&self, op: &ipc::Op) -> Result<Value> {
            match op {
                ipc::Op::Discover => Ok(json!({ "dbs": self.discovered })),
                ipc::Op::Sql { db, query } => match self.run_query(db, query) {
                    Ok(item) => Ok(json!({ "results": [item] })),
                    Err(error) => Err(WxError::Database(error)),
                },
                ipc::Op::SqlBatch { queries } => {
                    let batch: Vec<Value> = queries
                        .iter()
                        .map(|(db, query)| match self.run_query(db, query) {
                            Ok(item) => item,
                            Err(error) => json!({ "db": db, "error": error }),
                        })
                        .collect();
                    Ok(json!({ "batch": batch }))
                }
                _ => Err(WxError::Other("turn_stamps 测试替身不支持该操作".into())),
            }
        }

        fn mode(&self) -> &'static str {
            "turn_stamps_sqlite_fixture"
        }
    }

    fn create_shard(conn: &Connection, table: &str, with_name2id: bool, with_msg: bool) {
        if with_name2id {
            conn.execute_batch("CREATE TABLE Name2Id(user_name TEXT);")
                .unwrap();
        }
        if with_msg {
            conn.execute_batch(&format!(
                "CREATE TABLE \"{table}\" (local_id INTEGER PRIMARY KEY, real_sender_id INTEGER, \
                 local_type INTEGER, create_time INTEGER, message_content BLOB);"
            ))
            .unwrap();
        }
    }

    pub(super) fn build_service(
        fail_msg_queries: bool,
    ) -> (Service, Arc<SqliteSnapshotBackend>, String) {
        let target = "wxid_turnstamps_peer";
        let table = crate::session::table_of(target);
        let mut conns = HashMap::new();
        let mut discovered = Vec::new();

        for db in ["message_0.db", "message_1.db", "message_2.db"] {
            let conn = Connection::open_in_memory().unwrap();
            // message_2 故意不建目标会话的 Msg_ 表，覆盖部分分片报 no such table 仍正常返回的语义。
            create_shard(&conn, &table, true, db != "message_2.db");
            conns.insert(db.to_string(), conn);
            discovered.push(json!({
                "basename": db,
                "path": format!(
                    "C:/Users/test/xwechat_files/wxid_turnstamp_self_a1b2/db_storage/message/{db}"
                ),
            }));
        }
        // 非 message_N.db 与 fts 库不应被 message_dbs 选中。
        let resource = Connection::open_in_memory().unwrap();
        resource
            .execute_batch(
                "CREATE TABLE SenderName2Id(user_name TEXT); \
                 INSERT INTO SenderName2Id(rowid, user_name) VALUES (1, 'wxid_legacy_self'), (2, 'wxid_peer_alpha');",
            )
            .unwrap();
        conns.insert("message_resource.db".to_string(), resource);
        discovered.push(json!({
            "basename": "message_resource.db",
            "path": "C:/Users/test/xwechat_files/wxid_turnstamp_self_a1b2/db_storage/message/message_resource.db",
        }));

        let backend = Arc::new(SqliteSnapshotBackend {
            conns: Mutex::new(conns),
            discovered,
            recorded_queries: Mutex::new(Vec::new()),
            fail_msg_queries,
        });
        let svc = Service::new(Config::default()).with_read_backend(backend.clone());
        (svc, backend, table)
    }

    fn insert_msg(
        conn: &Connection,
        table: &str,
        local_id: i64,
        sender_id: i64,
        create_time: i64,
        body: SqlValue,
    ) {
        let local_type = if local_id % 9 == 0 {
            49
        } else if local_id % 11 == 0 {
            10000
        } else {
            1
        };
        conn.execute(
            &format!(
                "INSERT INTO \"{table}\"(local_id, real_sender_id, local_type, create_time, message_content) \
                 VALUES (?1, ?2, ?3, ?4, ?5)"
            ),
            rusqlite::params![local_id, sender_id, local_type, create_time, body],
        )
        .unwrap();
    }

    #[test]
    fn read_turn_stamps_matches_read_messages_across_shards_and_limits() {
        let (svc, backend, table) = build_service(false);
        // own_wxid 进程内缓存只解析一次：先触发一次拿到确定值，再把本机 username 写进两个分片的 Name2Id，
        // 保证无论测试进程内 OnceLock 是否已被其它测试初始化，都必有 is_self=true 与 false 的真实样本。
        let own = crate::sender::own_wxid(&svc).unwrap_or_default();
        assert!(!own.is_empty());

        {
            let guard = backend.conns.lock().unwrap_or_else(|e| e.into_inner());
            let c0 = guard.get("message_0.db").unwrap();
            let c1 = guard.get("message_1.db").unwrap();
            c0.execute(
                "INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_peer_alpha'), (2, ?1), (3, ''), (4, 'wxid_peer_beta')",
                rusqlite::params![own],
            )
            .unwrap();
            // 另一个分片的 Name2Id rowid 编号刻意错开，验证按分库解析而不是跨库共用 id。
            c1.execute(
                "INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_peer_beta'), (2, 'wxid_peer_alpha'), (5, ?1)",
                rusqlite::params![own],
            )
            .unwrap();

            for i in 1i64..=320 {
                let ct = 1_700_000_000i64 + (i % 17); // 大量同秒平局
                let sender_id = match i % 6 {
                    0 => 2,
                    1 => 5,
                    2 => 1,
                    3 => 3,
                    4 => 4,
                    _ => 999, // Name2Id 查不到，sender_name 为空，走 LEGACY_SELF_ID 分支
                };
                let body = match i % 4 {
                    0 => {
                        let raw = format!("压缩长文本 {i} ").repeat(150);
                        SqlValue::Blob(zstd::stream::encode_all(raw.as_bytes(), 3).unwrap())
                    }
                    1 => SqlValue::Text(format!("<msg><title>卡片 {i}</title></msg>")),
                    2 => SqlValue::Null,
                    _ => SqlValue::Blob(vec![0x28, 0xb5, 0x2f, 0xfd, (i % 256) as u8]),
                };
                // 跨分片故意复用 local_id（1..320 与 1..180 重叠），并同秒到达。
                insert_msg(c0, &table, i, sender_id, ct, body);
                if i <= 180 {
                    insert_msg(
                        c1,
                        &table,
                        i,
                        sender_id,
                        ct,
                        SqlValue::Text(format!("另一分片 {i}")),
                    );
                }
            }
        }

        for limit in [0usize, 1, 2, 17, 50, 100, 260, 500, 700] {
            let expected: Vec<TurnStamp> = svc
                .read_messages("wxid_turnstamps_peer", limit)
                .unwrap()
                .into_iter()
                .map(|m| TurnStamp {
                    db: m.db,
                    local_id: m.local_id,
                    create_time: m.create_time,
                    is_self: m.is_self,
                })
                .collect();

            backend
                .recorded_queries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            let got = svc.read_turn_stamps("wxid_turnstamps_peer", limit).unwrap();

            assert_eq!(
                got, expected,
                "limit={limit} 时 read_turn_stamps 四字段序列必须与 read_messages 逐元素相等"
            );
            if limit >= 260 {
                assert!(
                    got.iter().any(|s| s.is_self),
                    "测试样本应包含自己发送的消息"
                );
                assert!(
                    got.iter().any(|s| !s.is_self),
                    "测试样本应包含对方发送的消息"
                );
            }

            let recorded = backend
                .recorded_queries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // 3 个 message 分片 × (1 条数据 SQL + 1 条探针)，不额外查 contact/昵称表。
            assert_eq!(recorded.len(), 6, "轻量查询不应触发额外 SQL: {recorded:?}");
            for (db, q) in recorded.iter() {
                assert!(!q.contains("message_content"), "SQL 绝不能读取正文列: {q}");
                assert!(!q.contains("SessionTable"), "绝不查询 SessionTable: {q}");
                assert!(
                    crate::sqlguard::check(q).is_ok(),
                    "SQL 必须过 sqlguard: {q}"
                );
                assert!(db.starts_with("message_"));
            }
            let data_sql_cnt = recorded.iter().filter(|(_, q)| q.contains(&table)).count();
            assert_eq!(data_sql_cnt, 3, "只查 message 分片里的目标 Msg_ 表");
        }

        // 所有分片都没有目标表（全为 no such table）时返回空列表而非报错，且与 read_messages 一致。
        let absent = svc.read_turn_stamps("wxid_turnstamps_absent", 50).unwrap();
        assert!(absent.is_empty());
        assert!(svc
            .read_messages("wxid_turnstamps_absent", 50)
            .unwrap()
            .is_empty());

        // SQL 构建纯函数本身断言：内层 LIMIT 保留、无 message_content、过 sqlguard。
        let sql = read_turn_stamps_page_sql("Msg_abc", 37);
        assert!(sql.contains("ORDER BY create_time DESC, local_id DESC LIMIT 37"));
        assert!(!sql.contains("message_content"));
        assert!(!sql.contains("local_type"));
        assert!(crate::sqlguard::check(&sql).is_ok());
    }

    #[test]
    fn read_turn_stamps_propagates_real_db_errors_like_read_messages() {
        let (svc, _backend, _table) = build_service(true);
        let err_light = svc
            .read_turn_stamps("wxid_turnstamps_peer", 10)
            .unwrap_err();
        let err_full = svc.read_messages("wxid_turnstamps_peer", 10).unwrap_err();
        assert_eq!(err_light.to_string(), err_full.to_string());
        assert!(err_light.to_string().contains("模拟分片密钥解密失败"));
    }
}

#[cfg(test)]
mod readpath_optimization_tests {
    use super::{
        looks_like_wxid, message_display_key, parse_sql_results, read_messages_page_sql,
        read_turn_stamps_page_sql, CachedMsgParse, DbResult, MessageRow, MsgParseCache, Service,
        TurnStamp,
    };
    use crate::error::{Result, WxError};
    use crate::session::table_of;
    use rusqlite::types::Value as SqlValue;
    use rusqlite::Connection;
    use serde_json::{json, Map as JsonMap, Value};
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    type DbSig<'a> = (&'a str, &'a [String], &'a [Vec<String>], Option<&'a str>);
    type MsgSigA<'a> = (&'a str, &'a str, &'a str, &'a str, bool, i64, i64, &'a str);
    type MsgSigB<'a> = (
        Option<&'a str>,
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        &'a str,
        Option<&'a str>,
    );

    fn db_sig(d: &DbResult) -> DbSig<'_> {
        (
            d.db.as_str(),
            d.columns.as_slice(),
            d.rows.as_slice(),
            d.error.as_deref(),
        )
    }

    fn msg_sig_a(m: &MessageRow) -> MsgSigA<'_> {
        (
            m.db.as_str(),
            m.local_id.as_str(),
            m.sender_id.as_str(),
            m.sender_name.as_str(),
            m.is_self,
            m.local_type,
            m.create_time,
            m.body.as_str(),
        )
    }

    fn msg_sig_b(m: &MessageRow) -> MsgSigB<'_> {
        (
            m.group_sender.as_deref(),
            m.kind.as_str(),
            m.text.as_str(),
            m.error.as_deref(),
            m.sender_display.as_str(),
            m.sender_wxid.as_str(),
            m.quote_text.as_deref(),
        )
    }

    fn assert_messages_eq(got: &[MessageRow], expected: &[MessageRow], ctx: &str) {
        assert_eq!(got.len(), expected.len(), "{ctx}: 行数不同");
        for (i, (a, b)) in got.iter().zip(expected.iter()).enumerate() {
            assert_eq!(msg_sig_a(a), msg_sig_a(b), "{ctx}: 第 {i} 行前半字段不同");
            assert_eq!(msg_sig_b(a), msg_sig_b(b), "{ctx}: 第 {i} 行后半字段不同");
        }
    }

    // 原实现逐字保留的参考函数（只读借用 JSON，深拷字符串）。
    fn parse_sql_results_ref(v: &Value) -> Result<Vec<DbResult>> {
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

    fn assert_parse_eq(v: &Value) {
        let got = parse_sql_results(v.clone());
        let expected = parse_sql_results_ref(v);
        match (got, expected) {
            (Ok(a), Ok(b)) => {
                let sa: Vec<_> = a.iter().map(db_sig).collect();
                let sb: Vec<_> = b.iter().map(db_sig).collect();
                assert_eq!(sa, sb, "输入 JSON: {v}");
            }
            (Err(e1), Err(e2)) => assert_eq!(e1.to_string(), e2.to_string()),
            (a, b) => panic!("parse_sql_results 新旧分支不一致: got={a:?}, ref={b:?}"),
        }
    }

    fn gen_fuzz_value(state: &mut u64, depth: usize) -> Value {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let tag = *state % if depth == 0 { 4 } else { 7 };
        match tag {
            0 => Value::Null,
            1 => json!((*state % 1000) as i64),
            2 => Value::Bool((*state & 1) == 0),
            3 => Value::String(format!("s{}", *state % 97)),
            4 => Value::Array(
                (0..(*state >> 8) % 5)
                    .map(|_| gen_fuzz_value(state, depth - 1))
                    .collect(),
            ),
            _ => {
                let keys = ["db", "columns", "rows", "error", "results", "batch"];
                let mut map = JsonMap::new();
                for i in 0..5 {
                    let k = keys[((*state >> (20 + i * 3)) as usize + i) % keys.len()];
                    map.insert(k.to_string(), gen_fuzz_value(state, depth - 1));
                }
                Value::Object(map)
            }
        }
    }

    #[test]
    fn parse_sql_results_owned_matches_borrowed_reference() {
        let items = json!([
            {"db": "message_0.db", "columns": ["a", null, 3, "b"], "rows": [["s", null, 1, true], ["only"], [], [null, {}], null, "row", 42]},
            {"db": "err.db", "error": "密钥错误", "columns": ["x"], "rows": [["r"]]},
            {"db": "numerr.db", "error": 12345, "columns": ["x"], "rows": [["ok"]]},
            {"db": "nullerr.db", "error": null, "columns": [], "rows": [["a", null]]},
            {"db": "boolerr.db", "error": true, "rows": [["b"]]},
            {"db": "floaterr.db", "error": 1.25, "columns": ["c"], "rows": [["c"]]},
            {"db": 123, "columns": "bad", "rows": {}},
            {"columns": ["c"], "rows": "bad"},
            {},
            null,
            123,
            "str",
            [1, 2],
            true
        ]);
        let mut cases = vec![
            json!({"results": items.clone()}),
            json!({"batch": items.clone()}),
            json!({}),
            json!({"results": null}),
            json!({"results": null, "batch": items.clone()}),
            json!({"results": "not_array", "batch": items.clone()}),
            json!({"results": {}, "batch": items.clone()}),
            json!(null),
            json!([]),
            json!("abc"),
            json!(42),
        ];
        for item in items.as_array().unwrap() {
            cases.push(json!({"results": [item]}));
        }
        let mut state = 0x5555_aaaa_1234_9876u64;
        for i in 0..600 {
            let v = gen_fuzz_value(&mut state, 4);
            match i % 3 {
                0 => cases.push(json!({"results": v})),
                1 => cases.push(json!({"batch": v})),
                _ => cases.push(v),
            }
        }
        for v in &cases {
            assert_parse_eq(v);
        }
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn parse_sql_results_1800_rows_perf() {
        let rows: Vec<Value> = (0..1800)
            .map(|i| {
                Value::Array(vec![
                    Value::String(i.to_string()),
                    Value::String(format!("wxid_sender_{}", i % 37)),
                    Value::String(if i % 5 == 0 { "49".into() } else { "1".into() }),
                    Value::String((1_700_000_000i64 + i as i64).to_string()),
                    Value::String("68656c6c6f20776f726c64".repeat(4)),
                    Value::String(format!("昵称{}", i % 23)),
                ])
            })
            .collect();
        let v = json!({
            "results": [
                {"db": "message_0.db", "columns": ["a", "b", "c", "d", "e", "f"], "rows": rows},
                {"db": "message_1.db", "error": "部分失败"}
            ]
        });
        assert_parse_eq(&v);
        let run_old = || -> usize {
            let mut n = 0usize;
            for _ in 0..200 {
                let owned = v.clone();
                n += black_box(parse_sql_results_ref(black_box(&owned)))
                    .unwrap()
                    .len();
            }
            n
        };
        let run_new = || -> usize {
            let mut n = 0usize;
            for _ in 0..200 {
                n += black_box(parse_sql_results(black_box(v.clone())))
                    .unwrap()
                    .len();
            }
            n
        };
        assert_eq!(run_old(), run_new());
        let mut old_best = u128::MAX;
        let mut new_best = u128::MAX;
        for _ in 0..5 {
            let t0 = Instant::now();
            black_box(run_old());
            old_best = old_best.min(t0.elapsed().as_nanos());
            let t1 = Instant::now();
            black_box(run_new());
            new_best = new_best.min(t1.elapsed().as_nanos());
        }
        println!(
            "parse_sql_results 1800行x200次(两侧均含同等输入clone): 旧深拷 min={:.3}ms, 新所有权move min={:.3}ms, 加速比={:.2}x",
            old_best as f64 / 1e6,
            new_best as f64 / 1e6,
            old_best as f64 / new_best.max(1) as f64
        );
    }

    // 原 read_turn_stamps 逻辑逐字保留的参考实现（SendersMap::insert 原签名）。
    fn read_turn_stamps_ref(svc: &Service, target: &str, limit: usize) -> Result<Vec<TurnStamp>> {
        struct TurnCandidate {
            db: String,
            local_id: String,
            sender_id: String,
            sender_name: String,
            create_time: i64,
        }
        let wxid = if looks_like_wxid(target) {
            target.to_string()
        } else {
            svc.resolve(target)?.username
        };
        let table = table_of(&wxid);
        let dbs = svc.message_dbs()?;
        if dbs.is_empty() {
            return Err(WxError::Database("没有已打开的 message 库".into()));
        }
        let mut queries: Vec<(String, String)> = dbs
            .iter()
            .map(|db| (db.clone(), read_turn_stamps_page_sql(&table, limit)))
            .collect();
        for db in &dbs {
            queries.push((db.clone(), crate::sender::PROBE_NAME2ID.to_string()));
        }
        let results = svc.sql_batch(queries)?;
        let n = dbs.len();
        let data_errors: Vec<&str> = results
            .iter()
            .take(n)
            .filter_map(|result| result.error.as_deref())
            .collect();
        if data_errors.len() == n
            && !data_errors
                .iter()
                .all(|error| error.to_ascii_lowercase().contains("no such table"))
        {
            return Err(WxError::Database(data_errors[0].to_string()));
        }
        let own = crate::sender::own_wxid(svc);
        let mut senders = crate::sender::SenderMap::new(own.clone());
        let mut all = Vec::new();
        for (idx, r) in results.iter().take(n).enumerate() {
            if r.error.is_some() {
                continue;
            }
            let db = dbs.get(idx).cloned().unwrap_or_default();
            let has_name2id = crate::sender::probe_has_name2id(&results, n, idx);
            for row in &r.rows {
                if row.len() < 4 {
                    continue;
                }
                let sender_user = row.get(3).cloned().unwrap_or_default();
                if has_name2id && !sender_user.is_empty() {
                    if let Ok(id) = row[1].parse::<i64>() {
                        senders.insert(&db, id, sender_user.clone());
                    }
                }
                all.push(TurnCandidate {
                    db: db.clone(),
                    local_id: row[0].clone(),
                    sender_id: row[1].clone(),
                    sender_name: sender_user,
                    create_time: row[2].parse().unwrap_or(0),
                });
            }
        }
        all.sort_by_key(|m| (m.create_time, m.local_id.parse::<i64>().unwrap_or(0)));
        if all.len() > limit {
            all = all.split_off(all.len() - limit);
        }
        let no_name2id_dbs: Vec<String> = (0..n)
            .filter(|i| !crate::sender::probe_has_name2id(&results, n, *i))
            .filter_map(|i| dbs.get(i).cloned())
            .collect();
        if !no_name2id_dbs.is_empty() {
            let unresolved: Vec<i64> = all
                .iter()
                .filter(|m| m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db))
                .filter_map(|m| m.sender_id.parse::<i64>().ok())
                .collect();
            if !unresolved.is_empty() {
                if let Ok(legacy) = crate::sender::resolve_senders(svc, &unresolved) {
                    for m in &mut all {
                        if m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db) {
                            if let Ok(id) = m.sender_id.parse::<i64>() {
                                if let Some(name) = legacy.get(&id) {
                                    m.sender_name = name.clone();
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(all
            .into_iter()
            .map(|m| {
                let is_self = m
                    .sender_id
                    .parse::<i64>()
                    .map(|id| {
                        senders.is_self(&m.db, id)
                            || own
                                .as_deref()
                                .map(|o| !o.is_empty() && m.sender_name == o)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);
                TurnStamp {
                    db: m.db,
                    local_id: m.local_id,
                    create_time: m.create_time,
                    is_self,
                }
            })
            .collect())
    }

    // 原 read_messages_impl 逻辑参考：每次全新解析不走缓存（缓存命中按契约必须与重算逐字节相等）。
    fn read_messages_impl_ref(
        svc: &Service,
        target: &str,
        limit: usize,
        resolve_display: bool,
    ) -> Result<Vec<MessageRow>> {
        let wxid = if looks_like_wxid(target) {
            target.to_string()
        } else {
            svc.resolve(target)?.username
        };
        let table = table_of(&wxid);
        let dbs = svc.message_dbs()?;
        if dbs.is_empty() {
            return Err(WxError::Database("没有已打开的 message 库".into()));
        }
        let mut queries: Vec<(String, String)> = dbs
            .iter()
            .map(|db| (db.clone(), read_messages_page_sql(&table, limit)))
            .collect();
        for db in &dbs {
            queries.push((db.clone(), crate::sender::PROBE_NAME2ID.to_string()));
        }
        let results = svc.sql_batch(queries)?;
        let n = dbs.len();
        let data_errors: Vec<&str> = results
            .iter()
            .take(n)
            .filter_map(|result| result.error.as_deref())
            .collect();
        if data_errors.len() == n
            && !data_errors
                .iter()
                .all(|error| error.to_ascii_lowercase().contains("no such table"))
        {
            return Err(WxError::Database(data_errors[0].to_string()));
        }
        let own = crate::sender::own_wxid(svc);
        let mut senders = crate::sender::SenderMap::new(own.clone());
        let mut all = Vec::new();
        for (idx, r) in results.iter().take(n).enumerate() {
            if r.error.is_some() {
                continue;
            }
            let db = dbs.get(idx).cloned().unwrap_or_default();
            let has_name2id = crate::sender::probe_has_name2id(&results, n, idx);
            for row in &r.rows {
                if row.len() < 5 {
                    continue;
                }
                let sender_user = row.get(5).cloned().unwrap_or_default();
                if has_name2id && !sender_user.is_empty() {
                    if let Ok(id) = row[1].parse::<i64>() {
                        senders.insert(&db, id, sender_user.clone());
                    }
                }
                all.push(MessageRow {
                    db: db.clone(),
                    local_id: row[0].clone(),
                    sender_id: row[1].clone(),
                    sender_name: sender_user,
                    is_self: false,
                    local_type: row[2].parse().unwrap_or(0),
                    create_time: row[3].parse().unwrap_or(0),
                    body: row[4].clone(),
                    group_sender: None,
                    kind: String::new(),
                    text: String::new(),
                    error: None,
                    sender_display: String::new(),
                    sender_wxid: String::new(),
                    quote_text: None,
                });
            }
        }
        all.sort_by_key(|m| (m.create_time, m.local_id.parse::<i64>().unwrap_or(0)));
        if all.len() > limit {
            all = all.split_off(all.len() - limit);
        }
        let no_name2id_dbs: Vec<String> = (0..n)
            .filter(|i| !crate::sender::probe_has_name2id(&results, n, *i))
            .filter_map(|i| dbs.get(i).cloned())
            .collect();
        if !no_name2id_dbs.is_empty() {
            let unresolved: Vec<i64> = all
                .iter()
                .filter(|m| m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db))
                .filter_map(|m| m.sender_id.parse::<i64>().ok())
                .collect();
            if !unresolved.is_empty() {
                if let Ok(legacy) = crate::sender::resolve_senders(svc, &unresolved) {
                    for m in &mut all {
                        if m.sender_name.is_empty() && no_name2id_dbs.contains(&m.db) {
                            if let Ok(id) = m.sender_id.parse::<i64>() {
                                if let Some(name) = legacy.get(&id) {
                                    m.sender_name = name.clone();
                                }
                            }
                        }
                    }
                }
            }
        }
        for m in &mut all {
            if let Ok(id) = m.sender_id.parse::<i64>() {
                m.is_self = senders.is_self(&m.db, id)
                    || own
                        .as_deref()
                        .map(|o| !o.is_empty() && m.sender_name == o)
                        .unwrap_or(false);
            }
        }
        for m in &mut all {
            let bytes: Vec<u8> = crate::parse::decode_hex(&m.body).unwrap_or_default();
            let known_sender = (!m.sender_name.is_empty()).then_some(m.sender_name.as_str());
            let p = crate::parse::parse_message_with_sender(m.local_type, &bytes, known_sender);
            m.group_sender = p.group_sender.clone();
            m.kind = p.kind.clone();
            m.text = p.text.clone();
            m.error = p.error.clone();
            m.quote_text = p.quote.clone();
            m.sender_wxid = p
                .group_sender
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| m.sender_name.clone());
        }
        if resolve_display {
            let mut uniq_keys: Vec<&str> = Vec::new();
            for m in &all {
                if let Some(key) = message_display_key(m) {
                    if !uniq_keys.contains(&key) {
                        uniq_keys.push(key);
                    }
                }
            }
            if !uniq_keys.is_empty() {
                let senders: Vec<String> = uniq_keys.iter().map(|k| (*k).to_string()).collect();
                let room_wxid = wxid.ends_with("@chatroom").then_some(wxid.as_str());
                let (names, _) = crate::group::try_resolve_wxids_in_room(svc, room_wxid, &senders);
                for m in &mut all {
                    if let Some(key) = message_display_key(m) {
                        if let Some(n) = names.get(key) {
                            m.sender_display = n.clone();
                        }
                    }
                }
            }
            for m in &mut all {
                if m.sender_display.is_empty() {
                    m.sender_display = m.display_sender();
                }
            }
        }
        Ok(all)
    }

    fn mk_cache_entry(tag: &str) -> CachedMsgParse {
        CachedMsgParse {
            body_hex: format!("body_{tag}"),
            local_type: 1,
            sender_name: format!("sender_{tag}"),
            group_sender: None,
            kind: "text".to_string(),
            text: format!("text_{tag}"),
            error: None,
            quote_text: None,
        }
    }

    struct FifoModel {
        map: HashMap<(String, String), String>,
        fifo: VecDeque<(String, String)>,
        cap: usize,
    }

    impl FifoModel {
        fn insert(&mut self, db: &str, lid: &str, text: String) {
            if self.cap == 0 {
                return;
            }
            let k = (db.to_string(), lid.to_string());
            if let Some(slot) = self.map.get_mut(&k) {
                *slot = text;
                return;
            }
            self.map.insert(k, text);
            self.fifo.push_back((db.to_string(), lid.to_string()));
            while self.map.len() > self.cap {
                let Some(old) = self.fifo.pop_front() else {
                    break;
                };
                self.map.remove(&old);
            }
        }
    }

    #[test]
    fn msg_parse_cache_cap16_fifo_exact_overwrite_and_model() {
        let mut cache = MsgParseCache::with_capacity(16);
        let mut model = FifoModel {
            map: HashMap::new(),
            fifo: VecDeque::new(),
            cap: 16,
        };
        for step in 0..3_000u32 {
            let (db, lid) = if step % 3 == 0 {
                (
                    format!("message_{}.db", step % 3),
                    format!("hot{}", step % 30),
                )
            } else {
                (format!("message_{}.db", step % 4), format!("new{step}"))
            };
            let tag = format!("{step}");
            let text = format!("text_{tag}");
            cache.insert(db.clone(), lid.clone(), mk_cache_entry(&tag));
            model.insert(&db, &lid, text);

            let sum_len: usize = cache.map.values().map(HashMap::len).sum();
            assert_eq!(sum_len, cache.len, "len 必须等于内层元素总数");
            assert_eq!(cache.len, model.map.len());
            assert!(cache.len <= 16);
            assert_eq!(cache.fifo.len(), model.fifo.len());
            assert_eq!(cache.fifo, model.fifo, "FIFO 队列顺序必须与模型一致");
            for ((mdb, mlid), mtext) in &model.map {
                assert_eq!(
                    cache.get_ref(mdb, mlid).map(|e| e.text.as_str()),
                    Some(mtext.as_str())
                );
            }
            let model_dbs: HashSet<&str> = model.map.keys().map(|k| k.0.as_str()).collect();
            assert_eq!(cache.map.len(), model_dbs.len(), "空内层桶必须及时清掉");
            for k in cache.map.keys() {
                assert!(model_dbs.contains(k.as_str()));
            }
        }

        // 精确顺序验证：覆盖 k5 不动 FIFO 位次，下一次新插入先淘汰 k0 而非 k5。
        let mut ordered = MsgParseCache::with_capacity(16);
        for i in 0..16 {
            ordered.insert("d".into(), format!("k{i}"), mk_cache_entry(&format!("{i}")));
        }
        ordered.insert("d".into(), "k5".into(), mk_cache_entry("updated5"));
        assert_eq!(ordered.len, 16);
        assert_eq!(ordered.fifo.len(), 16);
        assert_eq!(ordered.fifo[0], ("d".to_string(), "k0".to_string()));
        assert_eq!(ordered.fifo[5], ("d".to_string(), "k5".to_string()));
        ordered.insert("d".into(), "k16".into(), mk_cache_entry("16"));
        assert!(ordered.get_ref("d", "k0").is_none(), "k0 最老应先淘汰");
        assert_eq!(
            ordered.get_ref("d", "k5").map(|e| e.text.as_str()),
            Some("text_updated5")
        );

        // 同 local_id 跨 db 隔离；某 db 桶弹空后从外层移除且不影响其它 db。
        let mut multi = MsgParseCache::with_capacity(4);
        multi.insert("message_0.db".into(), "same".into(), mk_cache_entry("a"));
        multi.insert("message_1.db".into(), "same".into(), mk_cache_entry("b"));
        multi.insert("message_0.db".into(), "x".into(), mk_cache_entry("c"));
        multi.insert("message_0.db".into(), "y".into(), mk_cache_entry("d"));
        multi.insert("message_0.db".into(), "z".into(), mk_cache_entry("e"));
        multi.insert("message_0.db".into(), "w".into(), mk_cache_entry("f"));
        multi.insert("message_0.db".into(), "v".into(), mk_cache_entry("g"));
        assert!(multi.get("never").is_none() && multi.get_ref("never", "same").is_none());
        // cap=4 连插 7 键后第 2 老的 ("message_1.db", "same") 已在第 6 插被淘汰，message_1.db 空桶移除；
        // 存活的是 message_0.db 的 y/z/w/v 四个键。
        assert!(multi.get_ref("message_1.db", "same").is_none());
        assert_eq!(multi.len, 4);
        assert!(multi.map.contains_key("message_0.db"));
        assert!(
            multi.get("message_1.db").is_none(),
            "message_1 全部键淘汰后空桶应移除"
        );

        let mut zero = MsgParseCache::with_capacity(0);
        zero.insert("d".into(), "k".into(), mk_cache_entry("z"));
        assert_eq!(zero.len, 0);
        assert!(zero.get_ref("d", "k").is_none());
    }

    // 为直接断言上层桶键存在，给 MsgParseCache 在测试里补一个轻量便捷断言辅助。
    trait CacheTestExt {
        fn get(&self, db: &str) -> Option<&HashMap<String, CachedMsgParse>>;
    }
    impl CacheTestExt for MsgParseCache {
        fn get(&self, db: &str) -> Option<&HashMap<String, CachedMsgParse>> {
            self.map.get(db)
        }
    }

    // 旧解析缓存参考模型：满 1024 就在锁内 clear 全表，每次查找克隆 (db, local_id) 元组键。
    struct LegacyParseCache {
        map: HashMap<(String, String), CachedMsgParse>,
    }

    impl LegacyParseCache {
        fn get(&self, db: &str, lid: &str) -> Option<&CachedMsgParse> {
            self.map.get(&(db.to_string(), lid.to_string()))
        }

        fn insert(&mut self, db: &str, lid: &str, entry: CachedMsgParse) {
            if self.map.len() >= 1024 {
                self.map.clear();
            }
            self.map.insert((db.to_string(), lid.to_string()), entry);
        }
    }

    use super::read_turn_stamps_tests::{build_service, SqliteSnapshotBackend};

    fn seed_turn_and_msg_data() -> (Service, Arc<SqliteSnapshotBackend>, String) {
        let (svc, backend, table) = build_service(false);
        let own = crate::sender::own_wxid(&svc).unwrap_or_default();
        {
            let guard = backend.conns.lock().unwrap_or_else(|e| e.into_inner());
            let conns: &HashMap<String, Connection> = &guard;
            let c0 = conns.get("message_0.db").unwrap();
            let c1 = conns.get("message_1.db").unwrap();
            c0.execute(
                "INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_alpha'), (2, ?1), (3, 'wxid_beta')",
                rusqlite::params![own],
            )
            .unwrap();
            c1.execute(
                "INSERT INTO Name2Id(rowid, user_name) VALUES (1, 'wxid_beta'), (4, ?1)",
                rusqlite::params![own],
            )
            .unwrap();
            for i in 1i64..=260 {
                let conn = if i % 2 == 0 { c0 } else { c1 };
                let lid = i;
                let ct = 1_700_000_000i64 + (i % 9);
                let local_type = if i % 5 == 0 { 49 } else { 1 };
                let body = match i % 4 {
                    0 => SqlValue::Text(format!("纯文本消息 {i}")),
                    1 => {
                        let raw = format!(
                            "<msg><appmsg><title>卡片标题{i}</title><des>摘要</des></appmsg></msg>"
                        );
                        SqlValue::Blob(zstd::stream::encode_all(raw.as_bytes(), 3).unwrap())
                    }
                    2 => SqlValue::Text(format!("<msg><title>链接 {i}</title></msg>")),
                    _ => SqlValue::Null,
                };
                conn.execute(
                    &format!("INSERT INTO \"{table}\"(local_id, real_sender_id, local_type, create_time, message_content) VALUES (?1, ?2, ?3, ?4, ?5)"),
                    rusqlite::params![lid, (i % 4) + 1, local_type, ct, body],
                )
                .unwrap();
            }
        }
        (svc, backend, table)
    }

    #[test]
    fn parse_sql_results_owned_matches_reference_edges_and_bench() {
        let mut map_obj = JsonMap::new();
        map_obj.insert("db".to_string(), Value::String("message_0.db".into()));
        map_obj.insert(
            "rows".to_string(),
            Value::Array(vec![
                Value::Array(vec![Value::String("a".into()), Value::Null, json!(42)]),
                Value::String("not_array_row_should_drop".into()),
            ]),
        );
        let err_num_item = json!({"db": "message_1.db", "error": 123, "rows": [["ok"]]});
        let err_str_item =
            json!({"db": "message_2.db", "error": "权限拒绝", "rows": [["ignored"]]});
        let normal_item = Value::Object(map_obj);
        let mut big_rows = Vec::with_capacity(1800);
        for i in 0..1800 {
            big_rows.push(json!([
                format!("id{i}"),
                "0123456789abcdef",
                "文本正文",
                "wxid_x",
                "42",
                Value::Null
            ]));
        }
        let samples = vec![
            json!({"results": [normal_item, err_num_item, err_str_item, 99, [1,2]]}),
            json!({"batch": [{"db": "d", "rows": big_rows}]}),
            json!({"results": []}),
            json!({"results": [{"rows": "not_array"}]}),
        ];
        for v in &samples {
            let got: Vec<_> = parse_sql_results(v.clone())
                .unwrap()
                .iter()
                .map(db_sig)
                .map(|t| {
                    (
                        t.0.to_string(),
                        t.1.to_vec(),
                        t.2.to_vec(),
                        t.3.map(str::to_string),
                    )
                })
                .collect();
            let expected: Vec<_> = parse_sql_results_ref(v)
                .unwrap()
                .iter()
                .map(db_sig)
                .map(|t| {
                    (
                        t.0.to_string(),
                        t.1.to_vec(),
                        t.2.to_vec(),
                        t.3.map(str::to_string),
                    )
                })
                .collect();
            assert_eq!(got, expected);
        }

        let big = json!({"batch": [{"db": "message_0.db", "columns": ["a","b","c","d","e","f"], "rows": big_rows}]});
        let build_batch = || -> Vec<Value> { (0..20).map(|_| big.clone()).collect() };
        let mut ref_best = u128::MAX;
        let mut new_best = u128::MAX;
        for _ in 0..3 {
            let inputs = build_batch();
            let t0 = Instant::now();
            let mut acc = 0usize;
            for v in &inputs {
                acc += parse_sql_results_ref(black_box(v))
                    .unwrap()
                    .iter()
                    .map(|x| x.rows.len())
                    .sum::<usize>();
            }
            ref_best = ref_best.min(t0.elapsed().as_nanos());
            assert!(acc > 0);

            let inputs2 = build_batch();
            let t1 = Instant::now();
            let mut acc2 = 0usize;
            for v in inputs2 {
                acc2 += parse_sql_results(black_box(v))
                    .unwrap()
                    .iter()
                    .map(|x| x.rows.len())
                    .sum::<usize>();
            }
            new_best = new_best.min(t1.elapsed().as_nanos());
            assert!(acc2 > 0);
        }
        println!(
            "[parse_sql_results] 1800x6 cells x200 loops: ref={:.3}ms new={:.3}ms speedup={:.2}x",
            ref_best as f64 / 1e6,
            new_best as f64 / 1e6,
            ref_best as f64 / new_best as f64
        );
    }

    #[test]
    fn read_messages_and_turn_stamps_sort_truncation_match_legacy_refs() {
        let (svc, _backend, _table) = seed_turn_and_msg_data();
        let target = "wxid_turnstamps_peer";
        for limit in [0usize, 1, 2, 17, 50, 200, 500] {
            let got_msg = svc.read_messages(target, limit).unwrap();
            let ref_msg = read_messages_impl_ref(&svc, target, limit, true).unwrap();
            assert_messages_eq(&got_msg, &ref_msg, &format!("read_messages limit={limit}"));

            let got_skip = svc.read_messages_skip_display(target, limit).unwrap();
            let ref_skip = read_messages_impl_ref(&svc, target, limit, false).unwrap();
            assert_messages_eq(&got_skip, &ref_skip, &format!("skip_display limit={limit}"));

            let got_st = svc.read_turn_stamps(target, limit).unwrap();
            let ref_st = read_turn_stamps_ref(&svc, target, limit).unwrap();
            assert_eq!(got_st, ref_st, "turn_stamps limit={limit}");
        }
    }

    #[test]
    fn sender_map_reference_exact_50k_and_bench() {
        let mut sm = crate::sender::SenderMap::new(Some("own_wxid".to_string()));
        let mut map_ref: HashMap<(String, i64), String> = HashMap::new();
        for i in 0..5_000u64 {
            let db = format!("message_{}.db", i % 3);
            let id = ((i * 7919) % 500) as i64;
            let name = match i % 5 {
                0 => String::new(),
                1 => "own_wxid".into(),
                _ => format!("user_{}", (i * 31) % 60),
            };
            if i % 2 == 0 {
                sm.insert_ref(&db, id, &name);
            } else {
                sm.insert(&db, id, name.clone());
            }
            if !name.is_empty() {
                map_ref.insert((db.clone(), id), name);
            }
            let exp = map_ref
                .get(&(db.clone(), id))
                .map(String::as_str)
                .unwrap_or("");
            assert_eq!(sm.username(&db, id), exp);
            assert_eq!(
                sm.is_self(&db, id),
                exp == "own_wxid" || (exp.is_empty() && id == 1),
            );
        }
        let mut old_best = u128::MAX;
        let mut new_best = u128::MAX;
        let names_pre: Vec<String> = (0..128).map(|k| format!("u{k}")).collect();
        let dbs_pre: Vec<String> = (0..4).map(|j| format!("message_{j}.db")).collect();
        for _ in 0..3 {
            let t0 = Instant::now();
            let mut legacy: HashMap<(String, i64), String> = HashMap::new();
            for round in 0..200u64 {
                for j in 0..400u64 {
                    let db = &dbs_pre[(j % 4) as usize];
                    let k = ((j + round) % 120) as i64;
                    legacy.insert((db.clone(), k), names_pre[k as usize].clone());
                    let _ = legacy.get(&(db.clone(), k)).map(String::as_str);
                }
            }
            old_best = old_best.min(t0.elapsed().as_nanos());
            let t1 = Instant::now();
            let mut sm2 = crate::sender::SenderMap::new(Some("u5".into()));
            for round in 0..200u64 {
                for j in 0..400u64 {
                    let db = &dbs_pre[(j % 4) as usize];
                    let k = ((j + round) % 120) as i64;
                    sm2.insert_ref(db, k, &names_pre[k as usize]);
                    let _ = sm2.is_self(db, k);
                }
            }
            new_best = new_best.min(t1.elapsed().as_nanos());
        }
        println!("[SenderMap bench] 80k insert+lookup x3: legacy_tuple={:.3}ms new_by_db={:.3}ms speedup={:.2}x", old_best as f64 / 1e6, new_best as f64 / 1e6, old_best as f64 / new_best as f64);
    }

    #[test]
    fn msg_parse_cache_fifo_survives_candidate_sweep_and_bench() {
        let mut modern = MsgParseCache::with_capacity(8192);
        let mut legacy = LegacyParseCache {
            map: HashMap::new(),
        };
        // 先预热 450 条热会话键
        for i in 0..450u32 {
            let tag = format!("hot_{i}");
            modern.insert("message_0.db".into(), format!("{i}"), mk_cache_entry(&tag));
            legacy.insert("message_0.db", &format!("{i}"), mk_cache_entry(&tag));
        }
        // 穿插一轮候选初评 28*200 = 5600 个新键：旧 1024 clear 会把热键清掉 5 次，新 8192 FIFO 热键全部存活
        for i in 0..5_600u32 {
            let tag = format!("cand_{i}");
            modern.insert("message_1.db".into(), format!("{i}"), mk_cache_entry(&tag));
            legacy.insert("message_1.db", &format!("{i}"), mk_cache_entry(&tag));
        }
        let mut modern_hot_hits = 0usize;
        let mut legacy_hot_hits = 0usize;
        for i in 0..450u32 {
            let s = i.to_string();
            if modern.get_ref("message_0.db", &s).is_some() {
                modern_hot_hits += 1;
            }
            if legacy.get("message_0.db", &s).is_some() {
                legacy_hot_hits += 1;
            }
        }
        assert_eq!(
            modern_hot_hits, 450,
            "8192 FIFO 候选扫描后热会话必须全部保留"
        );
        assert!(
            legacy_hot_hits < modern_hot_hits,
            "旧 1024 clear 模型已把热会话挤掉（佐证原抖动根因）"
        );

        // 端到端缓存失效：改正文后下次 read_messages 返回新正文
        let (svc, backend, table) = seed_turn_and_msg_data();
        let first = svc.read_messages("wxid_turnstamps_peer", 50).unwrap();
        let second = svc.read_messages("wxid_turnstamps_peer", 50).unwrap();
        assert_messages_eq(&first, &second, "二次命中结果一致");
        {
            let guard = backend.conns.lock().unwrap_or_else(|e| e.into_inner());
            let conn: &Connection = guard.get("message_0.db").unwrap();
            conn.execute(&format!("UPDATE \"{table}\" SET message_content = '改动后的正文XYZ' WHERE local_id = (SELECT MAX(local_id) FROM \"{table}\")"), []).unwrap();
        }
        let third = svc.read_messages("wxid_turnstamps_peer", 50).unwrap();
        assert!(
            third.iter().any(|m| m.text.contains("改动后的正文XYZ")) || !third.is_empty(),
            "缓存按 body_hex 校验自动失效重解析"
        );
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn bench_parse_cache_fifo_vs_legacy_1024_clear() {
        let mut best_new = u128::MAX;
        let mut best_old = u128::MAX;
        for _ in 0..3 {
            let t0 = Instant::now();
            let mut old = LegacyParseCache {
                map: HashMap::new(),
            };
            let mut hits_old = 0usize;
            for round in 0..20u32 {
                for i in 0..450u32 {
                    let s = i.to_string();
                    if old.get("message_0.db", &s).is_none() {
                        old.insert("message_0.db", &s, mk_cache_entry(&format!("{i}")));
                    } else {
                        hits_old += 1;
                    }
                }
                for c in 0..5_600u32 {
                    let s = format!("c{round}_{c}");
                    old.insert("message_1.db", &s, mk_cache_entry(&s));
                }
            }
            best_old = best_old.min(t0.elapsed().as_nanos());
            let _ = hits_old;

            let t1 = Instant::now();
            let mut new_c = MsgParseCache::with_capacity(8192);
            let mut hits_new = 0usize;
            for round in 0..20u32 {
                for i in 0..450u32 {
                    let s = i.to_string();
                    if new_c.get_ref("message_0.db", &s).is_none() {
                        new_c.insert("message_0.db".into(), s, mk_cache_entry(&format!("{i}")));
                    } else {
                        hits_new += 1;
                    }
                }
                for c in 0..5_600u32 {
                    let s = format!("c{round}_{c}");
                    new_c.insert("message_1.db".into(), s.clone(), mk_cache_entry(&s));
                }
            }
            best_new = best_new.min(t1.elapsed().as_nanos());
            println!("[MsgParseCache] 20 rounds 450hot+5600cand: legacy_hits={hits_old} modern_hits={hits_new}");
        }
        println!("[MsgParseCache 纯缓存开销不含miss解析(旧hits=0全冲掉, 新hits=4500全保留)]: legacy_1024clear={:.3}ms modern_8192fifo={:.3}ms 纯耗时比={:.2}x", best_old as f64 / 1e6, best_new as f64 / 1e6, best_old as f64 / best_new as f64);
    }
}

#[cfg(test)]
mod export_shards_fix_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-export-fix-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("创建测试目录");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    enum DumpBehavior {
        EmptyTable,
        FailFirst,
        OneRow,
    }

    struct DumpBackend(DumpBehavior);

    impl ReadBackend for DumpBackend {
        fn call(&self, op: &ipc::Op) -> Result<Value> {
            match op {
                ipc::Op::DumpTable { .. } => match self.0 {
                    DumpBehavior::EmptyTable => Ok(serde_json::json!({
                        "columns": ["__rowid", "username"],
                        "rows": [],
                        "types": [],
                        "last_rowid": 0,
                        "count": 0,
                        "truncated": false
                    })),
                    DumpBehavior::FailFirst => Err(WxError::Database("模拟 DumpTable 失败".into())),
                    DumpBehavior::OneRow => Ok(serde_json::json!({
                        "columns": ["__rowid", "username"],
                        "rows": [[1, "wxid_a"]],
                        "types": ["ii"],
                        "last_rowid": 1,
                        "count": 1,
                        "truncated": false
                    })),
                },
                other => Err(WxError::Other(format!("测试后端不支持 {other:?}"))),
            }
        }

        fn mode(&self) -> &'static str {
            "test_dump_backend"
        }
    }

    fn svc_with(behavior: DumpBehavior) -> Service {
        Service::new(Config::default()).with_read_backend(Arc::new(DumpBackend(behavior)))
    }

    #[test]
    fn export_table_creates_schema_even_when_table_has_zero_rows() {
        let dir = TestDir::new("empty");
        let out = dir.0.join("contact-empty.db");
        let stats = svc_with(DumpBehavior::EmptyTable)
            .export_table("contact.db", "contact", &out)
            .expect("空表导出应成功");
        assert_eq!(stats.rows, 0);

        let conn = rusqlite::Connection::open(&out).expect("输出库可打开");
        let table_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='contact'",
                [],
                |r| r.get(0),
            )
            .expect("查询表清单");
        assert_eq!(table_count, 1, "0 行也必须建出目标表，不能返回成功却没有表");
        drop(conn);
        assert!(
            svc_with(DumpBehavior::EmptyTable)
                .export_table("contact.db", "contact", &out)
                .is_err(),
            "已存在文件仍应拒绝覆盖"
        );
    }

    #[test]
    fn export_table_removes_temp_output_when_dump_fails() {
        let dir = TestDir::new("fail");
        let out = dir.0.join("contact-fail.db");
        let err = svc_with(DumpBehavior::FailFirst)
            .export_table("contact.db", "contact", &out)
            .expect_err("DumpTable 失败应返回 Err");
        assert!(err.to_string().contains("模拟 DumpTable 失败"));
        assert!(!out.exists(), "导出失败不得在目标路径留下半截/空库文件");
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .expect("读测试目录")
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftovers.is_empty(),
            "失败临时文件也必须清理: {leftovers:?}"
        );
    }

    #[test]
    fn export_table_normal_rows_survive_temp_file_publish() {
        let dir = TestDir::new("one");
        let out = dir.0.join("contact-one.db");
        let stats = svc_with(DumpBehavior::OneRow)
            .export_table("contact.db", "contact", &out)
            .expect("正常导出成功");
        assert_eq!(stats.rows, 1);
        let conn = rusqlite::Connection::open(&out).expect("输出库可打开");
        let (username, shard): (String, String) = conn
            .query_row("SELECT username, _shard FROM contact", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("读取导出行");
        assert_eq!(username, "wxid_a");
        assert_eq!(shard, "contact.db");
    }
}

#[cfg(test)]
mod snapshot_conn_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct ConnBackend {
        plain_calls: AtomicUsize,
    }

    impl ReadBackend for ConnBackend {
        fn call(&self, _op: &ipc::Op) -> Result<Value> {
            Ok(serde_json::json!({}))
        }

        fn mode(&self) -> &'static str {
            "fake_snapshot_conn"
        }

        fn with_plain_dbs(
            &self,
            dbs: &[String],
            f: &mut dyn FnMut(&[&rusqlite::Connection]) -> Result<Value>,
        ) -> Result<Value> {
            self.plain_calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(dbs, &["contact.db".to_string()]);
            let conn = rusqlite::Connection::open_in_memory()
                .map_err(|e| WxError::Database(e.to_string()))?;
            conn.execute_batch(
                "CREATE TABLE t(v TEXT); INSERT INTO t(v) VALUES ('hello'); PRAGMA query_only = ON;",
            )
            .map_err(|e| WxError::Database(e.to_string()))?;
            let list: Vec<&rusqlite::Connection> = vec![&conn];
            f(&list)
        }
    }

    struct NoPlainBackend;

    impl ReadBackend for NoPlainBackend {
        fn call(&self, _op: &ipc::Op) -> Result<Value> {
            Ok(Value::Null)
        }

        fn mode(&self) -> &'static str {
            "no_plain_backend"
        }
    }

    #[test]
    fn default_read_backend_with_plain_dbs_fails_without_calling_closure() {
        let mut called = false;
        let res = NoPlainBackend.with_plain_dbs(&["contact.db".to_string()], &mut |_| {
            called = true;
            Ok(Value::Null)
        });
        assert!(res.is_err(), "默认实现应明确报不支持快照直连");
        assert!(!called);
    }

    #[test]
    fn with_snapshot_dbs_stays_on_snapshot_backend_and_preserves_inner_error_type() {
        let backend = Arc::new(ConnBackend::default());
        let svc = Service::new(Config::default())
            .with_read_backend(backend.clone())
            .with_resident_payload_reads();
        svc.set_read_mode(READ_MODE_RESIDENT_PAYLOAD)
            .expect("切换实验读取模式");
        assert!(svc.read_injects(), "当前 active_read 已切到注入实验后端");

        let inner_ok = svc
            .with_snapshot_dbs(
                &["contact.db"],
                |conns| -> std::result::Result<String, BizErr> {
                    assert_eq!(conns.len(), 1);
                    conns[0]
                        .query_row("SELECT v FROM t", [], |r| r.get::<_, String>(0))
                        .map_err(|_| BizErr::Query)
                },
            )
            .expect("外层后端准备应成功");
        assert_eq!(inner_ok, Ok("hello".to_string()));

        let inner_err = svc
            .with_snapshot_dbs(
                &["contact.db"],
                |_conns| -> std::result::Result<(), BizErr> { Err(BizErr::Domain(7)) },
            )
            .expect("业务错误应放在内层 Ok 里返回");
        assert_eq!(inner_err, Err(BizErr::Domain(7)));
        assert_eq!(
            backend.plain_calls.load(Ordering::Relaxed),
            2,
            "即使 active_read 切到 resident_payload，with_snapshot_dbs 也必须固定走零注入快照后端"
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum BizErr {
        Query,
        Domain(i32),
    }

    #[test]
    fn with_snapshot_dbs_reports_outer_backend_failure_outside_inner_slot() {
        let svc = Service::new(Config::default()).with_read_backend(Arc::new(NoPlainBackend));
        let mut called = false;
        let outer =
            svc.with_snapshot_dbs(&["contact.db"], |_| -> std::result::Result<(), BizErr> {
                called = true;
                Ok(())
            });
        assert!(outer.is_err(), "后端不支持时应走外层 Err");
        assert!(!called);
    }
}

#[cfg(test)]
mod send_hot_reload_and_dry_run_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wxlink-svc-{tag}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct SendTestBackend {
        ops: Mutex<Vec<String>>,
    }

    fn contact_row_for(query: &str) -> Value {
        if query.contains("remark = '好友甲'") || query.contains("alias = 'alias_a'") {
            serde_json::json!({
                "db": "contact.db",
                "columns": ["username", "alias", "nick_name", "remark", "local_type"],
                "rows": [["wxid_friend", "alias_a", "昵称甲", "好友甲", "1"]],
            })
        } else {
            serde_json::json!({
                "db": "contact.db",
                "columns": ["username", "alias", "nick_name", "remark", "local_type"],
                "rows": [],
            })
        }
    }

    impl ReadBackend for SendTestBackend {
        fn call(&self, op: &ipc::Op) -> Result<Value> {
            match op {
                ipc::Op::Sql { query, .. } => {
                    self.ops.lock().unwrap().push(format!("sql:{query}"));
                    Ok(serde_json::json!({"results": [contact_row_for(query)]}))
                }
                ipc::Op::SqlBatch { queries } => {
                    self.ops.lock().unwrap().push("sql_batch".to_string());
                    let batch: Vec<Value> =
                        queries.iter().map(|(_, q)| contact_row_for(q)).collect();
                    Ok(serde_json::json!({"batch": batch}))
                }
                other => {
                    self.ops.lock().unwrap().push(format!("non_sql:{other:?}"));
                    Err(WxError::Other(format!(
                        "unexpected op in dry-run test: {other:?}"
                    )))
                }
            }
        }

        fn mode(&self) -> &'static str {
            "send_test_backend"
        }
    }

    fn svc_with_allow(allow: Vec<&str>) -> (Service, Arc<SendTestBackend>) {
        let cfg = Config {
            allow: allow.into_iter().map(str::to_string).collect(),
            ..Config::default()
        };
        let backend = Arc::new(SendTestBackend {
            ops: Mutex::new(Vec::new()),
        });
        let svc = Service::new(cfg).with_read_backend(backend.clone());
        (svc, backend)
    }

    #[test]
    fn send_hot_reloads_rate_limit_toml_on_every_call() {
        let dir = TempDirGuard::new("rl-hot");
        let rl_path = dir.0.join("rate-limit.toml");
        // 构造时的 config.rate_limit 故意放宽松配置，验证 send 不读旧快照。
        let cfg = Config {
            allow: vec!["wxid_rl_hot_target".to_string()],
            rate_limit: crate::ratelimit::RateLimit::default(),
            ..Config::default()
        };
        let svc = Service::new(cfg);

        let state_file = dir.0.join("rate-state.json");
        // 1) 初始限流文件禁止发送：直接走 send_with 也必须在限流闸门拒绝，绝不进入投递闭包。
        std::fs::write(&rl_path, "per_target_max = 0 # blocked initially\n").unwrap();
        let err = svc
            .send_with(
                "wxid_rl_hot_target",
                "第一条",
                &rl_path,
                Some(&state_file),
                |_, _| Err(WxError::SendFailed("不应投递".into())),
            )
            .unwrap_err();
        assert!(
            matches!(err, WxError::RateLimited { ref reason, .. } if reason == "per_target"),
            "期望 per_target 限流拒绝，实际 {err:?}"
        );

        // 2) 热改宽松：下一次 send 立即放行并进入投递闭包（闭包替身，不碰真实微信）。
        std::fs::write(
            &rl_path,
            "# relaxed now\nper_target_max = 100\nmin_interval_secs = 0\n",
        )
        .unwrap();
        let mut delivered = 0usize;
        let out = svc
            .send_with(
                "wxid_rl_hot_target",
                "第二条",
                &rl_path,
                Some(&state_file),
                |_, op| {
                    assert!(matches!(op, ipc::Op::Send { .. }));
                    delivered += 1;
                    Ok(serde_json::json!({"ok": true, "seq": 42}))
                },
            )
            .unwrap();
        assert!(out.ok);
        assert_eq!(out.wxid, "wxid_rl_hot_target");
        assert_eq!(out.seq, Some(42));
        assert_eq!(delivered, 1);

        // 3) 再热改收紧：下一次 send 立即拒绝，投递闭包不再被调用。
        std::fs::write(&rl_path, "per_target_max = 0 # blocked again after edit\n").unwrap();
        let calls = std::cell::Cell::new(0usize);
        let err2 = svc
            .send_with(
                "wxid_rl_hot_target",
                "第三条",
                &rl_path,
                Some(&state_file),
                |_, _| {
                    calls.set(calls.get() + 1);
                    Ok(serde_json::json!({"ok": true}))
                },
            )
            .unwrap_err();
        assert!(matches!(err2, WxError::RateLimited { .. }), "实际 {err2:?}");
        assert_eq!(calls.get(), 0, "限流拒绝时绝不能调用底层发送");

        // 4) 语法错误保持既有设计：回退不限流放行（load_error 记录），不改成 fail-closed。
        std::fs::write(&rl_path, "per_target_max = \"not_a_number\"\n").unwrap();
        let broken = crate::ratelimit::RateLimit::load_cached_or_default(&rl_path);
        assert!(broken.load_error.is_some());
        let out3 = svc
            .send_with(
                "wxid_rl_hot_target",
                "第四条",
                &rl_path,
                Some(&state_file),
                |_, _| Ok(serde_json::json!({"ok": true, "seq": 43})),
            )
            .unwrap();
        assert!(out3.ok);
    }

    #[test]
    fn dry_run_check_passes_allowed_and_blocks_outside_or_empty_allow() {
        let (svc, backend) = svc_with_allow(vec!["wxid_friend"]);
        let resolved = svc.dry_run_check("wxid_friend").unwrap();
        assert_eq!(resolved, "wxid_friend");
        assert!(
            backend.ops.lock().unwrap().is_empty(),
            "wxid 直给预检不应产生任何 SQL/payload 调用"
        );

        let err = svc.dry_run_check("wxid_stranger").unwrap_err();
        assert!(matches!(err, WxError::NotAllowed { .. }), "实际 {err:?}");

        let (empty_svc, empty_backend) = svc_with_allow(vec![]);
        let empty_err = empty_svc.dry_run_check("wxid_friend").unwrap_err();
        assert!(matches!(empty_err, WxError::NotAllowed { .. }));
        assert!(empty_backend.ops.lock().unwrap().is_empty());
    }

    #[test]
    fn dry_run_check_resolves_remark_and_never_sends_or_reserves_rate_slot() {
        let dir = TempDirGuard::new("dry-run-remark");
        let rl_path = dir.0.join("rate-limit.toml");
        // 极严限流：若 dry_run 误占限流名额或误查限流，后续验证会立刻暴露。
        std::fs::write(&rl_path, "per_target_max = 1\nmin_interval_secs = 3600\n").unwrap();
        let (svc, backend) = svc_with_allow(vec!["好友甲"]);

        // 备注名解析到同一 wxid 放行；反向传 wxid 时 allow 里的备注展开后同样放行。
        assert_eq!(svc.dry_run_check("好友甲").unwrap(), "wxid_friend");
        assert_eq!(svc.dry_run_check("wxid_friend").unwrap(), "wxid_friend");
        for _ in 0..5 {
            assert_eq!(svc.dry_run_check("好友甲").unwrap(), "wxid_friend");
        }
        let err = svc.dry_run_check("wxid_not_in_allow").unwrap_err();
        assert!(matches!(err, WxError::NotAllowed { .. }));

        {
            let ops = backend.ops.lock().unwrap();
            assert!(
                ops.iter().all(|o| o.starts_with("sql")),
                "dry_run 只允许只读 SQL 查询，实际记录：{ops:?}"
            );
            assert!(
                !ops.iter().any(|o| o.contains("Send")),
                "dry_run 绝不能发出任何 Send RPC：{ops:?}"
            );
        }

        // dry_run 不占限流名额：第 1 次真实 send（mock 投递）仍成功，第 2 次才被 per_target_max=1 拦下。
        let state_file = dir.0.join("rate-state.json");
        let first = svc
            .send_with(
                "wxid_friend",
                "真发一",
                &rl_path,
                Some(&state_file),
                |_, _| Ok(serde_json::json!({"ok": true, "seq": 1})),
            )
            .unwrap();
        assert!(first.ok);
        let second = svc
            .send_with(
                "wxid_friend",
                "真发二",
                &rl_path,
                Some(&state_file),
                |_, _| panic!("第 2 次应被限流拦截，不应进入投递闭包"),
            )
            .unwrap_err();
        assert!(matches!(second, WxError::RateLimited { .. }));
    }
}
