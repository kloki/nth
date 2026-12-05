//! Converts nth's messages and tools to the OpenAI responses JSON shape.

use nth_protocol::{Effort, Message, ToolSpec};
use serde_json::{Value, json};

use crate::wire::safe_name;

/// Where the system prompt goes in a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum System {
    /// A developer message in `input`, where each system message stands.
    Developer,
    /// The top-level `instructions`, the system messages joined.
    Instructions,
}

/// `reasons` is whether the model is known to reason: its summary
/// is then asked for even when the effort is left to the model.
pub(super) fn body(
    model: &str,
    session_id: &str,
    system: System,
    effort: Effort,
    reasons: bool,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Value {
    let as_instructions =
        |m: &&Message| system == System::Instructions && matches!(m, Message::System(_));
    let instructions: Vec<&str> = messages
        .iter()
        .filter(as_instructions)
        .filter_map(|m| match m {
            Message::System(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let input: Vec<Value> = messages
        .iter()
        .filter(|m| !as_instructions(m))
        .flat_map(items)
        .collect();
    let mut body = json!({
        "model": model,
        "stream": true,
        // Nothing is kept server-side: every request carries the whole
        // conversation, as with the other protocols.
        "store": false,
        // Requests of one session share a prefix; this keeps them on the
        // same cache.
        "prompt_cache_key": session_id,
        "input": input,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n\n"));
    }
    if let Some(effort) = effort.wire() {
        body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
    } else if reasons {
        body["reasoning"] = json!({ "summary": "auto" });
    }
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(tool).collect();
    }
    body
}

/// A message as input items: a system message is a developer message
/// where it stands, unless [`System::Instructions`] took it out first;
/// an assistant reply is its text, if any, then one item per tool call. Reasoning is not sent back: replaying it
/// needs the encrypted form the API returns, which nth does not keep.
fn items(message: &Message) -> Vec<Value> {
    match message {
        Message::System(text) => vec![json!({
            "role": "developer",
            "content": [{ "type": "input_text", "text": text }],
        })],
        Message::User(text) => vec![json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": text }],
        })],
        Message::ToolResult {
            call_id,
            content,
            images,
            ..
        } => {
            let output = if images.is_empty() {
                json!(content)
            } else {
                let text =
                    (!content.is_empty()).then(|| json!({ "type": "input_text", "text": content }));
                let shown = images.iter().filter_map(|image| {
                    Some(json!({ "type": "input_image", "image_url": image.data_url()? }))
                });
                json!(text.into_iter().chain(shown).collect::<Vec<_>>())
            };
            vec![json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            })]
        }
        Message::Assistant(reply) => {
            let text = (!reply.text.is_empty()).then(|| {
                json!({
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": reply.text }],
                })
            });
            text.into_iter()
                .chain(reply.tool_calls.iter().map(|c| {
                    json!({
                        "type": "function_call",
                        "call_id": c.id,
                        "name": safe_name(&c.name),
                        "arguments": c.arguments,
                    })
                }))
                .collect()
        }
        // The session rewrites the history before it asks: requests start
        // at the last marker's checkpoint message, never at the marker.
        Message::Compaction { .. } => {
            unreachable!("the session filters compaction markers")
        }
    }
}

fn tool(spec: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "name": spec.name,
        "description": spec.description,
        "parameters": spec.parameters,
        // Strict is the default here, and it rewrites the schema to make
        // every parameter required, so the model fills in the optional ones.
        "strict": false,
    })
}

#[cfg(test)]
mod tests {
    use nth_protocol::{AssistantMessage, ToolCall};

    use super::*;

    #[test]
    fn translates_a_conversation_with_tool_calls() {
        let messages = [
            Message::System("You are nth.".into()),
            Message::User("Read both.".into()),
            Message::Assistant(AssistantMessage {
                text: "Reading.".into(),
                reasoning: "Two files.".into(),
                tool_calls: vec![ToolCall {
                    id: "functions.read:0".into(),
                    name: "read".into(),
                    arguments: r#"{"filePath":"a"}"#.into(),
                }],
            }),
            Message::tool_result("functions.read:0", "A"),
            Message::Assistant(AssistantMessage {
                text: "Done.".into(),
                ..AssistantMessage::default()
            }),
        ];
        let tools = [ToolSpec {
            name: "read",
            description: "Reads a file.".into(),
            parameters: json!({ "type": "object" }),
        }];

        let body = body(
            "gpt-x",
            "ses_1",
            System::Developer,
            Effort::Default,
            false,
            &messages,
            &tools,
        );

        assert_eq!(
            body,
            json!({
                "model": "gpt-x",
                "stream": true,
                "store": false,
                "prompt_cache_key": "ses_1",
                "input": [
                    { "role": "developer", "content": [{ "type": "input_text", "text": "You are nth." }] },
                    { "role": "user", "content": [{ "type": "input_text", "text": "Read both." }] },
                    { "role": "assistant", "content": [{ "type": "output_text", "text": "Reading." }] },
                    {
                        "type": "function_call",
                        "call_id": "functions.read:0",
                        "name": "read",
                        "arguments": r#"{"filePath":"a"}"#,
                    },
                    { "type": "function_call_output", "call_id": "functions.read:0", "output": "A" },
                    { "role": "assistant", "content": [{ "type": "output_text", "text": "Done." }] },
                ],
                "tools": [{
                    "type": "function",
                    "name": "read",
                    "description": "Reads a file.",
                    "parameters": { "type": "object" },
                    "strict": false,
                }],
            })
        );
    }

