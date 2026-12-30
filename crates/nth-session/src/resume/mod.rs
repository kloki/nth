//! The resume_session tool: the model finds a saved session and asks the
//! chat to move into it. The tool only asks, through the `Mover` on
//! `ToolContext`; the front-end moves once the turn has ended.

mod search;

use std::{path::PathBuf, time::SystemTime};

use futures::{FutureExt, future::BoxFuture};
use nth_protocol::{Message, Move, Tool, ToolCall, ToolContext, ToolResult, ToolSpec, tool_names};
use search::Hit;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{Store, Subagents, Summary, store};

/// How many sessions a search shows.
const SHOWN: usize = 10;
/// How much of a title the model reads: a first prompt may be a page.
const TITLE_CHARS: usize = 120;

pub struct ResumeSession {
    /// `None` when there is nowhere sessions are saved.
    store: Option<Store>,
    /// What `~` in a query stands for.
    home: Option<PathBuf>,
    /// The session's own, which leaving it would stop.
    subagents: Subagents,
}

#[derive(Deserialize)]
struct Args {
    query: Option<String>,
    session: Option<String>,
    prompt: Option<String>,
}

/// Models send an argument they do not use as an empty string.
fn filled(arg: Option<String>) -> Option<String> {
    arg.filter(|text| !text.trim().is_empty())
}

/// Whether `call` asked for a move and got it, which leaves the model
/// nothing to do but end its turn; a search does not.
pub(crate) fn moved(call: &ToolCall, result: &Message) -> bool {
    call.name == tool_names::RESUME_SESSION
        && matches!(
            result,
            Message::ToolResult {
                is_error: false,
                ..
            }
        )
        && serde_json::from_str::<Args>(&call.arguments)
            .is_ok_and(|args| filled(args.session).is_some())
}

impl ResumeSession {
    pub fn new(store: Option<Store>, home: Option<PathBuf>, subagents: Subagents) -> Self {
        Self {
            store,
            home,
            subagents,
        }
    }

    async fn find(&self, store: &Store, query: &str, ctx: &ToolContext) -> ToolResult {
        let current = Uuid::try_parse(&ctx.session).ok();
        let found = store
            .search(query, self.home.as_deref(), current, SHOWN)
            .await
            .map_err(|e| format!("could not search the sessions: {e}"))?;
        if found.hits.is_empty() {
            return Ok(match query.trim() {
                "" => "No other saved sessions.".into(),
                query => format!(
                    "No other saved session has every word of {query:?}. Try fewer or different words."
                ),
            });
        }
        let now = SystemTime::now();
        let mut lines: Vec<String> = found.hits.iter().map(|hit| row(hit, now)).collect();
        if found.more > 0 {
            lines.push(format!("{} more; add words to narrow it down.", found.more));
        }
        Ok(lines.join("\n"))
    }

    async fn go(
        &self,
        store: &Store,
        id: &str,
        prompt: Option<String>,
        ctx: &ToolContext,
    ) -> ToolResult {
        if !ctx.mover.enabled() {
            return Err(
                "there is no chat to move in a headless run; a query still finds sessions".into(),
            );
        }
        let id = self.named(store, id, ctx).await?;
        let running = self.running(ctx);
        if !running.is_empty() {
            return Err(format!(
                "leaving this session would stop its background work: {}. Stop it first if it is no longer needed, or ask the user.",
                running.join(", ")
            ));
        }
        let session = store
            .load(id)
            .await
            .map_err(|e| format!("session {id} does not load: {e}"))?;
        let title = clipped(&session.title().unwrap_or_default());
        let asked = match &prompt {
            Some(_) => " and put the prompt to it there",
            None => "",
        };
        let answer = format!(
            "The chat moves into session {id} ({title:?}){asked} once this turn ends, unless something comes up first; then it stays here."
        );
        ctx.mover.request(Move {
            session: id.to_string(),
            title,
            prompt,
        });
        Ok(answer)
    }

