//! 发送限流策略与本地计数。
//!
//! # 为什么需要
//!
//! 实测连发 3 条消息耗时 0.35 / 0.35 / 0.41 秒，**完全没有节流**。
//! 人手动发消息不会这样 —— 打字、思考、切换会话都要时间。
//! 秒回 + 极稳定的间隔是非常强的机器人特征。
//!
//! # 设计原则
//!
//! **未配置 = 无上限**，保持原有行为不变。
//! 这是刻意的：限流属于"部署策略"，不该由库替使用者做决定。
//! 需要的人显式配置，不需要的人完全不受影响。
//!
//! # 三层限制
//!
//! | 限制 | 作用 | 典型值 |
//! |---|---|---|
//! | 最小间隔 | 两条消息之间至少隔多久 | 2~5 秒 |
//! | 单会话速率 | 对同一个人发太频繁 | 10 条/分钟 |
//! | 全局速率 | 所有会话加起来 | 30 条/分钟 |
//!
//! 三层是**同时**生效的，任何一层超限都会拒绝。
//!
//! # 为什么不直接 sleep
//!
//! 也可以阻塞等待到允许为止。但那样调用方不知道等了多久，
//! 而且 MCP 那边会让整个 worker 线程卡住。
//!
//! 这里选择**明确拒绝**并返回需要等多久（`retry_after_ms`），
//! 让调用方自己决定是等待还是放弃 —— 决策权交给上层。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 限流配置。所有字段默认 `None` = 不限制。
///
/// # `deny_unknown_fields`
///
/// 和 `BotConfig` 同理：拼错字段名（比如 `min_interval_sec` 少个 `s`）
/// 会被静默忽略，表现为"限流配了但完全不生效"，非常难查。
/// 加上之后启动/加载时直接报错。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    /// 两条消息之间至少间隔多少秒。
    ///
    /// `None` = 不限。建议 2~5 秒，模拟真人打字。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_interval_secs: Option<f64>,

    /// 每 `per_secs` 秒内，对**同一个会话**最多发几条。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_target_max: Option<u32>,

    /// 每 `per_secs` 秒内，**全局**最多发几条。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_max: Option<u32>,

    /// 统计窗口长度（秒）。默认 60。
    #[serde(default = "default_period")]
    pub per_secs: f64,

    /// 静音时段，格式 `HH:MM-HH:MM`（本地时间，可跨零点如 `23:00-07:00`）。
    ///
    /// 静音期间**一律拒绝发送** —— 凌晨三点秒回比什么都可疑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<String>,

    /// 配置文件解析失败时的原始错误（运行时字段，不参与 TOML 序列化）。
    ///
    /// # 为什么要有
    ///
    /// 解析失败时仍然返回默认实例（不限流），保证程序能跑起来。
    /// 但必须让用户知道"你的配置根本没生效"，否则限流这个安全功能形同虚设。
    /// `wxlink ratelimit` 会显式打印这个字段。
    #[serde(skip)]
    pub load_error: Option<String>,
}

fn default_period() -> f64 {
    60.0
}

impl RateLimit {
    /// 是否完全没配置（等于不限流）。
    pub fn is_disabled(&self) -> bool {
        self.min_interval_secs.is_none()
            && self.per_target_max.is_none()
            && self.global_max.is_none()
            && self.quiet_hours.is_none()
    }

    /// 按元数据 `(len, mtime)` 缓存加载限流配置，供高频构造 `Config::default()` 复用。
    /// 文件未改动时直接返回内存副本，避免每次 `Config::default()` 都全量读取并解析 TOML。
    pub fn load_cached_or_default(path: &std::path::Path) -> Self {
        type CacheEntry = (
            PathBuf,
            Option<(u64, Option<std::time::SystemTime>)>,
            RateLimit,
        );
        static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CacheEntry>>> =
            std::sync::OnceLock::new();

        let stamp = std::fs::metadata(path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));

        let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
        if let Ok(guard) = lock.lock() {
            if let Some((cached_path, cached_stamp, cached_cfg)) = guard.as_ref() {
                if cached_path == path && *cached_stamp == stamp {
                    return cached_cfg.clone();
                }
            }
        }

