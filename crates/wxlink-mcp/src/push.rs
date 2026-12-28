//! 服务端推送：engine 事件 -> MCP `notifications/message`。
//!
//! # 架构（v4：engine 具名订阅者）
//!
//! ```text
//! 微信 -> engine 监视线程（WatchHub 按订阅并集盯表） -> engine 按订阅分发
//!                                                       │
//!                                                       ▼
//!                                             wxlink-mcp 订阅线程
//!                                               （本地再按表过滤一次）
//!                                                       │
//!                                                       ▼
//!                                            MCP notifications/message
//! ```
//!
//! # 为什么必须用具名订阅（subscriber）
//!
//! engine 里底层监视线程只有一套，bot 自动回复、GUI、MCP 推送各自是逻辑订阅方。
//! 旧版 MCP 每次启动和重连都发不带 `subscriber` 的 `watch_set`，停止时发
//! `{running: false}`，会直接覆盖或停掉 bot / legacy 的监控目标。
//!
//! 现在 MCP 固定使用本进程唯一的具名订阅 `mcp:<pid>-<启动毫秒>`：
//!
//! 1. `start` 与订阅线程重连只发 `{running: true, targets, subscriber}`
//! 2. `stop` 只发 `{running: false, subscriber}` 撤销自己的订阅
//! 3. engine 广播的是并集或按订阅分发的事件，MCP 本地仍按 `allowed_tables`
//!    过滤一遍，绝不把别的订阅会话的消息推给本 AI 客户端
//!
//! # 为什么去重文件按实例分命名空间
//!
//! 同一台机器可能同时跑两个 MCP 进程（例如两个 AI 客户端各连一个）。
//! 若它们共用一份去重集合，A 推过的消息会让 B 把「B 从没见过的消息」判成重复。
//! 因此每个实例只往自己的 `inst-<pid>` 命名空间写，内存里也只查自己的集合；
//! 只有进程首次启动（重启场景）才从磁盘各命名空间的并集播种，避免重启重推历史。

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use wxlink_ipc::pipe::connect_named;
use wxlink_ipc::{event, Op, Request, ServerMsg, PROTO_VERSION};
use wxlink_message::session::is_msg_table;
use wxlink_message::table_of;

const MAX_SEEN: usize = 5000;
const MAX_NAMESPACES: usize = 8;
const SEEN_VERSION: u64 = 2;
const SEEN_FILE_NAME: &str = "wxlink-push-seen.json";

pub(crate) use crate::io_bus::{emit_json, Out};

/// 推送管理器（全局单例）。
pub struct Pusher {
    out: Option<Out>,
    level: String,
    /// 订阅线程是否应当继续跑
    running: Arc<AtomicBool>,
    /// 监控目标（空 = 没在监控）
    targets: Vec<String>,
    /// 本订阅允许的引擎消息表名集合（由 targets 预计算）
    allowed_tables: BTreeSet<String>,
    /// 目标中 `@chatroom` 群会话对应的消息表名集合
    group_tables: BTreeSet<String>,
    /// 是否过滤自己发的消息（默认 true）
    skip_self: bool,
    pushed: u64,
    skipped_self: u64,
    /// 本实例内存去重表（只属于本实例，不受并发 MCP 写入影响）
    seen: HashSet<String>,
    /// FIFO 写入顺序，避免按字典序误淘汰最近消息并把内存去重表控制在 5000 条内
    seen_order: VecDeque<String>,
    /// 自上次成功落盘后是否有新 key 插入；干净退出据此跳过写盘，避免无变化也刷 mtime。
    seen_dirty: bool,
    /// 落盘去重命名空间：`inst-<pid>`，进程内固定（与每次变的订阅连接标识分开）
    ns: String,
}

impl Pusher {
    /// 只有脏标记为真才克隆去重快照，让停止/正常退出在干净状态下零磁盘 I/O。
    fn dirty_seen_snapshot(&self) -> Option<(String, VecDeque<String>)> {
        if self.seen_dirty {
            Some((self.ns.clone(), self.seen_order.clone()))
        } else {
            None
        }
    }
}

static PUSHER: OnceLock<Mutex<Pusher>> = OnceLock::new();
static SUBSCRIBER_ID: OnceLock<String> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn lock_pusher() -> std::sync::MutexGuard<'static, Pusher> {
    pusher().lock().unwrap_or_else(|e| e.into_inner())
}

fn pusher() -> &'static Mutex<Pusher> {
    PUSHER.get_or_init(|| {
        let (seen, seen_order) = load_seen();
        Mutex::new(Pusher {
            out: None,
            level: "info".to_string(),
            running: Arc::new(AtomicBool::new(false)),
            targets: Vec::new(),
            allowed_tables: BTreeSet::new(),
            group_tables: BTreeSet::new(),
            skip_self: true,
            pushed: 0,
            skipped_self: 0,
            seen,
            seen_order,
            seen_dirty: false,
            ns: instance_namespace(std::process::id()),
        })
    })
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn make_subscriber_id(pid: u32, started_ms: u128) -> String {
    format!("mcp:{pid}-{started_ms}")
}

/// 本 MCP 进程的具名订阅 ID；整个进程固定，start/stop/重连共用同一个。
fn subscriber_id() -> &'static str {
    SUBSCRIBER_ID
        .get_or_init(|| make_subscriber_id(std::process::id(), now_millis()))
        .as_str()
}

fn instance_namespace(pid: u32) -> String {
    format!("inst-{pid}")
}

/// 构造 engine `watch_set` 参数（纯函数）。
///
/// `running == true` 时带 `targets`；`running == false` 只撤订阅，始终带非空 `subscriber`。
fn build_watch_params(running: bool, targets: &[String], subscriber: &str) -> Value {
    if running {
        json!({
            "running": true,
            "targets": targets,
            "subscriber": subscriber,
        })
    } else {
        json!({
            "running": false,
            "subscriber": subscriber,
        })
    }
}

/// 把会话 id / 表名 targets 预计算成允许表集合与群表集合（纯函数）。
fn build_target_tables(targets: &[String]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut allowed = BTreeSet::new();
    let mut groups = BTreeSet::new();
    for t in targets {
        if is_msg_table(t) {
            allowed.insert(t.clone());
        } else {
            allowed.insert(table_of(t));
        }
        if t.ends_with("@chatroom") {
            groups.insert(table_of(t));
        }
    }
    (allowed, groups)
}

fn data_dir() -> PathBuf {
    if let Some(paths) = wxlink_paths::RuntimePaths::active() {
        return paths.data_dir();
    }
    // MCP main 不激活 RuntimePaths，用 wxlink_paths 的统一解析拿到与 engine 相同的
    // 数据根（兼容 --data-dir、WXLINK_DATA_DIR、便携目录），不在此处自行拼环境变量。
    let args: Vec<String> = std::env::args().skip(1).collect();
    wxlink_paths::plan_for_args(&args)
        .map(|plan| plan.data_root.join("data"))
        .unwrap_or_else(|_| std::env::temp_dir())
}

fn seen_path() -> PathBuf {
    data_dir().join(SEEN_FILE_NAME)
}

fn legacy_seen_path() -> PathBuf {
    std::env::temp_dir().join(SEEN_FILE_NAME)
}

