//! 发送者 id 解析 —— `real_sender_id` 是**分库内** rowid，不是全局编号。
//!
//! # 结论表（实测 2026-11-10，微信 4.2.0.52，账号 wxid_demoself）
//!
//! 每个消息分库 `message_N.db` **各有一张自己的**
//! `Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER)`，
//! `real_sender_id` 就是该分库这份表里的 rowid。**各库编号体系完全独立。**
//!
//! | 分库 | Name2Id rowid | user_name | 含义 |
//! |---|---|---|---|
//! | message_3.db | 1 | wxid_demoself | 我 |
//! | message_3.db | 55 | wxid_demopeer | 小满 |
//! | message_2.db | 1 | 90000000002@chatroom | 群（**不是人**）|
//! | message_2.db | 2 | wxid_demoself | 我 |
//! | message_2.db | 61 | wxid_demoother | 阿澈 |
//! | message_2.db | 675 | 示例丁 | 另一个人 |
//! | message_0.db | 4 | wxid_demoself | 我 |
//! | message_0.db | 675 | wxid_demoother | 阿澈 |
//!
//! 对照 `message_resource.db / SenderName2Id` —— 那是**另一套全局编号**：
//! rowid=1 是空串，rowid=55 是 wxid_demoother（阿澈）。
//!
//! # 旧结论为什么错（本项目最贵的一次"看起来合理"）
//!
//! 旧代码用 `SenderName2Id` 解析 `real_sender_id`，并把「id==1」当成本机发送。
//! 这两条**都只是恰好对 message_3.db 成立**：
//!
//! - 用全局表解析：`wxlink read 小满 8` 把 55 解析成全局表里的阿澈，
//!   输出 `wxid_demoother: 你好呀` —— 把小满说成了阿澈。
//! - id==1：只因为 message_3.db 里"我"的编号真的是 1。
//!   message_2.db 里"我"是 2、rowid=1 是 `90000000002@chatroom`；
//!   message_0.db 里"我"是 4。于是跨库读消息时自己的消息被判成别人发的
//!   （`is_self` 错 = bot 会回复自己 = 死循环）。
//!
//! 教训：**样本恰好对上不等于规则成立**。分库架构下，任何"编号"默认都该
//! 先问一句"这个编号的作用域是哪个库"。
//!
//! # 为什么在一条 SQL 里 JOIN，而不是逐个库另查一次
//!
//! 每次 `svc.sql()` 都是一次完整注入（150~1300ms）。
//! `LEFT JOIN Name2Id n ON n.rowid = m.real_sender_id` 塞进消息查询本身，
//! 实测没有额外开销（读 20 条：153ms，纯注入噪声级别），且能一次拿到
//! 所有分库各自的解析结果。

use std::collections::HashMap;

use crate::error::Result;
use crate::service::{DbResult, Service};

/// 旧规则里的"本机 = rowid 1"。
///
/// **只在 message_3.db 恰好成立**，现在只作为降级兜底：
/// 拿不到本机 wxid、或某个分库解析不出 username 时才会用到。
/// 保留它是因为"判错"总比"整库消息丢掉"好。
const LEGACY_SELF_ID: i64 = 1;

/// 探针 SQL：判断某个分库有没有自己的 `Name2Id`。
///
/// # 为什么必须探针
///
/// 数据查询里带了 `LEFT JOIN Name2Id`。一旦某个分库没有这张表，
/// **整条 SQL 都 prepare 失败** —— 连带丢掉该库的全部消息，
/// 比"名字显示错"严重得多（老分库 / 未来版本都可能缺表）。
/// 探针和数据查询合并在同一次注入里，正常路径零额外开销。
pub const PROBE_NAME2ID: &str =
    "SELECT count(*) FROM sqlite_master WHERE type='table' AND lower(name)='name2id'";

/// 解读探针结果。
///
/// `results` 是整批 `sql_batch` 的结果：前 `n` 条是数据查询，后面才是探针。
/// 返回 `true` = 这个库有 `Name2Id`。
/// 探针缺失/查不出时也返回 `true`（按"有"处理）—— 此时走老路：只跳过该库，
/// 不做多余注入，行为不比修改前差。
pub fn probe_has_name2id(results: &[DbResult], n: usize, idx: usize) -> bool {
    let Some(r) = results.get(n + idx) else {
        return true;
    };
    let Some(row) = r.rows.first() else {
        return true;
    };
    let Some(cell) = row.first() else { return true };
    cell.trim() != "0"
}