        let path_buf = path.to_path_buf();
        let cfg = Self::load_or_default(&path_buf);
        if let Ok(mut guard) = lock.lock() {
            *guard = Some((path_buf, stamp, cfg.clone()));
        }
        cfg
    }

    /// 从配置文件加载。文件不存在返回默认（不限流）。
    pub fn load_or_default(path: &PathBuf) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            // 文件不存在 = 不配置 = 不限流，这是正常情况
            return Self::default();
        };

        // ★ 解析失败必须显眼。
        //
        // 原来只有一条 tracing::warn，而默认日志级别是 warn 之上，
        // 结果就是：配置拼错了 -> 静默按"不限流"跑 -> 用户以为限流生效了。
        //
        // 实测（min_interval_sec 少写一个 s）：
        //   `wxlink ratelimit` 显示"已启用: true"，但 min_interval_secs: None
        //   —— 看起来配上了，实际完全没生效。
        //
        // 限流失效的后果是"可能被判定为机器人"，比启动失败严重，
        // 所以这里用 error 级别 + 把原因写进配置本身，让 `ratelimit` 命令能看到。
        match toml::from_str::<Self>(&text) {
            Ok(mut cfg) => {
                cfg.load_error = None;
                cfg
            }
            Err(e) => {
                // 这里**故意不打印**：错误会原样存进 `load_error`，
                // 由调用方（`wxlink ratelimit` / 启动横幅）决定怎么呈现。
                //
                // 直接 logging 会和调用方的输出重复两遍，而且 bot 是常驻进程，
                // 一条启动期 error 很容易被后续日志淹没 —— 存起来随时可查更可靠。
                //
                // ★ 不能用 ..Self::default()：
                //   derive(Default) 给 f64 的是 0.0，而 serde 的
                //   `#[serde(default = "default_period")]` 是 60.0 ——
                //   两者不一致，会导致解析失败后 per_secs = 0.0。
                //   虽然此时不限流（per_secs 用不到），但诊断输出会误导人。
                Self {
                    load_error: Some(format!("{e}")),
                    per_secs: default_period(),
                    ..Self::default()
                }
            }
        }
    }

    /// 解析静音时段，返回 (start_minute, end_minute)。
    ///
    /// 支持跨零点，例如 `23:00-07:00` -> (1380, 420)。
    fn quiet_range(&self) -> Option<(u32, u32)> {
        let s = self.quiet_hours.as_deref()?;
        let (a, b) = s.split_once('-')?;
        Some((parse_hhmm(a)?, parse_hhmm(b)?))
    }

    /// 当前时刻是否在静音时段。
    pub fn is_quiet_now(&self, now_minute: u32) -> bool {
        let Some((start, end)) = self.quiet_range() else {
            return false;
        };
        if start == end {
            return false;
        }
        if start < end {
            // 同一天内，如 01:00-07:00
            now_minute >= start && now_minute < end
        } else {
            // 跨零点，如 23:00-07:00
            now_minute >= start || now_minute < end
        }
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// 限流状态。
///
/// # 为什么必须落盘
///
/// 第一版用进程内 `static Mutex<RateState>`，**实测完全失效**：
///
/// ```text
/// $ wxlink send filehelper "LIMIT-1"   # 新进程，状态从零开始
/// $ wxlink send filehelper "LIMIT-2"   # 又一个新进程，还是从零开始
/// ```
///
/// CLI 每次调用都是独立进程，发完就退出 —— 进程内状态根本来不及累积。
/// MCP 虽然是长驻进程，但把状态放内存里会让两种入口行为不一致，
/// 那是更糟的问题。
///
/// 账本持久保存在用户级 `shared-state` 目录并在 `%TEMP%` 保留同锁镜像，**所有进程与运行根共享**。
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RateState {
    /// 上次成功发送的 Unix 时间戳（秒，含小数）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_send: Option<f64>,
    /// 每个会话的发送时间戳列表（只保留窗口内的）
    #[serde(default)]
    pub per_target: HashMap<String, Vec<f64>>,
    /// 全局发送时间戳列表
    #[serde(default)]
    pub global: Vec<f64>,
}

/// 状态文件路径。
#[cfg(not(test))]
pub use wxlink_paths::rate_state_file as state_path;
#[cfg(test)]
pub fn state_path() -> PathBuf {
    // 测试锁只对同一进程有效，不能与正在运行的客户端共用限流文件。
    let name = format!("wxlink-test-ratelimit-{}.json", std::process::id());
    std::env::temp_dir().join(name)
}

fn with_state(keep_secs: f64, change: impl FnOnce(&mut RateState)) {
    let path = state_path();
    // 保留至少一小时，长窗口仍须覆盖配置的 per_secs。
    let keep = keep_secs.max(3600.0);
    if let Err(e) = crate::counters::update_dirty_window(&path, keep, |st| {
        change(st);
        let now = now_secs();
        st.global.retain(|t| now - t < keep);
        st.per_target.retain(|_, times| {
            times.retain(|t| now - t < keep);
            !times.is_empty()
        });
        true
    }) {
        tracing::warn!("限流计数未保存 {}：{e}", path.display());
    }
}

fn load_state() -> RateState {
    crate::counters::snapshot(&state_path())
}

/// 当前 Unix 时间戳（秒，含小数）。
/// 把秒数说成人话（毫秒级要显示成毫秒，否则永远是"0.0 秒"）。
fn human_secs(s: f64) -> String {
    if s < 1.0 {
        format!("{} 毫秒", (s * 1000.0).round() as u64)
    } else {
        format!("{s:.1} 秒")
    }
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

impl Clone for RateState {
    fn clone(&self) -> Self {
        Self {
            last_send: self.last_send,
            per_target: self.per_target.clone(),
            global: self.global.clone(),
        }
    }
}

/// 限流拒绝的原因。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Denied {
    /// 机器可读的原因码
    pub reason: String,
    /// 人话说明
    pub message: String,
    /// 建议等待多少毫秒后重试（0 = 无法通过等待解决，比如静音时段）
    pub retry_after_ms: u64,
}

impl Denied {
    fn new(reason: &str, message: impl Into<String>, retry_ms: u64) -> Self {
        Self {
            reason: reason.to_string(),
            message: message.into(),
            retry_after_ms: retry_ms,
        }
    }
}

/// 当前本地时间的 (年, 月, 日, 时)。
///
/// # 为什么用 Win32 而不是第三方 crate
///
/// 只为拿个年月日，引入 `chrono` 或 `time` 是几百 KB 的依赖，
/// 而且它们还牵扯时区数据库。
///
/// `GetLocalTime` 直接给本地时间（已经算好时区和夏令时），
/// 是三行 unsafe 的事。
///
/// # 为什么这个函数要公开
///
/// `quota` 模块要按**自然日**归零配额，需要同一套本地时间。
#[cfg(windows)]
pub fn local_civil_now() -> (i64, i64, i64, i64) {
    // ★ GetLocalTime 在 System::SystemInformation 下，返回 SYSTEMTIME（不是 Result）。
    //   它在 System::Time 下**不存在** —— 找错过一次。
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    (
        st.wYear as i64,
        st.wMonth as i64,
        st.wDay as i64,
        st.wHour as i64,
    )
}

/// 当前本地时间的「午夜起分钟数」（0~1439），供 `check`/`try_reserve` 的 `now_minute` 参数使用。
#[cfg(windows)]
pub fn local_minute_of_day_now() -> u32 {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    st.wHour as u32 * 60 + st.wMinute as u32
}

#[cfg(not(windows))]
pub fn local_minute_of_day_now() -> u32 {
    ((now_secs() as u64 / 60) % 1440) as u32
}

/// 非 Windows 的兜底实现（本项目只支持 Windows，这里是编译占位）。
#[cfg(not(windows))]
pub fn local_civil_now() -> (i64, i64, i64, i64) {
    // 用 UTC 近似 —— 只影响配额归零的时刻，不影响功能正确性。
    let secs = now_secs() as i64;
    let days = secs.div_euclid(86_400);
    let hour = secs.rem_euclid(86_400) / 3600;
    // 1970-01-01 起的天数转年月日（简化版，够用）
    let (y, m, d) = civil_from_days(days);
    (y, m, d, hour)
}

#[cfg(not(windows))]
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

impl crate::counters::CounterMerge for RateState {
    fn merge_owned(mut a: Self, b: Self, now_unix: f64, keep_secs: Option<f64>) -> Self {
        use std::collections::hash_map::Entry;

        // 未指定窗口的只读合并保持原 24h 口径；写入事务传入窗口时收紧到该窗口，防旧镜像回灌。
        let window = keep_secs.unwrap_or(86_400.0).min(86_400.0);
        let keep_from = now_unix - window;
        let mut scratch = MergeTimeScratch::default();
        let merged_global = merge_times_into(&a.global, &b.global, keep_from, &mut scratch);
        a.global.clear();
        a.global.extend_from_slice(merged_global);

        // 仅在 a 出现的键也要按窗口过滤/去重/排序并剔除空表，与原全键并集结果保持一致。
        a.per_target.retain(|k, times| {
            if b.per_target.contains_key(k) {
                return true;
            }
            let merged = merge_times_into(times, &[], keep_from, &mut scratch);
            times.clear();
            times.extend_from_slice(merged);
            !times.is_empty()
        });

        // 两镜像都有的及仅在 b 的键直接在 a 上原地 entry 合并：不建 keys 集合、不清空重哈希整表。
        for (k, b_times) in b.per_target {
            match a.per_target.entry(k) {
                Entry::Occupied(mut entry) => {
                    let merged = merge_times_into(entry.get(), &b_times, keep_from, &mut scratch);
                    let times = entry.get_mut();
                    times.clear();
                    times.extend_from_slice(merged);
                    if times.is_empty() {
                        entry.remove();
                    }
                }
                Entry::Vacant(entry) => {
                    let merged = merge_times_into(&[], &b_times, keep_from, &mut scratch);
                    if !merged.is_empty() {
                        entry.insert(merged.to_vec());
                    }
                }
            }
        }
        a.last_send = match (a.last_send, b.last_send) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => a.global.last().copied(),
        };
        a
    }
}

