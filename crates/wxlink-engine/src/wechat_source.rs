use std::sync::mpsc::Sender;
use std::time::Duration;
use wxlink_core::service::Service;
use wxlink_core::watch::SharedCursors;
use wxlink_engine::Session;
use wxlink_message::WatchedMessage;

/// 与 Engine 共用同一个已配置只读后端，并在监控重建间共享游标以补扫空窗消息。
pub fn start_with_cursors(
    svc: Service,
    targets: &[String],
    shared_cursors: SharedCursors,
    tx: Sender<WatchedMessage>,
) -> Result<Session, String> {
    let watch = wxlink_core::watch::spawn_watch_with_cursors(
        svc,
        targets.to_vec(),
        shared_cursors,
        move |msg| {
            let _ = tx.send(msg.clone());
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(Session::new(watch.alive_flag(), move || {
        if !watch.stop(Duration::from_secs(3)) {
            tracing::warn!("等待监视线程退出超时，旧事件队列已断开");
        }
    }))
}
