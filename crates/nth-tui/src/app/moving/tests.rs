use std::sync::Arc;

use futures::FutureExt;
use nth_config::Selection;
use nth_protocol::{Message, MonitorEnd, MonitorEvent, StreamEvent, ToolCall};
use nth_session::{
    ResumeSession, Session, Store,
    subagent::{Done, Job},
};

use super::*;
use crate::{
    app::{
        AppConfig,
        keys::Action,
        notify::tests as notify,
        tests::{Reply, Scripted},
    },
    chat::Entry,
};

struct Chat {
    app: App,
    provider: Arc<Scripted>,
    /// The session the model moves to, in act on `kimi`.
    there: Session,
    here: Uuid,
    dir: tempfile::TempDir,
}

/// A chat whose model answers the first prompt with a move to `there`,
/// with `prompt`, then whatever `then` says, then "ok".
async fn chat(prompt: Option<&str>, then: Vec<Reply>) -> Chat {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::at(dir.path().join("sessions"));
    let mut there = Session::new("kimi", dir.path().into());
    there.messages.push(Message::User("fix the lexer".into()));
    store.save(&there).await.expect("saves");
    let mut args = serde_json::json!({ "session": there.id.to_string() });
    if let Some(prompt) = prompt {
        args["prompt"] = prompt.into();
    }
    let call = ToolCall {
        id: "1".into(),
        name: "resume_session".into(),
        arguments: args.to_string(),
    };
    let replies = [Reply::Events(vec![StreamEvent::ToolCall(call)])];
    let provider = Arc::new(Scripted::replying(replies.into_iter().chain(then)));
    let session = Session::new("glm", dir.path().into());
    let here = session.id;
    let mut config = AppConfig::test(session, provider.clone());
    config.runtime.model_tools = vec![Arc::new(ResumeSession::new(
        Some(store.clone()),
        None,
        config.subagents.clone(),
    ))];
    config.store = Some(store);
    Chat {
        app: App::new(config),
        provider,
        there,
        here,
        dir,
    }
}

impl Chat {
    fn send(&mut self, text: &str) {
        self.app.prompt.insert_str(text);
        self.app.submit();
    }

    async fn end(&mut self) {
        let ended = self.app.turn.join().await.expect("turn task finished");
        self.app.end_turn(ended);
    }

    async fn arrive(&mut self) {
        let arrival = self.app.moving.join().await;
        self.app.moved(arrival);
    }

    /// Waits for the running turn to have asked for the move and be done,
    /// the app not having heard of either.
    async fn asked(&mut self) {
        while !self.app.turn.abort_handle().expect("runs").is_finished() {
            tokio::task::yield_now().await;
        }
    }

    fn hint(&self) -> &str {
        self.app.hint.as_deref().unwrap_or_default()
    }

    /// That the chat stays, and nothing is on its way elsewhere.
    fn stays(&self) {
        assert_eq!(self.app.session_id, self.here);
        assert!(!self.app.moving.is_running());
        assert_eq!(self.app.mover.take(), None);
    }
}