#[derive(Default)]
struct MergeTimeScratch {
    max_counts: HashMap<u64, usize>,
    values: HashMap<u64, f64>,
    per_list: HashMap<u64, usize>,
    out: Vec<f64>,
}

/// 双镜像去重合并同一逻辑发送：按微秒桶的出现次数取 max（而非相加），桶值取最后写入者。
/// 外层复用 scratch 并在每次 clear() 保留桶容量；输出严格排序且各桶浮点值互不相同，多重集与旧实现一致。
fn merge_times_into<'a>(
    a: &[f64],
    b: &[f64],
    keep_from: f64,
    scratch: &'a mut MergeTimeScratch,
) -> &'a [f64] {
    scratch.max_counts.clear();
    scratch.values.clear();
    scratch.out.clear();
    for list in [a, b] {
        scratch.per_list.clear();
        for &t in list {
            if !t.is_finite() || t < keep_from {
                continue;
            }
            let key = (t * 1_000_000.0).round() as u64;
            *scratch.per_list.entry(key).or_default() += 1;
            scratch.values.insert(key, t);
        }
        for (&k, &count) in &scratch.per_list {
            let slot = scratch.max_counts.entry(k).or_default();
            *slot = (*slot).max(count);
        }
    }
    for (&k, &count) in &scratch.max_counts {
        if let Some(&v) = scratch.values.get(&k) {
            scratch.out.resize(scratch.out.len() + count, v);
        }
    }
    scratch
        .out
        .sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    &scratch.out
}

/// 在**发送之前**检查是否允许。
/// 返回 `Ok(())` 表示可以发；`Err(Denied)` 表示被拒。
///
/// # 注意
///
/// 这个函数**不改变状态** —— 只有真正发送成功后才调 `record_sent`。
/// 否则一次失败的重试也会占用配额。
pub fn check(cfg: &RateLimit, target: &str, now_minute: u32) -> Result<(), Denied> {
    if cfg.is_disabled() {
        return Ok(());
    }

    // 1) 静音时段（最先判断 —— 等待也没用）
    if let Some(d) = quiet_denied(cfg, now_minute) {
        return Err(d);
    }

    // 只读检测绝不写盘 —— 每次 status/发送前 check 都 rewrite JSON 纯属无谓 IO
    let mut st: RateState = crate::counters::read(&state_path()).map_err(|e| {
        Denied::new(
            "state_unavailable",
            format!("无法读取限流计数，请检查 wxlink-ratelimit.json：{e}"),
            0,
        )
    })?;
    evaluate_state(&mut st, cfg, target, now_secs())
}

