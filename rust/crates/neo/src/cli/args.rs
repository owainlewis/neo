//! Argument parsing with the semantics of Go's `flag` package, which the
//! command line was built on: flags stop at the first positional argument,
//! one or two dashes are equivalent, `--` ends the flags, and a value follows
//! either `=` or as the next argument.
//!
//! This is hand-rolled rather than built on an argument-parsing crate because
//! those rules (and the exact error texts, which the usage tests pin) are not
//! any such crate's defaults.

use std::io::Read;
use std::time::Duration;

use neo_support::gofmt::quote;

use super::io::Stdin;

pub(crate) const AGENT_NEEDS_NAME: &str = "--agent needs a name, for example --agent=reviewer";

/// Remove `--agent` from anywhere in `args` and return its value. It is
/// handled before dispatch because it has to be readable before the
/// subcommand is known. The last occurrence wins.
pub(crate) fn take_agent_flag(args: &[String]) -> Result<(Vec<String>, String), &'static str> {
    let mut out = Vec::with_capacity(args.len());
    let mut name: Option<&str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        if flag != "--agent" && flag != "-agent" {
            out.push(arg.clone());
            continue;
        }
        name = Some(match value {
            Some(value) => value,
            None => iter.next().ok_or(AGENT_NEEDS_NAME)?,
        });
    }
    match name {
        None => Ok((out, String::new())),
        Some(name) if name.trim().is_empty() => Err(AGENT_NEEDS_NAME),
        Some(name) => Ok((out, name.trim().to_string())),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeadlessOptions {
    /// `None` when the timeout is zero or negative: no deadline.
    pub(crate) timeout: Option<Duration>,
    pub(crate) json: bool,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Parse `neo run` arguments and assemble the prompt.
///
/// stdin is the prompt when no prompt argument is given, and is prepended to
/// the arguments when one of them is `-`. It is never read otherwise: a
/// harness that keeps an idle pipe open on stdin would block the read forever.
pub(crate) fn parse_headless_args(
    args: &[String],
    stdin: Stdin,
) -> Result<(HeadlessOptions, String), String> {
    if args.iter().any(|arg| {
        arg == "--permission"
            || arg == "-permission"
            || arg.starts_with("--permission=")
            || arg.starts_with("-permission=")
    }) {
        return Err("--permission has been removed; run Neo inside a sandbox and use tool_approvals for optional interactive confirmations".to_string());
    }
    let mut options = HeadlessOptions {
        timeout: Some(DEFAULT_TIMEOUT),
        json: false,
    };
    let positional = parse_flags(args, &mut options)?;

    let mut parts: Vec<String> = Vec::with_capacity(positional.len() + 1);
    let mut want_stdin = false;
    for arg in positional {
        if arg == "-" {
            want_stdin = true;
        } else {
            parts.push(arg.clone());
        }
    }
    if want_stdin || parts.is_empty() {
        if let Stdin::Piped(mut reader) = stdin {
            let mut bytes = Vec::new();
            // Go names the file it was reading: `read /dev/stdin: <strerror>`.
            reader.read_to_end(&mut bytes).map_err(|err| {
                format!(
                    "read stdin: read /dev/stdin: {}",
                    neo_base::atomicfile::strerror(&err)
                )
            })?;
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim();
            if !text.is_empty() {
                parts.insert(0, text.to_string());
            }
        }
    }
    let prompt = parts.join(" ").trim().to_string();
    if prompt.is_empty() {
        return Err("neo run: missing prompt".to_string());
    }
    Ok((options, prompt))
}

/// Go's `FlagSet.Parse` for the two `run` flags. Returns the remaining
/// (positional) arguments.
fn parse_flags<'a>(
    args: &'a [String],
    options: &mut HeadlessOptions,
) -> Result<&'a [String], String> {
    let mut rest = args;
    loop {
        let Some((arg, tail)) = rest.split_first() else {
            return Ok(rest);
        };
        if arg.len() < 2 || !arg.starts_with('-') {
            return Ok(rest);
        }
        let body = match arg.strip_prefix("--") {
            Some("") => return Ok(tail), // "--" terminates the flags
            Some(body) => body,
            None => &arg[1..],
        };
        if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        rest = tail;
        // An equals sign cannot be the first character of the name.
        let (name, value) = match body[1..].find('=') {
            Some(i) => (&body[..=i], Some(&body[i + 2..])),
            None => (body, None),
        };
        match name {
            "json" => {
                options.json = match value {
                    None => true,
                    Some(value) => parse_bool(value).ok_or_else(|| {
                        format!(
                            "invalid boolean value {} for -json: parse error",
                            quote(value)
                        )
                    })?,
                };
            }
            "timeout" => {
                let value = match value {
                    Some(value) => value,
                    None => {
                        let Some((next, tail)) = rest.split_first() else {
                            return Err("flag needs an argument: -timeout".to_string());
                        };
                        rest = tail;
                        next.as_str()
                    }
                };
                let nanos = parse_duration(value).ok_or_else(|| {
                    format!(
                        "invalid value {} for flag -timeout: parse error",
                        quote(value)
                    )
                })?;
                options.timeout = u64::try_from(nanos)
                    .ok()
                    .filter(|nanos| *nanos > 0)
                    .map(Duration::from_nanos);
            }
            "help" | "h" => return Err("flag: help requested".to_string()),
            other => return Err(format!("flag provided but not defined: -{other}")),
        }
    }
}

