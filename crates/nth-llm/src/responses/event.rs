//! Every `data:` line is one JSON event whose `type` repeats the `event:`
//! field, so the `event:` lines are ignored. Events and items this does not
//! know (`response.created`, `response.function_call_arguments.delta`, ones
//! added later) are skipped, and so is a frame without a `type` unless it
//! carries an `error`. A `null` field reads as one left out.

use serde::Deserialize;

use super::provider_error;
use crate::{
    sse::{Untyped, data, error_text, excerpt, null_as_default, untyped},
    stream::Error,
};

#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    /// A refusal streams as text too, so it shows rather than vanishing.
    #[serde(
        rename = "response.output_text.delta",
        alias = "response.refusal.delta"
    )]
    TextDelta {
        #[serde(default, deserialize_with = "null_as_default")]
        delta: String,
    },
    /// OpenAI's models stream a summary of their reasoning, open models
    /// the reasoning itself.
    #[serde(
        rename = "response.reasoning_summary_text.delta",
        alias = "response.reasoning_text.delta"
    )]
    ReasoningDelta {
        #[serde(default, deserialize_with = "null_as_default")]
        delta: String,
    },
    /// A summary comes in parts, each its own paragraph.
    #[serde(rename = "response.reasoning_summary_part.added")]
    SummaryPart {
        #[serde(default, deserialize_with = "null_as_default")]
        summary_index: usize,
    },
    /// An output item begun; only whether it is a tool call is read.
    #[serde(rename = "response.output_item.added")]
    ItemAdded {
        #[serde(default, deserialize_with = "null_as_default")]
        item: AddedItem,
    },
    /// A finished output item; a tool call arrives whole in one. Its
    /// place is `None` where a gateway sent it as `null`.
    #[serde(rename = "response.output_item.done")]
    ItemDone {
        output_index: Option<usize>,
        #[serde(default, deserialize_with = "null_as_default")]
        item: Item,
    },
    #[serde(rename = "response.completed")]
    Completed {
        #[serde(default, deserialize_with = "null_as_default")]
        response: Response,
    },
    /// Stopped early, at the output limit or by a content filter.
    #[serde(rename = "response.incomplete")]
    Incomplete {
        #[serde(default, deserialize_with = "null_as_default")]
        response: Response,
    },
    #[serde(rename = "response.failed")]
    Failed {
        #[serde(default, deserialize_with = "null_as_default")]
        response: Response,
    },
    #[serde(rename = "error")]
    Error(ErrorEvent),
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    FunctionCall {
        #[serde(default, deserialize_with = "null_as_default")]
        call_id: String,
        #[serde(default, deserialize_with = "null_as_default")]
        name: String,
        #[serde(default, deserialize_with = "null_as_default")]
        arguments: String,
    },
    #[default]
    #[serde(other)]
    Other,
}

/// An output item as it begins, its fields still empty.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AddedItem {
    FunctionCall,
    #[default]
    #[serde(other)]
    Other,
}

