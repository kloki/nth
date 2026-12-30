//! Finding saved sessions by what they are called, where they ran and what
//! was said in them.

use std::{borrow::Cow, cmp::Reverse, path::Path};

use nth_directories::expand_home;
use nth_protocol::Message;
use uuid::Uuid;

use crate::{
    SHELL_PROMPT, Session, Store, Summary,
    inbox::Opening,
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

/// A word of a query, in lowercase.
struct Word {
    text: String,
    /// As a place is written: a leading `~` is the home directory.
    place: String,
}

impl Word {
    fn new(word: &str, home: Option<&Path>) -> Self {
        // Completed directories end in one, and no place does.
        let word = match word.trim_end_matches('/') {
            "" => word,
            word => word,
        };
        let place = expand_home(word, home).map(|path| path.display().to_string());
        Self {
            text: lower(word),
            place: lower(place.as_deref().unwrap_or(word)),
        }
    }
}

impl Store {
    /// The sessions but `except` in which every word of `query` occurs, in
    /// any case: in the title, the place, or what you and the model said.
    /// Those whose title has every word come first, each group newest
    /// first, at most `limit`. A word that starts with `~` is a place in
    /// `home`. No words find every session. Files that
    /// don't parse are left out, as [`Store::list`] does.
    pub(crate) async fn search(
        &self,
        query: &str,
        home: Option<&Path>,
        except: Option<Uuid>,
        limit: usize,
    ) -> Result<Found, Error> {
        let dir = self.dir().to_path_buf();
        let words: Vec<Word> = query
            .split_whitespace()
            .map(|word| Word::new(word, home))
            .collect();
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

fn hit(json: &[u8], words: &[Word], except: Option<Uuid>) -> Option<Hit> {
    let summary = summary(json)?;
    if except == Some(summary.id) {
        return None;
    }
    let title = lower(&summary.title);
    let titled = words.iter().all(|word| title.contains(&word.text));
    let origin = summary.origin.as_deref().unwrap_or(&summary.cwd);
    let place = lower(&format!("{}\n{}", summary.cwd.display(), origin.display()));
    let missing: Vec<&str> = words
        .iter()
        .filter(|word| !title.contains(&word.text) && !place.contains(&word.place))
        .map(|word| word.text.as_str())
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
fn said(json: &[u8], words: &[&str]) -> Option<String> {
    let session: Session = serde_json::from_slice(json).ok()?;
    let mut unseen = words.to_vec();
    let mut best: Option<(usize, Cow<str>)> = None;
    for text in session.messages.iter().filter_map(spoken) {
        let folded = lower(&text);
        let has = words.iter().filter(|word| folded.contains(**word)).count();
        unseen.retain(|word| !folded.contains(*word));
        if has > best.as_ref().map_or(0, |(most, _)| *most) {
            best = Some((has, text));
        }
    }
    let (_, text) = best.filter(|_| unseen.is_empty())?;
    Some(snippet(&text, words))
}

/// What you or the model said in `message`, without what nth added to it
/// for the model.
fn spoken(message: &Message) -> Option<Cow<'_, str>> {
    match message {
        Message::Assistant(reply) => Some(Cow::Borrowed(&reply.text)),
        Message::User(text) => Some(Cow::Owned(typed(text))),
        _ => None,
    }
}

/// The elements nth puts in a user message beside its notices.
const ADDED: [(&str, &str); 2] = [
    ("<system-reminder>", "</system-reminder>"),
    ("<skill_content ", "</skill_content>"),
];
/// What nth puts at least between the parts of a message, and between two
/// prompts it joined after a failed turn.
const BREAK: &str = "\n\n";

/// What you typed of a user message. A prompt after a failed turn joins the
/// one before, so what nth added may be anywhere in it, with your text
/// around it, but it always starts a part: the message, what follows a
/// [`BREAK`], or what follows another addition, since only a newline parts
/// a notice from what it leads. The same tag inside your text is yours, as
/// is one that never closes.
fn typed(text: &str) -> String {
    let mut typed = String::new();
    let mut closes = Closes {
        text,
        missing: Vec::new(),
    };
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        // More than a break when a part ends in a newline, as a skill does.
        let part = rest.trim_start_matches('\n');
        if part.len() < rest.len() {
            typed.push_str(&rest[..rest.len() - part.len()]);
            at = text.len() - part.len();
        } else if let Some(end) = added(text, at, &mut closes) {
            at = end;
        } else {
            let end = part.find(BREAK).unwrap_or(part.len());
            typed.push_str(&part[..end]);
            at += end;
        }
    }
    typed
}

/// Where what nth added at `at` in `text` ends, when something is there.
fn added(text: &str, at: usize, closes: &mut Closes) -> Option<usize> {
    let part = &text[at..];
    let end_of = |after: &str| text.len() - after.len();
    if let Some(after) = part.strip_prefix(SHELL_PROMPT)
        && (after.is_empty() || after.starts_with(BREAK))
    {
        return Some(end_of(after));
    }
    for (open, close) in ADDED {
        if let Some(inside) = part.strip_prefix(open) {
            return closes.end(close, end_of(inside));
        }
    }
    let tag = Opening::of_notice(part)?;
    match tag.close {
        Some(close) => closes.end(close, end_of(tag.after)),
        None => Some(end_of(tag.after)),
    }
}

/// Finds closing tags in a message, asked from front to back. One that is
/// found is passed at once; one that is missing is missing further on too,
/// so it is remembered rather than searched for at every tag that opens.
struct Closes<'a> {
    text: &'a str,
    missing: Vec<&'static str>,
}

impl Closes<'_> {
    /// Where the first `close` at or after `from` ends.
    fn end(&mut self, close: &'static str, from: usize) -> Option<usize> {
        if self.missing.contains(&close) {
            return None;
        }
        let found = self.text[from..].find(close);
        if found.is_none() {
            self.missing.push(close);
        }
        Some(from + found? + close.len())
    }
}