/// Go's `strconv.ParseBool`.
fn parse_bool(text: &str) -> Option<bool> {
    match text {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Go's `time.ParseDuration`: a signed sequence of decimal numbers, each with
/// an optional fraction and a unit (`ns`, `us`, `µs`, `ms`, `s`, `m`, `h`),
/// such as `300ms`, `-1.5h` or `2h45m`. Returns nanoseconds, or `None` for a
/// malformed or out-of-range value.
pub(crate) fn parse_duration(text: &str) -> Option<i64> {
    let (negative, mut s) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if s == "0" {
        return Some(0);
    }
    if s.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    while !s.is_empty() {
        // Integer part.
        let int_len = s.bytes().take_while(u8::is_ascii_digit).count();
        let mut value: u64 = 0;
        for digit in s[..int_len].bytes() {
            value = value
                .checked_mul(10)?
                .checked_add(u64::from(digit - b'0'))?;
            if value > 1 << 63 {
                return None;
            }
        }
        s = &s[int_len..];
        // Fraction: digits beyond what fits are dropped, as in Go.
        let mut fraction: u64 = 0;
        let mut scale: f64 = 1.0;
        let mut frac_len = 0;
        if let Some(after_dot) = s.strip_prefix('.') {
            frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            let mut overflow = false;
            for digit in after_dot[..frac_len].bytes() {
                if overflow {
                    continue;
                }
                if fraction > (1 << 63) / 10 {
                    overflow = true;
                    continue;
                }
                let next = fraction * 10 + u64::from(digit - b'0');
                if next > 1 << 63 {
                    overflow = true;
                    continue;
                }
                fraction = next;
                scale *= 10.0;
            }
            s = &after_dot[frac_len..];
        }
        if int_len == 0 && frac_len == 0 {
            return None;
        }
        // Unit: everything up to the next digit or dot.
        let unit_len = s
            .bytes()
            .take_while(|b| *b != b'.' && !b.is_ascii_digit())
            .count();
        let unit: u64 = match &s[..unit_len] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return None,
        };
        s = &s[unit_len..];
        if value > (1 << 63) / unit {
            return None;
        }
        value *= unit;
        if fraction > 0 {
            // Float arithmetic, like Go, so the result is identical.
            value += scaled_fraction(fraction, unit, scale);
            if value > 1 << 63 {
                return None;
            }
        }
        total = total.checked_add(value)?;
        if total > 1 << 63 {
            return None;
        }
    }
    if negative {
        return 0i64.checked_sub_unsigned(total);
    }
    i64::try_from(total).ok()
}

fn scaled_fraction(fraction: u64, unit: u64, scale: f64) -> u64 {
    (fraction as f64 * (unit as f64 / scale)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::io::testing::piped;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    fn parse(args: &[&str]) -> Result<(HeadlessOptions, String), String> {
        parse_headless_args(&strings(args), Stdin::Unavailable)
    }

    // Go: TestTakeAgentFlag
    #[test]
    fn take_agent_flag_cases() {
        let ok = |args: &[&str], want_args: &[&str], want_name: &str| {
            let (rest, name) = take_agent_flag(&strings(args)).unwrap();
            assert_eq!(rest, strings(want_args), "{args:?}");
            assert_eq!(name, want_name, "{args:?}");
        };
        ok(&["run", "hello"], &["run", "hello"], "");
        ok(&["--agent=reviewer"], &[], "reviewer");
        ok(&["--agent", "reviewer"], &[], "reviewer");
        ok(&["-agent=reviewer"], &[], "reviewer");
        ok(
            &["run", "--agent=reviewer", "--json", "do the thing"],
            &["run", "--json", "do the thing"],
            "reviewer",
        );
        // The last one wins and the name is trimmed.
        ok(&["--agent=a", "run", "--agent", " b "], &["run"], "b");
        for bad in [
            &["--agent"][..],
            &["--agent="],
            &["--agent", " "],
            &["run", "hi", "--agent"],
        ] {
            assert_eq!(take_agent_flag(&strings(bad)), Err(AGENT_NEEDS_NAME));
        }
    }

    // Go: TestParseHeadlessArgsDefaults
    #[test]
    fn defaults() {
        let (options, prompt) = parse(&["Review", "the", "repo"]).unwrap();
        assert_eq!(prompt, "Review the repo");
        assert_eq!(options.timeout, Some(Duration::from_secs(600)));
        assert!(!options.json);
    }

    // Go: TestParseHeadlessArgsRejectsRemovedPermissionFlag
    #[test]
    fn rejects_removed_permission_flag() {
        for args in [
            &["--permission", "readonly", "prompt"][..],
            &["prompt", "--permission", "readonly"],
            &["--permission=readonly", "prompt"],
            &["prompt", "-permission=readonly"],
        ] {
            let err = parse(args).unwrap_err();
            assert!(err.starts_with("--permission has been removed; run Neo inside a sandbox"));
        }
    }

    // Go: TestParseHeadlessArgsRequiresPrompt
    #[test]
    fn requires_prompt() {
        assert_eq!(parse(&["--json"]).unwrap_err(), "neo run: missing prompt");
        assert_eq!(parse(&["  "]).unwrap_err(), "neo run: missing prompt");
        assert_eq!(
            parse_headless_args(&strings(&["--json"]), piped("  \n")).unwrap_err(),
            "neo run: missing prompt"
        );
    }

    // Go: TestParseHeadlessArgsReadsInjectedPipedInput
    #[test]
    fn reads_piped_input() {
        let (_, prompt) = parse_headless_args(&[], piped("from stdin\n")).unwrap();
        assert_eq!(prompt, "from stdin");
        let (_, prompt) =
            parse_headless_args(&strings(&["from", "args", "-"]), piped("from stdin\n")).unwrap();
        assert_eq!(prompt, "from stdin from args");
    }

    /// A reader that fails the test if it is ever read.
    struct Untouchable;

    impl Read for Untouchable {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("stdin must not be read"))
        }
    }

    // Go: TestParseHeadlessArgsIgnoresStdinWhenPromptGiven
    #[test]
    fn ignores_stdin_when_prompt_given() {
        let stdin = Stdin::Piped(Box::new(Untouchable));
        let (_, prompt) = parse_headless_args(&strings(&["from", "args"]), stdin).unwrap();
        assert_eq!(prompt, "from args");
        let err = parse_headless_args(&[], Stdin::Piped(Box::new(Untouchable))).unwrap_err();
        assert_eq!(err, "read stdin: read /dev/stdin: stdin must not be read");
    }

    #[test]
    fn flags_follow_go_flag_semantics() {
        // Parsing stops at the first positional.
        let (options, prompt) = parse(&["hello", "--json"]).unwrap();
        assert_eq!((options.json, prompt.as_str()), (false, "hello --json"));
        // "--" ends the flags.
        let (options, prompt) = parse(&["--json", "--", "--not-a-flag"]).unwrap();
        assert_eq!((options.json, prompt.as_str()), (true, "--not-a-flag"));
        // One or two dashes; "=" or the next argument.
        let (options, _) = parse(&["-json", "--timeout=30s", "hi"]).unwrap();
        assert_eq!(
            (options.json, options.timeout),
            (true, Some(Duration::from_secs(30)))
        );
        let (options, _) = parse(&["--json=true", "-timeout", "1m30s", "hi"]).unwrap();
        assert_eq!(
            (options.json, options.timeout),
            (true, Some(Duration::from_secs(90)))
        );
        let (options, _) = parse(&["--json=0", "hi"]).unwrap();
        assert!(!options.json);
        // A lone "-" is positional (the stdin marker), not a flag.
        let (options, prompt) = parse(&["-", "--json"]).unwrap();
        assert_eq!((options.json, prompt.as_str()), (false, "--json"));
        // Zero or negative timeouts mean no deadline.
        assert_eq!(parse(&["--timeout=0", "hi"]).unwrap().0.timeout, None);
        assert_eq!(parse(&["--timeout=-5s", "hi"]).unwrap().0.timeout, None);
    }

    #[test]
    fn flag_errors_match_go() {
        for (args, want) in [
            (
                &["--bogus", "hi"][..],
                "flag provided but not defined: -bogus",
            ),
            (
                &["--bogus=1", "hi"],
                "flag provided but not defined: -bogus",
            ),
            (
                &["--timeout", "soon", "hi"],
                "invalid value \"soon\" for flag -timeout: parse error",
            ),
            (
                &["--timeout=5", "hi"],
                "invalid value \"5\" for flag -timeout: parse error",
            ),
            (
                &["--json=maybe", "hi"],
                "invalid boolean value \"maybe\" for -json: parse error",
            ),
            (&["--timeout"], "flag needs an argument: -timeout"),
            (&["-h"], "flag: help requested"),
            (&["--help"], "flag: help requested"),
            (&["---x"], "bad flag syntax: ---x"),
            (&["-=x"], "bad flag syntax: -=x"),
        ] {
            assert_eq!(parse(args).unwrap_err(), want, "{args:?}");
        }
    }

    #[test]
    fn durations_parse_like_go() {
        const S: i64 = 1_000_000_000;
        for (text, want) in [
            ("0", Some(0)),
            ("5s", Some(5 * S)),
            ("30s", Some(30 * S)),
            ("10m", Some(600 * S)),
            ("1m30s", Some(90 * S)),
            ("1.5h30m", Some(7200 * S)),
            ("1h", Some(3600 * S)),
            ("300ms", Some(300_000_000)),
            ("1.5s", Some(1_500_000_000)),
            (".5s", Some(500_000_000)),
            ("5.s", Some(5 * S)),
            ("1us", Some(1_000)),
            ("1µs", Some(1_000)),
            ("1ns", Some(1)),
            ("-5s", Some(-5 * S)),
            ("+5s", Some(5 * S)),
            ("", None),
            ("5", None),
            ("soon", None),
            ("s", None),
            (".s", None),
            ("5x", None),
            ("-", None),
            ("1h 30m", None),
            ("9223372036854775807ns", Some(i64::MAX)),
            ("9223372036854775808ns", None),
            ("-9223372036854775808ns", Some(i64::MIN)),
            ("99999999999h", None),
        ] {
            assert_eq!(parse_duration(text), want, "{text:?}");
        }
    }
}
