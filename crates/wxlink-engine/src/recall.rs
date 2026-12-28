//! 实时撤回留档与扩展接口（路径 A 内置实现 + 路径 B 预留 `RecallProvider` 入口）。
//!
//! # 架构边界
//!
//! - **路径 A（`RecallMode::Archive`，内置默认）**：纯只读实时观察 `WatchedMessage`。
//!   看到普通消息时缓存其 `server_id -> 原文摘要`；随后收到 `10002` / `revokemsg` 提示时，
//!   按 `revoke_target_id`（`newmsgid` / `oldmsgid`）精确反查原文，写入本地留档文件
//!   （默认 `<data_dir>/catalog/live-recalls.json`，零侵入、零版本偏移依赖）。
//! - **路径 B（`RecallMode::External`，仅预留扩展接口）**：本仓库不内置任何修改微信进程
//!   撤回逻辑的补丁/Hook；若外部宿主注册了自定义 `RecallProvider`，可通过 `RecallHub`
//!   按统一接口查询，未注册时明确返回 `external_not_configured`。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(feature = "host")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};
use wxlink_message::WatchedMessage;

const MAX_SEEN_MESSAGES: usize = 4_000;
const MAX_RECALL_ENTRIES: usize = 500;
const MAX_RECALL_MEDIA_BYTES: u64 = 100 * 1024 * 1024;

/// 滑窗差集检测使用的最小消息标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffCandidate {
    pub db: String,
    pub local_id: String,
    pub server_id: String,
    pub created_at: i64,
}

/// 撤回捕获模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallMode {
    /// 路径 A：纯只读实时监听 + 本地留档（默认且内置）。
    Archive,
    /// 路径 B：外部扩展 `RecallProvider`（仅预留接口，默认未注册）。
    External,
}

impl RecallMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "archive" => Some(Self::Archive),
            "external" => Some(Self::External),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::External => "external",
        }
    }
}

/// 一条已留档的撤回记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallEntry {
    /// 原消息 `server_id`（为空表示未能反查到精确 ID）。
    pub server_id: String,
    /// 撤回提示消息本身的 `local_id`（供 GUI 精确挂载到提示气泡下）。
    pub tip_local_id: String,
    /// 撤回提示可读文案（如 `"Alice" 撤回了一条消息`）。
    pub tip_text: String,
    /// 所属会话 wxid / 群 id（回退到 `Msg_` 表名）。
    pub session: String,
    /// 原消息发送者展示名。
    pub sender: String,
    /// 原消息发送者 wxid。
    pub sender_wxid: String,
    /// 原消息类型（如 `text` / `image` / `video` / `file`）。
    pub orig_kind: String,
    /// 原消息正文/摘要。
    pub orig_text: String,
    /// 原消息 `local_id`（可用于定位原消息或后续媒体读取）。
    pub orig_local_id: String,
    /// 原消息所属分库（如 `message_0.db`）。
    pub orig_db: String,
    /// 原消息时间戳（秒）。
    pub orig_created_at: i64,
    /// 撤回提示时间戳（秒）。
    pub recalled_at: i64,
    /// 捕获来源：`tip`（`revokemsg` 精确命中）或 `diff`（滑窗差集兜底）。
    pub source: String,
    /// 若已即时保全被撤回图片，记录本地留档文件路径。
    pub orig_media_path: String,
}

impl RecallEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "server_id": self.server_id,
            "tip_local_id": self.tip_local_id,
            "tip_text": self.tip_text,
            "session": self.session,
            "sender": self.sender,
            "sender_wxid": self.sender_wxid,
            "orig_kind": self.orig_kind,
            "orig_text": self.orig_text,
            "orig_local_id": self.orig_local_id,
            "orig_db": self.orig_db,
            "orig_created_at": self.orig_created_at,
            "recalled_at": self.recalled_at,
            "source": self.source,
            "orig_media_path": self.orig_media_path,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let s = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let n = |k: &str| obj.get(k).and_then(Value::as_i64).unwrap_or(0);
        Some(Self {
            server_id: s("server_id"),
            tip_local_id: s("tip_local_id"),
            tip_text: s("tip_text"),
            session: s("session"),
            sender: s("sender"),
            sender_wxid: s("sender_wxid"),
            orig_kind: s("orig_kind"),
            orig_text: s("orig_text"),
            orig_local_id: s("orig_local_id"),
            orig_db: s("orig_db"),
            orig_created_at: n("orig_created_at"),
            recalled_at: n("recalled_at"),
            source: s("source"),
            orig_media_path: s("orig_media_path"),
        })
    }
}

/// 撤回留档/捕获扩展接口（路径 A 与路径 B 共用同一契约）。
pub trait RecallProvider: Send + Sync {
    fn mode(&self) -> RecallMode;
    fn observe(&self, msg: &WatchedMessage, session: &str) -> Option<RecallEntry>;
    fn list(&self, session: Option<&str>, limit: usize) -> Vec<RecallEntry>;
}

#[derive(Debug, Clone)]
struct SeenRecord {
    db: String,
    local_id: String,
    sender: String,
    sender_wxid: String,
    kind: String,
    text: String,
    created_at: i64,
    media_path: String,
}

#[derive(Debug, Default)]
struct ArchiveState {
    seen: BTreeMap<(String, String), SeenRecord>,
    seen_order: VecDeque<(String, String)>,
    /// 最近观察到消息的 `(db, table) -> session` 映射，供滑窗差集精确扫描活跃分库。
    active_tables: BTreeMap<(String, String), String>,
    recalls: Vec<RecallEntry>,
}

/// 路径 A 内置实现：有界内存索引 + 本地 JSON 持久化（可选）+ 滑窗差集 + 图片保全目录。
pub struct LiveArchiveRecall {
    store_path: Option<PathBuf>,
    media_dir: Option<PathBuf>,
    state: Mutex<ArchiveState>,
    /// 单独串行化落盘顺序：在释放 `state` 锁后再序列化与写盘，避免磁盘 I/O 阻塞主线程 `observe`/`list`。
    persist_lock: Mutex<()>,
}

impl LiveArchiveRecall {
    /// 纯内存模式（用于单测或不需要落盘的调用方）。
    pub fn in_memory() -> Self {
        Self {
            store_path: None,
            media_dir: None,
            state: Mutex::new(ArchiveState::default()),
            persist_lock: Mutex::new(()),
        }
    }

    /// 持久化模式：启动时尽力加载历史记录，新命中撤回时原子写盘，同目录创建 `recall-media`。
    pub fn open(path: PathBuf) -> Self {
        let media_dir = path.parent().map(|d| d.join("recall-media"));
        Self::open_with_media(path, media_dir)
    }

    pub fn open_with_media(path: PathBuf, media_dir: Option<PathBuf>) -> Self {
        let mut initial = ArchiveState::default();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) {
                let mut items: Vec<RecallEntry> =
                    arr.iter().filter_map(RecallEntry::from_json).collect();
                if items.len() > MAX_RECALL_ENTRIES {
                    items.truncate(MAX_RECALL_ENTRIES);
                }
                initial.recalls = items;
            }
        }
        Self {
            store_path: Some(path),
            media_dir,
            state: Mutex::new(initial),
            persist_lock: Mutex::new(()),
        }
    }

    pub fn store_path(&self) -> Option<&Path> {
        self.store_path.as_deref()
    }

    pub fn media_dir(&self) -> Option<&Path> {
        self.media_dir.as_deref()
    }

    pub fn active_tables(&self, limit: usize) -> Vec<(String, String, String)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_tables
            .iter()
            .take(limit)
            .map(|((db, table), sess)| (db.clone(), table.clone(), sess.clone()))
            .collect()
    }

    /// 按 `(session, server_id)` 保存一份即时媒体副本（原子写盘并按 100MB 上限淘汰旧文件）。
    pub fn save_media_bytes(
        &self,
        session: &str,
        server_id: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Option<PathBuf> {
        let dir = self.media_dir.as_deref()?;
        if bytes.is_empty() || bytes.len() as u64 > 24 * 1024 * 1024 {
            return None;
        }
        let safe_ext = match ext
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => "jpg",
            "png" => "png",
            "gif" => "gif",
            "webp" => "webp",
            "bmp" => "bmp",
            _ => "jpg",
        };
        let safe_session: String = session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(48)
            .collect();
        let safe_sid: String = server_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(40)
            .collect();
        if safe_sid.is_empty() {
            return None;
        }
        let _ = fs::create_dir_all(dir);
        let out = dir.join(format!("{safe_session}_{safe_sid}.{safe_ext}"));
        if !out.is_file() {
            let tmp = out.with_extension(format!("{safe_ext}.tmp"));
            fs::write(&tmp, bytes).ok()?;
            if fs::rename(&tmp, &out).is_err() {
                let _ = fs::remove_file(&tmp);
                return None;
            }
            Self::prune_media_dir(dir, MAX_RECALL_MEDIA_BYTES);
        }
        let path_str = out.to_string_lossy().to_string();
        self.attach_media_path(session, server_id, &path_str);
        Some(out)
    }

    pub fn attach_media_path(&self, session: &str, server_id: &str, media_path: &str) {
        let snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seen) = st
                .seen
                .get_mut(&(session.to_string(), server_id.to_string()))
            {
                seen.media_path = media_path.to_string();
            }
            let mut dirty = false;
            for entry in &mut st.recalls {
                if entry.session == session
                    && entry.server_id == server_id
                    && entry.orig_media_path.is_empty()
                {
                    entry.orig_media_path = media_path.to_string();
                    dirty = true;
                }
            }
            if dirty && self.store_path.is_some() {
                Some(st.recalls.clone())
            } else {
                None
            }
        };
        if let Some(items) = snapshot {
            self.persist_snapshot(&items);
        }
    }

    fn prune_media_dir(dir: &Path, max_bytes: u64) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let md = e.metadata().ok()?;
                let mtime = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((mtime, md.len(), p))
            })
            .collect();
        let mut total: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
        if total <= max_bytes {
            return;
        }
        files.sort_by_key(|(mtime, _, _)| *mtime);
        for (_, sz, p) in files {
            if total <= max_bytes {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(sz);
            }
        }
    }

    /// 滑窗差集检测（`source = "diff"`）：找出仍落在本轮快照时间窗口内、但已从表中消失的 `server_id`。
    ///
    /// 防误报边界：空快照跳过；早于本轮窗口最旧消息（`min_ts`）的历史记录跳过。
    pub fn observe_window(
        &self,
        session: &str,
        current: &[DiffCandidate],
        now_ts: i64,
    ) -> Vec<RecallEntry> {
        if current.is_empty() {
            return Vec::new();
        }
        let session_key = session.trim();
        if session_key.is_empty() {
            return Vec::new();
        }
        let min_ts = current
            .iter()
            .map(|c| c.created_at)
            .filter(|&t| t > 0)
            .min();
        let present: std::collections::BTreeSet<&str> = current
            .iter()
            .map(|c| c.server_id.trim())
            .filter(|s| !s.is_empty() && *s != "0")
            .collect();
        if present.is_empty() {
            return Vec::new();
        }

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let vanished_keys: Vec<(String, String)> = st
            .seen
            .iter()
            .filter(|((sess, sid), rec)| {
                sess == session_key
                    && min_ts.is_none_or(|m| rec.created_at >= m)
                    && !present.contains(sid.as_str())
                    && !st
                        .recalls
                        .iter()
                        .any(|r| r.session == session_key && r.server_id == *sid)
            })
            .map(|(k, _)| k.clone())
            .collect();

        if vanished_keys.is_empty() {
            return Vec::new();
        }

        let mut added = Vec::with_capacity(vanished_keys.len());
        for key in vanished_keys {
            if let Some(orig) = st.seen.remove(&key) {
                let entry = RecallEntry {
                    server_id: key.1,
                    tip_local_id: String::new(),
                    tip_text: "（滑窗检测到消息已消失）".to_string(),
                    session: key.0,
                    sender: orig.sender,
                    sender_wxid: orig.sender_wxid,
                    orig_kind: orig.kind,
                    orig_text: orig.text,
                    orig_local_id: orig.local_id,
                    orig_db: orig.db,
                    orig_created_at: orig.created_at,
                    recalled_at: now_ts,
                    source: "diff".to_string(),
                    orig_media_path: orig.media_path,
                };
                st.recalls.insert(0, entry.clone());
                added.push(entry);
            }
        }
        if st.recalls.len() > MAX_RECALL_ENTRIES {
            st.recalls.truncate(MAX_RECALL_ENTRIES);
        }
        let snapshot = if !added.is_empty() && self.store_path.is_some() {
            Some(st.recalls.clone())
        } else {
            None
        };
        drop(st);
        if let Some(items) = snapshot {
            self.persist_snapshot(&items);
        }
        added
    }

    fn persist_snapshot(&self, items: &[RecallEntry]) {
        let Some(path) = self.store_path.as_deref() else {
            return;
        };
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        Self::persist(path, items);
    }

    fn persist(path: &Path, items: &[RecallEntry]) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let arr = Value::Array(items.iter().map(RecallEntry::to_json).collect());
        let Ok(json) = serde_json::to_string_pretty(&arr) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

