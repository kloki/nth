//! OpenAI responses over SSE, for the models the catalogue says need it
//! (GPT on OpenCode Zen, GPT and Grok on Go).

mod event;
mod wire;

use std::{collections::BTreeMap, time::Duration};

use futures::stream::BoxStream;
use nth_protocol::{BoxError, Request, StreamEvent, ToolCall, Usage};

use crate::{
    auth::Auth,
    http::Denial,
    stream::{self, Error, Flow, Out, Protocol, Refusal},
};

/// An `error` event or a failed response, sent after the 200 status;
/// also a response stopped for a reason other than its length. Retried
/// for a rate limit or a server failure; a content policy or an account
/// out of credit is a [`Error::Denied`].
pub(crate) fn provider_error(kind: String, message: String) -> Error {
    let retryable = matches!(kind.as_str(), "rate_limit_exceeded" | "server_error");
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

/// A refused request's body is an error response whose message says it,
/// and whose code may say no wait helps.
pub(crate) const REFUSAL: Refusal = Refusal {
    message: |body| {
        serde_json::from_str::<event::ErrorResponse>(body)
            .ok()
            .map(|error| error.error.message)
    },
    is_final: final_refusal,
};

/// A ChatGPT plan refusal that no wait fixes: a usage limit (a 429 whose
/// reset OpenAI does not say, or the cap a workspace admin set for its
/// member), an account or workspace that may not use its plan, or a
/// request the plan does not cover. The 503 ones
/// (`subscription_sharing_usage_unavailable`,
/// `subscription_sharing_user_unavailable`) are retried as usual.
fn final_refusal(body: &str) -> bool {
    serde_json::from_str::<event::ErrorResponse>(body).is_ok_and(|error| {
        matches!(
            error.error.code.as_deref(),
            Some(
                "subscription_sharing_usage_limit_exceeded"
                    | "subscription_sharing_workplace_individual_usage_limit_exceeded"
                    | "subscription_sharing_user_not_eligible"
                    | "subscription_sharing_unsupported_capability"
                    | "subscription_sharing_route_not_supported"
            )
        )
    })
}

/// Where requests go, under the endpoint's base URL.
const ROUTE: &str = "/responses";

pub(crate) use wire::System;

pub(crate) struct Client {
    client: stream::Client,
    system: System,
}

impl Client {
    pub(crate) fn new(http: reqwest::Client, base_url: String, system: System) -> Self {
        Self {
            client: stream::Client::new(http, base_url, ROUTE),
            system,
        }
    }

    /// `reasons` is whether the model is known to reason, which asks for
    /// its summary even when the effort is left to it; `wait` is how long
    /// its headers may take.
    pub(crate) async fn stream(
        &self,
        request: Request<'_>,
        reasons: bool,
        auth: &Auth,
        wait: Duration,
    ) -> Result<BoxStream<'static, Result<StreamEvent, BoxError>>, BoxError> {
        let builder = auth.bearer(self.client.post()).json(&wire::body(
            request.model,
            request.session_id,
            self.system,
            request.effort,
            reasons,
            request.messages,
            request.tools,
        ));
        stream::send::<State>(builder, &request, REFUSAL, wait).await
    }
}

