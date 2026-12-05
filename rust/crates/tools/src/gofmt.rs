//! Go-compatible value formatting.
//!
//! Tool errors are read by the model and pinned by the conformance suite, and
//! several of them embed values formatted by Go's `fmt` verbs or by
//! `time.Duration.String()`.

use std::time::Duration;

use serde_json::Value;

/// Format a duration the way Go's `time.Duration.String()` does: `"1s"`,
/// `"500ms"`, `"2m0s"`, `"1.5s"`, `"1h0m0s"`, `"0s"`.
pub fn go_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < 1_000_000_000 {
        let (unit, per) = if nanos < 1_000 {
            ("ns", 1)
        } else if nanos < 1_000_000 {
            ("µs", 1_000)
        } else {
            ("ms", 1_000_000)
        };
        return format!("{}{}", with_fraction(nanos / per, nanos % per, per), unit);
    }
    let total_secs = nanos / 1_000_000_000;
    let secs = with_fraction(total_secs % 60, nanos % 1_000_000_000, 1_000_000_000);
    let minutes = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    if hours > 0 {
        format!("{hours}h{minutes}m{secs}s")
    } else if minutes > 0 {
        format!("{minutes}m{secs}s")
    } else {
        format!("{secs}s")
    }
}

/// `whole.frac` with trailing zeros (and a bare point) removed. `scale` is the
/// power of ten that `frac` is a fraction of.
fn with_fraction(whole: u128, frac: u128, scale: u128) -> String {
    if frac == 0 {
        return whole.to_string();
    }
    let width = scale.to_string().len() - 1;
    let digits = format!("{frac:0width$}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
}

/// Round to the nearest millisecond, halves away from zero, like Go's
/// `d.Round(time.Millisecond)`.
pub(crate) fn round_to_millis(d: Duration) -> Duration {
    let millis = (d.as_nanos() + 500_000) / 1_000_000;
    Duration::from_millis(u64::try_from(millis).unwrap_or(u64::MAX))
}

/// A float64 as Go's `%v` prints it (`strconv.FormatFloat(f, 'g', -1, 64)`):
/// the shortest digits that round-trip, in exponent form when the decimal
/// exponent is below -4 or at least 6
/// (`1e+06`, `1e-05`).
pub(crate) fn go_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.to_string();
    }
    // Rust's `{:e}` also prints the shortest round-tripping digits.
    let scientific = format!("{f:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
    } else {
        format!("{f}")
    }
}

/// A decoded JSON value as Go's `%v` prints the equivalent `any`
/// (`float64`, `string`, `bool`, `nil`, `[]any`, `map[string]any`).
pub(crate) fn go_value(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), go_float),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(go_value).collect();
            format!("[{}]", parts.join(" "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k}:{}", go_value(v)))
                .collect();
            format!("map[{}]", parts.join(" "))
        }
    }
}

/// Decode bytes the way Go's JSON encoder later renders a Go string: valid
/// UTF-8 is kept and every invalid byte becomes one U+FFFD. (Rust's
/// `from_utf8_lossy` replaces a whole truncated sequence with a single U+FFFD.)
pub(crate) fn go_lossy(mut bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                out.push_str(valid);
                return out;
            }
            Err(err) => {
                let (valid, rest) = bytes.split_at(err.valid_up_to());
                out.push_str(&String::from_utf8_lossy(valid));
                out.push('\u{fffd}');
                bytes = rest.get(1..).unwrap_or_default();
            }
        }
    }
}

/// Parse a float the way Go's `strconv.ParseFloat(s, 64)` does for decimal
/// input: out-of-range values saturate (to infinity or zero) rather than
/// fail, and digit-separating underscores are allowed. `None` means Go
/// reports a syntax error. Hexadecimal floats (`0x1p4`) are not supported.
pub(crate) fn go_parse_float(s: &str) -> Option<f64> {
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    // Go accepts a sign on infinity but not on NaN; Rust accepts both.
    if unsigned.len() != s.len() && unsigned.eq_ignore_ascii_case("nan") {
        return None;
    }
    if !s.contains('_') {
        return s.parse().ok();
    }
    if !underscores_ok(unsigned) {
        return None;
    }
    s.replace('_', "").parse().ok()
}

/// Go's `underscoreOK` for a decimal literal without its sign: every
/// underscore must sit between two digits.
fn underscores_ok(s: &str) -> bool {
    let mut saw = '^';
    for c in s.chars() {
        if c.is_ascii_digit() {
            saw = '0';
        } else if c == '_' {
            if saw != '0' {
                return false;
            }
            saw = '_';
        } else {
            if saw == '_' {
                return false;
            }
            saw = '!';
        }
    }
    saw != '_'
}

/// A string as Go's `%q` prints it (`strconv.Quote`).
///
/// Go escapes every rune `unicode.IsPrint` rejects. Without Unicode tables
/// this covers control characters, non-ASCII spaces and the common format
/// characters; other unprintable runes (unassigned code points, for
/// instance) are left as they are.
pub(crate) fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{07}' => out.push_str("\\a"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0b}' => out.push_str("\\v"),
            c if is_printable(c) => out.push(c),
            c if (c as u32) < 0x80 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