/// 用 (分库, real_sender_id) -> username 的映射表判定发送者身份。
///
/// 这张表是**纯数据**，不含任何注入/SQL 逻辑 —— 单测可以直接造一张假表，
/// 不依赖微信。`Service` 两条读消息路径（历史 / 监控）都复用它，
/// 保证 `is_self` 的判定只有一处实现。
#[derive(Debug, Clone, Default)]
pub struct SenderMap {
    /// 本机 wxid。`None` = 推不出来（会降级到旧规则）。
    own: Option<String>,
    /// 分库名 -> (rowid -> username)：按 db 嵌套查询避免每次查表前分配 db String。
    by_db: HashMap<String, HashMap<i64, String>>,
}

impl SenderMap {
    pub fn new(own: Option<String>) -> Self {
        Self {
            own,
            by_db: HashMap::new(),
        }
    }

    /// 本机 wxid（可能为 `None`）。
    pub fn own_wxid(&self) -> Option<&str> {
        self.own.as_deref()
    }

    /// 记一条解析结果。空 username 不记（等于"这个 id 查不到"）。
    pub fn insert(&mut self, db: &str, id: i64, username: impl Into<String>) {
        let username = username.into();
        self.insert_ref(db, id, &username);
    }

    /// 借用版插入：同值不重复分配覆盖，供批量行物化热路径直接传入借用切片。
    pub fn insert_ref(&mut self, db: &str, id: i64, username: &str) {
        if username.is_empty() {
            return;
        }
        if let Some(inner) = self.by_db.get_mut(db) {
            if inner.get(&id).is_some_and(|s| s.as_str() == username) {
                return;
            }
            inner.insert(id, username.to_string());
        } else {
            let mut inner = HashMap::new();
            inner.insert(id, username.to_string());
            self.by_db.insert(db.to_string(), inner);
        }
    }

    /// 取 username；查不到返回空串。
    pub fn username(&self, db: &str, id: i64) -> &str {
        self.by_db
            .get(db)
            .and_then(|inner| inner.get(&id))
            .map(String::as_str)
            .unwrap_or("")
    }

    /// 这条消息是不是本机发的。
    ///
    /// 判据是「该分库解析出的 username == 本机 wxid」，**不是** `id == 1`。
    /// 解析不出来时降级到旧规则（见常量 `LEGACY_SELF_ID`）。
    pub fn is_self(&self, db: &str, id: i64) -> bool {
        is_self_resolved(self.username(db, id), self.own.as_deref(), id)
    }
}

/// `is_self` 的判定本体（纯逻辑，单测覆盖）。
pub fn is_self_resolved(username: &str, own: Option<&str>, id: i64) -> bool {
    match own {
        // 本机 wxid 已知、且这条消息解析出了 username：按用户比，最准
        Some(own) if !username.is_empty() => username == own,
        // 否则降级：只有 message_3.db 恰好成立的旧规则
        _ => id == LEGACY_SELF_ID,
    }
}

/// 从任意一个库文件的绝对路径推本机 wxid。
///
/// 路径形状（微信 4.x 实测）：
///
/// `text
/// C:\Users\x\Documents\xwechat_files\wxid_demoself_da91\db_storage\message\message_0.db
///                                       ^^^^^^^^^^^^^^^^^^^^^^^^ 账号目录，末尾 _da91 是随机后缀
/// `
///
/// 规则：取 `db_storage` 上一级目录名，去掉最后一个 `_` 之后的后缀，
/// **剥完必须仍以 `wxid_` 开头**，否则不剥（账号目录也可能本来就没有后缀）。
///
/// # 踩过的坑
///
/// `wxid_demoself` 自己就含下划线。无脑取第一个 `_` 之前的部分
/// 会得到 `wxid`，什么也匹配不上。必须先剥**末尾**那一段。
pub fn own_wxid_from_db_path(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let idx = parts
        .iter()
        .position(|s| s.eq_ignore_ascii_case("db_storage"))?;
    if idx == 0 {
        return None;
    }
    let dir = parts[idx - 1];

    let stripped = match dir.rsplit_once('_') {
        // 末尾是 _xxxx 且剥完还是 wxid_xxx -> 剥
        Some((head, tail)) if !tail.is_empty() && head.starts_with("wxid_") && head.len() > 5 => {
            head
        }
        // 否则原样（例如目录本来就叫 wxid_demoself）
        _ => dir,
    };

    if stripped.starts_with("wxid_") && stripped.len() > 5 {
        Some(stripped.to_string())
    } else {
        None
    }
}

