//! Supplies the text of a window to accessibility clients
use ::window::AccessibleText;
use mux::window::WindowId as MuxWindowId;
use mux::Mux;
use wezterm_term::{Line, StableRowIndex};

/// Returns the text shown by the active pane of the window, together
/// with the position of the cursor within it.
/// This may be called from any thread.
pub fn text_for_window(mux_window_id: MuxWindowId) -> Option<AccessibleText> {
    let mux = Mux::try_get()?;
    let tab = mux.get_active_tab_for_window(mux_window_id)?;
    let pane = tab.get_active_pane()?;

    let dims = pane.get_dimensions();
    let cursor = pane.get_cursor_position();
    let top = dims.physical_top;
    let (first_row, lines) = pane.get_lines(top..top + dims.viewport_rows as StableRowIndex);

    Some(text_from_lines(&lines, first_row, cursor.x, cursor.y))
}

/// Joins screen lines into text.  Trailing blanks are dropped from each
/// line, lines that wrapped are joined back together, and blank lines
/// below the content are dropped.  Text up to the cursor is always kept
/// so that the cursor position stays meaningful.
fn text_from_lines(
    lines: &[Line],
    first_row: StableRowIndex,
    cursor_x: usize,
    cursor_y: StableRowIndex,
) -> AccessibleText {
    let mut text = String::new();
    let mut cursor = None;

    for (idx, line) in lines.iter().enumerate() {
        let row = first_row + idx as StableRowIndex;
        let wrapped = line.last_cell_was_wrapped();

        let rest = if row == cursor_y {
            text.push_str(&line.columns_as_str(0..cursor_x));
            cursor.replace(text.len());
            line.columns_as_str(cursor_x..usize::MAX)
        } else {
            line.as_str().into_owned()
        };

        if wrapped {
            text.push_str(&rest);
        } else {
            text.push_str(rest.trim_end());
            text.push('\n');
        }
    }

    let content_len = text.trim_end().len();
    text.truncate(content_len.max(cursor.unwrap_or(0)));

    AccessibleText {
        cursor: cursor.unwrap_or(text.len()),
        text,
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use wezterm_term::CellAttributes;

    const SEQNO: usize = 1;

    fn line(text: &str) -> Line {
        Line::from_text(text, &CellAttributes::default(), SEQNO, None)
    }

    fn wrapped_line(text: &str) -> Line {
        let mut line = line(text);
        line.set_last_cell_was_wrapped(true, SEQNO);
        line
    }

    #[test]
    fn trims_trailing_blanks_and_blank_lines() {
        let lines = [
            line("$ ls   "),
            line("a.txt"),
            line("$ "),
            line(""),
            line("  "),
        ];
        let result = text_from_lines(&lines, 10, 2, 12);
        assert_eq!(result.text, "$ ls\na.txt\n$ ");
        assert_eq!(result.cursor, result.text.len());
    }

    #[test]
    fn cursor_in_the_middle_of_a_line() {
        let lines = [line("echo hello world")];
        let result = text_from_lines(&lines, 0, 5, 0);
        assert_eq!(result.text, "echo hello world");
        assert_eq!(&result.text[..result.cursor], "echo ");
    }

    #[test]
    fn cursor_offset_counts_bytes_not_columns() {
        // Each of these characters occupies two columns and three bytes
        let lines = [line("\u{65e5}\u{672c}\u{8a9e}")];
        let result = text_from_lines(&lines, 0, 4, 0);
        assert_eq!(&result.text[..result.cursor], "\u{65e5}\u{672c}");
    }

    #[test]
    fn wrapped_lines_are_joined() {
        let lines = [wrapped_line("abcde"), line("fgh"), line("next")];
        let result = text_from_lines(&lines, 0, 0, 2);
        assert_eq!(result.text, "abcdefgh\nnext");
        assert_eq!(&result.text[..result.cursor], "abcdefgh\n");
    }

    #[test]
    fn cursor_outside_the_lines_goes_to_the_end() {
        let lines = [line("abc")];
        let result = text_from_lines(&lines, 0, 0, 5);
        assert_eq!(result.text, "abc");
        assert_eq!(result.cursor, 3);
    }
}