fn quiet_denied(cfg: &RateLimit, now_minute: u32) -> Option<Denied> {
    cfg.is_quiet_now(now_minute).then(|| {
        Denied::new(
            "quiet_hours",
            format!(
                "当前处于静音时段 {}，拒绝发送（凌晨秒回是很明显的机器人特征）",
                cfg.quiet_hours.as_deref().unwrap_or("?")
            ),
            0,
        )
    })
}

fn evaluate_state(
    st: &mut RateState,
    cfg: &RateLimit,
    target: &str,
    now: f64,
) -> Result<(), Denied> {
    let period = cfg.per_secs.max(1.0);

    // 2) 最小间隔
    if let Some(min) = cfg.min_interval_secs {
        if let Some(last) = st.last_send {
            let elapsed = now - last;
            if elapsed < min {
                return Err(Denied::new(
                    "min_interval",
                    format!(
                        "距上条消息仅 {}，要求至少间隔 {:.1} 秒",
                        human_secs(elapsed.max(0.0)),
                        min
                    ),
                    ((min - elapsed) * 1000.0).max(0.0) as u64,
                ));
            }
        }
    }

    // 3) 单会话速率
    if let Some(max) = cfg.per_target_max {
        let rec = st.per_target.entry(target.to_string()).or_default();
        rec.retain(|t| now - t < period);
        if rec.len() as u32 >= max {
            let wait = rec
                .first()
                .map(|t| (period - (now - t)).max(0.0))
                .unwrap_or(period);
            return Err(Denied::new(
                "per_target",
                format!(
                    "会话 {target} 在 {:.0} 秒内已发 {} 条，上限 {}",
                    cfg.per_secs,
                    rec.len(),
                    max
                ),
                (wait * 1000.0) as u64,
            ));
        }
    }

    // 4) 全局速率
    if let Some(max) = cfg.global_max {
        st.global.retain(|t| now - t < period);
        if st.global.len() as u32 >= max {
            let wait = st
                .global
                .first()
                .map(|t| (period - (now - t)).max(0.0))
                .unwrap_or(period);
            return Err(Denied::new(
                "global",
                format!(
                    "全局 {:.0} 秒内已发 {} 条，上限 {}",
                    cfg.per_secs,
                    st.global.len(),
                    max
                ),
                (wait * 1000.0) as u64,
            ));
        }
    }

    Ok(())
}

/// 原子发送限流预占句柄：在文件锁内“检查 + 写入时间戳”一次完成，关闭 check→注入→record 之间的 TOCTOU。
///
/// 默认失败/未发出时由 Drop 回滚时间戳；若结果不确定（消息可能已送达），调用 `keep` 保留记账防重发。
#[derive(Debug)]
pub struct RateReservation {
    path: PathBuf,
    target: String,
    ts: f64,
    pending: bool,
}

impl RateReservation {
    pub fn keep(mut self) {
        self.pending = false;
    }
}

impl Drop for RateReservation {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        let _ = crate::counters::update_dirty(&self.path, |st: &mut RateState| {
            let mut changed = false;
            if let Some(times) = st.per_target.get_mut(&self.target) {
                if let Some(idx) = times.iter().position(|t| (t - self.ts).abs() < 1e-6) {
                    times.remove(idx);
                    changed = true;
                }
                if times.is_empty() {
                    st.per_target.remove(&self.target);
                }
            }
            if let Some(idx) = st.global.iter().position(|t| (t - self.ts).abs() < 1e-6) {
                st.global.remove(idx);
                changed = true;
            }
            let next_last = st
                .global
                .iter()
                .copied()
                .fold(None::<f64>, |acc, t| Some(acc.map_or(t, |m| m.max(t))));
            if next_last != st.last_send {
                st.last_send = next_last;
                changed = true;
            }
            changed
        });
    }
}

pub fn try_reserve(
    cfg: &RateLimit,
    target: &str,
    now_minute: u32,
) -> Result<RateReservation, Denied> {
    try_reserve_at(&state_path(), cfg, target, now_minute)
}

pub fn try_reserve_at(
    path: &Path,
    cfg: &RateLimit,
    target: &str,
    now_minute: u32,
) -> Result<RateReservation, Denied> {
    let legacy = crate::counters::legacy_mirror_for(path);
    try_reserve_paired(path, legacy.as_deref(), cfg, target, now_minute)
}

