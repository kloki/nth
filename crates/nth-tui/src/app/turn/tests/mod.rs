//! The tests of running turns, by what the turn meets: the ones here
//! interrupt it, fill in skills and save the history.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crossterm::event::{KeyCode, KeyEvent};
use nth_protocol::{
    Event, INTERRUPTED, Listing, Message, ModelInfo, MonitorEvent, Provider, Stream, StreamEvent,
    ToolCall, Usage, failure_reason,
};
use tokio::sync::Notify;

use super::*;
use crate::{
    app::{
        AppConfig,
        tests::{Reply, Scripted, app_on},
    },
    chat::Entry,
};

mod compact;
mod context;
mod moved;
mod notices;
mod save;
mod shell;
mod steer;

/// An app whose turn is running, the model mid-answer against a provider
/// that never goes on, and the flag that shows when that turn's request
/// was dropped. An Esc stops it as an answered turn.
async fn busy_app() -> (App, Arc<AtomicBool>) {
    let stall = Arc::new(Scripted::stall("on it"));
    let dropped = stall.dropped.clone();
    let session = Session::new("glm", "/repo".into());
    let mut app = app_on(session, stall);
    app.prompt.insert_str("go");
    app.submit();
    until_answered(&mut app).await;
    assert!(app.is_busy());
    (app, dropped)
}

/// An app whose turn is running against a provider that never answers,
/// so an Esc stops it before the model said anything.
async fn unanswered_app() -> (App, Arc<AtomicBool>) {
    let hang = Arc::new(Scripted::hang());
    let dropped = hang.dropped.clone();
    let session = Session::new("glm", "/repo".into());
    let mut app = app_on(session, hang.clone());
    app.prompt.insert_str("go");
    app.submit();
    hang.asked.notified().await;
    assert!(app.is_busy());
    (app, dropped)
}

/// Hands the app the running turn's events until the model's text
/// starts, so an Esc from here on finds the prompt answered.
async fn until_answered(app: &mut App) {
    loop {
        let event = app.channels.events.rx.recv().await.expect("the turn runs");
        let text = matches!(event, Event::TextDelta(_));
        app.on_session(event);
        if text {
            return;
        }
    }
}

