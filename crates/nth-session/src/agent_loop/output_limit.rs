//! What the model is told after a reply cut at its output token limit,
//! so it goes on rather than leaving the task half done. opencode's
//! wording (`a3f7f42`), as a reminder like nth's other harness notes.

use std::sync::LazyLock;

const NOTE: &str = include_str!("../prompts/loop/output_limit.md");

/// Added when the cut reply's tool calls were dropped: the history holds
/// no trace of them, so this is the only way the model learns they never
/// ran.
const CALLS_DROPPED: &str = include_str!("../prompts/loop/output_limit_calls.md");

/// How many cut replies in a row the loop continues after; the next one
/// ends the turn, since a model that keeps running long will not stop.
pub(super) const MAX_CONTINUATIONS: usize = 2;

/// The note without and with the dropped calls' sentence, built once:
/// the transcript looks for them in every user message it draws.
static NOTES: LazyLock<[String; 2]> = LazyLock::new(|| {
    let with = |calls: &str| NOTE.trim_end().replace("{calls}", calls);
    [with(""), with(&format!(" {}", CALLS_DROPPED.trim_end()))]
});

/// The user message that asks the model to go on after a cut reply,
/// naming its tool calls when they were dropped.
pub fn note(calls_dropped: bool) -> &'static str {
    &NOTES[usize::from(calls_dropped)]
}

