//! LLM 调用配额与本地用量统计。
//!
//! # 为什么需要
//!
//! LLM 调用是**按量计费**的。自动回复跑一整晚，
//! 如果有人刷屏、或者群消息触发，账单会悄悄涨上去，
//! 而用户第二天才发现。
//!
//! 现实中的三种失控场景：
//!
//! | 场景 | 后果 |
//! |---|---|
//! | 有人连续发 100 条消息 | 100 次模型调用 |
//! | 群里有 10 个人聊天 | 每条都触发一次 |
//! | 模型返回很长的内容 | 按 token 计费，成本翻倍 |
//!
//! # 三重限制
//!
//! 1. **每小时调用次数**（`calls_per_hour`）—— 防刷屏
//! 2. **每天调用次数**（`calls_per_day`）—— 防长期失控
//! 3. **每天花费估算**（`daily_cost_limit`）—— 真金白银的上限
//!
//! 前两个是计数，第三个要估算成本（我们没有精确的 token 计数，
//! 只能按字符数近似）。
//!
//! # 为什么状态要落盘
//!
//! bot 是常驻进程，但会被重启（改配置、升级、崩溃恢复）。
//! 计数只在内存里的话，重启就清零 —— 重启十次配额就翻十倍，
//! 完全失去意义。
//!
//! 所以落盘到 `%TEMP%\wxlink-llm-quota.json`，按**自然日**归零。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 每小时的调用上限（默认）。
///
/// 30 次/小时 = 平均 2 分钟一次。对一个私人助手来说够用；
/// 有人连续刷屏时会很快撞上。
pub const DEFAULT_CALLS_PER_HOUR: u32 = 30;

/// 每天的调用上限（默认）。
///
/// 200 次/天。按 deepseek-v4.1-flash 的价格，
/// 这个量级的月成本是个位数的美元。
pub const DEFAULT_CALLS_PER_DAY: u32 = 200;

/// 每天的花费上限（元，默认）。
///
/// 5 元/天。这是硬上限 —— 即使调用次数没超，
/// 估算花费超了也拒绝。
pub const DEFAULT_DAILY_COST: f64 = 5.0;

/// 每千 token 的估算价格（元）。
///
/// # 为什么是估算
///
/// 我们没解析 API 返回的 `usage` 字段（那要改流式解析器，
/// 而且不同厂家的字段名不一样）。
///
/// 用字符数近似：中文约 1 token / 字，英文约 4 字符 / token。
/// 取个偏保守的估计，宁可高估也不要低估 ——
/// 低估会导致配额形同虚设。
const COST_PER_1K_TOKENS: f64 = 0.002;

/// 配额配置。
///
/// 全部为 `None` 时使用上面的默认值 ——
/// **默认是有配额的**，而不是默认不限。
///
/// # 为什么默认限流
///
/// 「默认不限制」对这个功能是错的：用户往往在账单出来之后
/// 才想起来要限制，那时已经晚了。
///
/// 想完全放开就把这三个值调大，或者写 `enabled = false`。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaConfig {
    /// 是否启用配额检查。默认 true。
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// 每小时调用上限。None = 用默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls_per_hour: Option<u32>,

    /// 每天调用上限。None = 用默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls_per_day: Option<u32>,

    /// 每天花费上限（元）。None = 用默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_cost: Option<f64>,
}

fn default_true() -> bool {
    true
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            calls_per_hour: None,
            calls_per_day: None,
            daily_cost: None,
        }
    }
}

impl QuotaConfig {
    pub fn hour_limit(&self) -> u32 {
        self.calls_per_hour.unwrap_or(DEFAULT_CALLS_PER_HOUR)
    }

    pub fn day_limit(&self) -> u32 {
        self.calls_per_day.unwrap_or(DEFAULT_CALLS_PER_DAY)
    }

    pub fn cost_limit(&self) -> f64 {
        self.daily_cost.unwrap_or(DEFAULT_DAILY_COST)
    }

    /// 校验配置值合法（`daily_cost` 必须非负有限，NaN 会让 `>=` 判断恒 false 导致配额静默失效）。
    pub fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(v) = self.daily_cost {
            if !v.is_finite() || v < 0.0 {
                out.push(format!(
                    "llm.quota.daily_cost 必须是非负有限数值（元/天），当前为 {v}"
                ));
            }
        }
        out
    }
}