/// Lets the running turn task finish before the app hears of it, as
/// when the loop is busy drawing.
async fn settle(app: &App) {
    let handle = app.turn.abort_handle().expect("running");
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn end_turn_drains_tail_events_before_finishing_transcript() {
    let (mut app, _) = busy_app().await;
    app.interrupt();
    let ended = app.turn.join().await.expect("turn ends");
    app.channels
        .events
        .tx
        .send(Event::TextDelta("tail reply".into()))
        .await
        .expect("event queued");
    app.channels
        .events
        .tx
        .send(Event::Usage(Usage {
            input: 123,
            ..Usage::default()
        }))
        .await
        .expect("usage queued");
    let mut spend = nth_session::Spend::new("glm", None);
    spend.count(Usage {
        input: 123,
        ..Usage::default()
    });
    app.channels
        .events
        .tx
        .send(Event::Spend(Box::new(spend)))
        .await
        .expect("spend queued");
    app.end_turn(ended);
    let entries: Vec<_> = app.chat.transcript.entries().collect();
    assert!(format!("{entries:?}").contains("tail reply"), "{entries:?}");
    assert!(matches!(entries.last(), Some(Entry::Interrupted { .. })));
    assert!(app.channels.events.rx.try_recv().is_err());
    assert_eq!(app.usage.map(|usage| usage.input), Some(123));
    assert_eq!(
        app.running, None,
        "the session's ledger is back, the running spend is not drawn on top"
    );
}

#[tokio::test]
async fn esc_interrupts_the_turn_and_keeps_the_session() {
    let (mut app, dropped) = busy_app().await;

    app.on_key(KeyEvent::from(KeyCode::Esc));
    let ended = app.turn.join().await.expect("turn task finished");
    app.end_turn(ended);

    assert!(!app.is_busy());
    assert!(dropped.load(Ordering::SeqCst), "request kept running");
    let session = app.session.as_ref().expect("session came back");
    let answered = Message::Assistant(nth_protocol::AssistantMessage {
        text: "on it".into(),
        ..Default::default()
    });
    assert_eq!(
        session.messages[1..],
        [Message::User("go".into()), answered],
        "the prompt and the start of its answer stay"
    );
    let entries: Vec<_> = app.chat.transcript.entries().collect();
    assert_eq!(entries[0], &Entry::User("go".into()));
    assert!(matches!(entries.last(), Some(Entry::Interrupted { .. })));
    assert!(app.prompt.is_empty(), "nothing comes back");
    assert_eq!(app.hint, None);
}

#[tokio::test]
async fn esc_before_the_model_answers_gives_the_prompt_back() {
    let (mut app, dropped) = unanswered_app().await;

    app.on_key(KeyEvent::from(KeyCode::Esc));
    let ended = app.turn.join().await.expect("turn task finished");
    app.end_turn(ended);

    assert!(!app.is_busy());
    assert!(dropped.load(Ordering::SeqCst), "request kept running");
    let session = app.session.as_ref().expect("session came back");
    assert!(
        !session
            .messages
            .iter()
            .any(|message| matches!(message, Message::User(_))),
        "the prompt left the history: {:?}",
        session.messages
    );
    assert!(app.chat.transcript.is_empty(), "nor the chat");
    assert_eq!(app.prompt.text(), "go");
    assert_eq!(app.hint.as_deref(), Some("prompt returned to the input"));
}

#[tokio::test]
async fn a_prompt_given_back_goes_before_what_you_typed_since() {
    let (mut app, _) = unanswered_app().await;
    app.prompt.insert_str("more");

    app.on_key(KeyEvent::from(KeyCode::Esc));
    end(&mut app).await;

    assert_eq!(app.prompt.text(), "go\n\nmore");
}

#[tokio::test]
async fn a_prompt_given_back_is_saved_without_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hang = Arc::new(Scripted::hang());
    let mut session = Session::new("glm", dir.path().to_path_buf());
    let answer = Message::Assistant(nth_protocol::AssistantMessage {
        text: "ok".into(),
        ..Default::default()
    });
    session.messages.push(Message::User("first".into()));
    session.messages.push(answer.clone());
    let mut config = AppConfig::test(session, hang.clone());
    config.store = Some(Store::at(dir.path().join("sessions")));
    let mut app = App::new(config);
    app.prompt.insert_str("go");
    app.submit();
    hang.asked.notified().await;

    app.on_key(KeyEvent::from(KeyCode::Esc));
    end(&mut app).await;

    let store = Store::at(dir.path().join("sessions"));
    let saved = store.load(app.session_id).await.expect("saved");
    assert_eq!(
        saved.messages.last(),
        Some(&answer),
        "`nth -c` would send it again"
    );
}

#[tokio::test]
async fn a_skill_command_sends_the_filled_in_skill() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hang = Arc::new(Scripted::hang());
    let session = Session::new("glm", dir.path().to_path_buf())
        .with_context(crate::app::tests::with_fix_skill(dir.path()));
    let mut app = app_on(session, hang.clone());

    app.prompt.insert_str("/fix the build");
    app.submit();
    // The skill is read first; Esc before the request would lose it.
    hang.asked.notified().await;
    app.on_key(KeyEvent::from(KeyCode::Esc));
    let ended = app.turn.join().await.expect("ends");
    app.end_turn(ended);

    assert_eq!(
        app.chat.transcript.entries().next(),
        Some(&Entry::User("/fix the build".into()))
    );
    let session = app.session.as_ref().expect("session came back");
    let Some(Message::User(sent)) = session.messages.last() else {
        panic!("the prompt was sent");
    };
    assert!(
        sent.starts_with(
            "/fix the build\n\n<skill_content name=\"fix\">\n# Skill: fix\n\nFix the build.\n"
        ),
        "{sent}"
    );
    assert_eq!(session.title().as_deref(), Some("/fix the build"));
}

