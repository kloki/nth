//! One step's reply: streamed as it arrives, and retried with backoff on
//! a transient provider error.

use std::{borrow::Cow, time::Duration};

use futures::{StreamExt, stream::BoxStream};
use nth_protocol::{
    AssistantMessage, BoxError, Event, Provider, Request, StreamEvent, ToolSpec, Usage,
};
use tokio::time::Instant;

use super::{Turn, emit, max_steps_messages};
use crate::compaction::effective;

/// The first retry waits this long; each next one doubles it.
const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(2);

/// The longest computed backoff, for when the server asked to wait no
/// particular time.
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// How many times one request may be retried before giving up.
const RETRY_MAX_ATTEMPTS: u32 = 5;

/// How long one request keeps retrying a host this machine cannot reach,
/// from the first such failure, apart from `RETRY_MAX_ATTEMPTS`: a dropped
/// VPN or a router restarting outlasts the general budget's minute.
const UNREACHABLE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// A server asking to wait longer than this is not retried: the error shows
/// right away rather than an unexplained stall.
const RETRY_MAX_AFTER: Duration = Duration::from_secs(60);

/// One step's finished reply: the message the history keeps, and whether
/// it stopped at the output token limit, which only the loop needs.
pub(crate) struct Streamed {
    pub(crate) reply: AssistantMessage,
    pub(crate) cut: Option<Cut>,
}

/// A reply stopped at the output token limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cut {
    /// Its partial tool calls were left out, so none ran.
    pub(crate) calls_dropped: bool,
}

/// Why a step's reply did not finish.
pub(crate) enum Stop {
    /// The provider failed; whether a retry can help is the provider's say.
    Failed(BoxError),
    /// Cancelled; the partial reply is handed back so it can be kept.
    Cancelled(AssistantMessage),
}

impl Turn<'_> {
    /// One step's request, retried on a transient provider error as
    /// [`Retries`] decides. The retry is announced as an [`Event::Retry`],
    /// and cancelling during the wait ends the step. A failure — opening
    /// the stream or in the middle of it — retries the whole attempt, so
    /// the reply starts over and the partial one is never saved.
    pub(super) async fn stream_step(
        &mut self,
        last: bool,
        specs: &[ToolSpec],
        last_usage: &mut Option<Usage>,
    ) -> Result<Streamed, Stop> {
        let mut retries = Retries::default();
        loop {
            let error = match self.stream_attempt(last, specs, last_usage).await {
                Err(Stop::Failed(error)) => error,
                done => return done,
            };
            let retry = retries.next(self.provider, error).map_err(Stop::Failed)?;
            if !self.wait_to_retry(retry).await {
                return Err(Stop::Cancelled(AssistantMessage::default()));
            }
        }
    }

    /// One whole attempt at the reply: opening the stream and streaming it
    /// to the end. A failure from either is the caller's to retry, from
    /// scratch: text already streamed stays on screen but the partial reply
    /// is dropped, as [`Event::Retry`] says. What the attempt reports it
    /// used is counted to the turn's spend.
    async fn stream_attempt(
        &mut self,
        last: bool,
        specs: &[ToolSpec],
        last_usage: &mut Option<Usage>,
    ) -> Result<Streamed, Stop> {
        let (events, cancel) = (self.events, self.cancel);
        let effective = effective(self.messages);
        let sent = if last {
            Cow::Owned(max_steps_messages(&effective))
        } else {
            effective
        };
        let mut stream = self.open_once(self.route.request(&sent, specs)).await?;
        let mut reply = AssistantMessage::default();
        let mut cut = None;
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Calls from an unfinished reply never ran, so they are
                    // dropped rather than left without results.
                    reply.tool_calls.clear();
                    return Err(Stop::Cancelled(reply));
                }
                event = stream.next() => event,
            };
            let Some(event) = event else { break };
            match event.map_err(Stop::Failed)? {
                StreamEvent::TextDelta(text) => {
                    reply.text.push_str(&text);
                    emit(events, cancel, Event::TextDelta(text)).await;
                }
                StreamEvent::ReasoningDelta(text) => {
                    reply.reasoning.push_str(&text);
                    emit(events, cancel, Event::ReasoningDelta(text)).await;
                }
                StreamEvent::ToolCall(call) => reply.tool_calls.push(call),
                StreamEvent::Cut { calls_dropped } => cut = Some(Cut { calls_dropped }),
                StreamEvent::Usage(usage) => {
                    *last_usage = Some(usage);
                    self.spend.count(usage);
                    emit(events, cancel, Event::Usage(usage)).await;
                    // The front-ends draw the running turn's spend from the
                    // session's own, never a tally of their own.
                    let spend = Box::new(self.spend.clone());
                    emit(events, cancel, Event::Spend(spend)).await;
                }
            }
        }
        Ok(Streamed { reply, cut })
    }

    /// Announces `retry` and waits out its delay; `false` when cancelled
    /// during the wait, which ends the caller's request.
    pub(crate) async fn wait_to_retry(&self, retry: Wait) -> bool {
        let delay = retry.delay;
        let announced = Event::Retry {
            attempt: retry.attempt,
            delay,
            unreachable: retry.unreachable,
        };
        emit(self.events, self.cancel, announced).await;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => false,
            _ = tokio::time::sleep(delay) => true,
        }
    }

    /// One attempt at opening `request`'s stream; cancelling ends it.
    pub(crate) async fn open_once(
        &self,
        request: Request<'_>,
    ) -> Result<BoxStream<'static, Result<StreamEvent, BoxError>>, Stop> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Stop::Cancelled(AssistantMessage::default())),
            stream = self.provider.stream(request) => stream.map_err(Stop::Failed),
        }
    }
}

