//! 本地待审批草稿队列（`draft_mode`）与审批认领状态机。
//!
//! # 为什么需要持久化
//!
//! 草稿模式的意义是「先审后发」：模型生成的回复在人工批准前**不能丢**，
//! 也不能因为 engine 重启就消失。engine 和独立 bot 按相同的启动路径规则
//! 定位 `bot-drafts.json`，避免切换入口后看不到待审批队列。
//!
//! # 为什么上限 200
//!
//! 没人审批时队列会一直涨。超过上限丢弃最旧的草稿，避免文件无限增长；
//! 最新的草稿通常才是用户正在等的。
//!
//! # 为什么写事务要拿旁路 `.lock` 独占锁并重新读盘
//!
//! 两个实例（engine 与独立 bot、或重启前后的旧内存）各自缓存一份 `drafts` 时，
//! 「拿内存快照全量覆盖文件」会互相吞掉对方刚写入的草稿或复用同一个 `next_id`。
//! 所以所有写事务都锁定名称稳定的 `bot-drafts.json.lock` 旁文件（`LockFileEx`，
//! 跨进程、跨线程不同句柄互斥），在锁内重新读磁盘最新状态、改、写临时文件再原子
//! rename。读者不加锁直接 `fs::read`：因为写入方只在同目录 rename 完整文件，
//! 读者要么拿到旧完整文件、要么拿到新完整文件，绝不会读到半截 JSON。
//!
//! # 为什么审批必须先落盘 `Approving` 再发送
//!
//! 旧流程是「内存 get → 发送 → remove」：两人同时点批准会双发；发送途中进程崩溃，
//! 重启后草稿仍是 `Pending` 又会被重发；`remove` 若磁盘写失败却先删内存，重启后
//! 已发过的草稿会「复活」。现在 `claim_for_approve` **先把 `Approving` 写进磁盘**，
//! 写盘失败直接报错、调用方绝不能发送；发送成功才 `complete_approve_remove` 出队，
//! 明确失败才 `rollback_approve` 退回 `Pending`。即使出队写盘失败，磁盘上它也仍是
//! `Approving`，其它实例不会把它当 `Pending` 盲批重发。

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 队列最大长度。超出时丢弃最旧的草稿。
pub const MAX_DRAFTS: usize = 200;

/// 草稿生成后对方又发来达到该条数的新消息时，提示语境可能已过时（仅提示不阻止审批）。
pub const STALE_NEWER_MSGS: u64 = 3;

/// 草稿生成至今达到该秒数（10 分钟）时，提示语境可能已过时（仅提示不阻止审批）。
pub const STALE_AGE_SECS: u64 = 600;

/// 启动恢复孤儿认领时写入 `last_error` 的固定提示：发送结果未知，必须先人工核对微信记录。
pub const ORPHAN_CLAIM_WARNING: &str =
    "上次审批在发送途中中断，发送结果未知：消息可能已发出，重试前请先核对微信聊天记录";

/// 并发/重复认领冲突错误中的核心提示语（`claim_for_approve` 报错必含此子串）。
pub const ERR_APPROVING_IN_PROGRESS: &str = "正在审批发送中";

/// 对 `Approving` 状态草稿执行拒绝时返回的错误（防止与正在发送的请求打架）。
pub const ERR_REJECT_WHILE_APPROVING: &str = "该草稿正在审批发送中，不能拒绝；请等待发送结果";

/// `last_error` 最大字符数：避免超长底层错误把草稿 JSON 撑得过大；按字符截断防 UTF-8 切半。
const MAX_ERROR_CHARS: usize = 300;

/// 同进程临时文件序号：配合 pid 让临时文件名唯一，多实例/多线程绝不抢同一个 `.tmp`。
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 草稿的持久化审批状态。
///
/// 序列化为 snake_case（`"pending"` / `"approving"`），与 `wxlink-ipc` 的
/// `DRAFT_STATUS_PENDING` / `DRAFT_STATUS_APPROVING` 取值一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    /// 待审批：可以被 `claim_for_approve` 认领。
    #[default]
    Pending,
    /// 已落盘认领、正在（或曾在）发送途中：其它实例必须拒绝重复批准。
    Approving,
}

impl DraftStatus {
    /// 返回线协议字符串（`"pending"` / `"approving"`），便于直接填入 `DraftDto.status`。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approving => "approving",
        }
    }
}

/// 一条待审批草稿。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Draft {
    pub id: u64,
    /// 发送目标（运行时已解析成 wxid / 会话 id）。
    pub target: String,
    /// 来源消息表名，便于排查原消息。
    #[serde(default)]
    pub table: String,
    /// 触发本次回复的收到的消息原文（老记录兼容字段，新记录为批次拼接/首条文本）。
    #[serde(default)]
    pub incoming_text: String,
    /// 生成的回复正文。
    pub reply: String,
    /// 精确物理气泡分段列表（仅多气泡草稿写入，长度 >= 2；空表示单气泡或未记录边界的旧草稿）。
    ///
    /// # 为什么不靠 `\n` 在批准时猜分段
    ///
    /// 规则/兜底回复本身可能含换行，且 `segmented_reply` 配置可能在草稿生成后被改动。
    /// 批准时若按换行盲拆会把一条规则回复拆成多条。持久化精确边界后按原边界发。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<String>,
    /// 回复来源：exact / contains / llm / fallback。
    #[serde(default)]
    pub source: String,
    /// LLM 耗时（毫秒），规则/兜底为 null。
    #[serde(default)]
    pub llm_ms: Option<u64>,
    /// 入队时间（Unix 秒）。
    #[serde(default)]
    pub created_at: u64,
    /// 源消息稳定键（`db|table|local_id`），供调用方统计草稿之后的新消息条数。
    #[serde(default)]
    pub msg_key: Option<String>,
    /// 源会话 wxid / 群 id（触发消息所在会话，供上下文与记忆归属参考）。
    #[serde(default)]
    pub source_conversation: Option<String>,
    /// 本机账号 wxid（多账号环境下草稿批准后更新对应账号的心情/记忆作用域）。
    #[serde(default)]
    pub account_id: Option<String>,
    /// 发言人真实 wxid，供审批发出后更新对应成员的记忆/心情。
    #[serde(default)]
    pub speaker_id: Option<String>,
    /// 发言人显示名（仅展示用，不作身份键）。
    #[serde(default)]
    pub speaker_name: Option<String>,
    /// 触发本回复的本批消息原文列表；老记录为空时用 `trigger_texts_or_legacy` 回退。
    #[serde(default)]
    pub trigger_texts: Vec<String>,
    /// 审批状态机状态；旧 JSON 缺失时默认 `Pending`。
    #[serde(default)]
    pub status: DraftStatus,
    /// 上次审批失败原因或孤儿认领警告；认领成功时故意保留，直到成功出队或新失败覆盖。
    #[serde(default)]
    pub last_error: Option<String>,
    /// 最近状态变更时间（Unix 秒），新建时等于 `created_at`；旧记录默认 0。
    #[serde(default)]
    pub updated_at: u64,
}

