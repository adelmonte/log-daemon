//! Local time as text, and which day, week or month a moment falls in.

use crate::config::NewFile;

pub fn now() -> i64 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    ts.tv_sec
}

/// Microseconds on the given clock.
pub fn micros(clock: libc::clockid_t) -> i64 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000
}

/// `2026-12-01 23:08:13`, local time.
pub fn stamp(secs: i64) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t: libc::time_t = secs;
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub const STAMP_LEN: usize = 19;

/// A number that changes when a new day, week (on Monday) or month starts,
/// from the date at the front of a stamp.
pub fn period(kind: NewFile, stamp: &str) -> Option<i64> {
    let year: i64 = stamp.get(0..4)?.parse().ok()?;
    let month: i64 = stamp.get(5..7)?.parse().ok()?;
    let day: i64 = stamp.get(8..10)?.parse().ok()?;
    let days = days_from_civil(year, month, day);
    match kind {
        NewFile::Day => Some(days),
        // Day 0 (1970-01-01) was a Thursday.
        NewFile::Week => Some((days + 3).div_euclid(7)),
        NewFile::Month => Some(year * 12 + month),
        NewFile::Boot | NewFile::Never => None,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods() {
        assert_eq!(period(NewFile::Day, "1970-01-01 00:00:00"), Some(0));
        assert_eq!(period(NewFile::Day, "2026-12-01 23:08:13"), Some(20788));
        // 2026-11-30 is a Monday.
        let week = |s| period(NewFile::Week, s).unwrap();
        assert_eq!(week("2026-11-29"), week("2026-11-23"));
        assert_eq!(week("2026-11-30"), week("2026-12-06"));
        assert_ne!(week("2026-11-29"), week("2026-11-30"));
        assert_ne!(period(NewFile::Month, "2026-12-01"), period(NewFile::Month, "2026-11-30"));
        assert_eq!(period(NewFile::Day, "not a date"), None);
        assert_eq!(period(NewFile::Never, "2026-12-01"), None);
    }

    #[test]
    fn stamps() {
        assert_eq!(stamp(now()).len(), STAMP_LEN);
    }
}