/// 落盘的状态。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct QuotaState {
    /// 状态属于哪一天（`YYYYMMDD` 形式的整数，如 20261110）。
    ///
    /// # 为什么不用时间戳
    ///
    /// 用「自然日编号」比用时间戳简单：跨日判断就是 `state.day != today`，
    /// 不用算时区、不用算零点。
    #[serde(default)]
    pub day: i64,

    /// 这一小时是哪个小时（`YYYYMMDDHH`）。
    #[serde(default)]
    pub hour: i64,

    /// 今天调用了多少次。
    #[serde(default)]
    pub calls_today: u32,

    /// 这一小时调用了多少次。
    #[serde(default)]
    pub calls_this_hour: u32,

    /// 今天估算的花费（元）。
    #[serde(default)]
    pub cost_today: f64,

    /// 当月编号（`YYYYMM`，等于 `day / 100`），跨月归零月度统计。
    #[serde(default)]
    pub month: i64,
    /// 本月累计现金花费（元，仅按量计费现金部分；订阅月费摊销与免费模型不计入）。
    #[serde(default)]
    pub month_cost: f64,
    /// 今日输入 token 总数（含缓存命中部分）。
    #[serde(default)]
    pub prompt_tokens_today: u64,
    /// 今日输出 token 总数。
    #[serde(default)]
    pub completion_tokens_today: u64,
    /// 今日缓存命中 token 数（用于计算缓存命中率）。
    #[serde(default)]
    pub cache_hit_tokens_today: u64,
    /// 今日后台判断（心情/记忆 judge）调用次数（与主回复分开统计）。
    #[serde(default)]
    pub judge_calls_today: u32,
    /// 今日后台判断花费（元）。
    #[serde(default)]
    pub judge_cost_today: f64,
    /// 今日按实际应答模型拆分的用量与费用（最多 64 个模型防异常模型名刷大文件）。
    #[serde(default)]
    pub by_model: std::collections::BTreeMap<String, ModelDayStat>,
    /// 在飞 LLM 预占槽位：文件锁内原子登记，成功提交转为实记账，失败/取消释放；崩溃残留按 TTL 清理。
    #[serde(default)]
    pub reservations: std::collections::BTreeMap<String, QuotaReservationEntry>,
}

/// 单个模型当日的用量与现金费用。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct ModelDayStat {
    pub calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cost: f64,
}

/// 单个在飞配额预占记录（持久化在账本内，跨进程/跨 runner 可见）。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct QuotaReservationEntry {
    pub day: i64,
    pub hour: i64,
    pub est_cost: f64,
    pub created_unix: i64,
}

const RESERVATION_TTL_SECS: i64 = 600;

fn finite_nonnegative(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

fn max_f64(a: f64, b: f64) -> f64 {
    if a >= b {
        a
    } else {
        b
    }
}

fn now_unix_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn reservation_still_active(r: &QuotaReservationEntry, now_unix: i64) -> bool {
    now_unix >= r.created_unix - 60
        && now_unix.saturating_sub(r.created_unix) < RESERVATION_TTL_SECS
}

fn prune_reservations(st: &mut QuotaState, now_unix: i64) {
    st.reservations
        .retain(|_, r| reservation_still_active(r, now_unix));
}

fn reservation_usage(st: &QuotaState, now_unix: i64) -> (u32, u32, f64) {
    let mut hour = 0u32;
    let mut day = 0u32;
    let mut cost = 0.0f64;
    for r in st.reservations.values() {
        if !reservation_still_active(r, now_unix) {
            continue;
        }
        if r.day == st.day {
            day = day.saturating_add(1);
            cost += finite_nonnegative(r.est_cost);
        }
        if r.hour == st.hour {
            hour = hour.saturating_add(1);
        }
    }
    (hour, day, cost)
}

impl crate::counters::CounterMerge for QuotaState {
    fn merge_owned(mut a: Self, mut b: Self, _now_unix: f64, _keep_secs: Option<f64>) -> Self {
        use std::collections::btree_map::Entry;

        roll(&mut a);
        roll(&mut b);
        // 以原地 a 作为输出，逐字段搬原 max/冲突规则，避免三次整份深拷贝。
        a.calls_today = a.calls_today.max(b.calls_today);
        a.calls_this_hour = a.calls_this_hour.max(b.calls_this_hour);
        a.cost_today = max_f64(
            finite_nonnegative(a.cost_today),
            finite_nonnegative(b.cost_today),
        );
        a.month_cost = max_f64(
            finite_nonnegative(a.month_cost),
            finite_nonnegative(b.month_cost),
        );
        a.prompt_tokens_today = a.prompt_tokens_today.max(b.prompt_tokens_today);
        a.completion_tokens_today = a.completion_tokens_today.max(b.completion_tokens_today);
        a.cache_hit_tokens_today = a.cache_hit_tokens_today.max(b.cache_hit_tokens_today);
        a.judge_calls_today = a.judge_calls_today.max(b.judge_calls_today);
        a.judge_cost_today = max_f64(
            finite_nonnegative(a.judge_cost_today),
            finite_nonnegative(b.judge_cost_today),
        );
        for (name, stat) in b.by_model {
            let dst = a.by_model.entry(name).or_default();
            dst.calls = dst.calls.max(stat.calls);
            dst.prompt_tokens = dst.prompt_tokens.max(stat.prompt_tokens);
            dst.completion_tokens = dst.completion_tokens.max(stat.completion_tokens);
            dst.cache_hit_tokens = dst.cache_hit_tokens.max(stat.cache_hit_tokens);
            dst.cost = max_f64(finite_nonnegative(dst.cost), finite_nonnegative(stat.cost));
        }
        for (id, res) in b.reservations {
            match a.reservations.entry(id) {
                Entry::Vacant(slot) => {
                    slot.insert(res);
                }
                Entry::Occupied(mut slot) => {
                    if slot.get().created_unix < res.created_unix {
                        slot.insert(res);
                    }
                }
            }
        }
        a
    }
}

/// 配额超限的原因。
#[derive(Debug, Clone, PartialEq)]
pub enum QuotaExceeded {
    /// 这一小时调用太多
    PerHour {
        used: u32,
        limit: u32,
    },
    /// 今天调用太多
    PerDay {
        used: u32,
        limit: u32,
    },
    /// 今天花钱太多
    Cost {
        used: f64,
        limit: f64,
    },
    StateUnavailable(String),
}

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StateUnavailable(e) => {
                write!(f, "无法读取配额，请检查 wxlink-llm-quota.json：{e}")
            }
            Self::PerHour { used, limit } => {
                write!(f, "这一小时已调用 {used} 次（上限 {limit}）")
            }
            Self::PerDay { used, limit } => {
                write!(f, "今天已调用 {used} 次（上限 {limit}）")
            }
            Self::Cost { used, limit } => {
                write!(f, "今天已花费约 {used:.2} 元（上限 {limit:.2}）")
            }
        }
    }
}