/// Text and reasoning go out as they arrive. Tool calls go out once the
/// response is complete, so a response that ends badly runs none.
///
/// Unlike the other two protocols, nothing after the end is tolerated, so
/// it keeps `complete`'s default: `response.completed` is the last event
/// and ends the stream at once, so there is no window for the connection
/// to fail in after the reply is complete.
#[derive(Default)]
pub(crate) struct State {
    /// Tool calls by the index of their output item.
    calls: BTreeMap<usize, ToolCall>,
    /// Whether a tool call began, though it may never have finished: a
    /// call cut mid-arguments has no `output_item.done` to enter `calls`.
    called: bool,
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
            event::Event::TextDelta { delta } if !delta.is_empty() => {
                self.text = true;
                out.push_back(Ok(StreamEvent::TextDelta(delta)));
            }
            event::Event::ReasoningDelta { delta } if !delta.is_empty() => {
                out.push_back(Ok(StreamEvent::ReasoningDelta(delta)));
            }
            event::Event::SummaryPart { summary_index } if summary_index > 0 => {
                out.push_back(Ok(StreamEvent::ReasoningDelta("\n\n".into())));
            }
            event::Event::ItemAdded {
                item: event::AddedItem::FunctionCall,
            } => self.called = true,
            event::Event::ItemDone {
                output_index,
                item:
                    event::Item::FunctionCall {
                        call_id,
                        name,
                        mut arguments,
                    },
            } => {
                // A call without parameters may come with no arguments at all.
                if arguments.is_empty() {
                    arguments = "{}".into();
                }
                self.called = true;
                // A call whose place a gateway left out goes after the
                // others rather than over one of them.
                let index = output_index
                    .unwrap_or_else(|| self.calls.keys().next_back().map_or(0, |last| last + 1));
                self.calls.insert(
                    index,
                    ToolCall {
                        id: call_id,
                        name,
                        arguments,
                    },
                );
            }
            event::Event::Completed { response } => {
                usage(&response, out);
                // A gateway may send a call's id as `null`.
                let calls = stream::with_ids(std::mem::take(&mut self.calls));
                out.extend(calls.into_values().map(|c| Ok(StreamEvent::ToolCall(c))));
                return Flow::Done;
            }
            // Tool calls of a response stopped early may be partial, so
            // none run.
            event::Event::Incomplete { response } => {
                usage(&response, out);
                self.calls.clear();
                let reason = response.incomplete_details.and_then(|d| d.reason);
                if reason.as_deref() == Some("max_output_tokens") {
                    stream::cut(self.text, self.called, out);
                } else {
                    out.push_back(Err(provider_error(
                        reason.unwrap_or_default(),
                        "response stopped early".into(),
                    )));
                }
                return Flow::Done;
            }
            _ => {}
        }
        Flow::Continue
    }
}