impl Draft {
    /// 返回触发本回复的消息原文列表；老记录 `trigger_texts` 为空时回退到 `incoming_text`。
    ///
    /// 若 `incoming_text` 也为空则返回空 Vec，避免把空字符串当成一条消息塞进上下文。
    pub fn trigger_texts_or_legacy(&self) -> Vec<String> {
        if !self.trigger_texts.is_empty() {
            return self.trigger_texts.clone();
        }
        if self.incoming_text.is_empty() {
            Vec::new()
        } else {
            vec![self.incoming_text.clone()]
        }
    }

    /// 当前是否处于已认领待发送（`Approving`）状态。
    pub fn is_approving(&self) -> bool {
        self.status == DraftStatus::Approving
    }
}

/// `push_rich` 的富参数输入：把来源消息身份与发言人信息一起持久化，供审批后路由与记忆更新。
///
/// 为什么单独用一个结构体而不是给 `push` 加参数：旧 `push` 有 6 个字符串/Option 参数，
/// 外部多处调用且签名不能变；新参数全部走 `NewDraft`（字段多有名字，调用点不会传错位）。
#[derive(Debug, Clone, Default)]
pub struct NewDraft {
    /// 发送目标（wxid / 群 id）。
    pub target: String,
    /// 来源消息表名。
    pub table: String,
    /// 触发回复的原文（兼容展示字段，多消息批次可拼接）。
    pub incoming_text: String,
    /// 模型生成的回复正文。
    pub reply: String,
    /// 回复来源：exact / contains / llm / fallback。
    pub source: String,
    /// LLM 耗时（毫秒）。
    pub llm_ms: Option<u64>,
    /// 源消息稳定键（`db|table|local_id`），用于计算 `newer_incoming_count`。
    pub msg_key: Option<String>,
    /// 源会话 wxid / 群 id。
    pub source_conversation: Option<String>,
    /// 本机账号 wxid（审批后 `note_approved_reply_sent` 的记忆作用域需要）。
    pub account_id: Option<String>,
    /// 发言人真实 wxid。
    pub speaker_id: Option<String>,
    /// 发言人显示名。
    pub speaker_name: Option<String>,
    /// 本批触发消息原文列表。
    pub trigger_texts: Vec<String>,
    /// 多气泡物理分段（>= 2 段时持久化；单段留空保持 JSON 干净）。
    pub segments: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Persisted {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    drafts: Vec<Draft>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn draft_not_found_msg(id: u64) -> String {
    format!("待审批草稿 #{id} 不存在（可能已被批准或拒绝）")
}

fn normalize_next_id(p: &mut Persisted) {
    // 旧文件或外部手写 JSON 的 next_id 可能偏小，必须越过现存最大 id 防止复用已发过的 id。
    let max_plus_one = p
        .drafts
        .iter()
        .map(|d| d.id)
        .max()
        .map_or(1, |m| m.saturating_add(1));
    p.next_id = p.next_id.max(max_plus_one).max(1);
}

fn truncate_oldest(p: &mut Persisted) {
    if p.drafts.len() > MAX_DRAFTS {
        let drop_n = p.drafts.len() - MAX_DRAFTS;
        p.drafts.drain(0..drop_n);
    }
}

fn truncate_error_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn make_draft(id: u64, input: &NewDraft) -> Draft {
    let now = unix_now();
    Draft {
        id,
        target: input.target.clone(),
        table: input.table.clone(),
        incoming_text: input.incoming_text.clone(),
        reply: input.reply.clone(),
        segments: if input.segments.len() > 1 {
            input.segments.clone()
        } else {
            Vec::new()
        },
        source: input.source.clone(),
        llm_ms: input.llm_ms,
        created_at: now,
        msg_key: input.msg_key.clone(),
        source_conversation: input.source_conversation.clone(),
        account_id: input.account_id.clone(),
        speaker_id: input.speaker_id.clone(),
        speaker_name: input.speaker_name.clone(),
        trigger_texts: input.trigger_texts.clone(),
        status: DraftStatus::Pending,
        last_error: None,
        updated_at: now,
    }
}

/// 判断草稿是否「语境可能已过时」：对方又发了 ≥3 条新消息，或草稿已生成 ≥10 分钟。
///
/// `newer_incoming_count` 由调用方按 `msg_key` 游标统计本批之后的新消息数；
/// `age_secs` 传 `now_unix.saturating_sub(draft.created_at)`（从**生成时间**算起，
/// 不用 `updated_at`，否则认领/失败回滚会把草稿年龄重置、掩盖已等待很久的事实）。
/// 返回值仅供 UI/列表提示，**不阻止**人工审批决定。
pub fn compute_stale(newer_incoming_count: u64, age_secs: u64) -> bool {
    newer_incoming_count >= STALE_NEWER_MSGS || age_secs >= STALE_AGE_SECS
}

/// 待审批队列的文件路径。
///
/// # 为什么测试环境要走独立文件
///
/// 契约测试会 spawn 真实的 engine 子进程，而子进程默认读仓库里的
/// `bot-config.toml`。如果草稿也写到仓库旁边的 `bot-drafts.json`，
/// 跑一次测试就会污染（甚至读走）用户真实的待审批队列。
/// `WXLINK_TEST_PIPE` 是现成的测试隔离开关，用它的哈希给每个测试管道
/// 分一份 `%TEMP%\wxlink-drafts-test-<hash>.json`。
pub fn default_path(config_path: &Path) -> PathBuf {
    let test_pipe = std::env::var("WXLINK_TEST_PIPE").ok();
    draft_path_for(config_path, test_pipe.as_deref())
}

fn draft_path_for(config_path: &Path, test_pipe: Option<&str>) -> PathBuf {
    crate::paths::state_file(config_path, "drafts", test_pipe)
}

fn lock_path_for(path: &Path) -> PathBuf {
    // 直接在完整文件名后追加 `.lock`（bot-drafts.json.lock），不用 with_extension("lock")
    // 把 `.json` 换掉，避免非 .json 后缀的数据文件与别的文件撞同一个锁文件。
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// 打开并独占锁定旁路 `.lock` 文件；返回的 `File` 句柄存活期间锁一直持有，Drop 关闭即释放。
///
/// 为什么锁旁文件而不是锁数据文件本身：写事务用 rename 替换数据文件，旧 inode/文件对象会被
/// 换掉，锁数据文件会让后开句柄锁到新文件而互斥失效；`.lock` 文件名稳定且**故意保留不删除**
/// （删锁文件会让旧进程锁已删句柄、新进程锁新文件，重新产生抢写竞态，与 counters.rs 一致）。
fn open_lock_file(path: &Path) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建草稿目录失败 {}: {e}", parent.display()))?;
        }
    }
    let lock_path = lock_path_for(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("打开草稿锁文件失败 {}: {e}", lock_path.display()))?;
    file.lock()
        .map_err(|e| format!("锁定草稿文件失败 {}: {e}", lock_path.display()))?;
    Ok(file)
}

/// 不加锁读取并解析磁盘 `Persisted`（调用方负责决定是否已持有锁）。
///
/// 文件不存在返回初始空 `Persisted`（`next_id = 1`），且不创建任何文件。
/// 文件存在但读失败或 JSON 损坏时返回 `Err`——绝不把损坏当成空队列，防止写事务把损坏文件
/// 用空数组覆盖掉、毁掉还能人工抢救的数据。
fn load_persisted_unlocked(path: &Path) -> Result<Persisted, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Persisted>(&bytes)
            .map_err(|e| format!("草稿文件损坏，拒绝按空队列覆盖 {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Persisted {
            next_id: 1,
            drafts: Vec::new(),
        }),
        Err(e) => Err(format!("读取草稿文件失败 {}: {e}", path.display())),
    }
}