impl RecallProvider for LiveArchiveRecall {
    fn mode(&self) -> RecallMode {
        RecallMode::Archive
    }

    fn observe(&self, msg: &WatchedMessage, session: &str) -> Option<RecallEntry> {
        let session_key = if session.trim().is_empty() {
            msg.table.clone()
        } else {
            session.trim().to_string()
        };

        let is_revoke_tip =
            msg.revoke_target_id.is_some() || msg.kind == "revoke" || msg.local_type == 10_002;

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_revoke_tip {
            let target_id = msg.revoke_target_id.as_deref().unwrap_or("").trim();
            let orig = (!target_id.is_empty())
                .then(|| {
                    st.seen
                        .get(&(session_key.clone(), target_id.to_string()))
                        .cloned()
                })
                .flatten()?;

            // 按 (session, server_id) 去重，避免重放或重连导致重复记录。
            if st
                .recalls
                .iter()
                .any(|e| e.session == session_key && e.server_id == target_id)
            {
                return None;
            }

            let entry = RecallEntry {
                server_id: target_id.to_string(),
                tip_local_id: msg.local_id.clone(),
                tip_text: msg.text.clone(),
                session: session_key,
                sender: orig.sender,
                sender_wxid: orig.sender_wxid,
                orig_kind: orig.kind,
                orig_text: orig.text,
                orig_local_id: orig.local_id,
                orig_db: orig.db,
                orig_created_at: orig.created_at,
                recalled_at: msg.create_time,
                source: "tip".to_string(),
                orig_media_path: orig.media_path,
            };
            st.recalls.insert(0, entry.clone());
            if st.recalls.len() > MAX_RECALL_ENTRIES {
                st.recalls.truncate(MAX_RECALL_ENTRIES);
            }
            let snapshot = if self.store_path.is_some() {
                Some(st.recalls.clone())
            } else {
                None
            };
            drop(st);
            if let Some(items) = snapshot {
                self.persist_snapshot(&items);
            }
            return Some(entry);
        }

        // 跳过纯系统消息；仅缓存具备有效 server_id 的普通消息。
        if msg.local_type == 10_000 || msg.local_type == 10_002 {
            return None;
        }
        let sid = msg
            .server_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "0")?;

        let key = (session_key.clone(), sid.to_string());
        if !msg.db.is_empty() && !msg.table.is_empty() && st.active_tables.len() < 32 {
            st.active_tables
                .insert((msg.db.clone(), msg.table.clone()), session_key);
        }
        if !st.seen.contains_key(&key) {
            st.seen_order.push_back(key.clone());
        }
        let sender = msg
            .sender_name
            .clone()
            .or_else(|| msg.group_sender.clone())
            .unwrap_or_else(|| msg.sender_id.clone());
        let sender_wxid = msg
            .sender_wxid
            .clone()
            .or_else(|| msg.group_sender.clone())
            .unwrap_or_default();
        st.seen.insert(
            key,
            SeenRecord {
                db: msg.db.clone(),
                local_id: msg.local_id.clone(),
                sender,
                sender_wxid,
                kind: msg.kind.clone(),
                text: msg.text.clone(),
                created_at: msg.create_time,
                media_path: String::new(),
            },
        );
        while st.seen.len() > MAX_SEEN_MESSAGES {
            if let Some(oldest) = st.seen_order.pop_front() {
                st.seen.remove(&oldest);
            } else {
                break;
            }
        }
        None
    }

    fn list(&self, session: Option<&str>, limit: usize) -> Vec<RecallEntry> {
        let cap = limit.clamp(1, MAX_RECALL_ENTRIES);
        let filter = session.map(str::trim).filter(|s| !s.is_empty());
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.recalls
            .iter()
            .filter(|e| filter.is_none_or(|s| e.session == s))
            .take(cap)
            .cloned()
            .collect()
    }
}

impl LiveArchiveRecall {
    /// 外部拦截源（通道2）命中的记录直接合并进实时留档列表（带来源 `source` 区分），供现有 GUI 弹窗与内联缓存复用。
    pub fn ingest_external(&self, entry: RecallEntry) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dup = st.recalls.iter().any(|r| {
            if !entry.server_id.is_empty() && r.server_id == entry.server_id {
                r.session == entry.session
            } else {
                !entry.orig_local_id.is_empty()
                    && r.session == entry.session
                    && r.orig_local_id == entry.orig_local_id
            }
        });
        if dup {
            return;
        }
        st.recalls.insert(0, entry);
        if st.recalls.len() > MAX_RECALL_ENTRIES {
            st.recalls.truncate(MAX_RECALL_ENTRIES);
        }
        let snapshot = if self.store_path.is_some() {
            Some(st.recalls.clone())
        } else {
            None
        };
        drop(st);
        if let Some(items) = snapshot {
            self.persist_snapshot(&items);
        }
    }

    pub fn lookup_seen_entry(
        &self,
        session: &str,
        server_id: &str,
        recalled_at: i64,
        source: &str,
    ) -> Option<RecallEntry> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let orig = st.seen.get(&(session.to_string(), server_id.to_string()))?;
        Some(RecallEntry {
            server_id: server_id.to_string(),
            tip_local_id: String::new(),
            tip_text: format!("{} 撤回了一条消息（主动防撤回通道捕获）", orig.sender),
            session: session.to_string(),
            sender: orig.sender.clone(),
            sender_wxid: orig.sender_wxid.clone(),
            orig_kind: orig.kind.clone(),
            orig_text: orig.text.clone(),
            orig_local_id: orig.local_id.clone(),
            orig_db: orig.db.clone(),
            orig_created_at: orig.created_at,
            recalled_at,
            source: source.to_string(),
            orig_media_path: orig.media_path.clone(),
        })
    }
}

/// 路径 B 外部记录列表的默认内存存储（由 `RecallHub::enable_external_list` 注册给 `list(External)`）。
struct GuardListProvider {
    entries: Arc<Mutex<Vec<RecallEntry>>>,
}

impl RecallProvider for GuardListProvider {
    fn mode(&self) -> RecallMode {
        RecallMode::External
    }

    fn observe(&self, _msg: &WatchedMessage, _session: &str) -> Option<RecallEntry> {
        None
    }

    fn list(&self, session: Option<&str>, limit: usize) -> Vec<RecallEntry> {
        let cap = limit.clamp(1, 500);
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|e| session.is_none_or(|s| e.session == s))
            .take(cap)
            .cloned()
            .collect()
    }
}

/// 统一撤回协调器：内置路径 A（`LiveArchiveRecall`），外部源（路径 B）支持运行期注册/清空。
pub struct RecallHub {
    archive: LiveArchiveRecall,
    external: RwLock<Option<Arc<dyn RecallProvider>>>,
    guard_entries: Arc<Mutex<Vec<RecallEntry>>>,
}