fn usage(response: &event::Response, out: &mut Out) {
    if let Some(usage) = response.usage {
        out.push_back(Ok(StreamEvent::Usage(Usage {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.input_tokens_details.and_then(|d| d.cached_tokens),
            cache_write: usage
                .input_tokens_details
                .and_then(|d| d.cache_write_tokens),
            reasoning: usage.output_tokens_details.and_then(|d| d.reasoning_tokens),
        })));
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

    /// Recorded from OpenCode Zen's gpt-5.4-nano at low effort, shortened:
    /// one delta per summary part, encrypted reasoning and the repeated
    /// response objects cut down.
    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/zen_responses.sse");

    /// OpenAI's refusal on its responses API.
    const OVERFLOW: &[u8] = br#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}"#;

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
                StreamEvent::ReasoningDelta("**Choosing glob patterns**".into()),
                StreamEvent::ReasoningDelta("\n\n".into()),
                StreamEvent::ReasoningDelta("Both at once.".into()),
                StreamEvent::TextDelta("I’ll read wörld".into()),
                StreamEvent::TextDelta(" files.".into()),
                StreamEvent::Usage(Usage {
                    input: 1251,
                    output: 225,
                    cache_read: Some(1152),
                    cache_write: Some(0),
                    reasoning: Some(142),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_y8Tp".into(),
                    name: "read".into(),
                    arguments: r#"{"filePath":"Cargo.toml"}"#.into(),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_xzh9".into(),
                    name: "glob".into(),
                    arguments: r#"{"pattern":"**/*.rs"}"#.into(),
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
    async fn the_completed_response_ends_the_stream() {
        let mut input = chunks(FIXTURE, FIXTURE.len());
        input.push(Err(Error::Incomplete));
        let events: Vec<_> = events(futures::stream::iter(input)).collect().await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);
    }

    /// Unlike the other two protocols, nothing short of the closing event
    /// is a complete reply, so the connection failing before it is the
    /// stream's error, and no tool call runs.
    #[tokio::test]
    async fn a_body_error_before_the_completed_response_is_the_error() {
        let bad_url = reqwest::Client::new()
            .get("not a url")
            .build()
            .expect_err("not a url");
        let mut input = chunks(fixture_until("event: response.completed"), FIXTURE.len());
        input.push(Err(Error::Http(bad_url)));
        let events: Vec<_> = events(futures::stream::iter(input)).collect().await;
        assert!(
            matches!(events.last(), Some(Err(Error::Http(_)))),
            "{events:?}"
        );
        assert!(runs_no_tools(&events));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_stream_is_a_retryable_error() {
        let head = fixture_until("event: response.completed");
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
        let events = replay_bytes(fixture_until("event: response.completed"), FIXTURE.len()).await;
        assert!(matches!(events.last(), Some(Err(Error::Incomplete))));
        assert!(runs_no_tools(&events));
        assert!(cuts(&events).is_empty(), "a dropped stream is no cut");
    }

    const CUT: &[u8] = include_bytes!("../../tests/fixtures/zen_responses_cut.sse");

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
        let input = fixture
            .replace("response.completed", "response.incomplete")
            .replace(
                r#""incomplete_details":null,"output":[]"#,
                r#""incomplete_details":{"reason":"max_output_tokens"},"output":[]"#,
            );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                Ok(StreamEvent::Usage(Usage {
                    input: 1251,
                    output: 225,
                    ..
                }))
            )),
            "{events:?}"
        );
        assert!(runs_no_tools(&events));
        assert_eq!(cuts(&events), [true]);
        assert_eq!(
            text(events),
            [
                "I’ll read wörld".to_string(),
                " files.".into(),
                format!("\n\n{}", stream::CUT_NOTE_WITH_CALLS)
            ]
        );
    }

    /// Gateways send `null` for fields they leave out.
    #[tokio::test]
    async fn null_fields_count_as_absent() {
        let input = b"data: {\"type\":\"response.created\",\"response\":null}\n\n\
            data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":null,\"delta\":\"Hi\"}\n\n\
            data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"delta\":null}\n\n\
            data: {\"type\":\"response.reasoning_summary_part.added\",\"item_id\":\"rs_1\",\"output_index\":1,\"summary_index\":null}\n\n\
            data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":null}\n\n\
            data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":null}\n\n\
            data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":null}\n\n\
            data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":null,\"call_id\":\"call_1\",\"name\":\"glob\",\"arguments\":null,\"namespace\":null}}\n\n\
            data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":null,\"call_id\":\"call_1\",\"name\":\"glob\",\"arguments\":null,\"namespace\":null}}\n\n\
            data: {\"type\":\"response.output_item.done\",\"output_index\":null,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"read\",\"arguments\":\"{}\"}}\n\n\
            data: {\"type\":\"response.completed\",\"response\":{\"id\":null,\"output\":null,\"error\":null,\"incomplete_details\":{\"reason\":null},\"usage\":{\"input_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":null,\"cache_write_tokens\":null},\"output_tokens\":null,\"output_tokens_details\":{\"reasoning_tokens\":null}}}}\n\n";
        let events = replay_bytes(input, input.len()).await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(
            events,
            [
                StreamEvent::TextDelta("Hi".into()),
                StreamEvent::Usage(Usage {
                    input: 5,
                    output: 0,
                    cache_read: None,
                    cache_write: None,
                    reasoning: None,
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_2".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }),
            ]
        );
    }

    /// A call whose id a gateway sent as `null`, or left out, gets one of
    /// its own, never an empty one the next request is refused for.
    #[tokio::test]
    async fn a_call_without_an_id_gets_one() {
        let input = b"data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":null,\"name\":\"read\",\"arguments\":\"{}\"}}\n\n\
            data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_kept\",\"name\":\"read\",\"arguments\":\"{}\"}}\n\n\
            data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"name\":\"glob\",\"arguments\":\"{}\"}}\n\n\
            data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let events = replay_bytes(input, input.len()).await;
        let ids: Vec<String> = events
            .into_iter()
            .filter_map(|e| match e.expect("valid") {
                StreamEvent::ToolCall(call) => Some(call.id),
                _ => None,
            })
            .collect();
        let [first, kept, third] = ids.as_slice() else {
            panic!("three calls: {ids:?}");
        };
        assert_eq!(kept, "call_kept");
        let reply = first.strip_suffix("_0").expect("index 0");
        assert!(
            reply.starts_with("call_") && reply.len() > "call_".len(),
            "{first}"
        );
        assert_eq!(*third, format!("{reply}_2"));
    }

    /// Gateways send frames without a `type` as keep-alives, and some
    /// carry an error in one.
    #[tokio::test]
    async fn untyped_frames_are_skipped_unless_they_carry_an_error() {
        let fixture = std::str::from_utf8(FIXTURE).expect("utf-8 fixture");
        let input = fixture.replace(
            "event: response.completed",
            "data: {}\n\ndata: {\"gateway\":\"keep-alive\"}\n\ndata: {\"error\":null}\n\nevent: response.completed",
        );
        assert_ne!(input, fixture);
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        let events: Vec<_> = events.into_iter().map(|e| e.expect("valid")).collect();
        assert_eq!(events, replay(FIXTURE.len()).await);

        for (frame, message) in [
            (
                "data: {\"error\":{\"type\":\"server_error\",\"message\":\"Upstream failed\"}}\n\n",
                "provider error server_error: Upstream failed",
            ),
            (
                "data: {\"error\":\"Response with id=resp_1 not found\"}\n\n",
                "provider error: Response with id=resp_1 not found",
            ),
        ] {
            let input = [fixture_until("event: response.completed"), frame.as_bytes()].concat();
            let events = replay_bytes(&input, input.len()).await;
            assert!(runs_no_tools(&events));
            let Some(Err(error)) = events.last() else {
                panic!("expected an error, got {events:?}");
            };
            assert_eq!(error.to_string(), message);
        }
    }

    /// A call enters the reply only once its item is done, so one cut
    /// mid-arguments is known from its item having begun.
    #[tokio::test]
    async fn a_reply_cut_mid_call_says_it_was_dropped() {
        let fixture = std::str::from_utf8(CUT).expect("utf-8 fixture");
        let input = fixture.replace(
            "event: response.incomplete",
            "event: response.output_item.added\n\
             data: {\"type\":\"response.output_item.added\",\"sequence_number\":4,\"output_index\":1,\"item\":{\"id\":\"fc_cut\",\"type\":\"function_call\",\"status\":\"in_progress\",\"name\":\"read\",\"call_id\":\"call_cut\",\"arguments\":\"\"}}\n\n\
             event: response.function_call_arguments.delta\n\
             data: {\"type\":\"response.function_call_arguments.delta\",\"sequence_number\":5,\"output_index\":1,\"item_id\":\"fc_cut\",\"delta\":\"{\\\"filePa\"}\n\n\
             event: response.incomplete",
        );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(runs_no_tools(&events));
        assert_eq!(cuts(&events), [true]);
        assert_eq!(
            text(events),
            [
                "The essay so far".to_string(),
                " runs lo".into(),
                format!("\n\n{}", stream::CUT_NOTE_WITH_CALLS)
            ]
        );
    }

    /// Stopped by the content filter, it is a content-policy refusal,
    /// never retried.
    #[tokio::test]
    async fn a_response_stopped_for_another_reason_is_the_error() {
        let fixture = std::str::from_utf8(FIXTURE).expect("utf-8 fixture");
        let input = fixture
            .replace("response.completed", "response.incomplete")
            .replace(
                r#""incomplete_details":null,"output":[]"#,
                r#""incomplete_details":{"reason":"content_filter"},"output":[]"#,
            );
        let events = replay_bytes(input.as_bytes(), input.len()).await;
        assert!(
            matches!(
                events.last(),
                Some(Err(Error::Denied { denial: Denial::ContentPolicy { code }, message }))
                    if code == "content_filter"
                        && message.as_deref() == Some("response stopped early")
            ),
            "{events:?}"
        );
        assert!(runs_no_tools(&events));
    }

    #[tokio::test]
    async fn an_error_event_ends_the_stream() {
        let input = [
            fixture_until("event: response.output_item.added"),
            b"event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"Upstream failed\",\"param\":null}\n\n",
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
                    if message == "provider error server_error: Upstream failed"
            ),
            "{error:?}"
        );
    }

    /// A refusal reported after the 200 status that no wait fixes: one by
    /// a content policy, and an account out of credit.
    #[tokio::test]
    async fn an_error_event_no_wait_fixes_is_not_retried() {
        for (event, expected) in [
            (
                br#"{"type":"error","sequence_number":1,"code":"cyber_policy","message":"This content was flagged for possible cybersecurity risk.","param":null}"#.as_slice(),
                "refused by the provider's content policy",
            ),
            (
                br#"{"type":"error","code":"insufficient_quota","message":"You exceeded your current quota.","param":null}"#,
                "out of credit",
            ),
        ] {
            let input = [
                fixture_until("event: response.output_item.added"),
                b"event: error\ndata: ",
                event,
                b"\n\n",
            ]
            .concat();
            let events = replay_bytes(&input, input.len()).await;
            let Some(Err(error)) = events.into_iter().last() else {
                panic!("expected an error");
            };
            assert!(error.to_string().contains(expected), "{error}");
            let error: BoxError = Box::new(error);
            assert_eq!(retry(&error), None, "{error}");
        }
    }

    #[tokio::test]
    async fn an_overflow_refusal_becomes_a_context_overflow() {
        let (url, _) = serve_status(400, OVERFLOW).await;
        let client = Client::new(reqwest::Client::new(), url, System::Developer);
        let error = client
            .stream(request(), false, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
            .await
            .err()
            .expect("refused");
        assert!(error.downcast_ref::<ContextOverflow>().is_some(), "{error}");
        assert_eq!(retry(&error), None, "compacting, not retrying, is the fix");
    }

    /// An ordinary refusal that says nothing about a limit.
    const ORDINARY: &[u8] = br#"{"error":{"message":"invalid model"}}"#;

    #[tokio::test]
    async fn an_ordinary_400_stays_a_status_error() {
        let (url, _) = serve_status(400, ORDINARY).await;
        let client = Client::new(reqwest::Client::new(), url, System::Developer);
        let error = client
            .stream(request(), false, &Auth::Key("key".into()), RESPONSE_TIMEOUT)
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
        for kind in ["server_error", "rate_limit_exceeded"] {
            assert_eq!(
                retry(&in_stream(kind)),
                Some(Retry { after: None }),
                "{kind}"
            );
        }
        assert_eq!(retry(&in_stream("invalid_prompt")), None);
        assert_eq!(retry(&in_stream("content_filter")), None);
    }

    /// A ChatGPT plan's usage limit comes as a 429, but waiting does not
    /// lift it, so it is shown rather than retried.
    #[test]
    fn a_plan_usage_limit_is_not_retried() {
        let refused = |status: u16, code: &str| {
            crate::stream::status_error(
                reqwest::StatusCode::from_u16(status).unwrap(),
                serde_json::json!({"error": {"code": code, "message": "plan says no"}}).to_string(),
                None,
                REFUSAL,
                "POST url",
            )
        };
        let limited = refused(429, "subscription_sharing_usage_limit_exceeded");
        assert_eq!(retry(&limited), None);
        assert!(limited.to_string().contains("plan says no"), "{limited}");
        assert_eq!(
            retry(&refused(403, "subscription_sharing_user_not_eligible")),
            None
        );
        // A cap the workspace admin set for this member.
        assert_eq!(
            retry(&refused(
                429,
                "subscription_sharing_workplace_individual_usage_limit_exceeded"
            )),
            None
        );
        assert_eq!(
            retry(&refused(503, "subscription_sharing_usage_unavailable")),
            Some(Retry { after: None })
        );
        assert_eq!(
            retry(&refused(429, "rate_limit_exceeded")),
            Some(Retry { after: None })
        );
    }
}