/// 日期/小时的编号。
///
/// # 为什么用本地时间
///
/// 配额是给人看的，「今天的配额」应当按用户所在时区的自然日算。
/// 用 UTC 的话，中国用户在早上 8 点才会重置 —— 很奇怪。
fn day_hour_now() -> (i64, i64) {
    let (y, mo, d, h) = crate::ratelimit::local_civil_now();
    let day = y * 10_000 + mo * 100 + d;
    let hour = day * 100 + h;
    (day, hour)
}

#[cfg(not(test))]
pub use wxlink_paths::quota_file as state_path;
#[cfg(test)]
pub fn state_path() -> PathBuf {
    // IDE 单跑测试可能绕过 build.bat，fresh() 不得删除用户的配额记录。
    let name = format!("wxlink-test-quota-{}.json", std::process::id());
    std::env::temp_dir().join(name)
}

fn load_state() -> QuotaState {
    crate::counters::snapshot(&state_path())
}

/// 把状态滚动到当前时刻（跨小时/跨日时归零）。
fn roll(st: &mut QuotaState) {
    let (day, hour) = day_hour_now();
    roll_at(st, day, hour);
}

fn roll_at(st: &mut QuotaState, day: i64, hour: i64) {
    let month = day / 100;
    if st.month != month {
        // 升级前的旧状态文件 month=0 且属于今天：保留今天已发生的费用进月度，不把当天账清零漏记
        if st.month == 0 && st.day == day {
            st.month_cost = st.month_cost.max(st.cost_today);
        } else {
            st.month_cost = 0.0;
        }
        st.month = month;
    }
    if st.day != day {
        st.day = day;
        st.calls_today = 0;
        st.cost_today = 0.0;
        st.prompt_tokens_today = 0;
        st.completion_tokens_today = 0;
        st.cache_hit_tokens_today = 0;
        st.judge_calls_today = 0;
        st.judge_cost_today = 0.0;
        st.by_model.clear();
    }
    if st.hour != hour {
        st.hour = hour;
        st.calls_this_hour = 0;
    }
}

/// 检查配额。**不消耗**配额。
///
/// 调用方应当：先 `check`，确认放行后再 `consume`。
///
/// # 为什么要分成两步
///
/// 因为调用可能失败（网络超时）。失败的那次不该计入配额，
/// 否则网络抖动会白白消耗配额，用户会遇到「明明没聊几句却没额度了」。
pub fn check(cfg: &QuotaConfig) -> Result<(), QuotaExceeded> {
    check_at(&state_path(), cfg)
}

/// 在指定的配额状态文件上检查配额（语义与 `check` 完全一致，但不落盘、不消耗）。
///
/// # 为什么需要路径参数
///
/// 默认路径是全进程/全用户共享的一份配额文件。测试或多个隔离实例同时跑时，
/// 共用默认路径会互相抢配额；显式传入路径后各自独立计数，互不污染，
/// 也绝不触碰默认配额文件。
pub fn check_at(path: &Path, cfg: &QuotaConfig) -> Result<(), QuotaExceeded> {
    if !cfg.enabled {
        return Ok(());
    }
    let mut st =
        crate::counters::read(path).map_err(|e| QuotaExceeded::StateUnavailable(e.to_string()))?;
    roll(&mut st);

    let (hour_extra, day_extra, cost_extra) = reservation_usage(&st, now_unix_i64());
    let used_hour = st.calls_this_hour.saturating_add(hour_extra);
    let used_day = st.calls_today.saturating_add(day_extra);
    let used_cost = st.cost_today + cost_extra;
    if used_hour >= cfg.hour_limit() {
        return Err(QuotaExceeded::PerHour {
            used: used_hour,
            limit: cfg.hour_limit(),
        });
    }
    if used_day >= cfg.day_limit() {
        return Err(QuotaExceeded::PerDay {
            used: used_day,
            limit: cfg.day_limit(),
        });
    }
    if used_cost >= cfg.cost_limit() {
        return Err(QuotaExceeded::Cost {
            used: used_cost,
            limit: cfg.cost_limit(),
        });
    }
    Ok(())
}