#[tokio::test]
async fn a_skill_that_cannot_be_read_fails_the_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let context = crate::app::tests::with_fix_skill(dir.path());
    std::fs::remove_file(dir.path().join(".agents/skills/fix/SKILL.md")).expect("removes");
    let session = Session::new("glm", dir.path().to_path_buf()).with_context(context);
    let mut app = app_on(session, Arc::new(Scripted::hang()));

    app.prompt.insert_str("/fix it");
    app.submit();
    let ended = app.turn.join().await.expect("ends");
    app.end_turn(ended);

    let Some(Entry::TurnError(e)) = app.chat.transcript.entries().last() else {
        panic!("the turn failed");
    };
    assert!(
        e.starts_with("could not run the skill: cannot read "),
        "{e}"
    );
}

#[tokio::test]
async fn a_sent_prompt_is_saved_to_the_history_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nth/prompt-history.jsonl");
    let session = Session::new("glm", "/repo".into());
    let mut app = App::new(AppConfig {
        history: crate::history::History::load(path.clone()).await,
        ..AppConfig::test(session, Arc::new(Scripted::hang()))
    });

    app.prompt.insert_str("two\nlines");
    app.submit();
    let saved = app.history_saving.join().await.expect("save finished");
    app.history_saved(saved);

    assert_eq!(
        std::fs::read_to_string(&path).expect("saved"),
        "\"two\\nlines\"\n"
    );
    let mut loaded = crate::history::History::load(path).await;
    assert_eq!(loaded.prev("").as_deref(), Some("two\nlines"));
}

#[tokio::test]
async fn two_instances_appending_history_keep_both_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nth/prompt-history.jsonl");
    let mut apps = Vec::new();
    // Both start before either saves, as two nth running side by side do.
    for _ in 0..2 {
        let session = Session::new("glm", "/repo".into());
        apps.push(App::new(AppConfig {
            history: crate::history::History::load(path.clone()).await,
            ..AppConfig::test(session, Arc::new(Scripted::hang()))
        }));
    }

    for (app, prompt) in apps.iter_mut().zip(["first", "second"]) {
        app.prompt.insert_str(prompt);
        app.submit();
        let saved = app.history_saving.join().await.expect("save finished");
        app.history_saved(saved);
    }

    let mut loaded = crate::history::History::load(path).await;
    assert_eq!(loaded.prev("").as_deref(), Some("second"));
    assert_eq!(loaded.prev("second").as_deref(), Some("first"));
}

#[tokio::test]
async fn a_prompt_sent_while_saving_is_saved_once_that_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nth/prompt-history.jsonl");
    let session = Session::new("glm", "/repo".into());
    let mut app = App::new(AppConfig {
        history: crate::history::History::load(path.clone()).await,
        ..AppConfig::test(session, Arc::new(Scripted::hang()))
    });
    app.history.push("one".into());
    app.save_history();
    app.history.push("two".into());
    app.save_history();

    while app.history_saving.is_running() {
        let saved = app.history_saving.join().await.expect("save finished");
        app.history_saved(saved);
    }

    assert_eq!(
        std::fs::read_to_string(&path).expect("saved"),
        "\"one\"\n\"two\"\n"
    );
}

fn send(app: &mut App, text: &str) {
    app.prompt.insert_str(text);
    app.submit();
}

async fn end(app: &mut App) {
    let ended = app.turn.join().await.expect("turn task finished");
    app.end_turn(ended);
}

fn last_user(app: &App) -> Option<&str> {
    app.chat
        .transcript
        .entries()
        .rev()
        .find_map(|entry| match entry {
            Entry::User(text) => Some(text.as_str()),
            _ => None,
        })
}

/// A listing entry with the given context window and output limit.
fn listed(id: &str, context: u64, output: u64) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        name: None,
        context: Some(context),
        output: Some(output),
        efforts: Vec::new(),
        origin: None,
        cost: None,
        takes_images: None,
    }
}

/// An idle app in `dir` that runs commands with the real bash.
fn shell_app(dir: &std::path::Path) -> App {
    let session = Session::new("glm", dir.to_path_buf());
    let mut config = AppConfig::test(session, Arc::new(Scripted::default()));
    config.runtime.shell = Arc::new(nth_tools::Bash::untimed(Default::default()));
    App::new(config)
}

fn command(app: &mut App, text: &str) {
    app.apply(crate::app::keys::Action::Insert('!'));
    send(app, text);
}
