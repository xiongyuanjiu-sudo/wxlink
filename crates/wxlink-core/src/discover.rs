//! 会话发现 —— 在没有 `SessionTable` 的情况下回答"谁在找我"。
//!
//! # 为什么不能直接查 SessionTable
//!
//! 2026-11-10 00:25 查了一次 `SessionTable`，微信进程卡死后崩溃。
//! 该表背后是虚拟表/带触发器，查询会进入微信自己的逻辑。
//! 已在 `sqlguard` 里永久禁用。
//!
//! # 那怎么发现会话
//!
//! 分两步，全部走**安全**的表：
//!
//! 1. **反向映射**：`Msg_<md5(username)>` 是单向的，但我们可以把
//!    `contact` 里全部 username 拉出来算一遍 md5，建一张
//!    `md5 -> 会话` 的字典。8035 个联系人算 8035 次 md5，内存里几毫秒。
//!
//! 2. **活跃度**：对每张 `Msg_` 表查一次 `MAX(create_time)`，
//!    按时间倒序就是"最近在聊的会话"。用 UNION ALL 合并成一条 SQL，
//!    577 张表只需要约 24 次注入（而不是 577 次）。
//!
//! # 与关闭的库
//!
//! 微信按需开关库，当前可能只打开了部分 `message_*.db`。
//! 没打开的库查不到，这是已知局限 —— 报告里会明确标出。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub use wxlink_message::{ActiveSession, Discovery};

use crate::contact::Contact;
use crate::error::{Result, WxError};
use crate::service::Service;
use crate::session::{is_msg_table, md5_of_table};

/// 反向映射表：md5 后缀 -> username。
///
/// # 为什么要 8035 次 md5
///
/// `Msg_` 表名只保留 md5，无法反推。唯一办法是把候选集合全部
/// 哈希一遍。8035 个联系人足够快（实测 <10ms），
/// 所以不需要缓存到磁盘。
#[derive(Clone, Default)]
pub struct ReverseMap {
    inner: Arc<ReverseMapInner>,
}

#[derive(Default)]
struct ReverseMapInner {
    by_md5: HashMap<String, String>,
    /// 用于显示的完整联系信息
    contacts: HashMap<String, Contact>,
}

/// 进程内反查表缓存：key 为稳定账号标识，value 为 (contact.db 快照令牌, 反查表)。
///
/// 内部数据用 Arc 共享：缓存命中与返回克隆只复制一次指针，不再深拷贝上万联系人的 HashMap。
static REVERSE_MAP_CACHE: OnceLock<Mutex<HashMap<String, (String, ReverseMap)>>> = OnceLock::new();

/// 反查表内存缓存的最大 key 数；满且新 key 不在时直接不缓存返回，避免多账号无界增长。
const REVERSE_MAP_CACHE_MAX: usize = 8;

/// 会话发现结果缓存：key 编码 limit、include_empty、Op::Discover 列表与全部依赖库快照令牌。
static DISCOVER_CACHE: OnceLock<Mutex<HashMap<String, Discovery>>> = OnceLock::new();

/// 会话发现结果缓存的最大条数；满了对新 key 不插入，直接返回本次真实计算结果。
const DISCOVER_CACHE_MAX: usize = 16;

fn reverse_map_cache_key(svc: &Service) -> String {
    match svc.read_account_root() {
        Some(root) => root.to_string_lossy().replace('\\', "/"),
        // 拿不到账号根的后端共用固定桶；命中仍要求快照令牌逐字相等，不同账号令牌不同只会不命中，
        // 不会把 A 账号的反查表返回给 B 账号。快照后端 LiveReadBackend 恒有 account_root，桶间天然隔离。
        None => "<default-account-bucket>".to_string(),
    }
}

impl ReverseMap {
    /// 从 contact.db 建表。
    ///
    /// # 为什么必须分页
    ///
    /// `Service::sql` 底层走 `Op::Sql`，而 payload 那边有**两道 500 行限制**：
    ///
    /// ```text
    /// sqlguard::ensure_limit(sql, 500)   // SQL 层加 LIMIT
    /// query::run(...)                    // 结果层再截断 500
    /// ```
    ///
    /// 直接 `SELECT ... FROM contact` 只会拿到前 500 个联系人（总共 8035 个），
    /// 反查表**静默缺 90%** —— 表现是"某些会话无法反查出 wxid"，
    /// 而且没有任何报错。这个 bug 是实测双账号对话时才暴露的：
    /// bot 收到了消息却回不出去，日志只有一句"无法从表反查出会话"。
    ///
    /// 修法：按 rowid 分页读取，每批 500。
    ///
    /// # 为什么不改 payload 去支持无限制
    ///
    /// 无限制查询是个危险能力，不适合给通用 SQL 入口。
    /// 分页在这里是最小、最安全的改动。
    ///
    /// 只读快照后端下按 contact.db 快照令牌在进程内复用；非快照后端每次重建。
    pub fn build(svc: &Service) -> Result<Self> {
        // 新鲜度严格等于快照机制自身的复用判据：source_snapshot_token 与 ensure_dbs
        // 判定快照可复用取自同一个 SourceFingerprint（源 .db/-wal 的 len 与 mtime）。
        // 因此不走 TTL：TTL 内源库变化会误返回旧结果，TTL 外又会白白重算几千次 MD5；
        // 源库只要有任何会让快照更新的变化，令牌立即改变，下一次 build 自然 miss 重建。
        let Some(t0) = svc.source_snapshot_token("contact.db") else {
            // 非快照后端（未 override 令牌的默认 fake 等）返回 None，保持原每次真实拉取行为。
            return Self::build_uncached(svc);
        };
        let key = reverse_map_cache_key(svc);
        let cache = REVERSE_MAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
            let hit = guard
                .get(&key)
                .and_then(|(cached_token, m)| (cached_token == &t0).then_some(m));
            if let Some(m) = hit {
                return Ok(m.clone());
            }
        }

        let built = Self::build_uncached(svc)?;
        // 构建后复核令牌：只有构建前后 contact.db 快照未变（t0 == t1），这份结果才完整属于
        // t0 对应的快照代际；构建中途源库变了则直接返回本次结果、绝不写入缓存。
        let t1 = svc.source_snapshot_token("contact.db");
        if t1.as_deref() == Some(t0.as_str()) {
            let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() < REVERSE_MAP_CACHE_MAX || guard.contains_key(&key) {
                guard.insert(key, (t0, built.clone()));
            }
        }
        Ok(built)
    }

    /// build 的真实构建主体（单份实现）：公开缓存入口与对拍单测共用，保证同源构建。
    fn build_uncached(svc: &Service) -> Result<Self> {
        // ★ 用 `DumpTable` 一次读一大批，而不是 `sql()` 小批分页。
        //
        // # 为什么（实测数据）
        //
        // `svc.sql()` 走 `Op::Sql`，payload 里有**两道 500 行限制**，
        // 于是 8035 个联系人要切 **17 批 = 17 次注入**。
        // 每次注入固定约 70ms，单这一项就是 **1.2 秒** ——
        // 而 `wxlink sessions` 总耗时 2.7 秒（23 次注入），它就是主因。
        //
        // `Op::DumpTable` 本来就是"读全表"的专用通道，limit 可到 5000，
        // 8035 个联系人只要 2 批。
        //
        // 注意：**不是**把 `Op::Sql` 的上限放开 —— 通用 SQL 入口保持 500 行
        // 限制是有意的安全设计，这里只走专用的只读通道。
        const BATCH: i64 = 5000;

        let mut by_md5 = HashMap::new();
        let mut contacts = HashMap::new();
        let mut after_rowid: i64 = 0;

        loop {
            let v = svc.call(crate::payload_ipc::Op::DumpTable {
                db: "contact.db".to_string(),
                table: "contact".to_string(),
                after_rowid,
                limit: BATCH as usize,
            })?;

            let cols: Vec<String> = v
                .get("columns")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();

            // 按列名定位而不是按物理顺序 —— contact 表结构在不同版本有差异
            let idx = |name: &str| cols.iter().position(|c| c == name);
            let (Some(i_rowid), Some(i_user)) = (idx("__rowid"), idx("username")) else {
                return Err(WxError::Database(format!(
                    "contact 表缺少 __rowid/username 列，实际列: {cols:?}"
                )));
            };
            let (i_alias, i_nick) = (idx("alias"), idx("nick_name"));
            let (i_remark, i_type) = (idx("remark"), idx("local_type"));

            let empty_rows: Vec<serde_json::Value> = Vec::new();
            let arr = v
                .get("rows")
                .and_then(|x| x.as_array())
                .unwrap_or(&empty_rows);
            if arr.is_empty() {
                break;
            }

            let mut got = 0usize;
            let mut max_rowid = after_rowid;

            for row in arr {
                let Some(cells) = row.as_array() else {
                    continue;
                };
                let cell = |ix: Option<usize>| -> String {
                    ix.and_then(|i| cells.get(i))
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                                .unwrap_or_default()
                        })
                        .unwrap_or_default()
                };

                got += 1;
                if let Ok(rowid) = cell(Some(i_rowid)).parse::<i64>() {
                    if rowid > max_rowid {
                        max_rowid = rowid;
                    }
                }

                let username = cell(Some(i_user));
                if username.is_empty() {
                    continue;
                }
                let c = Contact {
                    username: username.clone(),
                    alias: cell(i_alias),
                    nick_name: cell(i_nick),
                    remark: cell(i_remark),
                    local_type: cell(i_type),
                };
                let table = crate::session::table_of(&username);
                if let Some(md5) = md5_of_table(&table) {
                    by_md5.insert(md5.to_string(), username.clone());
                }
                contacts.insert(username, c);
            }

            // 没拿到数据、或 rowid 没前进 —— 读完了（或分页卡住）
            if got == 0 || max_rowid <= after_rowid {
                break;
            }
            after_rowid = max_rowid;

            // 不满一批说明已经是最后一批
            if got < BATCH as usize {
                break;
            }
        }

        if by_md5.is_empty() {
            return Err(WxError::Database(
                "contact.db 里没有可用联系人，无法建立表名反查".into(),
            ));
        }
        tracing::debug!("反查表建立完成：{} 个联系人", contacts.len());
        Ok(Self {
            inner: Arc::new(ReverseMapInner { by_md5, contacts }),
        })
    }

    /// 表名 -> username。找不到返回 None（可能是已删除好友的残留表）。
    pub fn resolve(&self, table: &str) -> Option<&str> {
        let md5 = md5_of_table(table)?;
        self.inner.by_md5.get(md5).map(|s| s.as_str())
    }

    /// username -> 联系人信息。
    pub fn contact(&self, username: &str) -> Option<&Contact> {
        self.inner.contacts.get(username)
    }

    pub fn contact_count(&self) -> usize {
        self.inner.contacts.len()
    }
}