/// 不加锁原子写入 `Persisted`（调用方必须已持有 `.lock` 锁，只读临时测试除外）。
///
/// 临时文件放在目标同目录（保证 rename 同卷原子替换），文件名带 pid + 进程内原子序号，
/// 多进程/多线程并发写也绝不会抢同一个临时文件。写盘 flush + sync 并关闭句柄后才 rename，
/// 任一步失败都清理临时文件并返回 `Err`，绝不把半截内容换上正式文件。
fn write_persisted_unlocked(path: &Path, p: &Persisted) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建草稿目录失败 {}: {e}", parent.display()))?;
        }
    }
    let body = serde_json::to_string_pretty(p).map_err(|e| format!("序列化草稿失败: {e}"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| OsString::from("bot-drafts.json"));
    tmp_name.push(format!(".tmp-{}-{seq}", std::process::id()));
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(body.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        // Windows 下先关闭写句柄再 rename 最稳，避免句柄占用导致替换失败。
        drop(file);
        fs::rename(&tmp_path, path)
    })();

    if let Err(e) = result {
        match fs::remove_file(&tmp_path) {
            Ok(()) => {}
            Err(cleanup_err) if cleanup_err.kind() == std::io::ErrorKind::NotFound => {}
            Err(cleanup_err) => {
                tracing::warn!(path = %tmp_path.display(), "清理草稿临时文件失败: {cleanup_err}");
            }
        }
        return Err(format!("写入或替换草稿文件失败 {}: {e}", path.display()));
    }
    Ok(())
}

/// 锁内「读最新 → 归一化 next_id → 执行 f → 按需截断并原子写盘」事务。
///
/// 闭包返回 `Ok((值, dirty))`：`dirty == true` 才写盘，`dirty == false`（明确无数据变更，
/// 如按不存在 id 删除）跳过 pretty 序列化 + fsync + rename，避免无效事务反复重写整份队列文件。
/// 闭包返回 `Err` 时不写盘直接返回 `Err`；写盘失败同样返回 `Err`。
/// 成功时把内存中的 `Persisted` **按值移出**给调用方同步内存视图，不再深拷贝整份草稿队列。
/// `_lock_file` 绑定在函数作用域直到返回才 drop，保证整个读改写期间锁一直持有。
fn with_locked_persisted<T>(
    path: &Path,
    f: impl FnOnce(&mut Persisted) -> Result<(T, bool), String>,
) -> Result<(T, Persisted), String> {
    let _lock_file = open_lock_file(path)?;
    let mut p = load_persisted_unlocked(path)?;
    normalize_next_id(&mut p);
    let (out, dirty) = f(&mut p)?;
    normalize_next_id(&mut p);
    truncate_oldest(&mut p);
    if dirty {
        write_persisted_unlocked(path, &p)?;
    }
    Ok((out, p))
}

/// 持久化的待审批草稿队列。
///
/// # 内存视图与磁盘一致性
///
/// `list` / `get` / `len` / `is_empty` 读的是本实例内存视图。每次成功的事务写
/// （`push_rich` / `remove_checked` / `claim_for_approve` 等）都会在写盘成功后把内存
/// 同步为刚落盘的完整磁盘状态（包含其它进程并发写入的草稿）。跨进程只读想立即看到
/// 最新队列请用 `list_fresh`，或用 `sync_from_disk` 刷新本实例内存。
#[derive(Debug)]
pub struct DraftStore {
    path: PathBuf,
    next_id: u64,
    drafts: Vec<Draft>,
}

