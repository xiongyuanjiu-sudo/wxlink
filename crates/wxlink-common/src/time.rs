//! 各入口共用的本地时间。按当前系统偏移显示，保留既有导出语义。
#[cfg(windows)]
pub fn local_offset_secs() -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut tz = TIME_ZONE_INFORMATION::default();
    let mode = unsafe { GetTimeZoneInformation(&mut tz) };
    // Windows Bias 表示 UTC 减本地时间，单位是分钟。
    let bias = tz.Bias
        + if mode == 2 {
            tz.DaylightBias
        } else {
            tz.StandardBias
        };
    -(bias as i64) * 60
}

#[cfg(not(windows))]
pub fn local_offset_secs() -> i64 {
    0
}

/// 将 Unix 秒级时间戳格式化为本地时间 `YYYY-MM-DD HH:MM:SS`。
pub fn format_unix_ts(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    // i64::MAX 加上时区偏移会溢出；饱和加法保证极端入参也不 panic。
    let local = secs.saturating_add(local_offset_secs());
    let days = local.div_euclid(86400);
    let rem = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

/// 当前本地时间戳与可读文本。
pub fn now_ts_and_text() -> (i64, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, format_unix_ts(secs))
}

/// Howard Hinnant 公历换算算法（Unix epoch 天数 -> 年/月/日）。
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// 兼容已有命令的 Unix 秒数、本地日期及日期时间参数。
pub fn parse_time_spec(s: &str) -> Result<i64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("时间参数不能为空".into());
    }
    // 纯整数 Unix 秒保持原语义（含负数如 "-1"），不进日历解析。
    if let Ok(ts) = t.parse::<i64>() {
        return Ok(ts);
    }
    let normalized = t.replace('T', " ");
    let (date, time) = normalized
        .split_once(' ')
        .unwrap_or((&normalized, "00:00:00"));
    let mut date_parts = date.split('-');
    let (Some(year_s), Some(month_s), Some(day_s), None) = (
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
    ) else {
        return Err(format!(
            "无效时间格式 {t:?}（支持 Unix 秒数、YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS）"
        ));
    };
    // 年份限 1..=9999：既排除负数/带符号写法，也防止 days_from_civil 内部乘法溢出。
    let y = parse_ascii_digits(year_s)
        .filter(|v| (1..=9999).contains(v))
        .ok_or_else(|| format!("无效年份: {t}"))?;
    let m = parse_ascii_digits(month_s).ok_or_else(|| format!("无效月份: {t}"))?;
    let d = parse_ascii_digits(day_s).ok_or_else(|| format!("无效日期: {t}"))?;
    if !(1..=12).contains(&m) || !(1..=days_in_month(y, m)).contains(&d) {
        return Err(format!("日期超出范围: {t}"));
    }

    // 调用方与文档均只使用 HH:MM:SS 三段格式（已核对全仓无 HH:MM 两段调用），
    // 严格三段且纯数字，杜绝 "12:ab:00" 被静默当成 12:00:00 或忽略第 4 段。
    let mut time_parts = time.split(':');
    let (Some(hh_s), Some(mm_s), Some(ss_s), None) = (
        time_parts.next(),
        time_parts.next(),
        time_parts.next(),
        time_parts.next(),
    ) else {
        return Err(format!("无效时间格式 {t:?}（时间部分须为 HH:MM:SS）"));
    };
    let hh = parse_ascii_digits(hh_s).ok_or_else(|| format!("无效小时: {t}"))?;
    let mm = parse_ascii_digits(mm_s).ok_or_else(|| format!("无效分钟: {t}"))?;
    let ss = parse_ascii_digits(ss_s).ok_or_else(|| format!("无效秒数: {t}"))?;
    if hh > 23 || mm > 59 || ss > 59 {
        return Err(format!("时间超出范围: {t}"));
    }

    let days = days_from_civil(y, m, d);
    let base = days
        .checked_mul(86_400)
        .ok_or_else(|| format!("时间戳超出范围: {t}"))?;
    let h_secs = hh
        .checked_mul(3_600)
        .ok_or_else(|| format!("时间戳超出范围: {t}"))?;
    let m_secs = mm
        .checked_mul(60)
        .ok_or_else(|| format!("时间戳超出范围: {t}"))?;
    base.checked_add(h_secs)
        .and_then(|v| v.checked_add(m_secs))
        .and_then(|v| v.checked_add(ss))
        .and_then(|v| v.checked_sub(local_offset_secs()))
        .ok_or_else(|| format!("时间戳超出范围: {t}"))
}

/// 只接受非空纯 ASCII 数字（拒绝正负号、空白、全角数字与 i64 溢出）。
fn parse_ascii_digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[test]
fn local_time_roundtrips_at_leap_day_boundary() {
    let last = parse_time_spec("2024-02-29T23:59:59").unwrap();
    assert_eq!(format_unix_ts(last), "2024-02-29 23:59:59");
    assert_eq!(parse_time_spec("2024-03-01"), Ok(last + 1));
    assert_eq!(parse_time_spec(" -1 "), Ok(-1));
    assert!(parse_time_spec("2024-13-01").is_err());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_impossible_dates_and_malformed_times() {
        for bad in [
            "2023-02-29",
            "2024-02-30",
            "2024-04-31",
            "2100-02-29",
            "1900-02-29",
            "2024-01-15 25:00:00",
            "2024-01-15 24:00:00",
            "2024-01-15 12:60:00",
            "2024-01-15 12:00:60",
            "2024-01-15 12:-1:00",
            "2024-01-15 12:ab:00",
            "2024-01-15 ab:00:00",
            "2024-01-15 12:00:00:1",
            "2024-01-15 12:00:00 extra",
            "2024-01-15 12:00",
            "2024-01-15 +12:00:00",
            "2024-01-15 １2:00:00",
            "10000-01-01",
            "999999999999999999999-01-01",
            "0-01-01",
            "2024-01-15 9223372036854775807:00:00",
            "2024-01-15 99999999999999999999999:00:00",
        ] {
            assert!(parse_time_spec(bad).is_err(), "应当拒绝非法时间: {bad}");
        }
    }

    #[test]
    fn accepts_real_leap_days_and_preserves_valid_forms() {
        assert_eq!(parse_time_spec(" -1 "), Ok(-1));
        assert_eq!(parse_time_spec("-86400"), Ok(-86400));
        let leap_midnight = parse_time_spec("2024-02-29").expect("2024-02-29 是真实闰日");
        assert_eq!(format_unix_ts(leap_midnight), "2024-02-29 00:00:00");
        assert_eq!(
            parse_time_spec("2024-02-29T23:59:59"),
            Ok(leap_midnight + 86_399)
        );
        assert!(parse_time_spec("2000-02-29").is_ok(), "2000 是 400 年闰年");
        assert!(parse_time_spec("0001-01-01").is_ok());
        assert!(parse_time_spec("9999-12-31 23:59:59").is_ok());
        assert!(format_unix_ts(0).is_empty());
    }

    #[test]
    fn format_unix_ts_extreme_values_never_panic() {
        let max_s = format_unix_ts(i64::MAX);
        assert!(!max_s.is_empty());
        assert!(format_unix_ts(i64::MIN).is_empty());
    }
}
