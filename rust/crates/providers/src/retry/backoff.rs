//! Backoff arithmetic and `Retry-After` parsing. Port of `retry.go`.

use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// No retry waits longer than this, whatever the server asks for.
pub const MAX_DELAY: Duration = Duration::from_secs(30);

/// A parsed `Retry-After` hint. `present` distinguishes an explicit "retry
/// now" hint from a missing or invalid header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetryAfter {
    pub delay: Duration,
    pub present: bool,
}

impl RetryAfter {
    /// No hint.
    pub fn absent() -> Self {
        RetryAfter::default()
    }

    /// A hint to wait `delay`.
    pub fn after(delay: Duration) -> Self {
        RetryAfter {
            delay,
            present: true,
        }
    }
}

/// Picks a jitter in `[0, max]`.
pub type JitterFn<'a> = &'a dyn Fn(Duration) -> Duration;

/// The wait before retry number `attempt` (0-based): the server's hint when
/// there is one, otherwise exponential backoff with random jitter.
pub fn delay(base: Duration, attempt: u32, retry_after: RetryAfter) -> Duration {
    delay_with_jitter(base, attempt, retry_after, Some(&random_jitter))
}

pub fn delay_with_jitter(
    base: Duration,
    attempt: u32,
    retry_after: RetryAfter,
    jitter: Option<JitterFn<'_>>,
) -> Duration {
    if retry_after.present {
        return cap_delay(retry_after.delay);
    }
    backoff_delay_with_jitter(base, attempt, jitter)
}

/// `base * 2^attempt` plus up to 50% jitter, never above [`MAX_DELAY`].
pub fn backoff_delay_with_jitter(
    base: Duration,
    attempt: u32,
    jitter: Option<JitterFn<'_>>,
) -> Duration {
    let d = exponential_delay(base, attempt);
    let Some(jitter) = jitter else { return d };
    if d >= MAX_DELAY {
        return d;
    }
    let span = (d / 2).min(MAX_DELAY - d);
    if span.is_zero() {
        return d;
    }
    cap_delay(d + jitter(span).min(span))
}

/// Parse a `Retry-After` header: delay seconds or an HTTP-date.
pub fn parse_retry_after_header(value: &str, now: SystemTime) -> RetryAfter {
    let value = value.trim();
    if value.is_empty() {
        return RetryAfter::absent();
    }
    if let Ok(seconds) = value.parse::<i64>() {
        if seconds < 0 {
            return RetryAfter::absent();
        }
        let seconds = u64::try_from(seconds).unwrap_or(u64::MAX);
        return RetryAfter::after(cap_delay(Duration::from_secs(seconds)));
    }
    let Some(when) = parse_http_time(value) else {
        return RetryAfter::absent();
    };
    let now = match now.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
        Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
    };
    let delta = i128::from(when) * 1_000_000_000 - now;
    if delta <= 0 {
        return RetryAfter::after(Duration::ZERO);
    }
    let nanos = u64::try_from(delta).unwrap_or(u64::MAX);
    RetryAfter::after(cap_delay(Duration::from_nanos(nanos)))
}

fn exponential_delay(base: Duration, attempt: u32) -> Duration {
    let mut d = if base.is_zero() {
        Duration::from_millis(500)
    } else {
        base
    };
    for _ in 0..attempt {
        if d >= MAX_DELAY / 2 {
            return MAX_DELAY;
        }
        d *= 2;
    }
    cap_delay(d)
}

fn cap_delay(d: Duration) -> Duration {
    d.min(MAX_DELAY)
}