/// One request's retries so far. A host this machine cannot reach is
/// retried on a budget of its own, `UNREACHABLE_WINDOW` from the first
/// such failure, which never spends the general one: a flaky link that
/// also drops streams keeps its `RETRY_MAX_ATTEMPTS`.
#[derive(Default)]
pub(crate) struct Retries {
    /// Every retry, as [`Event::Retry`] numbers them.
    attempt: u32,
    /// Retries on the general budget.
    general: u32,
    /// Retries of an unreachable host, and when the first of them failed.
    unreachable: u32,
    unreachable_since: Option<Instant>,
}

/// A host that stayed unreachable for all of `UNREACHABLE_WINDOW`, said as
/// the network's fault rather than in the HTTP client's words, which stay
/// behind it as its source.
#[derive(Debug, thiserror::Error)]
#[error("Can't reach {host}. Check the network connection.")]
struct HostUnreachable {
    host: String,
    #[source]
    source: BoxError,
}

/// A retry [`Retries::next`] allows: which it is, how long to wait first
/// and the host that could not be reached, when that is why.
pub(crate) struct Wait {
    attempt: u32,
    delay: Duration,
    unreachable: Option<String>,
}

impl Retries {
    /// The retry after `error`, when the provider says one can help:
    /// backoff from 2 s, doubling, at most `RETRY_MAX_DELAY`. On the
    /// general budget the server's `Retry-After` replaces it, and one
    /// longer than `RETRY_MAX_AFTER` is not waited for: the error shows
    /// right away rather than an unexplained stall. Once the budget it falls
    /// under is spent, the error the request fails with: `error` itself, or
    /// for a host that stayed unreachable, one saying so.
    pub(crate) fn next(
        &mut self,
        provider: &dyn Provider,
        error: BoxError,
    ) -> Result<Wait, BoxError> {
        let Some(retry) = provider.retry(&error) else {
            return Err(error);
        };
        let (delay, unreachable) = match provider.unreachable(&error) {
            Some(host) => {
                let since = *self.unreachable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= UNREACHABLE_WINDOW {
                    return Err(Box::new(HostUnreachable {
                        host,
                        source: error,
                    }));
                }
                self.unreachable += 1;
                (backoff(self.unreachable), Some(host))
            }
            None => {
                self.general += 1;
                if self.general > RETRY_MAX_ATTEMPTS {
                    return Err(error);
                }
                let delay = retry.after.unwrap_or_else(|| backoff(self.general));
                (delay, None)
            }
        };
        if delay > RETRY_MAX_AFTER {
            return Err(error);
        }
        self.attempt += 1;
        Ok(Wait {
            attempt: self.attempt,
            delay,
            unreachable,
        })
    }
}

