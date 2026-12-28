//! 监控订阅中心：把多个客户端/bot 的订阅合并成底层单一监视线程的目标并集。
//!
//! 这里刻意只用 std 集合，不依赖 core / ipc / serde，保证离线 `wxlink-engine` 闭包也能直接单测。
//! 底层 `Monitor` 仍然只有一个实例，订阅方彼此隔离靠这里的具名表与并集比较实现。

use std::collections::{BTreeMap, BTreeSet};

/// 自动回复内部专用订阅名，外部 `watch_set` 不允许写入。
pub const BOT_SUBSCRIBER: &str = "bot";
/// 未指定 `subscriber`（或空串）的旧协议默认订阅名，跨客户端连接保留。
pub const LEGACY_SUBSCRIBER: &str = "legacy";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub id: String,
    pub targets: BTreeSet<String>,
    /// 负责清理该订阅的连接 id。`None` 表示不随任何客户端断开而清理（如 legacy、bot）。
    pub owner_client: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct WatchHub {
    subs: BTreeMap<String, Subscription>,
}

impl WatchHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn normalize_id(id: &str) -> String {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            LEGACY_SUBSCRIBER.to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn normalize_targets(targets: Vec<String>) -> BTreeSet<String> {
        targets
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    }

    /// 外部订阅的新增/更新（`running=true` 语义），等价于 `set_subscriber(..., true, ...)`。
    pub fn upsert(
        &mut self,
        id: &str,
        targets: Vec<String>,
        owner_client: Option<u64>,
    ) -> Result<bool, String> {
        self.set_subscriber(id, true, targets, owner_client)
    }

    /// 外部订阅的统一入口（含 `running=false` 撤销）。
    ///
    /// 返回值表示该订阅的 **targets 目标集合** 是否发生变化；仅 `owner_client` 易主时仍写入新属主，
    /// 但返回 `false`（目标没变，无需惊动底层监控）。底层监控是否需要重启由 Engine 比较 `union_targets`
    /// 决定，避免「两个订阅交换重叠目标但并集不变」或「仅换连接属主」时白重启一次监视线程。
    pub fn set_subscriber(
        &mut self,
        id: &str,
        running: bool,
        targets: Vec<String>,
        owner_client: Option<u64>,
    ) -> Result<bool, String> {
        let norm_id = Self::normalize_id(id);
        if norm_id == BOT_SUBSCRIBER {
            return Err("subscriber \"bot\" 为自动回复内部保留，外部 watch_set 不能设置".into());
        }
        if !running {
            // 撤销只按订阅名移除：MCP 的 stop 走一次性短连接，client_id 与注册连接不同，绝不能因此拒绝。
            return Ok(self.remove(&norm_id));
        }
        let tset = Self::normalize_targets(targets);
        if tset.is_empty() {
            return Err("启动监控必须至少给一个 targets（全量监控会拖垮微信）".into());
        }
        // legacy 必须跨连接保留，即使调用方传了 client_id 也不绑定到具体连接。
        // 具名订阅每次都把 owner 更新为本次连接：长连接重连后能夺回属主权，早期短连接断开不会误删。
        let owner_client = if norm_id == LEGACY_SUBSCRIBER {
            None
        } else {
            owner_client
        };
        let next = Subscription {
            id: norm_id.clone(),
            targets: tset,
            owner_client,
        };
        let targets_changed = match self.subs.get(&norm_id) {
            None => true,
            Some(prev) => prev.targets != next.targets,
        };
        self.subs.insert(norm_id, next);
        Ok(targets_changed)
    }

    /// 内部 bot 订阅专用入口：允许空 targets（表示 bot 配置清空、不订阅任何会话）。
    pub fn set_bot(&mut self, targets: Vec<String>) -> bool {
        let tset = Self::normalize_targets(targets);
        if tset.is_empty() {
            return self.remove(BOT_SUBSCRIBER);
        }
        let next = Subscription {
            id: BOT_SUBSCRIBER.to_string(),
            targets: tset,
            owner_client: None,
        };
        let changed = self.subs.get(BOT_SUBSCRIBER) != Some(&next);
        self.subs.insert(BOT_SUBSCRIBER.to_string(), next);
        changed
    }

    pub fn remove(&mut self, id: &str) -> bool {
        self.subs.remove(&Self::normalize_id(id)).is_some()
    }

    /// 移除属于某个连接的所有具名订阅（不影响 `owner_client=None` 的 legacy/bot 订阅）。
    pub fn remove_client(&mut self, client_id: u64) -> bool {
        let before = self.subs.len();
        self.subs.retain(|_, s| s.owner_client != Some(client_id));
        self.subs.len() != before
    }

    /// 按当前记录的 `owner_client` 对照活跃连接集合清理。
    ///
    /// 判断的是订阅**此刻**的属主而不是历史连接 id：若订阅刚被另一条重连连接 upsert 夺回属主，
    /// 旧连接断开清理不会把它误删掉。
    pub fn prune_disconnected_clients(&mut self, active_client_ids: &[u64]) -> bool {
        let before = self.subs.len();
        self.subs.retain(|_, s| match s.owner_client {
            Some(cid) => active_client_ids.contains(&cid),
            None => true,
        });
        self.subs.len() != before
    }