fn users(app: &App) -> Vec<String> {
    app.chat
        .transcript
        .entries()
        .filter_map(|entry| match entry {
            Entry::User(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_chat_moves_after_the_turn_and_asks_there() {
    let mut chat = chat(Some("why a table?"), Vec::new()).await;
    chat.send("what did we do about the lexer?");
    chat.end().await;
    assert_eq!(chat.app.session_id, chat.here, "it is being read still");
    assert_eq!(chat.hint(), "moving to fix the lexer");
    chat.app.prompt.insert_str("half a thou");

    chat.arrive().await;

    assert_eq!(chat.app.session_id, chat.there.id);
    assert_eq!(chat.hint(), "moved to fix the lexer");
    assert_eq!(chat.app.prompt.text(), "half a thou");
    assert!(chat.app.is_busy(), "the question runs");
    assert!(chat.app.yours.is_none(), "you did not type it");
    chat.end().await;
    assert_eq!(users(&chat.app), ["fix the lexer", "why a table?"]);
    let sent = chat.provider.sent();
    assert_eq!(sent.len(), 2);
    assert!(
        matches!(&sent[1][..], [Message::System(_), Message::User(text)]
            if text.starts_with("fix the lexer") && text.contains("why a table?")),
        "on that session's history: {:?}",
        sent[1]
    );
    assert_eq!(chat.provider.asked(), ["glm", "kimi"]);

    let store = Store::at(chat.dir.path().join("sessions"));
    let left = store.load(chat.here).await.expect("was saved");
    assert!(
        matches!(left.messages.last(), Some(Message::ToolResult { content, .. })
            if content.contains("moves into session")),
        "the one left shows where it went"
    );
    let there = store.load(chat.there.id).await.expect("saved");
    assert!(matches!(there.messages.last(), Some(Message::Assistant(_))));
}

#[tokio::test]
async fn without_a_prompt_it_only_moves() {
    let mut chat = chat(None, Vec::new()).await;
    chat.send("go to the lexer session");
    chat.end().await;
    chat.arrive().await;

    assert_eq!(chat.app.session_id, chat.there.id);
    assert!(!chat.app.is_busy());
    assert_eq!(chat.provider.sent().len(), 1);
}

#[tokio::test]
async fn a_prompt_that_looks_like_a_skill_runs_none() {
    let mut chat = chat(Some("/fix all"), Vec::new()).await;
    crate::app::tests::with_fix_skill(chat.dir.path());
    chat.send("go");
    chat.end().await;
    chat.arrive().await;
    assert!(!chat.app.context.skills.is_empty(), "the skill is there");
    chat.end().await;

    let sent = chat.provider.sent();
    let Some(Message::User(text)) = sent[1].last() else {
        panic!("a prompt");
    };
    assert!(text.contains("/fix all") && !text.contains("<skill_content"));
}

#[tokio::test]
async fn an_interrupted_turn_moves_nothing() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    chat.app.interrupt();
    chat.end().await;
    chat.stays();
    assert!(!chat.app.is_busy());
}

#[tokio::test]
async fn a_failed_turn_moves_nothing_and_leaves_no_move_for_the_next() {
    // The notice keeps the turn going past the move, into the failure.
    let mut chat = chat(Some("why?"), vec![Reply::Fail("broken".into())]).await;
    let log = std::path::Path::new("/logs/1.log");
    chat.send("go");
    chat.app.inbox.monitor_line(1, "ci", log, "red".into());
    chat.end().await;
    assert_eq!(chat.provider.sent().len(), 2);
    chat.stays();

    chat.send("go on");
    chat.end().await;
    chat.stays();
    assert_eq!(chat.provider.sent().len(), 3);
}

#[tokio::test]
async fn a_request_of_an_earlier_turn_never_applies_to_a_later_one() {
    let mut chat = chat(None, Vec::new()).await;
    let old = chat.app.mover.clone();
    chat.send("go");
    let first = chat.app.mover.clone();
    chat.end().await;
    chat.app.interrupt();
    chat.send("and now");
    let to = Move {
        session: chat.there.id.to_string(),
        title: "late".into(),
        prompt: None,
    };
    assert!(!old.request(to.clone()), "no turn, nobody to ask");
    assert!(first.request(to));
    chat.end().await;
    chat.stays();
}

#[tokio::test]
async fn a_prompt_steered_or_queued_after_the_request_drops_it() {
    for next in ["stay", "!true"] {
        let mut chat = chat(Some("why?"), Vec::new()).await;
        chat.send("go");
        chat.asked().await;
        if let Some(command) = next.strip_prefix('!') {
            chat.app.send(Queued::Shell(command.into()));
        } else {
            chat.send(next);
        }
        assert_eq!(chat.hint(), "not moved: you sent something");
        chat.end().await;
        assert!(chat.app.is_busy(), "what you sent runs here");
        chat.stays();
        chat.end().await;
        chat.stays();
    }
}

#[tokio::test]
async fn what_queued_before_the_request_keeps_it_here_too() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.app.send(Queued::Compact);
    chat.asked().await;
    chat.end().await;
    assert_eq!(chat.hint(), "not moved: you sent something");
    chat.stays();
}

#[tokio::test]
async fn a_failed_save_moves_nothing() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    let mut ended = chat.app.turn.join().await.expect("finishes");
    ended.fail_save();
    chat.app.end_turn(ended);
    assert_eq!(chat.hint(), "not moved: this session was not saved");
    chat.stays();
}

#[tokio::test]
async fn background_work_started_since_keeps_it_here() {
    for while_reading in [false, true] {
        let mut chat = chat(Some("why?"), Vec::new()).await;
        chat.send("go");
        chat.asked().await;
        if while_reading {
            chat.end().await;
        }
        let monitor = chat.app.monitors.register("ci", "watch", None).await;
        assert!(monitor.is_some());
        match while_reading {
            true => chat.arrive().await,
            false => chat.end().await,
        }
        assert_eq!(chat.hint(), "not moved: background work is running");
        chat.stays();
        assert!(matches!(
            chat.app.monitor_rx.try_recv(),
            Ok(MonitorEvent::Started { .. })
        ));
    }
}

#[tokio::test]
async fn the_session_opens_in_plan_mode_when_you_plan() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.app.set_mode(Mode::Plan);
    chat.send("go");
    chat.end().await;
    chat.arrive().await;

    assert_eq!(chat.app.session_id, chat.there.id);
    assert_eq!(chat.app.selection.mode, Mode::Plan);
    assert_eq!(chat.app.selection.agent, None);
    assert_eq!(chat.hint(), "moved to fix the lexer in plan mode");
    let ended = chat.app.turn.join().await.expect("finishes");
    chat.app.end_turn(ended);
    let session = chat.app.session.as_ref().expect("idle");
    assert_eq!(session.mode, Mode::Plan, "its first turn planned");
}