/// What follows the note at the start of `text`, when it starts with one:
/// how the transcript tells the harness's message from one you typed.
pub(crate) fn strip(text: &str) -> Option<&str> {
    NOTES
        .iter()
        .find_map(|note| text.strip_prefix(note.as_str()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::{
        FutureExt, StreamExt,
        future::BoxFuture,
        stream::{self, BoxStream},
    };
    use nth_protocol::{
        AssistantMessage, BoxError, Event, Listing, Message, Provider, Request, StreamEvent, Tool,
        ToolContext,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        agent_loop::{Route, Turn, tests::*},
        inbox::{NoticeSummary, split_notices},
    };

    /// A reply cut at the limit as a wire streams it: its text, the note
    /// the wire adds, then the cut.
    fn cut_reply(text: &str, calls_dropped: bool) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(format!("{text}\n\n[cut]")),
            StreamEvent::Cut { calls_dropped },
        ]
    }

    fn answer(text: &str) -> Vec<StreamEvent> {
        vec![StreamEvent::TextDelta(text.into())]
    }

    fn assistant(text: &str) -> Message {
        Message::Assistant(AssistantMessage {
            text: text.into(),
            ..AssistantMessage::default()
        })
    }

    fn continued() -> Message {
        Message::User(note(false).into())
    }

    #[tokio::test]
    async fn a_cut_reply_is_continued() {
        let provider = Scripted::new(vec![cut_reply("first half", false), answer("second half")]);
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, events) = turn(&provider, &[], &ctx, &mut messages).await;

        result.expect("the turn ends answered");
        assert_eq!(provider.requests(), 2);
        let sent = provider.sent.lock().expect("not poisoned")[1].clone();
        assert_eq!(sent.last(), Some(&continued()), "the note asks it to go on");
        assert_eq!(
            messages,
            [
                Message::User("go".into()),
                assistant("first half\n\n[cut]"),
                continued(),
                assistant("second half"),
            ]
        );
        let notices: Vec<&Event> = events
            .iter()
            .filter(|e| matches!(e, Event::Notice(_)))
            .collect();
        assert_eq!(
            notices,
            [&Event::Notice(note(false).into())],
            "the front-end shows that nth went on by itself"
        );
    }

    #[tokio::test]
    async fn the_third_cut_in_a_row_ends_the_turn() {
        // A fourth request would find the script empty and panic.
        let provider = Scripted::new(vec![
            cut_reply("one", false),
            cut_reply("two", false),
            cut_reply("three", false),
        ]);
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, _) = turn(&provider, &[], &ctx, &mut messages).await;

        result.expect("the turn ends answered, as a cut reply did before");
        assert_eq!(provider.requests(), 3);
        assert_eq!(messages.last(), Some(&assistant("three\n\n[cut]")));
    }

    #[tokio::test]
    async fn a_reply_that_is_not_cut_resets_the_count() {
        let provider = Scripted::new(vec![
            cut_reply("one", false),
            cut_reply("two", false),
            vec![StreamEvent::ToolCall(call("1", "echo", r#"{"say":"hi"}"#))],
            cut_reply("three", false),
            cut_reply("four", false),
            answer("done"),
        ]);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Echo)];
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, _) = turn(&provider, &tools, &ctx, &mut messages).await;

        result.expect("the turn ends answered");
        assert_eq!(provider.requests(), 6, "two more after the tool call");
        assert_eq!(messages.last(), Some(&assistant("done")));
    }

    #[tokio::test]
    async fn dropped_calls_are_named_in_the_note() {
        let provider = Scripted::new(vec![cut_reply("writing", true), answer("rewritten")]);
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, _) = turn(&provider, &[], &ctx, &mut messages).await;

        result.expect("the turn ends answered");
        let Message::User(said) = &messages[2] else {
            panic!("no note: {messages:?}");
        };
        assert!(
            said.contains("reissue the calls with complete arguments"),
            "{said}"
        );
        assert!(said.starts_with("<system-reminder>\nYour last response hit"));
        assert!(said.ends_with("\n</system-reminder>"), "{said}");
        let plain = note(false);
        assert!(!plain.contains("reissue"), "{plain}");
    }

    #[tokio::test]
    async fn a_cut_on_the_last_step_ends_the_turn() {
        let provider = Scripted::new(vec![cut_reply("summary", false)]);
        let ctx = ToolContext::new(".".into());
        let (tx, _rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: Route {
                max_steps: 1,
                ..ROUTE
            },
            tools: &[],
            ctx: &ctx,
            inbox: &crate::Inbox::default(),
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("no step is left to go on in, so the turn ends answered");

        assert_eq!(provider.requests(), 1);
    }

    /// Whether two user messages follow each other anywhere in `messages`.
    fn two_prompts_in_a_row(messages: &[Message]) -> bool {
        messages
            .windows(2)
            .any(|pair| matches!(pair, [Message::User(_), Message::User(_)]))
    }

    #[tokio::test]
    async fn a_prompt_sent_while_a_cut_reply_streamed_takes_the_notes_place() {
        let provider = Scripted::new(vec![cut_reply("half", false), answer("on it")]);
        let ctx = ToolContext::new(".".into());
        let inbox = crate::Inbox::new();
        inbox.post_prompt("do the other thing".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, events) = turn_with(&provider, &[], &ctx, &inbox, &mut messages).await;

        result.expect("the turn ends answered");
        assert_eq!(
            provider.requests(),
            2,
            "the prompt waits for no continuation"
        );
        assert_eq!(
            messages,
            [
                Message::User("go".into()),
                assistant("half\n\n[cut]"),
                Message::User("do the other thing".into()),
                assistant("on it"),
            ],
            "what you typed supersedes going on with the old work"
        );
        assert!(!two_prompts_in_a_row(&messages));
        assert!(
            events.contains(&Event::Notice("do the other thing".into())),
            "shown as a prompt sent mid-turn is: {events:?}"
        );
        assert_eq!(inbox.take_prompts(), None);
    }

    #[tokio::test]
    async fn notices_that_waited_go_with_the_note() {
        let provider = Scripted::new(vec![cut_reply("half", false), answer("rest")]);
        let ctx = ToolContext::new(".".into());
        let inbox = crate::Inbox::new();
        inbox.monitor_line(1, "ci", std::path::Path::new("/l/1.log"), "failed".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, events) = turn_with(&provider, &[], &ctx, &inbox, &mut messages).await;

        result.expect("the turn ends answered");
        assert_eq!(provider.requests(), 2);
        assert!(!two_prompts_in_a_row(&messages), "{messages:?}");
        let Message::User(said) = &messages[2] else {
            panic!("no hand-over: {messages:?}");
        };
        let (notices, rest) = split_notices(said);
        assert!(
            matches!(
                &notices[..],
                [NoticeSummary::Monitor { .. }, NoticeSummary::OutputLimit]
            ),
            "the notice, then the note: {said}"
        );
        assert_eq!(rest, "");
        assert!(events.contains(&Event::Notice(said.clone())), "{events:?}");
    }

    /// Streams a cut reply, and cancels the turn as the stream ends.
    struct CancelsAtTheEnd(CancellationToken);

    impl Provider for CancelsAtTheEnd {
        fn models(&self) -> BoxFuture<'_, Result<Listing, BoxError>> {
            async { Ok(Listing::default()) }.boxed()
        }

        fn stream<'a>(
            &'a self,
            _request: Request<'a>,
        ) -> BoxFuture<'a, Result<BoxStream<'static, Result<StreamEvent, BoxError>>, BoxError>>
        {
            let cancel = self.0.clone();
            let events = cut_reply("half", false).into_iter().map(Ok);
            let cancelled = stream::once(async move { cancel.cancel() })
                .filter_map(|()| async { None::<Result<StreamEvent, BoxError>> });
            async move { Ok(stream::iter(events).chain(cancelled).boxed()) }.boxed()
        }
    }

    #[tokio::test]
    async fn a_cut_reply_cancelled_as_it_ends_is_not_continued() {
        let cancel = CancellationToken::new();
        let provider = CancelsAtTheEnd(cancel.clone());
        let ctx = ToolContext::new(".".into());
        let (tx, _rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        Turn {
            provider: &provider,
            route: ROUTE,
            tools: &[],
            ctx: &ctx,
            inbox: &crate::Inbox::default(),
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spend(),
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &cancel,
        }
        .run()
        .await
        .expect("the reply had finished, so the turn ends answered as before");

        assert!(cancel.is_cancelled());
        assert_eq!(
            messages,
            [Message::User("go".into()), assistant("half\n\n[cut]")],
            "no note left without a reply"
        );
    }

    #[test]
    fn the_transcript_tells_the_note_from_a_prompt() {
        for calls_dropped in [false, true] {
            let said = note(calls_dropped);
            assert_eq!(split_notices(said), (vec![NoticeSummary::OutputLimit], ""));
        }
        assert_eq!(split_notices("go on"), (vec![], "go on"));
    }
}
