//! Converts nth's messages and tools to the chat completions JSON shape.

use nth_protocol::{Effort, Message, ToolSpec};
use serde_json::{Value, json};

use crate::wire::safe_name;

/// `cache_key`, the session id where the provider takes one, keeps a
/// conversation's requests on the server that has its prompt cached.
pub(super) fn body(
    model: &str,
    effort: Effort,
    cache_key: Option<&str>,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Value {
    let mistral = is_mistral(model);
    let mut body = json!({
        "model": model,
        "stream": true,
        // Without it the stream carries no token counts.
        "stream_options": { "include_usage": true },
        "messages": encode(messages, mistral),
    });
    if let Some(effort) = effort.wire() {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(key) = cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(tool).collect();
    }
    body
}

/// Mistral refuses unknown fields, `reasoning_content` among them, and takes
/// reasoning back only as the `thinking` chunk it streams it in. The model id
/// is all that tells it apart, as in opencode.
fn is_mistral(model: &str) -> bool {
    let model = model.to_lowercase();
    [
        "mistral",
        "magistral",
        "devstral",
        "codestral",
        "pixtral",
        "mixtral",
    ]
    .iter()
    .any(|family| model.contains(family))
}

/// What leads the user message carrying tool results' images.
const IMAGES_INTRO: &str = "The images the tool results above showed, in order:";

/// The messages, with the images of a run of tool results in one user
/// message after it: a `tool` message takes only text on some servers
/// (GLM on OpenCode Go refuses an image part there), while a user message
/// takes images on every one.
fn encode(messages: &[Message], mistral: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    let mut images: Vec<Value> = Vec::new();
    for m in messages {
        match m {
            Message::ToolResult { images: shown, .. } => {
                images.extend(shown.iter().filter_map(|image| {
                    let url = image.data_url()?;
                    Some(json!({ "type": "image_url", "image_url": { "url": url } }))
                }));
            }
            _ => flush(&mut out, &mut images),
        }
        out.push(message(m, mistral));
    }
    flush(&mut out, &mut images);
    out
}

fn flush(out: &mut Vec<Value>, images: &mut Vec<Value>) {
    if images.is_empty() {
        return;
    }
    let mut content = vec![json!({ "type": "text", "text": IMAGES_INTRO })];
    content.append(images);
    out.push(json!({ "role": "user", "content": content }));
}

fn message(message: &Message, mistral: bool) -> Value {
    match message {
        Message::System(text) => json!({ "role": "system", "content": text }),
        Message::User(text) => json!({ "role": "user", "content": text }),
        Message::ToolResult {
            call_id, content, ..
        } => {
            json!({ "role": "tool", "tool_call_id": call_id, "content": content })
        }
        Message::Assistant(reply) => {
            let mut out = json!({ "role": "assistant", "content": reply.text });
            if !reply.reasoning.is_empty() {
                if mistral {
                    out["content"] = json!([
                        {
                            "type": "thinking",
                            "thinking": [{ "type": "text", "text": reply.reasoning }],
                        },
                        { "type": "text", "text": reply.text },
                    ]);
                } else {
                    out["reasoning_content"] = json!(reply.reasoning);
                }
            }
            if !reply.tool_calls.is_empty() {
                out["tool_calls"] = reply
                    .tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": safe_name(&c.name), "arguments": c.arguments },
                        })
                    })
                    .collect();
            }
            out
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
        "function": {
            "name": spec.name,
            "description": spec.description,
            "parameters": spec.parameters,
        },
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
                tool_calls: vec![
                    ToolCall {
                        id: "call_a".into(),
                        name: "read".into(),
                        arguments: r#"{"filePath":"a"}"#.into(),
                    },
                    ToolCall {
                        id: "call_b".into(),
                        name: "read".into(),
                        arguments: r#"{"filePath":"b"}"#.into(),
                    },
                ],
            }),
            Message::tool_result("call_b", "B"),
            Message::tool_result("call_a", "A"),
            Message::Assistant(AssistantMessage {
                text: "Done.".into(),
                ..Default::default()
            }),
        ];
        let tools = [ToolSpec {
            name: "read",
            description: "Reads a file.".into(),
            parameters: json!({ "type": "object" }),
        }];

        assert_eq!(
            body("glm", Effort::Default, None, &messages, &tools),
            json!({
                "model": "glm",
                "stream": true,
                "stream_options": { "include_usage": true },
                "messages": [
                    { "role": "system", "content": "You are nth." },
                    { "role": "user", "content": "Read both." },
                    {
                        "role": "assistant",
                        "content": "Reading.",
                        "reasoning_content": "Two files.",
                        "tool_calls": [
                            { "id": "call_a", "type": "function", "function": {
                                "name": "read", "arguments": r#"{"filePath":"a"}"#
                            } },
                            { "id": "call_b", "type": "function", "function": {
                                "name": "read", "arguments": r#"{"filePath":"b"}"#
                            } },
                        ],
                    },
                    { "role": "tool", "tool_call_id": "call_b", "content": "B" },
                    { "role": "tool", "tool_call_id": "call_a", "content": "A" },
                    { "role": "assistant", "content": "Done." },
                ],
                "tools": [{ "type": "function", "function": {
                    "name": "read", "description": "Reads a file.",
                    "parameters": { "type": "object" },
                } }],
            })
        );
    }

    #[test]
    fn sends_an_effort_only_when_one_is_chosen() {
        let chosen = body("glm", Effort::High, None, &[], &[]);
        assert_eq!(chosen["reasoning_effort"], "high");

        let default = body("glm", Effort::Default, None, &[], &[]);
        assert!(default.get("reasoning_effort").is_none());
    }

    #[test]
    fn sends_a_cache_key_only_when_given_one() {
        let keyed = body("gpt-5.5", Effort::Default, Some("ses_1"), &[], &[]);
        assert_eq!(keyed["prompt_cache_key"], "ses_1");

        let plain = body("glm", Effort::Default, None, &[], &[]);
        assert!(plain.get("prompt_cache_key").is_none());
    }

    fn assistant(model: &str) -> Value {
        let reply = Message::Assistant(nth_protocol::AssistantMessage {
            text: "Reading.".into(),
            reasoning: "hmm".into(),
            ..Default::default()
        });
        body(model, Effort::Default, None, &[reply], &[])["messages"][0].clone()
    }

    #[test]
    fn reasoning_goes_back_as_reasoning_content() {
        let out = assistant("glm");
        assert_eq!(out["content"], "Reading.");
        assert_eq!(out["reasoning_content"], "hmm");
    }

    #[test]
    fn mistral_gets_its_reasoning_back_as_a_thinking_chunk() {
        let out = assistant("mistral-large-4");
        assert!(out.get("reasoning_content").is_none());
        assert_eq!(
            out["content"],
            json!([
                { "type": "thinking", "thinking": [{ "type": "text", "text": "hmm" }] },
                { "type": "text", "text": "Reading." },
            ])
        );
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
    fn tool_results_images_follow_them_in_a_user_message() {
        let text_only = Message::tool_result("call_2", "2 files");
        let messages = [read_an_image(), text_only, Message::User("and now?".into())];
        let out = body("glm", Effort::Default, None, &messages, &[])["messages"].clone();
        assert_eq!(
            out,
            json!([
                { "role": "tool", "tool_call_id": "call_1", "content": "Image read: shot.png" },
                { "role": "tool", "tool_call_id": "call_2", "content": "2 files" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": IMAGES_INTRO },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBO" } },
                    ],
                },
                { "role": "user", "content": "and now?" },
            ])
        );
    }

    #[test]
    fn images_at_the_end_of_the_history_still_go() {
        let out = body("glm", Effort::Default, None, &[read_an_image()], &[])["messages"].clone();
        assert_eq!(out.as_array().map(Vec::len), Some(2));
        assert_eq!(out[1]["role"], "user");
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
                ..Default::default()
            });
            body("glm", Effort::Default, None, &[reply], &[])["messages"][0]["tool_calls"][0]
                ["function"]["name"]
                .clone()
        };
        assert_eq!(names("a.b.c"), "a_b_c");
        assert_eq!(names("mcp:read file"), "mcp_read_file");
        assert_eq!(names(""), "_");
        assert_eq!(names("read-file_2"), "read-file_2");
    }
}
