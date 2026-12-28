//! Dates and times: the only module that knows the date library.

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// Unix time in seconds.
pub fn now() -> i64 {
    Timestamp::now().as_second()
}

/// Unix seconds in the server's time zone; empty for a time out of range.
pub fn local(t: i64, format: &str) -> String {
    in_zone(Timestamp::from_second(t).ok(), TimeZone::system(), format)
}

/// Like [`local`], for unix milliseconds.
pub fn local_ms(t: i64, format: &str) -> String {
    in_zone(
        Timestamp::from_millisecond(t).ok(),
        TimeZone::system(),
        format,
    )
}

pub fn utc(t: i64, format: &str) -> String {
    in_zone(Timestamp::from_second(t).ok(), TimeZone::UTC, format)
}

fn in_zone(t: Option<Timestamp>, tz: TimeZone, format: &str) -> String {
    t.map(|t| t.to_zoned(tz).strftime(format).to_string())
        .unwrap_or_default()
}

/// Seconds the server's time zone is ahead of UTC at `t`.
pub fn local_offset(t: i64) -> i64 {
    Timestamp::from_second(t)
        .map(|t| TimeZone::system().to_offset(t).seconds() as i64)
        .unwrap_or(0)
}

/// Unix time of a date and time given in UTC.
pub fn parse_utc(s: &str, format: &str) -> Option<i64> {
    let d = DateTime::strptime(format, s).ok()?;
    Some(d.to_zoned(TimeZone::UTC).ok()?.timestamp().as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses() {
        assert_eq!(utc(1_704_106_800, "%Y%m%d%H%M%S"), "20240101110000");
        assert_eq!(
            parse_utc("20240101110000", "%Y%m%d%H%M%S"),
            Some(1_704_106_800)
        );
        assert_eq!(parse_utc("20241301110000", "%Y%m%d%H%M%S"), None);
        assert_eq!(utc(i64::MAX, "%Y"), "");
        let warsaw = TimeZone::get("Europe/Warsaw").unwrap();
        let at = |t| in_zone(Timestamp::from_second(t).ok(), warsaw.clone(), "%H:%M");
        assert_eq!(at(1_704_106_800), "12:00"); // winter
        assert_eq!(at(1_720_004_400), "13:00"); // summer
        assert_eq!(local_ms(1_704_106_800_123, "%.3f"), ".123");
    }
}
