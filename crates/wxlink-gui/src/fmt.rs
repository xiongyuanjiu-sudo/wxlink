//! 时间与数值的显示格式。
//!
//! # 为什么自己写时间换算，不引 chrono
//!
//! 这里需要的只有三件事：把 Unix 秒转成本地的「时:分」、
//! 算「N 分钟前」、判断「是不是今天」。
//!
//! chrono 会带进整份时区规则和日期算术，为一个窗口程序不值得；
//! 而且 GUI 进程里所有时间戳都来自 engine（已经是 Unix 秒），
//! 不存在解析字符串时间的需求。
//!
//! 唯一需要系统配合的是「本地时区偏移」——那个用一次 Win32 调用
//! 拿到，并且缓存一分钟（跨夏令时切换时最多错一分钟，可以接受）。

use std::time::{SystemTime, UNIX_EPOCH};

/// 现在距离 Unix 纪元的秒数。
pub fn now_unix() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        // 系统时钟被拨到 1970 年之前才会走到这里。返回 0 比 panic 好：
        // 界面上最多显示成「很久以前」，程序还能继续跑。
        Err(_) => 0,
    }
}

/// 本地时区相对 UTC 的偏移秒数（东八区是 +28800）。
///
/// # 为什么不写成常量
///
/// 用 Win32 的 GetLocalTime 和当前 UTC 时间相减得到。GetLocalTime
/// 已经处理了夏令时，所以中国以外（或者开了夏令时的机器）也是对的。
///
/// 缓存 60 秒：这个函数每次格式化时间戳都会被调用，而时区偏移
/// 一年最多变两次。
pub fn local_offset_secs() -> i64 {
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::sync::OnceLock;

    static CACHE: OnceLock<(AtomicI64, AtomicU64)> = OnceLock::new();
    let (offset, stamp) = CACHE.get_or_init(|| (AtomicI64::new(0), AtomicU64::new(0)));

    let now = now_unix();
    let last = stamp.load(Ordering::Relaxed);
    // last == 0 表示从没算过
    if last != 0 && (0..=60).contains(&(now - last as i64)) {
        return offset.load(Ordering::Relaxed);
    }
    let fresh = query_local_offset();
    offset.store(fresh, Ordering::Relaxed);
    stamp.store(now.max(1) as u64, Ordering::Relaxed);
    fresh
}

