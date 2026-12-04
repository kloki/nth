//! The transcript a summary request carries, as exchanges, and how it is
//! shortened when the provider refuses it as too long, as opencode does:
//! oldest exchange first, one [`Level`] at a time, so detail goes from the
//! oldest history first and whole exchanges are left out only once every
//! exchange is down to what the user wrote.

use std::borrow::Cow;

use nth_protocol::Message;

use super::{SEPARATOR, entry, max_chars, summary_request, text_tokens};

/// How far one exchange of a summary transcript is shortened, in the order
/// the levels apply. opencode has a level between the first two that cuts
/// tool results; nth's transcript cuts them from the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// As the kept tail writes it, tool results cut.
    Whole,
    /// Tool results left out and tool call arguments clipped.
    ResultsOmitted,
    /// Only what the user wrote, clipped.
    UserOnly,
    /// Left out.
    Omitted,
}

const LEVELS: [Level; 4] = [
    Level::Whole,
    Level::ResultsOmitted,
    Level::UserOnly,
    Level::Omitted,
];

/// The chars a clipped text keeps, half from its start and half from its
/// end, as opencode's transcript does.
const CLIP_CHARS: usize = 2_000;

/// One exchange — a user message and everything after it up to the next —
/// rendered once at every level, so shortening is arithmetic over sizes.
#[derive(Debug)]
pub(crate) struct Exchange {
    renders: [String; LEVELS.len()],
}

impl Exchange {
    pub(crate) fn at(&self, level: Level) -> &str {
        &self.renders[level as usize]
    }
}

/// The transcript the summary request is given, as exchanges: the previous
/// checkpoint's kept text first, which is already shortened and stays whole
/// until it is left out, then one per user message with everything after it.
pub(crate) fn exchanges(previous_recent: &str, messages: &[Message]) -> Vec<Exchange> {
    let mut groups: Vec<Vec<&Message>> = Vec::new();
    for message in messages
        .iter()
        .filter(|message| entry(message, Level::Whole).is_some())
    {
        match groups.last_mut() {
            Some(group) if !matches!(message, Message::User(_)) => group.push(message),
            _ => groups.push(vec![message]),
        }
    }
    let recent = (!previous_recent.is_empty()).then(|| Exchange {
        renders: LEVELS.map(|level| match level {
            Level::Omitted => String::new(),
            _ => previous_recent.to_string(),
        }),
    });
    let rendered = groups.into_iter().map(|group| Exchange {
        renders: LEVELS.map(|level| {
            group
                .iter()
                .filter_map(|message| entry(message, level))
                .collect::<Vec<_>>()
                .join("\n")
        }),
    });
    recent.into_iter().chain(rendered).collect()
}

/// The summary request for `exchanges` with nothing shortened or left out.
pub(crate) fn whole(previous: Option<&str>, exchanges: &[Exchange]) -> String {
    let texts: Vec<&str> = exchanges
        .iter()
        .map(|exchange| exchange.at(Level::Whole))
        .collect();
    summary_request(previous, &texts, 0)
}

/// The summary request for `exchanges`, shortened to fit `target` tokens:
/// every exchange reaches a level before any reaches the next, oldest
/// first, and the newest, what the summary most needs, is shortened but
/// never left out. Nothing is shortened when it all fits. `None` when it
/// cannot fit even so.
pub(crate) fn shorten(
    previous: Option<&str>,
    exchanges: &[Exchange],
    target: u64,
) -> Option<String> {
    let prompt = whole(previous, exchanges);
    if text_tokens(&prompt) <= target {
        return Some(prompt);
    }
    let size = |text: &str| match text {
        "" => 0,
        text => text.len() + SEPARATOR.len(),
    };
    // Room for the longest omission note is set aside before choosing what
    // to keep, so the note can never push the request over.
    let head = summary_request::<&str>(previous, &[], exchanges.len()).len();
    let room = max_chars(target).saturating_sub(head);
    let mut levels = vec![Level::Whole; exchanges.len()];
    let mut total: usize = exchanges
        .iter()
        .map(|exchange| size(exchange.at(Level::Whole)))
        .sum();
    for &level in &LEVELS[1..] {
        for (index, exchange) in exchanges.iter().enumerate() {
            if total <= room {
                break;
            }
            if index + 1 == exchanges.len() && exchange.at(level).is_empty() {
                continue;
            }
            total = total - size(exchange.at(levels[index])) + size(exchange.at(level));
            levels[index] = level;
        }
    }
    if total > room {
        return None;
    }
    let texts: Vec<&str> = exchanges
        .iter()
        .zip(&levels)
        .map(|(exchange, &level)| exchange.at(level))
        .filter(|text| !text.is_empty())
        .collect();
    let prompt = summary_request(previous, &texts, exchanges.len() - texts.len());
    // The head alone can be over a small target, which the room saturating
    // at zero hides.
    (text_tokens(&prompt) <= target).then_some(prompt)
}

/// `text` cut to `CLIP_CHARS` chars from its start and end, at char
/// boundaries, saying how many went.
pub(crate) fn clip(text: &str) -> Cow<'_, str> {
    let chars = text.chars().count();
    if chars <= CLIP_CHARS {
        return Cow::Borrowed(text);
    }
    let half = CLIP_CHARS / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(chars - half).collect();
    Cow::Owned(format!(
        "{head}\n[… {} characters omitted …]\n{tail}",
        chars - CLIP_CHARS
    ))
}