fn try_reserve_paired(
    path: &Path,
    legacy: Option<&Path>,
    cfg: &RateLimit,
    target: &str,
    now_minute: u32,
) -> Result<RateReservation, Denied> {
    if cfg.is_disabled() {
        return Ok(RateReservation {
            path: path.to_path_buf(),
            target: target.to_string(),
            ts: 0.0,
            pending: false,
        });
    }
    if let Some(d) = quiet_denied(cfg, now_minute) {
        return Err(d);
    }
    let ts = now_secs();
    let keep_secs = cfg.per_secs.max(3600.0);
    let cutoff = ts - keep_secs;
    let mut verdict: Option<Result<(), Denied>> = None;
    let update_res = crate::counters::update_paired_window(
        path,
        legacy,
        Some(keep_secs),
        |st: &mut RateState| {
            let keys_before = st.per_target.len();
            let items_before =
                st.global.len() + st.per_target.values().map(Vec::len).sum::<usize>();
            // 不按时间窗清理所有会话会把账本拖成 24h 时间戳仓库；保留 max(per_secs, 1h) 覆盖长窗口配置。
            st.global.retain(|t| *t >= cutoff);
            st.per_target.retain(|_, times| {
                times.retain(|t| *t >= cutoff);
                !times.is_empty()
            });
            match evaluate_state(st, cfg, target, ts) {
                Ok(()) => {
                    st.last_send = Some(ts);
                    st.global.push(ts);
                    st.per_target
                        .entry(target.to_string())
                        .or_default()
                        .push(ts);
                    verdict = Some(Ok(()));
                    true
                }
                Err(d) => {
                    // 拒绝路径只删不增：长度对比即可精确判断是否无变更，省掉整份状态 clone。
                    let items_after =
                        st.global.len() + st.per_target.values().map(Vec::len).sum::<usize>();
                    let dirty = st.per_target.len() != keys_before || items_after != items_before;
                    verdict = Some(Err(d));
                    dirty
                }
            }
        },
    );
    if let Err(e) = update_res {
        return Err(Denied::new(
            "state_unavailable",
            format!("无法更新限流计数 wxlink-ratelimit.json：{e}"),
            0,
        ));
    }
    match verdict {
        Some(Ok(())) => Ok(RateReservation {
            path: path.to_path_buf(),
            target: target.to_string(),
            ts,
            pending: true,
        }),
        Some(Err(d)) => Err(d),
        None => Err(Denied::new("state_unavailable", "限流预占未产生判定", 0)),
    }
}

/// 记录一次成功发送（按配置窗口保留历史时间戳）。
pub fn record_sent_for_window(target: &str, window_secs: f64) {
    with_state(window_secs, |st| {
        let now = now_secs();
        st.last_send = Some(now);
        st.global.push(now);
        st.per_target
            .entry(target.to_string())
            .or_default()
            .push(now);
    });
}

/// 记录一次成功发送（使用默认至少 1 小时的保留窗口）。
pub fn record_sent(target: &str) {
    record_sent_for_window(target, 3600.0);
}

/// 当前限流状态快照（诊断用）。
pub fn snapshot() -> serde_json::Value {
    let st = load_state();
    let now = now_secs();
    serde_json::json!({
        "last_send_ago_secs": st.last_send.map(|t| (now - t).max(0.0)),
        "global_recent": st.global.iter().filter(|t| now - **t < 60.0).count(),
        "targets_tracked": st.per_target.len(),
        "state_path": state_path().display().to_string(),
    })
}