/// The runtime a real `/resume` prepares picks the session's mode itself.
#[tokio::test]
async fn a_prepared_runtime_opens_in_plan_mode_too() {
    let mut chat = chat(None, Vec::new()).await;
    chat.app.reload = Some(Arc::new(|session: Session| {
        async move {
            let runtime = crate::app::tests::runtime(session, Arc::new(Scripted::idle()));
            assert_eq!(runtime.session.mode, Mode::Act);
            Ok(runtime)
        }
        .boxed()
    }));
    chat.send("go");
    chat.end().await;
    // Switched while it is read: what counts is how you leave.
    chat.app.apply(Action::NextTab);
    chat.arrive().await;

    assert_eq!(chat.app.session_id, chat.there.id);
    assert_eq!(chat.app.selection.mode, Mode::Plan);
    assert_eq!(chat.app.selection.current().model, "kimi");
}

#[tokio::test]
async fn in_act_mode_the_session_opens_as_it_was_saved() {
    let mut chat = chat(None, Vec::new()).await;
    chat.there.mode = Mode::Plan;
    let store = chat.app.store.clone().expect("a store");
    store.save(&chat.there).await.expect("saves");
    chat.app.selection = Selection::same(chat.app.selection.current());
    chat.app.set_mode(Mode::Act);
    chat.send("go");
    chat.end().await;
    chat.arrive().await;
    assert_eq!(chat.app.selection.mode, Mode::Plan);
}

impl Chat {
    /// A primary agent both sessions find, with `limits` in its frontmatter,
    /// that `there` was saved running as.
    async fn with_agent(&mut self, limits: &str) {
        let agents = self.dir.path().join(".nth/agents");
        std::fs::create_dir_all(&agents).expect("dir");
        std::fs::write(
            agents.join("critic.md"),
            format!("---\ndescription: Reads\nmode: primary\n{limits}---\nYou criticise.\n"),
        )
        .expect("writes");
        let context = Arc::new(nth_context::Context::discover(
            self.dir.path(),
            &nth_context::Paths::default(),
        ));
        self.app.context = context.clone();
        let here = self.app.session.as_mut().expect("idle");
        here.set_context(context);
        self.there.agent = Some("critic".into());
        let store = self.app.store.clone().expect("a store");
        store.save(&self.there).await.expect("saves");
    }

    /// The system prompt and the last user message of the last request.
    fn asked_last(&self) -> (String, String) {
        let sent = self.provider.sent();
        match &sent.last().expect("a request")[..] {
            [Message::System(system), .., Message::User(user)] => (system.clone(), user.clone()),
            other => panic!("{other:?}"),
        }
    }
}

const PLANNING: &str = "Plan mode is active";

#[tokio::test]
async fn planning_leaves_the_agent_the_session_was_saved_with() {
    for mode in [Mode::Act, Mode::Plan] {
        let mut chat = chat(Some("why?"), Vec::new()).await;
        chat.with_agent("").await;
        chat.app.set_mode(mode);
        chat.send("go");
        chat.end().await;
        chat.arrive().await;
        chat.end().await;

        let (system, user) = chat.asked_last();
        assert!(user.contains("why?"), "{user}");
        let planning = mode == Mode::Plan;
        assert_eq!(user.contains(PLANNING), planning, "{mode:?}: {user}");
        assert_eq!(system.contains("You criticise."), !planning, "{mode:?}");
    }
}

