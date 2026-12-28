//! 实验性常驻 payload 读取后端：一次注入、持续驻留复用（2026-12-24 起不空闲自动卸载，显式关闭或退出时卸载）。
//!
//! # 这不是默认读取路线
//!
//! 默认 [`crate::live_read::LiveReadBackend`] 仍走零注入只读快照。本后端只由显式
//! 选择启用；快照失败不会自动降级到这里，这里失败也不会偷偷改走快照后把两种数据
//! 混在一起。调用方必须知道自己在用哪种来源。
//!
//! 读取仍在微信进程内执行，历史上只读查询也能让微信卡死。它适合做对照实验和
//! 明确知情的特殊场景，不应成为 MCP/自动回复的默认后端。

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::error::{Result, WxError};
use crate::payload_ipc::Op;
use crate::service::{Config, ReadBackend};
use crate::wechat;

/// 状态/诊断里区分实验后端的稳定名称。
pub const READ_MODE: &str = "payload_resident_experimental";
/// engine 试用的显式环境开关。只认精确值，拼错不会悄悄启用注入。
pub const BACKEND_ENV: &str = "WXLINK_READ_BACKEND";
pub const BACKEND_ENV_RESIDENT: &str = "resident_payload";

/// 只有这四个只读 Op 能被本后端代理；发送等写操作绝不能借读取入口进来。
fn is_allowed_read(op: &Op) -> bool {
    matches!(
        op,
        Op::Discover | Op::Sql { .. } | Op::SqlBatch { .. } | Op::DumpTable { .. }
    )
}

/// 后端计数只描述当前进程；跨进程的真实注入次数仍以 payload 日志/心跳为准。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ResidentReadStats {
    /// 调用方发起的逻辑读取次数（内部重试不重复计 requests）。
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    /// 实际交给 payload 的尝试次数，包括重试。
    pub attempts: u64,
    /// 因忙库或 SEH 而安排的额外尝试次数。
    pub retries: u64,
    /// 最终成功且过程中至少重试过一次的逻辑读取次数。
    pub recovered_by_retry: u64,
    pub busy_retries: u64,
    pub seh_retries: u64,
    /// 重试预算用完仍遇到忙库/SEH 的最终结果次数（可能是一次返回了忙库占位值的 Ok）。
    pub retry_exhausted: u64,
    /// payload 成功响应中由它报告的实际注入次数（冷启动或降级时 +1）。
    pub injections: u64,
    /// payload 成功响应中直接复用已有常驻泵线程、没有注入的次数。
    pub warm_reuses: u64,
    pub degraded_calls: u64,
    /// 逻辑读取从开始到最终返回的墙钟总耗时，包括退避等待。
    pub total_ms: u64,
    pub max_ms: u64,
    pub last_ms: u64,
}

/// 只对幂等读取做重试。忙库等微信写完很快消退；SEH 异常后 payload 已丢弃
/// 句柄缓存，下一次尝试会重新 discover，不能拿旧句柄连续撞访问违例。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryReason {
    Busy,
    Seh,
}

impl RetryReason {
    fn label(self) -> &'static str {
        match self {
            RetryReason::Busy => "忙库/锁冲突",
            RetryReason::Seh => "SEH 访问异常",
        }
    }
}

/// 忙库最多再等三次。WAL 热写窗是 200ms；累计等待 480ms，给短写让路，
/// 又不把一次读取拖成超时。持续写入时仍按原语义返回忙库结果，不无限重试。
const BUSY_RETRY_DELAYS_MS: [u64; 3] = [80, 160, 240];
/// SEH 只复审一次；重扫后仍触发访问违例说明不能靠重试硬撑。
const SEH_RETRY_DELAY_MS: u64 = 40;