/// 保留序列尾部最多 `cap` 个不重复 key（保持从旧到新顺序）。
fn tail_unique<'a>(items: impl DoubleEndedIterator<Item = &'a String>, cap: usize) -> Vec<String> {
    if cap == 0 {
        return Vec::new();
    }
    let mut set = HashSet::new();
    let mut rev = Vec::new();
    for k in items.rev() {
        if k.is_empty() {
            continue;
        }
        if set.insert(k.as_str()) {
            rev.push(k.clone());
            if rev.len() >= cap {
                break;
            }
        }
    }
    rev.reverse();
    rev
}

/// 解析去重文件为「按时间从旧到新排列的命名空间列表」，每个列表内 key 也是从旧到新。
///
/// 兼容两种格式：
/// - 旧版纯数组 `["db|table|lid", ...]`（视作 `"legacy"` 命名空间）
/// - 新版 `{ "version": 2, "namespaces": { "<ns>": [...] }, "namespace_order": [...] }`
fn namespace_entries(v: &Value) -> Vec<(String, Vec<String>)> {
    if let Some(arr) = v.as_array() {
        let keys: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if keys.is_empty() {
            return Vec::new();
        }
        return vec![("legacy".to_string(), keys)];
    }

    let Some(obj) = v.get("namespaces").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, val) in obj {
        if k.is_empty() {
            continue;
        }
        if let Some(arr) = val.as_array() {
            let list = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            map.insert(k.clone(), list);
        }
    }

    let mut ordered_ns: Vec<String> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    if let Some(order) = v.get("namespace_order").and_then(Value::as_array) {
        for name in order.iter().filter_map(Value::as_str) {
            if map.contains_key(name) && used.insert(name.to_string()) {
                ordered_ns.push(name.to_string());
            }
        }
    }
    // 没有 `namespace_order`（外部手写或早期 v2 文件）时按字典序兜底，保证结果确定。
    for k in map.keys() {
        if used.insert(k.clone()) {
            ordered_ns.push(k.clone());
        }
    }

    let mut out = Vec::with_capacity(ordered_ns.len());
    for k in ordered_ns {
        if let Some(list) = map.remove(&k) {
            out.push((k, list));
        }
    }
    out
}

/// 首次创建本实例命名空间时，从已有各命名空间的 key 并集播种 `seen`（纯函数）。
///
/// 返回 `(HashSet, FIFO VecDeque)`，最多保留最近 `cap` 个不重复 key。
/// 各命名空间从各自末尾向前 round-robin 取键：若简单拼接后截尾，排在前面的实例近期键会全被末位实例挤掉。
fn seed_from_namespaces(existing_json: &str, cap: usize) -> (HashSet<String>, VecDeque<String>) {
    if cap == 0 {
        return Default::default();
    }
    let Ok(v) = serde_json::from_str::<Value>(existing_json) else {
        return Default::default();
    };
    let entries = namespace_entries(&v);
    let mut cursors: Vec<usize> = entries.iter().map(|(_, list)| list.len()).collect();
    let mut seen = HashSet::new();
    let mut newest_first = Vec::new();

    'pick: loop {
        let mut picked_this_round = false;
        for (i, (_, list)) in entries.iter().enumerate() {
            // 已入选或空的 key 在本命名空间内直接越过，把本轮名额留给真正的新 key。
            while cursors[i] > 0 {
                cursors[i] -= 1;
                let key = &list[cursors[i]];
                if key.is_empty() || !seen.insert(key.clone()) {
                    continue;
                }
                newest_first.push(key.clone());
                picked_this_round = true;
                break;
            }
            if newest_first.len() >= cap {
                break 'pick;
            }
        }
        if !picked_this_round {
            break;
        }
    }

    // 上面按从新到旧选出，翻回从旧到新以维持 FIFO 淘汰顺序。
    newest_first.reverse();
    (seen, VecDeque::from(newest_first))
}

enum SeenKeysRef<'a> {
    Stored(&'a [String]),
    Current {
        keys: &'a VecDeque<String>,
        cap: usize,
    },
}

impl Serialize for SeenKeysRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeSeq;
        match self {
            Self::Stored(list) => list.serialize(serializer),
            Self::Current { keys, cap } => {
                // 内存里的 seen_order 已由 insert_seen 保证无重复；序列化时只借用尾部视图，不再克隆整串。
                let take = (*cap).min(keys.len());
                let skip = keys.len() - take;
                let mut seq = serializer.serialize_seq(Some(take))?;
                for key in keys.iter().skip(skip) {
                    seq.serialize_element(key)?;
                }
                seq.end()
            }
        }
    }
}

#[derive(Serialize)]
struct SeenFileRef<'a> {
    version: u64,
    namespaces: BTreeMap<&'a str, SeenKeysRef<'a>>,
    namespace_order: Vec<&'a str>,
}

/// 把本实例命名空间合并进磁盘 JSON，并清理超出上限的最旧命名空间。
///
/// 只替换 `namespaces[ns]`，绝不用本实例的内存集合覆盖别的实例的命名空间。
/// 字段名与 v2 原格式完全一致，旧版本可直接读取本函数写出的文件。
fn merge_namespace_on_disk(
    existing_json: &str,
    ns: &str,
    keys: &VecDeque<String>,
    cap: usize,
) -> Result<String, serde_json::Error> {
    let parsed = serde_json::from_str::<Value>(existing_json).unwrap_or(Value::Null);
    let mut entries = namespace_entries(&parsed);
    entries.retain(|(name, _)| name != ns);
    for (_, list) in &mut entries {
        // 未超限的其它命名空间原样保留，避免每次落盘都 tail_unique 重排克隆一遍。
        if list.len() > cap {
            *list = tail_unique(list.iter(), cap);
        }
    }
    // 末尾追加本实例命名空间后超上限时，淘汰最久未更新的旧命名空间。
    while entries.len() + 1 > MAX_NAMESPACES {
        entries.remove(0);
    }

    let mut namespaces: BTreeMap<&str, SeenKeysRef<'_>> = BTreeMap::new();
    let mut order: Vec<&str> = Vec::with_capacity(entries.len() + 1);
    for (name, list) in &entries {
        namespaces.insert(name.as_str(), SeenKeysRef::Stored(list));
        order.push(name.as_str());
    }
    namespaces.insert(ns, SeenKeysRef::Current { keys, cap });
    order.push(ns);

    serde_json::to_string(&SeenFileRef {
        version: SEEN_VERSION,
        namespaces,
        namespace_order: order,
    })
}

/// 原子写文件：先写同目录唯一临时文件再 rename，避免多进程共写同一 `.tmp` 撞名。
fn write_seen_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "json.{}-{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = std::fs::write(&tmp, body.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Windows 上索引器或并发读者可能瞬时占句柄，短暂重试后再放弃并清理临时文件。
    let mut last_err = None;
    for attempt in 0..3 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("替换去重文件失败")))
}

fn load_seen_from_paths(
    path: &Path,
    legacy_temp_path: &Path,
    cap: usize,
) -> (HashSet<String>, VecDeque<String>) {
    match std::fs::read_to_string(path) {
        Ok(text) => seed_from_namespaces(&text, cap),
        Err(_) => {
            // 新路径文件尚不存在时一次性从旧 %TEMP% 文件读种子（只读，不删用户旧文件）。
            std::fs::read_to_string(legacy_temp_path)
                .map(|text| seed_from_namespaces(&text, cap))
                .unwrap_or_default()
        }
    }
}

fn save_seen_to_path(
    path: &Path,
    ns: &str,
    order: &VecDeque<String>,
    cap: usize,
) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let merged =
        merge_namespace_on_disk(&existing, ns, order, cap).map_err(std::io::Error::other)?;
    write_seen_atomic(path, &merged)
}

