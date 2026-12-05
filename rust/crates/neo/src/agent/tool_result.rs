//! Backstop cap on tool output. Port of `internal/agent/tool_result.go`.

use neo_tools::MAX_OUTPUT_BYTES;

/// The backstop for tool output that reached the transcript without the tool
/// bounding it first. Tools cap themselves at the same size, so in practice
/// this only fires for a tool that does not.
pub const MAX_TOOL_RESULT_CONTENT_BYTES: usize = MAX_OUTPUT_BYTES;

pub(crate) fn cap_tool_result_content(out: String) -> String {
    if out.len() <= MAX_TOOL_RESULT_CONTENT_BYTES {
        return out;
    }
    let original_bytes = out.len();
    let original_lines = count_output_lines(&out);
    let mut shown_bytes = MAX_TOOL_RESULT_CONTENT_BYTES;
    // The marker states how many bytes are shown, and its own length depends
    // on that number, so iterate until the two agree.
    let prefix = loop {
        let marker = truncation_marker(original_bytes, original_lines, shown_bytes);
        let Some(keep) = MAX_TOOL_RESULT_CONTENT_BYTES
            .checked_sub(marker.len())
            .filter(|keep| *keep > 0)
        else {
            return trim_to_bytes(&marker, MAX_TOOL_RESULT_CONTENT_BYTES).to_string();
        };
        let next = trim_to_bytes(&out, keep);
        if next.len() == shown_bytes {
            break next;
        }
        shown_bytes = next.len();
    };
    format!(
        "{prefix}{}",
        truncation_marker(original_bytes, original_lines, prefix.len())
    )
}

fn truncation_marker(original_bytes: usize, original_lines: usize, shown_bytes: usize) -> String {
    format!("\n\n[tool output truncated: original {original_bytes} bytes across {original_lines} lines; showing first {shown_bytes} bytes. Re-run the tool with narrower output to inspect the rest.]")
}

pub(crate) fn count_output_lines(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let lines = s.bytes().filter(|b| *b == b'\n').count();
    if s.ends_with('\n') {
        lines
    } else {
        lines + 1
    }
}

/// The longest prefix of `s` that is at most `limit` bytes and ends on a
/// character boundary.
fn trim_to_bytes(s: &str, limit: usize) -> &str {
    if s.len() <= limit {
        return s;
    }
    let mut end = limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn assert_truncation_marker(content: &str, bytes: usize, lines: usize) {
        for want in [
            "[tool output truncated:".to_string(),
            format!("original {bytes} bytes"),
            format!("across {lines} lines"),
            "showing first ".to_string(),
            "Re-run the tool with narrower output".to_string(),
        ] {
            assert!(content.contains(&want), "marker part {want:?} missing");
        }
    }

    // Go: TestAgent_ToolResultTruncationMarkerShape
    #[test]
    fn truncation_marker_shape() {
        let large = "0123456789\n".repeat(MAX_TOOL_RESULT_CONTENT_BYTES / 11 + 100);
        let lines = count_output_lines(&large);
        let capped = cap_tool_result_content(large.clone());
        assert!(capped.len() <= MAX_TOOL_RESULT_CONTENT_BYTES);
        assert_truncation_marker(&capped, large.len(), lines);
        assert!(capped.contains("\n\n[tool output truncated:"));
        // The marker reports exactly the number of bytes kept before it.
        let kept = capped.find("\n\n[tool output truncated:").unwrap();
        assert!(capped.contains(&format!("showing first {kept} bytes.")));
        assert_eq!(capped.len(), MAX_TOOL_RESULT_CONTENT_BYTES);
    }

    #[test]
    fn small_output_is_untouched_and_cut_respects_utf8() {
        assert_eq!(cap_tool_result_content("small".into()), "small");
        let large = "é".repeat(MAX_TOOL_RESULT_CONTENT_BYTES);
        let capped = cap_tool_result_content(large);
        assert!(capped.len() <= MAX_TOOL_RESULT_CONTENT_BYTES);
        assert!(capped.contains("[tool output truncated:"));
    }

    #[test]
    fn line_counting_matches_go() {
        assert_eq!(count_output_lines(""), 0);
        assert_eq!(count_output_lines("a"), 1);
        assert_eq!(count_output_lines("a\n"), 1);
        assert_eq!(count_output_lines("a\nb"), 2);
    }
}
