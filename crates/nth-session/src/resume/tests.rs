use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use nth_protocol::{Monitors, Mover, StreamEvent};
use tokio::sync::mpsc;

use super::*;
use crate::{
    Inbox, Session,
    agent_loop::tests::{Reply, Scripted, call, turn_with},
    subagent::{
        Done, Job,
        tests::{explore, says},
    },
};

fn session(prompt: &str, at: u64) -> Session {
    let mut session = Session::new("glm", "/repo".into());
    session.messages.push(Message::User(prompt.into()));
    session.updated_at = SystemTime::now() - Duration::from_secs(at);
    session
}

struct Saved {
    store: Store,
    _dir: tempfile::TempDir,
    here: Session,
    there: Session,
}

/// Two sessions saved, the call made from the one asked `here`.
async fn saved() -> Saved {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::at(dir.path());
    let (here, there) = (session("here", 0), session("fix the lexer", 7_200));
    for session in [&here, &there] {
        store.save(session).await.expect("saves");
    }
    Saved {
        store,
        _dir: dir,
        here,
        there,
    }
}

impl Saved {
    fn tool(&self) -> ResumeSession {
        ResumeSession::new(Some(self.store.clone()), None, Subagents::default())
    }

    /// What a chat hands a call.
    fn ctx(&self) -> ToolContext {
        ToolContext {
            session: self.here.id.to_string(),
            mover: Mover::new(),
            ..ToolContext::new("/repo".into())
        }
    }
}

async fn error(tool: &ResumeSession, args: serde_json::Value, ctx: &ToolContext) -> String {
    let error = tool.call(args, ctx).await.expect_err("refused");
    assert_eq!(ctx.mover.take(), None, "nothing is asked for");
    error
}

#[tokio::test]
async fn a_query_lists_what_it_found_and_moves_nothing() {
    let saved = saved().await;
    let ctx = saved.ctx();

    let found = saved.tool().call(json!({"query": "LEXER"}), &ctx).await;

    let row = format!("{} · fix the lexer · 2h ago · /repo · glm", saved.there.id);
    assert_eq!(found, Ok(row.clone()));
    let recent = json!({"query": "", "session": "", "prompt": ""});
    assert_eq!(saved.tool().call(recent, &ctx).await, Ok(row));
    let none = saved.tool().call(json!({"query": "here"}), &ctx).await;
    assert_eq!(
        none,
        Ok(
            "No other saved session has every word of \"here\". Try fewer or different words."
                .into()
        )
    );
    assert_eq!(ctx.mover.take(), None);
}

#[tokio::test]
async fn a_match_in_the_conversation_shows_where() {
    let mut saved = saved().await;
    let said = Message::User("use a jump table".into());
    saved.there.messages.push(said);
    saved.store.save(&saved.there).await.expect("saves");

    let found = saved
        .tool()
        .call(json!({"query": "jump lexer"}), &saved.ctx())
        .await
        .expect("finds");

    assert!(found.ends_with("\n    use a jump table"), "{found}");
}

#[tokio::test]
async fn a_long_title_is_clipped_in_the_list_and_in_the_move() {
    let mut saved = saved().await;
    saved.there.messages = vec![Message::User("é".repeat(TITLE_CHARS + 1))];
    saved.store.save(&saved.there).await.expect("saves");
    let shown = format!("{}…", "é".repeat(TITLE_CHARS));
    let ctx = saved.ctx();

    let found = saved.tool().call(json!({"query": "é"}), &ctx).await;
    let found = found.expect("finds");
    assert!(found.contains(&format!(" · {shown} · ")), "{found}");

    let id = saved.there.id.to_string();
    let answer = saved.tool().call(json!({"session": id}), &ctx).await;
    let answer = answer.expect("moves");
    assert!(answer.contains(&format!("({shown:?})")), "{answer}");
    assert_eq!(ctx.mover.take().expect("asked").title, shown);
}

#[tokio::test]
async fn a_tilde_is_the_home_the_tool_was_given() {
    let saved = saved().await;
    let tool = ResumeSession::new(
        Some(saved.store.clone()),
        Some("/repo".into()),
        Subagents::default(),
    );
    let found = tool.call(json!({"query": "~"}), &saved.ctx()).await;
    assert!(found.expect("finds").contains("fix the lexer"));
}

