//! Engine 事件来源与生命周期。协议、广播和重试退避留在主循环。
pub mod cache;
#[cfg(feature = "events")]
pub mod dll_guard;
#[cfg(feature = "events")]
pub mod events;
#[cfg(feature = "events")]
pub mod recall;
#[cfg(feature = "host")]
pub mod ui_enhance;
pub mod watch_hub;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc,
};
use wxlink_message::WatchedMessage;

/// 存活标志由来源维护，意外退出也必须反映到 Engine 的状态查询中。
pub struct Session {
    alive: Arc<AtomicBool>,
    stop: Box<dyn FnOnce()>,
}

impl Session {
    pub fn new(alive: Arc<AtomicBool>, stop: impl FnOnce() + 'static) -> Self {
        Self {
            alive,
            stop: Box::new(stop),
        }
    }
}

pub struct Monitor<F> {
    start: F,
    active: Option<(Session, Receiver<WatchedMessage>)>,
}

impl<F> Monitor<F> {
    pub fn stop(&mut self) {
        if let Some((session, rx)) = self.active.take() {
            // 先断开旧队列，即使旧来源停止超时，迟到事件也不会送到新的订阅。
            drop(rx);
            (session.stop)();
        }
    }

    pub fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(s, _)| s.alive.load(Ordering::SeqCst))
    }

    /// 来源自然结束时仍应交付最后一批已经入队的事件。
    pub fn drain(&self, mut handle: impl FnMut(WatchedMessage)) {
        if let Some((_, rx)) = &self.active {
            for event in rx.try_iter() {
                handle(event);
            }
        }
    }

    /// 有界排空：最多处理 `max_events` 条或耗时达到 `budget` 即让出主线程，剩余消息留在队列下轮继续。
    ///
    /// 洪峰期间一次性 `try_iter()` 排空会让单轮监控处理拖垮状态心跳与投递泵；
    /// 这里只读 `try_recv`、不阻塞等待新消息，未到上限前队列空也立即返回，零消息丢失。
    pub fn drain_bounded(
        &self,
        max_events: usize,
        budget: std::time::Duration,
        mut handle: impl FnMut(WatchedMessage),
    ) {
        if max_events == 0 {
            return;
        }
        let started = std::time::Instant::now();
        if let Some((_, rx)) = &self.active {
            for _ in 0..max_events {
                if started.elapsed() >= budget {
                    break;
                }
                match rx.try_recv() {
                    Ok(event) => handle(event),
                    Err(_) => break,
                }
            }
        }
    }
}

impl<F> Monitor<F>
where
    F: FnMut(&[String], Sender<WatchedMessage>) -> Result<Session, String>,
{
    pub fn new(start: F) -> Self {
        Self {
            start,
            active: None,
        }
    }

    pub fn restart(&mut self, targets: &[String]) -> Result<Option<Arc<AtomicBool>>, String> {
        self.stop();
        // 空目标表示停止，不能让来源解释成全量监控。
        if targets.is_empty() {
            return Ok(None);
        }
        let (tx, rx) = mpsc::channel();
        let session = (self.start)(targets, tx)?;
        let alive = session.alive.clone();
        self.active = Some((session, rx));
        Ok(Some(alive))
    }
}

impl<F> Drop for Monitor<F> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn msg(n: usize) -> WatchedMessage {
        WatchedMessage {
            db: "message_0.db".into(),
            table: "Msg_test".into(),
            local_id: n.to_string(),
            sender_id: "2".into(),
            is_self: false,
            local_type: 1,
            create_time: 1_700_000_000 + n as i64,
            kind: "text".into(),
            text: format!("m{n}"),
            group_sender: None,
            sender_name: None,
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
    fn drain_bounded_stops_at_limit_and_budget_and_keeps_remaining_order() {
        let mut monitor = Monitor::new(
            |_targets: &[String], _tx: mpsc::Sender<WatchedMessage>| -> Result<Session, String> {
                Err("测试不启动真实监视线程".to_string())
            },
        );
        let (tx, rx) = mpsc::channel();
        for i in 0..6 {
            tx.send(msg(i)).unwrap();
        }
        monitor.active = Some((Session::new(Arc::new(AtomicBool::new(true)), || {}), rx));

        // 预算为 0 时一条也不取，避免边界上多处理一条拖慢节拍。
        let mut zero_budget = Vec::new();
        monitor.drain_bounded(10, Duration::ZERO, |m| zero_budget.push(m.local_id));
        assert!(zero_budget.is_empty());

        let mut first = Vec::new();
        monitor.drain_bounded(2, Duration::from_secs(1), |m| first.push(m.local_id));
        assert_eq!(first, vec!["0".to_string(), "1".to_string()]);

        // 剩余 4 条顺序不变，下一轮收齐后再无残留。
        let mut rest = Vec::new();
        monitor.drain_bounded(10, Duration::from_secs(1), |m| rest.push(m.local_id));
        assert_eq!(
            rest,
            vec!["2", "3", "4", "5"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        let mut empty = 0usize;
        monitor.drain_bounded(10, Duration::from_secs(1), |_| empty += 1);
        assert_eq!(empty, 0);

        drop(tx);
        monitor.stop();
    }
}