    /// The one saved session `text` names, which is not the current one.
    async fn named(&self, store: &Store, text: &str, ctx: &ToolContext) -> Result<Uuid, String> {
        let Some(digits) = store::id_digits(text) else {
            return Err(format!(
                "{text:?} is not a session id nor its first {} hex digits; find it with query",
                store::ID_PREFIX
            ));
        };
        let sessions = store
            .list()
            .await
            .map_err(|e| format!("could not list the sessions: {e}"))?;
        let named: Vec<&Summary> = store::named_by_id(&sessions, text)
            .into_iter()
            .map(|at| &sessions[at])
            .collect();
        let current = Uuid::try_parse(&ctx.session).ok();
        match named[..] {
            [one] if Some(one.id) == current => Err("the chat is already in that session".into()),
            [one] => Ok(one.id),
            // Not saved before its first turn ended.
            [] if current.is_some_and(|id| id.simple().to_string().starts_with(&digits)) => {
                Err("the chat is already in that session".into())
            }
            [] => Err(format!("no saved session {text}; find it with query")),
            _ => {
                let ids: Vec<String> = named
                    .iter()
                    .map(|s| format!("{} ({:?})", s.id, clipped(&s.title)))
                    .collect();
                Err(format!(
                    "{text} names {} sessions, give more of the id: {}",
                    ids.len(),
                    ids.join(", ")
                ))
            }
        }
    }

    /// What runs in the background for this session, as the model knows it.
    fn running(&self, ctx: &ToolContext) -> Vec<String> {
        let monitors =
            ctx.monitors.list().into_iter().map(|monitor| {
                format!("monitor {} ({})", monitor.id, clipped(&monitor.description))
            });
        let subagents = self
            .subagents
            .listed()
            .into_iter()
            .filter(|subagent| subagent.running)
            .map(|subagent| {
                format!(
                    "subagent {} ({}, {})",
                    subagent.id,
                    subagent.name,
                    clipped(&subagent.description)
                )
            });
        monitors.chain(subagents).collect()
    }
}

/// `text` on one line, cut to what a row has room for.
fn clipped(text: &str) -> String {
    let mut text = search::one_line(text);
    if let Some((end, _)) = text.char_indices().nth(TITLE_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

fn row(
    Hit {
        summary, snippet, ..
    }: &Hit,
    now: SystemTime,
) -> String {
    let age = match store::age(now, summary.updated_at) {
        age if age == "now" => "just now".into(),
        age => format!("{age} ago"),
    };
    let row = format!(
        "{} · {} · {age} · {} · {}",
        summary.id,
        clipped(&summary.title),
        summary.cwd.display(),
        summary.model
    );
    match snippet {
        Some(snippet) => format!("{row}\n    {snippet}"),
        None => row,
    }
}

impl Tool for ResumeSession {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: tool_names::RESUME_SESSION,
            description: include_str!("resume_session.md").into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "One to three distinctive words, all of which must occur; empty lists the most recent. Not with session." },
                    "session": { "type": "string", "description": "The id of the session to move into, or at least its first 8 hex digits. Not with query." },
                    "prompt": { "type": "string", "description": "With session: the user's question to put to that session once it is open, in the user's words, without the part that only says which session, and with anything that refers to this chat spelled out" }
                }
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolResult> {
        async move {
            if ctx.is_subagent {
                return Err("resume_session is available only to the main session".into());
            }
            let args: Args = nth_protocol::parse_args(args)?;
            let Some(store) = &self.store else {
                return Err("sessions are not being saved".into());
            };
            let prompt = filled(args.prompt);
            match (args.query, filled(args.session)) {
                (query, Some(id)) if filled(query.clone()).is_none() => {
                    self.go(store, id.trim(), prompt, ctx).await
                }
                (Some(_), None) if prompt.is_some() => {
                    Err("prompt goes with session: search first, then move".into())
                }
                (Some(query), None) => self.find(store, &query, ctx).await,
                _ => Err("give exactly one of query and session".into()),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests;