/// The backoff before the `attempt`-th retry: `RETRY_INITIAL_DELAY` doubled
/// each time, capped at `RETRY_MAX_DELAY`.
fn backoff(attempt: u32) -> Duration {
    let factor = 1u32 << (attempt.saturating_sub(1)).min(16);
    (RETRY_INITIAL_DELAY * factor).min(RETRY_MAX_DELAY)
}

#[cfg(test)]
mod tests {

    use nth_protocol::{AssistantMessage, Event, Message, StreamEvent, ToolContext, Usage};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent_loop::{Error, Turn, tests::*};

    #[tokio::test]
    async fn interrupting_a_reply_keeps_its_text_but_not_its_calls() {
        let provider = Scripted::script(vec![Reply::Hangs(vec![
            StreamEvent::Usage(Usage {
                input: 40,
                output: 2,
                ..Usage::default()
            }),
            StreamEvent::TextDelta("partial".into()),
            StreamEvent::ToolCall(call("1", "echo", "")),
        ])]);
        let cancel = CancellationToken::new();
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut spent = spend();
        let mut last_usage = None;
        let inbox = crate::Inbox::default();
        let turn = Turn {
            provider: &provider,
            route: ROUTE,
            tools: &[],
            ctx: &ctx,
            inbox: &inbox,
            receipts: None,
            subagents: None,
            messages: &mut messages,
            spend: &mut spent,
            last_usage: &mut last_usage,
            events: &tx,
            cancel: &cancel,
        }
        .run();
        let interrupt = async {
            rx.recv().await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(turn, interrupt);

        assert!(matches!(result, Err(Error::Interrupted)));
        assert_eq!(
            messages[1..],
            [Message::Assistant(AssistantMessage {
                text: "partial".into(),
                ..Default::default()
            })]
        );
        assert_eq!((spent.steps, spent.tokens.input), (1, 40), "still counted");
    }

    /// Fails the first request with a transient error and answers the
    /// retry.
    fn flaky() -> Scripted {
        Scripted::script(vec![
            Reply::Refused(Failure::Temporary),
            Reply::Events(vec![StreamEvent::TextDelta("done".into())]),
        ])
    }

    #[tokio::test]
    async fn retries_a_transient_error_then_answers() {
        let provider = flaky();
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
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
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("turn completes");

        assert_eq!(
            messages[1..],
            [Message::Assistant(AssistantMessage {
                text: "done".into(),
                ..Default::default()
            })]
        );
        assert_eq!(provider.requests(), 2);
        drop(tx);
        let mut retries = Vec::new();
        while let Some(event) = rx.recv().await {
            if let Event::Retry { attempt, delay, .. } = event {
                retries.push((attempt, delay));
            }
        }
        assert_eq!(retries, [(1, Duration::ZERO)]);
    }

    /// A failure in the middle of a reply retries the whole attempt: what
    /// was already streamed is not saved, and the second attempt replaces
    /// it, as `Event::Retry` promises.
    #[tokio::test]
    async fn a_mid_stream_failure_restarts_the_step_from_scratch() {
        let provider = Scripted::script(vec![
            Reply::Breaks(vec![StreamEvent::TextDelta("partial".into())]),
            Reply::Events(vec![StreamEvent::TextDelta("the whole answer".into())]),
        ]);
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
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
            cancel: &CancellationToken::new(),
        }
        .run()
        .await
        .expect("the retry answers");

        assert_eq!(
            messages[1..],
            [Message::Assistant(AssistantMessage {
                text: "the whole answer".into(),
                ..Default::default()
            })],
            "the second, complete attempt is what is saved"
        );
        assert_eq!(provider.requests(), 2);
        drop(tx);
        let mut deltas = Vec::new();
        let mut retries = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::TextDelta(text) => deltas.push(text),
                Event::Retry { attempt, delay, .. } => retries.push((attempt, delay)),
                _ => {}
            }
        }
        assert_eq!(
            deltas,
            ["partial", "the whole answer"],
            "the partial deltas were shown, then the reply started over"
        );
        assert_eq!(retries, [(1, Duration::ZERO)], "one retry announced");
    }

    #[tokio::test]
    async fn gives_up_after_the_retry_budget() {
        let provider = Scripted::always(Reply::Refused(Failure::Temporary));
        let ctx = ToolContext::new(".".into());
        let (tx, mut rx) = mpsc::channel(16);
        let mut messages = vec![Message::User("go".into())];

        let mut last_usage = None;
        let result = Turn {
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
            cancel: &CancellationToken::new(),
        }
        .run()
        .await;

        assert!(matches!(result, Err(Error::Provider(_))));
        assert_eq!(
            provider.requests(),
            RETRY_MAX_ATTEMPTS as usize + 1,
            "the first try plus the retries"
        );
        drop(tx);
        let mut retries = 0;
        while let Some(event) = rx.recv().await {
            retries += usize::from(matches!(event, Event::Retry { .. }));
        }
        assert_eq!(retries, RETRY_MAX_ATTEMPTS as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_host_retries_past_the_general_budget() {
        // Thirty failures to resolve the host, some thirteen minutes, far
        // past the general budget; then it answers.
        let outage = 30;
        let mut script = vec![Reply::Refused(Failure::Unreachable); outage];
        script.push(Reply::Events(vec![StreamEvent::TextDelta("done".into())]));
        let provider = Scripted::script(script);
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, events) = turn(&provider, &[], &ctx, &mut messages).await;

        assert!(result.is_ok(), "the outage passed");
        assert_eq!(provider.requests(), outage + 1);
        let retries: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Retry {
                    attempt,
                    delay,
                    unreachable,
                } => Some((*attempt, delay.as_secs(), unreachable.as_deref())),
                _ => None,
            })
            .collect();
        let host = Some(UNREACHABLE_HOST);
        // The gaps grow from 2 s and level off at 30 s.
        assert_eq!(
            retries[..5],
            [
                (1, 2, host),
                (2, 4, host),
                (3, 8, host),
                (4, 16, host),
                (5, 30, host)
            ]
        );
        assert_eq!(retries[outage - 1], (outage as u32, 30, host));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_host_gives_up_after_an_hour() {
        let provider = Scripted::always(Reply::Refused(Failure::Unreachable));
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];
        let started = tokio::time::Instant::now();

        let (result, _) = turn(&provider, &[], &ctx, &mut messages).await;

        let Err(Error::Provider(error)) = result else {
            panic!("expected a provider error, got {result:?}");
        };
        assert_eq!(
            error.to_string(),
            format!("Can't reach {UNREACHABLE_HOST}. Check the network connection.")
        );
        let source =
            std::error::Error::source(error.as_ref()).expect("the client's error behind it");
        assert!(source.is::<Unreachable>(), "{source:?}");
        let waited = started.elapsed();
        assert!(
            waited >= UNREACHABLE_WINDOW && waited < UNREACHABLE_WINDOW + RETRY_MAX_DELAY,
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_leaves_the_general_budget_whole() {
        let mut script = vec![Reply::Refused(Failure::Unreachable); 10];
        script.extend(vec![
            Reply::Refused(Failure::Temporary);
            RETRY_MAX_ATTEMPTS as usize
        ]);
        script.push(Reply::Events(vec![StreamEvent::TextDelta("done".into())]));
        let provider = Scripted::script(script);
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, _) = turn(&provider, &[], &ctx, &mut messages).await;

        assert!(result.is_ok(), "the general retries were not spent");
    }

    #[tokio::test]
    async fn a_long_retry_after_fails_at_once() {
        let provider = Scripted {
            retry_after: Some(RETRY_MAX_AFTER + Duration::from_secs(1)),
            ..flaky()
        };
        let ctx = ToolContext::new(".".into());
        let mut messages = vec![Message::User("go".into())];

        let (result, _) = turn(&provider, &[], &ctx, &mut messages).await;

        assert!(matches!(result, Err(Error::Provider(_))));
        assert_eq!(provider.requests(), 1);
    }
}
