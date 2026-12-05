//! Column alignment with the layout of Go's `text/tabwriter` as neo uses it:
//! `NewWriter(out, 0, 0, 2, ' ', 0)`.
//!
//! Cells are tab-terminated; the text after a line's last tab is not part of
//! any column and gets no padding. A column is as wide as its widest cell plus
//! two spaces, measured over each run of consecutive lines that have a cell in
//! that column.

const PADDING: usize = 2;

/// Format tab-separated `text` (complete lines, each ending in a newline).
pub(crate) fn format(text: &str) -> String {
    let lines: Vec<Vec<&str>> = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(|line| line.split('\t').collect())
        .collect();
    if text.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(text.len() * 2);
    let mut widths = Vec::new();
    format_block(&lines, &mut widths, &mut out);
    out
}

/// Go's `Writer.format`: find each block of lines that has a cell in the next
/// column, fix that column's width, and recurse into the block.
fn format_block(lines: &[Vec<&str>], widths: &mut Vec<usize>, out: &mut String) {
    let column = widths.len();
    let mut start = 0;
    let mut this = 0;
    while this < lines.len() {
        if column + 1 >= lines[this].len() {
            this += 1;
            continue;
        }
        // A cell exists in this column: the lines before it are complete.
        write_lines(&lines[start..this], widths, out);
        start = this;
        let mut width = 0;
        while this < lines.len() && column + 1 < lines[this].len() {
            width = width.max(cell_width(lines[this][column]) + PADDING);
            this += 1;
        }
        widths.push(width);
        format_block(&lines[start..this], widths, out);
        widths.pop();
        start = this;
    }
    write_lines(&lines[start..], widths, out);
}

fn write_lines(lines: &[Vec<&str>], widths: &[usize], out: &mut String) {
    for line in lines {
        for (j, cell) in line.iter().enumerate() {
            out.push_str(cell);
            if let Some(width) = widths.get(j) {
                // Only tab-terminated cells are padded; the trailing text of a
                // line never is.
                if j + 1 < line.len() {
                    let pad = width.saturating_sub(cell_width(cell));
                    out.extend(std::iter::repeat_n(' ', pad));
                }
            }
        }
        out.push('\n');
    }
}

/// Go measures cells in runes.
fn cell_width(cell: &str) -> usize {
    cell.chars().count()
}

#[cfg(test)]
mod tests {
    use super::format;

    #[test]
    fn pads_to_the_widest_cell_plus_two() {
        assert_eq!(
            format("alpha\t/a\nshared\t/b\nzeta\t/c\n"),
            "alpha   /a\nshared  /b\nzeta    /c\n"
        );
    }

    #[test]
    fn last_cell_has_no_trailing_padding() {
        assert_eq!(
            format("STATUS\tCHECK\tDETAIL\npass\tconfig\tloaded embedded\nwarn\tx\ty\n"),
            "STATUS  CHECK   DETAIL\npass    config  loaded embedded\nwarn    x       y\n"
        );
    }

    #[test]
    fn empty_cells_are_padded_and_width_counts_characters() {
        assert_eq!(
            format("é\tb\n\tc\nlong\td\n"),
            "é     b\n      c\nlong  d\n"
        );
        assert_eq!(format("a\t\tc\nbb\tx\td\n"), "a      c\nbb  x  d\n");
    }

    #[test]
    fn a_line_without_tabs_ends_the_column_block() {
        assert_eq!(
            format("a\tb\nxxxxxxxx\nlonger\tc\n"),
            "a  b\nxxxxxxxx\nlonger  c\n"
        );
        // Lines with fewer cells end only the deeper columns.
        assert_eq!(
            format("a\tb\tc\nlonger\tz\nq\tr\ts\n"),
            "a       b  c\nlonger  z\nq       r  s\n"
        );
    }

    #[test]
    fn empty_input() {
        assert_eq!(format(""), "");
        assert_eq!(format("plain\n"), "plain\n");
    }
}