#[tokio::test]
async fn a_long_list_says_how_many_more_there_are() {
    let saved = saved().await;
    for n in 0..SHOWN as u64 {
        let more = session("more", n);
        saved.store.save(&more).await.expect("saves");
    }

    let found = saved.tool().call(json!({"query": ""}), &saved.ctx()).await;

    let found = found.expect("finds");
    assert_eq!(found.lines().count(), SHOWN + 1);
    assert!(found.ends_with("\n1 more; add words to narrow it down."));
}

#[tokio::test]
async fn a_session_is_asked_for_by_its_id_or_the_start_of_it() {
    let saved = saved().await;
    let id = saved.there.id.to_string();
    for (named, prompt) in [(id.as_str(), None), (&id[..8], Some("why a table?"))] {
        let ctx = saved.ctx();
        let args = json!({"session": named, "query": "", "prompt": prompt});

        let answer = saved.tool().call(args, &ctx).await.expect("asks");

        assert!(answer.contains(&id) && answer.contains("once this turn ends"));
        assert_eq!(
            ctx.mover.take(),
            Some(Move {
                session: id.clone(),
                title: "fix the lexer".into(),
                prompt: prompt.map(str::to_string),
            })
        );
    }
}

#[tokio::test]
async fn what_cannot_be_moved_to_is_refused() {
    let saved = saved().await;
    let (tool, ctx) = (saved.tool(), saved.ctx());
    let there = saved.there.id.to_string();

    for args in [
        json!({}),
        json!({"session": " "}),
        json!({"query": "a", "session": there}),
    ] {
        let said = error(&tool, args, &ctx).await;
        assert_eq!(said, "give exactly one of query and session");
    }
    let said = error(&tool, json!({"query": "a", "prompt": "b"}), &ctx).await;
    assert!(said.starts_with("prompt goes with session"), "{said}");
    let said = error(&tool, json!({"session": "lexer"}), &ctx).await;
    assert!(said.contains("is not a session id"), "{said}");
    let unknown = Uuid::new_v4().to_string();
    let said = error(&tool, json!({"session": unknown}), &ctx).await;
    assert!(said.starts_with("no saved session"), "{said}");
    let here = saved.here.id.to_string();
    let said = error(&tool, json!({"session": here}), &ctx).await;
    assert_eq!(said, "the chat is already in that session");
    // Its first turn runs still, so it was never saved.
    let unsaved = ToolContext {
        session: unknown.clone(),
        ..saved.ctx()
    };
    let said = error(&tool, json!({"session": unknown[..8]}), &unsaved).await;
    assert_eq!(said, "the chat is already in that session");
}

#[tokio::test]
async fn an_id_two_sessions_start_with_names_both() {
    let saved = saved().await;
    let mut twin = session("twin", 1);
    let mut bytes = *saved.there.id.as_bytes();
    bytes[15] ^= 1;
    twin.id = Uuid::from_bytes(bytes);
    saved.store.save(&twin).await.expect("saves");
    let named = saved.there.id.to_string()[..8].to_string();

    let said = error(&saved.tool(), json!({"session": named}), &saved.ctx()).await;

    assert!(said.contains("names 2 sessions"), "{said}");
    assert!(said.contains(&twin.id.to_string()), "{said}");
    assert!(said.contains(&saved.there.id.to_string()), "{said}");
}

#[tokio::test]
async fn a_session_that_does_not_load_is_refused() {
    let saved = saved().await;
    // Its head reads, so the list has it; its history does not.
    let path = saved.store.dir().join(format!("{}.json", saved.there.id));
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("reads")).expect("json");
    json["messages"] = "gone".into();
    std::fs::write(&path, json.to_string()).expect("writes");

    let args = json!({"session": saved.there.id.to_string()});
    let said = error(&saved.tool(), args, &saved.ctx()).await;

    assert!(said.contains("does not load"), "{said}");
}

#[tokio::test]
async fn only_the_main_session_of_a_chat_moves() {
    let saved = saved().await;
    let args = json!({"session": saved.there.id.to_string()});
    let headless = ToolContext {
        mover: Mover::default(),
        ..saved.ctx()
    };
    let said = error(&saved.tool(), args.clone(), &headless).await;
    assert!(said.contains("headless"), "{said}");
    let found = saved
        .tool()
        .call(json!({"query": "lexer"}), &headless)
        .await;
    assert!(found.expect("still searches").contains("fix the lexer"));

    let child = ToolContext {
        is_subagent: true,
        ..saved.ctx()
    };
    let said = error(&saved.tool(), args.clone(), &child).await;
    assert!(said.contains("main session"), "{said}");

    let nowhere = ResumeSession::new(None, None, Subagents::default());
    let said = error(&nowhere, args, &saved.ctx()).await;
    assert_eq!(said, "sessions are not being saved");
}