/// 消耗一次配额。
///
/// `chars_in`：送进模型的字符数；`chars_out`：模型返回的字符数。
/// 用于估算花费。
pub fn consume(cfg: &QuotaConfig, chars_in: usize, chars_out: usize) {
    consume_usage_at(&state_path(), cfg, None, (chars_in, chars_out));
}

/// 在指定的配额状态文件上记一次成功调用（与 `consume` 共用文件锁与原子替换）。
///
/// `usage` 为 `Some((prompt_tokens, completion_tokens))` 时按模型返回的真实 token 数
/// 计费（单价沿用 `COST_PER_1K_TOKENS`）；为 `None`（上游未返回 usage）时退回按
/// `fallback_chars` 的 `(chars_in, chars_out)` 字符估算，避免「没给 usage 就免费」。
/// 配额未启用（`enabled = false`）时不写文件。
pub fn consume_usage_at(
    path: &Path,
    cfg: &QuotaConfig,
    usage: Option<(u64, u64)>,
    fallback_chars: (usize, usize),
) {
    if !cfg.enabled {
        return;
    }
    if let Err(e) = crate::counters::update(path, |st: &mut QuotaState| {
        roll(st);
        st.calls_today += 1;
        st.calls_this_hour += 1;
        st.cost_today += match usage {
            Some((prompt_tokens, completion_tokens)) => {
                estimate_token_cost(prompt_tokens, completion_tokens)
            }
            None => estimate_cost(fallback_chars.0, fallback_chars.1),
        };
    }) {
        tracing::warn!("配额计数未保存 {}：{e}", path.display());
    }
}

/// 一次已发生调用的完整记账明细（现金费用已由 `LlmRunner` 按模型单价与计费模式算好）。
#[derive(Debug, Clone, Default)]
pub struct CallRecord {
    /// 实际应答的模型名（用于 `by_model` 分模型统计；空串则不细分模型）。
    pub model: String,
    /// 是否后台判断（心情/记忆 judge）调用。
    pub is_judge: bool,
    /// 本次现金花费（元）。包月订阅/免费模型传 0.0（不重复计入按 token 现金账单）。
    pub cost: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_tokens: u64,
}

/// 原子记录一次调用的详细台账（文件锁内滚动日期/月份并一次性写入）。
pub fn record_call_at(path: &Path, cfg: &QuotaConfig, rec: &CallRecord) {
    if !cfg.enabled {
        return;
    }
    if let Err(e) = crate::counters::update(path, |st: &mut QuotaState| {
        apply_call_record(st, rec);
    }) {
        tracing::warn!("配额详细台账未保存 {}：{e}", path.display());
    }
}

fn apply_call_record(st: &mut QuotaState, rec: &CallRecord) {
    let cost = finite_nonnegative(rec.cost);
    roll(st);
    prune_reservations(st, now_unix_i64());
    st.calls_today = st.calls_today.saturating_add(1);
    st.calls_this_hour = st.calls_this_hour.saturating_add(1);
    st.cost_today += cost;
    st.month_cost += cost;
    st.prompt_tokens_today = st.prompt_tokens_today.saturating_add(rec.prompt_tokens);
    st.completion_tokens_today = st
        .completion_tokens_today
        .saturating_add(rec.completion_tokens);
    st.cache_hit_tokens_today = st
        .cache_hit_tokens_today
        .saturating_add(rec.cache_hit_tokens);
    if rec.is_judge {
        st.judge_calls_today = st.judge_calls_today.saturating_add(1);
        st.judge_cost_today += cost;
    }
    let m = rec.model.trim();
    if !m.is_empty() && (st.by_model.len() < 64 || st.by_model.contains_key(m)) {
        let e = st.by_model.entry(m.to_string()).or_default();
        e.calls = e.calls.saturating_add(1);
        e.prompt_tokens = e.prompt_tokens.saturating_add(rec.prompt_tokens);
        e.completion_tokens = e.completion_tokens.saturating_add(rec.completion_tokens);
        e.cache_hit_tokens = e.cache_hit_tokens.saturating_add(rec.cache_hit_tokens);
        e.cost += cost;
    }
}

static RESERVATION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 跨进程/跨线程原子配额预占句柄：成功调 `commit` 转为实记账；失败、取消或 panic 时 Drop 自动释放预占。
#[derive(Debug)]
pub struct QuotaReservation {
    id: String,
    path: PathBuf,
    completed: bool,
}

impl QuotaReservation {
    pub fn commit(mut self, _cfg: &QuotaConfig, rec: &CallRecord) {
        if self.completed {
            return;
        }
        self.completed = true;
        if let Err(e) = crate::counters::update(&self.path, |st: &mut QuotaState| {
            st.reservations.remove(&self.id);
            apply_call_record(st, rec);
        }) {
            tracing::warn!("配额预占提交失败 {}：{e}", self.path.display());
        }
    }
}

impl Drop for QuotaReservation {
    fn drop(&mut self) {
        if !self.completed {
            let _ = crate::counters::update_dirty(&self.path, |st: &mut QuotaState| {
                st.reservations.remove(&self.id).is_some()
            });
        }
    }
}

