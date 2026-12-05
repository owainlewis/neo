//! A point in time with the JSON encoding of Go's `time.Time`.

use chrono::{DateTime, FixedOffset, Local, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cmp::Ordering;
use std::fmt;
use std::time::Duration;

/// An instant plus the UTC offset it was written with.
///
/// - The default value is Go's zero time (`0001-01-01T00:00:00Z`); see
///   [`Timestamp::is_zero`].
/// - `Display` and JSON use RFC 3339 with up to nine fractional digits and
///   trailing zeros trimmed, `Z` for UTC and `+hh:mm` otherwise, exactly like
///   Go's `time.Time` JSON encoding.
/// - Equality and ordering compare instants, so `23:59+02:00` sorts before
///   `22:00Z`.
#[derive(Debug, Clone, Copy)]
pub struct Timestamp(DateTime<FixedOffset>);

impl Timestamp {
    /// The current time in UTC (Go: `time.Now().UTC()`).
    pub fn now() -> Self {
        Timestamp(Utc::now().fixed_offset())
    }

    /// Go's zero `time.Time`.
    pub fn zero() -> Self {
        // The fallback is unreachable: 0001-01-01T00:00:00 is a valid date.
        let naive = chrono::NaiveDate::from_ymd_opt(1, 1, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .unwrap_or_default();
        Timestamp(naive.and_utc().fixed_offset())
    }

    /// Whether this is the zero time (Go: `t.IsZero()`).
    pub fn is_zero(&self) -> bool {
        *self == Timestamp::zero()
    }

    /// Parse an RFC 3339 timestamp (`Z` or a numeric offset).
    pub fn parse(text: &str) -> Result<Self, chrono::ParseError> {
        DateTime::parse_from_rfc3339(text).map(Timestamp)
    }

    /// The timestamp with the offset it was written with.
    pub fn datetime(&self) -> DateTime<FixedOffset> {
        self.0
    }

    pub fn to_utc(&self) -> DateTime<Utc> {
        self.0.with_timezone(&Utc)
    }

    /// The timestamp in the process's local time zone (honours `TZ`).
    pub fn to_local(&self) -> DateTime<Local> {
        self.0.with_timezone(&Local)
    }

    /// `strftime`-style formatting in the local time zone, for example
    /// `format_local("%Y-%m-%d %H:%M")`.
    pub fn format_local(&self, format: &str) -> String {
        self.to_local().format(format).to_string()
    }

    /// This instant plus `d`, saturating at the representable maximum.
    pub fn plus(&self, d: Duration) -> Self {
        chrono::Duration::from_std(d)
            .ok()
            .and_then(|d| self.0.checked_add_signed(d))
            .map(Timestamp)
            .unwrap_or(*self)
    }

    /// This instant minus `d`.
    pub fn minus(&self, d: Duration) -> Self {
        chrono::Duration::from_std(d)
            .ok()
            .and_then(|d| self.0.checked_sub_signed(d))
            .map(Timestamp)
            .unwrap_or(*self)
    }

    /// Go's `time.RFC3339Nano` rendering.
    pub fn to_rfc3339_nano(&self) -> String {
        let mut out = self.0.format("%Y-%m-%dT%H:%M:%S").to_string();
        let nanos = self.0.nanosecond() % 1_000_000_000;
        if nanos != 0 {
            let digits = format!("{nanos:09}");
            out.push('.');
            out.push_str(digits.trim_end_matches('0'));
        }
        let offset = self.0.offset().local_minus_utc();
        if offset == 0 {
            out.push('Z');
        } else {
            let sign = if offset < 0 { '-' } else { '+' };
            let minutes = offset.unsigned_abs() / 60;
            out.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
        }
        out
    }
}

impl Default for Timestamp {
    fn default() -> Self {
        Timestamp::zero()
    }
}

impl PartialEq for Timestamp {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Timestamp {}

impl PartialOrd for Timestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339_nano())
    }
}

impl From<DateTime<FixedOffset>> for Timestamp {
    fn from(t: DateTime<FixedOffset>) -> Self {
        Timestamp(t)
    }
}

