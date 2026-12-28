//! 会话缓存。
//!
//! # 为什么必须有
//!
//! 会话发现实测 **2.3 秒 / 5 次注入**。GUI 每次切会话、每次点刷新
//! 都重扫一次的话，用户体验是"每隔几秒卡 2 秒"。
//!
//! 所以 engine 侧缓存一份，30 秒内直接返回。
//!
//! # 为什么是 30 秒
//!
//! 权衡两头：
//!
//! - 太短（5 秒）：缓存形同虚设，用户连续操作时照样每次都扫
//! - 太长（5 分钟）：新消息来了会话列表不更新，看着像卡住了
//!
//! 30 秒是"人手动操作一轮"的量级。而且监视线程会主动报告有新消息，
//! 那条路径不走这个缓存（见 `invalidate_for`）。

use std::time::{Duration, Instant};

use wxlink_message::{ActiveSession, Discovery};

/// 缓存有效期。
pub const TTL: Duration = Duration::from_secs(30);

/// 缓存内容。
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub sessions: Vec<ActiveSession>,
    pub tables_scanned: usize,
    pub resolved: usize,
    pub failed_dbs: Vec<String>,
    pub closed_dbs: Vec<String>,
    /// 生成这份快照时请求的 limit 和 include_empty，用于判断是否能直接命中缓存
    pub req_limit: usize,
    pub include_empty: bool,
    /// 生成这份快照的时刻。
    pub at: Instant,
    /// 生成耗时（毫秒）—— 给 GUI 显示"2.3 秒"用
    pub cost_ms: u64,
}

/// 会话缓存。
#[derive(Debug, Default)]
pub struct SessionCache {
    snap: Option<Snapshot>,
}

impl SessionCache {
    pub fn new() -> Self {
        Self { snap: None }
    }

    /// 当前缓存是否还能用（供缓存基础测试调用）。
    #[cfg(test)]
    pub fn is_fresh(&self) -> bool {
        self.snap
            .as_ref()
            .map(|s| s.at.elapsed() < TTL)
            .unwrap_or(false)
    }

    /// 缓存未过期，且能完整覆盖本次请求的 `(limit, include_empty)` 条件。
    pub fn covers(&self, limit: usize, include_empty: bool) -> bool {
        let Some(s) = self.snap.as_ref() else {
            return false;
        };
        if s.at.elapsed() >= TTL {
            return false;
        }
        if include_empty && !s.include_empty {
            return false;
        }
        // 上次被 req_limit 截断、而本次要求更大的 limit，必须重扫
        if limit > s.req_limit && s.sessions.len() >= s.req_limit {
            return false;
        }
        true
    }

    /// 缓存年龄（秒）。没有缓存返回 None。
    pub fn age_secs(&self) -> Option<u64> {
        self.snap.as_ref().map(|s| s.at.elapsed().as_secs())
    }

    /// 当前快照。
    pub fn get(&self) -> Option<&Snapshot> {
        self.snap.as_ref()
    }

    /// 用一次扫描结果更新缓存（不限参数元数据时默认标记为全覆盖，供测试调用）。
    #[cfg(test)]
    pub fn store(&mut self, d: Discovery, cost_ms: u64) {
        self.store_with_meta(d, cost_ms, usize::MAX, true);
    }

    /// 用一次扫描结果更新缓存，并记录产生该快照的 `limit` 与 `include_empty`。
    pub fn store_with_meta(
        &mut self,
        d: Discovery,
        cost_ms: u64,
        req_limit: usize,
        include_empty: bool,
    ) {
        self.snap = Some(Snapshot {
            sessions: d.sessions,
            tables_scanned: d.tables_scanned,
            resolved: d.resolved,
            failed_dbs: d.failed_dbs,
            closed_dbs: d.closed_dbs,
            req_limit,
            include_empty,
            at: Instant::now(),
            cost_ms,
        });
    }

    /// 清掉缓存。
    ///
    /// 「强制刷新」走 refresh=true 绕过缓存；但「重新读取进程」明确要求作废旧缓存
    /// （例如微信重启后缓存里的表名可能整体失效），这种场景必须真正清空。
    pub fn clear(&mut self) {
        self.snap = None;
    }