/// 每批 UNION ALL 合并多少张表。
///
/// # 为什么是 400（实测定的，不是拍的）
///
/// 单张表片段约 106 字节，400 张约 42KB，离 `MAX_REQ_BYTES` (96KB) 还有一倍余量。
/// 579 张表只需 2 条 SQL，而不是原来 `PER_BATCH = 25` 时的 24 条。
///
/// # 但**这并没有让会话发现变快** —— 别再重复我这个错误
///
/// 我最初以为瓶颈是"24 条 SQL × 每条固定开销"，把它提到 400 后实测：
///
/// ```text
/// PER_BATCH = 25  ->  2.7 秒
/// PER_BATCH = 400 ->  3.0 秒   (反而略慢，在噪声范围内)
/// ```
///
/// 真正的原因后来才查清（见下面 `discover_sessions` 的"# 实测性能"）：
/// **单条 UNION ALL 里每个分支都要扫一张全表**，而 `create_time` 没有索引，
/// `MAX(create_time)` 必然全表扫描。180 张表一次性 UNION ALL 要 805ms，
/// 拆成 30 张/批共 6 批反而要 977ms —— 说明**分批根本不省时间**，
/// 省不了的原因是成本在"扫描行数"上，而扫描行数是固定的。
///
/// 结论：`PER_BATCH` 调大只减少了**注入次数**（连带减少日志/文件开销），
/// 对总耗时的贡献在这个数据集上约等于零。保留 400 是因为它无害且
/// 让请求结构更简单，**不要**指望它带来速度提升。
pub const PER_BATCH: usize = 400;

/// 判断库文件名是否是数字编号的消息分片（`message_<N>.db`）。
///
/// 分片编号限定为纯 ASCII 数字后，天然不会混入 `message_fts.db`、`message_resource.db`、
/// `message_revoke.db` 等辅助库（是 `census::message_dbs` 过滤条件的子集）。
pub(crate) fn is_message_db_name(name: &str) -> bool {
    if !(name.starts_with("message_") && name.ends_with(".db")) {
        return false;
    }
    let mid = &name["message_".len()..name.len() - 3];
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
}

/// 计算 discover_sessions 缓存键所需的全部依赖令牌；任一依赖库无快照令牌时返回 None（不缓存）。
fn discover_cache_key(svc: &Service, limit: usize, include_empty: bool) -> Option<String> {
    // contact.db 既是 ReverseMap 的来源，也是 resolve_unnamed_chatrooms 的唯一查询库
    // （已核对 group.rs：resolve_unnamed_chatrooms 只对 contact.db 批量查询 chat_room /
    // chatroom_member / contact 表，不查 session.db 或其它固定库），其令牌覆盖这两处依赖。
    let contact_token = svc.source_snapshot_token("contact.db")?;

    // open 列表决定 open_dbs（参与聚合的分片集合）以及 own_wxid（取 dbs 数组里第一个能解析出
    // wxid 的 path）。保留 Op::Discover 返回数组原顺序编码进键：顺序变了顶多少命中一次，
    // 绝不会在 own_wxid 可能不同时误判命中。另用排序去重后的数字消息分片列表逐库取令牌。
    let discovered = svc.call(crate::payload_ipc::Op::Discover).ok()?;
    let mut open_entries: Vec<(String, String)> = Vec::new();
    if let Some(arr) = discovered.get("dbs").and_then(|x| x.as_array()) {
        for d in arr {
            let basename = d.get("basename").and_then(|x| x.as_str()).unwrap_or("");
            let path = d.get("path").and_then(|x| x.as_str()).unwrap_or("");
            open_entries.push((basename.to_string(), path.to_string()));
        }
    }

    let mut msg_dbs: Vec<String> = open_entries
        .iter()
        .filter(|(name, _)| is_message_db_name(name))
        .map(|(name, _)| name.clone())
        .collect();
    msg_dbs.sort();
    msg_dbs.dedup();

    // 任何一个参与聚合的消息分片取不到令牌（非快照后端或该库无快照指纹），整体不缓存走原路——
    // 安全兜底永远是不缓存原行为，绝不因部分令牌缺失而漏掉某个分片的变化。
    let mut msg_tokens: Vec<(String, String)> = Vec::with_capacity(msg_dbs.len());
    for db in &msg_dbs {
        let token = svc.source_snapshot_token(db.as_str())?;
        msg_tokens.push((db.clone(), token));
    }

    let account_root = svc
        .read_account_root()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    // 用 JSON 序列化结构化字段作键：长度与转义由序列化保证，无分隔符拼接歧义；字符串元组序列化不会失败。
    serde_json::to_string(&(
        limit,
        include_empty,
        account_root,
        contact_token,
        open_entries,
        msg_tokens,
    ))
    .ok()
}

/// 发现最近活跃的会话。
///
/// # 参数
///
/// - `limit`：返回多少个（按最后消息时间倒序）
/// - `include_empty`：是否包含从来没说过话的表
///
/// # 实测性能（4.2.0.52，本机 8035 联系人 / 579 张消息表）
///
/// ```text
/// 阶段                          耗时        注入次数
/// ----------------------------------------------------
/// 建反查表（DumpTable 读联系人）  ~140ms      2
/// Discover 找打开的库              ~70ms       1
/// 列表枚举（sql_batch 合并）       ~70ms       1
/// 聚合 MAX/COUNT（4 库各一条）    ~1600ms      4
/// ----------------------------------------------------
/// 合计                            ~2.3s       5 次
/// ```
///
/// # 那 1600ms 花在哪 —— 结论是"省不掉"
///
/// 聚合查询占了大头，看似可以优化，实测下来每一条路都不通：
///
/// | 尝试 | 结果 |
/// |---|---|
/// | 去掉 COUNT(*) | 只省 1%（707ms -> 703ms）|
/// | 分批（30/60/90 张每条）| 698~977ms，**分批反而更慢** |
/// | 一次全上 180 张 | 805ms |
/// | 改用主键 MAX(local_id) | 71ms，和全表扫的 84ms 在噪声内（注入要约 70ms）|
///
/// 根因：`create_time` **没有索引**（微信只给 `real_sender_id`、
/// `server_id`、`sort_seq`、`local_type+sort_seq` 建了索引）。
/// 所以 `MAX(create_time)` 必然全表扫描，成本正比于**总行数**，
/// 跟分批/合并方式无关。大表（10 万行）单张就要 200ms 以上。
///
/// 想真正提速只有两条路，都不可接受：
/// 1. 让微信建索引 —— 我们改不了微信的库结构（也不该写微信的库）
/// 2. 缓存上一次结果增量更新 —— 会让"最近活跃"不再准确
///
/// 所以 `sessions` 就是 ~2.3 秒，这是**数据规模决定的物理下限**，
/// 不是实现问题。日常该用 `wx_watch`（只盯关心的会话，走 WAL 预筛，
/// 空闲时零注入）而不是反复调 `sessions`。
///
/// # 快照后端的结果缓存（与上面的"增量更新"不同）
///
/// 上面 2.3s 是**缓存未命中时的全量扫描**成本。只读快照后端下本函数按全部依赖库快照令牌
/// （contact.db 与参与聚合的 open 消息分片，以及 Op::Discover 列表/limit/include_empty）精确缓存结果：
/// 不走 TTL、不做增量拼接；任一依赖库令牌变化立即 miss 并重跑未缓存主体，非快照后端每次走原路。
pub fn discover_sessions(svc: &Service, limit: usize, include_empty: bool) -> Result<Discovery> {
    let Some(key) = discover_cache_key(svc, limit, include_empty) else {
        return discover_sessions_uncached(svc, limit, include_empty);
    };

    let cache = DISCOVER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = guard.get(&key) {
            // 原实现内部 merged 是 HashMap，同 last_time 平局会话的相对顺序以及每条 dbs 数组顺序
            // 本就随 HashMap 随机种子每次运行而变。缓存命中只是固定返回一次真实计算得到的合法
            // Discovery 实例：主排序（last_time 非递增）与每条会话的字段值完全不变。
            return Ok(cached.clone());
        }
    }

    let built = discover_sessions_uncached(svc, limit, include_empty)?;
    {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        // 容量上限 16：满了对新 key 不插入，直接返回本次真实计算结果，避免参数组合无界撑大内存。
        if guard.len() < DISCOVER_CACHE_MAX || guard.contains_key(&key) {
            guard.insert(key, built.clone());
        }
    }
    Ok(built)
}