fn next_retry_delay(reason: RetryReason, retries_done: u64) -> Option<Duration> {
    match reason {
        RetryReason::Busy => BUSY_RETRY_DELAYS_MS
            .get(usize::try_from(retries_done).unwrap_or(usize::MAX))
            .copied()
            .map(Duration::from_millis),
        RetryReason::Seh if retries_done == 0 => Some(Duration::from_millis(SEH_RETRY_DELAY_MS)),
        RetryReason::Seh => None,
    }
}

fn sqlite_busy_code(text: &str) -> bool {
    text.split("rc=").skip(1).any(|tail| {
        let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
        digits
            .parse::<u32>()
            .map(|code| matches!(code & 0xff, 5 | 6))
            .unwrap_or(false)
    })
}

fn is_retryable_busy_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("正在被微信大量写入")
        || text.contains("请稍后重试")
        || sqlite_busy_code(text)
        || lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("database schema is locked")
        || lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
}

/// payload 把单个 SQL 的失败放在 results/batch 的条目里，而不是整体 Err。
/// 只读这些约定的数组，不扫描查询结果行，避免大结果集的额外开销或误判。
fn value_retry_reason(value: &Value) -> Option<RetryReason> {
    for key in ["results", "batch"] {
        let Some(items) = value.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if item.get("skipped_busy").and_then(Value::as_bool) == Some(true) {
                return Some(RetryReason::Busy);
            }
            if let Some(error) = item.get("error").and_then(Value::as_str) {
                if is_retryable_busy_text(error) {
                    return Some(RetryReason::Busy);
                }
            }
        }
    }
    None
}

fn retry_reason_for_error(error: &WxError) -> Option<RetryReason> {
    let text = error.to_string();
    if text.starts_with("seh_caught:") {
        Some(RetryReason::Seh)
    } else if is_retryable_busy_text(&text) {
        Some(RetryReason::Busy)
    } else {
        None
    }
}

#[derive(Default, Clone, Copy)]
struct AttemptTotals {
    injections: u64,
    warm_reuses: u64,
    degraded_calls: u64,
}

impl AttemptTotals {
    fn observe_success(&mut self, info: wechat::PayloadCallInfo) {
        self.injections += u64::from(info.injections);
        self.warm_reuses += u64::from(info.resident_reused);
        self.degraded_calls += u64::from(info.degraded);
    }
}

struct RetryRun {
    result: Result<Value>,
    attempts: u64,
    busy_retries: u64,
    seh_retries: u64,
    exhausted: bool,
    totals: AttemptTotals,
}

/// 只读重试的实际状态机。单独抽出来，测试可以喂合成的忙库/SEH 响应验证次数、
/// 退出条件与结果；生产调用方只提供一次真实 payload 尝试。
fn run_read_attempts<F>(mut attempt: F) -> RetryRun
where
    F: FnMut() -> Result<(Value, wechat::PayloadCallInfo)>,
{
    let mut attempts = 0u64;
    let mut busy_retries = 0u64;
    let mut seh_retries = 0u64;
    let mut totals = AttemptTotals::default();

    loop {
        attempts += 1;
        let (reason, value) = match attempt() {
            Ok((value, info)) => {
                totals.observe_success(info);
                (value_retry_reason(&value), Ok(value))
            }
            Err(error) => (retry_reason_for_error(&error), Err(error)),
        };
        let Some(reason) = reason else {
            return RetryRun {
                result: value,
                attempts,
                busy_retries,
                seh_retries,
                exhausted: false,
                totals,
            };
        };
        let retries_done = match reason {
            RetryReason::Busy => busy_retries,
            RetryReason::Seh => seh_retries,
        };
        if let Some(delay) = next_retry_delay(reason, retries_done) {
            match reason {
                RetryReason::Busy => busy_retries += 1,
                RetryReason::Seh => seh_retries += 1,
            }
            tracing::warn!(
                attempt = attempts,
                reason = reason.label(),
                delay_ms = delay.as_millis() as u64,
                "常驻读取遇到可重试的瞬时问题，等待后再试"
            );
            std::thread::sleep(delay);
            continue;
        }
        tracing::warn!(
            attempts,
            reason = reason.label(),
            "常驻读取的重试预算已用完"
        );
        return RetryRun {
            result: value,
            attempts,
            busy_retries,
            seh_retries,
            exhausted: true,
            totals,
        };
    }
}

