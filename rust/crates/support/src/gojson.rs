//! JSON output byte-compatible with Go's `json.MarshalIndent(v, "", "  ")`.
//!
//! Go marshals compactly, escaping `<`, `>`, `&`, U+2028 and U+2029 inside
//! strings, and then re-indents the whole document, including embedded raw
//! JSON. Doing the same here keeps session and auth files identical no matter
//! which implementation wrote them.

use serde::Serialize;

/// Serialise `value` like `json.MarshalIndent(value, "", "  ")` (no trailing
/// newline).
pub fn to_vec_indent<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    Ok(indent(&serde_json::to_vec(value)?))
}

/// Re-indent a valid JSON document with two spaces and apply Go's string
/// escaping. Whitespace outside strings is discarded first, so already
/// indented input (a raw block read back from a session file) is normalised.
pub fn indent(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len() + json.len() / 4);
    let mut depth = 0usize;
    let mut i = 0;
    while i < json.len() {
        let b = json[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => {}
            b'"' => i = copy_string(json, i, &mut out),
            b'{' | b'[' => {
                out.push(b);
                let next = skip_whitespace(json, i + 1);
                if json.get(next).is_some_and(|c| *c == b + 2) {
                    // Empty object or array: `{}` / `[]` stay on one line.
                    out.push(b + 2);
                    i = next;
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(b);
            }
            b',' => {
                out.push(b);
                newline(&mut out, depth);
            }
            b':' => out.extend_from_slice(b": "),
            other => out.push(other),
        }
        i += 1;
    }
    out
}

fn skip_whitespace(json: &[u8], mut i: usize) -> usize {
    while matches!(json.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

fn newline(out: &mut Vec<u8>, depth: usize) {
    out.push(b'\n');
    for _ in 0..depth {
        out.extend_from_slice(b"  ");
    }
}

/// Copy the string starting at `json[start] == '"'`, escaping what Go escapes.
/// Returns the index of the closing quote.
fn copy_string(json: &[u8], start: usize, out: &mut Vec<u8>) -> usize {
    out.push(b'"');
    let mut i = start + 1;
    while i < json.len() {
        let b = json[i];
        match b {
            b'"' => {
                out.push(b'"');
                return i;
            }
            b'\\' => {
                out.push(b);
                if let Some(next) = json.get(i + 1) {
                    out.push(*next);
                    i += 1;
                }
            }
            b'<' => out.extend_from_slice(b"\\u003c"),
            b'>' => out.extend_from_slice(b"\\u003e"),
            b'&' => out.extend_from_slice(b"\\u0026"),
            0xE2 if json.get(i + 1) == Some(&0x80)
                && matches!(json.get(i + 2), Some(0xA8 | 0xA9)) =>
            {
                out.extend_from_slice(if json[i + 2] == 0xA8 {
                    b"\\u2028"
                } else {
                    b"\\u2029"
                });
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pretty(v: serde_json::Value) -> String {
        String::from_utf8(to_vec_indent(&v).unwrap()).unwrap()
    }

    #[test]
    fn indents_like_go() {
        assert_eq!(
            pretty(json!({"b": [1, {"c": null}], "a": "x", "e": {}, "f": []})),
            "{\n  \"a\": \"x\",\n  \"b\": [\n    1,\n    {\n      \"c\": null\n    }\n  ],\n  \"e\": {},\n  \"f\": []\n}"
        );
        assert_eq!(pretty(json!([])), "[]");
        assert_eq!(pretty(json!("x")), "\"x\"");
    }

    #[test]
    fn escapes_like_go() {
        // Expectation assembled around an explicit backslash to stay ASCII.
        let bs = '\\';
        let expected = format!(
            "\"a{bs}u003cb{bs}u003e{bs}u0026c{bs}u2028{bs}u2029 {bs}\"q{bs}\" {bs}{bs} {bs}n {{,}}:[]\""
        );
        assert_eq!(
            pretty(json!("a<b>&c\u{2028}\u{2029} \"q\" \\ \n {,}:[]")),
            expected
        );
    }

    #[test]
    fn normalises_already_indented_input() {
        let input = b"{ \"a\" : [ 1 ,\n 2 ],\n\t\"b\": { } }";
        assert_eq!(
            String::from_utf8(indent(input)).unwrap(),
            "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": {}\n}"
        );
    }
}