    #[test]
    fn the_system_prompt_leads_the_input_as_a_developer_message() {
        let messages = [
            Message::System("You are nth.".into()),
            Message::User("Hi.".into()),
        ];

        let body = body(
            "gpt-x",
            "s",
            System::Developer,
            Effort::Default,
            false,
            &messages,
            &[],
        );

        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["input"][0]["content"][0]["text"], "You are nth.");
        assert_eq!(body["input"][1]["role"], "user");
        assert_eq!(body["input"][1]["content"][0]["text"], "Hi.");
        assert!(body.get("instructions").is_none());
    }

    #[test]
    fn each_system_message_is_its_own_developer_item_in_order() {
        let messages = [
            Message::System("First.".into()),
            Message::System("Second.".into()),
            Message::User("Hi.".into()),
        ];

        let body = body(
            "gpt-x",
            "s",
            System::Developer,
            Effort::Default,
            false,
            &messages,
            &[],
        );

        let developer = |text: &str| json!({ "role": "developer", "content": [{ "type": "input_text", "text": text }] });
        assert_eq!(body["input"][0], developer("First."));
        assert_eq!(body["input"][1], developer("Second."));
        assert_eq!(body["input"][2]["role"], "user");
    }

    #[test]
    fn instructions_take_the_system_messages_out_of_the_input() {
        let messages = [
            Message::System("First.".into()),
            Message::System("Second.".into()),
            Message::User("Hi.".into()),
        ];

        let body = body(
            "gpt-x",
            "s",
            System::Instructions,
            Effort::Default,
            false,
            &messages,
            &[],
        );

        assert_eq!(body["instructions"], "First.\n\nSecond.");
        assert_eq!(
            body["input"],
            json!([{ "role": "user", "content": [{ "type": "input_text", "text": "Hi." }] }])
        );
    }

    #[test]
    fn a_reply_of_only_tool_calls_has_no_text_item() {
        let reply = Message::Assistant(AssistantMessage {
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                name: "glob".into(),
                arguments: "{}".into(),
            }],
            ..AssistantMessage::default()
        });
        let items = items(&reply);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "function_call");
    }

    #[test]
    fn reasons_with_a_summary_when_an_effort_is_chosen_or_the_model_reasons() {
        let reasoning = |effort, reasons| {
            body("gpt-x", "s", System::Developer, effort, reasons, &[], &[])["reasoning"].clone()
        };
        assert_eq!(
            reasoning(Effort::High, false),
            json!({ "effort": "high", "summary": "auto" })
        );
        assert_eq!(
            reasoning(Effort::Default, true),
            json!({ "summary": "auto" })
        );
        assert_eq!(reasoning(Effort::Default, false), Value::Null);
    }

    /// A read that showed a PNG, its bytes `iVBO`.
    fn read_an_image() -> Message {
        Message::ToolResult {
            call_id: "call_1".into(),
            content: "Image read: shot.png".into(),
            images: vec![nth_protocol::Image {
                mime: "image/png".into(),
                sha256: "ab".into(),
                width: 2,
                height: 1,
                path: "/images/ab.png".into(),
                data: Some("iVBO".into()),
            }],
            is_error: false,
        }
    }

    #[test]
    fn a_tool_results_images_go_in_its_output() {
        assert_eq!(
            items(&read_an_image()),
            [json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [
                    { "type": "input_text", "text": "Image read: shot.png" },
                    { "type": "input_image", "image_url": "data:image/png;base64,iVBO" },
                ],
            })]
        );
    }

    /// A model may call a name no tool declares, such as `a.b.c`; replayed
    /// as it was, it gets the request refused.
    #[test]
    fn an_undeclared_tool_name_goes_back_in_a_form_the_api_takes() {
        let names = |name: &str| {
            let reply = Message::Assistant(AssistantMessage {
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: name.into(),
                    arguments: "{}".into(),
                }],
                ..AssistantMessage::default()
            });
            items(&reply)[0]["name"].clone()
        };
        assert_eq!(names("a.b.c"), "a_b_c");
        assert_eq!(names("mcp:read file"), "mcp_read_file");
        assert_eq!(names(""), "_");
        assert_eq!(names("read-file_2"), "read-file_2");
    }
}