#[tokio::test]
async fn background_work_keeps_the_chat_here() {
    let saved = saved().await;
    let (events, _heard) = mpsc::channel(8);
    let ctx = ToolContext {
        monitors: Monitors::new(events, "/logs".into()),
        ..saved.ctx()
    };
    ctx.monitors
        .register("ci", "gh run watch", None)
        .await
        .expect("registers");
    let (events, _reports) = mpsc::channel(64);
    let subagents = Subagents::new(events);
    let id = subagents.spawn_named(
        subagents.reserve(),
        &explore(),
        "Atlas",
        "find tabs",
        Session::new("glm", "/repo".into()).as_subagent(None),
        Arc::new(Scripted::script(vec![Reply::Hangs(Vec::new())])),
        Vec::new(),
    );
    subagents.prompt(
        id,
        Job {
            text: "go".into(),
            cancel: crate::CancellationToken::new(),
            done: Done::Nothing,
            timeout: None,
            stall: None,
        },
    );
    let tool = ResumeSession::new(Some(saved.store.clone()), None, subagents);

    let args = json!({"session": saved.there.id.to_string()});
    let said = error(&tool, args, &ctx).await;

    assert!(said.contains("monitor 1 (ci)"), "{said}");
    assert!(said.contains("subagent 1 (Atlas, find tabs)"), "{said}");
}

/// The tool, with you sending a prompt while it runs.
struct Prompted(ResumeSession, Inbox);

impl Tool for Prompted {
    fn spec(&self) -> ToolSpec {
        self.0.spec()
    }

    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolResult> {
        self.1.post_prompt("wait".into());
        self.0.call(args, ctx)
    }
}

/// How many requests a turn takes whose first reply makes one call with
/// `args`, and the history it leaves.
async fn requests(
    tool: impl Tool + 'static,
    args: serde_json::Value,
    ctx: &ToolContext,
    inbox: &Inbox,
) -> (usize, Vec<Message>) {
    let asks = call("1", "resume_session", &args.to_string());
    let provider = Scripted::new(vec![vec![StreamEvent::ToolCall(asks)], says("ok")]);
    let mut messages = vec![Message::User("go".into())];
    turn_with(&provider, &[Arc::new(tool)], ctx, inbox, &mut messages)
        .await
        .0
        .expect("turn completes");
    (provider.requests(), messages)
}

#[tokio::test]
async fn only_a_move_ends_the_turn() {
    let saved = saved().await;
    let (ctx, inbox) = (saved.ctx(), Inbox::new());
    let go = json!({"session": saved.there.id.to_string()});

    let (asked, messages) = requests(saved.tool(), go, &ctx, &inbox).await;
    assert_eq!(asked, 1);
    assert!(
        matches!(messages.last(), Some(Message::ToolResult { content, is_error: false, .. })
            if content.contains("moves into session")),
        "the call is answered: {messages:?}"
    );
    assert!(ctx.mover.take().is_some());

    let search = json!({"query": "lexer", "session": ""});
    assert_eq!(requests(saved.tool(), search, &ctx, &inbox).await.0, 2);
    let refused = json!({"session": saved.here.id.to_string()});
    assert_eq!(requests(saved.tool(), refused, &ctx, &inbox).await.0, 2);
}

#[tokio::test]
async fn a_prompt_sent_meanwhile_keeps_the_turn_going_and_drops_the_move() {
    let saved = saved().await;
    let (ctx, inbox) = (saved.ctx(), Inbox::new());
    let go = json!({"session": saved.there.id.to_string()});

    let tool = Prompted(saved.tool(), inbox.clone());
    let (asked, messages) = requests(tool, go, &ctx, &inbox).await;

    assert_eq!(asked, 2);
    assert_eq!(messages[3], Message::User("wait".into()));
    assert_eq!(ctx.mover.take(), None);
}

#[tokio::test]
async fn a_notice_keeps_the_turn_going_and_the_move_waits() {
    let saved = saved().await;
    let (ctx, inbox) = (saved.ctx(), Inbox::new());
    let go = json!({"session": saved.there.id.to_string()});
    let log = std::path::Path::new("/logs/1.log");
    inbox.monitor_line(1, "ci", log, "build failed".into());

    assert_eq!(requests(saved.tool(), go, &ctx, &inbox).await.0, 2);
    assert!(ctx.mover.take().is_some());
}