fn load_seen() -> (HashSet<String>, VecDeque<String>) {
    load_seen_from_paths(&seen_path(), &legacy_seen_path(), MAX_SEEN)
}

/// 写盘在锁外执行；只有写成功且期间没有新 key 插入才清脏标记，避免把并发新增键误判为已落盘。
fn persist_seen_snapshot(snapshot: Option<(String, VecDeque<String>)>) {
    let Some((ns, snap)) = snapshot else { return };
    match save_seen_to_path(&seen_path(), &ns, &snap, MAX_SEEN) {
        Ok(()) => {
            let mut p = lock_pusher();
            if p.seen_order == snap {
                p.seen_dirty = false;
            }
        }
        Err(e) => tracing::warn!("保存 MCP 推送去重状态失败: {e}"),
    }
}

/// 插入去重 key；新 key 返回 true 并维护 FIFO 上限，重复 key 返回 false（纯内存操作）。
fn insert_seen(
    set: &mut HashSet<String>,
    order: &mut VecDeque<String>,
    key: String,
    cap: usize,
) -> bool {
    if !set.insert(key.clone()) {
        return false;
    }
    order.push_back(key);
    while order.len() > cap {
        if let Some(old) = order.pop_front() {
            set.remove(&old);
        }
    }
    true
}

fn value_as_key_part(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        s.to_string()
    } else if let Some(n) = v.as_i64() {
        n.to_string()
    } else if let Some(n) = v.as_u64() {
        n.to_string()
    } else {
        String::new()
    }
}

/// 三元组 `db|table|local_id`：跨分片库不撞号，且字符串/数字 local_id 归一成同一 key。
fn message_key(data: &Value) -> String {
    format!(
        "{}|{}|{}",
        value_as_key_part(&data["db"]),
        value_as_key_part(&data["table"]),
        value_as_key_part(&data["local_id"]),
    )
}

pub fn init(out: Out) {
    let mut p = lock_pusher();
    p.out = Some(out);
}

pub fn set_level(level: &str) {
    let mut p = lock_pusher();
    p.level = level.to_string();
}

/// 级别过滤：业务事件用 info，客户端设到 warning 以上就不再打扰。
fn should_emit(level: &str) -> bool {
    !matches!(
        level,
        "warning" | "error" | "critical" | "alert" | "emergency"
    )
}

/// 启动推送：立即返回，后台订阅线程负责长连接注册/恢复具名订阅并转发本订阅事件。
/// engine 暂未启动或稍后重启都不会让 `start` 硬失败，也不影响 bot / legacy 订阅。
pub fn start(targets: Vec<String>, skip_self: bool) -> Result<Value, String> {
    if targets.is_empty() {
        return Err("必须指定 targets（至少一个会话 id）".into());
    }

    let running = Arc::new(AtomicBool::new(true));
    let (allowed_tables, group_tables) = build_target_tables(&targets);
    {
        let mut p = lock_pusher();
        if p.running.load(Ordering::SeqCst) {
            return Err("推送已经在运行，先调用 wx_watch_stop".into());
        }
        p.running = running.clone();
        p.targets = targets.clone();
        p.allowed_tables = allowed_tables;
        p.group_tables = group_tables;
        p.skip_self = skip_self;
        p.pushed = 0;
        p.skipped_self = 0;
    }

    // 具名订阅只由长连接线程提交并绑定 owner：若先用短连接发一次 WatchSet，短连接断开
    // 会立刻触发属主清理，随后长连接再 upsert，造成 engine 侧订阅抖动。
    let sub = subscriber_id();
    let targets_for_thread = targets.clone();
    let running_for_thread = running.clone();
    let sub_for_thread = sub.to_string();
    if let Err(e) = std::thread::Builder::new()
        .name("mcp-event-sub".into())
        .spawn(move || subscribe_loop(running_for_thread, targets_for_thread, sub_for_thread))
    {
        let mut p = lock_pusher();
        running.store(false, Ordering::SeqCst);
        p.targets.clear();
        p.allowed_tables.clear();
        p.group_tables.clear();
        return Err(format!("启动订阅线程失败: {e}"));
    }

    Ok(json!({
        "ok": true,
        "targets": targets,
        "skip_self": skip_self,
        "subscriber": sub,
        "note": "监控由 engine 执行，MCP 正在后台连接 engine 并订阅/重连本订阅 targets 的事件（只转发本地过滤后属于 targets 的消息）"
    }))
}

/// 退避睡眠，每 50ms 检查一次运行标志；正常睡满返回 true，被要求停止返回 false。
fn sleep_while_running(running_flag: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while running_flag.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
    false
}

/// 订阅线程：挂一条长连接，把本订阅的 engine message 事件转成 MCP 通知。
///
/// # 为什么断开要重连
///
/// engine 可能重启（用户关掉重开、崩溃后 GUI 拉起新的）。重连时只恢复本进程的
/// 具名订阅，绝不发不带 `subscriber` 的全局 watch_set。
///
/// # 为什么用 `recv_timeout(500ms)` 而不是 `has_data()` + 阻塞 `recv()`
///
/// `has_data()` 看到第一个字节就为真，随后 `recv()` 会阻塞等半帧补齐；若对端发了一半停摆，
/// `wx_watch_stop` 就会一直卡在 `recv()` 上，长连接和 engine 侧具名订阅都残留。
/// `recv_timeout` 超时返回 `Ok(None)` 并保留半帧缓冲，下一轮继续拼同一帧，同时每 500ms
/// 回循环头检查停止标志与订阅确认超时。所有失败出口统一在循环尾部退避一次并指数增长，
/// 且只有收到 `WatchSet` 的成功响应才重置 `backoff_ms`（被 engine 拒绝不能按 500ms 死刷）。
fn subscribe_loop(running_flag: Arc<AtomicBool>, targets: Vec<String>, subscriber: String) {
    const WATCH_ACK_TIMEOUT: Duration = Duration::from_secs(10);
    let mut backoff_ms = 500u64;

    while running_flag.load(Ordering::SeqCst) {
        let reconnect_reason: Option<String> = 'attempt: {
            let pipe = wxlink_ipc::pipe::active_pipe_name();
            let mut conn = match connect_named(&pipe, 2000) {
                Ok(c) => c,
                Err(e) => break 'attempt Some(format!("订阅 engine 失败: {e}")),
            };

            if !running_flag.load(Ordering::SeqCst) {
                break 'attempt None;
            }

            // WatchSet 在 engine 归 ReadChat：订阅直连原始管道不经 forward，也必须带 mcp 来源，
            // 否则禁了 MCP read_chat 后推送订阅会被 engine 当成 Other 主体放行。
            let params = match build_watch_params(true, &targets, &subscriber) {
                Value::Object(m) => crate::access_gate::with_mcp_origin(m),
                _ => crate::access_gate::with_mcp_origin(serde_json::Map::new()),
            };
            let req = Request {
                id: 1,
                v: PROTO_VERSION,
                op: Op::WatchSet.as_str().to_string(),
                params,
            };
            let req_id = req.id;
            let text = match serde_json::to_string(&req) {
                Ok(t) => t,
                Err(e) => break 'attempt Some(format!("订阅请求序列化失败: {e}")),
            };
            if let Err(e) = conn.send(&text) {
                break 'attempt Some(format!("发送订阅 WatchSet 失败: {e}"));
            }

            let ack_deadline = Instant::now() + WATCH_ACK_TIMEOUT;
            let mut subscribed = false;
            loop {
                if !running_flag.load(Ordering::SeqCst) {
                    break 'attempt None;
                }
                if !subscribed && Instant::now() >= ack_deadline {
                    break 'attempt Some("等待 WatchSet 订阅确认超时".to_string());
                }
                match conn.recv_timeout(Duration::from_millis(500)) {
                    Ok(Some(text)) => match ServerMsg::parse(&text) {
                        Ok(ServerMsg::Event(ev)) => {
                            if ev.event == event::MESSAGE {
                                forward_message(&ev.data);
                            }
                        }
                        Ok(ServerMsg::Response(r)) => {
                            if r.id != req_id {
                                continue;
                            }
                            if r.ok {
                                if !subscribed {
                                    subscribed = true;
                                    backoff_ms = 500;
                                    emit_log("info", "已订阅 engine 事件（具名订阅）");
                                }
                            } else {
                                let msg = r
                                    .error
                                    .map(|e| e.message)
                                    .unwrap_or_else(|| "watch_set 拒绝".into());
                                break 'attempt Some(format!(
                                    "订阅 WatchSet 被 engine 拒绝: {msg}"
                                ));
                            }
                        }
                        Err(_) => {}
                    },
                    Ok(None) => continue,
                    Err(e) => {
                        break 'attempt Some(format!("订阅连接读取失败（engine 可能已断开）: {e}"));
                    }
                }
            }
        };

        let Some(reason) = reconnect_reason else {
            return;
        };
        if !running_flag.load(Ordering::SeqCst) {
            return;
        }
        // conn 已随上面的块退出 drop：先断开旧长连接再退避，让 engine 回收旧订阅属主关系。
        emit_log("warn", &format!("{reason}，{backoff_ms}ms 后重连"));
        if !sleep_while_running(&running_flag, Duration::from_millis(backoff_ms)) {
            return;
        }
        backoff_ms = (backoff_ms * 2).min(10_000);
    }
}

