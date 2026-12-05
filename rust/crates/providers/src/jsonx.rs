//! JSON helpers shared by the adapters, mostly to keep Go's `encoding/json`
//! semantics where they are visible on the wire.

use std::borrow::Cow;

use neo_llm::{Input, Request};
use serde_json::{Number, Value};

/// Decode a tool call's arguments from JSON text.
///
/// Like Go decoding into a `map[string]any`: an object is accepted, `null`
/// leaves the arguments untouched (`None`), anything else is an error.
/// Numbers are normalised the way a Go round trip would (see
/// [`normalize_numbers`]).
pub(crate) fn parse_tool_input(text: &str) -> Result<Option<Input>, serde_json::Error> {
    let mut input: Option<Input> = serde_json::from_str(text)?;
    if let Some(map) = input.as_mut() {
        normalize_input(map);
    }
    Ok(input)
}

pub(crate) fn normalize_input(input: &mut Input) {
    for value in input.values_mut() {
        normalize_numbers(value);
    }
}

/// Make numbers re-serialise as Go would after a `float64` round trip.
///
/// Go decodes every JSON number in tool arguments as `float64` and writes
/// integral values without a fraction, so `1.0` comes back as `1` and integers
/// beyond 2^53 lose their low bits. serde_json would keep `1.0` as `1.0`, which
/// changes the bytes a tool call is replayed with.
pub(crate) fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if let Some(normal) = go_number(number) {
                *number = normal;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(map) => map.values_mut().for_each(normalize_numbers),
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

const EXACT_INTEGERS: u64 = 1 << 53;

fn go_number(number: &Number) -> Option<Number> {
    if let Some(unsigned) = number.as_u64() {
        // Exactly representable integers are already what Go would print.
        return (unsigned > EXACT_INTEGERS)
            .then(|| rounded(unsigned as f64))
            .flatten();
    }
    if let Some(signed) = number.as_i64() {
        return (signed.unsigned_abs() > EXACT_INTEGERS)
            .then(|| rounded(signed as f64))
            .flatten();
    }
    integral(number.as_f64()?)
}

/// An integer after its trip through `float64`.
fn rounded(float: f64) -> Option<Number> {
    integral(float).or_else(|| Number::from_f64(float))
}

/// The integer form of an integral float, when it fits a 64-bit integer.
fn integral(float: f64) -> Option<Number> {
    const U64_LIMIT: f64 = 18_446_744_073_709_551_616.0;
    const I64_MIN: f64 = -9_223_372_036_854_775_808.0;
    if !float.is_finite() || float.fract() != 0.0 {
        return None;
    }
    if float == 0.0 && float.is_sign_negative() {
        return None; // Go keeps the sign: -0
    }
    if (0.0..U64_LIMIT).contains(&float) {
        Some(Number::from(float as u64))
    } else if (I64_MIN..0.0).contains(&float) {
        Some(Number::from(float as i64))
    } else {
        None
    }
}

/// Serialise tool arguments for a wire field that carries JSON *inside a
/// string* (`arguments` in the OpenAI APIs); absent or empty arguments are `{}`.
///
/// In a request body, how a number or an escape is spelled is invisible to a
/// JSON parser. Here the encoded text is itself a string value, so its exact
/// spelling is part of what the server receives. To keep that value identical
/// to Go's, this writes what Go's encoder would: keys sorted, `<`, `>`, `&`,
/// U+2028 and U+2029 escaped in strings, and floats in Go's format.
pub(crate) fn marshal_tool_arguments(input: Option<&Input>) -> String {
    let mut out = String::new();
    match input {
        Some(map) if !map.is_empty() => write_go_object(map, &mut out),
        _ => out.push_str("{}"),
    }
    out
}

fn write_go_object(map: &Input, out: &mut String) {
    out.push('{');
    for (i, (key, value)) in map.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_go_string(key, out);
        out.push(':');
        write_go_value(value, out);
    }
    out.push('}');
}

fn write_go_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(number) => write_go_number(number, out),
        Value::String(text) => write_go_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_go_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => write_go_object(map, out),
    }
}

fn write_go_string(text: &str, out: &mut String) {
    // serde_json and Go agree on quoting and control characters; Go escapes
    // these five characters as well.
    let quoted = Value::String(text.to_string()).to_string();
    for c in quoted.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
}

/// Go writes a float in plain decimal unless it is below 1e-6 or at least
/// 1e21 in magnitude, where it uses an exponent with an explicit sign.
fn write_go_number(number: &Number, out: &mut String) {
    let float = match number.as_f64() {
        Some(float) if number.is_f64() => float,
        _ => return out.push_str(&number.to_string()),
    };
    let magnitude = float.abs();
    if magnitude != 0.0 && !(1e-6..1e21).contains(&magnitude) {
        let text = format!("{float:e}");
        match text.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => {
                out.push_str(&format!("{mantissa}e+{exponent}"));
            }
            _ => out.push_str(&text),
        }
    } else {
        out.push_str(&format!("{float}"));
    }
}