/// 清空状态（测试用）。
#[cfg(test)]
fn reset_state() {
    with_state(3600.0, |st| {
        st.last_send = None;
        st.global.clear();
        st.per_target.clear();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_min_interval(secs: f64) -> RateLimit {
        RateLimit {
            min_interval_secs: Some(secs),
            ..Default::default()
        }
    }

    /// 限流测试必须**串行**跑。
    ///
    /// # 为什么
    ///
    /// 状态是落盘到 `%TEMP%\wxlink-ratelimit.json` 的（CLI 每次都是新进程，
    /// 只能这样共享），而 `cargo test` 默认多线程并行跑同一个二进制里的测试。
    ///
    /// 于是 A 测试刚 `fresh()` 清空，B 测试并发 `record_sent` 又写进去 ——
    /// 表现为**随机**失败（实测 5 次里挂 4 次，且每次挂的用例还不一样）。
    ///
    /// 这不是代码 bug，是测试之间共享了进程外状态。用进程内互斥锁串起来。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试先拿锁再清状态，返回的 guard 要 bind 住（`let _g = fresh();`）。
    ///
    /// ★ 必须绑定：写成裸 `fresh();` 会让 guard 立刻析构，锁当场释放，
    ///   等于没加锁。
    fn fresh() -> std::sync::MutexGuard<'static, ()> {
        // 前面的测试 panic 会毒化锁，但这里只要互斥语义，中毒无所谓
        let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_state();
        g
    }

    #[test]
    fn corrupt_rate_state_blocks_enabled_checks() {
        let _g = fresh();
        std::fs::write(state_path(), b"{").unwrap();
        let error = check(&cfg_min_interval(1.0), "fixture", 720).unwrap_err();
        std::fs::remove_file(state_path()).unwrap();
        assert_eq!(error.reason, "state_unavailable");
    }

    #[test]
    fn disabled_by_default() {
        // ★ 核心约定：未配置 = 无上限
        let c = RateLimit::default();
        assert!(c.is_disabled());
        let _g = fresh();
        for _ in 0..100 {
            assert!(check(&c, "anyone", 720).is_ok());
        }
    }

    #[test]
    fn min_interval_blocks_second_send() {
        let _g = fresh();
        let c = cfg_min_interval(10.0);
        assert!(check(&c, "a", 720).is_ok());
        record_sent("a");
        let denied = check(&c, "a", 720).expect_err("应该被拒");
        assert_eq!(denied.reason, "min_interval");
        assert!(denied.retry_after_ms > 0);
    }

    #[test]
    fn per_target_limit() {
        let _g = fresh();
        let c = RateLimit {
            per_target_max: Some(2),
            per_secs: 60.0,
            ..Default::default()
        };
        assert!(check(&c, "a", 720).is_ok());
        record_sent("a");
        assert!(check(&c, "a", 720).is_ok());
        record_sent("a");
        let d = check(&c, "a", 720).expect_err("第三条应被拒");
        assert_eq!(d.reason, "per_target");
        // 不同目标不受影响
        assert!(check(&c, "b", 720).is_ok());
    }

    #[test]
    fn global_limit() {
        let _g = fresh();
        let c = RateLimit {
            global_max: Some(2),
            per_secs: 60.0,
            ..Default::default()
        };
        record_sent("a");
        record_sent("b");
        let d = check(&c, "c", 720).expect_err("全局超限应被拒");
        assert_eq!(d.reason, "global");
    }

    #[test]
    fn quiet_hours_same_day() {
        let c = RateLimit {
            quiet_hours: Some("01:00-07:00".into()),
            ..Default::default()
        };
        let _g = fresh();
        // 01:00-07:00 是同一天内的区间：00:00 不在里面（跨零点的是另一种情况）
        assert!(!c.is_quiet_now(0), "00:00 不在 01:00-07:00 内");
        assert!(c.is_quiet_now(60), "01:00 是起点，算在内");
        assert!(c.is_quiet_now(120), "02:00 在静音段内");
        assert!(c.is_quiet_now(419), "06:59 在静音段内");
        assert!(!c.is_quiet_now(420), "07:00 是终点，不算在内");
        assert!(!c.is_quiet_now(480), "08:00 已出静音段");
        assert!(!c.is_quiet_now(1380), "23:00 不在 01:00-07:00 内");
    }

    #[test]
    fn quiet_hours_cross_midnight() {
        let c = RateLimit {
            quiet_hours: Some("23:00-07:00".into()),
            ..Default::default()
        };
        let _g = fresh();
        assert!(c.is_quiet_now(1400), "23:20 在静音段");
        assert!(c.is_quiet_now(30), "00:30 在静音段");
        assert!(!c.is_quiet_now(720), "12:00 不在");
    }

    #[test]
    fn quiet_hours_denies_with_no_retry() {
        let _g = fresh();
        let c = RateLimit {
            quiet_hours: Some("00:00-23:59".into()),
            ..Default::default()
        };
        let d = check(&c, "a", 720).expect_err("静音时段应拒绝");
        assert_eq!(d.reason, "quiet_hours");
        // 等待解决不了静音时段的问题
        assert_eq!(d.retry_after_ms, 0);
    }

    #[test]
    fn parses_hhmm() {
        assert_eq!(parse_hhmm("00:00"), Some(0));
        assert_eq!(parse_hhmm("23:59"), Some(1439));
        assert_eq!(parse_hhmm("7:5"), Some(425));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("abc"), None);
    }

    #[test]
    fn bad_config_is_disabled() {
        let c = RateLimit {
            quiet_hours: Some("garbage".into()),
            ..Default::default()
        };
        assert!(c.quiet_range().is_none());
        // 解析不了就当不限，不能因为配置写错把功能卡死
        let _g = fresh();
        assert!(check(&c, "a", 720).is_ok());
    }

    /// 解析失败必须留下痕迹 —— 否则"配了限流但没生效"完全看不出来。
    #[test]
    fn parse_failure_records_load_error() {
        let dir = std::env::temp_dir().join(format!("wxlink-rl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("bad.toml");
        // min_interval_sec 少写一个 s（真踩过的拼写错误）
        std::fs::write(&p, "min_interval_sec = 2\n").unwrap();

        let cfg = RateLimit::load_or_default(&p);
        let err = cfg.load_error.as_ref().expect("必须记录解析错误");
        assert!(
            err.contains("min_interval_sec"),
            "错误里应指出拼错的字段: {err}"
        );
        assert!(cfg.is_disabled(), "解析失败时按不限流运行");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 解析成功时 load_error 必须是 None。
    #[test]
    fn parse_success_has_no_load_error() {
        let dir = std::env::temp_dir().join(format!("wxlink-rl-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("good.toml");
        std::fs::write(&p, "min_interval_secs = 2.5\nper_target_max = 10\n").unwrap();

        let cfg = RateLimit::load_or_default(&p);
        assert!(cfg.load_error.is_none(), "{:?}", cfg.load_error);
        assert_eq!(cfg.min_interval_secs, Some(2.5));
        assert!(!cfg.is_disabled());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件不存在 = 未配置 = 不限流，且不该报错。
    #[test]
    fn missing_file_is_silent() {
        let p = std::env::temp_dir().join("wxlink-rl-definitely-not-exists.toml");
        let cfg = RateLimit::load_or_default(&p);
        assert!(cfg.load_error.is_none());
        assert!(cfg.is_disabled());
    }

    /// 解析失败时 per_secs 仍应是默认 60，而不是 derive(Default) 的 0.0。
    #[test]
    fn parse_failure_keeps_default_period() {
        let dir = std::env::temp_dir().join(format!("wxlink-rl-period-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("bad.toml");
        std::fs::write(&p, "bogus_field = 1\n").unwrap();

        let cfg = RateLimit::load_or_default(&p);
        assert_eq!(cfg.per_secs, 60.0, "默认窗口应是 60 秒，不是 0");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_is_read_only_and_does_not_write_state() {
        let _g = fresh();
        let path = state_path();
        let _ = std::fs::remove_file(&path);
        let cfg = RateLimit {
            per_target_max: Some(2),
            global_max: Some(5),
            ..Default::default()
        };
        assert!(check(&cfg, "wxid_a", 720).is_ok());
        assert!(
            !path.exists(),
            "只读 check() 不应主动创建或覆写限流状态文件"
        );

        record_sent_for_window("wxid_a", 7200.0);
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(check(&cfg, "wxid_a", 720).is_ok());
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after, "check() 不应修改已落盘的限流状态");
    }

    #[test]
    fn save_state_preserves_records_when_per_secs_exceeds_one_hour() {
        let _g = fresh();
        let now = now_secs();
        let st = RateState {
            last_send: Some(now - 5000.0),
            per_target: [("wxid_a".to_string(), vec![now - 5000.0, now - 10.0])]
                .into_iter()
                .collect(),
            global: vec![now - 5000.0, now - 10.0],
        };
        with_state(7200.0, |state| *state = st);
        let reloaded = load_state();
        assert_eq!(
            reloaded.global.len(),
            2,
            "per_secs = 7200 时 5000 秒前的记录必须保留"
        );
        assert_eq!(reloaded.per_target["wxid_a"].len(), 2);
    }

    #[test]
    fn merge_times_scratch_reuse_matches_reference_multiset() {
        fn reference_merge(a: &[f64], b: &[f64], keep_from: f64) -> Vec<f64> {
            let mut max_counts: HashMap<u64, usize> = HashMap::new();
            let mut values: HashMap<u64, f64> = HashMap::new();
            for list in [a, b] {
                let mut per_list: HashMap<u64, usize> = HashMap::new();
                for &t in list {
                    if !t.is_finite() || t < keep_from {
                        continue;
                    }
                    let key = (t * 1_000_000.0).round() as u64;
                    *per_list.entry(key).or_default() += 1;
                    values.insert(key, t);
                }
                for (k, count) in per_list {
                    let slot = max_counts.entry(k).or_default();
                    *slot = (*slot).max(count);
                }
            }
            let mut out = Vec::new();
            for (k, count) in max_counts {
                if let Some(&v) = values.get(&k) {
                    for _ in 0..count {
                        out.push(v);
                    }
                }
            }
            out.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
            out
        }

        fn next_rand(seed: &mut u64) -> u64 {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed
        }

        fn gen_list(seed: &mut u64, base: f64, keep_from: f64) -> Vec<f64> {
            let len = (next_rand(seed) % 60) as usize;
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                let r = next_rand(seed);
                match r % 32 {
                    0 => v.push(f64::NAN),
                    1 => v.push(f64::INFINITY),
                    2 => v.push(keep_from - 1.0 - (r % 1000) as f64),
                    _ => {
                        let slot = (r % 24) as f64;
                        // 同一微秒桶内不同浮点尾数用于覆盖 values[key] 最后写入者语义。
                        let jitter = ((r >> 8) % 3) as f64 * 1e-7;
                        v.push(base + slot * 0.001 + jitter);
                    }
                }
            }
            v
        }

        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let base = 1_700_000_000.0;
        let keep_from = base - 60.0;
        let mut scratch = MergeTimeScratch::default();
        for _ in 0..1000 {
            let a = gen_list(&mut seed, base, keep_from);
            let b = gen_list(&mut seed, base, keep_from);
            let expected = reference_merge(&a, &b, keep_from);
            let actual = merge_times_into(&a, &b, keep_from, &mut scratch).to_vec();
            assert_eq!(actual, expected, "scratch 复用合并多重集必须与旧算法一致");
        }
    }

    #[test]
    fn try_reserve_prunes_expired_window_across_mirrors_without_resurrection() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("wxlink-rl-prune-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let canon = dir.join("canon").join("rate.json");
        let legacy = dir.join("legacy").join("rate.json");
        std::fs::create_dir_all(canon.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();

        let now = now_secs();
        let stale_25h = now - 25.0 * 3600.0;
        let old_2h = now - 2.0 * 3600.0;
        let recent = now - 10.0;

        let canon_init = RateState {
            last_send: Some(recent),
            per_target: [
                ("active".to_string(), vec![recent]),
                ("canon_old".to_string(), vec![stale_25h, old_2h]),
                ("canon_only_recent".to_string(), vec![recent]),
            ]
            .into_iter()
            .collect(),
            global: vec![stale_25h, old_2h, recent],
        };
        let legacy_init = RateState {
            last_send: Some(recent),
            per_target: [
                ("active".to_string(), vec![recent]),
                ("legacy_old".to_string(), vec![stale_25h, old_2h]),
                ("legacy_only_recent".to_string(), vec![recent]),
            ]
            .into_iter()
            .collect(),
            global: vec![stale_25h, recent],
        };
        std::fs::write(&canon, serde_json::to_vec(&canon_init).unwrap()).unwrap();
        std::fs::write(&legacy, serde_json::to_vec(&legacy_init).unwrap()).unwrap();

        let cfg_60 = RateLimit {
            per_target_max: Some(10),
            global_max: Some(100),
            per_secs: 60.0,
            ..Default::default()
        };
        try_reserve_paired(&canon, Some(&legacy), &cfg_60, "active", 720)
            .unwrap()
            .keep();

        assert_eq!(
            std::fs::read(&canon).unwrap(),
            std::fs::read(&legacy).unwrap(),
            "裁剪后双镜像必须一致"
        );
        for p in [&canon, &legacy] {
            let raw: RateState = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
            assert_eq!(
                raw.global.len(),
                2,
                "只应保留 recent 与新预占时间戳: {raw:?}"
            );
            assert!(!raw.global.contains(&stale_25h) && !raw.global.contains(&old_2h));
            assert!(!raw.per_target.contains_key("canon_old"));
            assert!(!raw.per_target.contains_key("legacy_old"));
            assert_eq!(
                raw.per_target.get("canon_only_recent").map(Vec::len),
                Some(1)
            );
            assert_eq!(
                raw.per_target.get("legacy_only_recent").map(Vec::len),
                Some(1)
            );
            assert_eq!(raw.per_target.get("active").map(Vec::len), Some(2));
        }

        // 只读合并（24h 默认窗口）与 snapshot 都不得把已删记录从另一份镜像复活。
        let merged = crate::counters::read_paired::<RateState>(&canon, Some(&legacy)).unwrap();
        assert_eq!(merged.global.len(), 2);
        assert!(!merged.global.contains(&old_2h) && !merged.global.contains(&stale_25h));
        assert!(!merged.per_target.contains_key("canon_old"));
        let snap = crate::counters::snapshot::<RateState>(&canon);
        assert!(!snap.global.contains(&old_2h) && !snap.global.contains(&stale_25h));

        // 模拟旧镜像后来又被塞入 2h 前（在 24h 内但在 keep=1h 外）的数据：写入合并窗口也必须挡住。
        let mut skew: RateState = serde_json::from_slice(&std::fs::read(&legacy).unwrap()).unwrap();
        skew.global.push(old_2h);
        skew.per_target.insert("ghost".to_string(), vec![old_2h]);
        std::fs::write(&legacy, serde_json::to_vec(&skew).unwrap()).unwrap();
        try_reserve_paired(&canon, Some(&legacy), &cfg_60, "active", 720)
            .unwrap()
            .keep();
        for p in [&canon, &legacy] {
            let raw: RateState = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
            assert!(
                !raw.global.contains(&old_2h),
                "超窗旧镜像时间戳不得在合并时复活"
            );
            assert!(!raw.per_target.contains_key("ghost"));
        }

        // per_secs = 7200 时 5000 秒前（超出 1h 保底但在 2h 窗口内）的记录按原语义保留。
        let canon2 = dir.join("canon2").join("rate.json");
        let legacy2 = dir.join("legacy2").join("rate.json");
        std::fs::create_dir_all(canon2.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy2.parent().unwrap()).unwrap();
        let in_long_window = now_secs() - 5000.0;
        let st_long = RateState {
            last_send: Some(in_long_window),
            per_target: [("long".to_string(), vec![in_long_window, stale_25h])]
                .into_iter()
                .collect(),
            global: vec![in_long_window, stale_25h],
        };
        for p in [&canon2, &legacy2] {
            std::fs::write(p, serde_json::to_vec(&st_long).unwrap()).unwrap();
        }
        let cfg_7200 = RateLimit {
            per_target_max: Some(10),
            global_max: Some(100),
            per_secs: 7200.0,
            ..Default::default()
        };
        try_reserve_paired(&canon2, Some(&legacy2), &cfg_7200, "long", 720)
            .unwrap()
            .keep();
        for p in [&canon2, &legacy2] {
            let raw: RateState = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
            // 微秒桶合并对浮点值按微秒桶归并，允许微秒级表示差异（断言目的是窗口保留而非 f64 逐位相等）
            assert!(
                raw.global.iter().any(|t| (t - in_long_window).abs() < 1e-4),
                "5000s 前记录应保留: in_long={in_long_window} raw={raw:?}"
            );
            assert!(!raw.global.contains(&stale_25h), "25h 前记录仍须清理");
            let times = raw.per_target.get("long").unwrap();
            assert!(
                times.iter().any(|t| (t - in_long_window).abs() < 1e-4)
                    && !times.contains(&stale_25h)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod reserve_tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_try_reserve_never_exceeds_window_and_drop_rolls_back() {
        let dir = std::env::temp_dir().join(format!("wxlink-rl-res-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rate.json");
        let cfg = RateLimit {
            min_interval_secs: None,
            per_target_max: None,
            global_max: Some(2),
            per_secs: 60.0,
            quiet_hours: None,
            load_error: None,
        };
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                let b = barrier.clone();
                let c = cfg.clone();
                std::thread::spawn(move || {
                    b.wait();
                    try_reserve_at(&p, &c, "a", 720).ok()
                })
            })
            .collect();
        let kept: Vec<_> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(kept.len(), 2, "8 并发抢 2 个窗口名额最多 2 个预占成功");
        // 模拟预占后注入前失败：全部 guard Drop 回滚后窗口恢复空。
        drop(kept);
        let r1 = try_reserve_at(&path, &cfg, "a", 720).unwrap();
        let r2 = try_reserve_at(&path, &cfg, "a", 720).unwrap();
        assert!(try_reserve_at(&path, &cfg, "a", 720).is_err());
        r1.keep();
        drop(r2); // r2 回滚释放一个名额
        let r3 = try_reserve_at(&path, &cfg, "b", 720).expect("回滚了一个名额后应能再预占");
        r3.keep();
        assert!(try_reserve_at(&path, &cfg, "b", 720).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn min_interval_reservation_blocks_second_immediate_send_until_rollback() {
        let dir = std::env::temp_dir().join(format!("wxlink-rl-min-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rate.json");
        let cfg = RateLimit {
            min_interval_secs: Some(5.0),
            ..Default::default()
        };
        let r = try_reserve_at(&path, &cfg, "a", 720).unwrap();
        assert_eq!(
            try_reserve_at(&path, &cfg, "a", 720).unwrap_err().reason,
            "min_interval"
        );
        drop(r); // 未发出 -> 回滚后立即可发
        let r2 = try_reserve_at(&path, &cfg, "a", 720).expect("回滚后应立即可重试");
        r2.keep();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
