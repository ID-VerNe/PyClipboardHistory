//! 时间显示格式化。
//!
//! 与 Electron 版 `formatTimestamp` 的**格式语义**一致：
//! 当天显示 `HH:MM`，非当天显示 `MM/DD HH:MM`。
//!
//! 一处有意修正：SQLite `CURRENT_TIMESTAMP` 是 UTC，而 Electron 用
//! `new Date('YYYY-MM-DD HH:MM:SS')` 会按本地时区解析，实际显示的是 UTC 时间；
//! 这里按 UTC 解析后再转本地时区，显示真实本地时间。

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};

/// 当前时刻的时区与 UTC 时间，供一帧内所有行复用，避免逐行读取系统时间。
#[derive(Debug, Clone)]
pub struct TimestampFormatter {
    offset: FixedOffset,
    now_utc: DateTime<Utc>,
}

impl TimestampFormatter {
    /// 以当前本地时区与当前 UTC 时间构造格式化器。
    pub fn now() -> Self {
        let local = chrono::Local::now();
        Self {
            offset: *local.offset(),
            now_utc: Utc::now(),
        }
    }

    /// 格式化 SQLite 时间戳。
    pub fn format(&self, timestamp: &str) -> String {
        format_timestamp(timestamp, self.offset, self.now_utc)
    }
}

/// 纯函数：按指定时区与“当前 UTC 时间”格式化时间戳。
///
/// 解析失败时原样返回（去掉首尾空白），保证异常数据不会导致 panic。
pub fn format_timestamp(raw: &str, offset: FixedOffset, now_utc: DateTime<Utc>) -> String {
    let trimmed = raw.trim();
    let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") else {
        return trimmed.to_owned();
    };

    let local = offset.from_utc_datetime(&naive);
    let now_local = offset.from_utc_datetime(&now_utc.naive_utc());

    if local.date_naive() == now_local.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m/%d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::format_timestamp;
    use chrono::{FixedOffset, TimeZone, Utc};

    fn offset() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).expect("东八区偏移合法")
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("构造 UTC 时间失败")
    }

    #[test]
    fn today_shows_hour_and_minute() {
        // UTC 02:30 → 本地 10:30，同一本地日期。
        let now = utc(2026, 12, 7, 4, 0);
        assert_eq!(
            format_timestamp("2026-12-07 02:30:00", offset(), now),
            "10:30"
        );
    }

    #[test]
    fn utc_previous_day_can_be_today_in_local_time() {
        // UTC 12-06 20:00 → 本地 12-07 04:00，与 now 同一天。
        let now = utc(2026, 12, 7, 4, 0);
        assert_eq!(
            format_timestamp("2026-12-06 20:00:00", offset(), now),
            "04:00"
        );
    }

    #[test]
    fn older_dates_include_month_and_day() {
        let now = utc(2026, 12, 7, 4, 0);
        assert_eq!(
            format_timestamp("2026-12-05 12:00:00", offset(), now),
            "12/05 20:00"
        );
    }

    #[test]
    fn invalid_timestamp_is_returned_verbatim() {
        let now = utc(2026, 12, 7, 4, 0);
        assert_eq!(
            format_timestamp("  not-a-timestamp  ", offset(), now),
            "not-a-timestamp"
        );
    }
}