    /// 所有订阅目标的去重排序并集（稳定顺序，直接作为底层监控的 targets）。
    pub fn union_targets(&self) -> Vec<String> {
        let mut union = BTreeSet::new();
        for sub in self.subs.values() {
            union.extend(sub.targets.iter().cloned());
        }
        union.into_iter().collect()
    }

    pub fn targets_for(&self, id: &str) -> BTreeSet<String> {
        self.subs
            .get(&Self::normalize_id(id))
            .map(|s| s.targets.clone())
            .unwrap_or_default()
    }

    pub fn bot_targets(&self) -> BTreeSet<String> {
        self.targets_for(BOT_SUBSCRIBER)
    }

    pub fn has(&self, id: &str) -> bool {
        self.subs.contains_key(&Self::normalize_id(id))
    }

    /// 按 `id` 排序（`BTreeMap` 迭代序）的 `(订阅名, targets 列表)`，供 engine 拼 `subscriptions` JSON。
    pub fn subscriptions(&self) -> Vec<(String, Vec<String>)> {
        self.subs
            .values()
            .map(|s| (s.id.clone(), s.targets.iter().cloned().collect()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn union_merges_subscribers_and_keeps_bot_when_one_stops() {
        let mut hub = WatchHub::new();
        assert!(hub.set_bot(v(&["A"])));
        hub.set_subscriber("mcp:1", true, v(&["B"]), Some(11))
            .unwrap();
        hub.set_subscriber("legacy", true, v(&["C"]), None).unwrap();
        assert_eq!(hub.union_targets(), v(&["A", "B", "C"]));

        assert!(hub
            .set_subscriber("mcp:1", false, vec![], Some(999))
            .unwrap());
        assert_eq!(hub.union_targets(), v(&["A", "C"]));
        assert_eq!(hub.bot_targets(), BTreeSet::from(["A".to_string()]));
        assert!(!hub.has("mcp:1"));
        assert!(hub.has("legacy"));
        assert!(hub.has(BOT_SUBSCRIBER));
    }

    #[test]
    fn external_cannot_write_reserved_bot_subscription() {
        let mut hub = WatchHub::new();
        assert!(hub.set_subscriber("bot", true, v(&["x"]), Some(1)).is_err());
        assert!(hub.set_subscriber(" bot ", false, vec![], Some(1)).is_err());
        assert!(!hub.has("bot"));
        // 内部入口允许空 targets 清空订阅。
        assert!(hub.set_bot(v(&["x"])));
        assert!(hub.set_bot(vec![]));
        assert!(!hub.has("bot"));
    }

    #[test]
    fn legacy_alias_and_idempotent_upsert_and_empty_targets() {
        let mut hub = WatchHub::new();
        assert!(hub.upsert("", v(&["wxid_1"]), Some(42)).unwrap());
        assert!(hub.has("legacy"));
        assert_eq!(hub.subscriptions()[0].1, v(&["wxid_1"]));
        // 相同内容重复 upsert（哪怕换连接）幂等返回 false，legacy 不绑连接。
        assert!(!hub.upsert("legacy", v(&["wxid_1"]), Some(77)).unwrap());
        assert_eq!(hub.subscriptions().len(), 1);
        assert!(!hub.prune_disconnected_clients(&[]));

        assert!(hub.upsert("mcp:x", vec![], Some(1)).is_err());
        assert!(hub.upsert("mcp:x", v(&["  ", ""]), Some(1)).is_err());
    }

    #[test]
    fn remove_client_only_removes_matching_owner() {
        let mut hub = WatchHub::new();
        hub.upsert("mcp:a", v(&["1"]), Some(10)).unwrap();
        hub.upsert("mcp:b", v(&["2"]), Some(20)).unwrap();
        hub.upsert("legacy", v(&["L"]), Some(10)).unwrap();
        hub.set_bot(v(&["B"]));

        assert!(hub.remove_client(10));
        assert!(!hub.has("mcp:a"));
        assert!(hub.has("mcp:b"));
        assert!(hub.has("legacy"), "legacy 不能被某个连接的断开清理掉");
        assert!(hub.has("bot"), "bot 内部订阅不能被客户端断开清理掉");
        assert!(!hub.remove_client(10), "重复清理同一连接应幂等返回 false");
    }

    #[test]
    fn upsert_moves_owner_to_new_connection_and_prune_uses_current_owner() {
        let mut hub = WatchHub::new();
        hub.upsert("mcp:push", v(&["wxid_a"]), Some(100)).unwrap();
        // 短连接 start 带过来的属主是 100；长连接重连后在连接 200 上 upsert 夺回属主。
        assert!(!hub.upsert("mcp:push", v(&["wxid_a"]), Some(200)).unwrap());
        // 旧短连接 100 断开清理，不能把已归连接 200 所有的订阅删掉。
        assert!(!hub.prune_disconnected_clients(&[200]));
        assert!(hub.has("mcp:push"));

        // 连接 200 也断开后才清理。
        assert!(hub.prune_disconnected_clients(&[]));
        assert!(!hub.has("mcp:push"));
        // legacy 和 bot 始终不受断连清理影响。
        hub.upsert("legacy", v(&["L"]), None).unwrap();
        hub.set_bot(v(&["B"]));
        assert!(!hub.prune_disconnected_clients(&[]));
        assert_eq!(hub.union_targets(), v(&["B", "L"]));
    }
}