/// A uniformly random duration in `[0, max]`.
///
/// The randomness comes from the standard library's per-process hash seed, so
/// jitter needs no extra dependency; it only has to spread retries out.
fn random_jitter(max: Duration) -> Duration {
    let max_nanos = u64::try_from(max.as_nanos()).unwrap_or(u64::MAX);
    if max_nanos == 0 {
        return Duration::ZERO;
    }
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::from(d.subsec_nanos()))
            .unwrap_or_default(),
    );
    let random = hasher.finish();
    Duration::from_nanos(match max_nanos.checked_add(1) {
        Some(modulus) => random % modulus,
        None => random,
    })
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// Parse the three date formats HTTP/1.1 allows (RFC 1123, RFC 850, ANSI C
/// `asctime`), like Go's `http.ParseTime`. Returns Unix seconds.
fn parse_http_time(value: &str) -> Option<i64> {
    let tokens: Vec<&str> = value.split(' ').filter(|t| !t.is_empty()).collect();
    let (year, month, day, clock) = match tokens.as_slice() {
        // Mon, 02 Jan 2006 15:04:05 GMT
        [weekday, day, month, year, clock, "GMT"] => {
            let weekday = weekday.strip_suffix(',')?;
            if !DAYS.iter().any(|d| d.get(..3) == Some(weekday)) || year.len() != 4 {
                return None;
            }
            (
                year.parse::<i64>().ok()?,
                month_number(month)?,
                *day,
                *clock,
            )
        }
        // Monday, 02-Jan-06 15:04:05 GMT
        [weekday, date, clock, "GMT"] => {
            let weekday = weekday.strip_suffix(',')?;
            if !DAYS.contains(&weekday) {
                return None;
            }
            let mut parts = date.split('-');
            let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
            if parts.next().is_some() || year.len() != 2 {
                return None;
            }
            let year = year.parse::<i64>().ok()?;
            let year = if year >= 69 { 1900 + year } else { 2000 + year };
            (year, month_number(month)?, day, *clock)
        }
        // Mon Jan _2 15:04:05 2006
        [weekday, month, day, clock, year] => {
            if !DAYS.iter().any(|d| d.get(..3) == Some(*weekday)) || year.len() != 4 {
                return None;
            }
            (
                year.parse::<i64>().ok()?,
                month_number(month)?,
                *day,
                *clock,
            )
        }
        _ => return None,
    };
    if day.is_empty() || day.len() > 2 || !day.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day = day.parse::<i64>().ok()?;
    let mut clock_parts = clock.split(':');
    let mut field = |max: i64| -> Option<i64> {
        let text = clock_parts.next()?;
        if text.len() != 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = text.parse::<i64>().ok()?;
        (n <= max).then_some(n)
    };
    let (hour, minute, second) = (field(23)?, field(59)?, field(59)?);
    if clock_parts.next().is_some() {
        return None;
    }
    if !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

fn month_number(name: &str) -> Option<i64> {
    let index = MONTHS.iter().position(|m| *m == name)?;
    i64::try_from(index + 1).ok()
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Format a duration the way Go's `time.Duration.String` does (`500ms`,
/// `1.5s`, `3m0s`), for log fields and the idle-timeout message.
pub fn go_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < 1_000_000_000 {
        let (unit, scale, digits) = if nanos < 1_000 {
            ("ns", 1, 0)
        } else if nanos < 1_000_000 {
            ("µs", 1_000, 3)
        } else {
            ("ms", 1_000_000, 6)
        };
        return format!("{}{unit}", decimal(nanos, scale, digits));
    }
    let total_seconds = nanos / 1_000_000_000;
    let (hours, minutes) = (total_seconds / 3600, (total_seconds % 3600) / 60);
    let seconds = decimal(nanos % 60_000_000_000, 1_000_000_000, 9);
    if hours > 0 {
        format!("{hours}h{minutes}m{seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// `value / scale` in decimal with trailing zeros (and a bare point) removed.
fn decimal(value: u128, scale: u128, digits: usize) -> String {
    let (whole, fraction) = (value / scale, value % scale);
    if fraction == 0 {
        return whole.to_string();
    }
    let text = format!("{whole}.{fraction:0digits$}");
    text.trim_end_matches('0').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    // Go: TestParseRetryAfterHeaderSeconds
    #[test]
    fn parse_retry_after_header_seconds() {
        let hint = parse_retry_after_header("2", at(0));
        assert!(hint.present);
        assert_eq!(hint.delay, Duration::from_secs(2));
    }

    // Go: TestParseRetryAfterHeaderHTTPDate
    #[test]
    fn parse_retry_after_header_http_date() {
        // 2026-06-08 12:00:00 UTC, and three seconds later as an HTTP-date.
        let now = at(1_780_920_000);
        let hint = parse_retry_after_header("Mon, 08 Jun 2026 12:00:03 GMT", now);
        assert!(hint.present);
        assert_eq!(hint.delay, Duration::from_secs(3));
    }

    #[test]
    fn parse_retry_after_header_edge_cases() {
        let now = at(1_780_920_000);
        for value in ["", "  ", "soon", "-1", "1.5", "99999999999999999999"] {
            assert!(!parse_retry_after_header(value, now).present, "{value:?}");
        }
        // Past dates mean "now"; far-future dates and large counts are capped.
        let past = parse_retry_after_header("Wed, 21 Oct 2015 07:28:00 GMT", now);
        assert_eq!(past, RetryAfter::after(Duration::ZERO));
        let future = parse_retry_after_header("Fri, 01 Jan 2100 00:00:00 GMT", now);
        assert_eq!(future, RetryAfter::after(MAX_DELAY));
        assert_eq!(
            parse_retry_after_header("0", now),
            RetryAfter::after(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after_header(" 20 ", now).delay,
            Duration::from_secs(20)
        );
        assert_eq!(parse_retry_after_header("3600", now).delay, MAX_DELAY);
        // The two obsolete formats HTTP still allows.
        let rfc850 = parse_retry_after_header("Monday, 08-Jun-26 12:00:05 GMT", now);
        assert_eq!(rfc850, RetryAfter::after(Duration::from_secs(5)));
        let asctime = parse_retry_after_header("Mon Jun  8 12:00:07 2026", now);
        assert_eq!(asctime, RetryAfter::after(Duration::from_secs(7)));
        // Not a real date.
        assert!(!parse_retry_after_header("Mon, 31 Feb 2026 12:00:00 GMT", now).present);
        assert!(!parse_retry_after_header("Mon, 08 Jun 2026 12:00:03 UTC", now).present);
    }

    #[test]
    fn http_dates_convert_to_unix_seconds() {
        assert_eq!(parse_http_time("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_time("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
        assert_eq!(
            parse_http_time("Thu, 29 Feb 2024 23:59:59 GMT"),
            Some(1_709_251_199)
        );
    }

    // Go: TestDelayCapsRetryAfter
    #[test]
    fn delay_caps_retry_after() {
        let jitter = |_: Duration| -> Duration { panic!("jitter must not be used") };
        let got = delay_with_jitter(
            Duration::from_millis(500),
            0,
            RetryAfter::after(Duration::from_secs(60)),
            Some(&jitter),
        );
        assert_eq!(got, MAX_DELAY);
    }

    // Go: TestDelayHonorsZeroRetryAfter
    #[test]
    fn delay_honors_zero_retry_after() {
        let jitter = |_: Duration| -> Duration { panic!("jitter must not be used") };
        let got = delay_with_jitter(
            Duration::from_millis(500),
            0,
            RetryAfter::after(Duration::ZERO),
            Some(&jitter),
        );
        assert_eq!(got, Duration::ZERO);
    }

    // Go: TestBackoffDelayAddsBoundedJitter
    #[test]
    fn backoff_delay_adds_bounded_jitter() {
        let jitter = |max: Duration| {
            assert_eq!(max, Duration::from_secs(2));
            Duration::from_millis(1500)
        };
        let got = backoff_delay_with_jitter(Duration::from_secs(2), 1, Some(&jitter));
        assert_eq!(got, Duration::from_millis(5500));
    }

    // Go: TestBackoffDelayJitterDoesNotExceedCap
    #[test]
    fn backoff_delay_jitter_does_not_exceed_cap() {
        let jitter = |max: Duration| {
            assert_eq!(max, Duration::from_secs(10));
            max
        };
        let got = backoff_delay_with_jitter(Duration::from_secs(20), 0, Some(&jitter));
        assert_eq!(got, MAX_DELAY);
    }

    #[test]
    fn backoff_doubles_and_stays_within_fifty_percent_jitter() {
        let base = Duration::from_millis(500);
        assert_eq!(backoff_delay_with_jitter(base, 0, None), base);
        assert_eq!(backoff_delay_with_jitter(base, 3, None), base * 8);
        assert_eq!(backoff_delay_with_jitter(base, 40, None), MAX_DELAY);
        assert_eq!(
            backoff_delay_with_jitter(Duration::ZERO, 1, None),
            Duration::from_secs(1)
        );
        // An over-eager jitter function is clamped to the span.
        let greedy = |_: Duration| Duration::from_secs(3600);
        assert_eq!(
            backoff_delay_with_jitter(base, 0, Some(&greedy)),
            Duration::from_millis(750)
        );
        for attempt in 0..4 {
            let floor = base * 2u32.pow(attempt);
            for _ in 0..50 {
                let got = delay(base, attempt, RetryAfter::absent());
                assert!(got >= floor && got <= floor + floor / 2, "{got:?}");
            }
        }
    }

    #[test]
    fn random_jitter_stays_in_range_and_varies() {
        let max = Duration::from_millis(250);
        let samples: Vec<Duration> = (0..64).map(|_| random_jitter(max)).collect();
        assert!(samples.iter().all(|d| *d <= max));
        assert!(samples.iter().any(|d| *d != samples[0]));
        assert_eq!(random_jitter(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn durations_format_like_go() {
        for (d, want) in [
            (Duration::ZERO, "0s"),
            (Duration::from_nanos(1), "1ns"),
            (Duration::from_nanos(1500), "1.5µs"),
            (Duration::from_millis(500), "500ms"),
            (Duration::from_micros(750_500), "750.5ms"),
            (Duration::from_secs(1), "1s"),
            (Duration::from_millis(1500), "1.5s"),
            (Duration::from_secs(30), "30s"),
            (Duration::from_secs(180), "3m0s"),
            (Duration::from_secs(600), "10m0s"),
            (Duration::from_millis(90_250), "1m30.25s"),
            (Duration::from_secs(3600), "1h0m0s"),
            (Duration::from_secs(3723), "1h2m3s"),
        ] {
            assert_eq!(go_duration(d), want);
        }
    }
}