fn table_allowed(allowed_tables: &BTreeSet<String>, data: &Value) -> bool {
    data.get("table")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .is_some_and(|t| allowed_tables.contains(t))
}

fn should_forward_inner(
    targets_tables: &BTreeSet<String>,
    skip_self: bool,
    data: &Value,
    skip_target_filter: bool,
) -> bool {
    if !skip_target_filter && !table_allowed(targets_tables, data) {
        return false;
    }
    !(skip_self
        && data
            .get("is_self")
            .and_then(Value::as_bool)
            .unwrap_or(false))
}

/// 是否应当把这条 engine message 事件推给本 MCP 客户端（纯函数）。
///
/// 表不在 `targets_tables` 里一律不推：即使 engine 按并集广播，也不会把别的
/// 订阅会话（如 bot 的目标）推给本客户端；事件缺 `table` 时保守不推。
fn should_forward(targets_tables: &BTreeSet<String>, skip_self: bool, data: &Value) -> bool {
    should_forward_inner(targets_tables, skip_self, data, false)
}

/// 群聊判定优先级：显式 `is_group` 布尔值 > `conversation_id` / `group_tables` > 旧字段兜底。
fn resolve_is_group(data: &Value, group_tables: &BTreeSet<String>) -> bool {
    if let Some(flag) = data.get("is_group").and_then(Value::as_bool) {
        return flag;
    }
    let table_is_group = data
        .get("table")
        .and_then(Value::as_str)
        .is_some_and(|t| group_tables.contains(t));
    if let Some(conv) = data
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return conv.ends_with("@chatroom") || table_is_group;
    }
    table_is_group
        || data
            .get("group_sender")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
}

fn field_or_null(data: &Value, key: &str) -> Value {
    data.get(key).cloned().unwrap_or(Value::Null)
}

fn non_empty_str_field(data: &Value, key: &str) -> Option<Value> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_string()))
}

/// 构造推送 `params.data`（纯函数），字段集合与 `docs/PUSH.md` 完全一致。
fn build_push_data(data: &Value, is_group: bool) -> Value {
    let key = message_key(data);
    let sender_wxid = non_empty_str_field(data, "sender_wxid")
        .or_else(|| non_empty_str_field(data, "group_sender"))
        .unwrap_or(Value::Null);
    let at_users = match data.get("at_users") {
        Some(v @ Value::Array(_)) => v.clone(),
        _ => json!([]),
    };
    json!({
        "event": "message",
        "db": field_or_null(data, "db"),
        "table": field_or_null(data, "table"),
        "local_id": field_or_null(data, "local_id"),
        "id": key.clone(),
        "msg_key": key,
        "time": field_or_null(data, "time"),
        "type": field_or_null(data, "type"),
        "kind": field_or_null(data, "kind"),
        "text": field_or_null(data, "text"),
        "is_self": data.get("is_self").and_then(Value::as_bool).unwrap_or(false),
        "sender_id": field_or_null(data, "sender_id"),
        "sender_wxid": sender_wxid,
        "group_sender": field_or_null(data, "group_sender"),
        "sender_name": field_or_null(data, "sender_name"),
        "is_group": is_group,
        "at_users": at_users,
        "quote_text": field_or_null(data, "quote_text"),
    })
}

/// 把一个 engine 的 message 事件转成 MCP `notifications/message`（按订阅表过滤）。
fn forward_message(data: &Value) {
    forward_message_inner(data, false);
}

fn forward_message_inner(data: &Value, skip_target_filter: bool) {
    let (out, level, is_group, snapshot) = {
        let mut p = lock_pusher();
        let is_self = data
            .get("is_self")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let forward_ok = if skip_target_filter {
            should_forward_inner(&p.allowed_tables, p.skip_self, data, true)
        } else {
            should_forward(&p.allowed_tables, p.skip_self, data)
        };
        if !forward_ok {
            // 只有属于本订阅（或自测绕过滤）且因 skip_self 被拦的消息才计入 skipped_self；
            // engine 并集里别的会话消息直接静默丢弃，不污染统计。
            if is_self
                && p.skip_self
                && (skip_target_filter || table_allowed(&p.allowed_tables, data))
            {
                p.skipped_self += 1;
            }
            return;
        }

        let key = message_key(data);
        let Pusher {
            seen, seen_order, ..
        } = &mut *p;
        if !insert_seen(seen, seen_order, key, MAX_SEEN) {
            return;
        }
        p.seen_dirty = true;
        p.pushed += 1;
        let snap = if p.pushed.is_multiple_of(20) {
            Some((p.ns.clone(), p.seen_order.clone()))
        } else {
            None
        };
        let is_group = resolve_is_group(data, &p.group_tables);
        (p.out.clone(), p.level.clone(), is_group, snap)
    };

    if should_emit(&level) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": "info",
                "logger": "wxlink",
                "data": build_push_data(data, is_group),
            }
        });

        if let Some(out) = out {
            emit_json(&out, &payload);
        }
    }

    persist_seen_snapshot(snapshot);
}

/// 往 MCP 客户端推一条 log 通知（诊断用）。
fn emit_log(level: &str, text: &str) {
    let out = { lock_pusher().out.clone() };
    let Some(out) = out else { return };
    let payload = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": level,
            "logger": "wxlink",
            "data": { "event": "log", "text": text }
        }
    });
    emit_json(&out, &payload);
}