impl RecallHub {
    pub fn in_memory() -> Self {
        Self {
            archive: LiveArchiveRecall::in_memory(),
            external: RwLock::new(None),
            guard_entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn open(path: PathBuf) -> Self {
        Self {
            archive: LiveArchiveRecall::open(path),
            external: RwLock::new(None),
            guard_entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn register_external(&self, provider: Arc<dyn RecallProvider>) {
        let mut g = self.external.write().unwrap_or_else(|e| e.into_inner());
        *g = Some(provider);
    }

    pub fn clear_external(&self) {
        let mut g = self.external.write().unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    /// 注册内置的外部捕获列表提供器，使 `list(External)` 与 `external_available=true` 生效。
    pub fn enable_external_list(&self) {
        self.register_external(Arc::new(GuardListProvider {
            entries: Arc::clone(&self.guard_entries),
        }));
    }

    pub fn has_external(&self) -> bool {
        self.external
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn observe(&self, msg: &WatchedMessage, session: &str) -> Option<RecallEntry> {
        let hit = self.archive.observe(msg, session);
        let ext = self
            .external
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(p) = ext {
            let ext_hit = p.observe(msg, session);
            return hit.or(ext_hit);
        }
        hit
    }

    /// 外部桥接（进程内桥接循环写入的 `server_id` 捕获记录）入库：同时进外部列表与路径 A 留档列表。
    pub fn ingest_external(&self, entry: RecallEntry) {
        {
            let mut g = self.guard_entries.lock().unwrap_or_else(|e| e.into_inner());
            let dup = g.iter().any(|r| {
                r.session == entry.session
                    && r.server_id == entry.server_id
                    && !entry.server_id.is_empty()
            });
            if !dup {
                g.insert(0, entry.clone());
                if g.len() > MAX_RECALL_ENTRIES {
                    g.truncate(MAX_RECALL_ENTRIES);
                }
            }
        }
        self.archive.ingest_external(entry);
    }

    pub fn lookup_seen_entry(
        &self,
        session: &str,
        server_id: &str,
        recalled_at: i64,
        source: &str,
    ) -> Option<RecallEntry> {
        self.archive
            .lookup_seen_entry(session, server_id, recalled_at, source)
    }

    pub fn observe_window(
        &self,
        session: &str,
        current: &[DiffCandidate],
        now_ts: i64,
    ) -> Vec<RecallEntry> {
        self.archive.observe_window(session, current, now_ts)
    }

    pub fn save_media_bytes(
        &self,
        session: &str,
        server_id: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Option<PathBuf> {
        self.archive
            .save_media_bytes(session, server_id, ext, bytes)
    }

    pub fn attach_media_path(&self, session: &str, server_id: &str, media_path: &str) {
        self.archive
            .attach_media_path(session, server_id, media_path);
    }

    pub fn active_tables(&self, limit: usize) -> Vec<(String, String, String)> {
        self.archive.active_tables(limit)
    }

    pub fn list(
        &self,
        mode: RecallMode,
        session: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RecallEntry>, &'static str> {
        match mode {
            RecallMode::Archive => Ok(self.archive.list(session, limit)),
            RecallMode::External => self
                .external
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                .map(|p| p.list(session, limit))
                .ok_or("external_not_configured"),
        }
    }
}

/// engine 进程内后台防撤回桥接循环（默认配置关闭时不启动线程、不碰微信）。
///
/// 安全边界：
/// - 线程跑在 engine 宿主进程里（不是 payload）：允许正常 `std`/`Vec`/`String`/日志宏；
/// - payload 侧 detour 只写内存环队列并返回标量；本循环通过既有 `call_payload`（含 `INJECT_LOCK`、SHA256 门禁）
///   定期拉取事件、用零注入只读快照补全原文，再推入 `RecallHub` 与 GUI 广播队列；
/// - 配置热重载（`config_set` / 文件监听热重载）通过 `reconfigure` 更新 `desired` 并由 `reconcile` 驱动换代：
///   先置旧线程 `stop` 让它先执行退出清理（还原 E8 + 清角标），确认 `is_finished()` 后才回收句柄并启动新一代，
///   绝不让两代拦截线程同时存活、也绝不在 `config_set` 里阻塞等 IPC；
/// - `Drop` / `shutdown_now` 做有界等待（最多 3 秒）让退出清理先跑完，超时绝不死等，交由 payload 卸载前闸门兜底还原 E8。
// 桥接 worker 参数指纹：任一策略键或 profile 文件变化都会触发换代（旧线程退出清理完再启新线程）。
#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerKey {
    /// 通道2 开关本身必须进 WorkerKey：增强开启期间单独切通道2 enabled 时 want_on 不变，
    /// 若 key 不含它会导致 Keep 不重启 worker，从而漏装/漏卸 E8。
    recall_enabled: bool,
    all_sessions: bool,
    filter_session: String,
    dry_run: bool,
    badge_enabled: bool,
    badge_text: String,
    heartbeat_timeout_ms: u64,
    enhance: wxlink_core::profile::UiEnhanceProfile,
    profile_key: String,
}

#[cfg(feature = "host")]
impl WorkerKey {
    fn from_settings(
        s: &wxlink_core::recall_guard::GuardSettings,
        enhance: &wxlink_core::profile::UiEnhanceProfile,
        profile_key: String,
    ) -> Self {
        Self {
            recall_enabled: s.enabled,
            all_sessions: s.all_sessions,
            filter_session: if s.all_sessions {
                String::new()
            } else {
                s.filter_session.clone()
            },
            dry_run: s.dry_run,
            badge_enabled: s.badge_enabled,
            badge_text: s.badge_text.clone(),
            heartbeat_timeout_ms: s.heartbeat_timeout_ms,
            enhance: enhance.clone(),
            profile_key,
        }
    }
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum BridgeStep {
    Keep,
    WaitOld,
    Spawn(WorkerKey),
    ReapToSpawn(WorkerKey),
    ReapDisabled,
    /// 旧线程已自行结束（如心跳自卸后 worker 确认钩子消失退出）：回收句柄并停放，不自动重注。
    ReapPark,
    StayDisabled,
}

/// 纯状态迁移决策（离线可单测，不碰进程/线程/IPC/文件）。
///
/// 设计要点：
/// - 有未结束旧线程且目标不同 -> `WaitOld`（由 `reconcile` 发 `stop` 让旧线程先跑完还原 E8/自卸清理），绝不两代并存；
/// - 线程自行退出（如心跳自卸后确认钩子消失）后 `ReapPark` 保留 `applied_key`，后续 `has_handle=false` 且 key 未变时 `Keep` 停放，
///   因此**不会因下一轮 tick 自动重注死循环**；只有显式 `rearm`、开关切换、策略键或 profile 变化才再武装。
#[cfg(feature = "host")]
#[allow(clippy::too_many_arguments)]
fn plan_bridge_step(
    has_handle: bool,
    finished: bool,
    applied_key: &Option<WorkerKey>,
    desired: &wxlink_core::recall_guard::GuardSettings,
    desired_enhance: &wxlink_core::profile::UiEnhanceProfile,
    profile_key: &str,
    allowed: bool,
    stop_pending: bool,
) -> BridgeStep {
    let want_on = allowed && (desired.enabled || desired_enhance.active());
    let want_key = WorkerKey::from_settings(desired, desired_enhance, profile_key.to_string());
    if has_handle {
        // 已发出停机指令后绝不能回到 Keep：即便用户在旧线程退出前把配置改回原值，
        // 旧线程的 stop 标志也已置位，必须等它退出回收后重起，否则会留下不再 drain 的假停放线程。
        if stop_pending {
            if !finished {
                return BridgeStep::WaitOld;
            }
            if !want_on {
                return BridgeStep::ReapDisabled;
            }
            return BridgeStep::ReapToSpawn(want_key);
        }
        if !finished {
            if want_on && applied_key.as_ref() == Some(&want_key) {
                return BridgeStep::Keep;
            }
            return BridgeStep::WaitOld;
        }
        if !want_on {
            return BridgeStep::ReapDisabled;
        }
        if applied_key.as_ref() == Some(&want_key) {
            return BridgeStep::ReapPark;
        }
        return BridgeStep::ReapToSpawn(want_key);
    }
    if !want_on {
        return BridgeStep::StayDisabled;
    }
    if applied_key.as_ref() == Some(&want_key) {
        BridgeStep::Keep
    } else {
        BridgeStep::Spawn(want_key)
    }
}

/// 读取 profile `[recall]` 返回给 `profile_recall_get` 的 JSON（只读磁盘文件，不注入）。
#[cfg(feature = "host")]
pub fn profile_recall_get_json(
    path: &std::path::Path,
    guard_status: serde_json::Value,
) -> Result<serde_json::Value, wxlink_ipc::ErrorInfo> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        wxlink_ipc::ErrorInfo::new(
            "profile_io",
            format!("读取 profile 文件失败 {}: {e}", path.display()),
        )
    })?;
    let rev = wxlink_core::recall_guard::profile_rev(&text);
    // 复用上面已读出的 text 只解析一次 TOML，两段独立容错：[recall] 字段非法不抹掉合法的 [ui_enhance]。
    let (gs_res, uie_res) = wxlink_core::recall_guard::parse_profile_policy_sections(&text, path);
    let (valid, problems, recall_val) = match gs_res {
        Ok(gs) => (
            true,
            Vec::new(),
            serde_json::to_value(gs).unwrap_or(serde_json::Value::Null),
        ),
        Err(e) => (false, vec![e.to_string()], serde_json::Value::Null),
    };
    let uie_val: serde_json::Value = uie_res
        .ok()
        .and_then(|u| serde_json::to_value(u).ok())
        .unwrap_or_else(|| {
            serde_json::to_value(wxlink_core::profile::UiEnhanceProfile::default())
                .unwrap_or(serde_json::Value::Null)
        });
    let version = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(serde_json::json!({
        "ok": true,
        "saved": false,
        "path": path.display().to_string(),
        "version": version,
        "text": text,
        "rev": rev,
        "valid": valid,
        "syntax_valid": true,
        "problems": problems,
        "recall": recall_val,
        "ui_enhance": uie_val,
        "guard_status": guard_status,
    }))
}

/// 校验/保存 profile 的通道2 策略（只允许改 7 个策略键；`save=false` 绝不写盘；`base_rev` 冲突不写盘）。
///
/// 返回 `(响应 JSON, 成功保存时的 Some(GuardSettings))`：调用方拿到 `Some` 后应立即热重配桥接。
#[cfg(feature = "host")]
pub fn profile_recall_save_json(
    path: &std::path::Path,
    text: &str,
    save: bool,
    base_rev: Option<&str>,
) -> Result<
    (
        serde_json::Value,
        Option<(
            wxlink_core::recall_guard::GuardSettings,
            wxlink_core::profile::UiEnhanceProfile,
        )>,
    ),
    wxlink_ipc::ErrorInfo,
> {
    let base_text = std::fs::read_to_string(path).map_err(|e| {
        wxlink_ipc::ErrorInfo::new(
            "profile_io",
            format!("读取当前 profile 文件失败 {}: {e}", path.display()),
        )
    })?;
    let current_rev = wxlink_core::recall_guard::profile_rev(&base_text);
    let new_rev = wxlink_core::recall_guard::profile_rev(text);

    if save {
        if let Some(base) = base_rev.map(str::trim).filter(|s| !s.is_empty()) {
            if current_rev != base {
                return Ok((
                    serde_json::json!({
                        "ok": true,
                        "saved": false,
                        "conflict": true,
                        "valid": true,
                        "syntax_valid": true,
                        "problems": [],
                        "rev": current_rev,
                        "current_rev": current_rev,
                    }),
                    None,
                ));
            }
        }
    }

    let verdict = wxlink_core::recall_guard::validate_profile_policy_text(text, &base_text);
    let (valid, problems, syntax_valid, policy_opt) = match verdict {
        Ok((gs, uie)) => (true, Vec::new(), true, Some((gs, uie))),
        Err(msg) => {
            let syntax =
                !msg.starts_with("TOML 语法错误") && !msg.starts_with("基准 profile TOML 语法错误");
            (false, vec![msg], syntax, None)
        }
    };
    if !valid || !save {
        return Ok((
            serde_json::json!({
                "ok": true,
                "saved": false,
                "valid": valid,
                "syntax_valid": syntax_valid,
                "problems": problems,
                "rev": new_rev,
            }),
            None,
        ));
    }

    if text == base_text {
        // 内容逐字节未变：不复制 .bak、不改写文件（mtime 保持不变）；仍返回 policy_opt 供 engine 重武装停放态。
        return Ok((
            serde_json::json!({
                "ok": true,
                "saved": true,
                "valid": true,
                "syntax_valid": true,
                "problems": [],
                "rev": current_rev,
            }),
            policy_opt,
        ));
    }

    let fname = match path.file_name() {
        Some(s) => s.to_string_lossy().into_owned(),
        None => "profile.toml".to_string(),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if path.is_file() {
        let bak = path.with_file_name(format!("{fname}.bak-{stamp}"));
        if let Err(e) = fs::copy(path, &bak) {
            tracing::warn!(
                "备份 profile 失败（继续保存原目标文件）{} -> {}: {e}",
                path.display(),
                bak.display()
            );
        }
    }
    // tmp 名带 pid + 纳秒时间戳，避免同机多实例或连续快速保存撞名。
    let tmp = path.with_file_name(format!("{fname}.tmp-{}-{stamp}", std::process::id()));
    let write_and_rename = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    };
    if let Err(e) = write_and_rename() {
        let _ = fs::remove_file(&tmp);
        return Err(wxlink_ipc::ErrorInfo::new(
            "internal",
            format!("写 profile 失败 {}: {e}", path.display()),
        ));
    }
    prune_numeric_backups(path, 5);

    Ok((
        serde_json::json!({
            "ok": true,
            "saved": true,
            "valid": true,
            "syntax_valid": true,
            "problems": [],
            "rev": new_rev,
        }),
        policy_opt,
    ))
}

/// 只清理当前 profile 自身的纯数字后缀 `fname.bak-<u128>` 普通备份文件，按新旧保留最新 keep 份。
/// .bak-manual、同名目录、其它 profile 备份与符号链接一律不碰；清理失败不影响已完成的保存。
#[cfg(feature = "host")]
fn prune_numeric_backups(path: &Path, keep: usize) {
    let Some(parent) = path.parent() else {
        return;
    };
    let fname = match path.file_name() {
        Some(s) => s.to_string_lossy().into_owned(),
        None => return,
    };
    let prefix = format!("{fname}.bak-");
    let Ok(rd) = fs::read_dir(parent) else {
        return;
    };
    let mut items: Vec<(u128, String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(num) = suffix.parse::<u128>() else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        items.push((num, name, entry.path()));
    }
    // 后缀数字降序（最新在前）；同值时按文件名字典序降序保证确定性。
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, p) in items.into_iter().skip(keep) {
        let _ = fs::remove_file(p);
    }
}

/// 生成关闭/停放态状态 JSON：若上一轮记录过 E8 还原失败驻留告警，必须保留 installed / 告警与错误，不能假装已卸载。
#[cfg(feature = "host")]
fn build_disabled_status(desired_enabled: bool, prev: &Value, for_enhance: bool) -> Value {
    let mut out = if for_enhance {
        json!({
            "running": false,
            "enabled": desired_enabled,
            "drawn_tags": 0,
            "unload_reason": "bridge_stop",
        })
    } else {
        json!({
            "running": false,
            "enabled": desired_enabled,
            "installed": false,
            "unload_reason": "bridge_stop",
        })
    };
    if let Some(obj) = out.as_object_mut() {
        for k in [
            "dll_unloaded",
            "modules_left",
            "badges_cleared",
            "pump_exited",
        ] {
            if let Some(v) = prev.get(k) {
                obj.insert(k.to_string(), v.clone());
            }
        }
        if prev.get("unsafe_unload_refused").and_then(Value::as_bool) == Some(true) {
            obj.insert(
                "installed".to_string(),
                prev.get("installed").cloned().unwrap_or(json!(true)),
            );
            obj.insert("unsafe_unload_refused".to_string(), json!(true));
            obj.insert(
                "error".to_string(),
                prev.get("error").cloned().unwrap_or(Value::Null),
            );
        }
    }
    out
}

/// engine 进程内通道2 防撤回桥接运行器（配置源为 profile `[recall]`，默认 `enabled=false` 完全关闭）。
///
/// 安全与生命周期边界：
/// - 仅在 `allowed`（非单测、非 `WXLINK_TEST_PIPE` 隔离环境）且 profile `enabled=true` 时拉起标准 `LoadLibrary` 常驻泵；
///   运行时进程级 `inject_mode` 覆盖仅写内存静态（绝不改 `bot-config.toml` 的 `resident`/`inject_mode`），自卸后恢复原值；
/// - 换代非阻塞：`config_set` / `profile_recall_set` / profile mtime 热重载只更新 `desired` 并发 `stop` 给旧线程，
///   旧线程自己完成清角标、还原 E8、退泵自卸 DLL 后退出，主循环在后续 tick 回收 `is_finished()` 句柄再启新代；
/// - 心跳自卸（与注入保活同理）：worker 每次 `drain`（约 0.3s）续 payload 心跳；无人撤回也持续值守不脱防。手动关闭/换代/停机立即主动完整自卸；失联超 `heartbeat_timeout_ms` 由 payload 泵自动自卸兜底。
#[cfg(feature = "host")]
pub struct EngineGuardBridge {
    recalls: Arc<RecallHub>,
    svc: wxlink_core::service::Service,
    desired: wxlink_core::recall_guard::GuardSettings,
    desired_enhance: wxlink_core::profile::UiEnhanceProfile,
    profile_path: Option<std::path::PathBuf>,
    profile_mtime: Option<std::time::SystemTime>,
    last_profile_poll: std::time::Instant,
    applied_key: Option<WorkerKey>,
    stop_pending: bool,
    spawn_retry_after: Option<std::time::Instant>,
    pending: Arc<Mutex<VecDeque<RecallEntry>>>,
    status: Arc<Mutex<Value>>,
    enhance_status: Arc<Mutex<Value>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    base_inject_mode: String,
    mode_overridden: Arc<AtomicBool>,
}

#[cfg(feature = "host")]
impl EngineGuardBridge {
    pub fn start(
        recalls: Arc<RecallHub>,
        svc: wxlink_core::service::Service,
        profile_path: Option<std::path::PathBuf>,
        base_inject_mode: String,
    ) -> Self {
        let ((desired, desired_enhance), load_err) = match profile_path.as_deref() {
            Some(p) => match wxlink_core::recall_guard::load_bridge_policy_from_profile_file(p) {
                Ok((gs, uie)) => ((gs, uie), None),
                Err(e) => (
                    (
                        wxlink_core::recall_guard::GuardSettings::default(),
                        wxlink_core::profile::UiEnhanceProfile::default(),
                    ),
                    Some(e.to_string()),
                ),
            },
            None => (
                (
                    wxlink_core::recall_guard::GuardSettings::default(),
                    wxlink_core::profile::UiEnhanceProfile::default(),
                ),
                Some("未能匹配当前 Weixin.dll 的 profile 文件".to_string()),
            ),
        };
        let profile_mtime = profile_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        let status = Arc::new(Mutex::new(match load_err.as_ref() {
            Some(err) => json!({
                "running": false, "enabled": false, "installed": false, "profile_error": err,
            }),
            None => json!({
                "running": false, "enabled": desired.enabled, "installed": false,
            }),
        }));
        let enhance_status = Arc::new(Mutex::new(match load_err.as_ref() {
            Some(err) => json!({
                "running": false, "enabled": desired_enhance.active(), "drawn_tags": 0, "error": err,
            }),
            None => json!({
                "running": false, "enabled": desired_enhance.active(), "drawn_tags": 0,
            }),
        }));
        Self {
            recalls,
            svc,
            desired,
            desired_enhance,
            profile_path,
            profile_mtime,
            last_profile_poll: std::time::Instant::now(),
            applied_key: None,
            stop_pending: false,
            spawn_retry_after: None,
            pending: Arc::new(Mutex::new(VecDeque::new())),
            status,
            enhance_status,
            stop: Arc::new(AtomicBool::new(true)),
            handle: None,
            base_inject_mode,
            mode_overridden: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn status_json(&self) -> Value {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn enhance_status_json(&self) -> Value {
        self.enhance_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn drain_pending(&self) -> Vec<RecallEntry> {
        let mut g = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        g.drain(..).collect()
    }

    pub fn set_base_inject_mode(&mut self, mode: &str) {
        if self.base_inject_mode != mode {
            self.base_inject_mode = mode.to_string();
        }
    }

    /// 主循环 tick：每秒 stat 一次 profile 文件 mtime（手改 profile 保存后自动热重配 `[recall]` 与 `[ui_enhance]`），再跑非阻塞 `reconcile`。
    pub fn tick(&mut self, base_inject_mode: &str) {
        self.set_base_inject_mode(base_inject_mode);
        if self.last_profile_poll.elapsed() >= std::time::Duration::from_secs(1) {
            self.last_profile_poll = std::time::Instant::now();
            self.poll_profile_file();
        }
        self.reconcile();
    }

    fn poll_profile_file(&mut self) {
        // 仅在尚未解析到有效 profile 路径（或文件消失）时才走 ToolHelp32 进程探测，
        // 避免稳定运行期 Engine 主线程每秒额外做一次进程+模块快照。
        if !self.profile_path.as_ref().is_some_and(|p| p.is_file()) {
            if let Ok(p) = wxlink_core::recall_guard::resolve_current_profile_file(
                &self.svc.config.profiles_dir,
            ) {
                self.profile_path = Some(p);
            }
        }
        let Some(path) = self.profile_path.clone() else {
            return;
        };
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime != self.profile_mtime {
            self.profile_mtime = mtime;
            match wxlink_core::recall_guard::load_bridge_policy_from_profile_file(&path) {
                Ok((gs, uie)) => {
                    self.desired = gs;
                    self.desired_enhance = uie;
                }
                Err(e) => {
                    // 与 bot 热重载同一原则：配置写错绝不停服务，继续用上一份好策略跑，错误写进状态供界面看到。
                    tracing::warn!(
                        "profile [recall]/[ui_enhance] 热重载解析失败，继续用旧配置: {e}"
                    );
                    if let Ok(mut st) = self.status.lock() {
                        if let Some(obj) = st.as_object_mut() {
                            obj.insert("profile_load_error".into(), json!(e.to_string()));
                        }
                    }
                    if let Ok(mut es) = self.enhance_status.lock() {
                        if let Some(obj) = es.as_object_mut() {
                            obj.insert("profile_load_error".into(), json!(e.to_string()));
                        }
                    }
                }
            }
        }
    }

    /// 显式配置保存后的热重配入口（`rearm=true` 时若当前处于自动卸载停放态则立即重新武装）。
    pub fn reconfigure_from_profile(
        &mut self,
        settings: wxlink_core::recall_guard::GuardSettings,
        enhance: wxlink_core::profile::UiEnhanceProfile,
        profile_path: std::path::PathBuf,
        base_inject_mode: &str,
        rearm: bool,
    ) {
        self.base_inject_mode = base_inject_mode.to_string();
        self.profile_mtime = std::fs::metadata(&profile_path)
            .and_then(|m| m.modified())
            .ok();
        self.profile_path = Some(profile_path);
        self.desired = settings;
        self.desired_enhance = enhance;
        let idle_or_none = self.handle.as_ref().is_none_or(|h| h.is_finished());
        if rearm && idle_or_none {
            self.applied_key = None;
            self.spawn_retry_after = None;
        }
        self.reconcile();
    }

    pub fn wants_standard_pump(&self) -> bool {
        self.mode_overridden.load(Ordering::SeqCst)
    }

    pub fn reconcile(&mut self) {
        let has_handle = self.handle.is_some();
        let finished = self.handle.as_ref().is_some_and(|h| h.is_finished());
        let allowed = !cfg!(test) && std::env::var("WXLINK_TEST_PIPE").is_err();
        let profile_key = self
            .profile_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        match plan_bridge_step(
            has_handle,
            finished,
            &self.applied_key,
            &self.desired,
            &self.desired_enhance,
            &profile_key,
            allowed,
            self.stop_pending,
        ) {
            BridgeStep::Keep => {}
            BridgeStep::StayDisabled => {
                self.stop_pending = false;
                self.applied_key = None;
                let cur = self.status_json();
                if cur.get("enabled").and_then(Value::as_bool) != Some(self.desired.enabled)
                    || cur.get("running").and_then(Value::as_bool) == Some(true)
                    || self.desired.enabled
                {
                    self.status = Arc::new(Mutex::new(build_disabled_status(false, &cur, false)));
                }
                let cur_e = self.enhance_status_json();
                if cur_e.get("running").and_then(Value::as_bool) != Some(false)
                    || cur_e.get("enabled").and_then(Value::as_bool)
                        != Some(self.desired_enhance.active())
                {
                    self.enhance_status = Arc::new(Mutex::new(build_disabled_status(
                        self.desired_enhance.active(),
                        &cur_e,
                        true,
                    )));
                }
            }
            BridgeStep::WaitOld => {
                self.stop_pending = true;
                self.stop.store(true, Ordering::SeqCst);
            }
            BridgeStep::Spawn(k) => {
                // 起线程失败后的 5s 退避窗口内不重复 spawn，保留现有错误状态供 GUI 展示。
                if self
                    .spawn_retry_after
                    .is_none_or(|at| std::time::Instant::now() >= at)
                {
                    self.spawn_worker(k);
                }
            }
            BridgeStep::ReapToSpawn(k) => {
                if self
                    .spawn_retry_after
                    .is_none_or(|at| std::time::Instant::now() >= at)
                {
                    if let Some(h) = self.handle.take() {
                        let _ = h.join();
                    }
                    self.stop_pending = false;
                    self.spawn_worker(k);
                }
            }
            BridgeStep::ReapDisabled => {
                self.stop_pending = false;
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
                self.applied_key = None;
                let prev = self.status_json();
                let prev_e = self.enhance_status_json();
                let out = build_disabled_status(self.desired.enabled, &prev, false);
                let eout = build_disabled_status(self.desired_enhance.active(), &prev_e, true);
                self.status = Arc::new(Mutex::new(out));
                self.enhance_status = Arc::new(Mutex::new(eout));
            }
            BridgeStep::ReapPark => {
                self.stop_pending = false;
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
                // 保留 applied_key 与 worker 写下的 status（含心跳自卸标记），不自动重注。
            }
        }
    }

    fn spawn_worker(&mut self, key: WorkerKey) {
        let settings = self.desired.clone();
        let enhance = self.desired_enhance.clone();
        if settings.enabled {
            self.recalls.enable_external_list();
        }
        let prev_inject_mode = wxlink_core::wechat::inject_mode();
        let stop = Arc::new(AtomicBool::new(false));
        let pending: Arc<Mutex<VecDeque<RecallEntry>>> = Arc::new(Mutex::new(VecDeque::new()));
        let status = Arc::new(Mutex::new(json!({
            "running": true,
            "enabled": settings.enabled,
            "installed": false,
            "starting": true,
        })));
        let enhance_status = Arc::new(Mutex::new(json!({
            "running": true,
            "enabled": enhance.active(),
            "drawn_tags": 0,
            "starting": true,
        })));
        let recalls = Arc::clone(&self.recalls);
        let svc = self.svc.clone();
        let status_thread = Arc::clone(&status);
        let enhance_status_thread = Arc::clone(&enhance_status);
        let stop_thread = Arc::clone(&stop);
        let pending_thread = Arc::clone(&pending);
        let mode_overridden = Arc::clone(&self.mode_overridden);
        let enabled_flag = settings.enabled;
        let ctx = GuardWorkerCtx {
            recalls,
            svc,
            settings,
            enhance: enhance.clone(),
            stop: stop_thread,
            pending: pending_thread,
            status: status_thread,
            enhance_status: enhance_status_thread,
            prev_inject_mode,
            mode_overridden,
        };
        let spawned = std::thread::Builder::new()
            .name("wxlink-recall-guard".into())
            .spawn(move || {
                guard_worker_loop(ctx);
            });
        match spawned {
            Ok(h) => {
                self.pending = pending;
                self.status = status;
                self.enhance_status = enhance_status;
                self.stop = stop;
                self.handle = Some(h);
                self.applied_key = Some(key);
                self.stop_pending = false;
                self.spawn_retry_after = None;
            }
            Err(e) => {
                self.status = Arc::new(Mutex::new(json!({
                    "running": false,
                    "enabled": enabled_flag,
                    "installed": false,
                    "error": format!("启动桥接线程失败: {e}"),
                })));
                self.enhance_status = Arc::new(Mutex::new(json!({
                    "running": false,
                    "enabled": enhance.active(),
                    "error": format!("启动桥接线程失败: {e}"),
                })));
                self.handle = None;
                // 起线程失败不得留下 applied_key 造成后续 Keep 假停放；5s 退避后再尝试。
                self.applied_key = None;
                self.stop_pending = false;
                self.spawn_retry_after =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
            }
        }
    }

    /// 停机清理：置停止标志并有界等待线程跑完 E8 还原、清全部 Qt 标签与自卸清理（最多 10 秒）。
    pub fn shutdown_now(&mut self) {
        self.desired.enabled = false;
        self.desired_enhance.enabled = false;
        self.stop_pending = true;
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                tracing::warn!(
                    "桥接线程 10 秒内未完成退出清理，交由 payload 卸载闸门与 owner 看门狗兜底自卸"
                );
            }
        }
        self.applied_key = None;
    }
}

#[cfg(feature = "host")]
impl Drop for EngineGuardBridge {
    fn drop(&mut self) {
        self.shutdown_now();
    }
}

#[cfg(feature = "host")]
fn guard_sleep_or_stop(stop: &AtomicBool, ms: u64) {
    let mut left = ms;
    while left > 0 {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let step = left.min(50);
        std::thread::sleep(std::time::Duration::from_millis(step));
        left -= step;
    }
}

#[cfg(feature = "host")]
enum EnhanceCalcJob {
    Rows(crate::ui_enhance::ChatRowsSnapshot),
    QueryFailed(String),
}

#[cfg(feature = "host")]
enum EnhanceCalcOut {
    Done(Value),
    Sync {
        pending: crate::ui_enhance::PendingEnhanceSync,
        reply_tx: std::sync::mpsc::Sender<(
            crate::ui_enhance::PendingEnhanceSync,
            wxlink_core::Result<Value>,
        )>,
    },
}

/// 本体增强后台纯宿主计算循环。
///
/// # 为什么必须和心跳 drain 分线程
/// 防撤回通道2 与本体增强共用同一个常驻泵与心跳阈值（默认 5000ms）。此前 `run_tick` 跑在
/// 桥接心跳同一个 worker 线程里，里面 `read_messages` 冷快照重解密动辄 5 秒以上，把同线程
/// 的 0.3s `bridge::drain` 卡住超过 `heartbeat_timeout_ms`，导致 payload 泵反复心跳超时自卸。
///
/// # 红线保证
/// - 本线程**绝不调用任何 `bridge` / payload IPC**：只做宿主侧只读快照 DB 与纯对齐计算；
///   Qt 查询与标签 `qt_sync_enhance` 全部经 `out_tx` 请求主桥接线程执行并等回执。
/// - 不持有共享 `enhance_status` 锁：主桥接线程退出循环后不再消费 `out_rx`，本线程发消息
///   立即失败退出，绝不出现「清理完成后又画标签/覆盖 bridge_stop 状态」的迟到竞态。
#[cfg(feature = "host")]
fn enhance_calc_worker_loop(
    svc: wxlink_core::service::Service,
    settings: wxlink_core::profile::UiEnhanceProfile,
    stop: Arc<AtomicBool>,
    job_rx: std::sync::mpsc::Receiver<EnhanceCalcJob>,
    out_tx: std::sync::mpsc::Sender<EnhanceCalcOut>,
) {
    use std::time::{Duration, Instant};
    let mut enh_state = crate::ui_enhance::EnhanceWorkerState::default();
    while !stop.load(Ordering::SeqCst) {
        let job = match job_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(j) => j,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match job {
            EnhanceCalcJob::QueryFailed(err) => {
                let status = json!({
                    "running": true,
                    "enabled": settings.active(),
                    "phase": "query_error",
                    "drawn_tags": enh_state.prev_drawn,
                    "last_error": err,
                });
                if out_tx.send(EnhanceCalcOut::Done(status)).is_err() {
                    break;
                }
            }
            EnhanceCalcJob::Rows(snap) => {
                let t_start = Instant::now();
                match enh_state.prepare_tick(&svc, &settings, &snap, t_start) {
                    crate::ui_enhance::EnhancePrepare::Done(status) => {
                        if out_tx.send(EnhanceCalcOut::Done(status)).is_err() {
                            break;
                        }
                    }
                    crate::ui_enhance::EnhancePrepare::Sync(pending) => {
                        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                        if out_tx
                            .send(EnhanceCalcOut::Sync { pending, reply_tx })
                            .is_err()
                        {
                            break;
                        }
                        // 每 50ms 醒来检查一次 stop 或通道断开；不因主线程短暂忙 >3s 就静默自杀导致增强永久停摆。
                        let got = loop {
                            if stop.load(Ordering::SeqCst) {
                                break None;
                            }
                            match reply_rx.recv_timeout(Duration::from_millis(50)) {
                                Ok(v) => break Some(v),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                            }
                        };
                        let Some((pending_back, sync_res)) = got else {
                            break;
                        };
                        let status = enh_state.complete_tick(pending_back, sync_res);
                        if out_tx.send(EnhanceCalcOut::Done(status)).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "host")]
type EnhanceJobTx = std::sync::mpsc::Sender<EnhanceCalcJob>;

#[cfg(feature = "host")]
type EnhanceOutRx = std::sync::mpsc::Receiver<EnhanceCalcOut>;

#[cfg(feature = "host")]
struct GuardWorkerCtx {
    recalls: Arc<RecallHub>,
    svc: wxlink_core::service::Service,
    settings: wxlink_core::recall_guard::GuardSettings,
    enhance: wxlink_core::profile::UiEnhanceProfile,
    stop: Arc<AtomicBool>,
    pending: Arc<Mutex<VecDeque<RecallEntry>>>,
    status: Arc<Mutex<Value>>,
    enhance_status: Arc<Mutex<Value>>,
    prev_inject_mode: wxlink_core::wechat::InjectMode,
    mode_overridden: Arc<AtomicBool>,
}

/// RAII 保护进程内 `inject_mode` 覆盖：worker 任何正常返回路径都恢复原静态并清 override 标志；
/// 若 E8 还原失败需保留驻留保护模块时调用 `leave_for_unsafe_resident` 放弃恢复并保持 override。
#[cfg(feature = "host")]
struct PumpModeGuard {
    prev: wxlink_core::wechat::InjectMode,
    mode_overridden: Arc<AtomicBool>,
    armed: bool,
}

#[cfg(feature = "host")]
impl PumpModeGuard {
    fn disarm_and_restore(&mut self) {
        if self.armed {
            wxlink_core::wechat::set_inject_mode_for_config(self.prev);
            self.mode_overridden
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.armed = false;
        }
    }

    fn leave_for_unsafe_resident(&mut self) {
        // 保持 INJECT_MODE_CONFIG = LoadLibrary 与 mode_overridden=true，防止主循环在标准泵仍带 E8 时切走模式。
        self.armed = false;
    }
}

#[cfg(feature = "host")]
impl Drop for PumpModeGuard {
    fn drop(&mut self) {
        self.disarm_and_restore();
    }
}

/// 确保进程内有一个由本 engine 托管（owner_pid = 当前 engine PID）的标准 `LoadLibrary` 常驻泵。
///
/// 为什么必须先切到 standard 常驻：payload `RecallGuardInstall` 拒绝 reflective 与单次自卸模式（防悬空 E8）。
/// 本函数不写 `bot-config.toml`：只写内存 `INJECT_MODE_CONFIG`、托管常驻开关与 owner 文件；
/// 若当前已有 reflective 或其它非标准泵，先按既有 `shutdown_resident` 干净停掉它再拉 standard 泵。
#[cfg(feature = "host")]
fn ensure_standard_pump(
    svc: &wxlink_core::service::Service,
    mode_overridden: &AtomicBool,
) -> std::result::Result<u32, String> {
    use wxlink_core::recall_guard as bridge;
    use wxlink_core::wechat::{self, InjectMode};

    let main = wechat::main_process().map_err(|e| format!("找不到微信主进程: {e}"))?;
    let pid = main.pid;

    mode_overridden.store(true, Ordering::SeqCst);
    wechat::set_inject_mode_for_config(InjectMode::LoadLibrary);
    if wechat::inject_mode() != InjectMode::LoadLibrary {
        mode_overridden.store(false, Ordering::SeqCst);
        return Err(
            "WXLINK_INJECT_MODE 环境变量覆盖了注入方式，通道2 无法使用 standard LoadLibrary"
                .to_string(),
        );
    }

    // 已有归当前 engine 托管的健康 standard 泵时直接复用（例如外部保留了泵），不重复杀泵重注。
    if wechat::resident_enabled() && wechat::resident_owner_pid() == Some(std::process::id()) {
        let probe = wechat::probe_resident_instances(pid);
        if probe.standard && !probe.reflective && wechat::resident_alive(pid) {
            return Ok(pid);
        }
    }

    // 先清理可能存在的旧常驻泵（含 reflective），避免新实例抢不到 ResidentGuard 直接自退。
    wechat::clear_resident_flag();
    if let Err(e) = wechat::shutdown_resident(pid, std::time::Duration::from_secs(5)) {
        tracing::warn!("拉起 standard 泵前停旧常驻泵告警（继续探测）: {e}");
    }
    if let Err(e) = wechat::set_resident_with_owner(true, Some(std::process::id())) {
        mode_overridden.store(false, Ordering::SeqCst);
        return Err(format!("写入通道2 托管常驻标志失败: {e}"));
    }

    if let Err(e) = bridge::status(svc) {
        wechat::clear_resident_flag();
        let _ = wechat::shutdown_resident(pid, std::time::Duration::from_secs(5));
        let _ = wechat::set_resident(false);
        mode_overridden.store(false, Ordering::SeqCst);
        return Err(format!("拉起通道2 标准常驻泵失败: {e}"));
    }

    let probe = wechat::probe_resident_instances(pid);
    if !probe.standard || probe.reflective {
        wechat::clear_resident_flag();
        let _ = wechat::shutdown_resident(pid, std::time::Duration::from_secs(5));
        let _ = wechat::set_resident(false);
        mode_overridden.store(false, Ordering::SeqCst);
        return Err("通道2 标准常驻泵拉起后未确认唯一 standard 模块在场，拒绝安装 E8".to_string());
    }
    Ok(pid)
}

/// 完整卸载通道2：清角标并还原 E8（`RecallGuardUninstall` 内部同时做这两件事）→ 确认 `installed=false` →
/// 清常驻标志并经 `shutdown_resident` 退出泵、由 payload 卸载闸门（`prepare_dll_unload`）确认在途归零后 `FreeLibrary` 自卸 DLL。
///
/// 若 E8 未确认还原：绝不卸载模块或停泵（防 UAF），保留 `standard_override` 并在状态写 `unsafe_unload_refused`。
/// 手动关闭/热重配停旧/引擎正常停机时的立即主动完整卸载：
/// 清角标并还原 E8（`RecallGuardUninstall`）→ 确认 `installed=false` → 停泵经卸载闸门自卸 DLL → 恢复内存 `inject_mode`。
/// 若 E8 未确认还原则绝不卸载模块或停泵（防 UAF），保留 `mode_overridden` 并写 `unsafe_unload_refused`。
#[cfg(feature = "host")]
fn cleanup_session(
    svc: &wxlink_core::service::Service,
    wechat_pid: u32,
    status: &Mutex<Value>,
    enhance_status: &Mutex<Value>,
    mode_guard: &mut PumpModeGuard,
    desired_enabled: bool,
    enhance_enabled: bool,
) {
    use wxlink_core::wechat;

    let uninstall_res = wxlink_core::recall_guard::uninstall(svc);
    let restored = uninstall_res
        .as_ref()
        .ok()
        .and_then(|v| v.get("installed").and_then(Value::as_bool))
        == Some(false);

    if !restored {
        mode_guard.leave_for_unsafe_resident();
        let detail = match &uninstall_res {
            Ok(v) => v.to_string(),
            Err(e) => e.to_string(),
        };
        tracing::error!("卸载时 E8 还原未确认，拒绝卸载模块（保持纯放行驻留）: {detail}");
        if let Ok(mut st) = status.lock() {
            *st = json!({
                "running": false,
                "enabled": desired_enabled,
                "installed": true,
                "unsafe_unload_refused": true,
                "error": format!("E8 还原未确认，按防 UAF 红线保留模块驻留（绝不 FreeLibrary）：{detail}"),
            });
        }
        if let Ok(mut es) = enhance_status.lock() {
            *es = json!({
                "running": false,
                "enabled": enhance_enabled,
                "unsafe_unload_refused": true,
                "error": "E8 还原未确认，按防 UAF 红线保留模块驻留",
            });
        }
        return;
    }

    wechat::clear_resident_flag();
    let rep = wechat::shutdown_resident(wechat_pid, std::time::Duration::from_secs(8));
    let _ = wechat::set_resident(false);
    mode_guard.disarm_and_restore();

    let (pump_exited, modules_left) = match &rep {
        Ok(r) => (r.pump_exited, r.modules_left),
        Err(e) => {
            tracing::warn!("桥接 shutdown_resident 返回错误: {e}");
            (false, usize::MAX)
        }
    };
    if modules_left != 0 && modules_left != usize::MAX {
        tracing::warn!(
            "桥接 E8 已还原但卸载后仍有 {modules_left} 份 payload 模块残留（等待 owner 看门狗或下次清理）"
        );
    }
    if let Ok(mut st) = status.lock() {
        *st = json!({
            "running": false,
            "enabled": desired_enabled,
            "installed": false,
            "auto_unloaded": false,
            "unload_reason": "bridge_stop",
            "pump_exited": pump_exited,
            "dll_unloaded": modules_left == 0,
            "modules_left": if modules_left == usize::MAX { Value::Null } else { json!(modules_left) },
            "badges_cleared": true,
        });
    }
    if let Ok(mut es) = enhance_status.lock() {
        *es = json!({
            "running": false,
            "enabled": enhance_enabled,
            "drawn_tags": 0,
            "auto_unloaded": false,
            "unload_reason": "bridge_stop",
            "pump_exited": pump_exited,
            "dll_unloaded": modules_left == 0,
            "modules_left": if modules_left == usize::MAX { Value::Null } else { json!(modules_left) },
            "badges_cleared": true,
        });
    }
}

#[cfg(feature = "host")]
fn guard_worker_loop(ctx: GuardWorkerCtx) {
    use std::time::{Duration, Instant};
    use wxlink_core::recall_guard as bridge;
    use wxlink_core::wechat;

    let GuardWorkerCtx {
        recalls,
        svc,
        settings,
        enhance,
        stop,
        pending,
        status,
        enhance_status,
        prev_inject_mode,
        mode_overridden,
    } = ctx;

    let recall_active = settings.enabled;
    let enhance_active = enhance.active();

    let effective_filter = if recall_active {
        match settings.effective_filter(&svc) {
            Ok(f) => f,
            Err(e) => {
                if let Ok(mut st) = status.lock() {
                    *st = json!({
                        "running": false, "enabled": settings.enabled, "installed": false,
                        "error": e.to_string(),
                    });
                }
                if let Ok(mut es) = enhance_status.lock() {
                    *es = json!({
                        "running": false, "enabled": enhance_active, "drawn_tags": 0,
                        "error": e.to_string(),
                    });
                }
                return;
            }
        }
    } else {
        String::new()
    };

    let mut mode_guard = PumpModeGuard {
        prev: prev_inject_mode,
        mode_overridden,
        armed: true,
    };
    let wechat_pid = match ensure_standard_pump(&svc, &mode_guard.mode_overridden) {
        Ok(pid) => pid,
        Err(e) => {
            tracing::warn!("桥接标准常驻泵准备失败: {e}");
            if let Ok(mut st) = status.lock() {
                *st = json!({
                    "running": false, "enabled": settings.enabled, "installed": false, "error": e,
                });
            }
            if let Ok(mut es) = enhance_status.lock() {
                *es = json!({
                    "running": false, "enabled": enhance_active, "drawn_tags": 0, "error": e,
                });
            }
            return;
        }
    };

    let mut installed = false;
    let mut next_install_at = Instant::now();
    let mut badges_disabled_by_error = false;
    let mut badge_failures = 0u32;
    let mut badges_dirty = false;
    let mut last_had_badges = false;
    let mut anchors: BTreeMap<String, (String, String, i64)> = BTreeMap::new();
    let mut last_badge_sync = Instant::now() - Duration::from_secs(10);
    let mut installed_at: Option<Instant> = None;
    let started_at = Instant::now();
    let mut last_status_touch = Instant::now() - Duration::from_secs(2);
    let mut last_mod_check = Instant::now() - Duration::from_secs(5);
    let mut payload_heartbeat_unloaded = false;
    // 本体增强的宿主慢计算放到独立增强线程；本主桥接线程独占 drain 心跳与所有 Qt 标签 IPC。
    let enh_stop = Arc::new(AtomicBool::new(false));
    let (enh_job_tx, enh_out_rx, _enh_handle): (
        Option<EnhanceJobTx>,
        Option<EnhanceOutRx>,
        Option<std::thread::JoinHandle<()>>,
    ) = if enhance_active {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<EnhanceCalcJob>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<EnhanceCalcOut>();
        let worker_svc = svc.clone();
        let worker_settings = enhance.clone();
        let worker_stop = Arc::clone(&enh_stop);
        let spawned = std::thread::Builder::new()
            .name("wxlink-enhance-calc".into())
            .spawn(move || {
                enhance_calc_worker_loop(worker_svc, worker_settings, worker_stop, job_rx, out_tx);
            });
        match spawned {
            Ok(h) => (Some(job_tx), Some(out_rx), Some(h)),
            Err(e) => {
                tracing::warn!("增强后台计算线程启动失败（防撤回心跳 drain 不受影响）: {e}");
                (None, None, None)
            }
        }
    } else {
        (None, None, None)
    };
    let mut enh_in_flight = 0usize;
    let mut last_enhance_sync = Instant::now() - Duration::from_secs(5);

    while !stop.load(Ordering::SeqCst) {
        // 泵若已自卸（心跳超时、owner 退出或外部卸载），常驻标志/owner 已变、心跳文件消失或模块不在：
        // 立刻退出停放，绝不发起会触发单次注入的 drain。
        let owner_ok = wechat::resident_owner_pid() == Some(std::process::id());
        if !wechat::resident_enabled() || !owner_ok || !wechat::resident_alive(wechat_pid) {
            payload_heartbeat_unloaded = true;
            break;
        }
        if last_mod_check.elapsed() >= Duration::from_secs(2) {
            last_mod_check = Instant::now();
            let pr = wechat::probe_resident_instances(wechat_pid);
            if !pr.standard {
                payload_heartbeat_unloaded = true;
                break;
            }
        }

        // 通道2 E8 安装（未开启 recall 时完全不装 E8；安装失败不影响心跳 drain 与增强绘制，2 秒后重试）
        if recall_active && !installed && Instant::now() >= next_install_at {
            next_install_at = Instant::now() + Duration::from_secs(2);
            match bridge::install(&svc, &effective_filter, settings.dry_run) {
                Ok(v) if v.get("installed").and_then(Value::as_bool) == Some(true) => {
                    installed = true;
                    installed_at = Some(Instant::now());
                    tracing::info!(
                        all_sessions = settings.all_sessions,
                        filter = %if effective_filter.is_empty() { "<all_sessions>" } else { &effective_filter },
                        dry_run = settings.dry_run,
                        heartbeat_timeout_ms = settings.heartbeat_timeout_ms,
                        "防撤回通道2 拦截已安装（本体增强共用桥接泵）"
                    );
                    if let Ok(mut st) = status.lock() {
                        *st = json!({
                            "running": true,
                            "enabled": true,
                            "installed": true,
                            "all_sessions": settings.all_sessions,
                            "filter_session": effective_filter,
                            "dry_run": settings.dry_run,
                            "badges_enabled": settings.badge_enabled && !badges_disabled_by_error,
                            "heartbeat_timeout_ms": settings.heartbeat_timeout_ms,
                            "active_secs_now": 0,
                        });
                    }
                }
                Ok(other) => {
                    if let Ok(mut st) = status.lock() {
                        *st = json!({ "running": true, "enabled": settings.enabled, "installed": false, "last_response": other });
                    }
                }
                Err(e) => {
                    tracing::warn!("防撤回桥接安装失败（2 秒后重试，期间保持心跳与增强绘制）: {e}");
                    if let Ok(mut st) = status.lock() {
                        *st = json!({ "running": true, "enabled": settings.enabled, "installed": false, "last_error": e.to_string() });
                    }
                }
            }
        }

        // 桥接心跳：每轮（约 0.3s）拉一次 drain 即给 payload 续保活心跳（本体增强单独开启时也续）。
        match bridge::drain(&svc) {
            Ok((events, st_payload)) => {
                if (installed
                    && st_payload.get("installed").and_then(Value::as_bool) == Some(false))
                    || !wechat::resident_enabled()
                    || wechat::resident_owner_pid() != Some(std::process::id())
                {
                    payload_heartbeat_unloaded = true;
                    break;
                }

                if recall_active {
                    for ev in events {
                        let source_tag = if ev.intercepted {
                            "external"
                        } else {
                            "dry_run"
                        };
                        let mut entry = recalls.lookup_seen_entry(
                            &ev.session,
                            &ev.server_id,
                            ev.ts,
                            source_tag,
                        );
                        if entry.is_none() {
                            if let Some(rec) = bridge::enrich_event(&svc, &ev) {
                                entry =
                                    RecallEntry::from_json(&bridge::record_to_recall_json(&rec));
                                if let Some(ref mut e) = entry {
                                    e.source = source_tag.to_string();
                                }
                            }
                        }
                        let entry = entry.unwrap_or_else(|| RecallEntry {
                            server_id: ev.server_id.clone(),
                            tip_local_id: String::new(),
                            tip_text: if ev.intercepted {
                                "已拦截撤回（原文补全暂缺）".to_string()
                            } else {
                                "dry-run 观察到撤回目标（未拦截，撤回已原生执行）".to_string()
                            },
                            session: ev.session.clone(),
                            sender: String::new(),
                            sender_wxid: String::new(),
                            orig_kind: "unknown".to_string(),
                            orig_text: String::new(),
                            orig_local_id: String::new(),
                            orig_db: String::new(),
                            orig_created_at: ev.ts,
                            recalled_at: ev.ts,
                            source: source_tag.to_string(),
                            orig_media_path: String::new(),
                        });

                        if ev.intercepted
                            && settings.badge_enabled
                            && !badges_disabled_by_error
                            && !entry.orig_text.trim().is_empty()
                        {
                            anchors.insert(
                                entry.server_id.clone(),
                                (
                                    entry.orig_text.clone(),
                                    settings.badge_text.clone(),
                                    entry.recalled_at,
                                ),
                            );
                            badges_dirty = true;
                        }

                        recalls.ingest_external(entry.clone());
                        if let Ok(mut q) = pending.lock() {
                            q.push_back(entry);
                            while q.len() > 256 {
                                q.pop_front();
                            }
                        }
                    }
                    if let Ok(mut st) = status.lock() {
                        if let Some(obj) = st.as_object_mut() {
                            obj.insert("installed".into(), json!(installed));
                            obj.insert("running".into(), json!(true));
                            obj.insert(
                                "active_secs_now".into(),
                                json!(installed_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)),
                            );
                            if let Some(d) = st_payload.get("dropped") {
                                obj.insert("payload_dropped".into(), d.clone());
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::debug!("桥接 drain 拉取失败（保持循环，按活性检查兜底）: {e}");
            }
        }

        if last_status_touch.elapsed() >= Duration::from_secs(1) {
            last_status_touch = Instant::now();
            if let Ok(mut st) = status.lock() {
                if let Some(obj) = st.as_object_mut() {
                    obj.insert("starting".into(), json!(false));
                    obj.insert("running".into(), json!(true));
                    if !recall_active {
                        obj.insert("enabled".into(), json!(false));
                        obj.insert("installed".into(), json!(false));
                        obj.insert("bridge_pump_running".into(), json!(true));
                        obj.insert(
                            "heartbeat_timeout_ms".into(),
                            json!(settings.heartbeat_timeout_ms),
                        );
                        obj.insert(
                            "active_secs_now".into(),
                            json!(started_at.elapsed().as_secs()),
                        );
                    } else if installed {
                        obj.insert(
                            "active_secs_now".into(),
                            json!(installed_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)),
                        );
                    }
                }
            }
        }

        if recall_active && settings.badge_enabled && !badges_disabled_by_error {
            let now_ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let before_anchors = anchors.len();
            anchors.retain(|_, (_, _, ts)| now_ts.saturating_sub(*ts) < 60);
            if anchors.len() != before_anchors {
                badges_dirty = true;
            }
            let specs: Vec<wxlink_core::payload_ipc::QtBadgeSpec> = anchors
                .iter()
                .map(|(id, (mt, bt, _))| {
                    let mt_short: String = mt.chars().take(24).collect();
                    wxlink_core::payload_ipc::QtBadgeSpec {
                        id: id.clone(),
                        match_text: mt_short,
                        badge_text: bt.clone(),
                        exact_match: false,
                    }
                })
                .collect();
            let specs_non_empty = !specs.is_empty();
            // 从未贴过角标且当前 specs 为空时不发空 qt_sync_badges；有旧角标需清或角标非空时保持原同步节奏。
            let badge_sync_due =
                badges_dirty || last_badge_sync.elapsed() >= Duration::from_secs(5);
            if (badges_dirty || specs_non_empty || last_had_badges) && badge_sync_due {
                match bridge::qt_sync_badges(&svc, specs) {
                    Ok(res) => {
                        badge_failures = 0;
                        badges_dirty = false;
                        last_had_badges = specs_non_empty;
                        last_badge_sync = Instant::now();
                        if let Ok(mut st) = status.lock() {
                            if let Some(obj) = st.as_object_mut() {
                                obj.insert("last_badge_result".into(), res);
                            }
                        }
                    }
                    Err(e) => {
                        badge_failures += 1;
                        tracing::warn!("Qt 防撤回角标同步失败（第 {badge_failures} 次）: {e}");
                        if badge_failures >= 2 {
                            badges_disabled_by_error = true;
                            tracing::warn!(
                                "Qt 角标同步连续失败，已熔断角标功能；防撤回原文拦截与心跳继续生效"
                            );
                        }
                    }
                }
            }
        }

        // 本体增强与心跳解耦：后台线程只做宿主快照只读计算，所有 Qt IPC 由本主桥接线程串行执行。
        // 每轮最多处理 1 个在途 job（enh_in_flight==0 才发下一拍），单轮 IPC 仅毫秒级，绝不影响上方 0.3s drain。
        if let Some(rx) = &enh_out_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(EnhanceCalcOut::Done(st)) => {
                        enh_in_flight = enh_in_flight.saturating_sub(1);
                        if let Ok(mut es) = enhance_status.lock() {
                            *es = st;
                        }
                    }
                    Ok(EnhanceCalcOut::Sync { pending, reply_tx }) => {
                        let res = bridge::qt_sync_enhance(&svc, &pending.tags);
                        let _ = reply_tx.send((pending, res));
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                enh_in_flight = 0;
                if let Ok(mut es) = enhance_status.lock() {
                    *es = json!({
                        "running": false,
                        "enabled": enhance.active(),
                        "phase": "worker_exited",
                        "last_error": "本体增强计算线程意外退出",
                    });
                }
            }
        }
        if enhance_active
            && enh_in_flight == 0
            && last_enhance_sync.elapsed() >= Duration::from_millis(1000)
        {
            last_enhance_sync = Instant::now();
            let job = match bridge::qt_query_chat_rows(&svc) {
                Ok(raw) => {
                    EnhanceCalcJob::Rows(crate::ui_enhance::ChatRowsSnapshot::from_value(&raw))
                }
                Err(e) => EnhanceCalcJob::QueryFailed(e.to_string()),
            };
            if let Some(tx) = &enh_job_tx {
                if tx.send(job).is_ok() {
                    enh_in_flight += 1;
                } else {
                    enh_in_flight = 0;
                }
            }
        }

        // 无「空闲自卸」：只要桥接活着心跳就在续，无人撤回也持续值守；失联超阈值由 payload 自卸。
        guard_sleep_or_stop(&stop, 300);
    }

    // 退出主心跳循环即通知增强后台线程停止：此后主线程不再发任何 Qt 标签 IPC（后台从不直接发 IPC），
    // 后台在 ≤50ms 的轮询醒点看到 enh_stop 或通道断开后自行退出，因此无需 join 等待慢快照计算，
    // 也绝不会在 cleanup_session 清理完成后出现迟到的标签下发或 enhance_status 覆盖。
    enh_stop.store(true, Ordering::SeqCst);

    if payload_heartbeat_unloaded {
        // payload 侧已由心跳超时自卸完成（E8 已还原、标签已清、DLL 已 FreeLibrary）：只恢复宿主内存 inject_mode，绝不拉新模块。
        mode_guard.disarm_and_restore();
        if let Ok(mut st) = status.lock() {
            *st = json!({
                "running": false,
                "enabled": settings.enabled,
                "installed": false,
                "auto_unloaded": true,
                "unload_reason": "heartbeat_timeout",
                "dll_unloaded": true,
                "modules_left": 0,
                "badges_cleared": true,
                "heartbeat_timeout_ms": settings.heartbeat_timeout_ms,
            });
        }
        if let Ok(mut es) = enhance_status.lock() {
            *es = json!({
                "running": false,
                "enabled": enhance_active,
                "drawn_tags": 0,
                "auto_unloaded": true,
                "unload_reason": "heartbeat_timeout",
                "dll_unloaded": true,
                "modules_left": 0,
                "badges_cleared": true,
            });
        }
        return;
    }

    cleanup_session(
        &svc,
        wechat_pid,
        &status,
        &enhance_status,
        &mut mode_guard,
        settings.enabled,
        enhance_active,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "host")]
    fn gs(
        enabled: bool,
        all_sessions: bool,
        filter: &str,
        hb_ms: u64,
    ) -> wxlink_core::recall_guard::GuardSettings {
        wxlink_core::recall_guard::GuardSettings {
            enabled,
            all_sessions,
            filter_session: filter.to_string(),
            dry_run: false,
            badge_enabled: true,
            badge_text: "已防撤回".to_string(),
            heartbeat_timeout_ms: hb_ms,
        }
    }

    #[test]
    #[cfg(feature = "host")]
    fn bridge_step_plans_full_intercept_and_park_no_auto_rearm() {
        use wxlink_core::profile::UiEnhanceProfile;
        let pdef = wxlink_core::profile::RecallProfile::default();
        let g = wxlink_core::recall_guard::GuardSettings::from_recall_profile(&pdef);
        assert_eq!(g, wxlink_core::recall_guard::GuardSettings::default());
        assert!(!g.enabled && g.all_sessions && g.heartbeat_timeout_ms == 5000);

        let ue_off = UiEnhanceProfile::default();
        let ue_on = UiEnhanceProfile {
            enabled: true,
            ..Default::default()
        };
        assert!(ue_on.active() && !ue_off.active());

        let a = gs(true, true, "", 5000);
        let k1 = WorkerKey::from_settings(&a, &ue_off, "p.toml".into());
        assert_eq!(k1.filter_session, "", "全量模式 WorkerKey 过滤串恒为空");

        assert_eq!(
            plan_bridge_step(false, false, &None, &a, &ue_off, "p.toml", true, false),
            BridgeStep::Spawn(k1.clone())
        );
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k1.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Keep
        );
        // 旧线程未跑完清理时绝不起新线程
        let b = gs(true, true, "", 8000);
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k1.clone()),
                &b,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::WaitOld
        );
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k1.clone()),
                &b,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::ReapToSpawn(WorkerKey::from_settings(&b, &ue_off, "p.toml".into()))
        );

        // 同 key 自行退出（心跳自卸后 worker 确认消失退出）-> ReapPark 停放不自动重注
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k1.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::ReapPark
        );
        assert_eq!(
            plan_bridge_step(
                false,
                false,
                &Some(k1.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Keep,
            "心跳自卸停放后绝不能被 tick 自动重注"
        );

        // 改策略键或切 enabled=false 再开，都可再次武装
        assert_eq!(
            plan_bridge_step(
                false,
                false,
                &Some(k1.clone()),
                &b,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Spawn(WorkerKey::from_settings(&b, &ue_off, "p.toml".into()))
        );
        let off = gs(false, true, "", 5000);
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k1.clone()),
                &off,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::ReapDisabled
        );
        assert_eq!(
            plan_bridge_step(false, false, &None, &off, &ue_off, "p.toml", true, false),
            BridgeStep::StayDisabled
        );

        // 本体增强单独开启（通道2 enabled=false）也必须拉起桥接与标准泵
        assert_eq!(
            plan_bridge_step(false, false, &None, &off, &ue_on, "p.toml", true, false),
            BridgeStep::Spawn(WorkerKey::from_settings(&off, &ue_on, "p.toml".into())),
            "仅开启本体增强绘制时桥接也必须工作"
        );
        // 本体增强开启全部内容项都关掉 -> active=false，不单独拉起桥接
        let ue_empty = UiEnhanceProfile {
            enabled: true,
            show_seconds: false,
            show_sender_wxid: false,
            show_group_role: false,
            show_sender_name: false,
            placement: "beside_bubble".to_string(),
        };
        assert!(!ue_empty.active());
        assert_eq!(
            plan_bridge_step(false, false, &None, &off, &ue_empty, "p.toml", true, false),
            BridgeStep::StayDisabled
        );

        // 测试环境禁止真实起 worker
        assert_eq!(
            plan_bridge_step(false, false, &None, &a, &ue_off, "p.toml", false, false),
            BridgeStep::StayDisabled
        );

        // 回归：本体增强已开启时单独开/关通道2 enabled 也必须触发换代（WantOld -> ReapToSpawn），绝不能 Keep 不装/不卸 E8
        let k_off_running = WorkerKey::from_settings(&off, &ue_on, "p.toml".into());
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k_off_running.clone()),
                &a,
                &ue_on,
                "p.toml",
                true,
                false
            ),
            BridgeStep::WaitOld,
            "增强开启中打开通道2 enabled 必须停旧换代（装 E8）"
        );
        let k_on_running = WorkerKey::from_settings(&a, &ue_on, "p.toml".into());
        assert_ne!(k_off_running, k_on_running);
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k_off_running.clone()),
                &a,
                &ue_on,
                "p.toml",
                true,
                false
            ),
            BridgeStep::ReapToSpawn(k_on_running.clone()),
            "旧线程清理完成后必须起新代装上 E8"
        );
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k_on_running.clone()),
                &off,
                &ue_on,
                "p.toml",
                true,
                false
            ),
            BridgeStep::WaitOld,
            "增强开启中关闭通道2 enabled 必须停旧换代（卸 E8）"
        );
    }

    #[test]
    #[cfg(feature = "host")]
    fn profile_recall_get_and_save_envelopes_enforce_rev_and_protected_keys() {
        let base = r#"[meta]
weixin_version = "4.2.1.57"
dll_size = 211900976
dll_sha256 = "ABCD"

[recall]
verified = true
call_site_rva = 0x17AAF3A
target_fn_rva = 0x17AAF90
expected_call_hex = "e8 51 00 00 00"
newmsgid_offset = 0x248
session_offset = 0x270
ret_value = 1
xml_ptr_offset = 0x150
enabled = false
all_sessions = true
filter_session = ""
dry_run = false
badge_enabled = true
badge_text = "已防撤回"
heartbeat_timeout_ms = 5000
"#;
        let dir = std::env::temp_dir().join(format!(
            "wxlink-precall-io-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("4.2.1.57.toml");
        std::fs::write(&path, base).unwrap();

        let got = profile_recall_get_json(&path, serde_json::json!({"running": false}))
            .expect("get 成功");
        assert_eq!(got["valid"], true);
        assert_eq!(got["version"], "4.2.1.57");
        let rev = got["rev"].as_str().unwrap().to_string();
        let recall_obj = got["recall"].as_object().unwrap();
        assert_eq!(recall_obj["all_sessions"], true);

        // 改坏 RVA 即使 save=true 也不落盘
        let bad_rva = base.replace("call_site_rva = 0x17AAF3A", "call_site_rva = 0x2000");
        let (resp_bad, gs_none) =
            profile_recall_save_json(&path, &bad_rva, true, Some(&rev)).unwrap();
        assert_eq!(resp_bad["valid"], false);
        assert_eq!(resp_bad["saved"], false);
        assert!(gs_none.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            base,
            "非法保存绝不动文件"
        );

        // save=false 只校验不写盘
        let good = base
            .replace("enabled = false", "enabled = true")
            .replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 8000");
        let (resp_val, gs_none2) =
            profile_recall_save_json(&path, &good, false, Some(&rev)).unwrap();
        assert_eq!(resp_val["valid"], true);
        assert_eq!(resp_val["saved"], false);
        assert!(gs_none2.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), base);

        // base_rev 过期 -> conflict，不写盘
        let (resp_conf, gs_conf) =
            profile_recall_save_json(&path, &good, true, Some("wrong-rev")).unwrap();
        assert_eq!(resp_conf["conflict"], true);
        assert_eq!(resp_conf["saved"], false);
        assert!(gs_conf.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), base);

        // 正确保存 -> 落盘并返回新 GuardSettings
        let (resp_save, gs_save) =
            profile_recall_save_json(&path, &good, true, Some(&rev)).unwrap();
        assert_eq!(resp_save["saved"], true);
        assert_eq!(
            resp_save["rev"],
            wxlink_core::recall_guard::profile_rev(&good)
        );
        let (gs, uie_def) = gs_save.expect("保存成功必须返回新策略");
        assert!(gs.enabled && gs.all_sessions && gs.heartbeat_timeout_ms == 8000);
        assert!(!uie_def.enabled, "未改 [ui_enhance] 时保持默认关闭");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), good);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn mk(
        local_id: &str,
        server_id: Option<&str>,
        local_type: i64,
        kind: &str,
        text: &str,
    ) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_abc".into(),
            local_id: local_id.into(),
            sender_id: "2".into(),
            is_self: false,
            local_type,
            create_time: 1_700_000_010,
            kind: kind.into(),
            text: text.into(),
            group_sender: None,
            sender_name: Some("Alice".into()),
            at_users: Vec::new(),
            own_wxid: None,
            sender_wxid: Some("wxid_alice".into()),
            quote_sender: None,
            quote_text: None,
            server_id: server_id.map(String::from),
            revoke_target_id: None,
        }
    }

    #[test]
    fn archive_captures_original_on_revoke_tip_and_persists() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("wxlink_live_recalls_{nanos}.json"));

        let hub = RecallHub::open(path.clone());
        let orig = mk("10", Some("9001"), 1, "text", "secret hello");
        assert!(hub.observe(&orig, "wxid_alice").is_none());

        let mut tip = mk(
            "11",
            Some("9002"),
            10_002,
            "revoke",
            "\"Alice\" 撤回了一条消息",
        );
        tip.create_time = 1_700_000_020;
        tip.revoke_target_id = Some("9001".into());
        let entry = hub
            .observe(&tip, "wxid_alice")
            .expect("should match original");
        assert_eq!(entry.server_id, "9001");
        assert_eq!(entry.orig_text, "secret hello");
        assert_eq!(entry.tip_local_id, "11");
        assert_eq!(entry.source, "tip");

        // 重复投递同一撤回提示不应重复记录
        assert!(hub.observe(&tip, "wxid_alice").is_none());
        assert_eq!(hub.list(RecallMode::Archive, None, 20).unwrap().len(), 1);
        assert_eq!(
            hub.list(RecallMode::External, None, 20).unwrap_err(),
            "external_not_configured"
        );

        // 重开文件应恢复已留档记录
        let reopened = RecallHub::open(path.clone());
        let items = reopened
            .list(RecallMode::Archive, Some("wxid_alice"), 20)
            .unwrap();
        assert_eq!(items, vec![entry]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn diff_window_detects_vanished_message_and_preserves_media() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("wxlink_recall_phase2_{nanos}"));
        let path = dir.join("live-recalls.json");
        let hub = RecallHub::open(path.clone());

        let mut old = mk("1", Some("100"), 1, "text", "older than window");
        old.create_time = 1_000;
        let mut gone = mk("2", Some("200"), 3, "image", "[图片]");
        gone.create_time = 2_000;
        let mut kept = mk("3", Some("300"), 1, "text", "still here");
        kept.create_time = 2_010;

        hub.observe(&old, "wxid_alice");
        hub.observe(&gone, "wxid_alice");
        hub.observe(&kept, "wxid_alice");

        let saved = hub
            .save_media_bytes("wxid_alice", "200", "jpg", b"\xFF\xD8\xFF\xE0demo\xFF\xD9")
            .expect("save recall media");
        assert!(saved.is_file());

        // 空快照不误报
        assert!(hub.observe_window("wxid_alice", &[], 2_050).is_empty());

        // 当前窗口只剩 server_id=300（created_at=2010? 这里设 min=1990 覆盖 2000，不覆盖 1000）
        let found = hub.observe_window(
            "wxid_alice",
            &[DiffCandidate {
                db: "message_0.db".into(),
                local_id: "3".into(),
                server_id: "300".into(),
                created_at: 1_990,
            }],
            2_050,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].server_id, "200");
        assert_eq!(found[0].source, "diff");
        assert_eq!(found[0].orig_kind, "image");
        assert_eq!(
            PathBuf::from(&found[0].orig_media_path),
            saved,
            "差集留档应自动带上即时保全的图片路径"
        );
        // 再次运行不重复上报
        assert!(hub
            .observe_window(
                "wxid_alice",
                &[DiffCandidate {
                    db: "message_0.db".into(),
                    local_id: "3".into(),
                    server_id: "300".into(),
                    created_at: 1_990,
                }],
                2_060,
            )
            .is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "host")]
    fn host_base_profile_text() -> &'static str {
        r#"[meta]
