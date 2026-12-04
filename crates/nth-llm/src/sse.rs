//! What every protocol's stream shares: SSE arrives as lines, each protocol
//! reads its `data:` payloads into its own events, and a payload that does
//! not parse is quoted.

use crate::stream::Error;

/// How much of an unparseable line an error quotes. Enough to see what the
/// server sent, little enough that the error still fits in the TUI.
pub(crate) const EXCERPT_CHARS: usize = 200;

/// Splits raw response bytes into lines. Network chunks can end anywhere,
/// even inside a UTF-8 character, so bytes are buffered until a full line
/// arrives.
#[derive(Default)]
pub(crate) struct Lines {
    buf: Vec<u8>,
}

impl Lines {
    /// The lines `bytes` complete, without their line endings.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            lines.push(String::from_utf8_lossy(&line).trim_end().to_string());
        }
        lines
    }

    /// What is left once the bytes end. Some servers close the connection
    /// right after the last line, without its newline.
    pub(crate) fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.buf))
            .trim_end()
            .to_string()
    }
}

/// The payload of a `data:` line. Other fields and comments are none, and
/// so is an empty payload, which some servers send as a heartbeat.
pub(crate) fn data(line: &str) -> Option<&str> {
    let data = line.strip_prefix("data:")?.trim_start();
    (!data.is_empty()).then_some(data)
}

/// How a protocol reads one line into the events it carries.
pub(crate) type Parse<E> = fn(&str) -> Result<Vec<E>, Error>;

/// Turns raw response bytes into a protocol's events `E`: `Lines` splits
/// them, and `parse` reads one line into whatever events it carries.
pub(crate) struct Parser<E> {
    lines: Lines,
    parse: Parse<E>,
}

impl<E> Parser<E> {
    pub(crate) fn new(parse: Parse<E>) -> Self {
        Self {
            lines: Lines::default(),
            parse,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<E>, Error> {
        let mut events = Vec::new();
        for line in self.lines.push(bytes) {
            events.extend((self.parse)(&line)?);
        }
        Ok(events)
    }

    /// Parses what is left once the bytes end.
    pub(crate) fn finish(&mut self) -> Result<Vec<E>, Error> {
        (self.parse)(&self.lines.finish())
    }
}

/// For a field gateways may send as `null` where they mean absent: with
/// `#[serde(default, deserialize_with = "null_as_default")]` both read as
/// its default, so a `"delta": null` skips like an empty delta rather
/// than failing the stream.
pub(crate) fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

/// What a payload without a `type` holds. Gateways send such frames as
/// keep-alives, so they are skipped, unless one carries an `error`.
pub(crate) enum Untyped {
    Skip,
    Error(serde_json::Value),
}

/// `data` as an untyped frame; `None` when it has a `type`, or is not an
/// object at all, which the protocol's own parse reports.
pub(crate) fn untyped(data: &str) -> Option<Untyped> {
    #[derive(serde::Deserialize)]
    struct Frame {
        #[serde(rename = "type")]
        kind: Option<serde::de::IgnoredAny>,
        error: Option<serde_json::Value>,
    }
    let frame: Frame = serde_json::from_str(data).ok()?;
    if frame.kind.is_some() {
        return None;
    }
    Some(match frame.error {
        Some(error) => Untyped::Error(error),
        None => Untyped::Skip,
    })
}

/// An untyped frame's error as its message: the text itself when it is a
/// string, else its JSON.
pub(crate) fn error_text(error: &serde_json::Value) -> String {
    match error {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn excerpt(data: &str) -> String {
    match data.char_indices().nth(EXCERPT_CHARS) {
        Some((end, _)) => format!("{}…", &data[..end]),
        None => data.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_survive_any_split_even_inside_a_character() {
        let input = "data: wörld\r\n\ndata: x".as_bytes();
        for at in 0..input.len() {
            let mut lines = Lines::default();
            let mut got = lines.push(&input[..at]);
            got.extend(lines.push(&input[at..]));
            got.push(lines.finish());
            assert_eq!(got, ["data: wörld", "", "data: x"], "split at {at}");
        }
    }

    #[test]
    fn the_parser_hands_each_line_to_the_protocol() {
        let mut parser = Parser::new(|line| Ok(data(line).map(str::len).into_iter().collect()));
        assert_eq!(
            parser.push(b"data: ab\n: comment\ndata: c").expect("valid"),
            [2]
        );
        assert_eq!(parser.finish().expect("valid"), [1]);
        assert!(parser.finish().expect("valid").is_empty(), "nothing left");
    }

    #[test]
    fn only_non_empty_data_is_a_payload() {
        assert_eq!(data("data: {}"), Some("{}"));
        assert_eq!(data("data:{}"), Some("{}"));
        assert_eq!(data("data:"), None);
        assert_eq!(data("data: "), None);
        assert_eq!(data("event: ping"), None);
        assert_eq!(data(": keep-alive"), None);
    }
}