    /// 把某个会话挪到最前面并更新它的时间戳。
    ///
    /// # 为什么要有这个
    ///
    /// 监视线程收到新消息时，那个会话的 `last_time` 变了。
    /// 如果不动缓存，用户会看到"明明刚有人发消息，列表里还显示 2 小时前"。
    ///
    /// 但**不能因此就整个缓存作废** —— 那样每来一条消息就触发 2.3 秒重扫，
    /// 而且新消息是持续的，缓存永远暖不起来。
    ///
    /// 折中：只更新这一条记录并重排序，其余保持原样。
    /// 代价是这份缓存里**其他**会话的数据仍然是旧的，
    /// 但它们本来也没变（没新消息就不会变）。
    pub fn touch(&mut self, table: &str, last_time: i64) {
        let Some(snap) = self.snap.as_mut() else {
            return;
        };
        if let Some(s) = snap.sessions.iter_mut().find(|s| s.table == table) {
            if last_time >= s.last_time {
                s.last_time = last_time;
                s.total += 1;
            }
        } else {
            // 缓存里没有这个会话 —— 可能是新会话。
            // 这里**不插入**：我们只有表名，没有 display 名和 wxid，
            // 硬塞一条残缺记录进列表比不显示更糟。
            // 交给下一次全量扫描补上。
            return;
        }
        // 重排序：最近说话的排最前
        snap.sessions
            .sort_by_key(|s| std::cmp::Reverse(s.last_time));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_session(username: &str, table: &str, last_time: i64) -> ActiveSession {
        ActiveSession {
            username: username.to_string(),
            display: username.to_string(),
            is_group: false,
            table: table.to_string(),
            last_time,
            last_id: 1,
            dbs: vec!["message_0.db".into()],
            total: 10,
        }
    }

    fn mk_discovery(sessions: Vec<ActiveSession>) -> Discovery {
        Discovery {
            sessions,
            tables_scanned: 579,
            resolved: 579,
            failed_dbs: vec![],
            closed_dbs: vec![],
        }
    }

    #[test]
    fn empty_cache_is_not_fresh() {
        let c = SessionCache::new();
        assert!(!c.is_fresh());
        assert!(c.get().is_none());
        assert_eq!(c.age_secs(), None);
    }

    #[test]
    fn stored_snapshot_is_fresh() {
        let mut c = SessionCache::new();
        c.store(mk_discovery(vec![mk_session("a", "Msg_a", 100)]), 2300);
        assert!(c.is_fresh());
        assert_eq!(c.age_secs(), Some(0));
        let s = c.get().unwrap();
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.cost_ms, 2300);
        assert_eq!(s.tables_scanned, 579);
    }

    #[test]
    fn clear_makes_it_not_fresh() {
        let mut c = SessionCache::new();
        c.store(mk_discovery(vec![]), 10);
        assert!(c.is_fresh());
        c.clear();
        assert!(!c.is_fresh());
        assert!(c.get().is_none());
    }

    #[test]
    fn touch_updates_time_and_total() {
        let mut c = SessionCache::new();
        c.store(mk_discovery(vec![mk_session("a", "Msg_a", 100)]), 10);
        c.touch("Msg_a", 500);

        let s = &c.get().unwrap().sessions[0];
        assert_eq!(s.last_time, 500);
        assert_eq!(s.total, 11, "新消息应当让计数 +1");
    }

    #[test]
    fn touch_ignores_older_timestamp() {
        // 监视线程可能因为乱序看到旧消息，不能把时间往回拨
        let mut c = SessionCache::new();
        c.store(mk_discovery(vec![mk_session("a", "Msg_a", 500)]), 10);
        c.touch("Msg_a", 100);

        let s = &c.get().unwrap().sessions[0];
        assert_eq!(s.last_time, 500, "时间不能倒退");
        assert_eq!(s.total, 10, "旧消息不该让计数增加");
    }

    #[test]
    fn touch_resorts_by_time() {
        let mut c = SessionCache::new();
        c.store(
            mk_discovery(vec![
                mk_session("newer", "Msg_newer", 900),
                mk_session("older", "Msg_older", 100),
            ]),
            10,
        );
        assert_eq!(c.get().unwrap().sessions[0].username, "newer");

        // older 来了新消息，应当排到最前
        c.touch("Msg_older", 1000);
        assert_eq!(c.get().unwrap().sessions[0].username, "older");
    }

    #[test]
    fn touch_unknown_table_does_not_insert() {
        // 只有表名、没有 display/wxid 时不能硬塞一条残缺记录
        let mut c = SessionCache::new();
        c.store(mk_discovery(vec![mk_session("a", "Msg_a", 100)]), 10);
        c.touch("Msg_unknown", 999);

        let s = &c.get().unwrap().sessions;
        assert_eq!(s.len(), 1, "不该插入未知会话");
        assert_eq!(s[0].table, "Msg_a");
    }

    #[test]
    fn touch_without_cache_is_noop() {
        let mut c = SessionCache::new();
        c.touch("Msg_a", 100); // 不该 panic
        assert!(c.get().is_none());
    }

    #[test]
    fn ttl_is_reasonable() {
        // 30 秒是权衡出来的，不是拍的。写死测试防止有人随手调成 5 分钟。
        assert_eq!(TTL.as_secs(), 30);
    }
}