pub fn reserve_at(
    path: &Path,
    cfg: &QuotaConfig,
    est_cost: f64,
) -> Result<QuotaReservation, QuotaExceeded> {
    if !cfg.enabled {
        return Ok(QuotaReservation {
            id: String::new(),
            path: path.to_path_buf(),
            completed: true,
        });
    }
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        now_unix_i64(),
        RESERVATION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let est_cost = finite_nonnegative(est_cost);
    let now_unix = now_unix_i64();
    let mut decision: Option<Result<(), QuotaExceeded>> = None;
    let update_result = crate::counters::update_dirty(path, |st: &mut QuotaState| {
        // roll 仅在日/时/月编号变化时改字段，prune 只删预占：据此精确判断前置清理是否改过 st，
        // 避免为拒绝预占时的无变更场景 clone 全量比较或重写双镜像。
        let before_day = st.day;
        let before_hour = st.hour;
        let before_month = st.month;
        let before_res_len = st.reservations.len();
        roll(st);
        prune_reservations(st, now_unix);
        let bookkeeping_dirty = st.day != before_day
            || st.hour != before_hour
            || st.month != before_month
            || st.reservations.len() != before_res_len;
        let (hour_extra, day_extra, cost_extra) = reservation_usage(st, now_unix);
        let used_hour = st.calls_this_hour.saturating_add(hour_extra);
        let used_day = st.calls_today.saturating_add(day_extra);
        let used_cost = st.cost_today + cost_extra;
        if used_hour >= cfg.hour_limit() {
            decision = Some(Err(QuotaExceeded::PerHour {
                used: used_hour,
                limit: cfg.hour_limit(),
            }));
            return bookkeeping_dirty;
        }
        if used_day >= cfg.day_limit() {
            decision = Some(Err(QuotaExceeded::PerDay {
                used: used_day,
                limit: cfg.day_limit(),
            }));
            return bookkeeping_dirty;
        }
        let cost_denied = if est_cost > 0.0 {
            used_cost + est_cost > cfg.cost_limit()
        } else {
            used_cost >= cfg.cost_limit()
        };
        if cost_denied {
            decision = Some(Err(QuotaExceeded::Cost {
                used: used_cost,
                limit: cfg.cost_limit(),
            }));
            return bookkeeping_dirty;
        }
        if st.reservations.len() >= 1024 {
            decision = Some(Err(QuotaExceeded::StateUnavailable(
                "配额在飞预占数量异常（达到 1024 上限），请检查是否有卡死任务".into(),
            )));
            return bookkeeping_dirty;
        }
        st.reservations.insert(
            id.clone(),
            QuotaReservationEntry {
                day: st.day,
                hour: st.hour,
                est_cost,
                created_unix: now_unix,
            },
        );
        decision = Some(Ok(()));
        true
    });
    if let Err(e) = update_result {
        return Err(QuotaExceeded::StateUnavailable(e.to_string()));
    }
    match decision {
        Some(Ok(())) => Ok(QuotaReservation {
            id,
            path: path.to_path_buf(),
            completed: false,
        }),
        Some(Err(e)) => Err(e),
        None => Err(QuotaExceeded::StateUnavailable("配额预占未产生判定".into())),
    }
}

/// 按真实 token 数估算一次调用的花费（元）。
pub fn estimate_token_cost(prompt_tokens: u64, completion_tokens: u64) -> f64 {
    let total_tokens = prompt_tokens.saturating_add(completion_tokens) as f64;
    total_tokens / 1000.0 * COST_PER_1K_TOKENS
}

/// 读取指定路径滚动到当前时间窗口后的配额状态（只读，不创建文件、不写回磁盘）。
pub fn read_state_at(path: &Path) -> QuotaState {
    let mut st = crate::counters::snapshot(path);
    roll(&mut st);
    st
}

/// 与 `snapshot` 相同格式的只读快照，但读取指定状态文件而不是默认路径。
pub fn snapshot_at(path: &Path, cfg: &QuotaConfig) -> serde_json::Value {
    let st = read_state_at(path);
    snapshot_json_of(&st, cfg, &path.display().to_string())
}

fn snapshot_json_of(st: &QuotaState, cfg: &QuotaConfig, path_display: &str) -> serde_json::Value {
    let cache_rate = if st.prompt_tokens_today > 0 {
        Some(
            ((st.cache_hit_tokens_today as f64 * 100.0 / st.prompt_tokens_today as f64) * 10.0)
                .round()
                / 10.0,
        )
    } else {
        None
    };
    serde_json::json!({
        "enabled": cfg.enabled,
        "calls_this_hour": st.calls_this_hour,
        "hour_limit": cfg.hour_limit(),
        "calls_today": st.calls_today,
        "day_limit": cfg.day_limit(),
        // 保留 4 位小数（单次调用可能只有 0.0001 元量级，2 位会四舍五入成 0.0）
        "cost_today": (st.cost_today * 10_000.0).round() / 10_000.0,
        "cost_limit": cfg.cost_limit(),
        "month_cost": (st.month_cost * 10_000.0).round() / 10_000.0,
        "prompt_tokens_today": st.prompt_tokens_today,
        "completion_tokens_today": st.completion_tokens_today,
        "cache_hit_tokens_today": st.cache_hit_tokens_today,
        "cache_hit_rate_percent": cache_rate,
        "judge_calls_today": st.judge_calls_today,
        "judge_cost_today": (st.judge_cost_today * 10_000.0).round() / 10_000.0,
        "by_model": st.by_model,
        "state_path": path_display,
    })
}

