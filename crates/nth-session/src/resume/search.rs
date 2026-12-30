//! Finding saved sessions by what they are called, where they ran and what
//! was said in them.

use std::cmp::Reverse;

use nth_protocol::Message;
use uuid::Uuid;

use crate::{
    SHELL_PROMPT, Session, Store, Summary,
    inbox::split_notices,
    store::{Error, scan, summary},
};

/// How much of a message a snippet shows before and after the word found.
const BEFORE: usize = 60;
const AFTER: usize = 120;

/// The sessions a search found, best first, and how many more there were.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Found {
    pub hits: Vec<Hit>,
    pub more: usize,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Hit {
    pub summary: Summary,
    /// Where the conversation has a word that the title and the place do
    /// not; `None` when those have them all.
    pub snippet: Option<String>,
    /// Whether the title alone has every word.
    titled: bool,
}

impl Store {
    /// The sessions but `except` in which every word of `query` occurs, in
    /// any case: in the title, the place, or what you and the model said.
    /// Those whose title has every word come first, each group newest
    /// first, at most `limit`. No words find every session. Files that
    /// don't parse are left out, as [`Store::list`] does.
    pub(crate) async fn search(
        &self,
        query: &str,
        except: Option<Uuid>,
        limit: usize,
    ) -> Result<Found, Error> {
        let dir = self.dir().to_path_buf();
        let words: Vec<String> = query.split_whitespace().map(lower).collect();
        tokio::task::spawn_blocking(move || {
            let mut hits = scan(&dir, |json| hit(json, &words, except))?;
            hits.sort_by_key(|hit| (!hit.titled, Reverse(hit.summary.updated_at)));
            let more = hits.len().saturating_sub(limit);
            hits.truncate(limit);
            Ok(Found { hits, more })
        })
        .await?
    }
}

fn hit(json: &[u8], words: &[String], except: Option<Uuid>) -> Option<Hit> {
    let summary = summary(json)?;
    if except == Some(summary.id) {
        return None;
    }
    let title = lower(&summary.title);
    let titled = words.iter().all(|word| title.contains(word));
    let origin = summary.origin.as_deref().unwrap_or(&summary.cwd);
    let place = lower(&format!("{}\n{}", summary.cwd.display(), origin.display()));
    let missing: Vec<&String> = words
        .iter()
        .filter(|word| !title.contains(*word) && !place.contains(*word))
        .collect();
    let snippet = match missing.is_empty() {
        true => None,
        false => Some(said(json, &missing)?),
    };
    Some(Hit {
        summary,
        snippet,
        titled,
    })
}

/// A snippet of the message with the most of `words`, when the
/// conversation has them all.
fn said(json: &[u8], words: &[&String]) -> Option<String> {
    let session: Session = serde_json::from_slice(json).ok()?;
    let mut unseen = words.to_vec();
    let mut best: Option<(usize, &str)> = None;
    for text in session.messages.iter().filter_map(spoken) {
        let folded = lower(text);
        let has = words.iter().filter(|word| folded.contains(**word)).count();
        if has > best.map_or(0, |(most, _)| most) {
            best = Some((has, text));
        }
        unseen.retain(|word| !folded.contains(*word));
    }
    let (_, text) = best.filter(|_| unseen.is_empty())?;
    Some(snippet(text, words))
}