weixin_version = "4.2.1.57"
dll_size = 211900976
dll_sha256 = "ABCD"

[recall]
verified = true
call_site_rva = 0x17AAF3A
target_fn_rva = 0x17AAF90
expected_call_hex = "e8 51 00 00 00"
newmsgid_offset = 0x248
session_offset = 0x270
ret_value = 1
xml_ptr_offset = 0x150
enabled = false
all_sessions = true
filter_session = ""
dry_run = false
badge_enabled = true
badge_text = "已防撤回"
heartbeat_timeout_ms = 5000
"#
    }

    #[cfg(feature = "host")]
    fn unique_test_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wxlink-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    #[cfg(feature = "host")]
    fn bridge_step_stop_pending_never_keeps_until_reaped() {
        use wxlink_core::profile::UiEnhanceProfile;
        let ue_off = UiEnhanceProfile::default();
        let a = gs(true, true, "", 5000);
        let b = gs(true, true, "", 8000);
        let off = gs(false, true, "", 5000);
        let k_a = WorkerKey::from_settings(&a, &ue_off, "p.toml".into());
        let k_b = WorkerKey::from_settings(&b, &ue_off, "p.toml".into());

        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k_a.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Keep
        );
        // 改 B 进入停旧等待后 stop_pending=true；即便立刻改回 A 也绝不能再 Keep。
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k_a.clone()),
                &b,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::WaitOld
        );
        let back_to_a = plan_bridge_step(
            true,
            false,
            &Some(k_a.clone()),
            &a,
            &ue_off,
            "p.toml",
            true,
            true,
        );
        assert_eq!(back_to_a, BridgeStep::WaitOld);
        assert_ne!(back_to_a, BridgeStep::Keep);
        assert_eq!(
            plan_bridge_step(
                true,
                false,
                &Some(k_a.clone()),
                &off,
                &ue_off,
                "p.toml",
                true,
                true
            ),
            BridgeStep::WaitOld
        );

        // 旧线程 finished 后：want_on 走 ReapToSpawn（不是 ReapPark），!want_on 走 ReapDisabled。
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k_a.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                true
            ),
            BridgeStep::ReapToSpawn(k_a.clone())
        );
        assert_eq!(
            plan_bridge_step(
                true,
                true,
                &Some(k_a.clone()),
                &off,
                &ue_off,
                "p.toml",
                true,
                true
            ),
            BridgeStep::ReapDisabled
        );

        // 非 stop_pending 的既有语义完全不变：自卸后无句柄且 key 未变仍 Keep 停放不自动重注。
        assert_eq!(
            plan_bridge_step(
                false,
                false,
                &Some(k_a.clone()),
                &a,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Keep
        );
        assert_eq!(
            plan_bridge_step(
                false,
                false,
                &Some(k_a.clone()),
                &b,
                &ue_off,
                "p.toml",
                true,
                false
            ),
            BridgeStep::Spawn(k_b)
        );
    }

    #[test]
    #[cfg(feature = "host")]
    fn build_disabled_status_preserves_unsafe_unload_refused() {
        let prev = json!({
            "running": false,
            "enabled": true,
            "installed": true,
            "dll_unloaded": false,
            "modules_left": 1,
            "pump_exited": false,
            "badges_cleared": false,
        });
        let normal = build_disabled_status(false, &prev, false);
        assert_eq!(normal["running"], false);
        assert_eq!(normal["enabled"], false);
        assert_eq!(normal["installed"], false);
        assert_eq!(normal["unload_reason"], "bridge_stop");
        assert_eq!(normal["dll_unloaded"], false);
        assert_eq!(normal["modules_left"], 1);
        assert!(normal.get("unsafe_unload_refused").is_none());
        assert!(normal.get("drawn_tags").is_none());

        let e_normal = build_disabled_status(false, &prev, true);
        assert_eq!(e_normal["drawn_tags"], 0);
        assert_eq!(e_normal["dll_unloaded"], false);
        assert!(e_normal.get("installed").is_none() || e_normal["installed"] == false);
        assert!(e_normal.get("unsafe_unload_refused").is_none());

        // unsafe_unload_refused=true：保留 installed（缺省补 true）、告警标记与 error，不被 installed:false 覆盖。
        let unsafe_prev = json!({
            "running": false,
            "enabled": false,
            "installed": true,
            "unsafe_unload_refused": true,
            "error": "E8 还原未确认，按防 UAF 红线保留模块驻留",
        });
        let u = build_disabled_status(false, &unsafe_prev, false);
        assert_eq!(u["installed"], true);
        assert_eq!(u["unsafe_unload_refused"], true);
        assert_eq!(u["error"], unsafe_prev["error"]);
        assert_eq!(u["enabled"], false);

        let no_installed_prev = json!({
            "unsafe_unload_refused": true,
            "error": "驻留保护",
        });
        let u2 = build_disabled_status(true, &no_installed_prev, false);
        assert_eq!(u2["installed"], true);
        assert_eq!(u2["error"], "驻留保护");

        // for_enhance 用自己的 prev_e（含自身 error），不依赖通道2 status 里的字段。
        let prev_e = json!({
            "running": false,
            "enabled": false,
            "unsafe_unload_refused": true,
            "error": "增强侧驻留保护原因",
        });
        let ue = build_disabled_status(false, &prev_e, true);
        assert_eq!(ue["unsafe_unload_refused"], true);
        assert_eq!(ue["installed"], true);
        assert_eq!(ue["error"], "增强侧驻留保护原因");
        assert_eq!(ue["drawn_tags"], 0);
    }

    #[test]
    #[cfg(feature = "host")]
    fn profile_save_unchanged_skips_write_and_prunes_only_numeric_backups() {
        fn numeric_bak_count(dir: &Path, fname: &str) -> usize {
            let prefix = format!("{fname}.bak-");
            let mut n = 0usize;
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(suf) = name.strip_prefix(&prefix) {
                    if !suf.is_empty()
                        && suf.bytes().all(|b| b.is_ascii_digit())
                        && entry
                            .file_type()
                            .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
                    {
                        n += 1;
                    }
                }
            }
            n
        }

        let base = host_base_profile_text();
        let dir = unique_test_dir("recall-bak-prune");
        fs::create_dir_all(&dir).unwrap();
        let fname = "4.2.1.57.toml";
        let path = dir.join(fname);
        fs::write(&path, base).unwrap();

        // 预置 9 个合法数字 .bak + 各类干扰项
        for i in 0..9 {
            fs::write(
                dir.join(format!("{fname}.bak-{}", 100 + i)),
                format!("old-{i}"),
            )
            .unwrap();
        }
        let manual_bak = dir.join(format!("{fname}.bak-manual"));
        fs::write(&manual_bak, "manual-keep").unwrap();
        let dir_bak = dir.join(format!("{fname}.bak-999999"));
        fs::create_dir(&dir_bak).unwrap();
        fs::write(dir_bak.join("inside.txt"), "keep-dir").unwrap();
        let nonnum_bak = dir.join(format!("{fname}.bak-12ab"));
        fs::write(&nonnum_bak, "keep-nonnum").unwrap();
        let other_bak = dir.join("4.2.1.58.toml.bak-50");
        fs::write(&other_bak, "keep-other").unwrap();

        // 内容未变连续两次 save：不新增 .bak、mtime 不变、saved=true 且返回 policy_opt。
        let mtime_before = fs::metadata(&path).unwrap().modified().unwrap();
        for _ in 0..2 {
            let (resp, pol) = profile_recall_save_json(&path, base, true, None).unwrap();
            assert_eq!(resp["saved"], true);
            assert_eq!(resp["rev"], wxlink_core::recall_guard::profile_rev(base));
            assert!(pol.is_some(), "未变更保存也必须返回策略供重武装");
        }
        let mtime_after = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            mtime_before, mtime_after,
            "内容未变时不得改写文件导致 mtime 变化"
        );
        assert_eq!(
            numeric_bak_count(&dir, fname),
            9,
            "未变更保存不得新增或清理数字备份"
        );

        // 连续 7 次真变更：每次先备份再原子替换并裁剪，最终只剩最新 5 个合法数字备份。
        let mut last_text = String::new();
        for hb in [6100u64, 6200, 6300, 6400, 6500, 6600, 6700] {
            let next = base.replace(
                "heartbeat_timeout_ms = 5000",
                &format!("heartbeat_timeout_ms = {hb}"),
            );
            let (resp, pol) = profile_recall_save_json(&path, &next, true, None).unwrap();
            assert_eq!(resp["saved"], true);
            assert!(pol.is_some());
            last_text = next;
        }
        assert_eq!(
            numeric_bak_count(&dir, fname),
            5,
            "真变更后只保留最新 5 个数字备份"
        );
        for i in 0..9 {
            assert!(
                !dir.join(format!("{fname}.bak-{}", 100 + i)).exists(),
                "旧的小序号数字备份应被裁剪掉"
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), last_text);

        // 干扰项全部原样保留，临时 tmp 文件不残留
        assert_eq!(fs::read_to_string(&manual_bak).unwrap(), "manual-keep");
        assert!(dir_bak.is_dir());
        assert!(dir_bak.join("inside.txt").exists());
        assert_eq!(fs::read_to_string(&nonnum_bak).unwrap(), "keep-nonnum");
        assert_eq!(fs::read_to_string(&other_bak).unwrap(), "keep-other");
        let prefix_tmp = format!("{fname}.tmp-");
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            assert!(
                !entry.file_name().to_string_lossy().starts_with(&prefix_tmp),
                "保存成功后不应残留 tmp 文件"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(feature = "host")]
    fn profile_recall_get_isolates_bad_recall_from_good_ui_enhance() {
        let base = format!(
            "{}
[qt]
verified = true

[ui_enhance]
enabled = true
placement = \"below_bubble\"
show_sender_name = true
",
            host_base_profile_text()
        );
        let dir = unique_test_dir("recall-get-partial");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("4.2.1.57.toml");

        fs::write(&path, &base).unwrap();
        let ok_get = profile_recall_get_json(&path, json!({"installed": false})).unwrap();
        assert_eq!(ok_get["valid"], true);
        assert_eq!(ok_get["ui_enhance"]["placement"], "below_bubble");
        assert_eq!(ok_get["ui_enhance"]["show_sender_name"], true);
        for k in [
            "ok",
            "saved",
            "path",
            "version",
            "text",
            "rev",
            "valid",
            "syntax_valid",
            "problems",
            "recall",
            "ui_enhance",
            "guard_status",
        ] {
            assert!(ok_get.get(k).is_some(), "缺少原响应键 {k}");
        }

        // [recall] 字段校验失败但 TOML 语法正常、[ui_enhance] 合法：recall 报 invalid，ui_enhance 仍返回磁盘真值。
        let bad_recall = base.replace("heartbeat_timeout_ms = 5000", "heartbeat_timeout_ms = 100");
        fs::write(&path, &bad_recall).unwrap();
        let partial = profile_recall_get_json(&path, json!({"installed": false})).unwrap();
        assert_eq!(partial["valid"], false);
        assert_eq!(partial["syntax_valid"], true);
        assert_eq!(partial["recall"], Value::Null);
        assert!(partial["problems"]
            .as_array()
            .is_some_and(|a| !a.is_empty()));
        assert_eq!(partial["ui_enhance"]["enabled"], true);
        assert_eq!(partial["ui_enhance"]["placement"], "below_bubble");
        assert_eq!(partial["ui_enhance"]["show_sender_name"], true);
        assert_eq!(partial["text"], bad_recall);

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, feature = "host"))]
mod enhance_heartbeat_decouple_tests {
    use super::*;
    use std::time::Duration;