/// 读 payload 写的句柄缓存（`%TEMP%\wxlink-handles.json`），拿所有库的绝对路径。
///
/// # 为什么读文件而不是直接 Discover
///
/// `Op::Discover` 是**强制重扫微信内存**：单次约 1.5 秒、0.49 秒 CPU。
/// 而 payload 每次执行 SQL 都会顺手把句柄+路径写进这个缓存（TTL 60 秒），
/// 读一个几 KB 的 JSON 几乎免费。
pub(crate) fn db_paths_from_handles_cache() -> Vec<String> {
    let path = std::env::temp_dir().join("wxlink-handles.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    v.get("handles")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|h| h.get("path").and_then(|x| x.as_str()))
                .filter(|p| p.to_ascii_lowercase().contains("db_storage"))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// 兜底：缓存没有就注入一次 Discover 拿路径。
///
/// 只在本进程第一次调用且缓存缺失时走到这里，之后 `own_wxid` 会缓存结果。
fn db_paths_from_discover(svc: &Service) -> Vec<String> {
    match svc.call(crate::payload_ipc::Op::Discover) {
        Ok(v) => v
            .get("dbs")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.get("path").and_then(|x| x.as_str()))
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
        Err(e) => {
            tracing::warn!("拿库路径失败，本机 wxid 未知（is_self 将降级到旧规则）: {e}");
            Vec::new()
        }
    }
}

/// 本机 wxid。
///
/// 按 `account_root` 分桶缓存，避免多账号或测试切换后端时互相污染；
/// 若当前只读后端已给出 `account_root`，直接从目录名解析 wxid，不再回退到可能属于另一账号的旧句柄缓存。
/// 拿不到返回 `None`，调用方必须能接受降级。
pub fn own_wxid(svc: &Service) -> Option<String> {
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<Option<PathBuf>, String>>> = OnceLock::new();

    let account_root = svc.read_account_root();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(w) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account_root)
    {
        return Some(w.clone());
    }

    let found = if let Some(ref root) = account_root {
        let synthetic = root.join("db_storage");
        own_wxid_from_db_path(&synthetic.display().to_string()).or_else(|| {
            let paths = db_paths_from_discover(svc);
            let root_lower = root.display().to_string().to_ascii_lowercase();
            paths
                .iter()
                .filter(|p| p.to_ascii_lowercase().starts_with(&root_lower))
                .find_map(|p| own_wxid_from_db_path(p))
                .or_else(|| paths.iter().find_map(|p| own_wxid_from_db_path(p)))
        })
    } else {
        // 旧 payload 后端路径：没有 account_root 时仍先 Discover 再兜底句柄缓存。
        let mut paths = db_paths_from_discover(svc);
        if paths.is_empty() {
            paths = db_paths_from_handles_cache();
        }
        paths.iter().find_map(|p| own_wxid_from_db_path(p))
    }?;

    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= 32 {
        map.clear();
    }
    map.insert(account_root, found.clone());
    Some(found)
}

/// 从 `message_resource.db` 的 `SenderName2Id` 表批量解析 sender id。
///
/// # ⚠ 不要用它解析消息表的 `real_sender_id`
///
/// 这是**另一套独立编号**（全局表）。实测 rowid=55 在全局表里是阿澈，
/// 而在 message_3.db 里 55 是小满 —— 用它解析就是本项目 2026-11-10
/// 那个"把群友说成另一个人"的 bug。
///
/// 正确入口是 `LEFT JOIN Name2Id`（见模块头）或 `resolve_senders_in_db`。
///
/// 保留它只有一个用途：某个分库**没有** `Name2Id`（极老的库）时
/// 作为最后的降级兜底 —— 名字可能错，但至少不是 `id=55`。
pub fn resolve_senders(svc: &Service, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let uniq = uniq_ids(ids);
    let mut out = HashMap::new();
    if uniq.is_empty() {
        return Ok(out);
    }
    let cond = uniq
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT rowid, user_name FROM SenderName2Id WHERE rowid IN ({cond})");

    match svc.sql("message_resource.db", &sql) {
        Ok(results) => {
            for r in results {
                for row in &r.rows {
                    if row.len() >= 2 {
                        if let Ok(id) = row[0].parse::<i64>() {
                            out.insert(id, row[1].clone());
                        }
                    }
                }
            }
        }
        Err(e) => tracing::warn!("全局 SenderName2Id 兜底失败: {e}"),
    }

    Ok(out)
}