/// 显式常驻读取后端。内部直接调用已验证的 payload 泵，不另造 IPC。
pub struct ResidentPayloadReadBackend {
    payload_dll: PathBuf,
    injector: PathBuf,
    profiles_dir: PathBuf,
    timeout: Duration,
    stats: Mutex<ResidentReadStats>,
}

impl ResidentPayloadReadBackend {
    pub fn new(config: &Config) -> Self {
        Self {
            payload_dll: config.payload_dll.clone(),
            injector: config.injector.clone(),
            profiles_dir: config.profiles_dir.clone(),
            timeout: config.timeout,
            stats: Mutex::new(ResidentReadStats::default()),
        }
    }

    pub fn snapshot_stats(&self) -> ResidentReadStats {
        self.stats
            .lock()
            .map(|stats| stats.clone())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    fn record_call(
        &self,
        elapsed_ms: u64,
        succeeded: bool,
        attempts: u64,
        busy_retries: u64,
        seh_retries: u64,
        exhausted: bool,
        totals: AttemptTotals,
    ) {
        let mut stats = match self.stats.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        stats.requests += 1;
        if succeeded {
            stats.succeeded += 1;
        } else {
            stats.failed += 1;
        }
        stats.attempts = stats.attempts.saturating_add(attempts);
        stats.busy_retries = stats.busy_retries.saturating_add(busy_retries);
        stats.seh_retries = stats.seh_retries.saturating_add(seh_retries);
        stats.retries = stats.retries.saturating_add(attempts.saturating_sub(1));
        if succeeded && attempts > 1 && !exhausted {
            stats.recovered_by_retry += 1;
        }
        if exhausted {
            stats.retry_exhausted += 1;
        }
        stats.injections = stats.injections.saturating_add(totals.injections);
        stats.warm_reuses = stats.warm_reuses.saturating_add(totals.warm_reuses);
        stats.degraded_calls = stats.degraded_calls.saturating_add(totals.degraded_calls);
        stats.total_ms = stats.total_ms.saturating_add(elapsed_ms);
        stats.max_ms = stats.max_ms.max(elapsed_ms);
        stats.last_ms = elapsed_ms;
    }
}

impl ReadBackend for ResidentPayloadReadBackend {
    fn call(&self, op: &Op) -> Result<Value> {
        if !is_allowed_read(op) {
            return Err(WxError::Other(
                "常驻 payload 读后端只代理 Discover/Sql/SqlBatch/DumpTable，拒绝写操作或其他 Op"
                    .to_string(),
            ));
        }
        // 不让“显式选了常驻后端但开关没开”悄悄退化成每次单次注入：那正是本项目
        // 已经淘汰的高频注入模式。必须先明确启用常驻（配置 resident=true 或
        // `wxlink resident on`）。自动卸载后开关仍在，所以下一次调用照常按需注入。
        if !wechat::resident_enabled() {
            return Err(WxError::Other(
                "resident_payload 读取未启用：请先运行 `wxlink resident on` 或在 engine 配置中设置 resident=true；默认零注入快照不受影响"
                    .to_string(),
            ));
        }
        let started = Instant::now();
        let run = run_read_attempts(|| {
            wechat::main_process().and_then(|main| {
                wechat::call_payload_observed(
                    main.pid,
                    &self.payload_dll,
                    &self.injector,
                    &self.profiles_dir,
                    op.clone(),
                    self.timeout,
                )
            })
        });
        self.record_call(
            started.elapsed().as_millis() as u64,
            run.result.is_ok(),
            run.attempts,
            run.busy_retries,
            run.seh_retries,
            run.exhausted,
            run.totals,
        );
        run.result
    }

    fn mode(&self) -> &'static str {
        READ_MODE
    }

