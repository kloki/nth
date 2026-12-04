//! Anthropic messages over SSE, for the models the catalogue says need it
//! (Claude on OpenCode Zen, MiniMax on Go).

mod event;
mod wire;

use std::{collections::BTreeMap, time::Duration};

use futures::stream::BoxStream;
use nth_protocol::{BoxError, Request, StreamEvent, ToolCall, Usage};

use crate::{
    auth::Auth,
    catalog,
    http::Denial,
    stream::{self, Error, Flow, Out, Protocol, Refusal},
};

/// The API version the request and the stream are shaped for.
const VERSION: &str = "2023-06-01";
/// The reply's limit when the catalogue does not know the model's. Also
/// the most asked for, as opencode does: the endpoint's rate limits count
/// what a request may produce, not what it does.
const MAX_TOKENS: u64 = 32_000;

/// How the model is told to think: adaptively when it takes effort levels
/// and no budget, else within a budget, with the level too when it takes
/// one.
fn thinking(known: Option<&catalog::Model>) -> wire::Thinking {
    let Some(known) = known else {
        return wire::Thinking::UNKNOWN;
    };
    match (known.takes_effort(), known.budget()) {
        (true, None) => wire::Thinking::Adaptive,
        (effort, budget) => {
            let (min, max) = budget.unwrap_or_default();
            wire::Thinking::Budget { min, max, effort }
        }
    }
}

/// The `max_tokens` to ask for, from the model's output limit if known.
fn max_tokens(known: Option<&catalog::Model>) -> u64 {
    let output = known.and_then(|m| m.limit.as_ref()?.output);
    output.map_or(MAX_TOKENS, |output| output.min(MAX_TOKENS))
}

/// An `error` event, sent after the 200 status. Retried for a rate
/// limit, an overload or a server failure; the kinds stand for 429, 529
/// and 500. An account out of credit (`billing_error`) is a
/// [`Error::Denied`].
pub(crate) fn provider_error(kind: String, message: String) -> Error {
    let retryable = matches!(
        kind.as_str(),
        "rate_limit_error" | "overloaded_error" | "api_error"
    );
    // A denial names its kind (and a content policy its code) itself, so
    // it keeps the provider's own words alone.
    match Denial::of(&[kind.to_ascii_lowercase()], None, &message) {
        Some(denial) => Error::Denied {
            denial,
            message: (!message.is_empty()).then_some(message),
        },
        None => Error::Provider {
            message: if kind.is_empty() {
                format!("provider error: {message}")
            } else {
                format!("provider error {kind}: {message}")
            },
            retryable,
            overflow: false,
        },
    }
}

/// A refused request's body is an error response whose message says it.
pub(crate) const REFUSAL: Refusal = Refusal {
    message: |body| {
        serde_json::from_str::<event::ErrorResponse>(body)
            .ok()
            .map(|error| error.error.message)
    },
    is_final: |_| false,
};

/// Where requests go, under the endpoint's base URL.
const ROUTE: &str = "/messages";

pub(crate) struct Client(stream::Client);

impl Client {
    pub(crate) fn new(http: reqwest::Client, base_url: String) -> Self {
        Self(stream::Client::new(http, base_url, ROUTE))
    }

    /// `known` is the catalogue's entry for the model, if it has one: its
    /// output limit bounds `max_tokens`, which is required here, unlike in
    /// chat completions, and its reasoning options say how it thinks.
    /// `wait` is how long its headers may take.
    pub(crate) async fn stream(
        &self,
        request: Request<'_>,
        known: Option<&catalog::Model>,
        auth: &Auth,
        wait: Duration,
    ) -> Result<BoxStream<'static, Result<StreamEvent, BoxError>>, BoxError> {
        let builder = auth
            .api_key(self.0.post())
            .header("anthropic-version", VERSION)
            .json(&wire::body(
                request.model,
                request.effort,
                thinking(known),
                max_tokens(known),
                request.messages,
                request.tools,
            ));
        stream::send::<State>(builder, &request, REFUSAL, wait).await
    }
}

/// Text and reasoning go out as they arrive. Tool calls are assembled from
/// their fragments and go out once the stream ends, when they are complete.
#[derive(Default)]
pub(crate) struct State {
    /// Tool calls by the index of their content block.
    calls: BTreeMap<usize, ToolCall>,
    usage: event::Usage,
    stop_reason: Option<String>,
    /// Whether any text went out, which a cut reply's note follows.
    text: bool,
}