/// 停止推送：只撤销本 MCP 的具名订阅，绝不动 bot / legacy 的监控。
pub fn stop() -> Value {
    let (snapshot, had_targets) = {
        let mut p = lock_pusher();
        p.running.store(false, Ordering::SeqCst);
        let t = std::mem::take(&mut p.targets);
        p.allowed_tables.clear();
        p.group_tables.clear();
        (p.dirty_seen_snapshot(), !t.is_empty())
    };

    // 只在有未落盘变更时补写去重状态（干净退出零磁盘 I/O、不改 mtime）；同时通知订阅线程退出并断开长连接。
    persist_seen_snapshot(snapshot);

    let sub = subscriber_id();
    let engine_stopped = call_engine(Op::WatchSet, build_watch_params(false, &[], sub)).is_ok();

    json!({
        "ok": true,
        "stopped": had_targets,
        "engine_watch_stopped": engine_stopped,
        "note": if engine_stopped {
            "已停止本推送并撤销 MCP 订阅（不影响自动回复监控）"
        } else {
            "已停止本推送，撤销 MCP 订阅请求未获 engine 确认（engine 可能已退出；长连接断开后会自动清理本订阅）"
        }
    })
}

pub fn status() -> Value {
    let p = lock_pusher();
    json!({
        "running": p.running.load(Ordering::SeqCst),
        "targets": p.targets,
        "pushed": p.pushed,
        "skipped_self": p.skipped_self,
        "seen_total": p.seen.len(),
        "level": p.level,
        "mode": "engine-subscriber"
    })
}

pub fn shutdown() {
    let snapshot = {
        let p = lock_pusher();
        p.running.store(false, Ordering::SeqCst);
        p.dirty_seen_snapshot()
    };
    persist_seen_snapshot(snapshot);
}

/// 发一个请求给 engine（一次性连接）。统一带 `client_origin="mcp"` 供 engine 访问控制识别主体。
fn call_engine(op: Op, params: Value) -> Result<Value, String> {
    let pipe = wxlink_ipc::pipe::active_pipe_name();
    let params = match params {
        Value::Object(m) => crate::access_gate::with_mcp_origin(m),
        _ => crate::access_gate::with_mcp_origin(serde_json::Map::new()),
    };
    wxlink_ipc::pipe::call_once_named(
        &pipe,
        1,
        op,
        params,
        2000,
        Some(Duration::from_secs(30)),
        None,
    )
    .map_err(|e| e.to_string())
}

