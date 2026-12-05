//! Optional structured debug logging. Port of `internal/logx`.
//!
//! Disabled unless `NEO_LOG` names a file. Records are JSON lines shaped like
//! Go's `slog.JSONHandler` output (`time`, `level`, `msg`, then fields).
//! Payloads are logged as a size and SHA-256 unless `NEO_LOG_VERBOSE` is set,
//! and known secrets are redacted either way.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const DEFAULT_PREVIEW_LIMIT: usize = 240;

#[derive(Default)]
struct State {
    file: Option<File>,
    verbose: bool,
    secrets: Vec<String>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(PoisonError::into_inner)
}

fn env_bool(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_secrets() -> Vec<String> {
    [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "GOOGLE_API_KEY",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok())
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty())
    .collect()
}

/// Configure logging from `NEO_LOG` / `NEO_LOG_VERBOSE`. An error means the
/// log file could not be opened; logging stays disabled and the caller warns.
pub fn init_from_env() -> io::Result<()> {
    let path = std::env::var("NEO_LOG")
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut st = lock();
    st.file = None;
    st.verbose = env_bool("NEO_LOG_VERBOSE");
    st.secrets = env_secrets();
    if path.is_empty() {
        return Ok(());
    }
    let path = Path::new(&path);
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)?;
    }
    st.file = Some(
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?,
    );
    Ok(())
}

/// Stop logging and release the file.
pub fn close() {
    let mut st = lock();
    st.file = None;
    st.secrets.clear();
    st.verbose = false;
}

/// Whether full payloads are logged.
pub fn verbose() -> bool {
    lock().verbose
}

/// Write one debug record. A no-op unless logging is enabled.
pub fn debug(msg: &str, fields: &[(&str, Value)]) {
    let mut st = lock();
    let Some(file) = st.file.as_mut() else { return };
    // Field order is part of the format: time, level, msg, then caller order.
    let mut line = String::with_capacity(128);
    line.push_str("{\"time\":");
    line.push_str(&Value::String(rfc3339_nanos(SystemTime::now())).to_string());
    line.push_str(",\"level\":\"DEBUG\",\"msg\":");
    line.push_str(&Value::String(msg.to_string()).to_string());
    for (key, value) in fields {
        line.push(',');
        line.push_str(&Value::String((*key).to_string()).to_string());
        line.push(':');
        line.push_str(&value.to_string());
    }
    line.push_str("}\n");
    let _ = file.write_all(line.as_bytes());
}

fn patterns() -> &'static [(Regex, &'static str); 3] {
    static PATTERNS: OnceLock<[(Regex, &'static str); 3]> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // These literals are valid; a failure here would be a programming
        // error caught by the unit tests, so fall back to a never-matching
        // pattern rather than panicking in library code.
        let re = |p: &str| Regex::new(p).unwrap_or_else(|_| never_matches());
        [
            (re(r"(?i)bearer\s+[A-Za-z0-9._-]+"), "Bearer [REDACTED]"),
            (re(r"sk-ant-[A-Za-z0-9_-]+"), "[REDACTED]"),
            (re(r"sk-[A-Za-z0-9_-]+"), "[REDACTED]"),
        ]
    })
}

fn never_matches() -> Regex {
    #[allow(clippy::unwrap_used)] // "$^" is a constant, valid pattern.
    Regex::new("$^").unwrap()
}

fn redact(s: &str) -> String {
    let secrets = lock().secrets.clone();
    let mut out = s.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(secret.as_str(), "[REDACTED]");
    }
    for (re, replacement) in patterns() {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

/// Redact secrets and clip to `limit` bytes (0 means the default preview size).
pub fn safe_string(s: &str, limit: usize) -> String {
    let limit = if limit == 0 {
        DEFAULT_PREVIEW_LIMIT
    } else {
        limit
    };
    let redacted = redact(s);
    if redacted.len() <= limit {
        return redacted;
    }
    let mut end = limit;
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated)", &redacted[..end])
}

fn sensitive_key(key: &str) -> bool {
    let k = key.trim().to_lowercase();
    [
        "api_key",
        "apikey",
        "token",
        "secret",
        "password",
        "authorization",
    ]
    .iter()
    .any(|needle| k.contains(needle))
}

/// Redact a JSON value recursively: strings are clipped and scrubbed, values
/// under sensitive keys are replaced outright.
pub fn safe_any(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(safe_string(s, DEFAULT_PREVIEW_LIMIT)),
        Value::Array(items) => Value::Array(items.iter().map(safe_any).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if sensitive_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), safe_any(v));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// A loggable form of a request/response payload: the redacted text when
/// verbose, otherwise its size and digest.
pub fn payload_value(payload: &str) -> Value {
    let payload = redact(payload);
    if verbose() {
        return Value::String(payload);
    }
    let digest = Sha256::digest(payload.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    json!({"bytes": payload.len(), "sha256": hex})
}

/// RFC 3339 UTC timestamp with nanoseconds, e.g. `2026-12-05T13:09:51.801657640Z`.
pub fn rfc3339_nanos(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (y, m, day) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        y,
        m,
        day,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        d.subsec_nanos()
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(rfc3339_nanos(UNIX_EPOCH), "1970-01-01T00:00:00.000000000Z");
        let t = UNIX_EPOCH + Duration::new(1_796_476_191, 801_657_640);
        assert_eq!(rfc3339_nanos(t), "2026-12-05T13:09:51.801657640Z");
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn redacts_known_key_shapes() {
        assert_eq!(
            safe_string("Authorization: Bearer abc.def-123", 0),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            safe_string("key sk-ant-abc_123 and sk-proj-9", 0),
            "key [REDACTED] and [REDACTED]"
        );
    }

    #[test]
    fn clips_long_strings() {
        let out = safe_string(&"x".repeat(300), 10);
        assert_eq!(out, format!("{}...(truncated)", "x".repeat(10)));
    }

    #[test]
    fn safe_any_scrubs_sensitive_keys() {
        let v = json!({"api_key": "secret", "nested": [{"Authorization": "x", "command": "ls"}], "n": 3});
        assert_eq!(
            safe_any(&v),
            json!({"api_key": "[REDACTED]", "nested": [{"Authorization": "[REDACTED]", "command": "ls"}], "n": 3})
        );
    }

    #[test]
    fn payload_is_summarised_unless_verbose() {
        let v = payload_value("hello");
        assert_eq!(v["bytes"], 5);
        assert_eq!(
            v["sha256"],
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