#[tokio::test]
async fn an_agent_kept_from_a_writer_or_bash_moves_into_plan_mode() {
    for tool in ["", "write", "edit", "apply_patch", "bash"] {
        let mut chat = chat(Some("why?"), Vec::new()).await;
        // Listed, since denying one writer in a file denies them all.
        let allowed: Vec<_> = ["write", "edit", "apply_patch", "bash", "resume_session"]
            .into_iter()
            .filter(|name| *name != tool)
            .collect();
        let limits = format!("tools: {}\n", allowed.join(", "));
        chat.with_agent(&limits).await;
        chat.app.set_mode(Mode::Act);
        chat.app.set_agent("critic".into());
        chat.send("go");
        chat.end().await;
        assert!(chat.asked_last().0.contains("You criticise."), "it asked");
        chat.arrive().await;
        chat.end().await;

        assert_eq!(chat.app.session_id, chat.there.id);
        let limited = !tool.is_empty();
        assert_eq!(chat.asked_last().1.contains(PLANNING), limited, "{tool}");
        assert_eq!(chat.app.selection.agent.is_none(), limited, "{tool}");
    }
}

#[tokio::test]
async fn a_monitors_end_not_heard_yet_keeps_it_here() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    let monitor = chat.app.monitors.register("ci", "watch", None).await;
    let started = chat.app.monitor_rx.try_recv().expect("started");
    chat.app.on_monitor(started);
    let ended = MonitorEvent::Ended {
        id: monitor.expect("registers").id,
        end: MonitorEnd::Exited(Some(1)),
        events: 0,
    };
    chat.app.monitors.event(ended).await;
    assert_eq!(chat.app.monitors.running(), 0);

    chat.end().await;

    assert_eq!(chat.hint(), "not moved: background work is running");
    chat.stays();
    let ended = chat.app.monitor_rx.try_recv().expect("ended");
    chat.app.on_monitor(ended);
    assert!(chat.app.inbox.wakes(), "the model still hears it");
}

#[tokio::test]
async fn news_that_comes_with_the_end_of_the_turn_keeps_it_here() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    let log = std::path::Path::new("/logs/1.log");
    chat.app.inbox.monitor_line(1, "ci", log, "red".into());
    chat.end().await;

    assert_eq!(chat.hint(), "not moved: background news came in");
    chat.stays();
    chat.end().await;
    assert!(chat.asked_last().1.contains("red"), "told here");
}

#[tokio::test]
async fn news_that_comes_while_reading_keeps_it_here() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.end().await;
    let log = std::path::Path::new("/logs/1.log");
    chat.app.inbox.monitor_line(1, "ci", log, "red".into());
    chat.arrive().await;

    assert_eq!(chat.hint(), "not moved: background news came in");
    chat.stays();
    assert!(chat.app.inbox.wakes(), "the model still hears it");
}

#[tokio::test]
async fn a_pending_wakeup_does_not_keep_it_here() {
    let mut chat = chat(None, Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    let hour = std::time::Duration::from_secs(3600);
    chat.app.wakeup.schedule(hour).expect("schedules");
    chat.end().await;
    chat.arrive().await;
    assert_eq!(chat.app.session_id, chat.there.id);
}

#[tokio::test]
async fn a_move_never_runs_beside_a_turn() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.end().await;
    let arrival = chat.app.moving.join().await;
    chat.send("wait");
    chat.app.hint = None;

    chat.app.moved(arrival);

    assert_eq!(chat.hint(), "not moved: another turn came first");
    chat.stays();
    assert_eq!(users(&chat.app), ["go", "wait"]);

    chat.app.hint = None;
    chat.app.start_move(Move {
        session: chat.there.id.to_string(),
        title: "t".into(),
        prompt: None,
    });
    assert_eq!(chat.hint(), "not moved: another turn came first");
    chat.stays();
}

#[tokio::test]
async fn a_session_you_picked_before_goes_first() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.app
        .session_loading
        .start(|_| tokio::spawn(std::future::pending()));
    chat.end().await;
    assert_eq!(chat.hint(), "not moved: you picked a session");
    chat.stays();
    assert!(chat.app.session_loading.is_running());
}

#[tokio::test]
async fn a_turn_held_for_a_save_drops_the_move() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.end().await;
    chat.app
        .session_saving
        .start(|_| tokio::spawn(std::future::pending()));

    chat.send("wait");

    assert!(!chat.app.is_busy(), "held");
    assert_eq!(chat.hint(), "not moved: another turn came first");
    chat.stays();
}

#[tokio::test]
async fn your_open_editor_keeps_it_here() {
    for while_reading in [false, true] {
        let mut chat = chat(Some("why?"), Vec::new()).await;
        chat.send("go");
        if while_reading {
            chat.end().await;
        }
        chat.app.pretend_editing();
        match while_reading {
            true => chat.arrive().await,
            false => chat.end().await,
        }
        assert_eq!(chat.hint(), "not moved: your editor is open");
        chat.stays();
    }
}