/// What you or the model said in `message`, without what nth added to it
/// for the model.
fn spoken(message: &Message) -> Option<&str> {
    let text = match message {
        Message::Assistant(reply) => reply.text.as_str(),
        Message::User(text) => {
            let typed = text.strip_suffix(SHELL_PROMPT).unwrap_or(text);
            let (_, typed) = split_notices(typed);
            ["<system-reminder>\n", "<skill_content "]
                .iter()
                .filter_map(|added| typed.find(added))
                .min()
                .map_or(typed, |at| &typed[..at])
        }
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// `text` on one line around the first of `words` it has.
fn snippet(text: &str, words: &[&String]) -> String {
    let text = one_line(text);
    let at = words
        .iter()
        .filter_map(|word| find(&text, word))
        .min()
        .unwrap_or(0);
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(BEFORE - 1)
        .map_or(0, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .nth(AFTER)
        .map_or(text.len(), |(i, _)| at + i);
    let cut = |cut: bool| if cut { "…" } else { "" };
    format!(
        "{}{}{}",
        cut(start > 0),
        &text[start..end],
        cut(end < text.len())
    )
}

pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn lower(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Where `text` has `word`, which is lowercase. Lowercasing may change how
/// long a character is, so each lowercase byte keeps where it came from.
fn find(text: &str, word: &str) -> Option<usize> {
    let mut folded = String::with_capacity(text.len());
    let mut from = Vec::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        folded.extend(c.to_lowercase());
        from.resize(folded.len(), at);
    }
    folded.find(word).map(|at| from[at])
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use nth_protocol::{AssistantMessage, ToolCall};

    use super::*;

    /// A session first asked `prompt`, answered `answer`, last used at `at`.
    fn session(prompt: &str, answer: &str, at: u64) -> Session {
        let mut session = Session::new("glm", "/work/parser".into());
        session.messages.push(Message::User(prompt.into()));
        session.messages.push(Message::Assistant(AssistantMessage {
            text: answer.into(),
            ..Default::default()
        }));
        session.updated_at = SystemTime::UNIX_EPOCH + Duration::from_secs(at);
        session
    }

    async fn stored(sessions: &[Session]) -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        for session in sessions {
            store.save(session).await.expect("saves");
        }
        (store, dir)
    }

    async fn titles(store: &Store, query: &str) -> Vec<String> {
        let found = store.search(query, None, 10).await.expect("searches");
        found.hits.into_iter().map(|h| h.summary.title).collect()
    }

    #[tokio::test]
    async fn titles_come_before_what_was_said_each_newest_first() {
        let (store, _dir) = stored(&[
            session("Fix the Lexer", "done", 1),
            session("lexer again", "done", 2),
            session("something else", "the LEXER is slow", 9),
            session("unrelated", "nothing", 10),
        ])
        .await;

        let found = store.search("lexer", None, 10).await.expect("searches");

        let shown: Vec<_> = found
            .hits
            .iter()
            .map(|h| (h.summary.title.as_str(), h.snippet.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("lexer again", None),
                ("Fix the Lexer", None),
                ("something else", Some("the LEXER is slow")),
            ]
        );
        assert_eq!(found.more, 0);
    }

    #[tokio::test]
    async fn every_word_must_occur_somewhere() {
        let (store, _dir) = stored(&[
            session("tune the cache", "use an arena", 1),
            session("tune the heap", "nothing", 2),
        ])
        .await;

        // The title, the answer and the directory have one word each.
        assert_eq!(
            titles(&store, "ARENA cache parser").await,
            ["tune the cache"]
        );
        assert_eq!(titles(&store, "arena heap").await, [""; 0]);
        assert_eq!(
            titles(&store, "  ").await,
            ["tune the heap", "tune the cache"]
        );
    }

    #[tokio::test]
    async fn what_nth_and_the_tools_said_is_not_searched() {
        let mut saved = session("look around", "on it", 1);
        saved.messages.push(Message::System("zebra".into()));
        saved.messages.push(Message::Assistant(AssistantMessage {
            tool_calls: vec![ToolCall {
                id: "1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"zebra"}"#.into(),
            }],
            ..Default::default()
        }));
        saved.messages.push(Message::tool_result("1", "zebra"));
        saved.messages.push(Message::User(
            "<wakeup type=\"scheduled\">\nzebra\n</wakeup>\ncarry on\n\n<system-reminder>\nzebra\n</system-reminder>".into(),
        ));
        let (store, _dir) = stored(&[saved]).await;

        assert_eq!(titles(&store, "zebra").await, [""; 0]);
        assert_eq!(titles(&store, "carry").await, ["look around"]);
    }

    #[tokio::test]
    async fn the_excepted_session_and_broken_files_are_left_out() {
        let here = session("lexer here", "", 2);
        let (store, dir) = stored(&[here.clone(), session("lexer there", "", 1)]).await;
        std::fs::write(dir.path().join("broken.json"), "{ lexer").expect("writes");

        let found = store
            .search("lexer", Some(here.id), 10)
            .await
            .expect("searches");

        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].summary.title, "lexer there");
    }

    #[tokio::test]
    async fn past_the_limit_only_a_count_is_left() {
        let sessions: Vec<_> = (0..5).map(|n| session("lexer", "", n)).collect();
        let (store, _dir) = stored(&sessions).await;

        let found = store.search("lexer", None, 3).await.expect("searches");

        let ids: Vec<_> = found.hits.iter().map(|h| h.summary.id).collect();
        assert_eq!(ids, [sessions[4].id, sessions[3].id, sessions[2].id]);
        assert_eq!(found.more, 2);
    }

    #[tokio::test]
    async fn no_folder_finds_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("none"));
        let found = store.search("x", None, 3).await.expect("searches");
        assert_eq!(found, Found::default());
    }

    #[test]
    fn a_snippet_is_cut_between_characters() {
        // `İ` lowercases to three bytes from two.
        let text = format!("{}\nNaïve {}", "İ🦀".repeat(80), "é".repeat(300));
        let shown = snippet(&text, &[&"naïve".to_string()]);
        assert!(shown.starts_with('…') && shown.ends_with('…'), "{shown}");
        assert!(shown.contains(" Naïve é"), "{shown}");
        assert_eq!(shown.chars().count(), BEFORE + AFTER + 2);
        assert_eq!(snippet("short", &[&"short".to_string()]), "short");
    }
}