impl Protocol for State {
    type Event = event::Event;

    fn parse(line: &str) -> Result<Vec<event::Event>, Error> {
        event::parse_line(line)
    }

    fn apply(&mut self, event: event::Event, out: &mut Out) -> Flow {
        match event {
            event::Event::MessageStart { message } => {
                self.usage.update(message.usage.unwrap_or_default());
            }
            event::Event::ContentBlockStart {
                index,
                content_block: event::Block::ToolUse { id, name },
            } => {
                self.calls.insert(
                    index,
                    ToolCall {
                        id,
                        name,
                        arguments: String::new(),
                    },
                );
            }
            event::Event::ContentBlockDelta { index, delta } => match delta {
                event::Delta::Text { text } if !text.is_empty() => {
                    self.text = true;
                    out.push_back(Ok(StreamEvent::TextDelta(text)));
                }
                event::Delta::Thinking { thinking } if !thinking.is_empty() => {
                    out.push_back(Ok(StreamEvent::ReasoningDelta(thinking)));
                }
                event::Delta::InputJson { partial_json } => {
                    if let Some(call) = self.calls.get_mut(&index) {
                        call.arguments.push_str(&partial_json);
                    }
                }
                _ => {}
            },
            event::Event::MessageDelta { delta, usage } => {
                self.stop_reason = delta.stop_reason;
                self.usage.update(usage.unwrap_or_default());
                out.push_back(Ok(StreamEvent::Usage(Usage {
                    input: self.usage.input(),
                    output: self.usage.output(),
                    cache_read: self.usage.cache_read_input_tokens,
                    cache_write: self.usage.cache_creation_input_tokens,
                    // Anthropic folds thinking into the output count.
                    reasoning: None,
                })));
            }
            event::Event::MessageStop => {
                self.finish(out);
                return Flow::Done;
            }
            event::Event::ContentBlockStart { .. }
            | event::Event::Error { .. }
            | event::Event::Other => {}
        }
        Flow::Continue
    }

    /// The reply is complete once its stop reason arrived; what is lost
    /// with the connection after that is at most the `message_stop` event.
    fn complete(&self) -> bool {
        self.stop_reason.is_some()
    }

    fn finish(&mut self, out: &mut Out) {
        let calls = std::mem::take(&mut self.calls);
        match self.stop_reason.as_deref() {
            Some("max_tokens") => return stream::cut(self.text, !calls.is_empty(), out),
            // Claude's safety classifiers stopped the reply.
            Some("refusal") => return stream::filtered(self.text, !calls.is_empty(), out),
            // The input and the reply filled the window: compacting, as
            // for a request refused as too long, is what lets it answer.
            Some(reason @ "model_context_window_exceeded") => {
                out.push_back(Err(stream::window_filled(reason)));
                return;
            }
            _ => {}
        }
        out.extend(calls.into_values().map(|mut call| {
            // A call without parameters streams no input at all.
            if call.arguments.is_empty() {
                call.arguments = "{}".into();
            }
            Ok(StreamEvent::ToolCall(call))
        }));
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use nth_protocol::{ContextOverflow, Retry};

    use super::*;
    use crate::{
        http::RESPONSE_TIMEOUT,
        testing::{
            chunks, cuts, reports_output, retry, runs_no_tools, serve_status, text, until,
            without_text,
        },
    };

    fn events<S>(bytes: S) -> impl futures::Stream<Item = Result<StreamEvent, Error>>
    where
        S: futures::Stream<Item = Result<bytes::Bytes, Error>> + Unpin,
    {
        stream::events::<State, S>(bytes)
    }

    /// Recorded from OpenCode Zen's claude-haiku-4-5, thinking enabled.
    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/zen_messages.sse");

    /// Anthropic's refusal, as its API sends it.
    const OVERFLOW: &[u8] = br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213866 tokens > 200000 maximum"}}"#;

    /// A request with nothing in it: the tests here only care which error a
    /// failed response becomes.
    fn request() -> Request<'static> {
        Request {
            model: "test-model",
            session_id: "ses_test",
            parent_session_id: None,
            effort: Default::default(),
            messages: &[],
            tools: &[],
        }
    }