fn is_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    !matches!(
        c,
        '\u{ad}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durations_print_like_go() {
        let cases: &[(Duration, &str)] = &[
            (Duration::ZERO, "0s"),
            (Duration::from_nanos(1), "1ns"),
            (Duration::from_nanos(1_500), "1.5µs"),
            (Duration::from_micros(250), "250µs"),
            (Duration::from_millis(500), "500ms"),
            (Duration::from_micros(100_250), "100.25ms"),
            (Duration::from_secs(1), "1s"),
            (Duration::from_millis(1_500), "1.5s"),
            (Duration::from_nanos(1_000_000_001), "1.000000001s"),
            (Duration::from_secs(59), "59s"),
            (Duration::from_secs(60), "1m0s"),
            (Duration::from_secs(120), "2m0s"),
            (Duration::from_millis(90_500), "1m30.5s"),
            (Duration::from_secs(600), "10m0s"),
            (Duration::from_secs(3600), "1h0m0s"),
            (Duration::from_secs(3661), "1h1m1s"),
            (Duration::from_secs(100 * 3600), "100h0m0s"),
        ];
        for (d, want) in cases {
            assert_eq!(go_duration(*d), *want);
        }
    }

    #[test]
    fn rounding_to_milliseconds_is_half_away_from_zero() {
        assert_eq!(
            round_to_millis(Duration::from_micros(100_499)),
            Duration::from_millis(100)
        );
        assert_eq!(
            round_to_millis(Duration::from_micros(100_500)),
            Duration::from_millis(101)
        );
        assert_eq!(
            round_to_millis(Duration::from_nanos(499_999)),
            Duration::ZERO
        );
    }

    #[test]
    fn floats_print_like_go_percent_v() {
        let cases: &[(f64, &str)] = &[
            (0.0, "0"),
            (-2.0, "-2"),
            (90.0, "90"),
            (1.5, "1.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1e-10, "1e-10"),
            (1.5e-7, "1.5e-07"),
            (99999.0, "99999"),
            (123456.5, "123456.5"),
            (1e6, "1e+06"),
            (-1e6, "-1e+06"),
            (1234567.5, "1.2345675e+06"),
            (1e21, "1e+21"),
            (1.25e300, "1.25e+300"),
            (-1e21, "-1e+21"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "+Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ];
        for (f, want) in cases {
            assert_eq!(go_float(*f), *want);
        }
    }

    #[test]
    fn json_values_print_like_go_percent_v() {
        assert_eq!(go_value(&json!(true)), "true");
        assert_eq!(go_value(&json!(-2)), "-2");
        assert_eq!(go_value(&json!("soon")), "soon");
        assert_eq!(go_value(&json!([1, "a", null, [2.5]])), "[1 a <nil> [2.5]]");
        assert_eq!(
            go_value(&json!({"b": 1, "a": {"c": false}})),
            "map[a:map[c:false] b:1]"
        );
        assert_eq!(go_value(&json!({})), "map[]");
        assert_eq!(go_value(&json!([])), "[]");
    }

    #[test]
    fn invalid_utf8_becomes_one_replacement_per_byte() {
        assert_eq!(go_lossy(b"plain"), "plain");
        assert_eq!(go_lossy(b"a\xffb\xc3"), "a\u{fffd}b\u{fffd}");
        assert_eq!(go_lossy(b"\xe2\x82"), "\u{fffd}\u{fffd}");
        assert_eq!(
            go_lossy("h\u{e9}llo \u{1f600}".as_bytes()),
            "h\u{e9}llo \u{1f600}"
        );
        assert_eq!(go_lossy(b""), "");
    }

    #[test]
    fn floats_parse_like_go() {
        let ok: &[(&str, f64)] = &[
            ("90", 90.0),
            ("+3", 3.0),
            (".5", 0.5),
            ("5.", 5.0),
            ("1e2", 100.0),
            ("1_0", 10.0),
            ("1_000.5", 1000.5),
            ("inf", f64::INFINITY),
            ("Infinity", f64::INFINITY),
            ("-Inf", f64::NEG_INFINITY),
            ("1e400", f64::INFINITY),
            ("1e-400", 0.0),
            ("-5", -5.0),
        ];
        for (s, want) in ok {
            assert_eq!(go_parse_float(s), Some(*want), "{s}");
        }
        assert!(go_parse_float("NaN").is_some_and(f64::is_nan));
        for s in [
            "", "soon", "5m", "0x10", "-nan", "+NaN", "_1", "1_", "1__0", "1_.5", "1._5", " 7",
            "1e",
        ] {
            assert_eq!(go_parse_float(s), None, "{s:?}");
        }
    }

    #[test]
    fn strings_quote_like_go_percent_q() {
        assert_eq!(go_quote("soon"), "\"soon\"");
        assert_eq!(go_quote(""), "\"\"");
        assert_eq!(go_quote("a \"b\" \\ c"), "\"a \\\"b\\\" \\\\ c\"");
        assert_eq!(go_quote("tab\tnl\ncr\r"), "\"tab\\tnl\\ncr\\r\"");
        assert_eq!(go_quote("\u{1}\u{7f}"), "\"\\x01\\x7f\"");
        assert_eq!(go_quote("héllo ☺ 😀"), "\"héllo ☺ 😀\"");
        assert_eq!(go_quote("\u{a0}\u{200b}"), "\"\\u00a0\\u200b\"");
    }
}