#[tokio::test]
async fn a_running_subagent_keeps_it_here() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.asked().await;
    let agents = nth_context::Context::discover(
        std::path::Path::new("/nowhere"),
        &nth_context::Paths::default(),
    )
    .agents;
    let id = chat.app.subagents.spawn(
        chat.app.subagents.reserve(),
        agents.get("explore").expect("built in"),
        "find tabs",
        Session::new("glm", "/repo".into()).as_subagent(None),
        Arc::new(Scripted::hang()),
        Vec::new(),
    );
    chat.app.subagents.prompt(
        id,
        Job {
            text: "go".into(),
            cancel: nth_session::CancellationToken::new(),
            done: Done::Nothing,
            timeout: None,
            stall: None,
        },
    );
    while chat.app.subagents.running() == 0 {
        tokio::task::yield_now().await;
    }
    chat.end().await;
    assert_eq!(chat.hint(), "not moved: background work is running");
    chat.stays();
}

#[tokio::test]
async fn a_notification_waits_for_where_the_chat_ends_up() {
    // Nothing for the turn that asked; one once the chat is there.
    let mut moving = chat(None, Vec::new()).await;
    let mut said = notify::record(&mut moving.app);
    moving.send("go");
    moving.end().await;
    notify::none(&mut said).await;
    moving.arrive().await;
    let done = notify::next(&mut said).await;
    assert!(format!("{done:?}").contains("fix the lexer"), "{done:?}");
    notify::none(&mut said).await;

    // With a question, once that is answered.
    let mut moving = chat(Some("why?"), vec![Reply::text("faster")]).await;
    let mut said = notify::record(&mut moving.app);
    moving.send("go");
    moving.end().await;
    moving.arrive().await;
    notify::none(&mut said).await;
    moving.end().await;
    let done = notify::next(&mut said).await;
    assert!(format!("{done:?}").contains("faster"), "{done:?}");

    // One that fails to load says so.
    let mut moving = chat(Some("why?"), Vec::new()).await;
    moving.app.reload = Some(Arc::new(|_| {
        async { Err(anyhow::anyhow!("bad repository config")) }.boxed()
    }));
    let mut said = notify::record(&mut moving.app);
    moving.send("go");
    moving.end().await;
    moving.arrive().await;
    let failed = notify::next(&mut said).await;
    let failed = format!("{failed:?}");
    assert!(failed.contains("bad repository config"), "{failed}");
}

#[tokio::test]
async fn a_turn_started_while_reading_drops_the_move_and_its_prompt() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.send("go");
    chat.end().await;
    assert!(chat.app.moving.is_running());

    chat.send("wait");

    assert_eq!(chat.hint(), "not moved: another turn came first");
    chat.stays();
    chat.end().await;
    chat.stays();
    assert!(!chat.app.is_busy());
    assert_eq!(users(&chat.app), ["go", "wait"]);
}

#[tokio::test]
async fn esc_clear_and_a_picked_session_drop_a_move_being_read() {
    let mut moving = chat(Some("why?"), Vec::new()).await;
    moving.send("go");
    moving.end().await;
    moving.app.apply(Action::Interrupt);
    assert_eq!(moving.hint(), "not moved: you stopped it");
    moving.stays();

    let mut moving = chat(Some("why?"), Vec::new()).await;
    moving.send("go");
    moving.end().await;
    moving.send("/clear");
    assert!(!moving.app.moving.is_running());
    assert_ne!(moving.app.session_id, moving.there.id);

    let mut moving = chat(Some("why?"), Vec::new()).await;
    moving.send("go");
    moving.end().await;
    moving.app.open_session_picker();
    let listed = moving.app.session_listing.join().await.expect("lists");
    moving.app.sessions_listed(listed);
    moving.app.choose_session();
    assert!(!moving.app.moving.is_running());
}

#[tokio::test]
async fn a_session_that_does_not_load_leaves_you_here() {
    let mut chat = chat(Some("why?"), Vec::new()).await;
    chat.app.reload = Some(Arc::new(|_| {
        async { Err(anyhow::anyhow!("bad repository config")) }.boxed()
    }));
    chat.send("go");
    chat.end().await;
    chat.arrive().await;

    chat.stays();
    assert!(!chat.app.is_busy());
    assert!(
        chat.app
            .chat
            .transcript
            .entries()
            .any(|entry| format!("{entry:?}").contains("could not resume: bad repository config"))
    );
}