impl DraftStore {
    /// 从磁盘加载（文件不存在或损坏时安全回退为空内存队列，且不改动磁盘文件）。
    ///
    /// 损坏的队列文件不应该让 bot 起不来 —— 自动回复的主流程比历史草稿重要。
    /// 注意：这只是启动时的内存容错；后续走事务的写方法遇到磁盘文件损坏仍会返回
    /// `Err` 拒绝覆盖磁盘，绝不会拿这份空内存把磁盘上的损坏原文件抹掉。
    pub fn new(path: PathBuf) -> Self {
        let mut p = match load_persisted_unlocked(&path) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(path = %path.display(), "加载待审批草稿失败，按空内存队列启动（不动磁盘）: {e}");
                Persisted {
                    next_id: 1,
                    drafts: Vec::new(),
                }
            }
        };
        normalize_next_id(&mut p);
        truncate_oldest(&mut p);
        Self {
            path,
            next_id: p.next_id,
            drafts: p.drafts,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }

    /// 按入队顺序列出内存视图里的草稿（跨进程即时最新视图请用 `list_fresh`）。
    pub fn list(&self) -> Vec<Draft> {
        self.drafts.clone()
    }

    pub fn get(&self, id: u64) -> Option<&Draft> {
        self.drafts.iter().find(|d| d.id == id)
    }

    /// 只读磁盘最新队列并同步到本实例内存；磁盘损坏返回 `Err` 且**不清空内存**。
    ///
    /// 不加锁直接 `fs::read`：写方只在 `.lock` 锁内写临时文件后原子 rename，读者拿到的
    /// 必然是某个完整版本；文件不存在时视为空队列且不创建任何文件（含 `.lock`）。
    pub fn sync_from_disk(&mut self) -> Result<(), String> {
        let mut p = load_persisted_unlocked(&self.path)?;
        normalize_next_id(&mut p);
        truncate_oldest(&mut p);
        self.apply_persisted(p);
        Ok(())
    }

    /// 不加锁只读返回磁盘上的最新草稿列表，不修改 `self`，也不创建任何文件。
    ///
    /// 磁盘文件损坏时返回 `Err`，绝不把损坏当成空列表误导调用方。
    pub fn list_fresh(&self) -> Result<Vec<Draft>, String> {
        let mut p = load_persisted_unlocked(&self.path)?;
        normalize_next_id(&mut p);
        truncate_oldest(&mut p);
        Ok(p.drafts)
    }

    /// 新增一条草稿（旧签名兼容入口），优先走跨进程事务落盘。
    ///
    /// 与 `push_rich` 的承诺不同：旧签名没有 `Result`，为保持老调用方「落盘失败时本次
    /// 运行内存里仍能看到刚生成的草稿」的语义，当事务失败（如磁盘文件损坏/目录不可写）时，
    /// 会把草稿以单调内存 id 追加进**本进程内存**并 `warn!`（不覆盖损坏磁盘），返回该草稿。
    /// 需要强一致「要么磁盘和内存都有、要么都没有」的调用方请用 `push_rich`。
    pub fn push(
        &mut self,
        target: &str,
        table: &str,
        incoming_text: &str,
        reply: &str,
        source: &str,
        llm_ms: Option<u64>,
    ) -> Draft {
        let input = NewDraft {
            target: target.to_string(),
            table: table.to_string(),
            incoming_text: incoming_text.to_string(),
            reply: reply.to_string(),
            source: source.to_string(),
            llm_ms,
            ..NewDraft::default()
        };
        match self.push_rich(input.clone()) {
            Ok(d) => d,
            Err(e) => {
                // 纯内存兜底只影响本实例视图，不写盘，因此绝不会破坏磁盘上损坏但未覆盖的原文件。
                let id = self.next_id.max(1);
                self.next_id = id.saturating_add(1);
                let draft = make_draft(id, &input);
                self.drafts.push(draft.clone());
                if self.drafts.len() > MAX_DRAFTS {
                    let drop_n = self.drafts.len() - MAX_DRAFTS;
                    self.drafts.drain(0..drop_n);
                }
                tracing::warn!(
                    path = %self.path.display(),
                    id = draft.id,
                    "待审批草稿事务落盘失败，仅暂存于本进程内存（重启后不保留、未写盘）: {e}"
                );
                draft
            }
        }
    }

    /// 富参数新增草稿的强原子事务：**写盘成功后才更新 `self` 并返回 `Ok(draft)`**。
    ///
    /// 成功（`Ok`）= 草稿同时存在于磁盘最新队列与本实例内存；失败（`Err`）= 磁盘未变、
    /// 本实例 `self` 也完全不变（内存里也不会多出这条草稿），绝不给调用方「已持久化」的错觉。
    pub fn push_rich(&mut self, input: NewDraft) -> Result<Draft, String> {
        self.transact(|p| {
            let id = p.next_id.max(1);
            let draft = make_draft(id, &input);
            p.next_id = id.saturating_add(1);
            p.drafts.push(draft.clone());
            Ok((draft, true))
        })
    }

    /// 删除指定草稿（旧签名兼容入口），委托 `remove_checked`。
    ///
    /// 磁盘读写失败时记 `warn!` 并返回 `None`，**内存里也不删**——绝不出现「内存以为删了、
    /// 磁盘没删成、重启后已发过的草稿复活再发一次」的幽灵草稿。
    pub fn remove(&mut self, id: u64) -> Option<Draft> {
        match self.remove_checked(id) {
            Ok(opt) => opt,
            Err(e) => {
                tracing::warn!(path = %self.path.display(), id, "删除待审批草稿失败，内存保持原样: {e}");
                None
            }
        }
    }

    /// 强一致删除：锁内读最新磁盘，先写盘成功后才更新 `self` 内存。
    ///
    /// 返回 `Ok(Some(removed))` 表示已从磁盘与内存同时移除；`Ok(None)` 表示磁盘上本就不存在
    /// （同时把 `self` 同步为磁盘最新状态）；`Err` 表示读盘/解析/写盘失败，**`self` 内存原样保留**。
    pub fn remove_checked(&mut self, id: u64) -> Result<Option<Draft>, String> {
        self.transact(|p| {
            if let Some(pos) = p.drafts.iter().position(|d| d.id == id) {
                Ok((Some(p.drafts.remove(pos)), true))
            } else {
                Ok((None, false))
            }
        })
    }

    /// 显式把内存草稿列表写回磁盘（保留兼容接口）。
    ///
    /// 新代码请用事务方法而不是 `save`：它仍会用 `self.drafts` 覆盖草稿列表（多实例旧内存
    /// 调用可能盖掉别人刚加的草稿），仅在锁内保证 `next_id` 取磁盘与内存最大值不倒退，
    /// 且磁盘文件已损坏时拒绝覆盖。所有内部写路径均已改走事务，不再调用 `save`。
    pub fn save(&self) -> Result<(), String> {
        // 显式 save 保持原有「按调用方要求写回」语义，恒视为有变更写盘。
        with_locked_persisted(&self.path, |p| {
            p.drafts = self.drafts.clone();
            p.next_id = p.next_id.max(self.next_id);
            Ok(((), true))
        })?;
        Ok(())
    }

    /// 审批第一步：在锁内把草稿状态改为 `Approving` 并**先落盘**，成功后才允许外部发送。
    ///
    /// - 找不到返回 `Err`（提示可能已被批准或拒绝）；
    /// - 已是 `Approving` 返回 `Err`（含「正在审批发送中」，并附带 `last_error` 提示），防双批准；
    /// - 写盘失败返回 `Err` 且 `self` 不变（草稿仍是 `Pending`）——**此时调用方绝不能发送**；
    /// - 认领成功时**故意不清空 `last_error`**：若是孤儿恢复或上次失败的草稿，警告跟随草稿
    ///   继续展示给审批人，直到成功出队或下一次失败覆盖。
    pub fn claim_for_approve(&mut self, id: u64) -> Result<Draft, String> {
        self.transact(|p| {
            let pos = p
                .drafts
                .iter()
                .position(|d| d.id == id)
                .ok_or_else(|| draft_not_found_msg(id))?;
            if p.drafts[pos].status == DraftStatus::Approving {
                let extra = match &p.drafts[pos].last_error {
                    Some(err) if !err.is_empty() => format!("；上次提示：{err}"),
                    _ => String::new(),
                };
                return Err(format!(
                    "草稿 #{id} {ERR_APPROVING_IN_PROGRESS}，请勿重复批准{extra}"
                ));
            }
            p.drafts[pos].status = DraftStatus::Approving;
            p.drafts[pos].updated_at = unix_now();
            Ok((p.drafts[pos].clone(), true))
        })
    }

    /// 审批发送**成功后**调用：把草稿从队列出队（语义同 `remove_checked`）。
    ///
    /// 安全性质：若最后这步出队写盘失败返回 `Err`，草稿在磁盘上仍保持 `Approving` 而不是
    /// `Pending`，其它进程/重启后的实例不会把它当成可盲批的待审草稿自动重发！
    /// 调用方遇到这里的 `Err` 应向用户提示「消息已发出但队列清理失败，请核对后手动处理」，
    /// 而不是立即重发。
    pub fn complete_approve_remove(&mut self, id: u64) -> Result<Option<Draft>, String> {
        self.remove_checked(id)
    }

    /// 审批发送**明确失败**（确定未发出或发送接口返回失败）时调用：退回 `Pending` 并记录原因。
    ///
    /// - `reason` 写入 `last_error`（按字符截断到 300 字防超长错误撑大文件），更新 `updated_at`；
    /// - 幂等：若草稿当前已是 `Pending`（例如重复失败回调/并发失败通知），也更新 `last_error`
    ///   并返回 `Ok`，让失败清理路径可安全重试；
    /// - 草稿不存在返回中文 `Err`（说明可能已被移除，不伪造回滚成功）；
    /// - 写盘失败返回 `Err` 且内存保持原状（磁盘上它仍是 `Approving`，不会被人误当新草稿盲批）。
    pub fn rollback_approve(&mut self, id: u64, reason: &str) -> Result<Draft, String> {
        let truncated = truncate_error_chars(reason, MAX_ERROR_CHARS);
        self.transact(|p| {
            let pos = p
                .drafts
                .iter()
                .position(|d| d.id == id)
                .ok_or_else(|| format!("{}，无法回滚审批状态", draft_not_found_msg(id)))?;
            p.drafts[pos].status = DraftStatus::Pending;
            p.drafts[pos].last_error = Some(truncated);
            p.drafts[pos].updated_at = unix_now();
            Ok((p.drafts[pos].clone(), true))
        })
    }

    /// 宿主启动时显式调用一次：把上次进程在发送途中退出留下的 `Approving` 孤儿草稿恢复为 `Pending`。
    ///
    /// 为什么 `DraftStore::new` 不自动调用：每个临时只读实例都可能调 `new`，若 `new` 自动把
    /// 别的宿主正在发送中的 `Approving` 改回 `Pending`，就会破坏防双发！必须由**获得队列独占
    /// 使用权（bot 租约）的宿主**在启动时显式调用一次，且不要在每次轮询时反复调用。
    ///
    /// 恢复的草稿写入固定警告 `ORPHAN_CLAIM_WARNING`（含「结果未知」「核对微信聊天记录」），
    /// 返回恢复的条数；**0 条时不重写数据文件**（也不更新无关草稿），连续调用幂等（第二次返回 0）。
    /// 磁盘损坏时返回 `Err` 且不覆盖损坏文件。
    pub fn recover_orphaned_claims(&mut self) -> Result<usize, String> {
        let _lock_file = open_lock_file(&self.path)?;
        let mut p = load_persisted_unlocked(&self.path)?;
        normalize_next_id(&mut p);

        let now = unix_now();
        let mut recovered = 0usize;
        for d in &mut p.drafts {
            if d.status == DraftStatus::Approving {
                d.status = DraftStatus::Pending;
                d.last_error = Some(ORPHAN_CLAIM_WARNING.to_string());
                d.updated_at = now;
                recovered += 1;
            }
        }

        if recovered > 0 {
            truncate_oldest(&mut p);
            write_persisted_unlocked(&self.path, &p)?;
        }

        // 无论恢复 0 条还是 N 条，内存视图都对齐到刚读到的磁盘状态；只有写盘成功（或未写盘）后才走到这里。
        truncate_oldest(&mut p);
        self.apply_persisted(p);
        Ok(recovered)
    }

    /// 拒绝草稿（不发送直接移除），带 `Approving` 保护。
    ///
    /// - 状态为 `Approving`（正在发送中）：原子地在同一把锁内拒绝，返回 `Err`（含「正在审批发送中」），
    ///   防止与正在进行的发送请求打架（避免发送完成后以为没删、或重复发送）；
    /// - `Pending`：等价于 `remove_checked` 移除并先落盘，`Ok(None)` 表示本就不存在；
    /// - 任何磁盘读写失败返回 `Err` 且内存保持不变。
    pub fn reject_checked(&mut self, id: u64) -> Result<Option<Draft>, String> {
        self.transact(|p| {
            let Some(pos) = p.drafts.iter().position(|d| d.id == id) else {
                return Ok((None, false));
            };
            if p.drafts[pos].status == DraftStatus::Approving {
                return Err(ERR_REJECT_WHILE_APPROVING.to_string());
            }
            Ok((Some(p.drafts.remove(pos)), true))
        })
    }

    /// 在文件锁内执行一次事务，闭包返回 `(结果, 是否有数据变更)`。
    ///
    /// 只有真正写盘成功（或无变更跳过写盘）后，才把锁内读到的最新 `Persisted` **按值移动**
    /// 到 `self`（先落盘/读盘完成再改内存，避免写盘失败出现内存已删/已改的错觉，同时省掉
    /// 每次事务把整份草稿队列深拷贝一遍的开销）。
    /// 无变更分支（`dirty == false`）也会同步内存视图到磁盘最新状态：其它进程若并发改过磁盘，
    /// `remove_checked` 找不到 id 返回 `Ok(None)` 时本实例内存仍能跟上磁盘。
    /// 闭包返回 `Err` 或写盘返回 `Err` 时 `?` 提前返回，`self` 完全不变。
    fn transact<T>(
        &mut self,
        f: impl FnOnce(&mut Persisted) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let (out, committed) = with_locked_persisted(&self.path, f)?;
        self.apply_persisted(committed);
        Ok(out)
    }

    fn apply_persisted(&mut self, p: Persisted) {
        self.next_id = p.next_id.max(1);
        self.drafts = p.drafts;
    }
}