/// `text` on one line around the first of `words` it has.
fn snippet(text: &str, words: &[&str]) -> String {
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

    use nth_protocol::{AssistantMessage, Mode, ToolCall};

    use super::*;
    use crate::agent_loop::output_limit;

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
        let found = store.search(query, None, None, 10).await.expect("searches");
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

        let found = store
            .search("lexer", None, None, 10)
            .await
            .expect("searches");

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
    async fn the_snippet_is_from_the_message_with_the_most_of_the_words() {
        let mut saved = session("look around", "an arena, maybe", 1);
        for said in ["the arena beats a slab", "a slab then"] {
            saved.messages.push(Message::User(said.into()));
        }
        let (store, _dir) = stored(&[saved]).await;
        let found = store.search("arena slab", None, None, 1).await;
        let found = found.expect("searches");
        let snippet = found.hits[0].snippet.as_deref();
        assert_eq!(snippet, Some("the arena beats a slab"));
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
    async fn what_the_tools_and_the_system_prompt_said_is_not_searched() {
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
            "carry on\n\n<system-reminder>\nzebra\n</system-reminder>\n\nand then".into(),
        ));
        let (store, _dir) = stored(&[saved]).await;

        assert_eq!(titles(&store, "zebra").await, [""; 0]);
        let found = store.search("then", None, None, 1).await.expect("searches");
        let snippet = found.hits[0].snippet.as_deref();
        assert_eq!(snippet, Some("carry on and then"), "from what you typed");
    }

    #[test]
    fn only_what_you_typed_is_left_of_a_message() {
        let words = |text: &str| one_line(&typed(text));
        let wakeup = "<wakeup type=\"scheduled\">\nwoke\n\nup\n</wakeup>";
        let skill = "<skill_content name=\"fix\">\n# Skill\n\nbody\n</skill_content>\n";
        let reminder = "<system-reminder>In plan mode</system-reminder>";
        for (text, left) in [
            (format!("{wakeup}\ngo"), "go"),
            (format!("{wakeup}\n{wakeup}\ngo"), "go"),
            (format!("go\n\n{reminder}"), "go"),
            (format!("/fix it\n\n{skill}"), "/fix it"),
            (SHELL_PROMPT.to_string(), ""),
            (format!("go\n\n{SHELL_PROMPT}"), "go"),
            // Joined after a failed turn.
            (
                format!("one\n\n{reminder}\n\n{wakeup}\n\ntwo\n\n{skill}\n\n{reminder}\n\nthree"),
                "one two three",
            ),
            (format!("{SHELL_PROMPT}\n\ngo"), "go"),
            (
                format!("{SHELL_PROMPT}, he said"),
                "The following tool was executed by the user, he said",
            ),
            // One newline between notices and what they lead.
            (format!("{wakeup}\n{reminder}"), ""),
            (format!("{wakeup}\n{SHELL_PROMPT}"), ""),
            (format!("{wakeup}\n{}", output_limit::note(true)), ""),
            (format!("{wakeup}\n/fix it\n\n{skill}"), "/fix it"),
            // More than a break after a part that ends in newlines.
            (
                format!("/fix it\n\n{skill}\n\n{wakeup}\n\ngo"),
                "/fix it go",
            ),
            (format!("/fix it\n\n{skill}\n\n{SHELL_PROMPT}"), "/fix it"),
            (format!("go\n\n\n{reminder}\n\n{reminder}"), "go"),
            // Named inside your text, with a real one later.
            (
                format!("why is `<system-reminder>` sent?\n\nand when\n\n{reminder}\n\ngo"),
                "why is `<system-reminder>` sent? and when go",
            ),
            (
                format!("why <skill_content x>?\n\n/fix it\n\n{skill}"),
                "why <skill_content x>? /fix it",
            ),
            (format!("a {wakeup}"), &format!("a {}", one_line(wakeup))),
            // Yours: never closed, or only named.
            ("<task id=\"1\">\n\nfix".into(), "<task id=\"1\"> fix"),
            (
                "<task one>\n\nfix\n</task>".into(),
                "<task one> fix </task>",
            ),
            ("why <system-reminder> é".into(), "why <system-reminder> é"),
            ("<skill_content ".into(), "<skill_content"),
            (
                format!("a <skill_content b\n\n{reminder}"),
                "a <skill_content b",
            ),
        ] {
            assert_eq!(words(&text), left, "{text:?}");
        }
    }

    #[test]
    fn every_kind_of_notice_is_taken_out_wherever_it_was_joined() {
        for notice in [
            "<monitor id=\"1\">\nzebra\n\nzebra\n</monitor>\n<monitor id=\"1\" ended=\"exit 0\"/>",
            "<task id=\"1\">\n<task_result>\nzebra\n</task_result>\n</task>",
            "<task id=\"1\" state=\"stalled\"/>",
            "<work_item cycle=\"zebra\" item=\"x\" task=\"7\">\n- [ ] zebra\n</work_item>",
            "<instructions path=\"/zebra\" change=\"edited\">\nzebra\n</instructions>",
            "<curio delivery=\"d\" session=\"s\" curio=\"c\" send-time-revision=\"1\">\nzebra\n</curio>",
            "<wakeup type=\"scheduled\">\nzebra\n</wakeup>",
        ] {
            for text in [
                format!("{notice}\none\n\ntwo"),
                format!("one\n\n{notice}\n\ntwo"),
                format!("one\n\n\n{notice}\n{notice}\n\n\ntwo"),
                format!("one\n\ntwo\n\n{notice}"),
            ] {
                assert_eq!(one_line(&typed(&text)), "one two", "{text:?}");
            }
        }
    }

    /// What the session itself makes of prompts whose turns failed.
    #[tokio::test]
    async fn prompts_a_session_joined_leave_only_what_you_typed() {
        use crate::{
            CancellationToken, FrontEnd, Prompt,
            agent_loop::tests::{Failure, Reply, Scripted},
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let mut session = Session::new("glm", dir.path().into());
        let skill = "/fix it\n\n<skill_content name=\"fix\">\nbody\n</skill_content>\n";
        let monitor = "<monitor id=\"1\">\nred\n</monitor>";
        for (mode, text, notices) in [
            (Mode::Plan, "why `<system-reminder>`?", Some(monitor)),
            (Mode::Act, skill, None),
            (Mode::Plan, "go", Some(monitor)),
            (Mode::Act, "", Some(monitor)),
            (Mode::Act, "now", None),
        ] {
            session.mode = mode;
            let prompt = Prompt {
                text: text.into(),
                notices: notices.map(Into::into),
            };
            let (tx, _rx) = tokio::sync::mpsc::channel(64);
            let failed = session
                .prompt(
                    prompt,
                    &Scripted::always(Reply::Refused(Failure::Down)),
                    &[],
                    &FrontEnd::default(),
                    &tx,
                    &CancellationToken::new(),
                )
                .await;
            failed.expect_err("refused");
        }

        let [Message::System(_), Message::User(joined)] = &session.messages[..] else {
            panic!("not joined: {:?}", session.messages);
        };
        assert!(joined.contains("Plan mode is active"), "{joined}");
        assert_eq!(
            one_line(&typed(joined)),
            "why `<system-reminder>`? /fix it go now",
            "{joined}"
        );
    }

    /// Searching the rest of the message at every part or tag takes half a
    /// minute or more here, even optimized; once through takes well under a
    /// second in a debug build.
    #[test]
    fn a_long_message_is_gone_through_once() {
        let far = |open: &str, close: &str| open.repeat(2_000_000 / open.len()) + close;
        for text in [
            far("a word.\n\n", ""),
            far("<system-reminder>", ""),
            far("<system-reminder>\n\n", ""),
            far("<skill_content \n\n", ""),
            far("<monitor id=\"1\">\n\n", ""),
            far("<monitor \n\n", ""),
            // Closed at the very end, but no notice.
            far("<monitor x>\n\n", "</monitor>"),
        ] {
            let began = std::time::Instant::now();
            assert!(typed(&text) == text, "all of it is yours");
            let took = began.elapsed();
            assert!(
                took < Duration::from_secs(10),
                "{took:?}: {:?}",
                &text[..20]
            );
        }
    }

    #[tokio::test]
    async fn a_place_is_where_it_ran_or_started_with_home_as_a_tilde() {
        let mut moved = session("moved", "", 2);
        moved.cwd = "/home/me/repos/nth/.nth/worktrees/x".into();
        moved.origin = Some("/home/me/Work/Started".into());
        let mut other = session("other", "see ~/notes", 1);
        other.cwd = "/srv/repos".into();
        let (store, _dir) = stored(&[moved, other]).await;
        let home = Some(Path::new("/home/me"));
        for (query, expected) in [
            ("started", vec!["moved"]),
            ("~/repos/", vec!["moved"]),
            ("~", vec!["moved", "other"]),
            ("repos/", vec!["moved", "other"]),
            ("~/notes", vec!["other"]),
            ("/", vec!["moved", "other"]),
        ] {
            let found = store.search(query, home, None, 9).await.expect("searches");
            let titles: Vec<_> = found.hits.iter().map(|h| &h.summary.title).collect();
            assert_eq!(titles, expected, "{query:?}");
        }
    }

    #[tokio::test]
    async fn the_excepted_session_and_broken_files_are_left_out() {
        let here = session("lexer here", "", 2);
        let (store, dir) = stored(&[here.clone(), session("lexer there", "", 1)]).await;
        std::fs::write(dir.path().join("broken.json"), "{ lexer").expect("writes");

        let found = store
            .search("lexer", None, Some(here.id), 10)
            .await
            .expect("searches");

        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].summary.title, "lexer there");
    }

    #[tokio::test]
    async fn past_the_limit_only_a_count_is_left() {
        let sessions: Vec<_> = (0..5).map(|n| session("lexer", "", n)).collect();
        let (store, _dir) = stored(&sessions).await;

        let found = store
            .search("lexer", None, None, 3)
            .await
            .expect("searches");

        let ids: Vec<_> = found.hits.iter().map(|h| h.summary.id).collect();
        assert_eq!(ids, [sessions[4].id, sessions[3].id, sessions[2].id]);
        assert_eq!(found.more, 2);
    }

    #[tokio::test]
    async fn no_folder_finds_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("none"));
        let found = store.search("x", None, None, 3).await.expect("searches");
        assert_eq!(found, Found::default());
    }

    #[test]
    fn a_snippet_is_cut_between_characters() {
        // `İ` lowercases to three bytes from two.
        let text = format!("{}\nNaïve {}", "İ🦀".repeat(80), "é".repeat(300));
        let shown = snippet(&text, &["naïve"]);
        assert!(shown.starts_with('…') && shown.ends_with('…'), "{shown}");
        assert!(shown.contains(" Naïve é"), "{shown}");
        assert_eq!(shown.chars().count(), BEFORE + AFTER + 2);
        assert_eq!(snippet("short", &["short"]), "short");
    }
}
