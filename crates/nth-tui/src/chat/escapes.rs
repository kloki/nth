//! Terminal escapes taken out of what a tool reports, before the chat draws
//! it.
//!
//! bash cleans its command's output itself, but an error can carry a
//! program's coloured stderr, and a read file can hold escapes of its own.
//! Drawn raw, an escape restyles or moves the terminal's cursor under the
//! TUI, or shows as `[31m` once ratatui drops the ESC.

/// `text` without escape sequences or control characters, keeping line
/// breaks and tabs.
pub(super) fn strip(text: &str) -> String {
    let mut printable = Printable(String::with_capacity(text.len()));
    vte::Parser::new().advance(&mut printable, text.as_bytes());
    printable.0
}

struct Printable(String);

impl vte::Perform for Printable {
    fn print(&mut self, c: char) {
        self.0.push(c);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\t') {
            self.0.push(char::from(byte));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_links_and_cursor_moves_go_and_the_text_stays() {
        assert_eq!(
            strip(
                "\x1b[1;31merror\x1b[0m:\x1b[2K \x1b]8;;https://a\x1b\\here\x1b]8;;\x07\r\n\tnext\x07"
            ),
            "error: here\n\tnext"
        );
    }

    #[test]
    fn plain_unicode_is_untouched() {
        assert_eq!(strip("é → €"), "é → €");
    }
}