#[cfg(test)]
mod segments_persist_tests {
    use super::*;

    #[test]
    fn segments_roundtrip_on_disk_and_skip_serializing_when_empty() {
        let path = std::env::temp_dir().join(format!(
            "wxlink-draft-seg-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut store = DraftStore::new(path.clone());
        let d = store
            .push_rich(NewDraft {
                target: "wxid_a".into(),
                reply: "第一句\n第二句".into(),
                segments: vec!["第一句".into(), "第二句".into()],
                source: "llm".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(d.segments, vec!["第一句".to_string(), "第二句".to_string()]);

        // 单段不写 segments 键
        let d_single = store
            .push_rich(NewDraft {
                target: "wxid_a".into(),
                reply: "普通单行".into(),
                source: "exact".into(),
                ..Default::default()
            })
            .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"segments\""),
            "多段草稿应持久化 segments: {raw}"
        );

        let reopened = DraftStore::new(path.clone());
        let list = reopened.list();
        let found = list
            .iter()
            .find(|x| x.id == d.id)
            .expect("重开文件后多段草稿仍在");
        assert_eq!(
            found.segments,
            vec!["第一句".to_string(), "第二句".to_string()]
        );
        let single_json =
            serde_json::to_string(list.iter().find(|x| x.id == d_single.id).unwrap()).unwrap();
        assert!(
            !single_json.contains("\"segments\""),
            "单段草稿序列化不得带空 segments 字段: {single_json}"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.lock"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wxlink-draft-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("bot-drafts.json")
    }

    #[test]
    fn push_persists_and_reloads() {
        let path = temp_path("reload");
        let mut store = DraftStore::new(path.clone());
        let d = store.push("wxid_x", "Msg_a", "hi", "hello", "llm", Some(12));
        assert_eq!(d.id, 1);
        assert_eq!(store.len(), 1);

        let again = DraftStore::new(path.clone());
        assert_eq!(again.len(), 1);
        assert_eq!(again.get(1).unwrap().reply, "hello");
        assert_eq!(again.get(1).unwrap().source, "llm");

        let mut again = again;
        let d2 = again.push("wxid_y", "Msg_b", "yo", "hey", "fallback", None);
        assert_eq!(d2.id, 2, "重启后 id 必须继续递增，不能复用 1");

        let removed = again.remove(1).expect("草稿 1 应存在");
        assert_eq!(removed.reply, "hello");
        let reloaded = DraftStore::new(path.clone());
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded.list()[0].id, 2);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn cap_drops_oldest() {
        let path = temp_path("cap");
        let mut store = DraftStore::new(path.clone());
        for i in 0..(MAX_DRAFTS + 5) {
            store.push("wxid_x", "Msg_a", "in", &format!("reply-{i}"), "llm", None);
        }
        assert_eq!(store.len(), MAX_DRAFTS);
        let list = store.list();
        assert_eq!(list.first().unwrap().id, 6);
        assert_eq!(list.last().unwrap().id, (MAX_DRAFTS + 5) as u64);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_file_falls_back_to_empty() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "{ not json").unwrap();
        let store = DraftStore::new(path.clone());
        assert!(store.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn missing_file_is_empty_without_creating() {
        let path = temp_path("missing").with_file_name("nope.json");
        let store = DraftStore::new(path.clone());
        assert!(store.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn default_path_lives_next_to_config_or_in_temp_for_tests() {
        let cfg = Path::new("C:/some/dir/bot-config.toml");
        assert_eq!(
            draft_path_for(cfg, None),
            PathBuf::from("C:/some/dir").join("bot-drafts.json")
        );
        let test_path = draft_path_for(cfg, Some("wxlink-contract-test-1"));
        assert!(
            test_path.starts_with(std::env::temp_dir()),
            "测试管道下必须隔离到临时目录: {}",
            test_path.display()
        );
        assert!(test_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("wxlink-drafts-test-"));
    }

    #[test]
    fn legacy_draft_json_deserializes_with_defaults() {
        let path = temp_path("legacy_json");
        // 手写旧版 JSON（不含任何新增字段），验证向后兼容。
        let legacy = r#"{"next_id":5,"drafts":[{"id":2,"target":"wxid_old","table":"Msg_old","incoming_text":"老消息原文","reply":"老回复","source":"llm","llm_ms":42,"created_at":1700000000}]}"#;
        std::fs::write(&path, legacy).unwrap();

        let mut s = DraftStore::new(path.clone());
        {
            let d = s.get(2).expect("旧草稿应存在");
            assert_eq!(d.status, DraftStatus::Pending);
            assert!(!d.is_approving());
            assert_eq!(d.msg_key, None);
            assert_eq!(d.source_conversation, None);
            assert_eq!(d.speaker_id, None);
            assert_eq!(d.speaker_name, None);
            assert!(d.trigger_texts.is_empty());
            assert_eq!(d.last_error, None);
            assert_eq!(d.updated_at, 0);
            assert_eq!(d.trigger_texts_or_legacy(), vec!["老消息原文".to_string()]);
        }

        s.sync_from_disk().unwrap();
        assert_eq!(s.get(2).unwrap().status, DraftStatus::Pending);
        assert_eq!(
            s.get(2).unwrap().trigger_texts_or_legacy(),
            vec!["老消息原文".to_string()]
        );

        // 旧 JSON 的 next_id=5 应继续生效，且富字段入队与回退 helper 自洽。
        let input = NewDraft {
            target: "wxid_new".into(),
            table: "Msg_new".into(),
            incoming_text: "第一句".into(),
            reply: "新回复".into(),
            source: "llm".into(),
            llm_ms: Some(88),
            msg_key: Some("db|Msg_new|77".into()),
            source_conversation: Some("room@chatroom".into()),
            account_id: Some("wxid_self_account".into()),
            speaker_id: Some("wxid_speaker".into()),
            speaker_name: Some("小满".into()),
            trigger_texts: vec!["第一句".into(), "第二句".into()],
            segments: Vec::new(),
        };
        let d_new = s.push_rich(input).unwrap();
        assert_eq!(d_new.id, 5);
        assert_eq!(d_new.status, DraftStatus::Pending);
        assert_eq!(d_new.created_at, d_new.updated_at);
        assert_eq!(d_new.msg_key.as_deref(), Some("db|Msg_new|77"));
        assert_eq!(d_new.speaker_id.as_deref(), Some("wxid_speaker"));
        assert_eq!(
            d_new.trigger_texts_or_legacy(),
            vec!["第一句".to_string(), "第二句".to_string()]
        );
        assert_eq!(DraftStatus::Approving.as_str(), "approving");
        assert_eq!(DraftStatus::Pending.as_str(), "pending");

        // 只读 list_fresh 能看到最新落盘结果。
        let fresh = s.list_fresh().unwrap();
        assert_eq!(fresh.len(), 2);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn claim_persists_before_send_and_blocks_double_approve() {
        let path = temp_path("claim_blocks_double");
        {
            let mut s1 = DraftStore::new(path.clone());
            let mut s2 = DraftStore::new(path.clone());
            let d = s1.push("wxid_x", "Msg_a", "hi", "hello", "llm", Some(5));
            assert!(
                s2.is_empty(),
                "s2 仍是旧内存快照，但 claim 必须读磁盘最新状态"
            );

            let claimed = s1.claim_for_approve(d.id).unwrap();
            assert_eq!(claimed.status, DraftStatus::Approving);
            assert!(claimed.is_approving());

            // 直接读磁盘文件确认认领状态已先落盘，而不是只在内存里改。
            let raw = std::fs::read_to_string(&path).unwrap();
            let disk: Persisted = serde_json::from_str(&raw).unwrap();
            assert_eq!(disk.drafts.len(), 1);
            assert_eq!(disk.drafts[0].status, DraftStatus::Approving);

            // s2 没同步内存也绝不能重复认领成功。
            let err = s2.claim_for_approve(d.id).unwrap_err();
            assert!(
                err.contains("正在审批发送中"),
                "并发认领报错必须说明正在审批发送中: {err}"
            );
            // 对 Approving 重复 rollback 幂等（s1 再 rollback 一次也 Ok），先测正常失败释放：
            let rb = s1.rollback_approve(d.id, "发送超时").unwrap();
            assert_eq!(rb.status, DraftStatus::Pending);
            assert!(rb.last_error.as_deref().unwrap().contains("发送超时"));
            let on_disk = DraftStore::new(path.clone()).get(d.id).cloned().unwrap();
            assert_eq!(on_disk, rb, "回滚后磁盘必须与返回值一致");

            // 失败释放后另一实例现在可以重新认领成功。
            let reclaimed = s2.claim_for_approve(d.id).unwrap();
            assert_eq!(reclaimed.status, DraftStatus::Approving);
            assert!(
                reclaimed
                    .last_error
                    .as_deref()
                    .unwrap()
                    .contains("发送超时"),
                "认领时保留上次失败原因供展示"
            );

            // 不存在的 id 认领与超长 reason 截断。
            let missing_err = s1.claim_for_approve(999_999).unwrap_err();
            assert!(missing_err.contains("不存在"));
            let long_reason = "错".repeat(500);
            let rb2 = s2.rollback_approve(d.id, &long_reason).unwrap();
            assert_eq!(rb2.last_error.as_deref().unwrap().chars().count(), 300);
            assert_eq!(
                s2.rollback_approve(d.id, "再次失败").unwrap().status,
                DraftStatus::Pending
            );
            assert!(s2.rollback_approve(999_999, "不存在").is_err());
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn orphan_claim_recovery_marks_warning_and_is_idempotent() {
        let path = temp_path("orphan_recover");
        let id = {
            let mut s = DraftStore::new(path.clone());
            let d = s.push("wxid_x", "Msg_a", "在吗", "在的", "llm", None);
            s.claim_for_approve(d.id).unwrap();
            d.id
            // drop(s)：模拟进程在「已落盘 Approving、还没发送完」时退出。
        };

        {
            let mut restarted = DraftStore::new(path.clone());
            assert!(
                restarted.get(id).unwrap().is_approving(),
                "重启后未恢复前磁盘上仍是 Approving"
            );
            let n = restarted.recover_orphaned_claims().unwrap();
            assert_eq!(n, 1);
            let d = restarted.get(id).unwrap();
            assert_eq!(d.status, DraftStatus::Pending);
            let err_text = d.last_error.as_deref().unwrap();
            assert!(err_text.contains("结果未知"), "{err_text}");
            assert!(err_text.contains("核对微信聊天记录"), "{err_text}");
            assert_eq!(DraftStore::new(path.clone()).get(id), Some(d));

            let bytes_after_first = std::fs::read(&path).unwrap();
            assert_eq!(restarted.recover_orphaned_claims().unwrap(), 0);
            assert_eq!(
                std::fs::read(&path).unwrap(),
                bytes_after_first,
                "0 条孤儿时不应重写数据文件"
            );

            // 恢复后人工核对完仍允许认领，且认领返回的 Draft 保留孤儿警告供确认。
            let claimed = restarted.claim_for_approve(id).unwrap();
            assert_eq!(claimed.status, DraftStatus::Approving);
            assert!(claimed.last_error.as_deref().unwrap().contains("结果未知"));
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn remove_checked_disk_failure_keeps_memory_and_disk_consistent() {
        let path = temp_path("remove_fail");
        {
            // 场景一（独立子目录）：磁盘 JSON 损坏时，所有事务拒绝覆盖且内存不变。
            let sub_dir = path.parent().unwrap().join("corrupt-sub");
            let sub_path = sub_dir.join("bot-drafts.json");
            let mut cs = DraftStore::new(sub_path.clone());
            let cd = cs.push("wxid_c", "Msg_c", "hi", "hello", "llm", None);
            let corrupt_bytes = b"{ broken json !!!".to_vec();
            std::fs::write(&sub_path, &corrupt_bytes).unwrap();

            assert!(cs.remove_checked(cd.id).is_err());
            assert!(cs.get(cd.id).is_some(), "磁盘失败时内存草稿绝不能被误删");
            assert!(cs.claim_for_approve(cd.id).is_err());
            assert_eq!(cs.get(cd.id).unwrap().status, DraftStatus::Pending);
            assert!(cs.rollback_approve(cd.id, "失败").is_err());
            assert!(cs.reject_checked(cd.id).is_err());
            let before_rich_err = cs.len();
            let rich_err = cs.push_rich(NewDraft {
                target: "wxid_new".into(),
                reply: "new".into(),
                ..NewDraft::default()
            });
            assert!(rich_err.is_err());
            assert_eq!(cs.len(), before_rich_err, "push_rich 失败绝不往内存塞草稿");
            assert!(cs.sync_from_disk().is_err());
            assert_eq!(cs.len(), before_rich_err, "损坏读盘不得清空内存");
            assert_eq!(
                std::fs::read(&sub_path).unwrap(),
                corrupt_bytes,
                "任何失败事务都绝不能覆盖损坏的磁盘原文件"
            );

            // 旧 push 无 Result：内存仍暂存供本次运行查看，但磁盘原字节不变。
            let d_mem = cs.push("wxid_c", "Msg_c", "hi2", "mem-only", "llm", None);
            assert!(cs.get(d_mem.id).is_some());
            assert_eq!(cs.len(), before_rich_err + 1);
            assert_eq!(std::fs::read(&sub_path).unwrap(), corrupt_bytes);
            assert_eq!(cs.remove(d_mem.id), None, "remove 失败绝不假装删成功");
            assert!(cs.get(d_mem.id).is_some());

            // 场景二：把正式文件移走并在同名位置放同名空目录，使读/写/rename 稳定失败。
            let dir_path = path
                .parent()
                .unwrap()
                .join("dir-block")
                .join("bot-drafts.json");
            let mut bs = DraftStore::new(dir_path.clone());
            let bd = bs.push("wxid_y", "Msg_a", "hello?", "hi!", "llm", None);
            let bak_path = dir_path.with_file_name("bot-drafts.json.bak");
            std::fs::rename(&dir_path, &bak_path).unwrap();
            std::fs::create_dir(&dir_path).unwrap();

            assert!(bs.remove_checked(bd.id).is_err());
            assert!(
                bs.get(bd.id).is_some(),
                "目标变目录时 remove_checked 不得删内存"
            );
            assert!(bs.claim_for_approve(bd.id).is_err());

            // 直接验证「写临时文件成功、最后 rename 覆盖目录失败」分支：清理临时文件不留残骸。
            let p = Persisted {
                next_id: 99,
                drafts: vec![bd.clone()],
            };
            assert!(write_persisted_unlocked(&dir_path, &p).is_err());
            for entry in std::fs::read_dir(dir_path.parent().unwrap()).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.contains(".tmp-"),
                    "rename 失败后不得残留临时文件: {name}"
                );
            }

            // 还原同名文件后，一切恢复正常且内存与磁盘一致。
            std::fs::remove_dir(&dir_path).unwrap();
            std::fs::rename(&bak_path, &dir_path).unwrap();
            bs.sync_from_disk().unwrap();
            assert!(bs.get(bd.id).is_some());
            assert_eq!(bs.remove_checked(bd.id).unwrap().map(|r| r.id), Some(bd.id));
            assert!(bs.get(bd.id).is_none());
            assert!(DraftStore::new(dir_path.clone()).get(bd.id).is_none());
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn concurrent_instances_never_lose_drafts_or_reuse_ids() {
        // 阶段 A：两个持旧内存快照的实例交替各 push 5 条，互不吞草稿、id 从 1..=10 递增。
        let path = temp_path("multi_instance");
        {
            let mut s1 = DraftStore::new(path.clone());
            let mut s2 = DraftStore::new(path.clone());
            for i in 0..5 {
                let d1 = s1.push("wxid_a", "Msg_a", "in1", &format!("r1-{i}"), "llm", None);
                assert!(s1.get(d1.id).is_some());
                let d2 = s2.push("wxid_b", "Msg_b", "in2", &format!("r2-{i}"), "llm", None);
                assert!(
                    s2.get(d1.id).is_some(),
                    "s2 写事务后内存必须同步包含 s1 刚写入的草稿"
                );
                assert_ne!(d1.id, d2.id, "两实例交替写不得分配重复 id");
            }
            assert_eq!(s2.list().len(), 10, "最后写事务同步了 s2 内存到 10 条");
            s1.sync_from_disk().unwrap();
            assert_eq!(s1.list(), s2.list());
        }

        let two_reloaded = DraftStore::new(path.clone());
        assert_eq!(two_reloaded.len(), 10);
        let mut two_ids: Vec<u64> = two_reloaded.list().iter().map(|d| d.id).collect();
        two_ids.sort_unstable();
        assert_eq!(two_ids, (1u64..=10).collect::<Vec<u64>>());

        // 阶段 B：4 个线程各持独立 DraftStore 对同一新文件并发各 push 10 条。
        let threads_path = temp_path("multi_threads");
        {
            let mut handles = Vec::new();
            for t in 0..4u32 {
                let p = threads_path.clone();
                handles.push(std::thread::spawn(move || {
                    let mut store = DraftStore::new(p);
                    for i in 0..10 {
                        let d = store
                            .push_rich(NewDraft {
                                target: format!("wxid_t{t}"),
                                table: "Msg_t".into(),
                                incoming_text: format!("t{t}-m{i}"),
                                reply: format!("t{t}-r{i}"),
                                source: "llm".into(),
                                ..NewDraft::default()
                            })
                            .expect("多线程并发 push_rich 必须全部成功");
                        assert_eq!(d.target, format!("wxid_t{t}"));
                    }
                }));
            }
            for h in handles {
                h.join().expect("并发写线程不应 panic");
            }
        }

        let thread_reloaded = DraftStore::new(threads_path.clone());
        assert_eq!(thread_reloaded.len(), 40, "4 线程 × 10 条必须全部落盘不丢");
        let mut ids: Vec<u64> = thread_reloaded.list().iter().map(|d| d.id).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            (1u64..=40).collect::<Vec<u64>>(),
            "40 个 id 必须两两不同且为 1..=40 连续递增"
        );

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(threads_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn concurrent_claim_across_instances_only_one_succeeds() {
        use std::sync::{Arc, Barrier};

        let path = temp_path("concurrent_claim_one");
        let id = {
            let mut s = DraftStore::new(path.clone());
            let d = s.push("wxid_x", "Msg_a", "在吗", "在的", "llm", None);
            d.id
        };

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = path.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut store = DraftStore::new(p);
                b.wait();
                store.claim_for_approve(id)
            }));
        }
        let results: Vec<Result<Draft, String>> = handles
            .into_iter()
            .map(|h| h.join().expect("认领线程不应 panic"))
            .collect();

        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let err_count = results.iter().filter(|r| r.is_err()).count();
        assert_eq!(
            ok_count, 1,
            "同一草稿并发认领必须恰好 1 个成功，结果: {results:?}"
        );
        assert_eq!(err_count, 3);
        for r in results.iter().filter(|r| r.is_err()) {
            assert!(r.as_ref().unwrap_err().contains("正在审批发送中"));
        }

        let on_disk = DraftStore::new(path.clone());
        assert_eq!(on_disk.len(), 1);
        assert!(on_disk.get(id).unwrap().is_approving());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn reject_rejects_approving_but_removes_pending_and_complete_removes() {
        let path = temp_path("reject_state_machine");
        {
            let mut s = DraftStore::new(path.clone());
            let d1 = s.push("wxid_a", "Msg_a", "m1", "r1", "llm", None);
            let d2 = s.push("wxid_b", "Msg_b", "m2", "r2", "llm", None);
            s.claim_for_approve(d1.id).unwrap();

            let reject_err = s.reject_checked(d1.id).unwrap_err();
            assert!(reject_err.contains("正在审批发送中"), "{reject_err}");
            assert!(
                s.get(d1.id).is_some(),
                "Approving 被拒绝操作后草稿必须仍在内存"
            );
            assert!(DraftStore::new(path.clone()).get(d1.id).is_some());

            let rejected = s.reject_checked(d2.id).unwrap();
            assert_eq!(rejected.map(|r| r.id), Some(d2.id));
            assert!(s.get(d2.id).is_none());
            assert!(DraftStore::new(path.clone()).get(d2.id).is_none());

            let completed = s.complete_approve_remove(d1.id).unwrap();
            assert_eq!(completed.map(|r| r.id), Some(d1.id));
            assert!(s.get(d1.id).is_none());
            let disk = DraftStore::new(path.clone());
            assert!(!disk.list().iter().any(|d| d.id == d1.id));

            assert_eq!(s.complete_approve_remove(999_999).unwrap(), None);
            assert_eq!(s.reject_checked(999_999).unwrap(), None);
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn stale_helper_boundaries() {
        assert!(!compute_stale(STALE_NEWER_MSGS - 1, STALE_AGE_SECS - 1));
        assert!(!compute_stale(0, 0));
        assert!(compute_stale(STALE_NEWER_MSGS, STALE_AGE_SECS - 1));
        assert!(compute_stale(STALE_NEWER_MSGS - 1, STALE_AGE_SECS));
        assert!(compute_stale(STALE_NEWER_MSGS, STALE_AGE_SECS));
    }

    #[test]
    fn noop_remove_and_reject_skip_disk_rewrite() {
        let path = temp_path("noop_no_rewrite");
        {
            let mut s1 = DraftStore::new(path.clone());
            let d1 = s1.push("wxid_a", "Msg_a", "在吗", "在的", "llm", None);
            let bytes_before = std::fs::read(&path).unwrap();
            let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();

            assert_eq!(s1.remove_checked(999_999).unwrap(), None);
            assert_eq!(s1.reject_checked(999_999).unwrap(), None);

            assert_eq!(
                std::fs::read(&path).unwrap(),
                bytes_before,
                "不存在 id 的删除/拒绝不得重写磁盘文件内容"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                mtime_before,
                "不存在 id 的删除/拒绝不得更新文件修改时间"
            );
            assert!(s1.get(d1.id).is_some(), "无关草稿不受影响");

            // 另一实例并发新增草稿后，本实例无变更删除虽不写盘，但内存视图仍应对齐磁盘。
            let mut s2 = DraftStore::new(path.clone());
            let d2 = s2.push("wxid_b", "Msg_b", "第二句", "收到", "exact", None);
            assert_eq!(s1.len(), 1, "s1 尚未同步前仍是旧内存视图");

            let bytes_shared = std::fs::read(&path).unwrap();
            let mtime_shared = std::fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(s1.remove_checked(999_998).unwrap(), None);
            assert_eq!(s1.reject_checked(999_998).unwrap(), None);
            assert_eq!(s1.len(), 2, "无变更事务也应把内存视图同步到磁盘最新状态");
            assert!(s1.get(d1.id).is_some() && s1.get(d2.id).is_some());
            assert_eq!(std::fs::read(&path).unwrap(), bytes_shared);
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                mtime_shared
            );
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn push_claim_complete_real_changes_still_persist() {
        let path = temp_path("real_changes_persist");
        {
            let mut store = DraftStore::new(path.clone());
            let d = store
                .push_rich(NewDraft {
                    target: "wxid_p".into(),
                    table: "Msg_p".into(),
                    incoming_text: "问题".into(),
                    reply: "答案".into(),
                    source: "llm".into(),
                    ..Default::default()
                })
                .unwrap();

            let reader = DraftStore::new(path.clone());
            let fresh1 = reader.list_fresh().unwrap();
            assert_eq!(fresh1.len(), 1);
            assert_eq!(fresh1[0].id, d.id);
            assert_eq!(fresh1[0].status, DraftStatus::Pending);

            let claimed = store.claim_for_approve(d.id).unwrap();
            assert_eq!(claimed.status, DraftStatus::Approving);
            let fresh2 = reader.list_fresh().unwrap();
            assert_eq!(fresh2.len(), 1);
            assert_eq!(
                fresh2[0].status,
                DraftStatus::Approving,
                "claim 必须先落盘 Approving，新实例 list_fresh 立即可见"
            );

            let removed = store.complete_approve_remove(d.id).unwrap();
            assert_eq!(removed.map(|r| r.id), Some(d.id));
            assert!(
                reader.list_fresh().unwrap().is_empty(),
                "complete_approve_remove 后磁盘必须已出队"
            );
            assert_eq!(DraftStore::new(path.clone()).len(), 0);

            // 存在的 Pending 草稿 reject_checked 属于真删除，同样必须落盘。
            let d2 = store.push("wxid_p", "Msg_p", "再来", "好的", "llm", None);
            assert_eq!(
                store.reject_checked(d2.id).unwrap().map(|r| r.id),
                Some(d2.id)
            );
            assert!(DraftStore::new(path.clone())
                .list_fresh()
                .unwrap()
                .is_empty());
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