    fn injects(&self) -> bool {
        true
    }

    fn stats(&self) -> Option<Value> {
        Some(
            serde_json::to_value(self.snapshot_stats())
                .unwrap_or_else(|_| serde_json::json!({"stats_error": true})),
        )
    }
}

/// engine 启动时是否显式选择了实验后端。未设置或其他值都保持零注入默认。
pub fn selected_by_env() -> bool {
    selected_by_value(std::env::var(BACKEND_ENV).ok().as_deref())
}

fn selected_by_value(value: Option<&str>) -> bool {
    value
        .map(|value| value.eq_ignore_ascii_case(BACKEND_ENV_RESIDENT))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_four_read_ops_are_forwarded() {
        assert!(is_allowed_read(&Op::Discover));
        assert!(is_allowed_read(&Op::Sql {
            db: "session.db".into(),
            query: "SELECT 1".into(),
        }));
        assert!(is_allowed_read(&Op::SqlBatch { queries: vec![] }));
        assert!(is_allowed_read(&Op::DumpTable {
            db: "contact.db".into(),
            table: "contact".into(),
            after_rowid: 0,
            limit: 1,
        }));
        assert!(!is_allowed_read(&Op::Send {
            wxid: "filehelper".into(),
            text: "x".into(),
        }));
        assert!(!is_allowed_read(&Op::Export {
            db: "x.db".into(),
            out_path: "x".into(),
        }));
        assert!(!is_allowed_read(&Op::Shutdown));
    }

    #[test]
    fn stats_account_for_warm_and_cold_calls() {
        let backend = ResidentPayloadReadBackend::new(&Config::default());
        backend.record_call(
            12,
            true,
            1,
            0,
            0,
            false,
            AttemptTotals {
                injections: 1,
                ..AttemptTotals::default()
            },
        );
        backend.record_call(
            3,
            true,
            1,
            0,
            0,
            false,
            AttemptTotals {
                warm_reuses: 1,
                ..AttemptTotals::default()
            },
        );
        backend.record_call(
            30,
            true,
            1,
            0,
            0,
            false,
            AttemptTotals {
                injections: 1,
                degraded_calls: 1,
                ..AttemptTotals::default()
            },
        );
        backend.record_call(99, false, 1, 0, 0, false, AttemptTotals::default());
        // 第一次忙库占位值，第二次成功：只算一个逻辑读取，保留两次底层 warm 复用。
        backend.record_call(
            50,
            true,
            2,
            1,
            0,
            false,
            AttemptTotals {
                warm_reuses: 2,
                ..AttemptTotals::default()
            },
        );
        // 返回了 Ok 但四次尝试仍是忙库占位值：逻辑 transport 成功，同时记预算耗尽。
        backend.record_call(
            20,
            true,
            4,
            3,
            0,
            true,
            AttemptTotals {
                warm_reuses: 4,
                ..AttemptTotals::default()
            },
        );
        let stats = backend.snapshot_stats();
        assert_eq!(stats.requests, 6);
        assert_eq!(stats.succeeded, 5);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.attempts, 10);
        assert_eq!(stats.retries, 4);
        assert_eq!(stats.recovered_by_retry, 1);
        assert_eq!(stats.busy_retries, 4);
        assert_eq!(stats.seh_retries, 0);
        assert_eq!(stats.retry_exhausted, 1);
        assert_eq!(stats.injections, 2);
        assert_eq!(stats.warm_reuses, 7);
        assert_eq!(stats.degraded_calls, 1);
        assert_eq!(stats.total_ms, 214);
        assert_eq!(stats.max_ms, 99);
        assert_eq!(stats.last_ms, 20);
    }

    #[test]
    fn only_busy_values_are_retryable_not_query_rows_or_other_errors() {
        let skipped = serde_json::json!({
            "results": [
                {"db": "contact.db", "columns": ["x"], "rows": [["ok"]], "truncated": false},
                {"db": "message_3.db", "error": "正在被微信大量写入，请稍后重试", "skipped_busy": true}
            ]
        });
        assert_eq!(value_retry_reason(&skipped), Some(RetryReason::Busy));

        let locked = serde_json::json!({
            "batch": [{"db": "message_3.db", "error": "step 失败 rc=517 (database is locked)"}]
        });
        assert_eq!(value_retry_reason(&locked), Some(RetryReason::Busy));

        // 查询结果里的字符串不是错误字段；损坏、语法错等确定性 SQL 失败也不重试。
        let ordinary_rows = serde_json::json!({
            "results": [{"db": "message_1.db", "rows": [["skipped_busy", "rc=5", "database is locked"]]}]
        });
        assert_eq!(value_retry_reason(&ordinary_rows), None);
        let corrupt = serde_json::json!({
            "results": [{"db": "message_1.db", "error": "prepare 失败 rc=11 (database disk image is malformed)"}]
        });
        assert_eq!(value_retry_reason(&corrupt), None);
        let syntax = serde_json::json!({
            "results": [{"db": "message_1.db", "error": "prepare 失败 rc=1 (near SELECT: syntax error)"}]
        });
        assert_eq!(value_retry_reason(&syntax), None);
    }

    #[test]
    fn only_transient_error_classes_are_retried_with_bounded_delays() {
        let seh = WxError::Other("seh_caught: 执行时捕获异常: 访问违例（0xC0000005）".to_string());
        assert_eq!(retry_reason_for_error(&seh), Some(RetryReason::Seh));
        let busy =
            WxError::Other("exec_failed: 数据库错误：message_3.db 正在被微信大量写入".to_string());
        assert_eq!(retry_reason_for_error(&busy), Some(RetryReason::Busy));
        let locked = WxError::Database("step 失败 rc=6 (database table is locked)".to_string());
        assert_eq!(retry_reason_for_error(&locked), Some(RetryReason::Busy));
        assert_eq!(
            retry_reason_for_error(&WxError::Other("exec_failed: 找不到库".to_string())),
            None
        );

        assert_eq!(
            next_retry_delay(RetryReason::Busy, 0),
            Some(Duration::from_millis(80))
        );
        assert_eq!(
            next_retry_delay(RetryReason::Busy, 1),
            Some(Duration::from_millis(160))
        );
        assert_eq!(
            next_retry_delay(RetryReason::Busy, 2),
            Some(Duration::from_millis(240))
        );
        assert_eq!(next_retry_delay(RetryReason::Busy, 3), None);
        assert_eq!(
            next_retry_delay(RetryReason::Seh, 0),
            Some(Duration::from_millis(40))
        );
        assert_eq!(next_retry_delay(RetryReason::Seh, 1), None);
    }

    fn warm_info() -> wechat::PayloadCallInfo {
        wechat::PayloadCallInfo {
            resident_reused: true,
            injections: 0,
            degraded: false,
        }
    }

    #[test]
    fn busy_placeholder_recovers_on_next_attempt_and_counts_both_warm_responses() {
        let busy = serde_json::json!({
            "results": [{"db": "message_3.db", "error": "正在被微信大量写入", "skipped_busy": true}]
        });
        let good = serde_json::json!({"results": [{"db": "contact.db", "rows": [["ok"]]}]});
        let mut responses = std::collections::VecDeque::from([
            Ok((busy, warm_info())),
            Ok((good.clone(), warm_info())),
        ]);
        let mut calls = 0;
        let run = run_read_attempts(|| {
            calls += 1;
            responses.pop_front().expect("只应重试一次")
        });
        assert_eq!(calls, 2);
        assert_eq!(run.attempts, 2);
        assert_eq!(run.busy_retries, 1);
        assert_eq!(run.seh_retries, 0);
        assert!(!run.exhausted);
        assert_eq!(run.result.unwrap(), good);
        assert_eq!(run.totals.warm_reuses, 2);
        assert_eq!(run.totals.injections, 0);
    }

    #[test]
    fn seh_error_is_retried_once_then_succeeds_or_stops() {
        let good = serde_json::json!({"results": [{"db": "contact.db", "rows": [["ok"]]}]});
        let mut recovered = std::collections::VecDeque::from([
            Err(WxError::Other("seh_caught: 访问违例".to_string())),
            Ok((good.clone(), warm_info())),
        ]);
        let run = run_read_attempts(|| recovered.pop_front().unwrap());
        assert_eq!(run.attempts, 2);
        assert_eq!(run.seh_retries, 1);
        assert!(!run.exhausted);
        assert_eq!(run.result.unwrap(), good);

        let mut repeated = 0;
        let failed = run_read_attempts(|| -> Result<(Value, wechat::PayloadCallInfo)> {
            repeated += 1;
            Err(WxError::Other("seh_caught: 访问违例".to_string()))
        });
        assert_eq!(repeated, 2, "重复 SEH 不能无限重试");
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.seh_retries, 1);
        assert!(failed.exhausted);
        assert!(failed.result.is_err());
    }

    #[test]
    fn persistent_busy_and_permanent_errors_stop_within_budget() {
        let busy = serde_json::json!({
            "results": [{"db": "message_3.db", "error": "skipped", "skipped_busy": true}]
        });
        let mut busy_calls = 0;
        let exhausted = run_read_attempts(|| {
            busy_calls += 1;
            Ok((busy.clone(), warm_info()))
        });
        assert_eq!(busy_calls, 4, "首次 + 三次退避重试");
        assert_eq!(exhausted.attempts, 4);
        assert_eq!(exhausted.busy_retries, 3);
        assert_eq!(exhausted.totals.warm_reuses, 4);
        assert!(exhausted.exhausted);
        assert_eq!(exhausted.result.unwrap(), busy);

        let mut permanent_calls = 0;
        let permanent = run_read_attempts(|| -> Result<(Value, wechat::PayloadCallInfo)> {
            permanent_calls += 1;
            Err(WxError::Other("exec_failed: 找不到库".to_string()))
        });
        assert_eq!(permanent_calls, 1);
        assert_eq!(permanent.attempts, 1);
        assert!(!permanent.exhausted);
        assert!(permanent.result.is_err());
    }

    #[test]
    fn explicit_selection_changes_read_metadata_without_injecting() {
        use crate::service::Service;

        let snapshot = Service::new(Config::default());
        assert_eq!(snapshot.read_mode(), crate::live_read::READ_MODE);
        assert!(!snapshot.read_injects());
        assert!(snapshot.read_stats().is_none());

        // with_* 只换后端对象，不打开 resident 开关、不调用 payload。
        let resident = Service::new(Config::default()).with_resident_payload_reads();
        assert_eq!(resident.read_mode(), READ_MODE);
        assert!(resident.read_injects());
        let stats = resident.read_stats().expect("实验后端应有计数");
        assert_eq!(stats["requests"], 0);
        assert_eq!(stats["attempts"], 0);
        assert_eq!(stats["retries"], 0);
        assert_eq!(stats["recovered_by_retry"], 0);
        assert_eq!(stats["busy_retries"], 0);
        assert_eq!(stats["seh_retries"], 0);
        assert_eq!(stats["retry_exhausted"], 0);
        assert_eq!(stats["injections"], 0);
        assert_eq!(stats["warm_reuses"], 0);
    }

    #[test]
    fn env_selection_is_exact_and_defaults_off() {
        assert!(!selected_by_value(None));
        assert!(!selected_by_value(Some("")));
        assert!(!selected_by_value(Some("snapshot")));
        assert!(!selected_by_value(Some("resident")));
        assert!(!selected_by_value(Some("resident_payload_typo")));
        assert!(selected_by_value(Some("resident_payload")));
        assert!(selected_by_value(Some("RESIDENT_PAYLOAD")));
    }
}
