//! Times are stored in UTC as "YYYY-MM-DDTHH:MM:SS", so they sort as text and
//! rows from machines in other zones merge. They are shown, and grouped into
//! days, in the local zone: HIPPO2_TZ if set (an IANA name), else the system's.

use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use std::sync::LazyLock;

static ZONE: LazyLock<TimeZone> =
    LazyLock::new(|| std::env::var("HIPPO2_TZ").ok().and_then(|n| TimeZone::get(&n).ok()).unwrap_or_else(TimeZone::system));

fn stored(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S").to_string()
}

/// An RFC 3339 time ("2026-11-11T22:50:46-05:00", "...46.123Z") in the
/// stored form. A time without an offset is taken as UTC.
pub fn parse(s: &str) -> Option<String> {
    if let Ok(t) = s.parse::<Timestamp>() {
        return Some(stored(t));
    }
    let naive: jiff::civil::DateTime = s.parse().ok()?;
    Some(stored(naive.to_zoned(TimeZone::UTC).ok()?.timestamp()))
}

pub fn from_millis(ms: i64) -> Option<String> {
    Timestamp::from_millisecond(ms).ok().map(stored)
}

pub fn from_micros(us: i64) -> Option<String> {
    Timestamp::from_microsecond(us).ok().map(stored)
}

fn zoned(utc: &str) -> Option<jiff::Zoned> {
    let naive: jiff::civil::DateTime = utc.get(..19)?.parse().ok()?;
    Some(naive.to_zoned(TimeZone::UTC).ok()?.with_time_zone(ZONE.clone()))
}

/// A stored time as local "YYYY-MM-DD HH:MM".
pub fn local(utc: &str) -> String {
    zoned(utc).map_or_else(|| utc.get(..16).unwrap_or(utc).replace('T', " "), |z| z.strftime("%Y-%m-%d %H:%M").to_string())
}

/// The local day a stored time falls on, "YYYY-MM-DD".
pub fn local_day(utc: &str) -> String {
    zoned(utc).map_or_else(|| utc.get(..10).unwrap_or(utc).to_owned(), |z| z.date().to_string())
}

/// A local day "YYYY-MM-DD" as stored times: [start, end).
pub fn day_range(day: &str) -> Option<(String, String)> {
    let d: Date = day.parse().ok()?;
    let start = |d: Date| Some(stored(d.to_zoned(ZONE.clone()).ok()?.timestamp()));
    Some((start(d)?, start(d.checked_add(1.day()).ok()?)?))
}

/// A local calendar month as stored UTC times: [start, end).
pub fn month_range(year: i32, month: i8) -> Option<(String, String)> {
    let d = Date::new(year as i16, month, 1).ok()?;
    let next = if month == 12 { Date::new(year as i16 + 1, 1, 1).ok()? } else { Date::new(year as i16, month + 1, 1).ok()? };
    let start = |d: Date| Some(stored(d.to_zoned(ZONE.clone()).ok()?.timestamp()));
    Some((start(d)?, start(next)?))
}

/// Today's local date "YYYY-MM-DD".
pub fn local_today() -> String {
    Timestamp::now().to_zoned(ZONE.clone()).date().to_string()
}

/// Yesterday's local date "YYYY-MM-DD".
pub fn local_yesterday() -> String {
    let d = Timestamp::now().to_zoned(ZONE.clone()).date();
    d.checked_sub(1.day()).unwrap_or(d).to_string()
}

/// Stored UTC timestamp for `hours` hours ago.
pub fn hours_ago(hours: i64) -> String {
    let now = Timestamp::now();
    let t = now.checked_sub(hours.max(0).hours()).unwrap_or(now);
    stored(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests pin the zone the household uses; days around a DST change are the hard case.
    fn eastern() {
        // SAFETY: tests set the same value; ZONE is read only after.
        unsafe { std::env::set_var("HIPPO2_TZ", "America/New_York") };
    }

    #[test]
    fn stores_utc() {
        assert_eq!(parse("2026-12-31T21:30:00-05:00").as_deref(), Some("2027-01-01T02:30:00"));
        assert_eq!(parse("2026-11-12T03:50:46.123Z").as_deref(), Some("2026-11-12T03:50:46"));
        assert_eq!(parse("2026-11-11T22:50:46").as_deref(), Some("2026-11-11T22:50:46"));
        assert_eq!(from_millis(1_794_449_365_011).as_deref(), Some("2026-11-12T02:09:25"));
        assert_eq!(from_micros(1_794_449_365_011_607).as_deref(), Some("2026-11-12T02:09:25"));
    }

    #[test]
    fn groups_days_in_the_local_zone() {
        eastern();
        assert_eq!(local_day("2026-11-12T03:50:46"), "2026-11-11");
        assert_eq!(local("2026-11-12T03:50:46"), "2026-11-11 22:50");
        assert_eq!(day_range("2026-11-11"), Some(("2026-11-11T05:00:00".into(), "2026-11-12T05:00:00".into())));
        // 2026-11-01 is 25 hours long in New York.
        assert_eq!(day_range("2026-11-01"), Some(("2026-11-01T04:00:00".into(), "2026-11-02T05:00:00".into())));
    }
}