/// A response body as text for an error message (`string(raw)` in Go).
pub(crate) fn lossy(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

/// The system prompt as one string, for APIs without cache-breakpoint blocks:
/// non-empty blocks joined by a blank line, or the plain `system` string when
/// the request has no blocks.
pub(crate) fn system_text(req: &Request) -> String {
    if req.system_blocks.is_empty() {
        return req.system.clone();
    }
    req.system_blocks
        .iter()
        .filter(|block| !block.text.is_empty())
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_llm::SystemBlock;
    use serde_json::json;

    #[test]
    fn integral_floats_lose_their_fraction_like_go() {
        let mut input = parse_tool_input(
            r#"{"a":1.0,"b":2.5,"c":[3.0,{"d":-4.0}],"e":1e2,"f":7,"g":-0.0,"h":1e300,"i":"1.0"}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::to_string(&input).unwrap(),
            r#"{"a":1,"b":2.5,"c":[3,{"d":-4}],"e":100,"f":7,"g":-0.0,"h":1e+300,"i":"1.0"}"#
        );
        // Idempotent.
        normalize_input(&mut input);
        assert_eq!(input["a"], json!(1));
    }

    #[test]
    fn large_integers_round_through_float64_like_go() {
        let input = parse_tool_input(
            r#"{"exact":9007199254740992,"odd":9007199254740993,"neg":-9007199254740993,"max":18446744073709551615}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(input["exact"], json!(9_007_199_254_740_992u64));
        assert_eq!(input["odd"], json!(9_007_199_254_740_992u64));
        assert_eq!(input["neg"], json!(-9_007_199_254_740_992i64));
        // 2^64 does not fit an integer; it stays a float.
        assert!(input["max"].is_f64());
    }

    #[test]
    fn tool_input_must_be_an_object_or_null() {
        assert_eq!(parse_tool_input("null").unwrap(), None);
        assert_eq!(parse_tool_input("{}").unwrap(), Some(Input::new()));
        assert!(parse_tool_input("[1]").is_err());
        assert!(parse_tool_input("\"x\"").is_err());
        assert!(parse_tool_input("{\"command\": ").is_err());
        assert!(parse_tool_input("").is_err());
    }

    #[test]
    fn tool_arguments_are_written_like_go() {
        assert_eq!(marshal_tool_arguments(None), "{}");
        assert_eq!(marshal_tool_arguments(Some(&Input::new())), "{}");
        let plain = parse_tool_input(r#"{"b":[1,null,true,{"z":false}],"a":"x \"y\"\n\u0001"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(
            marshal_tool_arguments(Some(&plain)),
            r#"{"a":"x \"y\"\n\u0001","b":[1,null,true,{"z":false}]}"#
        );
        assert_eq!(
            marshal_tool_arguments(Some(&plain)),
            neo_llm::marshal_tool_input(Some(&plain))
        );

        // What the Go binary sends for `echo <hi> & 1` (observed on the wire).
        let html = parse_tool_input("{\"command\":\"echo <hi> & 1\",\"<k>\":\"\u{2028}\u{2029}\"}")
            .unwrap()
            .unwrap();
        let encoded = marshal_tool_arguments(Some(&html));
        assert_eq!(
            encoded,
            r#"{"\u003ck\u003e":"\u2028\u2029","command":"echo \u003chi\u003e \u0026 1"}"#
        );
        // Still the same JSON once decoded.
        assert_eq!(parse_tool_input(&encoded).unwrap().unwrap(), html);

        // Numbers as the Go binary re-encodes them (observed on the wire for
        // this exact input).
        let numbers = parse_tool_input(
            r#"{"command": "true", "timeout": 5.0, "x": 1e-7, "y": 0.000001, "z": 1e20, "w": 9007199254740993, "v": 1e21, "u": -2.5, "t": 1.5e300, "s": 123456789.125, "r": -0.0}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            marshal_tool_arguments(Some(&numbers)),
            r#"{"command":"true","r":-0,"s":123456789.125,"t":1.5e+300,"timeout":5,"u":-2.5,"v":1e+21,"w":9007199254740992,"x":1e-7,"y":0.000001,"z":100000000000000000000}"#
        );
    }

    // Go: TestSystemText_FlattensBlocks (openai)
    #[test]
    fn system_text_flattens_blocks() {
        let block = |text: &str, cache| SystemBlock {
            text: text.into(),
            cache,
        };
        let req = Request {
            system: "ignored".into(),
            system_blocks: vec![
                block("stable", true),
                block("", false),
                block("dynamic", false),
            ],
            ..Default::default()
        };
        assert_eq!(system_text(&req), "stable\n\ndynamic");
        let req = Request {
            system: "plain".into(),
            ..Default::default()
        };
        assert_eq!(system_text(&req), "plain");
    }
}