    async fn replay(chunk_size: usize) -> Vec<StreamEvent> {
        replay_bytes(FIXTURE, chunk_size)
            .await
            .into_iter()
            .map(|e| e.expect("fixture is valid"))
            .collect()
    }

    async fn replay_bytes(input: &[u8], chunk_size: usize) -> Vec<Result<StreamEvent, Error>> {
        events(futures::stream::iter(chunks(input, chunk_size)))
            .collect()
            .await
    }

    fn fixture_until(marker: &str) -> &'static [u8] {
        until(FIXTURE, marker)
    }

    #[tokio::test]
    async fn assembles_text_reasoning_usage_and_tool_calls() {
        let events = replay(FIXTURE.len()).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("Read both.".into()),
                StreamEvent::TextDelta("Reading wörld".into()),
                StreamEvent::TextDelta(" files.".into()),
                StreamEvent::Usage(Usage {
                    input: 614,
                    output: 120,
                    cache_read: Some(600),
                    cache_write: Some(0),
                    reasoning: None,
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_01A".into(),
                    name: "read".into(),
                    arguments: r#"{"filePath": "Cargo.toml"}"#.into(),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_01B".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                }),
            ]
        );
    }

    #[tokio::test]
    async fn chunk_boundaries_do_not_matter() {
        let whole = replay(FIXTURE.len()).await;
        for size in 1..16 {
            assert_eq!(replay(size).await, whole, "chunk size {size}");
        }
    }

    #[tokio::test]
    async fn missing_message_stop_after_the_stop_reason_is_fine() {
        let events = replay_bytes(fixture_until("event: message_stop"), FIXTURE.len()).await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);
    }

    #[tokio::test]
    async fn body_error_after_the_stop_reason_keeps_the_reply() {
        let mut input = chunks(fixture_until("event: message_stop"), FIXTURE.len());
        input.push(Err(Error::Incomplete));
        let events: Vec<_> = events(futures::stream::iter(input)).collect().await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_after_the_stop_reason_keeps_the_reply() {
        let head = fixture_until("event: message_stop");
        let bytes =
            futures::stream::iter(chunks(head, head.len())).chain(futures::stream::pending());
        let events: Vec<_> = events(bytes).collect().await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_stream_is_a_retryable_error() {
        let head = fixture_until("event: message_delta");
        let bytes =
            futures::stream::iter(chunks(head, head.len())).chain(futures::stream::pending());
        let events: Vec<_> = events(bytes).collect().await;
        assert!(
            matches!(events.last(), Some(Err(Error::Stalled))),
            "{events:?}"
        );
        assert!(runs_no_tools(&events));
        let stalled: BoxError = Box::new(Error::Stalled);
        assert_eq!(retry(&stalled), Some(Retry { after: None }));
    }

    #[tokio::test]
    async fn cut_off_stream_is_an_error_and_runs_no_tools() {
        let events = replay_bytes(fixture_until("event: message_delta"), FIXTURE.len()).await;
        assert!(matches!(events.last(), Some(Err(Error::Incomplete))));
        assert!(runs_no_tools(&events));
        assert!(cuts(&events).is_empty(), "a dropped stream is no cut");
    }

    const CUT: &[u8] = include_bytes!("../../tests/fixtures/zen_messages_cut.sse");

    #[tokio::test]
    async fn a_reply_cut_at_the_limit_keeps_its_text() {
        let events = replay_bytes(CUT, CUT.len()).await;
        assert!(runs_no_tools(&events));
        assert_eq!(cuts(&events), [false]);
        assert!(reports_output(&events, 200), "{events:?}");
        assert_eq!(
            text(events),
            [
                "The essay so far".to_string(),
                " runs lo".into(),
                format!("\n\n{}", stream::CUT_NOTE)
            ]
        );
    }

    #[tokio::test]
    async fn a_reply_cut_before_any_text_is_the_note_alone() {
        let input = without_text(CUT);
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert_eq!(cuts(&events), [false]);
        assert!(reports_output(&events, 200), "{events:?}");
        assert_eq!(text(events), [stream::CUT_NOTE]);
    }

    #[tokio::test]
    async fn a_reply_cut_with_tool_calls_says_they_were_dropped() {
        let fixture = std::str::from_utf8(FIXTURE).expect("utf-8 fixture");
        let input = fixture.replace(
            "\"stop_reason\":\"tool_use\"",
            "\"stop_reason\":\"max_tokens\"",
        );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(runs_no_tools(&events));
        assert_eq!(cuts(&events), [true]);
        assert_eq!(
            text(events),
            [
                "Reading wörld".to_string(),
                " files.".into(),
                format!("\n\n{}", stream::CUT_NOTE_WITH_CALLS)
            ]
        );
    }

    /// The cut fixture, stopped for `reason` rather than its length.
    fn stopped_for(reason: &str) -> String {
        std::str::from_utf8(CUT).expect("utf-8 fixture").replace(
            "\"stop_reason\":\"max_tokens\"",
            &format!("\"stop_reason\":\"{reason}\""),
        )
    }

    /// Claude's streaming classifiers stop a reply with `refusal`.
    #[tokio::test]
    async fn a_refused_reply_says_so() {
        let input = stopped_for("refusal");
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(cuts(&events).is_empty(), "a refused reply is no cut");
        assert_eq!(
            text(events),
            [
                "The essay so far".to_string(),
                " runs lo".into(),
                format!("\n\n{}", stream::FILTER_NOTE)
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_reply_runs_none_of_its_calls() {
        let fixture = std::str::from_utf8(FIXTURE).expect("utf-8 fixture");
        let input = fixture.replace(
            "\"stop_reason\":\"tool_use\"",
            "\"stop_reason\":\"refusal\"",
        );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(runs_no_tools(&events));
        assert!(cuts(&events).is_empty(), "a refused reply is no cut");
        assert_eq!(
            text(events).last().map(String::as_str),
            Some(format!("\n\n{}", stream::FILTER_NOTE_WITH_CALLS).as_str())
        );
    }

    #[tokio::test]
    async fn a_reply_that_filled_the_window_is_a_context_overflow() {
        let input = stopped_for("model_context_window_exceeded");
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        let Some(Err(error)) = events.last() else {
            panic!("expected an error, got {events:?}");
        };
        assert!(
            matches!(
                error,
                Error::Provider {
                    overflow: true,
                    retryable: false,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn null_fields_count_as_absent() {
        let input = b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":null}}}\n\n\
            data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":null}}\n\n\
            data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n\
            data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":null}}\n\n\
            data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"glob\",\"input\":null}}\n\n\
            data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":null}}\n\n\
            data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2,\"cache_read_input_tokens\":null}}\n\n\
            data: {\"type\":\"message_stop\"}\n\n";
        let events = replay_bytes(input, input.len()).await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(
            events,
            [
                StreamEvent::TextDelta("OK".into()),
                StreamEvent::Usage(Usage {
                    input: 5,
                    output: 2,
                    cache_read: None,
                    cache_write: None,
                    reasoning: None,
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_1".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                }),
            ]
        );
    }

    /// Gateways send frames without a `type` as keep-alives, and some
    /// carry an error in one.
    #[tokio::test]
    async fn untyped_frames_are_skipped_unless_they_carry_an_error() {
        let fixture = std::str::from_utf8(FIXTURE).expect("utf-8 fixture");
        let input = fixture.replace(
            "event: content_block_start",
            "data: {}\n\ndata: {\"gateway\":\"keep-alive\"}\n\ndata: {\"error\":null}\n\nevent: content_block_start",
        );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);

        let input = [
            fixture_until("event: content_block_start"),
            b"data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ]
        .concat();
        let events = replay_bytes(&input, input.len()).await;
        let Some(Err(error)) = events.last() else {
            panic!("expected an error, got {events:?}");
        };
        assert!(
            matches!(
                error,
                Error::Provider { message, retryable: true, .. }
                    if message == "provider error overloaded_error: Overloaded"
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_error_event_ends_the_stream() {
        let input = [
            fixture_until("event: content_block_start"),
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ]
        .concat();
        let events = replay_bytes(&input, input.len()).await;
        let Some(Err(error)) = events.last() else {
            panic!("expected an error, got {events:?}");
        };
        assert!(
            matches!(
                error,
                Error::Provider { message, retryable: true, .. }
                    if message == "provider error overloaded_error: Overloaded"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn the_catalogue_says_how_a_model_thinks() {
        let catalog: catalog::Catalog =
            serde_json::from_str(include_str!("../../tests/fixtures/models_dev.json"))
                .expect("valid fixture");
        let other = &catalog["other"].models;
        assert_eq!(thinking(other.get("claude-x")), wire::Thinking::Adaptive);
        assert_eq!(
            thinking(other.get("claude-old")),
            wire::Thinking::Budget {
                min: Some(1_024),
                max: None,
                effort: false
            }
        );
        assert_eq!(thinking(None), wire::Thinking::UNKNOWN);
    }

    #[test]
    fn max_tokens_is_the_output_limit_capped() {
        let model = |output| catalog::Model {
            limit: Some(catalog::Limit {
                output,
                ..catalog::Limit::default()
            }),
            ..catalog::Model::default()
        };
        assert_eq!(max_tokens(None), MAX_TOKENS);
        assert_eq!(max_tokens(Some(&model(None))), MAX_TOKENS);
        assert_eq!(max_tokens(Some(&model(Some(8_192)))), 8_192);
        assert_eq!(max_tokens(Some(&model(Some(131_072)))), MAX_TOKENS);
    }

    #[tokio::test]
    async fn an_overflow_refusal_becomes_a_context_overflow() {
        let (url, _) = serve_status(400, OVERFLOW).await;
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .stream(request(), None, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
            .await
            .err()
            .expect("refused");
        assert!(error.downcast_ref::<ContextOverflow>().is_some(), "{error}");
        assert_eq!(retry(&error), None, "compacting, not retrying, is the fix");
    }

    /// Anthropic's usual wording: the input plus the requested `max_tokens`
    /// exceed the window — exactly what nth hits on a large model.
    const CONTEXT_LIMIT: &[u8] = br#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 198157 + 32000 > 200000, decrease input length or `max_tokens` and try again"}}"#;
    /// A billing refusal that names a token limit without being about the
    /// input; compacting for it would summarize a session that fits.
    const BILLING: &[u8] = br#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your token limit for this month. Update your billing details to continue.","code":"billing_hard_limit_reached"}}"#;

    #[tokio::test]
    async fn a_context_limit_refusal_is_an_overflow_and_a_billing_error_is_not() {
        let (url, _) = serve_status(400, CONTEXT_LIMIT).await;
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .stream(request(), None, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
            .await
            .err()
            .expect("refused");
        assert!(error.downcast_ref::<ContextOverflow>().is_some(), "{error}");
        assert_eq!(retry(&error), None, "compacting, not retrying, is the fix");

        let (url, _) = serve_status(400, BILLING).await;
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .stream(request(), None, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
            .await
            .err()
            .expect("refused");
        assert!(error.downcast_ref::<ContextOverflow>().is_none(), "{error}");
        assert!(
            matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Status { status, .. }) if *status == reqwest::StatusCode::BAD_REQUEST
            ),
            "{error}"
        );
    }

    /// An ordinary refusal that says nothing about a limit.
    const ORDINARY: &[u8] =
        br#"{"error":{"type":"invalid_request_error","message":"invalid model"}}"#;

    #[tokio::test]
    async fn an_ordinary_400_stays_a_status_error() {
        let (url, _) = serve_status(400, ORDINARY).await;
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .stream(request(), None, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
            .await
            .err()
            .expect("refused");

        assert!(error.downcast_ref::<ContextOverflow>().is_none(), "{error}");
        assert!(
            matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Status { status, message, .. })
                    if *status == reqwest::StatusCode::BAD_REQUEST && message.as_deref() == Some("invalid model")
            ),
            "{error}"
        );
        assert_eq!(retry(&error), None);
    }

    /// The protocol's part of the policy; the rest is `stream`'s.
    #[test]
    fn only_transient_errors_are_retryable() {
        let in_stream =
            |kind: &str| -> BoxError { Box::new(provider_error(kind.into(), String::new())) };
        for kind in ["overloaded_error", "rate_limit_error", "api_error"] {
            assert_eq!(
                retry(&in_stream(kind)),
                Some(Retry { after: None }),
                "{kind}"
            );
        }
        assert_eq!(retry(&in_stream("invalid_request_error")), None);
    }
}