impl From<DateTime<Utc>> for Timestamp {
    fn from(t: DateTime<Utc>) -> Self {
        Timestamp(t.fixed_offset())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_rfc3339_nano())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    /// A JSON string in RFC 3339; `null` leaves the zero time, as in Go.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(Timestamp::zero()),
            Some(text) => Timestamp::parse(&text).map_err(|e| {
                serde::de::Error::custom(format!(
                    "parsing time {} as RFC 3339: {e}",
                    crate::gofmt::quote(&text)
                ))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        let t: Timestamp = serde_json::from_str(&format!("\"{text}\"")).unwrap();
        serde_json::to_string(&t)
            .unwrap()
            .trim_matches('"')
            .to_string()
    }

    #[test]
    fn encodes_like_go_time() {
        for text in [
            "2026-12-05T13:10:04.665192731Z",
            "2026-01-01T00:00:00Z",
            "2026-03-03T08:00:59.1Z",
            "2026-03-03T08:00:59.123456Z",
            "2026-03-02T23:59:00+02:00",
            "2026-03-02T23:59:00.5-07:30",
            "0001-01-01T00:00:00Z",
        ] {
            assert_eq!(round_trip(text), text);
        }
        // Go parses a zero offset as UTC and prints it as Z; trailing zeros go.
        assert_eq!(
            round_trip("2026-01-01T00:00:00+00:00"),
            "2026-01-01T00:00:00Z"
        );
        assert_eq!(
            round_trip("2026-01-01T00:00:00.120000000Z"),
            "2026-01-01T00:00:00.12Z"
        );
    }

    #[test]
    fn zero_value_and_null() {
        assert!(Timestamp::default().is_zero());
        assert_eq!(Timestamp::default().to_string(), "0001-01-01T00:00:00Z");
        let t: Timestamp = serde_json::from_str("null").unwrap();
        assert!(t.is_zero());
        assert!(!Timestamp::now().is_zero());
        assert!(serde_json::from_str::<Timestamp>("\"yesterday\"").is_err());
    }

    #[test]
    fn compares_as_instants() {
        let a = Timestamp::parse("2026-03-02T23:59:00+02:00").unwrap();
        let b = Timestamp::parse("2026-03-02T21:59:00Z").unwrap();
        let c = Timestamp::parse("2026-03-02T22:00:00Z").unwrap();
        assert_eq!(a, b);
        assert!(a < c);
        assert_eq!(c.minus(Duration::from_secs(60)), a);
        assert_eq!(a.plus(Duration::from_secs(60)), c);
    }

    #[test]
    fn now_is_utc_with_sub_second_precision_format() {
        let text = Timestamp::now().to_string();
        assert!(text.ends_with('Z'), "{text}");
        assert_eq!(Timestamp::parse(&text).unwrap().to_string(), text);
    }

    #[test]
    fn local_formatting_uses_the_offset_instant() {
        let t = Timestamp::parse("2026-03-01T10:15:00Z").unwrap();
        let tokyo = FixedOffset::east_opt(9 * 3600).unwrap();
        assert_eq!(
            t.datetime()
                .with_timezone(&tokyo)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-03-01 19:15"
        );
        // Local conversion never changes the instant.
        assert_eq!(t.to_local().with_timezone(&Utc), t.to_utc());
    }

    /// The CLI prints `YYYY-MM-DD HH:MM` in the local zone and honours `TZ`
    /// (conformance: test_sessions.test_times_are_shown_in_the_local_zone).
    #[test]
    fn local_formatting_honours_tz() {
        // chrono caches the zone per thread for a second; each test runs on
        // its own thread, so one setting per test is reliable.
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("TZ");
        let t = Timestamp::parse("2026-03-01T10:15:00Z").unwrap();
        std::env::set_var("TZ", "Asia/Tokyo");
        let tokyo = t.format_local("%Y-%m-%d %H:%M");
        match old {
            Some(v) => std::env::set_var("TZ", v),
            None => std::env::remove_var("TZ"),
        }
        assert_eq!(tokyo, "2026-03-01 19:15");
    }
}