/// 估算一次调用的花费（元）。
///
/// # 近似方法
///
/// 中文 1 字约 1 token，英文约 4 字符 1 token。
/// 保守起见按 **1.5 汉字/token** 估（即低估 token 数 = 高估花费），
/// 宁可提前刹车也不要超支。
pub fn estimate_cost(chars_in: usize, chars_out: usize) -> f64 {
    let total_chars = chars_in + chars_out;
    // 保守：按 1.5 字符/token 估，即 chars/1.5 tokens
    let tokens = total_chars as f64 / 1.5;
    tokens / 1000.0 * COST_PER_1K_TOKENS
}

/// 只在内存中滚动统计窗口，避免诊断写回旧快照覆盖新计数。
pub fn snapshot(cfg: &QuotaConfig) -> serde_json::Value {
    let mut st = load_state();
    roll(&mut st);
    snapshot_json_of(&st, cfg, &state_path().display().to_string())
}

/// 清空配额状态（测试用）。
#[cfg(test)]
fn reset_state() {
    let _ = std::fs::remove_file(state_path());
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 测试要串行 —— 共享同一个状态文件，并行会互相干扰。
    /// 测试锁覆盖重置到断言的整个过程，生产文件锁只覆盖一次更新。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fresh() -> std::sync::MutexGuard<'static, ()> {
        let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_state();
        g
    }

    #[test]
    fn default_limits_are_bounded() {
        // 默认必须是**有上限**的 —— 默认不限等于没有保护
        let c = QuotaConfig::default();
        assert!(c.enabled, "默认就该启用配额");
        assert_eq!(c.hour_limit(), DEFAULT_CALLS_PER_HOUR);
        assert_eq!(c.day_limit(), DEFAULT_CALLS_PER_DAY);
        assert_eq!(c.cost_limit(), DEFAULT_DAILY_COST);
        assert!(c.hour_limit() > 0);
        assert!(c.day_limit() > c.hour_limit(), "日上限必须大于小时上限");
    }

    #[test]
    fn allows_when_under_limits() {
        let _g = fresh();
        let c = QuotaConfig::default();
        assert!(check(&c).is_ok());
        consume(&c, 100, 50);
        assert!(check(&c).is_ok(), "用了一次之后仍应允许");
    }

    #[test]
    fn hour_limit_triggers() {
        let _g = fresh();
        let c = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(2),
            calls_per_day: Some(100),
            daily_cost: Some(100.0),
        };
        consume(&c, 10, 10);
        consume(&c, 10, 10);
        match check(&c) {
            Err(QuotaExceeded::PerHour { used, limit }) => {
                assert_eq!(used, 2);
                assert_eq!(limit, 2);
            }
            other => panic!("应当触发小时上限，实际 {other:?}"),
        }
    }

    #[test]
    fn day_limit_triggers() {
        let _g = fresh();
        let c = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(1000),
            calls_per_day: Some(1),
            daily_cost: Some(100.0),
        };
        consume(&c, 10, 10);
        match check(&c) {
            Err(QuotaExceeded::PerDay { used, limit }) => {
                assert_eq!(used, 1);
                assert_eq!(limit, 1);
            }
            other => panic!("应当触发日上限，实际 {other:?}"),
        }
    }

    #[test]
    fn cost_limit_triggers() {
        let _g = fresh();
        let c = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(1000),
            calls_per_day: Some(1000),
            daily_cost: Some(0.001),
        };
        // 发一次就应该超过 0.001 元
        consume(&c, 10_000, 10_000);
        match check(&c) {
            Err(QuotaExceeded::Cost { used, limit }) => {
                assert!(used > 0.0);
                assert_eq!(limit, 0.001);
            }
            other => panic!("应当触发花费上限，实际 {other:?}"),
        }
    }

    #[test]
    fn disabled_bypasses_everything() {
        let _g = fresh();
        let c = QuotaConfig {
            enabled: false,
            calls_per_hour: Some(0),
            calls_per_day: Some(0),
            daily_cost: Some(0.0),
        };
        // 全设成 0 也不该拦
        assert!(check(&c).is_ok());
        consume(&c, 1_000_000, 1_000_000);
        assert!(check(&c).is_ok());
    }

    #[test]
    fn state_persists_across_reloads() {
        let _g = fresh();
        let c = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(3),
            calls_per_day: Some(100),
            daily_cost: Some(100.0),
        };
        consume(&c, 10, 10);
        consume(&c, 10, 10);

        // 模拟进程重启：重新从磁盘读
        let st = load_state();
        assert_eq!(st.calls_today, 2, "计数必须落盘，否则重启就清零");
        assert_eq!(st.calls_this_hour, 2);
    }

    #[test]
    fn cost_estimate_is_conservative() {
        // 宁可高估不要低估 —— 低估会让配额形同虚设
        let c = estimate_cost(1000, 1000);
        assert!(c > 0.0);
        // 2000 字符 ≈ 1333 token ≈ 0.0027 元
        assert!(c > 0.002 && c < 0.01, "估算值不合理: {c}");
    }

    #[test]
    fn longer_conversations_cost_more() {
        assert!(estimate_cost(100, 100) < estimate_cost(1000, 1000));
    }

    #[test]
    fn corrupt_quota_is_not_unused_quota() {
        let _g = fresh();
        std::fs::write(state_path(), b"{").unwrap();
        assert!(matches!(
            check(&QuotaConfig::default()),
            Err(QuotaExceeded::StateUnavailable(_))
        ));
        reset_state();
    }

    #[test]
    fn snapshot_does_not_create_or_roll_over_files() {
        let _g = fresh();
        let cfg = QuotaConfig::default();
        let path = state_path();
        assert_eq!(snapshot(&cfg)["calls_today"], 0);
        assert!(!path.exists());
        let old = br#"{"day":20000101,"hour":2000010101,"calls_today":8,"calls_this_hour":3}"#;
        std::fs::write(&path, old).unwrap();
        assert_eq!(load_state().calls_today, 8);
        assert_eq!(snapshot(&cfg)["calls_today"], 0);
        assert_eq!(std::fs::read(path).unwrap(), old);
    }

    #[test]
    fn snapshot_reports_all_fields() {
        let _g = fresh();
        let c = QuotaConfig::default();
        consume(&c, 100, 100);
        let v = snapshot(&c);
        // 花费不能因为四舍五入变成 0 —— 用户会以为没花钱
        assert!(
            v["cost_today"].as_f64().unwrap_or(0.0) > 0.0,
            "一次调用后花费必须可显示，不能是 0: {}",
            v["cost_today"]
        );
        for key in [
            "enabled",
            "calls_this_hour",
            "hour_limit",
            "calls_today",
            "day_limit",
            "cost_today",
            "cost_limit",
            "state_path",
        ] {
            assert!(v.get(key).is_some(), "snapshot 缺字段 {key}");
        }
        assert_eq!(v["calls_today"], 1);
    }

    #[test]
    fn exceeded_message_is_human_readable() {
        // 错误信息要给用户看，不能是英文标识符
        let e = QuotaExceeded::PerHour {
            used: 30,
            limit: 30,
        };
        let s = e.to_string();
        assert!(s.contains("30"), "{s}");
        assert!(s.contains("小时"), "{s}");

        let e = QuotaExceeded::Cost {
            used: 5.5,
            limit: 5.0,
        };
        let s = e.to_string();
        assert!(s.contains("5.5"), "{s}");
        assert!(s.contains("元"), "{s}");
    }

    fn isolated_path(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "wxlink-quota-at-test-{}-{tag}-{seq}.json",
            std::process::id()
        ))
    }

    fn cleanup_path(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn at_path_uses_real_tokens_then_char_fallback() {
        let path = isolated_path("tokens");
        cleanup_path(&path);
        let cfg = QuotaConfig::default();
        assert!(check_at(&path, &cfg).is_ok());

        // 真实 token：2000 token 按 COST_PER_1K_TOKENS = 0.002 计费 = 0.004 元，
        // 故意给一个极小的字符兜底，证明走的是 token 分支而不是字符分支。
        consume_usage_at(&path, &cfg, Some((1000, 1000)), (1, 1));
        let st = read_state_at(&path);
        assert_eq!(st.calls_today, 1);
        let expected_tokens = estimate_token_cost(1000, 1000);
        assert!((st.cost_today - expected_tokens).abs() < 1e-12, "{st:?}");

        // 无 usage：退回字符估算。
        consume_usage_at(&path, &cfg, None, (300, 300));
        let st2 = read_state_at(&path);
        assert_eq!(st2.calls_today, 2);
        let expected_total = expected_tokens + estimate_cost(300, 300);
        assert!((st2.cost_today - expected_total).abs() < 1e-12, "{st2:?}");
        assert_eq!(snapshot_at(&path, &cfg)["calls_today"], 2);
        cleanup_path(&path);
    }

    #[test]
    fn check_at_isolates_independent_files() {
        let p1 = isolated_path("iso-a");
        let p2 = isolated_path("iso-b");
        cleanup_path(&p1);
        cleanup_path(&p2);
        let cfg = QuotaConfig {
            enabled: true,
            calls_per_hour: Some(1),
            calls_per_day: Some(10),
            daily_cost: Some(100.0),
        };
        consume_usage_at(&p1, &cfg, None, (10, 10));
        assert!(matches!(
            check_at(&p1, &cfg),
            Err(QuotaExceeded::PerHour { used: 1, limit: 1 })
        ));
        assert!(check_at(&p2, &cfg).is_ok(), "独立路径不能被另一个路径耗尽");
        cleanup_path(&p1);
        cleanup_path(&p2);
    }

    #[test]
    fn detailed_ledger_rolls_day_and_month_cleanly() {
        let mut st = QuotaState {
            day: 20261225,
            hour: 2026122510,
            month: 202612,
            calls_today: 3,
            calls_this_hour: 1,
            cost_today: 1.5,
            month_cost: 12.5,
            prompt_tokens_today: 300,
            completion_tokens_today: 60,
            cache_hit_tokens_today: 100,
            judge_calls_today: 1,
            judge_cost_today: 0.2,
            ..Default::default()
        };
        st.by_model.insert(
            "m1".into(),
            ModelDayStat {
                calls: 3,
                cost: 1.5,
                ..Default::default()
            },
        );

        // 同一天跨小时：小时清零，日/月不动
        roll_at(&mut st, 20261225, 2026122511);
        assert_eq!(st.calls_this_hour, 0);
        assert_eq!(st.calls_today, 3);
        assert_eq!(st.month_cost, 12.5);

        // 跨日同月：日统计与 by_model 清零，月累计保留
        roll_at(&mut st, 20261226, 2026122600);
        assert_eq!(st.day, 20261226);
        assert_eq!(st.calls_today, 0);
        assert_eq!(st.cost_today, 0.0);
        assert!(st.by_model.is_empty());
        assert_eq!(st.judge_cost_today, 0.0);
        assert!((st.month_cost - 12.5).abs() < 1e-9);

        // 跨月：月累计清零
        roll_at(&mut st, 20270101, 2027010100);
        assert_eq!(st.month, 202701);
        assert_eq!(st.month_cost, 0.0);
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn unique_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wxlink-quota-res-{tag}-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn clean(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn concurrent_call_reservations_allow_exactly_one_slot() {
        let path = unique_path("one-slot");
        let cfg = QuotaConfig {
            calls_per_day: Some(1),
            calls_per_hour: Some(10),
            daily_cost: Some(100.0),
            ..Default::default()
        };
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                let b = barrier.clone();
                let c = cfg.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let res = reserve_at(&p, &c, 0.1);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    res.is_ok()
                    // 失败模拟：guard 在返回前 Drop 释放预占，不消耗配额
                })
            })
            .collect();
        let ok_count = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|x| *x)
            .count();
        assert_eq!(ok_count, 1, "剩余 1 次额度最多只能放行 1 个并发预占");

        // 释放后额度恢复；再提交一次后正式耗尽。
        let r = reserve_at(&path, &cfg, 0.1).unwrap();
        assert!(
            reserve_at(&path, &cfg, 0.1).is_err(),
            "在飞预占必须被后续请求看到"
        );
        r.commit(
            &cfg,
            &CallRecord {
                model: "m".into(),
                is_judge: false,
                cost: 0.2,
                prompt_tokens: 10,
                completion_tokens: 5,
                cache_hit_tokens: 0,
            },
        );
        assert_eq!(snapshot_at(&path, &cfg)["calls_today"], 1);
        assert!(reserve_at(&path, &cfg, 0.1).is_err());
        clean(&path);
    }

    #[test]
    fn cost_reservation_prevents_concurrent_daily_budget_breach() {
        let path = unique_path("cost");
        let cfg = QuotaConfig {
            calls_per_day: Some(100),
            calls_per_hour: Some(100),
            daily_cost: Some(5.0),
            ..Default::default()
        };
        let barrier = Arc::new(Barrier::new(8));
        // 必须先把 8 个线程全部 spawn 出来再统一 join：链式 map(join).collect 会逐个 spawn+join 在 barrier 上死等。
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                let b = barrier.clone();
                let c = cfg.clone();
                std::thread::spawn(move || {
                    b.wait();
                    reserve_at(&p, &c, 2.0).ok()
                })
            })
            .collect();
        let guards: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            guards.iter().filter(|g| g.is_some()).count(),
            2,
            "5 元上限每次预估 2 元最多同时预占 2 笔"
        );
        drop(guards);
        assert_eq!(read_state_at(&path).reservations.len(), 0);
        clean(&path);
    }

    #[test]
    fn crashed_reservation_expires_by_ttl_without_running_drop() {
        let path = unique_path("ttl");
        let cfg = QuotaConfig {
            calls_per_day: Some(1),
            calls_per_hour: Some(1),
            daily_cost: Some(100.0),
            ..Default::default()
        };
        let r = reserve_at(&path, &cfg, 0.1).unwrap();
        std::mem::forget(r); // 模拟进程崩溃直接消失，未执行 Drop
        assert!(reserve_at(&path, &cfg, 0.1).is_err());
        crate::counters::update(&path, |st: &mut QuotaState| {
            for entry in st.reservations.values_mut() {
                entry.created_unix -= RESERVATION_TTL_SECS + 5;
            }
        })
        .unwrap();
        let r2 = reserve_at(&path, &cfg, 0.1).expect("崩溃残留过 TTL 后应可回收槽位");
        assert_eq!(read_state_at(&path).reservations.len(), 1);
        drop(r2);
        clean(&path);
    }
}