/// The response as the closing events carry it, with only what is read.
#[derive(Debug, Default, PartialEq, Deserialize)]
pub struct Response {
    pub usage: Option<Usage>,
    pub incomplete_details: Option<IncompleteDetails>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct IncompleteDetails {
    pub reason: Option<String>,
}

/// `input_tokens` counts everything sent, what was read from the cache
/// included, which is what `nth_protocol::Usage::input` wants.
#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
pub struct Usage {
    #[serde(default, deserialize_with = "null_as_default")]
    pub input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub output_tokens: u64,
    pub input_tokens_details: Option<InputTokensDetails>,
    pub output_tokens_details: Option<OutputTokensDetails>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
pub struct InputTokensDetails {
    pub cached_tokens: Option<u64>,
    /// OpenCode Zen's; OpenAI's own API leaves it out.
    pub cache_write_tokens: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
pub struct OutputTokensDetails {
    /// Of `output_tokens`, what was spent thinking.
    pub reasoning_tokens: Option<u64>,
}

/// The error object of a failed response, and of a failed request's body.
/// OpenAI names its kind `code`, OpenCode Zen `type`.
#[derive(Debug, PartialEq, Deserialize)]
pub struct ErrorBody {
    pub code: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub message: String,
}

impl ErrorBody {
    fn into_error(self) -> Error {
        provider_error(self.code.or(self.kind).unwrap_or_default(), self.message)
    }
}

/// An `error` event: the error's fields at the top, as OpenAI sends it, or
/// nested in `error`, as a proxy may.
#[derive(Debug, PartialEq, Deserialize)]
pub struct ErrorEvent {
    pub code: Option<String>,
    pub message: Option<String>,
    pub error: Option<ErrorBody>,
}

/// A whole error response: `{"error":{...}}`.
#[derive(Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

/// Turns raw response bytes into events, as the stream does.
#[cfg(test)]
pub(super) type Parser = crate::sse::Parser<Event>;

#[cfg(test)]
pub(super) fn parser() -> Parser {
    crate::sse::Parser::new(parse_line)
}

pub(super) fn parse_line(line: &str) -> Result<Vec<Event>, Error> {
    let Some(data) = data(line) else {
        return Ok(Vec::new());
    };
    match serde_json::from_str(data) {
        Ok(Event::Error(ErrorEvent {
            error: Some(error), ..
        })) => Err(error.into_error()),
        Ok(Event::Error(ErrorEvent { code, message, .. })) => Err(provider_error(
            code.unwrap_or_default(),
            message.unwrap_or_default(),
        )),
        Ok(Event::Failed { response }) => Err(match response.error {
            Some(error) => error.into_error(),
            None => provider_error(String::new(), "response failed".into()),
        }),
        Ok(event) => Ok(vec![event]),
        Err(source) => match untyped(data) {
            Some(Untyped::Skip) => Ok(Vec::new()),
            Some(Untyped::Error(error)) => Err(match ErrorBody::deserialize(&error) {
                Ok(body) => body.into_error(),
                Err(_) => provider_error(String::new(), error_text(&error)),
            }),
            None => Err(Error::Parse {
                source,
                line: excerpt(data),
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_json_is_an_error() {
        let mut parser = parser();
        assert!(matches!(
            parser.push(b"data: {nope\n"),
            Err(Error::Parse { .. })
        ));
    }

    #[test]
    fn unknown_events_and_items_are_skipped() {
        let mut parser = parser();
        let events = parser
            .push(
                b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{}}\n\n\
                  data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[]}}\n\
                  data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"hm\"}\n",
            )
            .expect("valid");
        assert_eq!(
            events,
            vec![
                Event::Other,
                Event::ItemDone {
                    output_index: Some(0),
                    item: Item::Other
                },
                Event::ReasoningDelta { delta: "hm".into() },
            ]
        );
    }

    #[test]
    fn a_refusal_is_text() {
        let events = parser()
            .push(b"data: {\"type\":\"response.refusal.delta\",\"delta\":\"I can't.\"}\n")
            .expect("valid");
        assert_eq!(
            events,
            vec![Event::TextDelta {
                delta: "I can't.".into()
            }]
        );
    }

    #[test]
    fn error_events_and_failed_responses_are_errors_of_their_kind() {
        let error = |line: &[u8]| parser().push(line).expect_err("an error").to_string();
        assert_eq!(
            error(b"data: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"Slow down\"}\n"),
            "provider error rate_limit_exceeded: Slow down"
        );
        assert_eq!(
            error(b"data: {\"type\":\"error\",\"error\":{\"type\":\"server_error\",\"message\":\"Upstream failed\"}}\n"),
            "provider error server_error: Upstream failed"
        );
        assert_eq!(
            error(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"Oops\"}}}\n"),
            "provider error server_error: Oops"
        );
    }
}