/// discover_sessions 的真实计算主体（单份实现）：公开缓存入口与对拍单测共用。
fn discover_sessions_uncached(
    svc: &Service,
    limit: usize,
    include_empty: bool,
) -> Result<Discovery> {
    let reverse = ReverseMap::build(svc)?;

    // 1) 找出当前打开的消息库
    let v = svc.call(crate::payload_ipc::Op::Discover)?;
    let own_wxid = v.get("dbs").and_then(|x| x.as_array()).and_then(|a| {
        a.iter()
            .filter_map(|d| d.get("path").and_then(|x| x.as_str()))
            .find_map(crate::sender::own_wxid_from_db_path)
    });
    let open: Vec<String> = v
        .get("dbs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("basename").and_then(|x| x.as_str()))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();

    // 分片数随账号增长不固定为 4 个，写死 0..3 会漏掉 message_4.db 及以后分片里的会话。
    let mut all_dbs: Vec<String> = open
        .iter()
        .filter(|name| is_message_db_name(name))
        .cloned()
        .collect();
    all_dbs.sort();
    all_dbs.dedup();

    // closed_dbs 只表达「已知但当前未打开」：按动态 all_dbs 与 open 求差，
    // 不把磁盘上根本不存在的历史 message_0..3 硬塞进去误报为关闭库。
    let open_set: std::collections::HashSet<&str> = open.iter().map(|s| s.as_str()).collect();
    let mut open_dbs = Vec::new();
    let mut closed = Vec::new();
    for db in all_dbs {
        if open_set.contains(db.as_str()) {
            open_dbs.push(db);
        } else {
            closed.push(db);
        }
    }

    // 2) 列出 Msg_ 表
    //
    // ★ 用 `sql_batch` 把所有库合并成**一次注入**。
    //
    // 原先逐库调用 `svc.sql()`，4 个库就是 4 次注入（每次约 70ms）。
    // 而 `Op::SqlBatch` 本来就支持"一次注入跑多条 SQL"，
    // 这里没有任何理由拆开。
    let table_queries: Vec<(String, String)> = open_dbs
        .iter()
        .map(|db| {
            (
                db.clone(),
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%'"
                    .to_string(),
            )
        })
        .collect();

    let mut by_db: HashMap<String, Vec<String>> = HashMap::new();
    let mut failed = Vec::new();

    if !table_queries.is_empty() {
        match svc.sql_batch(table_queries) {
            Ok(results) => {
                for r in results {
                    let mut names = Vec::new();
                    for row in &r.rows {
                        if let Some(n) = row.first() {
                            if is_msg_table(n) {
                                names.push(n.clone());
                            }
                        }
                    }
                    if let Some(e) = &r.error {
                        tracing::warn!("{} 列表失败: {e}", r.db);
                        failed.push(r.db.clone());
                    } else {
                        by_db.insert(r.db.clone(), names);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("列表消息表失败: {e}");
                return Err(e);
            }
        }
    }

    // 3) 每张表查 MAX(create_time) / MAX(local_id) / COUNT(*)
    //
    //    ★ 三样一起查，不要分三次 —— 每次查询都是一次注入。
    //    COUNT(*) 是 O(n) 全表扫描，577 张表加起来会很慢；
    //    但表本身不大（最大 8 万行），实测总耗时可以接受。
    let mut queries: Vec<(String, String)> = Vec::new();
    let mut meta: Vec<(String, Vec<String>)> = Vec::new();

    for (db, names) in &by_db {
        for chunk in names.chunks(PER_BATCH) {
            let mut sql = String::with_capacity(chunk.len() * 120);
            for (k, name) in chunk.iter().enumerate() {
                if k > 0 {
                    sql.push_str(" UNION ALL ");
                }
                // 注意：LIMIT 不能直接跟在 UNION ALL 分支里，
                // 这里根本不需要 LIMIT（每张表只有一个聚合结果）
                sql.push_str(&format!(
                    "SELECT {k}, MAX(create_time), MAX(local_id), COUNT(*) FROM \"{name}\""
                ));
            }
            queries.push((db.clone(), sql));
            meta.push((db.clone(), chunk.to_vec()));
        }
    }

    let mut stats: HashMap<(String, String), (i64, i64, i64)> = HashMap::new();

    if !queries.is_empty() {
        let results = svc.sql_batch(queries)?;
        for (idx, r) in results.iter().enumerate() {
            if r.error.is_some() || idx >= meta.len() {
                continue;
            }
            let (db, names) = &meta[idx];
            for row in &r.rows {
                if row.len() < 4 {
                    continue;
                }
                let Ok(k) = row[0].parse::<usize>() else {
                    continue;
                };
                if k >= names.len() {
                    continue;
                }
                let t = row[1].parse::<i64>().unwrap_or(0);
                let id = row[2].parse::<i64>().unwrap_or(0);
                let n = row[3].parse::<i64>().unwrap_or(0);
                stats.insert((db.clone(), names[k].clone()), (t, id, n));
            }
        }
    }

    // 4) 合并：同一张表可能出现在多个分片
    let mut merged: HashMap<String, ActiveSession> = HashMap::new();
    let mut tables_scanned = 0usize;
    let mut resolved = 0usize;

    for ((db, table), (last_time, last_id, total)) in &stats {
        tables_scanned += 1;

        let Some(username) = reverse.resolve(table) else {
            continue;
        };
        resolved += 1;

        if !include_empty && *total == 0 {
            continue;
        }

        let c = reverse.contact(username);
        let entry = merged
            .entry(table.clone())
            .or_insert_with(|| ActiveSession {
                username: username.to_string(),
                display: c
                    .map(|x| x.display())
                    .unwrap_or_else(|| username.to_string()),
                is_group: username.ends_with("@chatroom"),
                table: table.clone(),
                last_time: 0,
                last_id: 0,
                dbs: Vec::new(),
                total: 0,
            });

        // 取最大的时间/序号（跨分片合并）
        if *last_time > entry.last_time {
            entry.last_time = *last_time;
            entry.last_id = *last_id;
        }
        entry.total += *total;
        if !entry.dbs.iter().any(|d| d == db) {
            entry.dbs.push(db.clone());
        }
    }

    // 5) 排序：最近说话的排前面
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let _ = now;

    let mut sessions: Vec<ActiveSession> = merged.into_values().collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_time));
    sessions.truncate(limit);

    let unnamed_rooms: Vec<String> = sessions
        .iter()
        .filter(|s| s.is_group && (s.display.is_empty() || s.display == s.username))
        .map(|s| s.username.clone())
        .collect();
    if !unnamed_rooms.is_empty() {
        let titles =
            crate::group::resolve_unnamed_chatrooms(svc, &unnamed_rooms, own_wxid.as_deref());
        for s in &mut sessions {
            if let Some(title) = titles.get(&s.username) {
                s.display = title.clone();
            }
        }
    }

    Ok(Discovery {
        sessions,
        tables_scanned,
        resolved,
        failed_dbs: failed,
        closed_dbs: closed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::hint::black_box;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn reverse_map_resolves_known_usernames() {
        // 用不依赖数据库的纯逻辑验证：table_of + md5_of_table 往返
        for u in ["filehelper", "wxid_democontact", "90000000001@chatroom"] {
            let t = crate::session::table_of(u);
            assert!(is_msg_table(&t));
            assert!(md5_of_table(&t).is_some());
        }
    }

    #[test]
    fn idle_calculation() {
        let s = ActiveSession {
            username: "x".into(),
            display: "x".into(),
            is_group: false,
            table: "Msg_x".into(),
            last_time: 1000,
            last_id: 1,
            dbs: vec![],
            total: 1,
        };
        assert_eq!(s.idle_secs(1000), 0);
        assert_eq!(s.idle_secs(1600), 600);
        // 未来时间不能算出负数
        assert_eq!(s.idle_secs(500), 0);
    }

    #[test]
    fn empty_session_has_max_idle() {
        let s = ActiveSession {
            username: "x".into(),
            display: "x".into(),
            is_group: false,
            table: "Msg_x".into(),
            last_time: 0,
            last_id: 0,
            dbs: vec![],
            total: 0,
        };
        assert_eq!(s.idle_secs(1000), i64::MAX);
    }

    #[test]
    fn message_db_name_accepts_only_numeric_shards() {
        for ok in [
            "message_0.db",
            "message_4.db",
            "message_12.db",
            "message_100.db",
        ] {
            assert!(is_message_db_name(ok), "{ok} 应被识别为消息分片");
        }
        for bad in [
            "message_fts.db",
            "message_resource.db",
            "message_revoke.db",
            "message_.db",
            "contact.db",
            "message_abc.db",
            "message_1.db-wal",
            "message_1.db-shm",
            "message_１２.db",
            "Message_3.db",
            "message_1.DB",
        ] {
            assert!(!is_message_db_name(bad), "{bad} 不应被识别为消息分片");
        }
    }

    struct ShardDiscoverBackend {
        dbs: Vec<String>,
        table_queries: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl crate::service::ReadBackend for ShardDiscoverBackend {
        fn call(&self, op: &crate::payload_ipc::Op) -> crate::error::Result<serde_json::Value> {
            use serde_json::json;
            match op {
                crate::payload_ipc::Op::DumpTable { .. } => Ok(json!({
                    "columns": [
                        "__rowid",
                        "username",
                        "alias",
                        "nick_name",
                        "remark",
                        "local_type"
                    ],
                    "rows": [["1", "filehelper", "", "文件助手", "", "1"]]
                })),
                crate::payload_ipc::Op::Discover => {
                    let dbs: Vec<serde_json::Value> = self
                        .dbs
                        .iter()
                        .map(|n| {
                            json!({
                                "basename": n,
                                "path": format!("C:/fake/wxid_acc/db_storage/message/{n}"),
                            })
                        })
                        .collect();
                    Ok(json!({ "dbs": dbs }))
                }
                crate::payload_ipc::Op::SqlBatch { queries } => {
                    let batch: Vec<serde_json::Value> = queries
                        .iter()
                        .map(|(db, q)| {
                            if q.contains("FROM sqlite_master") {
                                let rows = if db == "message_4.db" || db == "message_12.db" {
                                    vec![[crate::session::table_of("filehelper")]]
                                } else {
                                    Vec::new()
                                };
                                json!({ "db": db, "columns": ["name"], "rows": rows })
                            } else if q.contains("MAX(create_time)") {
                                json!({
                                    "db": db,
                                    "columns": ["k", "t", "lid", "cnt"],
                                    "rows": [["0", "1700000100", "7", "3"]],
                                })
                            } else {
                                json!({ "db": db, "columns": [], "rows": [] })
                            }
                        })
                        .collect();
                    if queries
                        .first()
                        .is_some_and(|(_, q)| q.contains("FROM sqlite_master"))
                    {
                        let names = queries.iter().map(|(db, _)| db.clone()).collect();
                        *self.table_queries.lock().unwrap() = vec![names];
                    }
                    Ok(json!({ "batch": batch }))
                }
                _ => Ok(json!({ "results": [], "batch": [] })),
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
    fn discover_sessions_scans_shards_beyond_three_without_aux_dbs() {
        let backend = std::sync::Arc::new(ShardDiscoverBackend {
            dbs: vec![
                "message_0.db".into(),
                "message_4.db".into(),
                "message_12.db".into(),
                "message_fts.db".into(),
                "message_resource.db".into(),
                "message_revoke.db".into(),
                "contact.db".into(),
            ],
            table_queries: std::sync::Mutex::new(Vec::new()),
        });
        let svc = crate::service::Service::new(crate::service::Config::default())
            .with_read_backend(backend.clone());
        let d = discover_sessions(&svc, 10, false).expect("合成后端应完成会话发现");

        let queried = backend.table_queries.lock().unwrap().clone();
        assert_eq!(queried.len(), 1, "sqlite_master 应合并成一次 sql_batch");
        assert_eq!(
            queried[0],
            vec!["message_0.db", "message_12.db", "message_4.db"],
            "只查真实数字消息分片且按文件名排序，不混入 fts/resource/revoke/contact"
        );

        assert_eq!(d.sessions.len(), 1, "跨分片同表应合并为一个会话");
        let s = &d.sessions[0];
        assert_eq!(s.username, "filehelper");
        assert_eq!(s.dbs.len(), 2, "message_4 和 message_12 的分片数据都要计入");
        assert!(s.dbs.iter().any(|db| db == "message_4.db"));
        assert!(s.dbs.iter().any(|db| db == "message_12.db"));
        assert_eq!(s.total, 6);
        assert!(
            d.closed_dbs.is_empty(),
            "不得把磁盘上不存在的 message_1..3 硬塞成 closed_dbs"
        );
    }

    #[derive(Default, Clone, Copy)]
    struct FakeCallCounts {
        dump_table_calls: usize,
        sql_batch_calls: usize,
        agg_sql_batches: usize,
        list_sql_batches: usize,
        discover_calls: usize,
    }

    #[derive(Default)]
    struct FakeData {
        contacts: Vec<Vec<String>>,
        discover_dbs: Vec<String>,
        db_tables: HashMap<String, Vec<String>>,
        stats: HashMap<String, HashMap<String, (i64, i64, i64)>>,
        chatroom_members: Vec<Vec<String>>,
        fail_list_dbs: Vec<String>,
        tokens: HashMap<String, Option<String>>,
    }

    struct FakeDiscoverBackend {
        counts: Arc<Mutex<FakeCallCounts>>,
        data: Arc<Mutex<FakeData>>,
        account_root: PathBuf,
    }

    impl FakeDiscoverBackend {
        fn handle_op(&self, op: &crate::payload_ipc::Op) -> Result<Value> {
            use crate::payload_ipc::Op;
            match op {
                Op::DumpTable {
                    db,
                    table,
                    after_rowid,
                    limit,
                } => {
                    {
                        let mut c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
                        c.dump_table_calls += 1;
                    }
                    let data = self.data.lock().unwrap_or_else(|p| p.into_inner());
                    if db != "contact.db" || table != "contact" {
                        return Ok(json!({ "columns": [], "rows": [] }));
                    }
                    let rows: Vec<Value> = data
                        .contacts
                        .iter()
                        .filter(|r| {
                            r.first().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
                                > *after_rowid
                        })
                        .take(*limit)
                        .map(|r| json!(r))
                        .collect();
                    Ok(json!({
                        "columns": ["__rowid", "username", "alias", "nick_name", "remark", "local_type"],
                        "rows": rows,
                    }))
                }
                Op::Discover => {
                    {
                        let mut c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
                        c.discover_calls += 1;
                    }
                    let root_str = self.account_root.to_string_lossy().replace('\\', "/");
                    let data = self.data.lock().unwrap_or_else(|p| p.into_inner());
                    let dbs: Vec<Value> = data
                        .discover_dbs
                        .iter()
                        .map(|name| {
                            json!({
                                "basename": name,
                                "path": format!("{root_str}/db_storage/message/{name}"),
                            })
                        })
                        .collect();
                    Ok(json!({ "dbs": dbs }))
                }
                Op::SqlBatch { queries } => {
                    {
                        let mut c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
                        c.sql_batch_calls += 1;
                        if queries.iter().any(|(_, q)| q.contains("MAX(create_time)")) {
                            c.agg_sql_batches += 1;
                        }
                        if queries
                            .iter()
                            .any(|(_, q)| q.contains("FROM sqlite_master"))
                        {
                            c.list_sql_batches += 1;
                        }
                    }
                    let data = self.data.lock().unwrap_or_else(|p| p.into_inner());
                    let batch: Vec<Value> = queries
                        .iter()
                        .map(|(db, q)| build_fake_batch_item(&data, db, q))
                        .collect();
                    Ok(json!({ "batch": batch }))
                }
                _ => Ok(json!({ "results": [], "batch": [] })),
            }
        }
    }

    impl crate::service::ReadBackend for FakeDiscoverBackend {
        fn call(&self, op: &crate::payload_ipc::Op) -> Result<Value> {
            self.handle_op(op)
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
        fn account_root(&self) -> Option<PathBuf> {
            Some(self.account_root.clone())
        }
        fn source_snapshot_token(&self, db: &str) -> Option<String> {
            let data = self.data.lock().unwrap_or_else(|p| p.into_inner());
            data.tokens.get(db).cloned().flatten()
        }
    }

    /// 不 override source_snapshot_token 的后端：专门验证 ReadBackend 默认方法返回 None 时不缓存。
    struct NoTokenBackend {
        inner: Arc<FakeDiscoverBackend>,
    }

    impl crate::service::ReadBackend for NoTokenBackend {
        fn call(&self, op: &crate::payload_ipc::Op) -> Result<Value> {
            self.inner.handle_op(op)
        }
        fn mode(&self) -> &'static str {
            "readonly_snapshot"
        }
        fn injects(&self) -> bool {
            false
        }
        fn account_root(&self) -> Option<PathBuf> {
            Some(self.inner.account_root.clone())
        }
    }

    fn build_fake_batch_item(data: &FakeData, db: &str, q: &str) -> Value {
        if q.contains("FROM sqlite_master") {
            if data.fail_list_dbs.iter().any(|f| f == db) {
                return json!({ "db": db, "error": "模拟 sqlite_master 列表失败" });
            }
            let rows: Vec<Value> = data
                .db_tables
                .get(db)
                .map(|tables| tables.iter().map(|t| json!([t])).collect())
                .unwrap_or_default();
            return json!({ "db": db, "columns": ["name"], "rows": rows });
        }
        if q.contains("MAX(create_time)") {
            // 聚合单元格必须全部是 JSON 字符串：parse_sql_results 只取 as_str，数字会变空串。
            let mut rows: Vec<Value> = Vec::new();
            for branch in q.split(" UNION ALL ") {
                let k = branch
                    .strip_prefix("SELECT ")
                    .and_then(|s| s.split(',').next())
                    .unwrap_or("");
                let table_name = branch
                    .split_once("FROM \"")
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(name, _)| name)
                    .unwrap_or("");
                let (t, lid, cnt) = data
                    .stats
                    .get(db)
                    .and_then(|m| m.get(table_name))
                    .copied()
                    .unwrap_or((0, 0, 0));
                rows.push(json!([k, t.to_string(), lid.to_string(), cnt.to_string()]));
            }
            return json!({ "db": db, "columns": ["k", "t", "lid", "cnt"], "rows": rows });
        }
        if q.contains("FROM chat_room cr") {
            let rows: Vec<Value> = data
                .chatroom_members
                .iter()
                .filter(|r| r.first().is_some_and(|room| q.contains(room.as_str())))
                .map(|r| json!(r))
                .collect();
            return json!({ "db": db, "columns": ["a", "b", "c", "d", "e"], "rows": rows });
        }
        json!({ "db": db, "columns": [], "rows": [] })
    }

    static NEXT_FAKE_UID: AtomicU64 = AtomicU64::new(1);
    /// 串行化会读写全局缓存的用例，避免并行单测相互清理或争用缓存桶。
    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn next_fake_uid() -> u64 {
        NEXT_FAKE_UID.fetch_add(1, Ordering::Relaxed)
    }

    fn lock_cache_tests() -> std::sync::MutexGuard<'static, ()> {
        CACHE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn reset_discover_caches() {
        let rm = REVERSE_MAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        rm.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let dc = DISCOVER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        dc.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    fn make_service(backend: Arc<dyn crate::service::ReadBackend>) -> crate::service::Service {
        crate::service::Service::new(crate::service::Config::default()).with_read_backend(backend)
    }

    fn fake_counts(b: &FakeDiscoverBackend) -> FakeCallCounts {
        *b.counts.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn contact_row(
        rowid: i64,
        username: &str,
        alias: &str,
        nick: &str,
        remark: &str,
    ) -> Vec<String> {
        vec![
            rowid.to_string(),
            username.to_string(),
            alias.to_string(),
            nick.to_string(),
            remark.to_string(),
            "1".to_string(),
        ]
    }

    fn put_stat(data: &mut FakeData, db: &str, table: &str, stat: (i64, i64, i64)) {
        data.stats
            .entry(db.to_string())
            .or_default()
            .insert(table.to_string(), stat);
    }

    fn set_fake_token(b: &FakeDiscoverBackend, db: &str, token: Option<&str>) {
        b.data
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tokens
            .insert(db.to_string(), token.map(str::to_string));
    }

    fn new_fake_backend(tag: &str) -> Arc<FakeDiscoverBackend> {
        let uid = next_fake_uid();
        Arc::new(FakeDiscoverBackend {
            counts: Arc::new(Mutex::new(FakeCallCounts::default())),
            data: Arc::new(Mutex::new(FakeData::default())),
            account_root: PathBuf::from(format!(
                "C:/fake_wxlink_discover_tests/wxid_self{uid}_{tag}"
            )),
        })
    }

    fn rich_fake_backend(tag: &str) -> Arc<FakeDiscoverBackend> {
        let b = new_fake_backend(tag);
        let t_of = |u: &str| crate::session::table_of(u);
        let orphan0 = format!("Msg_{:032x}", 0xdeadbeefu64);
        let orphan1 = format!("Msg_{:032x}", 0xcafebabeu64);
        {
            let mut d = b.data.lock().unwrap_or_else(|p| p.into_inner());
            d.contacts = vec![
                contact_row(1, "filehelper", "", "文件助手", ""),
                contact_row(2, "wxid_alpha", "alias_alpha", "Alpha昵称", "Alpha备注"),
                contact_row(3, "wxid_beta", "beta_alias", "Beta昵称", ""),
                contact_row(4, "wxid_gamma", "", "", ""),
                contact_row(5, "wxid_empty", "", "空表联系人", ""),
                contact_row(6, "90000000001@chatroom", "", "", ""),
                contact_row(7, "90000000002@chatroom", "", "有名字的群", ""),
            ];
            // 故意乱序且混入 contact.db / fts / resource：验证参与聚合的分片提取与排序逻辑。
            d.discover_dbs = vec![
                "contact.db".into(),
                "message_1.db".into(),
                "message_fts.db".into(),
                "message_0.db".into(),
                "message_2.db".into(),
                "message_resource.db".into(),
            ];
            d.db_tables.insert(
                "message_0.db".into(),
                vec![
                    t_of("filehelper"),
                    t_of("wxid_alpha"),
                    t_of("wxid_beta"),
                    t_of("wxid_gamma"),
                    t_of("wxid_empty"),
                    t_of("90000000001@chatroom"),
                    t_of("90000000002@chatroom"),
                    orphan0.clone(),
                    "Msg_short".to_string(),
                    "sqlite_stat1".to_string(),
                ],
            );
            d.db_tables.insert(
                "message_1.db".into(),
                vec![t_of("wxid_alpha"), t_of("wxid_gamma"), orphan1.clone()],
            );
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("filehelper"),
                (1_700_000_600, 5, 2),
            );
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("wxid_alpha"),
                (1_700_000_700, 11, 3),
            );
            put_stat(
                &mut d,
                "message_1.db",
                &t_of("wxid_alpha"),
                (1_700_000_800, 22, 4),
            );
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("wxid_beta"),
                (1_700_000_600, 5, 8),
            );
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("wxid_gamma"),
                (1_700_000_400, 1, 1),
            );
            put_stat(
                &mut d,
                "message_1.db",
                &t_of("wxid_gamma"),
                (1_700_000_450, 2, 2),
            );
            put_stat(&mut d, "message_0.db", &t_of("wxid_empty"), (0, 0, 0));
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("90000000001@chatroom"),
                (1_700_000_600, 3, 5),
            );
            put_stat(
                &mut d,
                "message_0.db",
                &t_of("90000000002@chatroom"),
                (1_700_000_500, 2, 9),
            );
            put_stat(&mut d, "message_0.db", &orphan0, (1_700_000_999, 99, 99));
            put_stat(&mut d, "message_1.db", &orphan1, (1_700_000_999, 98, 98));
            d.chatroom_members = vec![
                vec![
                    "90000000001@chatroom".into(),
                    "wxid_m_a".into(),
                    "成员甲".into(),
                    "".into(),
                    "".into(),
                ],
                vec![
                    "90000000001@chatroom".into(),
                    "wxid_m_b".into(),
                    "成员乙".into(),
                    "".into(),
                    "".into(),
                ],
            ];
            d.fail_list_dbs = vec!["message_2.db".to_string()];
        }
        // 只给真正参与计算的数据库 Some 令牌：contact.db + open_dbs（含列表失败的 message_2.db）；
        // message_fts.db / message_resource.db 不给令牌，验证非参与库 None 不妨碍缓存。
        for db in ["contact.db", "message_0.db", "message_1.db", "message_2.db"] {
            set_fake_token(&b, db, Some(&format!("{tag}-tok-{db}-v1")));
        }
        b
    }

    type SessionTuple = (String, String, bool, String, i64, i64, Vec<String>, i64);
    type DiscoveryTuple = (Vec<SessionTuple>, usize, usize, Vec<String>, Vec<String>);

    fn session_tuple(s: &ActiveSession) -> SessionTuple {
        (
            s.username.clone(),
            s.display.clone(),
            s.is_group,
            s.table.clone(),
            s.last_time,
            s.last_id,
            s.dbs.clone(),
            s.total,
        )
    }

    fn assert_last_time_desc(sessions: &[ActiveSession]) {
        for w in sessions.windows(2) {
            assert!(
                w[0].last_time >= w[1].last_time,
                "sessions 主排序必须满足 last_time 非递增"
            );
        }
    }

    fn find_session<'a>(d: &'a Discovery, username: &str) -> &'a ActiveSession {
        d.sessions
            .iter()
            .find(|s| s.username == username)
            .unwrap_or_else(|| panic!("结果里应包含会话 {username}"))
    }

    fn discovery_normalized(d: &Discovery) -> DiscoveryTuple {
        let mut v = d.sessions.clone();
        v.sort_by(|a, b| {
            a.last_time
                .cmp(&b.last_time)
                .then_with(|| a.username.cmp(&b.username))
        });
        (
            v.iter().map(session_tuple_sorted).collect(),
            d.tables_scanned,
            d.resolved,
            d.failed_dbs.clone(),
            d.closed_dbs.clone(),
        )
    }

    fn session_tuple_sorted(s: &ActiveSession) -> SessionTuple {
        let mut c = s.clone();
        c.dbs.sort();
        session_tuple(&c)
    }

    fn discovery_exact(d: &Discovery) -> DiscoveryTuple {
        (
            d.sessions.iter().map(session_tuple).collect(),
            d.tables_scanned,
            d.resolved,
            d.failed_dbs.clone(),
            d.closed_dbs.clone(),
        )
    }

    fn assert_discovery_fields_eq(a: &Discovery, b: &Discovery) {
        assert_eq!(
            discovery_normalized(a),
            discovery_normalized(b),
            "规范化后 sessions 逐字段与 tables_scanned/resolved/failed_dbs/closed_dbs 应全等"
        );
    }

    fn assert_reverse_fields_eq(a: &ReverseMap, b: &ReverseMap) {
        assert_eq!(a.inner.by_md5, b.inner.by_md5, "by_md5 映射应全等");
        type ContactTuple = (String, String, String, String, String);
        let to_tuples = |m: &HashMap<String, Contact>| -> HashMap<String, ContactTuple> {
            m.iter()
                .map(|(k, c)| {
                    (
                        k.clone(),
                        (
                            c.username.clone(),
                            c.alias.clone(),
                            c.nick_name.clone(),
                            c.remark.clone(),
                            c.local_type.clone(),
                        ),
                    )
                })
                .collect()
        };
        assert_eq!(
            to_tuples(&a.inner.contacts),
            to_tuples(&b.inner.contacts),
            "contacts 每个字段应全等"
        );
        assert_eq!(a.contact_count(), b.contact_count());
    }

    #[test]
    fn reverse_map_arc_cache_hits_and_token_invalidation() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = new_fake_backend("rm_basic");
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            d.contacts = vec![
                contact_row(1, "wxid_c1", "", "联系人一", "备注一"),
                contact_row(2, "wxid_c2", "c2_alias", "联系人二", ""),
                contact_row(3, "90000000009@chatroom", "", "测试群", ""),
            ];
        }
        set_fake_token(&backend, "contact.db", Some("rm-basic-tok-v1"));
        let svc = make_service(backend.clone());

        let uncached_ref = ReverseMap::build_uncached(&svc).expect("未缓存构建应成功");
        let before = fake_counts(&backend).dump_table_calls;
        let first = ReverseMap::build(&svc).expect("首次缓存入口构建应成功");
        let after_first = fake_counts(&backend).dump_table_calls;
        let first_round_dumps = after_first - before;
        assert!(first_round_dumps >= 1, "首轮应真实拉取 DumpTable");
        assert_reverse_fields_eq(&first, &uncached_ref);

        for _ in 0..4 {
            let cached = ReverseMap::build(&svc).expect("后续缓存 build 应成功");
            assert_reverse_fields_eq(&cached, &uncached_ref);
        }
        let after_five = fake_counts(&backend).dump_table_calls;
        assert_eq!(
            after_five - before,
            first_round_dumps,
            "连续 5 次 build 的 DumpTable 总次数必须只等于首轮次数"
        );

        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            d.contacts.push(contact_row(
                4,
                "wxid_c4_new",
                "alias_new",
                "新增联系人",
                "新备注",
            ));
            for row in &mut d.contacts {
                if row[1] == "wxid_c1" {
                    row[3] = "联系人一改名".to_string();
                }
            }
        }
        set_fake_token(&backend, "contact.db", Some("rm-basic-tok-v2"));
        let sixth = ReverseMap::build(&svc).expect("token 变化后第 6 次 build 应成功");
        let after_six = fake_counts(&backend).dump_table_calls;
        assert_eq!(
            after_six - after_first,
            first_round_dumps,
            "token 改变后第 6 次应立即重新拉取且恰好一轮 DumpTable"
        );
        assert_eq!(
            sixth.contact("wxid_c1").map(|c| c.nick_name.as_str()),
            Some("联系人一改名")
        );
        assert_eq!(
            sixth.contact("wxid_c4_new").map(|c| c.remark.as_str()),
            Some("新备注")
        );
        assert_eq!(sixth.contact_count(), 4);
        let fresh_uncached = ReverseMap::build_uncached(&svc).expect("未缓存对照构建应成功");
        assert_reverse_fields_eq(&sixth, &fresh_uncached);
    }

    #[test]
    fn reverse_map_without_token_never_caches() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = new_fake_backend("rm_no_token");
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            d.contacts = vec![
                contact_row(1, "wxid_n1", "", "甲", ""),
                contact_row(2, "wxid_n2", "", "乙", ""),
            ];
        }
        set_fake_token(
            &backend,
            "contact.db",
            Some("rm-no-token-should-be-ignored"),
        );

        // 默认不 override source_snapshot_token 的 fake：即使底层数据里放了字符串令牌也返回 None。
        let svc_default = make_service(Arc::new(NoTokenBackend {
            inner: backend.clone(),
        }));
        let before = fake_counts(&backend).dump_table_calls;
        let b1 = ReverseMap::build(&svc_default).expect("无令牌 fake 第 1 次 build");
        let after1 = fake_counts(&backend).dump_table_calls;
        let per_round = after1 - before;
        assert!(per_round >= 1);
        for _ in 0..2 {
            let r = ReverseMap::build(&svc_default).expect("无令牌 fake 后续 build");
            assert_reverse_fields_eq(&r, &b1);
        }
        let after3 = fake_counts(&backend).dump_table_calls;
        assert_eq!(
            after3 - before,
            per_round * 3,
            "默认 token=None 时连续调 3 次必须每次都真实拉取"
        );
        assert_reverse_fields_eq(
            &b1,
            &ReverseMap::build_uncached(&svc_default).expect("对照构建"),
        );

        // override 了方法但 contact.db 令牌值为 None 的 fake 同样不缓存。
        set_fake_token(&backend, "contact.db", None);
        let svc_none = make_service(backend.clone());
        let b_start = fake_counts(&backend).dump_table_calls;
        for _ in 0..3 {
            ReverseMap::build(&svc_none).expect("None 令牌 build 应成功");
        }
        let b_end = fake_counts(&backend).dump_table_calls;
        assert_eq!(
            b_end - b_start,
            per_round * 3,
            "override 返回 None 时也不缓存"
        );
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn reverse_map_cache_benchmark_uncached_vs_cached_20_rounds() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = new_fake_backend("rm_bench");
        let n = 2000usize;
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            for i in 0..n {
                d.contacts.push(contact_row(
                    (i + 1) as i64,
                    &format!("wxid_bench_{i:04}"),
                    "",
                    &format!("基准联系人{i}"),
                    "",
                ));
            }
        }
        set_fake_token(&backend, "contact.db", Some("rm-bench-tok-v1"));
        let svc = make_service(backend.clone());

        let reference = ReverseMap::build_uncached(&svc).expect("基准未缓存构建");
        assert_eq!(reference.contact_count(), n);
        let warm = ReverseMap::build(&svc).expect("缓存预热 build");
        assert_reverse_fields_eq(&warm, &reference);

        let mut uncached_times: Vec<Duration> = Vec::with_capacity(20);
        let mut cached_times: Vec<Duration> = Vec::with_capacity(20);
        let dumps_before = fake_counts(&backend).dump_table_calls;
        for round in 0..20 {
            for want_uncached in if round % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                if want_uncached {
                    let t0 = Instant::now();
                    let rm = ReverseMap::build_uncached(black_box(&svc)).expect("计时未缓存 build");
                    let dt = t0.elapsed();
                    black_box(rm.contact_count());
                    uncached_times.push(dt);
                } else {
                    let t0 = Instant::now();
                    let rm = ReverseMap::build(black_box(&svc)).expect("计时缓存 build");
                    let dt = t0.elapsed();
                    black_box(rm.contact_count());
                    cached_times.push(dt);
                }
            }
        }
        let dumps_during = fake_counts(&backend).dump_table_calls - dumps_before;
        assert_eq!(
            dumps_during, 20,
            "20 轮计时中 DumpTable 只来自 20 次未缓存 build_uncached，缓存 build 全部命中零拉取"
        );

        uncached_times.sort_unstable();
        cached_times.sort_unstable();
        let min_u = uncached_times.first().copied().unwrap_or_default();
        let min_c = cached_times.first().copied().unwrap_or_default();
        let med_u = uncached_times[uncached_times.len() / 2];
        let med_c = cached_times[cached_times.len() / 2];
        println!(
            "ReverseMap 20 轮交替实测：build_uncached 最小={min_u:?} 中位数={med_u:?} | 缓存 build 最小={min_c:?} 中位数={med_c:?} | 中位数加速比={:.2}x",
            med_u.as_secs_f64() / med_c.as_secs_f64().max(1e-9)
        );

        let final_cached = ReverseMap::build(&svc).expect("最终缓存 build");
        assert_reverse_fields_eq(&final_cached, &reference);
    }

    #[test]
    fn discover_sessions_cache_hits_and_token_invalidation() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = rich_fake_backend("ds_main");
        let svc = make_service(backend.clone());

        // 先验证对照未缓存结果本身覆盖了平局、跨分片合并、群名解析、孤儿表与失败库。
        let uncached_ref =
            discover_sessions_uncached(&svc, 50, false).expect("未缓存会话发现应成功");
        assert_last_time_desc(&uncached_ref.sessions);
        assert_eq!(
            uncached_ref.tables_scanned, 11,
            "db0 8 张有效 Msg_ 表 + db1 3 张，失败库不计入"
        );
        assert_eq!(uncached_ref.resolved, 9, "2 张孤儿 Msg_ 表无法反查");
        assert_eq!(uncached_ref.failed_dbs, vec!["message_2.db".to_string()]);
        assert!(uncached_ref.closed_dbs.is_empty());
        assert_eq!(
            uncached_ref.sessions.len(),
            6,
            "include_empty=false 过滤空表会话"
        );
        assert_eq!(
            uncached_ref
                .sessions
                .iter()
                .filter(|s| s.last_time == 1_700_000_600)
                .count(),
            3,
            "测试数据必须包含同 last_time 平局会话"
        );
        let alpha_ref = find_session(&uncached_ref, "wxid_alpha");
        assert_eq!(alpha_ref.last_time, 1_700_000_800);
        assert_eq!(alpha_ref.last_id, 22);
        assert_eq!(alpha_ref.total, 7);
        assert_eq!(alpha_ref.display, "Alpha备注");
        assert_eq!(alpha_ref.dbs.len(), 2);
        assert_eq!(
            find_session(&uncached_ref, "90000000001@chatroom").display,
            "成员甲、成员乙（群聊）",
            "未命名群应已通过 contact.db 成员表解析出回退群名"
        );

        let c0 = fake_counts(&backend);
        let first = discover_sessions(&svc, 50, false).expect("第 1 次 discover_sessions");
        let c1 = fake_counts(&backend);
        assert_eq!(
            c1.agg_sql_batches - c0.agg_sql_batches,
            1,
            "首次调用执行一次聚合批"
        );
        assert_eq!(
            c1.list_sql_batches - c0.list_sql_batches,
            1,
            "首次调用列表一次表名"
        );
        assert_last_time_desc(&first.sessions);
        assert_discovery_fields_eq(&first, &uncached_ref);

        for _ in 0..4 {
            let d = discover_sessions(&svc, 50, false).expect("缓存命中 discover_sessions");
            assert_last_time_desc(&d.sessions);
            assert_eq!(
                discovery_exact(&d),
                discovery_exact(&first),
                "缓存命中应固定返回同一个合法实例"
            );
            assert_discovery_fields_eq(&d, &uncached_ref);
        }
        let c5 = fake_counts(&backend);
        assert_eq!(
            c5.agg_sql_batches - c0.agg_sql_batches,
            1,
            "连续 5 次调用聚合 SQL 批只执行 1 次"
        );
        assert_eq!(
            c5.sql_batch_calls, c1.sql_batch_calls,
            "缓存命中不应再触发任何 sql_batch（含 resolve_unnamed_chatrooms）"
        );
        assert_eq!(c5.list_sql_batches, c1.list_sql_batches);
        assert_eq!(c5.dump_table_calls, c1.dump_table_calls);
        assert!(c5.discover_calls > c0.discover_calls);

        // 只改 message_1.db 的数据与令牌（contact.db 令牌不动）→ 下次立即重算并返回新数据。
        let beta_table = crate::session::table_of("wxid_beta");
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tables) = d.db_tables.get_mut("message_1.db") {
                tables.push(beta_table.clone());
            }
            put_stat(&mut d, "message_1.db", &beta_table, (1_900_000_000, 77, 12));
        }
        set_fake_token(&backend, "message_1.db", Some("ds-main-msg1-v2"));
        let updated = discover_sessions(&svc, 50, false).expect("消息分片令牌变化后重算");
        let c_upd = fake_counts(&backend);
        assert_eq!(
            c_upd.agg_sql_batches - c5.agg_sql_batches,
            1,
            "改变任一依赖消息分片 token 后下次必须立即重算"
        );
        assert_eq!(
            c_upd.dump_table_calls, c5.dump_table_calls,
            "contact.db 令牌未变时 ReverseMap 自身缓存仍应命中"
        );
        assert_eq!(updated.sessions[0].username, "wxid_beta");
        assert_eq!(updated.sessions[0].last_time, 1_900_000_000);
        assert_eq!(updated.sessions[0].last_id, 77);
        assert_eq!(updated.sessions[0].total, 20);
        let ref_after_msg = discover_sessions_uncached(&svc, 50, false).expect("变更后未缓存对照");
        assert_discovery_fields_eq(&updated, &ref_after_msg);

        // 改 contact.db 的联系人备注与群成员备注并改 contact.db 令牌 → 联系人显示与群回退名同步刷新。
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            for row in &mut d.contacts {
                if row[1] == "wxid_alpha" {
                    row[4] = "Alpha新备注".to_string();
                }
            }
            if let Some(first_member) = d.chatroom_members.first_mut() {
                first_member[3] = "甲新备注".to_string();
            }
        }
        set_fake_token(&backend, "contact.db", Some("ds-main-contact-v2"));
        let c_before_upd2 = fake_counts(&backend);
        let updated2 = discover_sessions(&svc, 50, false).expect("contact.db 令牌变化后重算");
        let c_upd2 = fake_counts(&backend);
        assert_eq!(
            c_upd2.agg_sql_batches - c_before_upd2.agg_sql_batches,
            1,
            "改变 contact.db token 后下次必须立即重算"
        );
        assert_eq!(find_session(&updated2, "wxid_alpha").display, "Alpha新备注");
        assert_eq!(
            find_session(&updated2, "90000000001@chatroom").display,
            "甲新备注、成员乙（群聊）"
        );
        let ref_after_contact =
            discover_sessions_uncached(&svc, 50, false).expect("联系人变更后未缓存对照");
        assert_discovery_fields_eq(&updated2, &ref_after_contact);
    }

    #[test]
    fn discover_sessions_cache_keys_distinguish_limit_and_include_empty() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = rich_fake_backend("ds_params");
        let svc = make_service(backend.clone());
        let combos = [(2usize, false), (50, false), (50, true), (3, true)];
        let agg0 = fake_counts(&backend).agg_sql_batches;

        let mut first_results: Vec<(usize, bool, Discovery)> = Vec::new();
        for (idx, &(limit, include_empty)) in combos.iter().enumerate() {
            let d = discover_sessions(&svc, limit, include_empty).expect("不同参数首次发现");
            assert_last_time_desc(&d.sessions);
            match (limit, include_empty) {
                (2, false) => {
                    assert_eq!(d.sessions.len(), 2);
                    assert!(d.sessions.iter().all(|s| s.total > 0));
                }
                (50, false) => {
                    assert_eq!(d.sessions.len(), 6);
                    assert!(d.sessions.iter().all(|s| s.total > 0));
                }
                (50, true) => {
                    assert_eq!(d.sessions.len(), 7);
                    assert_eq!(find_session(&d, "wxid_empty").total, 0);
                }
                (3, true) => assert_eq!(d.sessions.len(), 3),
                _ => unreachable!("测试组合表固定"),
            }
            assert_eq!(
                fake_counts(&backend).agg_sql_batches - agg0,
                idx + 1,
                "不同 (limit, include_empty) 参数组合不得串缓存命中"
            );
            first_results.push((limit, include_empty, d));
        }

        // 逆序重放相同参数：应全部精确命中各自第一次的实例，聚合次数不再增加。
        for (limit, ie, expected) in first_results.iter().rev() {
            let got = discover_sessions(&svc, *limit, *ie).expect("重放参数应命中缓存");
            assert_eq!(discovery_exact(&got), discovery_exact(expected));
        }
        assert_eq!(
            fake_counts(&backend).agg_sql_batches - agg0,
            combos.len(),
            "4 组不同参数重放均命中各自缓存，总聚合次数仍为 4"
        );

        // limit=50 不截断平局组，直接与未缓存做规范化全等；小 limit 截在平局组中间时，
        // 哪些平局会话排前本就随机，改按全量未缓存逐条核对字段值并断言数量与排序。
        let full_uncached = discover_sessions_uncached(&svc, 50, true).expect("全量未缓存对照");
        for (limit, ie, expected) in &first_results {
            let want_len = (*limit).min(if *ie { 7 } else { 6 });
            assert_eq!(expected.sessions.len(), want_len);
            assert_last_time_desc(&expected.sessions);
            for s in &expected.sessions {
                let full_s = find_session(&full_uncached, &s.username);
                assert_eq!(
                    session_tuple_sorted(s),
                    session_tuple_sorted(full_s),
                    "返回的每条会话字段值必须与未缓存全量一致"
                );
            }
            if *limit >= 50 {
                let uncached =
                    discover_sessions_uncached(&svc, *limit, *ie).expect("参数对照未缓存");
                assert_discovery_fields_eq(expected, &uncached);
            }
        }
    }

    #[test]
    fn discover_sessions_without_tokens_never_caches() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        // Part A：完全不 override source_snapshot_token 的后端（默认方法返回 None）。
        let backend_a = rich_fake_backend("ds_default_none");
        let svc_a = make_service(Arc::new(NoTokenBackend {
            inner: backend_a.clone(),
        }));
        let before_a = fake_counts(&backend_a);
        let mut results_a = Vec::new();
        for _ in 0..3 {
            results_a.push(discover_sessions(&svc_a, 50, false).expect("默认 None 令牌发现"));
        }
        let after_a = fake_counts(&backend_a);
        assert_eq!(
            after_a.agg_sql_batches - before_a.agg_sql_batches,
            3,
            "token None 时 discover_sessions 每次真实重算"
        );
        assert_eq!(
            after_a.dump_table_calls - before_a.dump_table_calls,
            3,
            "token None 时 ReverseMap 每次也真实重算"
        );
        assert_eq!(after_a.discover_calls - before_a.discover_calls, 3);
        let ref_a = discover_sessions_uncached(&svc_a, 50, false).expect("未缓存对照 A");
        for d in &results_a {
            assert_last_time_desc(&d.sessions);
            assert_discovery_fields_eq(d, &ref_a);
        }

        // Part B：contact.db 有令牌但某一个参与聚合的消息分片 token=None，也必须整体放弃缓存。
        reset_discover_caches();
        let backend_b = rich_fake_backend("ds_partial_none");
        set_fake_token(&backend_b, "message_1.db", None);
        let svc_b = make_service(backend_b.clone());
        let before_b = fake_counts(&backend_b);
        let mut results_b = Vec::new();
        for _ in 0..3 {
            results_b.push(discover_sessions(&svc_b, 50, false).expect("部分 None 令牌发现"));
        }
        let after_b = fake_counts(&backend_b);
        assert_eq!(
            after_b.agg_sql_batches - before_b.agg_sql_batches,
            3,
            "任一参与聚合消息分片 token=None 时都不缓存"
        );
        assert_eq!(
            after_b.dump_table_calls - before_b.dump_table_calls,
            1,
            "contact.db 令牌仍为 Some 时 ReverseMap 独立缓存不受影响"
        );
        let ref_b = discover_sessions_uncached(&svc_b, 50, false).expect("未缓存对照 B");
        for d in &results_b {
            assert_last_time_desc(&d.sessions);
            assert_eq!(find_session(d, "wxid_alpha").total, 7);
            assert_discovery_fields_eq(d, &ref_b);
        }
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn discover_sessions_cache_benchmark_uncached_vs_cached_20_rounds() {
        let _guard = lock_cache_tests();
        reset_discover_caches();

        let backend = new_fake_backend("ds_bench");
        let shard_names = ["message_0.db", "message_1.db", "message_2.db"];
        let t_of = |u: &str| crate::session::table_of(u);
        {
            let mut d = backend.data.lock().unwrap_or_else(|p| p.into_inner());
            d.discover_dbs = vec![
                "message_2.db".into(),
                "contact.db".into(),
                "message_0.db".into(),
                "message_1.db".into(),
            ];
            for i in 0..600usize {
                let is_room = i % 150 == 0;
                let username = if is_room {
                    format!("benchroom{i}@chatroom")
                } else {
                    format!("wxid_bench_u{i:04}")
                };
                let nick = if is_room {
                    String::new()
                } else {
                    format!("基准用户{i}")
                };
                d.contacts
                    .push(contact_row((i + 1) as i64, &username, "", &nick, ""));
                if is_room {
                    d.chatroom_members.push(vec![
                        username.clone(),
                        format!("wxid_member_a_{i}"),
                        format!("成员甲{i}"),
                        String::new(),
                        String::new(),
                    ]);
                    d.chatroom_members.push(vec![
                        username.clone(),
                        format!("wxid_member_b_{i}"),
                        format!("成员乙{i}"),
                        String::new(),
                        String::new(),
                    ]);
                }
                // 三个分片都有同名表：每分片偏移 0/10/20，保证每张表最大 last_time 唯一落在分片 2，
                // 跨分片合并后的 last_id 与字段值确定；同余基数制造大量跨表同 last_time 平局。
                let room_rank = (i / 150) as i64;
                let base_time = if is_room {
                    1_900_000_000 + (4 - room_rank) * 100
                } else {
                    1_800_000_000 + ((i as i64) % 400) * 50
                };
                let table = t_of(&username);
                for (shard_idx, db) in shard_names.iter().enumerate() {
                    let offset = (shard_idx as i64) * 10;
                    d.db_tables
                        .entry((*db).to_string())
                        .or_default()
                        .push(table.clone());
                    put_stat(
                        &mut d,
                        db,
                        &table,
                        (
                            base_time + offset,
                            1000 + offset + i as i64,
                            10 + i as i64 + shard_idx as i64,
                        ),
                    );
                }
            }
        }
        for db in ["contact.db", "message_0.db", "message_1.db", "message_2.db"] {
            set_fake_token(&backend, db, Some(&format!("ds-bench-tok-{db}")));
        }
        let svc = make_service(backend.clone());

        let reference =
            discover_sessions_uncached(&svc, 100, false).expect("基准未缓存 discover_sessions");
        let warm = discover_sessions(&svc, 100, false).expect("缓存预热 discover_sessions");
        assert_discovery_fields_eq(&warm, &reference);
        assert_last_time_desc(&warm.sessions);
        assert_eq!(warm.sessions.len(), 100);
        assert!(reference.tables_scanned >= 1800);

        let agg_start = fake_counts(&backend).agg_sql_batches;
        let mut uncached_times: Vec<Duration> = Vec::with_capacity(20);
        let mut cached_times: Vec<Duration> = Vec::with_capacity(20);
        for round in 0..20 {
            for want_uncached in if round % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                if want_uncached {
                    let t0 = Instant::now();
                    let d = discover_sessions_uncached(
                        black_box(&svc),
                        black_box(100usize),
                        black_box(false),
                    )
                    .expect("计时未缓存 discover_sessions");
                    let dt = t0.elapsed();
                    black_box(d.sessions.len());
                    uncached_times.push(dt);
                } else {
                    let t0 = Instant::now();
                    let d =
                        discover_sessions(black_box(&svc), black_box(100usize), black_box(false))
                            .expect("计时缓存 discover_sessions");
                    let dt = t0.elapsed();
                    black_box(d.sessions.len());
                    cached_times.push(dt);
                }
            }
        }
        assert_eq!(
            fake_counts(&backend).agg_sql_batches - agg_start,
            20,
            "20 轮计时中聚合 SQL 批只来自 20 次未缓存调用，缓存命中零聚合"
        );

        uncached_times.sort_unstable();
        cached_times.sort_unstable();
        let min_u = uncached_times.first().copied().unwrap_or_default();
        let min_c = cached_times.first().copied().unwrap_or_default();
        let med_u = uncached_times[uncached_times.len() / 2];
        let med_c = cached_times[cached_times.len() / 2];
        println!(
            "discover_sessions 20 轮交替实测：discover_sessions_uncached 最小={min_u:?} 中位数={med_u:?} | 缓存 discover_sessions 最小={min_c:?} 中位数={med_c:?} | 中位数加速比={:.2}x",
            med_u.as_secs_f64() / med_c.as_secs_f64().max(1e-9)
        );

        let final_cached = discover_sessions(&svc, 100, false).expect("最终缓存 discover_sessions");
        assert_last_time_desc(&final_cached.sessions);
        assert_discovery_fields_eq(&final_cached, &reference);
    }
}