/// 自测：构造一条假消息走完整推送通路（**仅供验证**）。
///
/// # 为什么需要
///
/// 真实入站消息需要别人给我发微信才能触发，自动化测试没法稳定造出来。
/// 这个钩子用真实的 `forward_message`（同一套去重、skip_self、序列化、写出逻辑，
/// 仅跳过订阅表过滤以便在任意 targets 下验证通路），消息内容由调用方指定。
///
/// # 安全
///
/// 要求设置环境变量 `WXLINK_ALLOW_SELFTEST=1`，否则拒绝 ——
/// 避免被模型误调当成「伪造消息」的入口。
pub fn selftest_emit(text: &str, from_group: bool) -> Result<Value, String> {
    if std::env::var("WXLINK_ALLOW_SELFTEST").ok().as_deref() != Some("1") {
        return Err("自测接口未启用（需要环境变量 WXLINK_ALLOW_SELFTEST=1）".into());
    }

    static SELFTEST_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SELFTEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // 构造的形状和 engine 的 message 事件一致；叠加递增序号防止同秒两次自测被去重吞掉
    let data = json!({
        "db": "message_3.db",
        "table": "Msg_selftest",
        "local_id": format!("{now}_{seq}"),
        "time": now,
        "type": 1,
        "kind": "text",
        "text": text,
        "sender_id": "2",
        "is_self": false,
        "is_group": from_group,
        "group_sender": if from_group { json!("wxid_selftest_sender") } else { Value::Null },
        "sender_name": if from_group { json!("自测发送者") } else { Value::Null },
    });

    forward_message_inner(&data, true);
    Ok(json!({ "ok": true, "emitted": text, "via": "forward_message" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering as TestOrdering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

    struct TestDirGuard {
        dir: PathBuf,
    }

    impl TestDirGuard {
        fn new() -> Self {
            let seq = TEST_SEQ.fetch_add(1, TestOrdering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wxlink-push-seen-test-dir-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn seen_file(&self) -> PathBuf {
            self.dir.join("data").join(SEEN_FILE_NAME)
        }
    }

    impl Drop for TestDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_data() -> Value {
        json!({
            "db": "message_3.db",
            "table": "Msg_9e20f478899dc29eb19741386f9343c8",
            "local_id": "847",
            "time": 1794292336,
            "type": 1,
            "kind": "text",
            "text": "你好",
            "is_self": false,
            "sender_id": "2",
            "sender_wxid": "wxid_member",
            "group_sender": null,
            "sender_name": null,
        })
    }

    #[test]
    fn push_subscriber_and_namespace_ids() {
        assert_eq!(
            make_subscriber_id(4321, 1794292336123),
            "mcp:4321-1794292336123"
        );
        assert_eq!(instance_namespace(4321), "inst-4321");
        assert_ne!(instance_namespace(4321), instance_namespace(4322));

        let id = subscriber_id();
        assert!(id.starts_with(&format!("mcp:{}-", std::process::id())));
        assert!(id.len() > format!("mcp:{}-", std::process::id()).len());
        assert_eq!(subscriber_id(), id, "同一进程订阅 ID 必须固定不变");
        assert_ne!(id, "bot");
        assert_ne!(id, "legacy");
    }

    #[test]
    fn push_build_watch_params_start_reconnect_stop() {
        let targets = vec!["wxid_alice".to_string(), "12345@chatroom".to_string()];
        let sub = "mcp:100-2000";

        let start_params = build_watch_params(true, &targets, sub);
        assert_eq!(start_params["running"], json!(true));
        assert_eq!(start_params["targets"], json!(targets));
        assert_eq!(start_params["subscriber"], json!(sub));

        // 订阅线程断线重连恢复订阅时走同一构造器（running=true）
        let reconnect_params = build_watch_params(true, &targets, sub);
        assert_eq!(reconnect_params, start_params);
        assert!(reconnect_params["subscriber"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        let stop_params = build_watch_params(false, &[], sub);
        assert_eq!(stop_params["running"], json!(false));
        assert_eq!(stop_params["subscriber"], json!(sub));
        assert!(stop_params.get("subscriber").is_some());
        assert!(stop_params["subscriber"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        // 任何情况下 stop 都不允许缺 subscriber 退化成全局停监控
        let stop_with_targets = build_watch_params(false, &targets, sub);
        assert_eq!(stop_with_targets["running"], json!(false));
        assert_eq!(stop_with_targets["subscriber"], json!(sub));
    }

    #[test]
    fn push_build_target_tables_handles_ids_and_table_names() {
        let filehelper_table = table_of("filehelper");
        let targets = vec![
            "filehelper".to_string(),
            "12345@chatroom".to_string(),
            filehelper_table.clone(),
        ];
        let (allowed, groups) = build_target_tables(&targets);
        assert!(allowed.contains(&table_of("filehelper")));
        assert!(allowed.contains(&table_of("12345@chatroom")));
        assert!(allowed.contains(&filehelper_table));
        assert_eq!(allowed.len(), 2, "表名 target 与对应会话 id 应去重合并");
        assert!(groups.contains(&table_of("12345@chatroom")));
        assert!(!groups.contains(&table_of("filehelper")));
        assert!(is_msg_table(&filehelper_table));
    }

    #[test]
    fn push_should_forward_filters_union_events_and_skip_self() {
        let mine_table = table_of("wxid_mine");
        let bot_table = table_of("wxid_bot_target");
        let mut allowed = BTreeSet::new();
        allowed.insert(mine_table.clone());

        // engine 广播并集里混入 bot 的会话 -> 不推
        let mut bot_msg = sample_data();
        bot_msg["table"] = json!(bot_table);
        assert!(!should_forward(&allowed, true, &bot_msg));
        assert!(!should_forward(&allowed, false, &bot_msg));

        // 本订阅目标表 -> 推
        let mut my_msg = sample_data();
        my_msg["table"] = json!(mine_table);
        assert!(should_forward(&allowed, true, &my_msg));

        // skip_self 开关
        my_msg["is_self"] = json!(true);
        assert!(!should_forward(&allowed, true, &my_msg));
        assert!(should_forward(&allowed, false, &my_msg));

        // 缺 table / table 为 null / table 非字符串 -> 保守不推
        let no_table = json!({"db": "message_1.db", "local_id": 1, "is_self": false});
        assert!(!should_forward(&allowed, false, &no_table));
        let null_table = json!({"table": null, "is_self": false});
        assert!(!should_forward(&allowed, false, &null_table));
    }

    #[test]
    fn push_dedup_key_includes_db_and_normalizes_local_id() {
        let mut s1 = sample_data();
        s1["db"] = json!("message_1.db");
        s1["table"] = json!("Msg_abc");
        s1["local_id"] = json!(7);
        let mut s2 = s1.clone();
        s2["db"] = json!("message_2.db");
        s2["local_id"] = json!("7");

        let k1 = message_key(&s1);
        let k2 = message_key(&s2);
        assert_eq!(k1, "message_1.db|Msg_abc|7");
        assert_eq!(k2, "message_2.db|Msg_abc|7");
        assert_ne!(k1, k2, "不同分片库相同 table+local_id 绝不能撞 key");

        let mut set = HashSet::new();
        let mut order = VecDeque::new();
        assert!(insert_seen(&mut set, &mut order, k1.clone(), 5000));
        assert!(insert_seen(&mut set, &mut order, k2.clone(), 5000));
        assert!(
            !insert_seen(&mut set, &mut order, k1, 5000),
            "同库重复三元组被去重"
        );
        assert_eq!(set.len(), 2);

        // 数字 local_id 与字符串 local_id 表示同一序号时归一成同一 key
        let mut num = s1.clone();
        num["local_id"] = json!(7);
        let mut s = s1.clone();
        s["local_id"] = json!("7");
        assert_eq!(message_key(&num), message_key(&s));
    }

    #[test]
    fn push_build_push_data_fields_and_no_drift() {
        let mut data = sample_data();
        data["at_users"] = json!(["wxid_u1", "notify@all"]);
        data["quote_text"] = json!("被引用内容");
        data["conversation_id"] = json!("12345@chatroom");
        data["extra_unknown"] = json!("不应出现在输出里");
        data["msg_key"] = json!("engine-side-key");

        let is_group = resolve_is_group(&data, &BTreeSet::new());
        let out = build_push_data(&data, is_group);
        let obj = out.as_object().unwrap();

        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = vec![
            "event",
            "db",
            "table",
            "local_id",
            "id",
            "msg_key",
            "time",
            "type",
            "kind",
            "text",
            "is_self",
            "sender_id",
            "sender_wxid",
            "group_sender",
            "sender_name",
            "is_group",
            "at_users",
            "quote_text",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected, "推送字段必须与契约完全一致，不多不少");

        assert_eq!(out["event"], json!("message"));
        assert_eq!(out["db"], json!("message_3.db"));
        assert_eq!(out["local_id"], json!("847"));
        let expected_key = "message_3.db|Msg_9e20f478899dc29eb19741386f9343c8|847";
        assert_eq!(out["id"], json!(expected_key));
        assert_eq!(out["msg_key"], json!(expected_key));
        assert_eq!(out["is_self"], json!(false));
        assert_eq!(out["is_group"], json!(true));
        assert_eq!(out["sender_wxid"], json!("wxid_member"));
        assert_eq!(out["at_users"], json!(["wxid_u1", "notify@all"]));
        assert_eq!(out["quote_text"], json!("被引用内容"));

        // 可选字段缺失时的默认值与 sender_wxid 回退
        let minimal = json!({
            "db": "message_0.db",
            "table": "Msg_a",
            "local_id": 9,
            "group_sender": "wxid_group_member",
        });
        let out2 = build_push_data(&minimal, true);
        assert_eq!(out2["id"], json!("message_0.db|Msg_a|9"));
        assert_eq!(out2["msg_key"], json!("message_0.db|Msg_a|9"));
        assert_eq!(out2["at_users"], json!([]));
        assert_eq!(out2["quote_text"], Value::Null);
        assert_eq!(out2["sender_wxid"], json!("wxid_group_member"));
        assert_eq!(out2["group_sender"], json!("wxid_group_member"));
        assert_eq!(out2["is_self"], json!(false));
        assert_eq!(out2["is_group"], json!(true));

        let empty_sender = json!({
            "db": "message_0.db",
            "table": "Msg_a",
            "local_id": "10",
            "sender_wxid": "",
            "group_sender": Value::Null,
            "at_users": "not-an-array",
        });
        let out3 = build_push_data(&empty_sender, false);
        assert_eq!(out3["sender_wxid"], Value::Null);
        assert_eq!(out3["at_users"], json!([]));
        assert_eq!(out3["is_group"], json!(false));
    }

    #[test]
    fn push_is_group_priority_and_fallbacks() {
        let mut group_tables = BTreeSet::new();
        let group_table = table_of("99@chatroom");
        group_tables.insert(group_table.clone());

        // group_sender 为 null，但 conversation_id 是群
        let d1 = json!({
            "table": "Msg_unknown",
            "conversation_id": "99@chatroom",
            "group_sender": Value::Null,
        });
        assert!(resolve_is_group(&d1, &group_tables));

        // group_sender 为 null，无 conversation_id，但 table 属于 group_tables
        let d2 = json!({
            "table": group_table,
            "group_sender": Value::Null,
        });
        assert!(resolve_is_group(&d2, &group_tables));

        // group_sender 有值，但 is_group 明确 false -> false 优先
        let d3 = json!({
            "table": group_table,
            "conversation_id": "99@chatroom",
            "group_sender": "wxid_sender",
            "is_group": false,
        });
        assert!(!resolve_is_group(&d3, &group_tables));

        // is_group 明确 true -> true
        let d4 = json!({"is_group": true, "group_sender": Value::Null});
        assert!(resolve_is_group(&d4, &group_tables));

        // 无 is_group，有非群 conversation_id -> false（即使 group_sender 意外非空）
        let d5 = json!({
            "table": "Msg_private",
            "conversation_id": "wxid_friend",
            "group_sender": "wxid_unexpected",
        });
        assert!(!resolve_is_group(&d5, &group_tables));

        // 老 engine 既无 is_group 也无 conversation_id：群表命中 -> true；都不命中再看 group_sender
        let d6 = json!({"table": "Msg_x", "group_sender": "wxid_member"});
        assert!(resolve_is_group(&d6, &group_tables));
        let d7 = json!({"table": "Msg_x", "group_sender": Value::Null});
        assert!(!resolve_is_group(&d7, &group_tables));
    }

    #[test]
    fn push_seen_legacy_array_seed_and_one_time_temp_import() {
        let legacy_json = r#"["message_0.db|Msg_a|1","message_0.db|Msg_a|2"]"#;
        let (set, order) = seed_from_namespaces(legacy_json, MAX_SEEN);
        assert_eq!(set.len(), 2);
        assert_eq!(
            order.iter().cloned().collect::<Vec<_>>(),
            vec![
                "message_0.db|Msg_a|1".to_string(),
                "message_0.db|Msg_a|2".to_string()
            ]
        );
        let (dup_set, dup_order) = seed_from_namespaces(r#"["a","b","a"]"#, MAX_SEEN);
        assert_eq!(dup_set.len(), 2);
        assert_eq!(dup_order.len(), 2);
        assert_eq!(dup_order.back().map(String::as_str), Some("a"));

        let tmp = TestDirGuard::new();
        let new_path = tmp.seen_file();
        let legacy_path = tmp.dir.join("old-temp-wxlink-push-seen.json");
        fs::write(&legacy_path, legacy_json).unwrap();

        // 新文件不存在 -> 从旧 %TEMP% 文件播种，且不删除旧文件
        let (set2, order2) = load_seen_from_paths(&new_path, &legacy_path, MAX_SEEN);
        assert_eq!(set2.len(), 2);
        assert_eq!(order2.len(), 2);
        assert!(legacy_path.exists(), "旧去重文件只读不删");

        // 播种也遵守 cap（保留最近 cap 条）
        let many: Vec<String> = (0..10).map(|i| format!("k{i}")).collect();
        let many_json = serde_json::to_string(&many).unwrap();
        let (_, capped_order) = seed_from_namespaces(&many_json, 3);
        assert_eq!(
            capped_order.into_iter().collect::<Vec<_>>(),
            vec!["k7".to_string(), "k8".to_string(), "k9".to_string()]
        );

        // 一旦新文件存在，就不再读旧 %TEMP% 文件
        fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        fs::write(
            &new_path,
            r#"{"version":2,"namespaces":{"inst-1":["k_new"]}}"#,
        )
        .unwrap();
        let (set3, _) = load_seen_from_paths(&new_path, &legacy_path, MAX_SEEN);
        assert_eq!(set3.len(), 1);
        assert!(set3.contains("k_new"));
        assert!(!set3.contains("message_0.db|Msg_a|1"));
    }

    #[test]
    fn push_seen_restart_seeds_union_and_concurrent_instances_do_not_swallow() {
        let tmp = TestDirGuard::new();
        let path = tmp.seen_file();
        let legacy = tmp.dir.join("nonexistent-legacy.json");
        let ns_a = "inst-1111";
        let ns_b = "inst-2222";

        // A、B 同时从同一份初始状态启动（各自独立内存集合）
        let (mut set_a, mut order_a) = load_seen_from_paths(&path, &legacy, MAX_SEEN);
        let (mut set_b, mut order_b) = load_seen_from_paths(&path, &legacy, MAX_SEEN);
        assert!(set_a.is_empty() && set_b.is_empty());

        // A 推了 msg1 并落盘；B 的内存集合里没有 msg1，B 仍能推自己的 msg1
        assert!(insert_seen(
            &mut set_a,
            &mut order_a,
            "db|t|msg1".to_string(),
            MAX_SEEN
        ));
        save_seen_to_path(&path, ns_a, &order_a, MAX_SEEN).unwrap();
        assert!(!set_b.contains("db|t|msg1"));
        assert!(insert_seen(
            &mut set_b,
            &mut order_b,
            "db|t|msg1".to_string(),
            MAX_SEEN
        ));
        assert!(insert_seen(
            &mut set_b,
            &mut order_b,
            "db|t|b_only".to_string(),
            MAX_SEEN
        ));
        save_seen_to_path(&path, ns_b, &order_b, MAX_SEEN).unwrap();

        // B 写盘后文件里 A 的命名空间没有被冲掉
        let disk_text = fs::read_to_string(&path).unwrap();
        let disk_json: Value = serde_json::from_str(&disk_text).unwrap();
        assert_eq!(disk_json["version"], json!(2));
        assert_eq!(
            disk_json["namespaces"][ns_a],
            json!(["db|t|msg1"]),
            "B 写盘不得覆盖 A 的命名空间"
        );
        assert_eq!(
            disk_json["namespaces"][ns_b],
            json!(["db|t|msg1", "db|t|b_only"])
        );

        // A 继续推自己的第二条消息（不因为磁盘上有 B 的 key 而吞掉）
        assert!(insert_seen(
            &mut set_a,
            &mut order_a,
            "db|t|a_second".to_string(),
            MAX_SEEN
        ));
        save_seen_to_path(&path, ns_a, &order_a, MAX_SEEN).unwrap();

        // 重启场景：新实例 C 首次创建命名空间时从现有各命名空间并集播种 -> 不重推 A/B 推过的
        let (set_c, order_c) = load_seen_from_paths(&path, &legacy, MAX_SEEN);
        assert_eq!(set_c.len(), 3);
        assert!(set_c.contains("db|t|msg1"));
        assert!(set_c.contains("db|t|b_only"));
        assert!(set_c.contains("db|t|a_second"));
        assert_eq!(order_c.len(), 3);
    }

    #[test]
    fn push_seen_merge_caps_fifo_and_prunes_oldest_namespaces() {
        // 单命名空间 FIFO cap
        let mut order = VecDeque::new();
        for i in 0..10 {
            order.push_back(format!("k{i}"));
        }
        let merged = merge_namespace_on_disk("", "inst-1", &order, 4).unwrap();
        let v: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["namespaces"]["inst-1"], json!(["k6", "k7", "k8", "k9"]));

        // 依次写入 MAX_NAMESPACES + 2 个命名空间，最旧的被淘汰
        let mut cur = String::from("{}");
        for i in 0..(MAX_NAMESPACES + 2) {
            let mut q = VecDeque::new();
            q.push_back(format!("key_{i}"));
            cur = merge_namespace_on_disk(&cur, &format!("ns{i}"), &q, MAX_SEEN).unwrap();
        }
        let v: Value = serde_json::from_str(&cur).unwrap();
        let ns_obj = v["namespaces"].as_object().unwrap();
        assert_eq!(ns_obj.len(), MAX_NAMESPACES);
        assert!(!ns_obj.contains_key("ns0"), "最旧命名空间 ns0 应被清理");
        assert!(!ns_obj.contains_key("ns1"), "次旧命名空间 ns1 应被清理");
        assert!(ns_obj.contains_key("ns2"));
        assert!(ns_obj.contains_key(&format!("ns{}", MAX_NAMESPACES + 1)));
        assert_eq!(
            v["namespace_order"][0],
            json!("ns2"),
            "namespace_order 同步淘汰最旧项"
        );

        // 更新已有命名空间会刷新其新旧次序（不会被当作最旧的淘汰）
        let mut cur2 = String::from("{}");
        for i in 0..MAX_NAMESPACES {
            let mut q = VecDeque::new();
            q.push_back(format!("v{i}"));
            cur2 = merge_namespace_on_disk(&cur2, &format!("ns{i}"), &q, MAX_SEEN).unwrap();
        }
        let mut q_new = VecDeque::new();
        q_new.push_back("v0-updated".to_string());
        cur2 = merge_namespace_on_disk(&cur2, "ns0", &q_new, MAX_SEEN).unwrap();
        let mut q_extra = VecDeque::new();
        q_extra.push_back("extra".to_string());
        cur2 = merge_namespace_on_disk(&cur2, "ns_extra", &q_extra, MAX_SEEN).unwrap();
        let v2: Value = serde_json::from_str(&cur2).unwrap();
        let ns2 = v2["namespaces"].as_object().unwrap();
        assert!(ns2.contains_key("ns0"), "刚更新过的 ns0 不能被淘汰");
        assert!(!ns2.contains_key("ns1"), "最久未更新的 ns1 被淘汰");
        assert_eq!(ns2["ns0"], json!(["v0-updated"]));
    }

    #[test]
    fn push_seen_atomic_write_no_tmp_residue_and_legacy_migrated_to_v2() {
        let tmp = TestDirGuard::new();
        let path = tmp.seen_file();
        // 预先写旧数组格式，保存后应升级为 v2 且不丢旧历史
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        fs::write(&path, r#"["old_db|Msg_old|1"]"#).unwrap();

        let mut order = VecDeque::new();
        order.push_back("new_db|Msg_new|2".to_string());
        for _ in 0..3 {
            save_seen_to_path(&path, "inst-999", &order, MAX_SEEN).unwrap();
        }

        let entries: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec![SEEN_FILE_NAME.to_string()],
            "原子替换完成后目录里不能残留 .tmp 文件"
        );

        let text = fs::read_to_string(&path).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["version"], json!(2));
        assert_eq!(v["namespaces"]["inst-999"], json!(["new_db|Msg_new|2"]));
        let (seed_set, _) = seed_from_namespaces(&text, MAX_SEEN);
        assert!(
            seed_set.contains("old_db|Msg_old|1"),
            "旧格式历史 key 迁移后不丢"
        );
        assert!(seed_set.contains("new_db|Msg_new|2"));
    }

    #[test]
    fn push_seed_round_robin_from_namespace_tails_is_fair() {
        let mut namespaces = serde_json::Map::new();
        let mut order = Vec::new();
        for n in 0..8 {
            let name = format!("ns{n}");
            let keys: Vec<String> = (0..100).map(|j| format!("ns{n}_k{j}")).collect();
            namespaces.insert(name.clone(), json!(keys));
            order.push(json!(name));
        }
        let text = json!({
            "version": 2,
            "namespaces": namespaces,
            "namespace_order": order,
        })
        .to_string();

        // 8 个命名空间各满 100 键，cap=16 时每个命名空间都必须轮到 2 个近期键。
        let (set, fifo) = seed_from_namespaces(&text, 16);
        assert_eq!(set.len(), 16);
        assert_eq!(fifo.len(), 16);
        for n in 0..8 {
            assert!(
                set.contains(&format!("ns{n}_k98")),
                "ns{n} 倒数第二键被挤掉"
            );
            assert!(set.contains(&format!("ns{n}_k99")), "ns{n} 最新键被挤掉");
        }

        // 轮转顺序验证：末尾各取一枚从新到旧累积后翻回旧->新；cap=0 不取任何键。
        let small = r#"{"version":2,"namespaces":{"a":["a1","a2"],"b":["b1","b2"]},"namespace_order":["a","b"]}"#;
        let (s2, o2) = seed_from_namespaces(small, 4);
        assert_eq!(s2.len(), 4);
        assert_eq!(
            o2,
            VecDeque::from(["b1", "a1", "b2", "a2"].map(String::from))
        );
        let (s0, o0) = seed_from_namespaces(small, 0);
        assert!(s0.is_empty() && o0.is_empty());

        // 跨命名空间重复的 key 不占满名额：重复时跳过并继续取各自更早的独有键。
        let dup = r#"{"version":2,"namespaces":{"a":["x","a1"],"b":["x","b1"]},"namespace_order":["a","b"]}"#;
        let (sd, od) = seed_from_namespaces(dup, 3);
        assert_eq!(sd.len(), 3);
        assert_eq!(od.len(), 3);
        assert!(sd.contains("x") && sd.contains("a1") && sd.contains("b1"));
    }

    #[test]
    fn push_merge_borrowed_keys_keeps_v2_wire_format() {
        let existing = json!({
            "version": 2,
            "namespaces": {
                "inst-keep": ["a0", "a0", "a1"],
                "inst-trim": ["b0", "b1", "b2", "b3", "b4"],
            },
            "namespace_order": ["inst-keep", "inst-trim"],
        })
        .to_string();
        let mut current = VecDeque::new();
        for k in ["c0", "c1", "c2", "c3", "c4"] {
            current.push_back(k.to_string());
        }

        let out = merge_namespace_on_disk(&existing, "inst-cur", &current, 3).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let root = v.as_object().unwrap();
        assert_eq!(
            root.len(),
            3,
            "v2 根对象只能有 version/namespaces/namespace_order"
        );
        assert_eq!(v["version"], json!(2));
        assert_eq!(
            v["namespaces"]["inst-keep"],
            json!(["a0", "a0", "a1"]),
            "未超 cap 的其它命名空间原样保留，不再 tail_unique 重排"
        );
        assert_eq!(
            v["namespaces"]["inst-trim"],
            json!(["b2", "b3", "b4"]),
            "超 cap 的其它命名空间仍裁到尾部上限"
        );
        assert_eq!(
            v["namespaces"]["inst-cur"],
            json!(["c2", "c3", "c4"]),
            "本实例借用 keys 并保留尾部 cap 条"
        );
        assert_eq!(
            v["namespace_order"],
            json!(["inst-keep", "inst-trim", "inst-cur"])
        );

        // 新旧版本互读：namespace_entries 与本实例 seed 都能直接消费新写出格式。
        let entries = namespace_entries(&v);
        assert_eq!(entries.len(), 3);
        let (seed_set, _) = seed_from_namespaces(&out, MAX_SEEN);
        assert!(seed_set.contains("c4") && seed_set.contains("b4") && seed_set.contains("a0"));
    }

    #[test]
    fn push_seen_dirty_snapshot_gating_and_concurrent_insert_guard() {
        let mut p = Pusher {
            out: None,
            level: "info".to_string(),
            running: Arc::new(AtomicBool::new(false)),
            targets: Vec::new(),
            allowed_tables: BTreeSet::new(),
            group_tables: BTreeSet::new(),
            skip_self: true,
            pushed: 0,
            skipped_self: 0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            seen_dirty: false,
            ns: "inst-test-dirty".to_string(),
        };
        assert!(
            p.dirty_seen_snapshot().is_none(),
            "干净状态不应产生落盘快照"
        );

        assert!(insert_seen(
            &mut p.seen,
            &mut p.seen_order,
            "k1".to_string(),
            10
        ));
        p.seen_dirty = true;
        let (ns, snap) = p.dirty_seen_snapshot().expect("脏状态必须给出快照");
        assert_eq!(ns, "inst-test-dirty");
        assert_eq!(p.seen_order, snap);

        // 快照之后若又有新 key 插入，order 不再等于快照，persist_seen_snapshot 不会误清脏标记。
        assert!(insert_seen(
            &mut p.seen,
            &mut p.seen_order,
            "k2".to_string(),
            10
        ));
        assert_ne!(p.seen_order, snap);
        p.seen_dirty = false;
        assert!(p.dirty_seen_snapshot().is_none());
    }
}