#[cfg(windows)]
fn query_local_offset() -> i64 {
    // SYSTEMTIME 的布局由 Win32 固定，这里抄一遍比重建整个 windows crate
    // 的特性开关便宜 —— wxlink-gui 为了这 16 个字节不值得引入 windows 依赖。
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeW {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    unsafe extern "system" {
        fn GetLocalTime(out: *mut SystemTimeW);
    }

    let mut local = SystemTimeW::default();
    // SAFETY: GetLocalTime 只写入调用方提供的结构体，不会失败，也不需要配对释放。
    unsafe { GetLocalTime(&mut local) };

    let local_as_utc = civil_to_unix(
        local.year as i64,
        local.month as i64,
        local.day as i64,
        local.hour as i64,
        local.minute as i64,
        local.second as i64,
    );
    local_as_utc - now_unix()
}

#[cfg(not(windows))]
fn query_local_offset() -> i64 {
    0
}

/// 把 Unix 秒拆成 UTC 的 (年, 月, 日, 时, 分, 秒)。
///
/// 算法是 Howard Hinnant 的 days_from_civil 逆运算：先算出「第几天」，
/// 再把天数平移到 3 月 1 日为年初（这样闰日落在年末，不用特判），
/// 最后拆出年月日。避免逐个闰年循环。
pub fn unix_to_civil(ts: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = ts.div_euclid(86_400);
    let secs_of_day = ts.rem_euclid(86_400);

    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // 复用 wxlink-ipc 已验证的 Howard Hinnant 公历日期算法
    let (year, month, day) = wxlink_ipc::civil_from_days(days);
    (year, month as i64, day as i64, hour, minute, second)
}

/// unix_to_civil 的逆运算。
pub fn civil_to_unix(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hour * 3600 + minute * 60 + second
}

/// 本地时间下的 (年, 月, 日, 时, 分, 秒)。
pub fn local_civil(ts: i64) -> (i64, i64, i64, i64, i64, i64) {
    unix_to_civil(ts + local_offset_secs())
}

/// 「20:15」或「20:15:03」，给日志行用。
///
/// # 为什么日志要秒、消息不要
///
/// 消息看「谁在什么时候说的」，精确到分够了；日志是排查用的，
/// 两条相邻日志差几秒决定因果顺序。
pub fn format_clock(ts: i64, with_seconds: bool) -> String {
    // 0 表示「时间未知」（engine 没填）。显示 08:00（东八区的纪元零点）
    // 会让人以为真的发生过，占位符才是诚实的。
    if ts <= 0 {
        return if with_seconds {
            "--:--:--".to_string()
        } else {
            "--:--".to_string()
        };
    }
    let (_, _, _, hour, minute, second) = local_civil(ts);
    if with_seconds {
        format!("{hour:02}:{minute:02}:{second:02}")
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

/// 相对时间：「2 分钟前」「昨天」。
///
/// # 分档规则
///
/// 一天以内按秒数分档（分钟 → 小时），超过一天按日历差
/// （昨天 → N 天前 → 月-日 → 年月日）。
///
/// 会话列表里最常看的是「刚刚有没有人找我」，所以小时间隔要给到分钟；
/// 而「3 小时前」比「187 分钟前」更好读，粗一点不损失信息。
///
/// now 显式传入而不是内部取当前时间：这样测试可以固定时间点，
/// 不用写「现在的分钟数是不是 2」这种会随机失败的断言。
pub fn format_relative(ts: i64, now: i64) -> String {
    // 未来时间（时钟不同步、或者 engine 和 GUI 有钟差）不该显示成「-3 分钟前」
    if ts > now {
        return "刚刚".to_string();
    }
    let diff = now - ts;
    match diff {
        0..=9 => "刚刚".to_string(),
        10..=59 => format!("{diff} 秒前"),
        60..=3599 => format!("{} 分钟前", diff / 60),
        3600..=86_399 => format!("{} 小时前", diff / 3600),
        _ => {
            // 超过一天就按「日历差几天」算，不再按小时。
            //
            // 为什么不按小数天数进位：26 小时和 47 小时都会显示「昨天」，
            // 因为人的直觉是「那是昨天的事」，而不是「26 小时前的事」。
            let (now_y, now_m, now_d, _, _, _) = local_civil(now);
            let (y, m, d, _, _, _) = local_civil(ts);
            let day_diff = days_between((y, m, d), (now_y, now_m, now_d)).max(1);
            match day_diff {
                1 => "昨天".to_string(),
                2..=6 => format!("{day_diff} 天前"),
                _ if y == now_y => format!("{m:02}-{d:02}"),
                _ => format!("{y:04}-{m:02}-{d:02}"),
            }
        }
    }
}

/// 两个年月日相差几天（第二个减第一个）。
fn days_between(from: (i64, i64, i64), to: (i64, i64, i64)) -> i64 {
    let a = civil_to_unix(from.0, from.1, from.2, 0, 0, 0);
    let b = civil_to_unix(to.0, to.1, to.2, 0, 0, 0);
    (b - a).div_euclid(86_400)
}

/// 内存占用：「3.1 GB」。
///
/// 用 GB/MB 而不是精确到 KB：顶栏上给人看的是「微信吃了我多少内存」，
/// 3200.5 MB 和 3.1 GB 说的是同一件事，后者一眼能读。
pub fn format_memory(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

/// 时长：「1.9s」「820ms」。
pub fn format_duration_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip_across_leap_years() {
        // 2024-02-29 是闰日，2023 没有；1970-01-01 是纪元。
        for ts in [
            0,
            1,
            951_782_400,
            1_709_164_800,
            1_735_689_599,
            4_102_444_800,
        ] {
            let (y, m, d, h, mi, s) = unix_to_civil(ts);
            assert_eq!(civil_to_unix(y, m, d, h, mi, s), ts, "往返失败 ts={ts}");
        }
    }

    #[test]
    fn unix_to_civil_known_points() {
        assert_eq!(unix_to_civil(0), (1970, 1, 1, 0, 0, 0));
        // 2001-09-09T01:46:40Z —— Unix 时间戳破 10 亿的那一刻
        assert_eq!(unix_to_civil(1_000_000_000), (2001, 9, 9, 1, 46, 40));
        // 2024-02-29T12:34:56Z
        assert_eq!(unix_to_civil(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }

    #[test]
    fn relative_time_buckets() {
        let now = 1_731_200_000;
        assert_eq!(format_relative(now, now), "刚刚");
        assert_eq!(format_relative(now - 5, now), "刚刚");
        assert_eq!(format_relative(now - 30, now), "30 秒前");
        assert_eq!(format_relative(now - 60, now), "1 分钟前");
        assert_eq!(format_relative(now - 120, now), "2 分钟前");
        assert_eq!(format_relative(now - 3599, now), "59 分钟前");
        assert_eq!(format_relative(now - 3600, now), "1 小时前");
        assert_eq!(format_relative(now - 7200, now), "2 小时前");
    }

    #[test]
    fn relative_time_never_negative_for_future_timestamps() {
        // 时钟不同步时 engine 的时间可能比 GUI 大几秒，不能显示「-5 秒前」
        let now = 1_731_200_000;
        assert_eq!(format_relative(now + 5, now), "刚刚");
        assert_eq!(format_relative(now + 86_400, now), "刚刚");
    }

    #[test]
    fn relative_time_switches_to_calendar_days_after_a_day() {
        // 一天以内一律按秒数算。「昨天 23:50」到「今天 00:10」只差 20 分钟，
        // 显示「20 分钟前」比「昨天」更有用 —— 用户关心的是多久以前。
        let today = civil_to_unix(2026, 11, 10, 0, 10, 0) - local_offset_secs();
        let late_yesterday = civil_to_unix(2026, 11, 9, 23, 50, 0) - local_offset_secs();
        assert_eq!(format_relative(late_yesterday, today), "20 分钟前");

        // 超过一天才切到日历差
        let one_day = today - 86_400;
        assert_eq!(format_relative(one_day, today), "昨天");

        let three_days = civil_to_unix(2026, 11, 7, 12, 0, 0) - local_offset_secs();
        assert_eq!(format_relative(three_days, today), "3 天前");

        // 同一年显示 月-日
        let long_ago = civil_to_unix(2026, 1, 5, 12, 0, 0) - local_offset_secs();
        assert_eq!(format_relative(long_ago, today), "01-05");

        // 跨年补上年份
        let last_year = civil_to_unix(2025, 3, 4, 12, 0, 0) - local_offset_secs();
        assert_eq!(format_relative(last_year, today), "2025-03-04");
    }

    #[test]
    fn clock_format_pads_to_two_digits() {
        // 用本地时间构造，避免测试依赖运行机器的时区
        let ts = civil_to_unix(2026, 11, 10, 9, 5, 3) - local_offset_secs();
        assert_eq!(format_clock(ts, false), "09:05");
        assert_eq!(format_clock(ts, true), "09:05:03");
    }

    #[test]
    fn memory_and_duration_formatting() {
        assert_eq!(format_memory(3200.5), "3.1 GB");
        assert_eq!(format_memory(512.0), "512 MB");
        assert_eq!(format_memory(1024.0), "1.0 GB");
        assert_eq!(format_duration_ms(820), "820ms");
        assert_eq!(format_duration_ms(1962), "2.0s");
        assert_eq!(format_duration_ms(1000), "1.0s");
    }
}