    fn test_svc() -> wxlink_core::service::Service {
        wxlink_core::service::Service::new(wxlink_core::service::Config::default())
    }

    fn test_uie() -> wxlink_core::profile::UiEnhanceProfile {
        wxlink_core::profile::UiEnhanceProfile {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn enhance_worker_handles_query_error_and_minimized_rows_offline_and_stops() {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<EnhanceCalcJob>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<EnhanceCalcOut>();
        let stop = Arc::new(AtomicBool::new(false));
        let ws = Arc::clone(&stop);
        let h = std::thread::spawn(move || {
            enhance_calc_worker_loop(test_svc(), test_uie(), ws, job_rx, out_tx);
        });

        job_tx
            .send(EnhanceCalcJob::QueryFailed("模拟Qt查询失败XYZ".into()))
            .unwrap();
        match out_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            EnhanceCalcOut::Done(v) => {
                assert_eq!(v["phase"], "query_error");
                assert_eq!(v["running"], true);
                assert!(v["last_error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("模拟Qt查询失败XYZ"));
            }
            EnhanceCalcOut::Sync { .. } => panic!("query_error 不应要求标签同步"),
        }

        // 最小化空行快照在后台纯计算路径直接完成，不产生任何 Qt IPC 同步请求。
        job_tx
            .send(EnhanceCalcJob::Rows(crate::ui_enhance::ChatRowsSnapshot {
                found: true,
                minimized: true,
                rows: Vec::new(),
                session_cells: Vec::new(),
            }))
            .unwrap();
        match out_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            EnhanceCalcOut::Done(v) => assert_eq!(v["phase"], "window_minimized"),
            EnhanceCalcOut::Sync { .. } => panic!("无可见行不应要求标签同步"),
        }

        stop.store(true, Ordering::SeqCst);
        h.join().expect("后台增强线程必须能正常 join 退出");
    }

    #[test]
    fn enhance_worker_exits_immediately_when_job_channel_drops_without_stop_flag() {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<EnhanceCalcJob>();
        let (out_tx, _out_rx) = std::sync::mpsc::channel::<EnhanceCalcOut>();
        let stop = Arc::new(AtomicBool::new(false));
        let ws = Arc::clone(&stop);
        drop(job_tx);
        let h = std::thread::spawn(move || {
            enhance_calc_worker_loop(test_svc(), test_uie(), ws, job_rx, out_tx);
        });
        assert!(!stop.load(Ordering::SeqCst));
        h.join()
            .expect("job channel 断开即使 stop 未置位也必须立即退出");
    }
}