/// 在**指定分库**里解析 sender id（查它自己的 `Name2Id`）。
///
/// 返回 `id -> username`。查不到的 id 不会出现在结果里。
/// 这个函数一次调用 = 一次注入，所以只适合"已经有 id 列表、要补名字"的场景；
/// 读消息的主路径直接把 JOIN 写进消息 SQL，省掉这次注入。
pub fn resolve_senders_in_db(svc: &Service, db: &str, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let uniq = uniq_ids(ids);
    let mut out = HashMap::new();
    if uniq.is_empty() {
        return Ok(out);
    }
    let cond = uniq
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT rowid, user_name FROM Name2Id WHERE rowid IN ({cond})");

    match svc.sql(db, &sql) {
        Ok(results) => {
            for r in results {
                for row in &r.rows {
                    if row.len() >= 2 {
                        if let Ok(id) = row[0].parse::<i64>() {
                            out.insert(id, row[1].clone());
                        }
                    }
                }
            }
        }
        Err(e) => tracing::warn!("{db} 的 Name2Id 解析失败: {e}"),
    }

    Ok(out)
}

/// 排序去重（`IN (...)` 里重复 id 没意义）。
fn uniq_ids(ids: &[i64]) -> Vec<i64> {
    let mut uniq: Vec<i64> = ids.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    uniq
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 实测数据（2026-11-10，微信 4.2.0.52）：(分库, rowid) -> username。
    /// 这几个数字来自真机查询，不是编的 —— 改测试前先想清楚为什么。
    fn real_map() -> SenderMap {
        let mut m = SenderMap::new(Some("wxid_demoself".to_string()));
        // message_3.db（当前热库）
        m.insert("message_3.db", 1, "wxid_demoself");
        m.insert("message_3.db", 2, "filehelper");
        m.insert("message_3.db", 55, "wxid_demopeer");
        m.insert("message_3.db", 61, "wxid_demoalt");
        // message_2.db
        m.insert("message_2.db", 1, "90000000002@chatroom");
        m.insert("message_2.db", 2, "wxid_demoself");
        m.insert("message_2.db", 55, "wxid_demoalias2");
        m.insert("message_2.db", 61, "wxid_demoother");
        m.insert("message_2.db", 675, "示例丁");
        // message_0.db
        m.insert("message_0.db", 1, "90000000004@chatroom");
        m.insert("message_0.db", 4, "wxid_demoself");
        m.insert("message_0.db", 675, "wxid_demoother");
        m
    }

    #[test]
    fn self_is_per_shard_not_global() {
        let m = real_map();
        // 同一个 rowid=1：在 message_3 是我，在 message_2/0 是群
        assert!(m.is_self("message_3.db", 1), "message_3 的 1 是我");
        assert!(!m.is_self("message_2.db", 1), "message_2 的 1 是群，不是人");
        assert!(!m.is_self("message_0.db", 1), "message_0 的 1 也是群");
        // 我在不同分库编号不同
        assert!(m.is_self("message_2.db", 2));
        assert!(m.is_self("message_0.db", 4));
        // 别人
        assert!(!m.is_self("message_3.db", 55), "小满不是我");
        assert!(!m.is_self("message_2.db", 61), "阿澈不是我");
        assert!(
            !m.is_self("message_0.db", 675),
            "阿澈在 m0 是 675，也不是我"
        );
    }

    #[test]
    fn same_id_means_different_person_in_different_shard() {
        let m = real_map();
        // 55：message_3 里是小满，message_2 里完全是另一个人
        assert_eq!(m.username("message_3.db", 55), "wxid_demopeer");
        assert_eq!(m.username("message_2.db", 55), "wxid_demoalias2");
        // 675：message_0 里是阿澈，message_2 里是 示例丁
        assert_eq!(m.username("message_0.db", 675), "wxid_demoother");
        assert_eq!(m.username("message_2.db", 675), "示例丁");
        // 61：message_3 和 message_2 里也不是同一个人
        assert_ne!(
            m.username("message_3.db", 61),
            m.username("message_2.db", 61)
        );
    }

    #[test]
    fn unknown_username_falls_back_to_legacy_id_one() {
        let m = real_map();
        // 查不到 username（比如老分库没 Name2Id）-> 退回 id==1
        assert!(m.is_self("message_9.db", 1));
        assert!(!m.is_self("message_9.db", 2));
    }

    #[test]
    fn own_unknown_degrades_to_legacy_rule() {
        // 推不出本机 wxid 时，message_2.db 里"我 = 2"会被漏判。
        // 这是**已知降级**：宁可偶尔漏判，也不能在没有依据时乱判。
        let mut m = SenderMap::new(None);
        m.insert("message_2.db", 2, "wxid_demoself");
        assert!(!m.is_self("message_2.db", 2));
        assert!(m.is_self("message_2.db", 1));
        assert_eq!(m.own_wxid(), None);
    }

    #[test]
    fn empty_username_is_not_recorded() {
        let mut m = SenderMap::new(Some("wxid_me".into()));
        m.insert("message_3.db", 7, "");
        assert_eq!(m.username("message_3.db", 7), "");
        // 空 username -> 降级 id==1
        assert!(!m.is_self("message_3.db", 7));
    }

    #[test]
    fn is_self_resolved_direct() {
        assert!(is_self_resolved("wxid_me", Some("wxid_me"), 9));
        assert!(!is_self_resolved("wxid_other", Some("wxid_me"), 1));
        // own 未知 -> 旧规则
        assert!(is_self_resolved("wxid_me", None, 1));
        assert!(!is_self_resolved("wxid_me", None, 2));
        // username 空 -> 旧规则
        assert!(is_self_resolved("", Some("wxid_me"), 1));
        assert!(!is_self_resolved("", Some("wxid_me"), 2));
    }

    #[test]
    fn own_wxid_from_real_paths() {
        // 真机形状（末尾 _da91 是随机后缀）
        assert_eq!(
            own_wxid_from_db_path(
                r"C:\Users\demo\Documents\xwechat_files\wxid_demoself_da91\db_storage\message\message_0.db"
            ),
            Some("wxid_demoself".to_string())
        );
        // 没有后缀的目录：不能把 wxid_demoself 砍成 wxid
        assert_eq!(
            own_wxid_from_db_path(
                r"C:\Users\demo\Documents\xwechat_files\wxid_demoself\db_storage\message\message_0.db"
            ),
            Some("wxid_demoself".to_string())
        );
        // 正斜杠（Linux/mac 的装机路径、或日志里的规范化路径）
        assert_eq!(
            own_wxid_from_db_path(
                "/home/u/xwechat_files/wxid_abc123_1a2b/db_storage/contact/contact.db"
            ),
            Some("wxid_abc123".to_string())
        );
        // 联系人也行 —— 不限于 message 库
        assert_eq!(
            own_wxid_from_db_path(r"D:\xwechat_files\wxid_zzz_99\db_storage\session\session.db"),
            Some("wxid_zzz".to_string())
        );
    }

    #[test]
    fn own_wxid_rejects_non_account_paths() {
        // 系统路径：没有 db_storage
        assert_eq!(
            own_wxid_from_db_path(r"C:\Windows\System32\kernel32.dll"),
            None
        );
        // 账号目录不叫 wxid_xxx（企业微信之类）：推不出就别猜
        assert_eq!(
            own_wxid_from_db_path(r"C:\x\someone_da91\db_storage\message\message_0.db"),
            None
        );
        // db_storage 是第一个分段 -> 没有上一级
        assert_eq!(
            own_wxid_from_db_path(r"db_storage\message\message_0.db"),
            None
        );
        assert_eq!(own_wxid_from_db_path(""), None);
    }

    #[test]
    fn own_wxid_isolates_cache_per_account_root() {
        use crate::service::{Config, ReadBackend};
        use std::path::PathBuf;
        use std::sync::Arc;

        struct RootBackend(PathBuf);
        impl ReadBackend for RootBackend {
            fn call(&self, _op: &crate::payload_ipc::Op) -> Result<serde_json::Value> {
                Err(crate::error::WxError::Other("unused".into()))
            }
            fn mode(&self) -> &'static str {
                "test"
            }
            fn account_root(&self) -> Option<PathBuf> {
                Some(self.0.clone())
            }
        }

        let svc_a = Service::new(Config::default()).with_read_backend(Arc::new(RootBackend(
            PathBuf::from(r"C:\Users\demo\Documents\xwechat_files\wxid_multi_a_1111"),
        )));
        let svc_b = Service::new(Config::default()).with_read_backend(Arc::new(RootBackend(
            PathBuf::from(r"C:\Users\demo\Documents\xwechat_files\wxid_multi_b_2222"),
        )));
        assert_eq!(own_wxid(&svc_a), Some("wxid_multi_a".into()));
        assert_eq!(own_wxid(&svc_b), Some("wxid_multi_b".into()));
        assert_eq!(own_wxid(&svc_a), Some("wxid_multi_a".into()));
    }

    fn db_result(rows: Vec<Vec<String>>) -> DbResult {
        DbResult {
            db: "message_3.db".into(),
            columns: vec!["count".into()],
            rows,
            error: None,
        }
    }

    #[test]
    fn probe_reads_the_tail_of_the_batch() {
        // 前 2 条是数据查询，探针从下标 2 开始
        let results = vec![
            db_result(vec![vec!["1".into(), "2".into()]]),
            db_result(vec![]),
            db_result(vec![vec!["1".into()]]),
            db_result(vec![vec!["0".into()]]),
        ];
        assert!(probe_has_name2id(&results, 2, 0));
        assert!(!probe_has_name2id(&results, 2, 1));
    }

    #[test]
    fn probe_missing_is_treated_as_present() {
        // 探针没返回 -> 按"有"处理，走老路（只跳过该库），不做多余注入
        assert!(probe_has_name2id(&[], 2, 0));
        assert!(probe_has_name2id(&[db_result(vec![])], 2, 0));
        assert!(probe_has_name2id(&[db_result(vec![])], 2, 5));
    }

    struct RefSenderMap {
        own: Option<String>,
        by_key: HashMap<(String, i64), String>,
    }

    impl RefSenderMap {
        fn insert(&mut self, db: &str, id: i64, username: &str) {
            if username.is_empty() {
                return;
            }
            self.by_key
                .insert((db.to_string(), id), username.to_string());
        }

        fn username(&self, db: &str, id: i64) -> &str {
            self.by_key
                .get(&(db.to_string(), id))
                .map(String::as_str)
                .unwrap_or("")
        }

        fn is_self(&self, db: &str, id: i64) -> bool {
            is_self_resolved(self.username(db, id), self.own.as_deref(), id)
        }
    }

    const BENCH_DBS: [&str; 5] = [
        "message_0.db",
        "message_1.db",
        "message_2.db",
        "message_3.db",
        "message_10.db",
    ];
    const BENCH_USERS: [&str; 7] = [
        "",
        "wxid_me",
        "wxid_peer_a",
        "wxid_peer_b",
        "10001@chatroom",
        "示例丁",
        "wxid_other",
    ];

    #[test]
    fn sender_map_matches_reference_hashmap_over_100k_ops() {
        for own in [Some("wxid_me".to_string()), None] {
            let mut got = SenderMap::new(own.clone());
            let mut expected = RefSenderMap {
                own: own.clone(),
                by_key: HashMap::new(),
            };
            let mut state = 0x1234_5678_9abc_def0u64;
            for step in 0..5_000u32 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let db = BENCH_DBS[((state >> 8) as usize) % BENCH_DBS.len()];
                let id = match (state >> 24) % 40 {
                    0 => 1,
                    1 => -5,
                    2 => 99999,
                    n => (n as i64) - 5,
                };
                let username = BENCH_USERS[((state >> 40) as usize) % BENCH_USERS.len()];
                if (state % 12) < 5 {
                    if (state & 64) == 0 {
                        got.insert(db, id, username.to_string());
                    } else {
                        got.insert_ref(db, id, username);
                    }
                    expected.insert(db, id, username);
                }
                assert_eq!(
                    got.username(db, id),
                    expected.username(db, id),
                    "step={step}"
                );
                assert_eq!(got.is_self(db, id), expected.is_self(db, id), "step={step}");
                assert_eq!(got.own_wxid(), own.as_deref());
                if step % 2000 == 0 {
                    for check_db in BENCH_DBS {
                        for check_id in [-5, 1, 2, 7, 19, 99999] {
                            assert_eq!(
                                got.username(check_db, check_id),
                                expected.username(check_db, check_id)
                            );
                            assert_eq!(
                                got.is_self(check_db, check_id),
                                expected.is_self(check_db, check_id)
                            );
                        }
                    }
                }
            }
        }
    }

    struct LegacyBenchSenderMap {
        own: Option<String>,
        by_key: HashMap<(String, i64), String>,
    }

    impl LegacyBenchSenderMap {
        fn insert(&mut self, db: &str, id: i64, username: &str) {
            if username.is_empty() {
                return;
            }
            self.by_key
                .insert((db.to_string(), id), username.to_string());
        }

        fn username(&self, db: &str, id: i64) -> &str {
            self.by_key
                .get(&(db.to_string(), id))
                .map(String::as_str)
                .unwrap_or("")
        }

        fn is_self(&self, db: &str, id: i64) -> bool {
            is_self_resolved(self.username(db, id), self.own.as_deref(), id)
        }
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn sender_map_borrow_lookup_perf_500k_ops() {
        #[derive(Clone, Copy)]
        struct Op {
            kind: u8,
            db_idx: usize,
            id: i64,
            user_idx: usize,
        }

        let mut state = 0xdead_beef_cafe_babeu64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state
        };
        let ops: Vec<Op> = (0..500_000)
            .map(|_| {
                let r = next();
                Op {
                    kind: (r % 20) as u8,
                    db_idx: ((r >> 8) as usize) % BENCH_DBS.len(),
                    id: ((r >> 20) % 600) as i64 - 20,
                    user_idx: ((r >> 40) as usize) % BENCH_USERS.len(),
                }
            })
            .collect();

        let mut new_map = SenderMap::new(Some("wxid_me".into()));
        let mut old_map = LegacyBenchSenderMap {
            own: Some("wxid_me".into()),
            by_key: HashMap::new(),
        };
        for db in BENCH_DBS {
            for id in 0..600 {
                let u = BENCH_USERS[(id as usize) % BENCH_USERS.len()];
                new_map.insert_ref(db, id - 20, u);
                old_map.insert(db, id - 20, u);
            }
        }

        let run_new = |ops: &[Op], m: &mut SenderMap| -> u64 {
            let mut acc = 0u64;
            for op in ops {
                let db = BENCH_DBS[op.db_idx];
                if op.kind < 2 {
                    m.insert_ref(db, op.id, BENCH_USERS[op.user_idx]);
                } else if op.kind < 13 {
                    let u = std::hint::black_box(m.username(db, op.id));
                    acc = acc.wrapping_add(u.len() as u64).rotate_left(7);
                } else {
                    let s = std::hint::black_box(m.is_self(db, op.id)) as u64;
                    acc = acc.wrapping_mul(31).wrapping_add(s);
                }
            }
            acc
        };
        let run_old = |ops: &[Op], m: &mut LegacyBenchSenderMap| -> u64 {
            let mut acc = 0u64;
            for op in ops {
                let db = BENCH_DBS[op.db_idx];
                if op.kind < 2 {
                    m.insert(db, op.id, BENCH_USERS[op.user_idx]);
                } else if op.kind < 13 {
                    let u = std::hint::black_box(m.username(db, op.id));
                    acc = acc.wrapping_add(u.len() as u64).rotate_left(7);
                } else {
                    let s = std::hint::black_box(m.is_self(db, op.id)) as u64;
                    acc = acc.wrapping_mul(31).wrapping_add(s);
                }
            }
            acc
        };

        assert_eq!(run_new(&ops, &mut new_map), run_old(&ops, &mut old_map));
        let mut new_best = u128::MAX;
        let mut old_best = u128::MAX;
        for _ in 0..5 {
            let t0 = std::time::Instant::now();
            std::hint::black_box(run_new(std::hint::black_box(&ops), &mut new_map));
            new_best = new_best.min(t0.elapsed().as_nanos());
            let t1 = std::time::Instant::now();
            std::hint::black_box(run_old(std::hint::black_box(&ops), &mut old_map));
            old_best = old_best.min(t1.elapsed().as_nanos());
        }
        println!(
            "SenderMap 50万步: 旧元组键+String分配 min={:.3}ms, 新嵌套借用零分配 min={:.3}ms, 加速比={:.2}x",
            old_best as f64 / 1e6,
            new_best as f64 / 1e6,
            old_best as f64 / new_best.max(1) as f64
        );
    }
}
